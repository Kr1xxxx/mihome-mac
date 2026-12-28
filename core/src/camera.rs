use anyhow::{anyhow, Context, Result};
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::logging as app_log;
use crate::loopback_proxy::LoopbackProxy;

#[cfg(target_arch = "x86_64")]
const GO2RTC_AMD64_SHA256: &str =
    "9eebe5ec870d6762e358a6052796ddb42609429981b359d43c225f5d9cc7b967";
#[cfg(target_arch = "aarch64")]
const GO2RTC_ARM64_SHA256: &str =
    "d69780b0ed222866f2a9a8160537bae9936887ff467626ccba00b8840c609266";
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const GO2RTC_UNIVERSAL_SHA256: &str =
    "6576ea73b17563e81a77f72c3d692df57208fd1d05c8a9f5b8a7ff6830d54a44";

#[derive(Debug, Clone, Eq, Hash, PartialEq)]
struct VerifiedBinary {
    path: PathBuf,
    len: u64,
    modified_ns: u128,
    changed_ns: i128,
    inode: u64,
    device: u64,
}

static VERIFIED_BINARIES: OnceLock<Mutex<std::collections::HashSet<VerifiedBinary>>> =
    OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraDevice {
    /// 取流身份。单摄沿用物理 did；多摄展开为 `{physical_did}:ch{n}`。
    pub did: String,
    /// 云端使用的物理 did，双摄的两路共用同一个值。
    #[serde(default)]
    pub physical_did: String,
    pub name: String,
    pub model: String,
    pub ip: Option<String>,
    pub online: bool,
    pub subtype: String,
    /// 镜头通道号：0 为主镜头，1 为双摄的固定镜头。
    pub channel: u32,
    /// 该物理设备的镜头数。单摄为 1，双摄为 2。
    #[serde(default = "default_channel_count")]
    pub channel_count: u32,
    pub spec_type: Option<String>,
    /// 本机当前是否与摄像头处于同一 IPv4 局域网段，用于前端自动择优线路。
    #[serde(default)]
    pub local_reachable: bool,
}

fn default_channel_count() -> u32 {
    1
}

/// 小米官方 `camera_extra_info.yaml` 中声明 `channel_count: 2` 的机型。
/// `/home/home_device_list` 不返回通道数，官方 SDK 同样用这张静态表补齐。
const DUAL_LENS_MODELS: &[&str] = &[
    "chuangmi.camera.068ac1",
    "chuangmi.camera.111ac1",
    "chuangmi.camera.72ac1",
    "isa.camera.cw501d",
    "isa.camera.hlmax",
    "mxiang.camera.c500ch",
    "xiaomi.camera.082ac1",
];

