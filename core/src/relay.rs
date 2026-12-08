//! Xiaomi CS2 relay handshake and the DRW transport carried over it.
//!
//! The relay path is deliberately used instead of direct hole punching: the target
//! deployment sits behind a symmetric NAT, and the vendor app falls back to the relay
//! as well. Every stage is unacknowledged UDP, so each one is retried.

use anyhow::{anyhow, Context, Result};
use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::logging as app_log;
use crate::pppp::*;

const SERVER_PORT: u16 = 32100;
const RELAY_PORT: u16 = 25000;
const DISCOVERY_REPEATS: usize = 4;
const SESSION_REPEATS: usize = 24;
const HELLO_ATTEMPTS: usize = 4;
const PORT_ATTEMPTS: usize = 4;
const JOIN_ATTEMPTS: usize = 6;
const COMMAND_QUEUE: usize = 64;
const MEDIA_QUEUE_MESSAGES: usize = 32;
const MEDIA_QUEUE_MAX_AGE: Duration = Duration::from_millis(750);

pub struct RelaySession {
    uid: Uid,
    servers: Vec<String>,
    socket: UdpSocket,
    relay: Option<SocketAddr>,
    session_token: Option<[u8; 4]>,
    local_ip: Option<std::net::Ipv4Addr>,
}

impl RelaySession {
    pub fn new(uid: Uid, servers: Vec<String>) -> Result<Self> {
        if servers.is_empty() {
            return Err(anyhow!("摄像头没有返回 rendezvous 服务器"));
        }
        let (socket, direct_ip) = create_direct_udp_socket().context("创建 UDP socket 失败")?;
        socket.set_read_timeout(Some(Duration::from_millis(300)))?;
        let local_ip = direct_ip.or_else(|| discover_local_ip(&servers[0]));
        Ok(Self {
            uid,
            servers,
            socket,
            relay: None,
            session_token: None,
            local_ip,
        })
    }

    fn uid_bytes(&self) -> [u8; UID_LEN] {
        self.uid.encode()
    }

    /// Establish the relay session. Consumes the handshake state and returns a live
    /// `PpppConnection` that owns the same UDP socket.
    pub fn connect(mut self, timeout: Duration) -> Result<PpppConnection> {
        let deadline = Instant::now() + timeout;
        let mut last_failure = "等待 relay 超时".to_string();
        let started = Instant::now();
        while Instant::now() < deadline {
            let candidates = match self.discover_relays(deadline) {
                Ok(value) if !value.is_empty() => value,
                Ok(_) => {
                    last_failure = "摄像头没有返回 relay 候选".to_string();
                    continue;
                }
                Err(error) => {
                    last_failure = error.to_string();
                    continue;
                }
            };
            let chosen = match self.greet_relays(&candidates, deadline) {
                Some(value) => value,
                None => {
                    last_failure = "relay 没有接受注册".to_string();
                    continue;
                }
            };
            app_log::info(
                "Relay",
                format!("发现 {} 个候选，已选择 {chosen}", candidates.len()),
            );
            if !self.allocate_session_port(chosen, deadline)? {
                last_failure = "relay 没有分配会话端口".to_string();
                continue;
            }
            if !self.await_device_join(deadline)? {
                last_failure = "摄像头没有加入 relay".to_string();
                continue;
            }
            let relay = self.relay.ok_or_else(|| anyhow!("relay 地址丢失"))?;
            let local_ip = self
                .local_ip
                .unwrap_or_else(|| std::net::Ipv4Addr::new(0, 0, 0, 0));
            let local = SocketAddr::from((local_ip, self.socket.local_addr()?.port()));
            app_log::info(
                "Relay",
                format!(
                    "设备加入完成：relay={relay} local={local} elapsed={}ms",
                    started.elapsed().as_millis()
                ),
            );
            return PpppConnection::start(self.socket, relay, local);
        }
        app_log::error(
            "Relay",
            format!(
                "Relay 建立失败：{last_failure} elapsed={}ms",
                started.elapsed().as_millis()
            ),
        );
        Err(anyhow!("建立 relay 失败：{last_failure}"))
    }