fn camera_channel_count(model: &str, raw: &serde_json::Value) -> u32 {
    let reported = raw
        .get("channel_count")
        .or_else(|| raw.get("channelCount"))
        .and_then(serde_json::Value::as_u64)
        .filter(|value| *value > 0)
        .map(|value| value.min(8) as u32);
    // 已知双摄机型以官方表为准；云端即使误报 1 也不能把第二路吞掉。
    // 未知机型如果云端明确给出多通道，则按云端值展开。
    if DUAL_LENS_MODELS.contains(&model) {
        reported.filter(|value| *value > 2).unwrap_or(2)
    } else {
        reported.unwrap_or(1)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CameraStream {
    pub id: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webrtc_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_webrtc_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_webrtc_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mse_webrtc_url: Option<String>,
    pub host: String,
    #[serde(default)]
    pub prefer_mse: bool,
    #[serde(default)]
    pub video_only: bool,
    /// Primary video encoding exposed by this stream. `h264` means the stream
    /// is transcoded for WebKit compatibility; `native` means the camera's
    /// original encoding is used and may be H.264 or HEVC depending on model.
    #[serde(default)]
    pub video_codec: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CameraDiagnostics {
    pub alive: bool,
    pub api_ready: bool,
    pub detail: String,
}

const DIAGNOSTIC_LINES: usize = 24;

pub struct Go2Rtc {
    child: Child,
    transcoders: Vec<LocalTranscoder>,
    config_path: PathBuf,
    diagnostics: Arc<Mutex<VecDeque<String>>>,
    proxy: LoopbackProxy,
    api_authorization: String,
    pub port: u16,
    rtsp_port: u16,
}

struct LocalTranscoder {
    id: String,
    child: Child,
}

struct LocalWebrtcStreams {
    primary: String,
    fallback: Option<String>,
    audio: String,
    mse: String,
}

#[derive(Clone, Copy)]
enum LocalVideoEncoder {
    VideoToolbox,
    X264,
}

impl Go2Rtc {
    pub fn start_for_camera(
        binary: &Path,
        camera: &CameraDevice,
        user_id: &str,
        pass_token: &str,
    ) -> Result<Self> {
        Self::start_for_cameras(binary, std::slice::from_ref(camera), user_id, pass_token)
    }

    pub fn start_for_cameras(
        binary: &Path,
        cameras: &[CameraDevice],
        user_id: &str,
        pass_token: &str,
    ) -> Result<Self> {
        if cameras.is_empty() {
            return Err(anyhow!("没有可用的摄像头"));
        }
        if user_id.is_empty() || pass_token.is_empty() {
            return Err(anyhow!("缺少小米账号 token，请重新登录"));
        }
        app_log::info(
            "Camera",
            format!(
                "准备本地取流：{} 路；{}",
                cameras.len(),
                cameras
                    .iter()
                    .map(|camera| format!(
                        "{} did={} model={} channel={}",
                        camera.name,
                        app_log::mask_id(&camera.did),
                        camera.model,
                        camera.channel
                    ))
                    .collect::<Vec<_>>()
                    .join("；")
            ),
        );
        // 摄像头只有在同一个局域网里才能直连取流，源不可达时 go2rtc 会先花
        // 5 秒等 UDP 超时，再把流登记成不存在，于是 ffmpeg 拿到 404 退出。
        // 这里提前判掉，省掉那一整轮空转，也能给出「不在同一网段」的明确原因。
        let reachable = local_source_reachable(cameras);
        if reachable.is_empty() {
            return Err(anyhow!(
                "电脑和摄像头不在同一局域网，无法建立本地通道：{}",
                cameras
                    .iter()
                    .map(|camera| format!(
                        "{}（{}）",
                        camera.name,
                        camera.ip.as_deref().unwrap_or("无地址")
                    ))
                    .collect::<Vec<_>>()
                    .join("；")
            ));
        }
        let cameras = reachable.as_slice();
        let ffmpeg = local_transcode_ffmpeg();
        if let Some(path) = ffmpeg.as_deref() {
            let encoder = detect_local_video_encoder(path);
            app_log::info(
                "Camera",
                format!(
                    "本地视频将转码为 H.264 以避开摄像头 HEVC 解码卡顿：{} encoder={}",
                    path.display(),
                    encoder.name()
                ),
            );
            match Self::start_with_transcoders(binary, cameras, user_id, pass_token, path, encoder)
            {
                Ok(runtime) => return Ok(runtime),
                Err(error) => app_log::warn(
                    "Camera",
                    format!("本地 H.264 转码通道启动失败，回退到原始编码：{error:#}"),
                ),
            }
        } else if local_transcode_requested() {
            app_log::warn(
                "Camera",
                "未找到可用的本地 H.264 转码器，继续使用摄像头原始编码",
            );
        } else {
            app_log::info(
                "Camera",
                "本地视频直接使用摄像头原始编码，优先通过 WebRTC 硬解；如需兼容可设置 MIHOME_LOCAL_CODEC=h264",
            );
        }
        let yaml = cameras_yaml(cameras, user_id, pass_token, false)?;
        Self::start_with_yaml(binary, "cameras", &yaml)
    }

    fn start_with_transcoders(
        binary: &Path,
        cameras: &[CameraDevice],
        user_id: &str,
        pass_token: &str,
        ffmpeg: &Path,
        encoder: LocalVideoEncoder,
    ) -> Result<Self> {
        let yaml = cameras_yaml(cameras, user_id, pass_token, true)?;
        let grid = cameras.len() > 1;
        let startup_started = Instant::now();
        let mut runtime = Self::start_with_yaml(binary, "cameras", &yaml)?;
        let rtsp_port = runtime.rtsp_port;
        let rtsp_url = |id: &str| format!("rtsp://127.0.0.1:{rtsp_port}/{}", url_component(id));
        wait_for_tcp_listener(rtsp_port, Duration::from_secs(3))
            .context("等待内置 RTSP 服务就绪失败")?;
        let diagnostics = Arc::clone(&runtime.diagnostics);
        for camera in cameras {
            let id = safe_id(&camera.did);
            let input = format!("{}?video", runtime.rtsp_url(&format!("{id}-raw")));
            let output = runtime.rtsp_url(&id);
            let args = local_transcode_args(&input, &output, encoder, grid);
            let mut child = spawn_local_transcoder(ffmpeg, &args, &id)?;
            if let Some(stderr) = child.stderr.take() {
                spawn_diagnostic_reader(stderr, Arc::clone(&diagnostics), format!("ffmpeg-{id}"));
            }
            app_log::info(
                "ffmpeg",
                format!(
                    "本地转码进程已启动：pid={} encoder={} input={} output={}",
                    child.id(),
                    encoder.name(),
                    input,
                    output
                ),
            );
            runtime.transcoders.push(LocalTranscoder { id, child });
        }
        app_log::info(
            "Camera",
            if local_prefers_native_transport() {
                "本地播放优先使用摄像头原生编码，H.264 作为自动回退"
            } else {
                "本地播放优先使用低延迟 H.264，绕过 WebKit HEVC 解码停摆"
            },
        );

        // go2rtc cannot negotiate a null stream until its RTSP producer has
        // published at least one packet. Waiting here avoids a predictable
        // "streams: unknown error" fallback to the camera-native HEVC path.
        let mut deadline = Instant::now() + Duration::from_secs(6);
        let mut ready = vec![false; runtime.transcoders.len()];
        let mut retried = vec![false; runtime.transcoders.len()];
        // In a grid one unreachable camera must not push the other tiles back
        // to the camera-native HEVC path, so a camera whose transcoder fails
        // twice is given up on its own and the rest continue.
        let mut failed = vec![false; runtime.transcoders.len()];
        while Instant::now() < deadline {
            for (index, transcoder) in runtime.transcoders.iter_mut().enumerate() {
                if failed[index] {
                    continue;
                }
                if let Some(status) = transcoder.child.try_wait()? {
                    if retried[index] {
                        if !grid {
                            return Err(anyhow!(
                                "本地 H.264 转码重试后仍提前退出：id={} status={status}",
                                transcoder.id
                            ));
                        }
                        failed[index] = true;
                        app_log::warn(
                            "ffmpeg",
                            format!(
                                "本地 H.264 转码重试后仍提前退出，宫格中跳过这一路：id={} status={status}",
                                transcoder.id
                            ),
                        );
                        continue;
                    }
                    retried[index] = true;
                    ready[index] = false;
                    app_log::warn(
                        "ffmpeg",
                        format!(
                            "本地 H.264 转码在就绪前退出，将在完整窗口内重试一次：id={} status={status}",
                            transcoder.id
                        ),
                    );

                    let input = format!("{}?video", rtsp_url(&format!("{}-raw", transcoder.id)));
                    let output = rtsp_url(&transcoder.id);
                    let args = local_transcode_args(&input, &output, encoder, grid);
                    let mut child = spawn_local_transcoder(ffmpeg, &args, &transcoder.id)?;
                    if let Some(stderr) = child.stderr.take() {
                        spawn_diagnostic_reader(
                            stderr,
                            Arc::clone(&diagnostics),
                            format!("ffmpeg-{}", transcoder.id),
                        );
                    }
                    app_log::info(
                        "ffmpeg",
                        format!(
                            "本地转码进程已重新启动：pid={} encoder={} input={} output={}",
                            child.id(),
                            encoder.name(),
                            input,
                            output
                        ),
                    );
                    transcoder.child = child;
                    deadline = deadline.max(Instant::now() + Duration::from_secs(6));
                }
            }
            for (index, transcoder) in runtime.transcoders.iter().enumerate() {
                if !ready[index] && !failed[index] && runtime.producer_ready(&transcoder.id) {
                    ready[index] = true;
                }
            }
            if failed.iter().all(|failed| *failed) {
                return Err(anyhow!("本地 H.264 转码全部提前退出"));
            }
            if ready
                .iter()
                .zip(&failed)
                .all(|(ready, failed)| *ready || *failed)
            {
                app_log::info(
                    "Camera",
                    format!(
                        "本地 H.264 转码通道已就绪：count={} elapsed={}ms",
                        ready.len(),
                        startup_started.elapsed().as_millis()
                    ),
                );
                return Ok(runtime);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let pending = runtime
            .transcoders
            .iter()
            .zip(&ready)
            .filter(|(_, ready)| !**ready)
            .map(|(transcoder, _)| transcoder.id.as_str())
            .collect::<Vec<_>>()
            .join(",");
        if grid && ready.iter().any(|ready| *ready) {
            // Slow cameras keep their transcoder running and may still come
            // up; their tiles report the stall instead of failing the grid.
            app_log::warn(
                "Camera",
                format!(
                    "本地宫格部分 H.264 通道 6 秒内未就绪，先显示已就绪画面：ready={}/{} pending={pending}",
                    ready.iter().filter(|ready| **ready).count(),
                    ready.len()
                ),
            );
            return Ok(runtime);
        }
        Err(anyhow!("本地 H.264 转码通道在 6 秒内没有产出：{pending}"))
    }

    /// 用于本地 HLS 验收。source 是 go2rtc 的源表达式，例如 exec:ffmpeg ...。
    pub fn start_with_source(binary: &Path, id: &str, source: &str) -> Result<Self> {
        let yaml = format!("streams:\n  {}: {}\n", yaml_string(id), yaml_string(source));
        Self::start_with_yaml(binary, id, &yaml)
    }

    /// Starts an empty stream that will be published through go2rtc's RTSP server.
    pub fn start_for_ingest(binary: &Path, id: &str) -> Result<Self> {
        Self::start_for_ingest_streams(binary, &[id])
    }

    /// Starts multiple empty streams for independently published media tracks.
    pub fn start_for_ingest_streams(binary: &Path, ids: &[&str]) -> Result<Self> {
        let streams = ids
            .iter()
            .map(|id| format!("  {}: null\n", yaml_string(id)))
            .collect::<String>();
        let yaml = format!("streams:\n{streams}");
        let id = ids.first().ok_or_else(|| anyhow!("没有要启动的取流通道"))?;
        Self::start_with_yaml(binary, id, &yaml)
    }

    fn start_with_yaml(binary: &Path, id: &str, streams_yaml: &str) -> Result<Self> {
        if !binary.exists() {
            return Err(anyhow!("找不到 go2rtc：{}", binary.display()));
        }
        let ports = free_ports(3)?;
        let port = ports[0];
        let rtsp_port = ports[1];
        let webrtc_port = ports[2];
        let username = format!("mihome-{}", random_secret(8));
        let password = random_secret(32);
        let api_authorization = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
        );
        cleanup_stale_configs();
        let config_path = std::env::temp_dir().join(format!(
            "mihome-go2rtc-{}-{}.yaml",
            std::process::id(),
            port
        ));
        let api_yaml = go2rtc_config(
            port,
            rtsp_port,
            webrtc_port,
            streams_yaml,
            go2rtc_log_level(),
            &username,
            &password,
        );
        write_private(&config_path, &api_yaml)?;

        let started = Instant::now();
        let mut child = spawn_supervised(binary, &config_path)
            .with_context(|| format!("启动 go2rtc 失败：{}", binary.display()))?;
        app_log::info(
            "go2rtc",
            format!(
                "进程已启动：{} pid={} api=127.0.0.1:{} rtsp=127.0.0.1:{} webrtc=127.0.0.1:{}",
                binary.display(),
                child.id(),
                port,
                rtsp_port,
                webrtc_port
            ),
        );
        let diagnostics = Arc::new(Mutex::new(VecDeque::with_capacity(DIAGNOSTIC_LINES)));
        if let Some(stderr) = child.stderr.take() {
            spawn_diagnostic_reader(stderr, Arc::clone(&diagnostics), id.to_string());
        }
        if !wait_port(port, Duration::from_secs(5))
            || !wait_port(rtsp_port, Duration::from_millis(1500))
            || !wait_port(webrtc_port, Duration::from_millis(1500))
        {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&config_path);
            app_log::error(
                "go2rtc",
                format!("内置取流服务端口未就绪：api={port} rtsp={rtsp_port} webrtc={webrtc_port}"),
            );
            return Err(anyhow!(
                "go2rtc 的 API、RTSP 或 WebRTC 端口没有在 5 秒内就绪"
            ));
        }
        let proxy = LoopbackProxy::start(port, &username, &password).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&config_path);
        })?;
        let runtime = Self {
            child,
            transcoders: Vec::new(),
            config_path: config_path.clone(),
            diagnostics,
            proxy,
            api_authorization,
            port,
            rtsp_port,
        };
        app_log::info(
            "go2rtc",
            format!(
                "API 已就绪：port={port} elapsed={}ms",
                started.elapsed().as_millis()
            ),
        );
        // go2rtc reads the YAML once during startup. Keeping the file around
        // would leave the Xiaomi passToken on disk after a crash.
        if let Err(error) = fs::remove_file(&config_path) {
            app_log::warn(
                "go2rtc",
                format!("删除临时配置失败：{}：{error}", config_path.display()),
            );
        }
        Ok(runtime)
    }

    pub fn stream_url_for_did(&self, did: &str) -> String {
        self.stream_url(&safe_id(did))
    }

    pub fn webrtc_url_for_did(&self, did: &str) -> String {
        self.webrtc_url(&safe_id(did))
    }

    pub fn direct_webrtc_url_for_did(&self, did: &str) -> String {
        self.local_webrtc_streams(did).primary
    }

    pub fn fallback_webrtc_url_for_did(&self, did: &str) -> Option<String> {
        self.local_webrtc_streams(did).fallback
    }

    pub fn audio_webrtc_url_for_did(&self, did: &str) -> Option<String> {
        Some(self.local_webrtc_streams(did).audio)
    }

    pub fn video_codec_for_did(&self, did: &str) -> String {
        let id = safe_id(did);
        let has_transcoder = self
            .transcoders
            .iter()
            .any(|transcoder| transcoder.id == id);
        if has_transcoder && !local_prefers_native_transport() {
            "h264".to_string()
        } else {
            "native".to_string()
        }
    }

    pub fn mse_webrtc_url_for_did(&self, did: &str) -> String {
        self.local_webrtc_streams(did).mse
    }

    fn local_webrtc_streams(&self, did: &str) -> LocalWebrtcStreams {
        let id = safe_id(did);
        let has_transcoder = self
            .transcoders
            .iter()
            .any(|transcoder| transcoder.id == id);
        let stream_ids =
            local_webrtc_stream_ids(&id, has_transcoder, local_prefers_native_transport());
        LocalWebrtcStreams {
            primary: self.webrtc_url(&stream_ids.primary),
            fallback: stream_ids
                .fallback
                .as_deref()
                .map(|stream_id| self.webrtc_url(stream_id)),
            audio: self.webrtc_url(&stream_ids.audio),
            mse: self.webrtc_url(&stream_ids.mse),
        }
    }

    pub fn webrtc_url(&self, id: &str) -> String {
        self.proxy
            .websocket_url(&format!("api/ws?src={}", url_component(id)))
    }

    pub fn rtsp_url(&self, id: &str) -> String {
        format!("rtsp://127.0.0.1:{}/{}", self.rtsp_port, url_component(id))
    }

    pub fn wait_for_producer(&self, id: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.producer_ready(id) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(anyhow!("go2rtc 没有在 {timeout:?} 内收到 RTSP 推流"))
    }

    pub fn producer_ready(&self, id: &str) -> bool {
        self.has_producer(id).unwrap_or(false)
    }

    fn has_producer(&self, id: &str) -> Result<bool> {
        let address = format!("127.0.0.1:{}", self.port);
        let mut stream = TcpStream::connect_timeout(
            &address
                .parse()
                .map_err(|_| anyhow!("无效地址：{address}"))?,
            Duration::from_millis(500),
        )?;
        stream.set_read_timeout(Some(Duration::from_millis(800)))?;
        stream.set_write_timeout(Some(Duration::from_millis(500)))?;
        write!(
            stream,
            "GET /api/streams HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nConnection: close\r\n\r\n",
            self.api_authorization
        )?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        let response = String::from_utf8_lossy(&response);
        let body = response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .unwrap_or_default();
        let streams: serde_json::Value = serde_json::from_str(body)?;
        Ok(streams
            .get(id)
            .and_then(|stream| stream.get("producers"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|producers| !producers.is_empty()))
    }

    pub fn stream_url(&self, id: &str) -> String {
        self.proxy
            .http_url(&format!("api/stream.m3u8?src={}&mp4", url_component(id)))
    }

    pub fn is_alive(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    pub fn diagnostics(&mut self) -> CameraDiagnostics {
        let alive = self.is_alive();
        let api_ready = alive
            && TcpStream::connect_timeout(
                &format!("127.0.0.1:{}", self.proxy.port())
                    .parse()
                    .expect("loopback"),
                Duration::from_millis(300),
            )
            .is_ok();
        let recent = self
            .diagnostics
            .lock()
            .map(|lines| {
                lines
                    .iter()
                    .rev()
                    .find(|line| diagnostic_is_relevant(line))
                    .cloned()
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let diagnostics = CameraDiagnostics {
            alive,
            api_ready,
            detail: explain_go2rtc_error(&recent),
        };
        app_log::warn(
            "Camera",
            format!(
                "本地取流诊断：alive={} api_ready={} detail={}",
                diagnostics.alive, diagnostics.api_ready, diagnostics.detail
            ),
        );
        diagnostics
    }
}

fn spawn_local_transcoder(ffmpeg: &Path, args: &[String], id: &str) -> Result<Child> {
    Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("启动本地 H.264 转码失败（id={id}）：{}", ffmpeg.display()))
}

/// 本机是不是和摄像头处在同一个局域网。
///
/// go2rtc 的 xiaomi 源要先跟摄像头做一次 UDP 直连握手。电脑换了网络（例如
/// 从家里的 192.168.31.x 换到外面的 10.2.19.x）之后，摄像头的局域网地址就
/// 只是云端记下的历史值，握手包发出去没有任何回应，go2rtc 等满超时后把这个
/// 流登记成不存在，ffmpeg 于是拿到 404 退出。这一整轮大约十几秒，前端还会
/// 无限重试，界面因此卡死。
///
/// 这里只比较网段，不去 ping 摄像头：摄像头可能对 ICMP 不作回应，但同网段
/// 时仍然可以正常取流，用 ping 判断会误杀正常场景。
fn local_source_reachable(cameras: &[CameraDevice]) -> Vec<CameraDevice> {
    // 拿不到本机网段时不做筛选，交回给 go2rtc 按原逻辑处理，避免误伤。
    let Some(networks) = local_ipv4_networks() else {
        return cameras.to_vec();
    };
    cameras
        .iter()
        .filter(|camera| match camera.ip.as_deref() {
            None => false,
            Some(ip) => ipv4_in_networks(ip, &networks),
        })
        .cloned()
        .collect()
}

pub fn mark_local_reachability(cameras: &mut [CameraDevice]) {
    let networks = local_ipv4_networks();
    apply_local_reachability(cameras, networks.as_deref());
}

fn apply_local_reachability(cameras: &mut [CameraDevice], networks: Option<&[(u32, u32)]>) {
    for camera in cameras {
        camera.local_reachable = match (camera.online, camera.ip.as_deref(), networks) {
            (true, Some(ip), Some(nets)) => ipv4_in_networks(ip, nets),
            _ => false,
        };
    }
}

/// 地址是否落在给定网段内。非 IPv4 的取值放行，交给 go2rtc 自己判断。
fn ipv4_in_networks(ip: &str, networks: &[(u32, u32)]) -> bool {
    let Some(address) = parse_ipv4(ip) else {
        return true;
    };
    networks
        .iter()
        .any(|(network, mask)| address & mask == *network)
}

/// 读出本机所有 IPv4 网段（网络地址 + 掩码）。读不到时返回 None。
fn local_ipv4_networks() -> Option<Vec<(u32, u32)>> {
    let output = Command::new("ifconfig").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut networks = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        // 形如：inet 10.2.19.188 netmask 0xfffffc00 broadcast 10.2.19.255
        let Some(rest) = line.strip_prefix("inet ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(ip) = parts.next().and_then(parse_ipv4) else {
            continue;
        };
        let Some(mask) = parts
            .nth(1)
            .and_then(|value| value.strip_prefix("0x"))
            .and_then(|value| u32::from_str_radix(value, 16).ok())
        else {
            continue;
        };
        if ip == u32::from_be_bytes([127, 0, 0, 1]) || mask == 0 {
            continue;
        }
        networks.push((ip & mask, mask));
    }
    if networks.is_empty() {
        None
    } else {
        Some(networks)
    }
}

fn parse_ipv4(text: &str) -> Option<u32> {
    let mut octets = [0u8; 4];
    let mut count = 0;
    for part in text.split('.') {
        if count == 4 {
            return None;
        }
        octets[count] = part.parse().ok()?;
        count += 1;
    }
    (count == 4).then(|| u32::from_be_bytes(octets))
}

fn wait_for_tcp_listener(port: u16, timeout: Duration) -> Result<()> {
    let address = format!("127.0.0.1:{port}");
    let socket = address
        .parse()
        .with_context(|| format!("解析本地监听地址失败：{address}"))?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(&socket, Duration::from_millis(100)).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!("本地端口在 {timeout:?} 内没有监听：{address}"))
}

fn go2rtc_config(
    api_port: u16,
    rtsp_port: u16,
    webrtc_port: u16,
    streams_yaml: &str,
    log_level: &str,
    username: &str,
    password: &str,
) -> String {
    let username = yaml_string(username);
    let password = yaml_string(password);
    // The Tauri page has a different origin from the loopback API. go2rtc only
    // disables its same-origin WebSocket check when this value is "*".
    format!(
        "api:\n  listen: \"127.0.0.1:{api_port}\"\n  username: {username}\n  password: {password}\n  local_auth: true\n  origin: \"*\"\n  allow_paths: [\"/api/streams\", \"/api/ws\", \"/api/stream.m3u8\", \"/api/hls/playlist.m3u8\", \"/api/hls/segment.ts\", \"/api/hls/init.mp4\", \"/api/hls/segment.m4s\"]\nrtsp:\n  listen: \"127.0.0.1:{rtsp_port}\"\nwebrtc:\n  listen: \"127.0.0.1:{webrtc_port}\"\nlog:\n  level: {log_level}\n{streams_yaml}"
    )
}

fn random_secret(length: usize) -> String {
    let mut bytes = vec![0u8; length.div_ceil(2)];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut value = hex::encode(bytes);
    value.truncate(length);
    value
}

fn go2rtc_log_level() -> &'static str {
    match std::env::var("MIHOME_LOG_LEVEL")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "trace" => "trace",
        "debug" => "debug",
        "warn" | "warning" => "warning",
        "error" => "error",
        _ => "info",
    }
}

/// Keeps go2rtc tied to the desktop process. The watcher reads our stdin pipe;
/// when the pipe closes because MiHome exits or crashes, it terminates go2rtc.
fn spawn_supervised(binary: &Path, config_path: &Path) -> std::io::Result<Child> {
    #[cfg(unix)]
    {
        const SUPERVISOR: &str = r#"
child=
cleanup() {
  [ -n "$child" ] && kill "$child" 2>/dev/null || true
  [ -n "$child" ] && wait "$child" 2>/dev/null || true
}
trap cleanup TERM INT HUP
"$1" -c "$2" </dev/null &
child=$!
while IFS= read -r _; do :; done
cleanup
exit 0
"#;
        Command::new("/bin/sh")
            .arg("-c")
            .arg(SUPERVISOR)
            .arg("mihome-go2rtc-supervisor")
            .arg(binary)
            .arg(config_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
    }
    #[cfg(not(unix))]
    {
        Command::new(binary)
            .arg("-c")
            .arg(config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
    }
}

fn local_transcode_requested() -> bool {
    !matches!(
        std::env::var("MIHOME_LOCAL_CODEC")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "direct" | "copy" | "source" | "0" | "false"
    )
}

fn local_transcode_ffmpeg() -> Option<PathBuf> {
    if !local_transcode_requested() {
        return None;
    }
    let ffmpeg = crate::media::find_ffmpeg().ok()?;
    let output = Command::new(&ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
        .ok()?;
    let encoders = String::from_utf8_lossy(&output.stdout);
    if encoders.contains("libx264") || encoders.contains("h264_videotoolbox") {
        Some(ffmpeg)
    } else {
        app_log::warn(
            "ffmpeg",
            format!(
                "本地转码器缺少 libx264/h264_videotoolbox，继续使用原始编码：{}",
                ffmpeg.display()
            ),
        );
        None
    }
}

fn cameras_yaml(
    cameras: &[CameraDevice],
    user_id: &str,
    pass_token: &str,
    transcode: bool,
) -> Result<String> {
    let mut streams = String::new();
    for camera in cameras {
        let ip = camera
            .ip
            .as_deref()
            .filter(|ip| !ip.is_empty())
            .ok_or_else(|| anyhow!("{} 没有 localip，无法局域网取流", camera.name))?;
        let source = format!(
            "xiaomi://{}:cn@{}?did={}&model={}&subtype={}&channel={}",
            user_id,
            ip,
            physical_did(camera),
            camera.model,
            local_stream_subtype(),
            camera.channel
        );
        let id = safe_id(&camera.did);
        match transcode {
            true => {
                let raw_id = format!("{id}-raw");
                streams.push_str(&format!(
                    "  {}: {}\n  {}: null\n",
                    yaml_string(&raw_id),
                    yaml_string(&source),
                    yaml_string(&id)
                ));
            }
            false => {
                streams.push_str(&format!(
                    "  {}: {}\n",
                    yaml_string(&id),
                    yaml_string(&source)
                ));
            }
        }
    }
    let yaml = format!(
        "xiaomi:\n  {}: {}\nstreams:\n{}",
        yaml_string(user_id),
        yaml_string(pass_token),
        streams
    );
    Ok(yaml)
}

fn physical_did(camera: &CameraDevice) -> &str {
    if camera.physical_did.is_empty() {
        &camera.did
    } else {
        &camera.physical_did
    }
}

fn local_stream_subtype() -> String {
    let requested = std::env::var("MIHOME_LOCAL_SUBTYPE")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match requested.as_str() {
        "auto" | "sd" | "hd" => requested,
        "0" | "1" | "2" | "3" | "4" | "5" => requested,
        _ => "sd".to_string(),
    }
}

pub fn local_prefers_mse() -> bool {
    matches!(
        std::env::var("MIHOME_LOCAL_TRANSPORT")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "mse"
    )
}

fn local_prefers_native_transport() -> bool {
    let transport = std::env::var("MIHOME_LOCAL_TRANSPORT")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(transport.as_str(), "native" | "raw" | "hevc") {
        return true;
    }
    matches!(
        std::env::var("MIHOME_LOCAL_PREFER_NATIVE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn local_webrtc_stream_ids(
    id: &str,
    has_transcoder: bool,
    prefer_native: bool,
) -> LocalWebrtcStreams {
    if !has_transcoder {
        return LocalWebrtcStreams {
            primary: id.to_string(),
            fallback: None,
            audio: id.to_string(),
            mse: id.to_string(),
        };
    }
    let raw = format!("{id}-raw");
    LocalWebrtcStreams {
        primary: if prefer_native {
            raw.clone()
        } else {
            id.to_string()
        },
        // A WebRTC restart must not silently fall back from H.264 to HEVC.
        // The default H.264 path therefore falls through to H.264 MSE instead.
        fallback: prefer_native.then(|| id.to_string()),
        // Audio always stays on the native source because the H.264 stream is
        // deliberately video-only.
        audio: raw,
        // MSE needs the stable H.264 timeline.
        mse: id.to_string(),
    }
}

impl LocalVideoEncoder {
    fn name(self) -> &'static str {
        match self {
            Self::VideoToolbox => "h264_videotoolbox",
            Self::X264 => "libx264",
        }
    }

    fn args(self, grid: bool) -> Vec<String> {
        let (bitrate, maxrate, bufsize) = if grid {
            ("800k", "1200k", "600k")
        } else {
            ("2M", "3M", "1M")
        };
        let common = [
            "-g",
            "10",
            "-bf",
            "0",
            "-profile:v",
            "high",
            "-level:v",
            "4.2",
            "-pix_fmt:v",
            "yuv420p",
            "-b:v",
            bitrate,
            "-maxrate",
            maxrate,
            "-bufsize",
            bufsize,
        ];
        let encoder = match self {
            Self::VideoToolbox => vec![
                "-c:v",
                "h264_videotoolbox",
                "-realtime",
                "true",
                "-allow_sw",
                "0",
            ],
            Self::X264 => vec![
                "-c:v",
                "libx264",
                "-preset:v",
                "superfast",
                "-tune:v",
                "zerolatency",
            ],
        };
        encoder
            .into_iter()
            .chain(common)
            .map(str::to_string)
            .collect()
    }
}

fn detect_local_video_encoder(ffmpeg: &Path) -> LocalVideoEncoder {
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output();
    let encoders = output
        .as_ref()
        .map(|output| String::from_utf8_lossy(&output.stdout))
        .unwrap_or_default();
    let requested = std::env::var("MIHOME_LOCAL_ENCODER")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let encoder = choose_local_video_encoder(&encoders, &requested);
    match encoder {
        LocalVideoEncoder::X264 => {
            if !encoders.contains("libx264") {
                app_log::warn("ffmpeg", "本地视频请求 libx264，但当前 ffmpeg 不支持");
            }
            app_log::info(
                "ffmpeg",
                "本地视频默认使用 libx264 零延迟软件编码，避免硬件转码队列周期性积压",
            );
        }
        LocalVideoEncoder::VideoToolbox => {
            if !encoders.contains("h264_videotoolbox") {
                app_log::warn("ffmpeg", "本地视频请求 VideoToolbox，但当前 ffmpeg 不支持");
            }
            app_log::info("ffmpeg", "本地视频使用 VideoToolbox 硬件 H.264 编码");
        }
    }
    if let Err(error) = output {
        app_log::warn(
            "ffmpeg",
            format!("无法读取本地编码器列表，按可用编码器回退：{error}"),
        );
    }
    encoder
}

fn choose_local_video_encoder(encoders: &str, requested: &str) -> LocalVideoEncoder {
    let has_x264 = encoders.contains("libx264");
    let has_videotoolbox = encoders.contains("h264_videotoolbox");
    match requested {
        "videotoolbox" | "video-toolbox" | "hardware" | "vt" if has_videotoolbox => {
            LocalVideoEncoder::VideoToolbox
        }
        "x264" | "libx264" | "software" if has_x264 => LocalVideoEncoder::X264,
        _ if has_x264 => LocalVideoEncoder::X264,
        _ if has_videotoolbox => LocalVideoEncoder::VideoToolbox,
        _ => LocalVideoEncoder::X264,
    }
}

/// Grid tiles are a few hundred pixels wide, and a 3×3 local grid runs nine
/// decoders plus nine encoders at once. Grid streams are capped at 960 px and
/// 15 fps, which roughly halves the per-stream CPU cost and keeps the WebView
/// within its hardware H.264 decode budget; a single camera keeps 1080p/20 fps.
fn local_transcode_args(
    input: &str,
    output: &str,
    encoder: LocalVideoEncoder,
    grid: bool,
) -> Vec<String> {
    let (max_width, fps) = if grid { (960, "15") } else { (1920, "20") };
    let filter = format!(r"scale=min({max_width}\,iw):-2:flags=fast_bilinear,fps={fps}");
    let mut args = vec![
        "-hide_banner",
        "-loglevel",
        "warning",
        // The source often delivers a 2960x1666 HEVC frame at ~20 fps. Cap the
        // WebView-facing stream at 1080p so software HEVC decode does not feed
        // an unnecessarily expensive H.264 encoder.
        "-fflags",
        "+genpts+nobuffer+flush_packets",
        "-flags",
        "low_delay",
        "-analyzeduration",
        "0",
        "-probesize",
        "64k",
        "-rtsp_transport",
        "tcp",
        "-i",
        input,
        "-map",
        "0:v:0",
        "-an",
        "-vf",
        // Xiaomi's RTP clock can jump forward after a decode gap. Rebuilding a
        // fixed-rate timeline prevents MSE from seeing multi-second holes and
        // trying to seek/catch up forever.
        filter.as_str(),
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    args.extend(encoder.args(grid));
    args.extend(
        [
            "-tag:v",
            "avc1",
            "-vsync",
            "cfr",
            "-r",
            fps,
            "-max_delay",
            "0",
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-flush_packets",
            "1",
            "-avioflags",
            "direct",
            "-rtsp_transport",
            "tcp",
            "-f",
            "rtsp",
            output,
        ]
        .into_iter()
        .map(str::to_string),
    );
    args
}

fn spawn_diagnostic_reader(
    stderr: impl Read + Send + 'static,
    diagnostics: Arc<Mutex<VecDeque<String>>>,
    id: String,
) {
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let line = sanitize_diagnostic_line(&line);
            if line.is_empty() {
                continue;
            }
            if diagnostic_is_relevant(&line) {
                app_log::info("go2rtc", format!("{id}: {line}"));
            } else {
                app_log::debug("go2rtc", format!("{id}: {line}"));
            }
            if let Ok(mut lines) = diagnostics.lock() {
                if lines.len() == DIAGNOSTIC_LINES {
                    lines.pop_front();
                }
                lines.push_back(line);
            }
        }
    });
}

fn sanitize_diagnostic_line(line: &str) -> String {
    line.split_whitespace()
        .map(|part| {
            let lower = part.to_ascii_lowercase();
            if lower.contains("xiaomi://")
                || lower.contains("client_private=")
                || lower.contains("client_public=")
                || lower.contains("device_public=")
                || lower.contains("sign=")
                || lower.contains("\"sign\"")
                || lower.contains("\"public_key\"")
                || lower.contains("\"app_pubkey\"")
                || part.starts_with("V1:")
            {
                "<已隐藏>"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(600)
        .collect()
}

fn diagnostic_is_relevant(line: &str) -> bool {
    line.contains("error=")
        || line.contains("xiaomi:")
        || line.contains("miss:")
        || line.contains("cs2:")
}

fn explain_go2rtc_error(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    if lower.contains("i/o timeout") || lower.contains("timed out") {
        if lower.contains("read media") {
            "本地通道握手成功，但摄像头未返回媒体数据。请退出米家 App 中该摄像头的直播后重试；若仍失败，可切换远程通道。".to_string()
        } else if lower.contains("read command") || lower.contains("auth") {
            "摄像头没有响应认证请求。请退出米家 App 中该摄像头的直播后重试。".to_string()
        } else {
            "连接摄像头本地通道超时。请确认 Mac 与摄像头处于同一局域网后重试。".to_string()
        }
    } else if lower.contains("no video") || lower.contains("no media") {
        "摄像头已连接，但当前没有可用的视频流。请确认摄像头未被其他设备占用后重试。".to_string()
    } else if lower.contains("auth") || lower.contains("unauthorized") || lower.contains("sign") {
        "本地取流认证失败。请退出应用后重新扫码登录，再重试。".to_string()
    } else if lower.contains("unsupported") {
        "当前摄像头型号或传输方式不受内置取流服务支持，请切换到远程通道。".to_string()
    } else if lower.contains("connection refused")
        || lower.contains("no route")
        || lower.contains("network is down")
    {
        "无法连接摄像头本地端口。请检查 Mac 与摄像头是否在同一局域网。".to_string()
    } else {
        "本地取流服务仍在等待摄像头响应，暂未收到视频数据。请确认摄像头未被其他设备占用，或切换到远程画面。".to_string()
    }
}

fn cleanup_stale_configs() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(60))
        .unwrap_or(std::time::UNIX_EPOCH);
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("mihome-go2rtc-") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map(|modified| modified < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl Drop for Go2Rtc {
    fn drop(&mut self) {
        app_log::info("go2rtc", "正在停止内置取流服务");
        for transcoder in &mut self.transcoders {
            let _ = transcoder.child.kill();
            let _ = transcoder.child.wait();
        }
        self.transcoders.clear();
        // Closing the supervisor's stdin asks it to terminate go2rtc and wait
        // for the child. Fall back to a hard kill if cleanup does not finish.
        drop(self.child.stdin.take());
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let status = self.child.wait();
        app_log::info("go2rtc", format!("内置取流服务已停止：{status:?}"));
        let _ = fs::remove_file(&self.config_path);
    }
}

pub fn find_binary() -> Result<PathBuf> {
    let allow_unverified = std::env::var_os("MIHOME_ALLOW_UNVERIFIED_GO2RTC").is_some();
    if let Ok(path) = std::env::var("MIHOME_GO2RTC") {
        let path = PathBuf::from(path);
        if path.exists() {
            if !allow_unverified {
                verify_go2rtc(&path)?;
            }
            return Ok(path);
        }
    }
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Library/Application Support/MiHome/go2rtc"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(Path::to_path_buf);
        for _ in 0..6 {
            let Some(current) = dir else { break };
            roots.push(current.join("helpers/go2rtc/go2rtc"));
            roots.push(current.join("helpers/go2rtc"));
            roots.push(current.join("go2rtc"));
            roots.push(current.join("Resources/go2rtc"));
            roots.push(current.join("Resources/helpers/go2rtc/go2rtc"));
            dir = current.parent().map(Path::to_path_buf);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.join("helpers/go2rtc/go2rtc"));
        roots.push(cwd.join("helpers/go2rtc"));
    }
    if let Ok(paths) = std::env::var("PATH") {
        for dir in paths.split(':') {
            roots.push(PathBuf::from(dir).join("go2rtc"));
        }
    }
    let mut verification_error = None;
    for path in roots.into_iter().filter(|path| path.is_file()) {
        if allow_unverified {
            app_log::warn(
                "go2rtc",
                format!("使用未校验的内置程序：{}", path.display()),
            );
            return Ok(path);
        }
        match verify_go2rtc(&path) {
            Ok(()) => {
                app_log::info("go2rtc", format!("完整性校验通过：{}", path.display()));
                return Ok(path);
            }
            Err(error) => verification_error = Some(error),
        }
    }
    if let Some(error) = verification_error {
        return Err(error.context(
            "没有找到通过完整性校验的 go2rtc 1.9.15；可用 helpers/go2rtc/fetch.sh 重新准备，\
             或显式设置 MIHOME_ALLOW_UNVERIFIED_GO2RTC=1 使用自定义版本",
        ));
    }
    Err(anyhow!(
        "找不到 go2rtc。运行 helpers/go2rtc/fetch.sh 或设置 MIHOME_GO2RTC"
    ))
}

pub fn verify_go2rtc(path: &Path) -> Result<()> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("读取 go2rtc 文件信息失败：{}", path.display()))?;
    let fingerprint = binary_fingerprint(path, &metadata);
    let verified = VERIFIED_BINARIES.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    if verified
        .lock()
        .map(|cache| cache.contains(&fingerprint))
        .unwrap_or(false)
    {
        return Ok(());
    }

    let actual = sha256_file(path)?;
    let expected = expected_go2rtc_hashes();
    if !expected.contains(&actual.as_str()) {
        if signed_app_bundle_contains(path) {
            app_log::warn(
                "go2rtc",
                format!(
                    "go2rtc 已由签名应用包封装，跳过上游 SHA256 固定值校验：{}",
                    path.display()
                ),
            );
            if let Ok(mut cache) = verified.lock() {
                cache.insert(fingerprint);
            }
            return Ok(());
        }
        return Err(anyhow!(
            "go2rtc SHA256 不匹配：期望固定版本 1.9.15，实际 {actual}（{}）",
            path.display()
        ));
    }
    if let Ok(mut cache) = verified.lock() {
        cache.insert(fingerprint);
    }
    Ok(())
}

fn signed_app_bundle_contains(path: &Path) -> bool {
    let Some(bundle) = app_bundle_for_path(path) else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        let bundle_check = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(bundle)
            .output();
        if bundle_check
            .as_ref()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return true;
        }
        // macOS Finder 自定义图标（Icon\r）或标签会给外层 .app 写入 com.apple.FinderInfo，
        // 导致整包 --deep --strict 报错，但同包 Contents/MacOS/go2rtc 自身签名仍完好。
        let same_sidecar = std::env::current_exe()
            .ok()
            .is_some_and(|exe| is_same_bundle_sidecar(path, &exe));
        if same_sidecar {
            if let Ok(output) = Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict"])
                .arg(path)
                .output()
            {
                if output.status.success() {
                    app_log::warn(
                        "go2rtc",
                        format!(
                            "应用包外层校验未通过（可能存在自定义图标或 Finder 标签），已直接通过内置 go2rtc 签名校验：{}",
                            path.display()
                        ),
                    );
                    return true;
                }
                let detail = String::from_utf8_lossy(&output.stderr);
                app_log::warn(
                    "go2rtc",
                    format!(
                        "内置 go2rtc 签名校验失败：{}（{}）",
                        path.display(),
                        detail.trim()
                    ),
                );
            }
        }
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bundle;
        false
    }
}