    fn send(&self, to: SocketAddr, kind: u8, payload: &[u8]) -> Result<()> {
        self.socket
            .send_to(&encode_frame(kind, payload), to)
            .with_context(|| format!("发送 PPPP 帧到 {to} 失败"))?;
        Ok(())
    }

    fn receive(&self, deadline: Instant) -> Option<(u8, Vec<u8>, SocketAddr)> {
        let mut buf = [0u8; 4096];
        loop {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = (deadline - now).min(Duration::from_millis(300));
            self.socket.set_read_timeout(Some(wait)).ok()?;
            match self.socket.recv_from(&mut buf) {
                Ok((len, from)) => {
                    if let Some((kind, payload)) = parse_frame(&buf[..len]) {
                        return Some((kind, payload.to_vec(), from));
                    }
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(_) => return None,
            }
        }
    }

    fn discover_relays(&self, deadline: Instant) -> Result<BTreeMap<SocketAddr, Vec<[u8; 4]>>> {
        let uid = self.uid_bytes();
        for server in &self.servers {
            let addr: SocketAddr = format!("{server}:{SERVER_PORT}")
                .parse()
                .with_context(|| format!("rendezvous 地址无效: {server}"))?;
            self.send(addr, MSG_LIST_REQ1, &uid)?;
        }
        let hard_stop = (Instant::now() + Duration::from_millis(2500)).min(deadline);
        // The first RLY_TO usually arrives in a few hundred milliseconds. Once one
        // relay answers, keep a short quiet window for other candidates instead of
        // burning the full 2.5 s on every camera open.
        let mut quiet_stop = hard_stop;
        let mut out: BTreeMap<SocketAddr, Vec<[u8; 4]>> = BTreeMap::new();
        while let Some((kind, payload, _)) = self.receive(quiet_stop) {
            if kind != MSG_RLY_TO || payload.len() < 20 {
                continue;
            }
            let addr = AddrBlock::decode(&payload, 0)?.socket_addr();
            let mut token = [0u8; 4];
            token.copy_from_slice(&payload[16..20]);
            let entry = out.entry(addr).or_default();
            if !entry.contains(&token) {
                entry.push(token);
            }
            quiet_stop = (Instant::now() + Duration::from_millis(600)).min(hard_stop);
        }
        Ok(out)
    }

    fn register(&self, addr: SocketAddr, tokens: &[[u8; 4]]) -> Result<()> {
        let uid = self.uid_bytes();
        for token in tokens {
            let mut body = Vec::with_capacity(28);
            body.extend_from_slice(token);
            body.extend_from_slice(&uid);
            body.extend_from_slice(&[0, 0, 0, 0]);
            for _ in 0..DISCOVERY_REPEATS {
                self.send(addr, MSG_RLY_PKT, &body)?;
            }
        }
        Ok(())
    }

    fn greet_relays(
        &mut self,
        candidates: &BTreeMap<SocketAddr, Vec<[u8; 4]>>,
        deadline: Instant,
    ) -> Option<SocketAddr> {
        for _ in 0..HELLO_ATTEMPTS {
            for (addr, tokens) in candidates {
                let _ = self.register(*addr, tokens);
            }
            for addr in candidates.keys() {
                let _ = self.send(*addr, MSG_RLY_HELLO, &[]);
            }
            let stop = (Instant::now() + Duration::from_millis(2500)).min(deadline);
            while let Some((kind, _, from)) = self.receive(stop) {
                if kind == MSG_RLY_HELLO_ACK {
                    return Some(SocketAddr::new(from.ip(), RELAY_PORT));
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        None
    }

    fn allocate_session_port(&mut self, chosen: SocketAddr, deadline: Instant) -> Result<bool> {
        for _ in 0..PORT_ATTEMPTS {
            self.send(chosen, MSG_RLY_PORT, &[])?;
            let stop = (Instant::now() + Duration::from_secs(2)).min(deadline);
            while let Some((kind, payload, _)) = self.receive(stop) {
                if kind == MSG_RLY_PORT_ACK && payload.len() >= 6 {
                    let mut token = [0u8; 4];
                    token.copy_from_slice(&payload[..4]);
                    self.session_token = Some(token);
                    let port = u16::from_be_bytes([payload[4], payload[5]]);
                    self.relay = Some(SocketAddr::new(chosen.ip(), port));
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn await_device_join(&self, deadline: Instant) -> Result<bool> {
        let relay = self.relay.ok_or_else(|| anyhow!("relay 地址丢失"))?;
        let token = self
            .session_token
            .ok_or_else(|| anyhow!("session token 丢失"))?;
        let uid = self.uid_bytes();
        let addr = AddrBlock::from_socket(relay)?.encode();
        let mut request = Vec::with_capacity(UID_LEN + ADDR_LEN + 4);
        request.extend_from_slice(&uid);
        request.extend_from_slice(&addr);
        request.extend_from_slice(&token);

        let mut keepalive = Vec::with_capacity(28);
        keepalive.extend_from_slice(&token);
        keepalive.extend_from_slice(&uid);
        keepalive.extend_from_slice(&[0, 0, 0, 0]);
        let keepalive = encode_frame(MSG_RLY_PKT, &keepalive);

        for _ in 0..JOIN_ATTEMPTS {
            if Instant::now() >= deadline {
                break;
            }
            for server in &self.servers {
                let target: SocketAddr = format!("{server}:{SERVER_PORT}").parse()?;
                self.send(target, MSG_RLY_REQ, &request)?;
            }
            for _ in 0..SESSION_REPEATS {
                self.socket.send_to(&keepalive, relay)?;
            }
            let stop = (Instant::now() + Duration::from_secs(2)).min(deadline);
            while let Some((kind, _, _from)) = self.receive(stop) {
                if kind == MSG_RLY_RDY {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

fn create_direct_udp_socket() -> std::io::Result<(UdpSocket, Option<std::net::Ipv4Addr>)> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    #[cfg(target_os = "macos")]
    if let Some((iface, ip)) = discover_physical_interface() {
        if bind_socket_to_interface(&socket, &iface) {
            app_log::info(
                "Relay",
                format!("已绑定物理直连网卡（绕过 VPN/TUN）：iface={iface} ip={ip}"),
            );
            return Ok((socket, Some(ip)));
        }
    }
    Ok((socket, None))
}

#[cfg(target_os = "macos")]
fn discover_physical_interface() -> Option<(String, std::net::Ipv4Addr)> {
    let output = std::process::Command::new("/sbin/ifconfig").output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_physical_interface(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(target_os = "macos", test))]
fn parse_physical_interface(ifconfig_output: &str) -> Option<(String, std::net::Ipv4Addr)> {
    let mut candidates: Vec<(u8, String, std::net::Ipv4Addr)> = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_eligible = false;
    let mut current_ip: Option<std::net::Ipv4Addr> = None;
    let mut current_inactive = false;

    let flush = |name: &mut Option<String>,
                 eligible: &mut bool,
                 ip: &mut Option<std::net::Ipv4Addr>,
                 inactive: &mut bool,
                 out: &mut Vec<(u8, String, std::net::Ipv4Addr)>| {
        if let (Some(iface), Some(addr)) = (name.take(), ip.take()) {
            if *eligible && !*inactive {
                let priority = if iface == "en0" {
                    0
                } else if iface.starts_with("en") {
                    1
                } else {
                    2
                };
                out.push((priority, iface, addr));
            }
        }
        *eligible = false;
        *inactive = false;
    };

    for line in ifconfig_output.lines() {
        if !line.starts_with([' ', '\t']) {
            flush(
                &mut current_name,
                &mut current_eligible,
                &mut current_ip,
                &mut current_inactive,
                &mut candidates,
            );
            if let Some((iface, rest)) = line.split_once(':') {
                let iface = iface.trim();
                let is_virtual = iface.starts_with("lo")
                    || iface.starts_with("utun")
                    || iface.starts_with("tun")
                    || iface.starts_with("tap")
                    || iface.starts_with("ppp")
                    || iface.starts_with("ipsec")
                    || iface.starts_with("gif")
                    || iface.starts_with("stf")
                    || iface.starts_with("awdl")
                    || iface.starts_with("llw")
                    || iface.starts_with("anpi")
                    || iface.starts_with("bridge")
                    || iface.starts_with("ap");
                let has_up = rest.contains("UP") && rest.contains("RUNNING");
                let is_p2p_or_lo = rest.contains("POINTOPOINT") || rest.contains("LOOPBACK");
                current_name = Some(iface.to_string());
                current_eligible = !is_virtual && has_up && !is_p2p_or_lo;
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed == "status: inactive" {
            current_inactive = true;
            continue;
        }
        if current_ip.is_none() {
            if let Some(rest) = trimmed.strip_prefix("inet ") {
                if let Some(ip_str) = rest.split_whitespace().next() {
                    if let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>() {
                        let [a, b, _, _] = ip.octets();
                        let is_fake_ip = a == 198 && (b == 18 || b == 19);
                        if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() && !is_fake_ip {
                            current_ip = Some(ip);
                        }
                    }
                }
            }
        }
    }
    flush(
        &mut current_name,
        &mut current_eligible,
        &mut current_ip,
        &mut current_inactive,
        &mut candidates,
    );

    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.into_iter().next().map(|(_, iface, ip)| (iface, ip))
}

#[cfg(target_os = "macos")]
fn bind_socket_to_interface(socket: &UdpSocket, iface: &str) -> bool {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;

    const IPPROTO_IP: i32 = 0;
    const IP_BOUND_IF: i32 = 25;

    extern "C" {
        fn if_nametoindex(ifname: *const std::ffi::c_char) -> u32;
        fn setsockopt(
            socket: i32,
            level: i32,
            name: i32,
            value: *const std::ffi::c_void,
            option_len: u32,
        ) -> i32;
    }

    let Ok(cname) = CString::new(iface) else {
        return false;
    };
    let index = unsafe { if_nametoindex(cname.as_ptr()) };
    if index == 0 {
        return false;
    }
    let rc = unsafe {
        setsockopt(
            socket.as_raw_fd(),
            IPPROTO_IP,
            IP_BOUND_IF,
            (&index as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    rc == 0
}

fn discover_local_ip(server: &str) -> Option<std::net::Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    let target: SocketAddr = format!("{server}:{SERVER_PORT}").parse().ok()?;
    socket.connect(target).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        _ => None,
    }
}

/// A live PPPP connection. The receive thread handles acknowledgements, keepalives
/// and the relay's 0x28 linking request even when nobody is reading media.
pub struct PpppConnection {
    socket: Arc<UdpSocket>,
    relay: SocketAddr,
    local: SocketAddr,
    running: Arc<AtomicBool>,
    seq: Mutex<u16>,
    commands: Mutex<Receiver<Vec<u8>>>,
    media: Arc<MediaQueue>,
}

struct MediaQueue {
    inner: Mutex<MediaQueueInner>,
    ready: Condvar,
}

#[derive(Default)]
struct MediaQueueInner {
    messages: VecDeque<MediaMessage>,
    discontinuity: bool,
}

struct MediaMessage {
    payload: Vec<u8>,
    video_keyframe: bool,
    queued_at: Instant,
}

impl MediaMessage {
    fn new(payload: Vec<u8>) -> Self {
        // MISS keeps codec id and frame flags in the clear prefix. The relay
        // only classifies messages so it can discard audio or stale video
        // without preventing the media thread from decrypting them later.
        let kind = payload
            .get(4..8)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .unwrap_or_default();
        let flags = payload
            .get(12..16)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .unwrap_or_default();
        Self {
            payload,
            video_keyframe: matches!(kind, 4 | 5) && flags & 1 != 0,
            queued_at: Instant::now(),
        }
    }

    fn is_video(&self) -> bool {
        self.payload
            .get(4..8)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .is_some_and(|kind| matches!(kind, 4 | 5))
    }
}

impl MediaQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(MediaQueueInner::default()),
            ready: Condvar::new(),
        }
    }

    /// Keep only the newest media. A slow ffmpeg must never make the UDP receive
    /// loop retain seconds of stale frames or stop acknowledging relay traffic.
    fn push(&self, message: Vec<u8>) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let before = inner.messages.len();
        let now = Instant::now();
        inner
            .messages
            .retain(|message| now.duration_since(message.queued_at) <= MEDIA_QUEUE_MAX_AGE);
        if inner.messages.len() != before {
            // The retention point may include the last decodable keyframe. Tell
            // the writer to wait for a fresh one instead of anchoring playback
            // to stale video from before the hiccup.
            inner.discontinuity = true;
        }
        if inner.messages.len() >= MEDIA_QUEUE_MESSAGES {
            // Audio can be discarded independently. Video is retained from the
            // newest keyframe so a full queue does not force a multi-second wait
            // for the camera's next I-frame.
            inner.messages.retain(MediaMessage::is_video);
        }
        if inner.messages.len() >= MEDIA_QUEUE_MESSAGES {
            if let Some(keyframe) = inner
                .messages
                .iter()
                .rposition(|message| message.video_keyframe)
            {
                if keyframe == 0 {
                    inner.messages.clear();
                    inner.discontinuity = true;
                } else {
                    inner.messages.drain(..keyframe);
                }
            } else {
                inner.messages.clear();
                inner.discontinuity = true;
            }
        }
        inner.messages.push_back(MediaMessage::new(message));
        self.ready.notify_one();
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<(Vec<u8>, bool, Duration)> {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().ok()?;
        loop {
            if let Some(message) = inner.messages.pop_front() {
                // Keep a discontinuity pending until a video packet consumes it.
                // Audio packets can arrive first; consuming the marker there
                // would let the video writer resume on a stale non-keyframe.
                let discontinuity = if message.is_video() {
                    std::mem::take(&mut inner.discontinuity)
                } else {
                    false
                };
                return Some((message.payload, discontinuity, message.queued_at.elapsed()));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, result) = self.ready.wait_timeout(inner, remaining).ok()?;
            inner = next;
            if result.timed_out() && inner.messages.is_empty() {
                return None;
            }
        }
    }
}

impl PpppConnection {
    fn start(socket: UdpSocket, relay: SocketAddr, local: SocketAddr) -> Result<Self> {
        let socket = Arc::new(socket);
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        let (command_tx, command_rx) = mpsc::sync_channel(COMMAND_QUEUE);
        let media = Arc::new(MediaQueue::new());
        let running = Arc::new(AtomicBool::new(true));
        let rx_socket = socket.clone();
        let rx_running = running.clone();
        let rx_local = local;
        let rx_relay = relay;
        let rx_media = Arc::clone(&media);
        thread::Builder::new()
            .name("pppp-rx".to_string())
            .spawn(move || {
                receive_loop(
                    rx_socket, rx_running, rx_relay, rx_local, command_tx, rx_media,
                )
            })
            .context("启动 PPPP 接收线程失败")?;
        Ok(Self {
            socket,
            relay,
            local,
            running,
            seq: Mutex::new(0),
            commands: Mutex::new(command_rx),
            media,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    pub fn relay_addr(&self) -> SocketAddr {
        self.relay
    }

    pub fn send_command(&self, command: u32, body: &[u8]) -> Result<()> {
        let mut message = Vec::with_capacity(8 + body.len());
        let total = 4 + body.len() as u32;
        message.extend_from_slice(&total.to_be_bytes());
        message.extend_from_slice(&command.to_be_bytes());
        message.extend_from_slice(body);

        let mut seq = self.seq.lock().map_err(|_| anyhow!("序号锁损坏"))?;
        let mut payload = Vec::with_capacity(4 + message.len());
        payload.extend_from_slice(&[0xD1, 0]);
        payload.extend_from_slice(&seq.to_be_bytes());
        payload.extend_from_slice(&message);
        *seq = seq.wrapping_add(1);
        drop(seq);

        self.socket
            .send_to(&encode_frame(MSG_DRW, &payload), self.relay)?;
        Ok(())
    }

    pub fn next_command(&self, timeout: Duration) -> Option<Vec<u8>> {
        self.commands.lock().ok()?.recv_timeout(timeout).ok()
    }

    pub fn next_media(&self, timeout: Duration) -> Option<(Vec<u8>, bool, Duration)> {
        self.media.pop_timeout(timeout)
    }
}

impl Drop for PpppConnection {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        let _ = self
            .socket
            .send_to(&encode_frame(MSG_CLOSE, &[]), self.relay);
    }
}

fn receive_loop(
    socket: Arc<UdpSocket>,
    running: Arc<AtomicBool>,
    relay: SocketAddr,
    local: SocketAddr,
    commands: SyncSender<Vec<u8>>,
    media: Arc<MediaQueue>,
) {
    let mut command_channel = DataChannel::new();
    let mut media_channel = DataChannel::new();
    let mut buf = vec![0u8; usize::from(u16::MAX) + FRAME_HEADER];
    while running.load(Ordering::SeqCst) {
        let (len, from) = match socket.recv_from(&mut buf) {
            Ok(value) => value,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(_) => break,
        };
        if from.ip() != relay.ip() {
            continue;
        }
        let Some((kind, payload)) = parse_frame(&buf[..len]) else {
            continue;
        };
        match kind {
            MSG_DRW => {
                if payload.len() < 4 || payload[0] != 0xD1 {
                    continue;
                }
                let channel = payload[1];
                let seq = u16::from_be_bytes([payload[2], payload[3]]);
                let _ = socket.send_to(
                    &encode_frame(MSG_DRW_ACK, &[0xD1, channel, 0, 1, payload[2], payload[3]]),
                    relay,
                );
                let target = match channel {
                    0 => &mut command_channel,
                    2 => &mut media_channel,
                    _ => continue,
                };
                if target.push(seq, &payload[4..]).is_err() {
                    running.store(false, Ordering::SeqCst);
                    break;
                }
                while let Some(message) = target.poll() {
                    if channel == 0 {
                        match commands.try_send(message) {
                            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
                            Err(TrySendError::Full(message)) => {
                                target.requeue(message);
                                break;
                            }
                        }
                    } else {
                        media.push(message);
                    }
                }
            }
            MSG_ALIVE => {
                let _ = socket.send_to(&encode_frame(MSG_ALIVE_ACK, &[]), relay);
            }
            MSG_MISS_SETUP => {
                if let Ok(reply) = miss_setup_reply(payload, local) {
                    let _ = socket.send_to(&encode_frame(MSG_MISS_SETUP, &reply), relay);
                }
            }
            MSG_CLOSE => break,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media_message(kind: u32, flags: u32) -> Vec<u8> {
        let mut message = vec![0_u8; 32];
        message[4..8].copy_from_slice(&kind.to_le_bytes());
        message[12..16].copy_from_slice(&flags.to_le_bytes());
        message
    }

    #[test]
    fn slow_media_consumer_keeps_only_the_live_edge() {
        let queue = MediaQueue::new();
        for index in 0..=MEDIA_QUEUE_MESSAGES {
            queue.push(vec![index as u8]);
        }

        let (message, discontinuity, queue_delay) = queue
            .pop_timeout(Duration::from_millis(10))
            .expect("live message");
        assert_eq!(message, vec![MEDIA_QUEUE_MESSAGES as u8]);
        assert!(!discontinuity);
        assert!(queue_delay < Duration::from_secs(1));
        assert!(queue.pop_timeout(Duration::from_millis(1)).is_none());
    }

    #[test]
    fn slow_media_consumer_keeps_the_newest_recoverable_keyframe() {
        let queue = MediaQueue::new();
        queue.push(media_message(5, 1));
        for _ in 0..10 {
            queue.push(media_message(5, 0));
        }
        for _ in 0..(MEDIA_QUEUE_MESSAGES - 11) {
            queue.push(media_message(1027, 0));
        }
        queue.push(media_message(5, 0));

        let (first, discontinuity, _) = queue
            .pop_timeout(Duration::from_millis(10))
            .expect("keyframe");
        assert_eq!(u32::from_le_bytes(first[12..16].try_into().unwrap()), 1);
        assert!(!discontinuity);
    }

    #[test]
    fn video_without_a_recoverable_keyframe_marks_a_discontinuity() {
        let queue = MediaQueue::new();
        for _ in 0..=MEDIA_QUEUE_MESSAGES {
            queue.push(media_message(5, 0));
        }

        let (_, discontinuity, _) = queue
            .pop_timeout(Duration::from_millis(10))
            .expect("latest video");
        assert!(discontinuity);
    }

    #[test]
    fn discontinuity_waits_for_the_next_video_packet() {
        let queue = MediaQueue::new();
        queue.push(media_message(1027, 0));
        {
            let mut inner = queue.inner.lock().unwrap();
            inner.discontinuity = true;
        }
        queue.push(media_message(5, 1));

        let (audio, discontinuity, _) =
            queue.pop_timeout(Duration::from_millis(10)).expect("audio");
        assert_eq!(u32::from_le_bytes(audio[4..8].try_into().unwrap()), 1027);
        assert!(!discontinuity);

        let (_, discontinuity, _) = queue.pop_timeout(Duration::from_millis(10)).expect("video");
        assert!(discontinuity);
    }

    #[test]
    fn media_timeout_is_not_reported_as_a_stream_gap() {
        let queue = MediaQueue::new();
        assert!(queue.pop_timeout(Duration::from_millis(1)).is_none());
        queue.push(vec![1]);
        let (message, discontinuity, _) = queue
            .pop_timeout(Duration::from_millis(10))
            .expect("message");
        assert_eq!(message, vec![1]);
        assert!(!discontinuity);
    }

    #[test]
    fn stale_media_is_discarded_instead_of_delaying_the_live_edge() {
        let queue = MediaQueue::new();
        queue.push(media_message(5, 1));
        {
            let mut inner = queue.inner.lock().unwrap();
            inner.messages[0].queued_at = Instant::now() - MEDIA_QUEUE_MAX_AGE;
        }
        queue.push(media_message(5, 0));

        let (message, discontinuity, queue_delay) = queue
            .pop_timeout(Duration::from_millis(10))
            .expect("fresh message");
        assert_eq!(u32::from_le_bytes(message[12..16].try_into().unwrap()), 0);
        assert!(discontinuity);
        assert!(queue_delay < MEDIA_QUEUE_MAX_AGE);
    }

    #[test]
    fn parse_physical_interface_skips_vpn_tun_and_picks_en0() {
        let sample = "\
lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
\tinet 127.0.0.1 netmask 0xff000000
utun4: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 9000
\tinet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tinet 192.168.5.7 netmask 0xffffff00 broadcast 192.168.5.255
\tstatus: active
";
        let picked = parse_physical_interface(sample).expect("physical interface");
        assert_eq!(picked.0, "en0");
        assert_eq!(picked.1, std::net::Ipv4Addr::new(192, 168, 5, 7));
    }
}