fn is_same_bundle_sidecar(path: &Path, current_exe: &Path) -> bool {
    let resolved_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved_exe = fs::canonicalize(current_exe).unwrap_or_else(|_| current_exe.to_path_buf());
    let Some(path_bundle) = app_bundle_for_path(&resolved_path) else {
        return false;
    };
    let Some(exe_bundle) = app_bundle_for_path(&resolved_exe) else {
        return false;
    };
    path_bundle == exe_bundle
        && resolved_path.parent().is_some()
        && resolved_path.parent() == resolved_exe.parent()
}

fn app_bundle_for_path(path: &Path) -> Option<&Path> {
    path.ancestors().find(|candidate| {
        candidate
            .extension()
            .is_some_and(|extension| extension == "app")
    })
}

fn binary_fingerprint(path: &Path, metadata: &fs::Metadata) -> VerifiedBinary {
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        VerifiedBinary {
            path: path.to_path_buf(),
            len: metadata.len(),
            modified_ns,
            changed_ns: i128::from(metadata.ctime()) * 1_000_000_000
                + i128::from(metadata.ctime_nsec()),
            inode: metadata.ino(),
            device: metadata.dev(),
        }
    }
    #[cfg(not(unix))]
    {
        VerifiedBinary {
            path: path.to_path_buf(),
            len: metadata.len(),
            modified_ns,
            changed_ns: 0,
            inode: 0,
            device: 0,
        }
    }
}

fn expected_go2rtc_hashes() -> &'static [&'static str] {
    #[cfg(target_arch = "x86_64")]
    {
        return &[GO2RTC_AMD64_SHA256, GO2RTC_UNIVERSAL_SHA256];
    }
    #[cfg(target_arch = "aarch64")]
    {
        return &[GO2RTC_ARM64_SHA256, GO2RTC_UNIVERSAL_SHA256];
    }
    #[allow(unreachable_code)]
    &[]
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("打开 go2rtc 失败：{}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn camera_from_raw(
    did: String,
    name: String,
    model: String,
    online: bool,
    raw: &serde_json::Value,
) -> Option<CameraDevice> {
    if !looks_like_camera(&model) {
        return None;
    }
    let ip = raw
        .get("localip")
        .or_else(|| raw.get("local_ip"))
        .or_else(|| raw.get("ip"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let subtype = raw
        .get("camera_subtype")
        .or_else(|| raw.get("subtype"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("hd")
        .to_string();
    let channel_count = camera_channel_count(&model, raw);
    let channel = raw
        .get("channel")
        .and_then(serde_json::Value::as_u64)
        .map(go2rtc_channel)
        .unwrap_or(0);
    let spec_type = raw
        .get("spec_type")
        .or_else(|| raw.get("specType"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Some(CameraDevice {
        physical_did: did.clone(),
        did,
        name,
        model,
        ip,
        online,
        subtype,
        channel,
        channel_count,
        spec_type,
        local_reachable: false,
    })
}

/// 双摄在协议里是一台设备加两个视频通道。这里按通道拆成独立条目，
/// 用 `{did}:ch{n}` 与单摄的裸 did 区分；单摄保持原样。
pub fn expand_camera_channels(camera: CameraDevice) -> Vec<CameraDevice> {
    if camera.channel_count <= 1 {
        return vec![camera];
    }
    let physical = if camera.physical_did.is_empty() {
        camera.did.clone()
    } else {
        camera.physical_did.clone()
    };
    (0..camera.channel_count)
        .map(|channel| CameraDevice {
            did: format!("{physical}:ch{channel}"),
            physical_did: physical.clone(),
            channel,
            channel_count: camera.channel_count,
            ..camera.clone()
        })
        .collect()
}

fn go2rtc_channel(raw_channel: u64) -> u32 {
    // Xiaomi device lists use channel 1 for the primary lens. go2rtc treats
    // zero/empty as the primary stream and any non-zero value as the secondary
    // lens (videoquality2), so the primary must be normalized to 0.
    if raw_channel <= 1 {
        0
    } else {
        raw_channel.min(u32::MAX as u64) as u32
    }
}

fn looks_like_camera(model: &str) -> bool {
    model.starts_with("chuangmi.camera.")
        || model.starts_with("isa.camera.")
        || model.contains(".camera.")
        || model.contains("ipc")
}

fn safe_id(value: &str) -> String {
    let id: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if id.is_empty() {
        "camera".to_string()
    } else {
        id
    }
}

fn url_component(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn yaml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{:04X}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

fn write_private(path: &Path, content: &str) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("写入配置失败：{}", path.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn free_ports(count: usize) -> Result<Vec<u16>> {
    let mut listeners = Vec::with_capacity(count);
    for _ in 0..count {
        listeners.push(TcpListener::bind("127.0.0.1:0").context("申请本地端口失败")?);
    }
    let ports = listeners
        .iter()
        .map(|listener| listener.local_addr().map(|addr| addr.port()))
        .collect::<std::io::Result<Vec<_>>>()?;
    drop(listeners);
    Ok(ports)
}

fn wait_port(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}").parse().expect("loopback"),
            Duration::from_millis(200),
        )
        .is_ok()
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_escapes_tokens() {
        assert_eq!(yaml_string("a:b\"c"), "\"a:b\\\"c\"");
        assert_eq!(yaml_string("a\r\t\u{7f}"), "\"a\\r\\t\\u007F\"");
    }

    #[cfg(unix)]
    #[test]
    fn supervised_child_is_tied_to_the_parent_pipe() {
        let mut child =
            spawn_supervised(Path::new("/bin/sh"), Path::new("sleep 30")).expect("supervisor");
        std::thread::sleep(Duration::from_millis(100));
        assert!(child.try_wait().expect("poll supervisor").is_none());

        drop(child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if child.try_wait().expect("poll supervisor").is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        panic!("supervisor did not stop after stdin closed");
    }

    #[test]
    fn stream_id_is_safe() {
        assert_eq!(safe_id("12/34"), "1234");
        assert_eq!(url_component("a b"), "a%20b");
    }

    #[test]
    fn non_camera_is_filtered() {
        assert!(camera_from_raw(
            "1".into(),
            "灯".into(),
            "yeelink.light.lamp4".into(),
            true,
            &serde_json::json!({})
        )
        .is_none());
        assert!(camera_from_raw(
            "2".into(),
            "摄像头".into(),
            "chuangmi.camera.046c04".into(),
            true,
            &serde_json::json!({"localip": "192.168.1.8"})
        )
        .is_some());
    }

    #[test]
    fn maps_xiaomi_primary_channel_to_go2rtc_channel_zero() {
        let camera = camera_from_raw(
            "2".into(),
            "摄像头".into(),
            "chuangmi.camera.069a01".into(),
            true,
            &serde_json::json!({"localip": "192.168.31.150"}),
        )
        .unwrap();
        assert_eq!(camera.channel, 0);

        let camera = camera_from_raw(
            "2".into(),
            "摄像头".into(),
            "chuangmi.camera.069a01".into(),
            true,
            &serde_json::json!({"localip": "192.168.31.150", "channel": 1}),
        )
        .unwrap();
        assert_eq!(camera.channel, 0);
        assert_eq!(go2rtc_channel(2), 2);
    }

    #[test]
    fn camera_config_uses_primary_channel() {
        let camera = CameraDevice {
            did: "1178828157".into(),
            physical_did: "1178828157".into(),
            name: "摄像头".into(),
            model: "chuangmi.camera.069a01".into(),
            ip: Some("192.168.31.150".into()),
            online: true,
            subtype: "hd".into(),
            channel: 0,
            channel_count: 1,
            spec_type: None,
            local_reachable: false,
        };
        let yaml = cameras_yaml(&[camera], "20373857", "secret", false).unwrap();
        assert!(yaml.contains("channel=0"));
        assert!(!yaml.contains("channel=1"));
        assert!(yaml.contains("subtype=sd"));
    }

    #[test]
    fn dual_lens_models_expand_into_two_channels() {
        let camera = camera_from_raw(
            "1053392676".into(),
            "CW500 双摄".into(),
            "isa.camera.hlmax".into(),
            true,
            &serde_json::json!({"localip": "192.168.31.150"}),
        )
        .unwrap();
        assert_eq!(camera.channel_count, 2);
        let lenses = expand_camera_channels(camera);
        assert_eq!(lenses.len(), 2);
        assert_eq!(lenses[0].did, "1053392676:ch0");
        assert_eq!(lenses[1].did, "1053392676:ch1");
        assert_eq!(lenses[0].physical_did, "1053392676");
        assert_eq!(lenses[1].physical_did, "1053392676");
        assert_eq!(lenses[0].channel, 0);
        assert_eq!(lenses[1].channel, 1);
    }

    #[test]
    fn single_lens_model_keeps_bare_did() {
        let camera = camera_from_raw(
            "1053392676".into(),
            "C400".into(),
            "chuangmi.camera.039a04".into(),
            true,
            &serde_json::json!({"localip": "192.168.31.150"}),
        )
        .unwrap();
        let lenses = expand_camera_channels(camera);
        assert_eq!(lenses.len(), 1);
        assert_eq!(lenses[0].did, "1053392676");
        assert_eq!(lenses[0].channel_count, 1);
    }

    #[test]
    fn known_dual_model_ignores_a_reported_single_channel() {
        let camera = camera_from_raw(
            "42".into(),
            "CW500 双摄".into(),
            "isa.camera.hlmax".into(),
            true,
            &serde_json::json!({"localip": "192.168.31.150", "channel_count": 1}),
        )
        .unwrap();
        assert_eq!(camera.channel_count, 2);
    }

    #[test]
    fn cloud_channel_count_wins_over_the_model_table() {
        let camera = camera_from_raw(
            "42".into(),
            "未知多摄".into(),
            "chuangmi.camera.999z99".into(),
            true,
            &serde_json::json!({"localip": "192.168.31.150", "channel_count": 3}),
        )
        .unwrap();
        assert_eq!(camera.channel_count, 3);
        assert_eq!(expand_camera_channels(camera).len(), 3);
    }

    #[test]
    fn dual_lens_config_creates_two_distinct_streams() {
        let camera = CameraDevice {
            did: "1178828157".into(),
            physical_did: "1178828157".into(),
            name: "摄像头".into(),
            model: "isa.camera.hlmax".into(),
            ip: Some("192.168.31.150".into()),
            online: true,
            subtype: "hd".into(),
            channel: 0,
            channel_count: 2,
            spec_type: None,
            local_reachable: false,
        };
        let lenses = expand_camera_channels(camera);
        let yaml = cameras_yaml(&lenses, "20373857", "secret", false).unwrap();
        assert!(yaml.contains("\"1178828157ch0\""));
        assert!(yaml.contains("\"1178828157ch1\""));
        assert!(yaml.contains("channel=0"));
        assert!(yaml.contains("channel=1"));
    }

    #[test]
    fn dual_lens_second_channel_uses_physical_did_and_channel_one() {
        let camera = CameraDevice {
            did: "1178828157:ch1".into(),
            physical_did: "1178828157".into(),
            name: "摄像头".into(),
            model: "isa.camera.hlmax".into(),
            ip: Some("192.168.31.150".into()),
            online: true,
            subtype: "hd".into(),
            channel: 1,
            channel_count: 2,
            spec_type: None,
            local_reachable: false,
        };
        let yaml = cameras_yaml(&[camera], "20373857", "secret", false).unwrap();
        assert!(yaml.contains("did=1178828157&"));
        assert!(yaml.contains("channel=1"));
        assert!(yaml.contains("\"1178828157ch1\""));
        assert!(!yaml.contains("did=1178828157:ch1"));
    }

    fn camera_at(ip: Option<&str>) -> CameraDevice {
        CameraDevice {
            did: "1053392676".into(),
            physical_did: "1053392676".into(),
            name: "摄像头".into(),
            model: "chuangmi.camera.039a01".into(),
            ip: ip.map(str::to_string),
            online: true,
            subtype: "hd".into(),
            channel: 0,
            channel_count: 1,
            spec_type: None,
            local_reachable: false,
        }
    }

    #[test]
    fn apply_local_reachability_marks_same_subnet_online_cameras() {
        let mut cameras = vec![
            camera_at(Some("192.168.31.150")),
            camera_at(Some("192.168.5.20")),
            camera_at(None),
        ];
        cameras[0].online = true;
        cameras[1].online = true;
        let nets = [(
            u32::from_be_bytes([192, 168, 31, 0]),
            u32::from_be_bytes([255, 255, 255, 0]),
        )];
        apply_local_reachability(&mut cameras, Some(&nets));
        assert!(cameras[0].local_reachable);
        assert!(!cameras[1].local_reachable);
        assert!(!cameras[2].local_reachable);
    }

    #[test]
    fn parse_ipv4_reads_dotted_quad() {
        assert_eq!(
            parse_ipv4("192.168.31.186"),
            Some(u32::from_be_bytes([192, 168, 31, 186]))
        );
        assert_eq!(
            parse_ipv4("10.2.19.188"),
            Some(u32::from_be_bytes([10, 2, 19, 188]))
        );
        assert_eq!(parse_ipv4("192.168.31"), None);
        assert_eq!(parse_ipv4("192.168.31.1.2"), None);
        assert_eq!(parse_ipv4("192.168.31.999"), None);
        assert_eq!(parse_ipv4(""), None);
    }

    // 摄像头在家里的 192.168.31.x，本机却在办公网 10.2.19.x，
    // 这种情况必须判成不可达，否则 go2rtc 会白等一轮 UDP 超时。
    #[test]
    fn ipv4_network_match_rejects_other_subnets() {
        let mask = 0xffff_ff00u32;
        let office = vec![(parse_ipv4("10.2.19.0").unwrap() & mask, mask)];
        assert!(!ipv4_in_networks("192.168.31.186", &office));
        assert!(ipv4_in_networks("10.2.19.50", &office));

        // 两个网段都在时，两台摄像头都能直连。
        let both = vec![
            (parse_ipv4("10.2.19.0").unwrap() & mask, mask),
            (parse_ipv4("192.168.31.0").unwrap() & mask, mask),
        ];
        assert!(ipv4_in_networks("192.168.31.186", &both));
        assert!(ipv4_in_networks("10.2.19.50", &both));

        // /22 的办公网要能覆盖 10.2.19.188 这类地址。
        let wide = vec![(
            parse_ipv4("10.2.16.0").unwrap() & 0xffff_fc00u32,
            0xffff_fc00u32,
        )];
        assert!(ipv4_in_networks("10.2.19.188", &wide));
        assert!(!ipv4_in_networks("10.2.24.1", &wide));
    }

    #[test]
    fn local_source_reachable_drops_cameras_without_address() {
        // 用本机实际网段构造一个可达地址，避免测试依赖运行机器的网络配置。
        let (reachable_ip, expected) = match local_ipv4_networks().as_deref() {
            // 本机网段读不到时不做筛选，全部放行，避免误伤正常场景。
            None => ("10.2.19.50".to_string(), 2),
            // 读到了但一个网段都没有：除了缺地址的，其余都会被筛掉。
            Some([]) => ("10.2.19.50".to_string(), 0),
            Some([(network, _), ..]) => (std::net::Ipv4Addr::from(*network | 1).to_string(), 1),
        };
        let cameras = vec![camera_at(Some(&reachable_ip)), camera_at(None)];
        let reachable = local_source_reachable(&cameras);
        assert_eq!(reachable.len(), expected);
    }

    #[test]
    fn camera_config_uses_low_latency_h264_transcode_when_available() {
        let camera = CameraDevice {
            did: "1178828157".into(),
            physical_did: "1178828157".into(),
            name: "摄像头".into(),
            model: "chuangmi.camera.069a01".into(),
            ip: Some("192.168.31.150".into()),
            online: true,
            subtype: "hd".into(),
            channel: 0,
            channel_count: 1,
            spec_type: None,
            local_reachable: false,
        };
        let yaml = cameras_yaml(&[camera], "20373857", "secret", true).unwrap();
        assert!(yaml.contains("\"1178828157-raw\": \"xiaomi://"));
        assert!(yaml.contains("\"1178828157\": null"));
        assert!(yaml.contains("subtype=sd"));
    }

    #[test]
    fn local_transcode_uses_low_latency_h264() {
        let args = local_transcode_args(
            "rtsp://127.0.0.1:41002/camera-raw?video",
            "rtsp://127.0.0.1:41002/camera",
            LocalVideoEncoder::VideoToolbox,
            false,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-fflags +genpts+nobuffer+flush_packets"));
        assert!(joined.contains("-flags low_delay"));
        assert!(joined.contains("-c:v h264_videotoolbox"));
        assert!(joined.contains("-realtime true"));
        assert!(joined.contains("-allow_sw 0"));
        assert!(joined.contains(r"scale=min(1920\,iw):-2:flags=fast_bilinear,fps=20"));
        assert!(joined.contains("-g 10"));
        assert!(joined.contains("-b:v 2M -maxrate 3M -bufsize 1M"));
        assert!(joined.contains("-level:v 4.2"));
        assert!(joined.contains("-bf 0"));
        assert!(joined.contains("-vsync cfr -r 20"));
        assert!(joined.contains("-rtsp_transport tcp -i"));
        assert!(joined.contains("-f rtsp rtsp://127.0.0.1:41002/camera"));
    }

    #[test]
    fn local_transcode_keeps_a_low_latency_software_fallback() {
        let args = local_transcode_args(
            "rtsp://127.0.0.1:41002/camera-raw?video",
            "rtsp://127.0.0.1:41002/camera",
            LocalVideoEncoder::X264,
            false,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-c:v libx264"));
        assert!(joined.contains("-preset:v superfast"));
        assert!(joined.contains("-tune:v zerolatency"));
        assert!(joined.contains("-g 10"));
        assert!(joined.contains("-b:v 2M -maxrate 3M -bufsize 1M"));
        assert!(joined.contains("-bf 0"));
        assert!(joined.contains(r"scale=min(1920\,iw):-2:flags=fast_bilinear,fps=20"));
        assert!(joined.contains("-vsync cfr -r 20"));
    }

    #[test]
    fn local_grid_transcode_uses_a_lighter_profile() {
        let args = local_transcode_args(
            "rtsp://127.0.0.1:41002/camera-raw?video",
            "rtsp://127.0.0.1:41002/camera",
            LocalVideoEncoder::X264,
            true,
        );
        let joined = args.join(" ");
        assert!(joined.contains(r"scale=min(960\,iw):-2:flags=fast_bilinear,fps=15"));
        assert!(joined.contains("-b:v 800k -maxrate 1200k -bufsize 600k"));
        assert!(joined.contains("-vsync cfr -r 15"));
        assert!(joined.contains("-preset:v superfast"));
    }

    #[test]
    fn prefers_x264_zero_latency_by_default() {
        assert!(matches!(
            choose_local_video_encoder("libx264 h264_videotoolbox", ""),
            LocalVideoEncoder::X264
        ));
        assert!(matches!(
            choose_local_video_encoder("libx264 h264_videotoolbox", "hardware"),
            LocalVideoEncoder::VideoToolbox
        ));
        assert!(matches!(
            choose_local_video_encoder("h264_videotoolbox", "x264"),
            LocalVideoEncoder::VideoToolbox
        ));
    }

    #[test]
    fn local_webrtc_defaults_to_h264_and_keeps_native_audio() {
        let streams = local_webrtc_stream_ids("camera", true, false);
        assert_eq!(streams.primary, "camera");
        assert_eq!(streams.fallback, None);
        assert_eq!(streams.audio, "camera-raw");
        assert_eq!(streams.mse, "camera");
    }

    #[test]
    fn local_webrtc_can_opt_into_native_video_with_h264_fallback() {
        let streams = local_webrtc_stream_ids("camera", true, true);
        assert_eq!(streams.primary, "camera-raw");
        assert_eq!(streams.fallback.as_deref(), Some("camera"));
        assert_eq!(streams.audio, "camera-raw");
        assert_eq!(streams.mse, "camera");
    }

    #[test]
    fn local_webrtc_without_a_transcoder_uses_one_native_stream() {
        let streams = local_webrtc_stream_ids("camera", false, false);
        assert_eq!(streams.primary, "camera");
        assert_eq!(streams.fallback, None);
        assert_eq!(streams.audio, "camera");
        assert_eq!(streams.mse, "camera");
    }

    #[test]
    fn go2rtc_uses_distinct_api_rtsp_and_webrtc_ports() {
        let config = go2rtc_config(
            41001,
            41002,
            41003,
            "streams:\n  camera: null\n",
            "debug",
            "mihome-test",
            "secret",
        );
        assert!(config.contains("listen: \"127.0.0.1:41001\""));
        assert!(config.contains("rtsp:\n  listen: \"127.0.0.1:41002\""));
        assert!(config.contains("webrtc:\n  listen: \"127.0.0.1:41003\""));
        assert!(config.contains("username: \"mihome-test\""));
        assert!(config.contains("password: \"secret\""));
        assert!(config.contains("local_auth: true"));
        assert!(config.contains("origin: \"*\""));
        assert!(config.contains("allow_paths:"));
        assert!(config.contains("\"/api/ws\""));
        assert!(config.contains("\"/api/stream.m3u8\""));
        assert!(!config.contains("\"/api/config\""));
        assert!(config.contains("log:\n  level: debug"));
        assert!(config.contains("camera: null"));
    }

    #[test]
    fn rtsp_url_uses_the_rtsp_listener_port() {
        let child = Command::new("/bin/sleep").arg("1").spawn().unwrap();
        let proxy = LoopbackProxy::start(41001, "user", "password").unwrap();
        let expected_webrtc = proxy.websocket_url("api/ws?src=remote");
        let expected_stream = proxy.http_url("api/stream.m3u8?src=remote&mp4");
        let runtime = Go2Rtc {
            child,
            transcoders: Vec::new(),
            config_path: std::env::temp_dir().join("mihome-go2rtc-test.yaml"),
            diagnostics: Arc::new(Mutex::new(VecDeque::new())),
            proxy,
            api_authorization: "Basic dXNlcjpwYXNzd29yZA==".to_string(),
            port: 41001,
            rtsp_port: 41002,
        };
        assert_eq!(runtime.rtsp_url("remote"), "rtsp://127.0.0.1:41002/remote");
        assert_eq!(runtime.webrtc_url("remote"), expected_webrtc);
        assert_eq!(runtime.stream_url("remote"), expected_stream);
    }

    #[test]
    fn camera_stream_exposes_the_webrtc_endpoint_to_the_ui() {
        let stream = CameraStream {
            id: "camera-1".to_string(),
            url: "http://127.0.0.1:41001/api/stream.m3u8?src=camera-1&mp4".to_string(),
            webrtc_url: Some("ws://127.0.0.1:41001/api/ws?src=camera-1".to_string()),
            fallback_webrtc_url: None,
            audio_webrtc_url: None,
            mse_webrtc_url: None,
            host: "192.168.1.8".to_string(),
            prefer_mse: true,
            video_only: true,
            video_codec: "h264".to_string(),
        };
        let value = serde_json::to_value(stream).unwrap();
        assert_eq!(
            value.get("webrtc_url").and_then(serde_json::Value::as_str),
            Some("ws://127.0.0.1:41001/api/ws?src=camera-1")
        );
        assert_eq!(
            value.get("prefer_mse").and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            value.get("video_only").and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            value.get("video_codec").and_then(serde_json::Value::as_str),
            Some("h264")
        );
    }

    #[test]
    fn diagnostics_hide_credentials_and_explain_media_timeout() {
        let line = sanitize_diagnostic_line(
            "xiaomi://user:cn@192.168.31.150?client_private=secret error=cs2: read media: i/o timeout",
        );
        assert!(!line.contains("client_private=secret"));
        assert!(!line.contains("xiaomi://user"));
        assert!(explain_go2rtc_error(&line).contains("未返回媒体数据"));
        assert!(explain_go2rtc_error("miss: auth: invalid token").contains("认证失败"));
        assert!(explain_go2rtc_error("xiaomi: unsupported model").contains("不受内置取流服务支持"));
        let unknown = explain_go2rtc_error("unexpected internal packet state");
        assert!(unknown.contains("等待摄像头响应"));
        assert!(!unknown.contains("unexpected"));
    }

    #[test]
    fn hashes_files_and_rejects_unknown_go2rtc() {
        let path = std::env::temp_dir().join(format!(
            "mihome-go2rtc-hash-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(verify_go2rtc(&path).is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn finds_the_signed_app_bundle_that_contains_go2rtc() {
        let path = Path::new("/Applications/MiHome Mac.app/Contents/MacOS/go2rtc");
        assert_eq!(
            app_bundle_for_path(path),
            Some(Path::new("/Applications/MiHome Mac.app"))
        );
        assert_eq!(app_bundle_for_path(Path::new("/tmp/mihome/go2rtc")), None);
    }

    #[test]
    fn same_bundle_sidecar_requires_matching_app_and_macos_dir() {
        let exe = Path::new("/Applications/MiHome Mac.app/Contents/MacOS/mihome-mac");
        assert!(is_same_bundle_sidecar(
            Path::new("/Applications/MiHome Mac.app/Contents/MacOS/go2rtc"),
            exe
        ));
        assert!(!is_same_bundle_sidecar(
            Path::new("/Applications/Other.app/Contents/MacOS/go2rtc"),
            exe
        ));
        assert!(!is_same_bundle_sidecar(
            Path::new("/Applications/MiHome Mac.app/Contents/Resources/go2rtc"),
            exe
        ));
        assert!(!is_same_bundle_sidecar(Path::new("/tmp/go2rtc"), exe));
    }

    #[test]
    fn binary_fingerprint_changes_when_file_is_replaced() {
        let path = std::env::temp_dir().join(format!(
            "mihome-go2rtc-fingerprint-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&path, b"abc").unwrap();
        let first = binary_fingerprint(&path, &fs::metadata(&path).unwrap());
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&path, b"abd").unwrap();
        let second = binary_fingerprint(&path, &fs::metadata(&path).unwrap());
        assert_ne!(first, second);
        let _ = fs::remove_file(path);
    }
}
