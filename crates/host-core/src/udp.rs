//! The host's UDP side, written once: multi-session video/audio out (paced, with per-token NACK
//! history), mouse, NACK, ping and telemetry in. Only packets carrying an active session token *and*
//! coming from that session's TCP-authenticated peer IP are accepted.

use crate::log;
use crate::stats::{StageSampler, StageSummary};
use crate::telemetry::ClientTelemetry;
use anyhow::{Context, Result};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use uulan_core::net::now_us;
use uulan_core::proto::*;

const VIDEO_HEADER: usize = 24;
const FEC_HEADER: usize = 28;
const HISTORY: usize = 32;
pub const DEFAULT_PACE_MBPS: u64 = 750;
/// The Mac encoders hold new captures while more than this waits to be sent ([`Udp::backlog_us`];
/// `VideoEncoder.backlogLimitUs` in Swift): a slow link gets the freshest capture once it drains.
pub const BACKLOG_HOLD_US: u64 = 25_000;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FecMode {
    Off = 0,
    Xor = 1,
    Rs = 2,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketSize {
    Full,
    Small,
    Tiny,
}

impl PacketSize {
    pub fn from_mode(mode: u8) -> Option<Self> {
        match mode {
            0 => Some(Self::Full),
            1 => Some(Self::Small),
            2 => Some(Self::Tiny),
            _ => None,
        }
    }

    fn fragment(self) -> (usize, u8) {
        match self {
            Self::Full => (MAX_PAYLOAD, 0),
            Self::Small => (SMALL_PAYLOAD, VIDEO_F_SMALL),
            Self::Tiny => (TINY_PAYLOAD, VIDEO_F_TINY),
        }
    }
}

/// Per-session callbacks for input that arrives over UDP.
pub struct Handlers {
    pub mouse_move: Box<dyn Fn(u16, u16) + Send + Sync>,
    pub mouse_rel: Box<dyn Fn(i16, i16) + Send + Sync>,
    /// The client's UDP endpoint is known (first UdpHello, or it changed): it needs a keyframe.
    pub ready: Box<dyn Fn() + Send + Sync>,
    /// A telemetry report (sessions that granted F_TELEMETRY).
    pub telemetry: Box<dyn Fn(ClientTelemetry) + Send + Sync>,
}

struct Peer {
    allowed: Ipv4Addr,
    addr: Option<SocketAddr>,
    telemetry: bool,
    last_mouse_seq: u32,
    /// When the last packet of this session arrived (now_us).
    last_rx_us: u64,
    packet_size: PacketSize,
    fec_group: u8,
    fec_mode: FecMode,
    loopback_fast: bool,
    rtt_us: u64,
    handlers: Arc<Handlers>,
}

struct VideoJob {
    data: Vec<u8>,
    /// VIDEO_F_KEY, VIDEO_F_REGION.
    flags: u8,
    capture_us: u64,
    encode_done_us: u64,
    frame_id: u32,
    token: u32,
}

#[derive(Default)]
struct Queues {
    nacks: Vec<(u32, Vec<u16>, u32)>,
    audio: Vec<(Vec<u8>, u32)>,
    video: VecDeque<VideoJob>,
    gen: u64,
    wake: bool,
}

/// Cumulative counters (for logs and tests).
#[derive(Default)]
pub struct Stats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    pub retransmits: AtomicU64,
    /// NACKed fragments not resent because they just went out (RTX_DEDUPE_US, RTX_DEDUPE_MAX_US).
    pub retx_deduped: AtomicU64,
    pub fec_sent: AtomicU64,
    pub send_errors: AtomicU64,
    pub cap_to_tx_sum_us: AtomicU64,
    last_err_log_us: AtomicU64,
}

struct PendingMouse<H> {
    abs: Option<(u32, u16, u16, H)>,
    rel: Option<(u32, i32, i32, H)>,
}

impl<H> Default for PendingMouse<H> {
    fn default() -> Self {
        Self { abs: None, rel: None }
    }
}

impl<H> PendingMouse<H> {
    fn set_abs(&mut self, token: u32, x: u16, y: u16, h: H) {
        self.abs = Some((token, x, y, h));
    }

    fn add_rel(&mut self, token: u32, dx: i16, dy: i16, h: H) {
        match &mut self.rel {
            Some((tok, ax, ay, cur_h)) if *tok == token => {
                *ax = ax.saturating_add(dx as i32);
                *ay = ay.saturating_add(dy as i32);
                *cur_h = h;
            }
            _ => {
                self.rel = Some((token, dx as i32, dy as i32, h));
            }
        }
    }

    fn take(&mut self) -> (Option<(u32, u16, u16, H)>, Option<(u32, i32, i32, H)>) {
        (self.abs.take(), self.rel.take())
    }

    fn clear_token(&mut self, token: u32) {
        if self.abs.as_ref().is_some_and(|(t, _, _, _)| *t == token) {
            self.abs = None;
        }
        if self.rel.as_ref().is_some_and(|(t, _, _, _)| *t == token) {
            self.rel = None;
        }
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.abs = None;
        self.rel = None;
    }
}

/// What the sender did since the last `take_interval` (the metrics tick).
#[derive(Clone, Copy, Debug, Default)]
pub struct IntervalStats {
    pub frames: u64,
    pub bytes: u64,
    pub retransmits: u64,
    pub send_errors: u64,
    /// Encoder done -> first packet out.
    pub send_queue: StageSummary,
    /// First packet -> last packet of a frame (pacing).
    pub tx_pace: StageSummary,
    /// Capture -> first packet out.
    pub cap_to_tx: StageSummary,
}

#[derive(Default)]
struct Samplers {
    send_queue: StageSampler,
    tx_pace: StageSampler,
    cap_to_tx: StageSampler,
    base: [u64; 4],
}

pub struct Udp {
    sock: UdpSocket,
    pub port: u16,
    peers: RwLock<HashMap<u32, Peer>>,
    q: Mutex<Queues>,
    cv: Condvar,
    mouse_in: Mutex<PendingMouse<Arc<Handlers>>>,
    mouse_cv: Condvar,
    backlog: AtomicI64,
    pace_mbps: AtomicU64,
    audio_seq: AtomicU64,
    /// `close`d: the threads end (tests; a real host keeps its socket for the process).
    closed: AtomicBool,
    pub stats: Stats,
    samplers: Mutex<Samplers>,
}

/// A NACK for a fragment resent less than this long ago is a duplicate (several NACKs queued in
/// the viewer's Wi-Fi radio during a stall arrive together): don't send it again.
const RTX_DEDUPE_US: u64 = 5_000;
/// The same within the round trip the viewer reports, up to this: the resent fragment can't have
/// arrived yet.
const RTX_DEDUPE_MAX_US: u64 = 300_000;

#[cfg(windows)]
fn exclusive(s: &socket2::Socket) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{setsockopt, SOCKET, SOL_SOCKET, SO_EXCLUSIVEADDRUSE};
    let on = 1i32.to_ne_bytes();
    if unsafe { setsockopt(SOCKET(s.as_raw_socket() as usize), SOL_SOCKET, SO_EXCLUSIVEADDRUSE, Some(&on)) } != 0 {
        log(format!("udp: SO_EXCLUSIVEADDRUSE: {}", std::io::Error::last_os_error()));
    }
}

#[cfg(not(windows))]
fn exclusive(s: &socket2::Socket) {
    let _ = s.set_reuse_address(true);
}

#[derive(Clone, Copy)]
struct PeerTxInfo {
    to: SocketAddr,
    packet_size: PacketSize,
    fec_group: u8,
    fec_mode: FecMode,
    loopback_fast: bool,
}

impl Udp {
    pub fn bind(port: u16) -> Result<Arc<Udp>> {
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        exclusive(&s);
        let _ = s.set_send_buffer_size(4 << 20);
        let _ = s.set_recv_buffer_size(1 << 20);
        let _ = s.set_tos(0xB8);
        s.bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())
            .with_context(|| format!("UDP 端口 {port} 已被占用：另一个 uulan（或别的程序）正在用它，退出它后再打开「允许被控」"))?;
        let sock: UdpSocket = s.into();
        let port = sock.local_addr().map(|a| a.port()).unwrap_or(port);
        Ok(Arc::new(Udp {
            sock,
            port,
            peers: RwLock::new(HashMap::new()),
            q: Mutex::new(Queues::default()),
            cv: Condvar::new(),
            mouse_in: Mutex::new(PendingMouse::default()),
            mouse_cv: Condvar::new(),
            backlog: AtomicI64::new(0),
            pace_mbps: AtomicU64::new(DEFAULT_PACE_MBPS),
            audio_seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            stats: Stats::default(),
            samplers: Mutex::new(Samplers::default()),
        }))
    }

    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::Builder::new()
            .name("host-udp-rx".into())
            .spawn(move || me.recv_loop())
            .unwrap();
        let me = self.clone();
        std::thread::Builder::new()
            .name("host-udp-input".into())
            .spawn(move || me.input_loop())
            .unwrap();
        let me = self.clone();
        std::thread::Builder::new()
            .name("host-udp-tx".into())
            .spawn(move || {
                raise_priority();
                Sender::new(me).run()
            })
            .unwrap();
    }

    /// Ends the receive and send threads.
    pub fn close(&self) {
        self.closed.store(true, Relaxed);
        self.wake();
        self.mouse_cv.notify_all();
        if let Ok(s) = UdpSocket::bind(("127.0.0.1", 0)) {
            let _ = s.send_to(&[0], ("127.0.0.1", self.port));
        }
    }

    pub fn begin_session(&self, token: u32, ip: Ipv4Addr, telemetry: bool, h: Handlers) {
        self.peers.write().unwrap().insert(
            token,
            Peer {
                allowed: ip,
                addr: None,
                telemetry,
                last_mouse_seq: 0,
                last_rx_us: now_us(),
                packet_size: PacketSize::Full,
                fec_group: 0,
                fec_mode: FecMode::Off,
                loopback_fast: false,
                rtt_us: 0,
                handlers: Arc::new(h),
            },
        );
        self.mouse_in.lock().unwrap().clear_token(token);
        self.wake();
    }

    pub fn set_fec_group(&self, token: u32, group: u8) {
        if let Some(p) = self.peers.write().unwrap().get_mut(&token) {
            p.fec_group = group;
        }
    }

    pub fn set_fec_mode(&self, token: u32, mode: FecMode) {
        if let Some(p) = self.peers.write().unwrap().get_mut(&token) {
            p.fec_mode = mode;
        }
    }

    pub fn set_loopback_fast(&self, token: u32, fast: bool) {
        if let Some(p) = self.peers.write().unwrap().get_mut(&token) {
            p.loopback_fast = fast;
        }
    }

    /// T_SMALL_PACKETS of session `token`.
    pub fn set_packet_size(&self, token: u32, size: PacketSize) {
        if let Some(p) = self.peers.write().unwrap().get_mut(&token) {
            p.packet_size = size;
        }
    }

    pub fn end_session(&self, token: u32) {
        let removed = self.peers.write().unwrap().remove(&token).is_some();
        if !removed {
            return;
        }
        self.mouse_in.lock().unwrap().clear_token(token);
        let mut q = self.q.lock().unwrap();
        let mut dropped = 0i64;
        let mut i = 0;
        while i < q.video.len() {
            if q.video[i].token == token {
                if let Some(job) = q.video.remove(i) {
                    dropped += job.data.len() as i64;
                }
            } else {
                i += 1;
            }
        }
        q.nacks.retain(|(_, _, t)| *t != token);
        q.audio.retain(|(_, t)| *t != token);
        if dropped > 0 {
            self.backlog.fetch_sub(dropped, Relaxed);
        }
        q.gen += 1;
        q.wake = true;
        self.cv.notify_one();
    }

    /// How long the viewer of session `token` has sent nothing (None: not active).
    pub fn client_silence_us(&self, token: u32) -> Option<u64> {
        let peers = self.peers.read().unwrap();
        peers.get(&token).map(|p| now_us().saturating_sub(p.last_rx_us))
    }

    /// Sender statistics since the last call.
    pub fn take_interval(&self) -> IntervalStats {
        let mut s = self.samplers.lock().unwrap();
        let now = [
            self.stats.frames.load(Relaxed),
            self.stats.bytes.load(Relaxed),
            self.stats.retransmits.load(Relaxed),
            self.stats.send_errors.load(Relaxed),
        ];
        let d: Vec<u64> = now.iter().zip(s.base.iter()).map(|(a, b)| a.wrapping_sub(*b)).collect();
        s.base = now;
        IntervalStats {
            frames: d[0],
            bytes: d[1],
            retransmits: d[2],
            send_errors: d[3],
            send_queue: s.send_queue.take(),
            tx_pace: s.tx_pace.take(),
            cap_to_tx: s.cap_to_tx.take(),
        }
    }

    pub fn pace_mbps(&self) -> u64 {
        self.pace_mbps.load(Relaxed)
    }

    pub fn set_pace_mbps(&self, mbps: u64) {
        self.pace_mbps.store(mbps.clamp(4, 2000), Relaxed);
    }

    /// How long the video bytes still waiting to be sent take at the current pacing rate.
    pub fn backlog_us(&self) -> u64 {
        let b = self.backlog.load(Relaxed).max(0) as u64;
        b * 8 / self.pace_mbps.load(Relaxed)
    }

    /// One encoded access unit; `token` identifies which session owns the frame.
    pub fn send_frame(&self, data: Vec<u8>, flags: u8, capture_us: u64, encode_done_us: u64, frame_id: u32, token: u32) {
        if !self.peers.read().unwrap().contains_key(&token) {
            return;
        }
        self.backlog.fetch_add(data.len() as i64, Relaxed);
        let mut q = self.q.lock().unwrap();
        let flags = flags & (VIDEO_F_KEY | VIDEO_F_REGION);
        q.video.push_back(VideoJob { data, flags, capture_us, encode_done_us, frame_id, token });
        q.wake = true;
        self.cv.notify_one();
    }

    /// Interleaved s16 PCM, sent ahead of video. Not retransmitted.
    pub fn send_audio(&self, pcm: &[i16], channels: u8, rate: u32, capture_us: u64, token: u32) {
        if channels == 0 || token == 0 {
            return;
        }
        let seq = self.audio_seq.fetch_add(1, Relaxed) as u32 + 1;
        let mut w = Writer::with_capacity(32 + pcm.len() * 2);
        w.udp_header(U_AUDIO, 0, token)
            .u32(seq)
            .u64(capture_us)
            .u32(rate)
            .u8(channels)
            .u16((pcm.len() / channels as usize) as u16);
        for &v in pcm {
            w.i16(v);
        }
        self.queue_audio(w, token);
    }

    pub(crate) fn send_opus(&self, packet: &[u8], capture_us: u64, token: u32) {
        let seq = self.audio_seq.fetch_add(1, Relaxed) as u32 + 1;
        let mut w = Writer::with_capacity(32 + packet.len());
        w.udp_header(U_AUDIO, AUDIO_F_OPUS, token)
            .u32(seq)
            .u64(capture_us)
            .u32(48_000)
            .u8(2)
            .u16(uulan_core::audio_codec::FRAMES as u16)
            .bytes(packet);
        self.queue_audio(w, token);
    }

    fn queue_audio(&self, w: Writer, token: u32) {
        let mut q = self.q.lock().unwrap();
        q.audio.push((w.0, token));
        q.wake = true;
        self.cv.notify_one();
    }

    fn input_loop(&self) {
        loop {
            let (abs, rel) = {
                let mut m = self.mouse_in.lock().unwrap();
                while m.abs.is_none() && m.rel.is_none() {
                    if self.closed.load(Relaxed) {
                        return;
                    }
                    m = self.mouse_cv.wait(m).unwrap();
                }
                if self.closed.load(Relaxed) {
                    return;
                }
                m.take()
            };
            if let Some((tok, x, y, h)) = abs {
                if self.peers.read().unwrap().contains_key(&tok) {
                    (h.mouse_move)(x, y);
                }
            }
            if let Some((tok, mut dx, mut dy, h)) = rel {
                if self.peers.read().unwrap().contains_key(&tok) {
                    while dx != 0 || dy != 0 {
                        let step_x = dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                        let step_y = dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                        (h.mouse_rel)(step_x, step_y);
                        dx -= step_x as i32;
                        dy -= step_y as i32;
                    }
                }
            }
        }
    }

    fn recv_loop(&self) {
        let mut buf = [0u8; 2048];
        loop {
            let Ok((n, from)) = self.sock.recv_from(&mut buf) else {
                if self.closed.load(Relaxed) {
                    return;
                }
                continue;
            };
            if self.closed.load(Relaxed) {
                return;
            }
            let recv_us = now_us();
            if n >= 8 {
                self.handle(&buf[..n], from, recv_us);
            }
        }
    }

    fn handle(&self, p: &[u8], from: SocketAddr, recv_us: u64) {
        let mut r = Reader::new(p);
        let (Some(MAGIC), Some(ty), Some(_), Some(tok)) = (r.u16(), r.u8(), r.u8(), r.u32()) else { return };
        let SocketAddr::V4(from4) = from else { return };
        let (telem, handlers) = {
            let mut peers = self.peers.write().unwrap();
            let Some(pr) = peers.get_mut(&tok) else { return };
            if pr.allowed != *from4.ip() {
                return;
            }
            pr.last_rx_us = recv_us;
            (pr.telemetry, pr.handlers.clone())
        };
        match ty {
            U_HELLO => {
                let is_new = {
                    let mut peers = self.peers.write().unwrap();
                    if let Some(pr) = peers.get_mut(&tok) {
                        let new = pr.addr != Some(from);
                        pr.addr = Some(from);
                        new
                    } else {
                        false
                    }
                };
                if is_new {
                    log(format!("client UDP endpoint {from} (token {tok})"));
                    (handlers.ready)();
                }
                self.wake();
            }
            U_MOUSE_MOVE => {
                let (Some(seq), Some(x), Some(y)) = (r.u32(), r.u16(), r.u16()) else { return };
                {
                    let mut peers = self.peers.write().unwrap();
                    let Some(pr) = peers.get_mut(&tok) else { return };
                    if seq.wrapping_sub(pr.last_mouse_seq) > 1 << 31 || seq == pr.last_mouse_seq {
                        return;
                    }
                    pr.last_mouse_seq = seq;
                }
                let mut m = self.mouse_in.lock().unwrap();
                m.set_abs(tok, x, y, handlers);
                self.mouse_cv.notify_one();
            }
            U_MOUSE_REL => {
                let (Some(_), Some(dx), Some(dy)) = (r.u32(), r.u16(), r.u16()) else { return };
                let mut m = self.mouse_in.lock().unwrap();
                m.add_rel(tok, dx as i16, dy as i16, handlers);
                self.mouse_cv.notify_one();
            }
            U_NACK => {
                let (Some(fid), Some(n)) = (r.u32(), r.u16()) else { return };
                let mut idx = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let Some(i) = r.u16() else { return };
                    idx.push(i);
                }
                let mut q = self.q.lock().unwrap();
                q.nacks.push((fid, idx, tok));
                q.wake = true;
                self.cv.notify_one();
            }
            U_PING => {
                let Some(t0) = r.u64() else { return };
                let mut w = Writer::with_capacity(32);
                w.udp_header(U_PONG, 0, tok).u64(t0);
                if telem {
                    w.u64(recv_us);
                }
                w.u64(now_us());
                let _ = self.sock.send_to(&w.0, from);
            }
            U_TELEMETRY if telem => {
                if let Some(t) = ClientTelemetry::parse(&p[8..]) {
                    if t.rtt_min_us > 0 {
                        if let Some(pr) = self.peers.write().unwrap().get_mut(&tok) {
                            pr.rtt_us = t.rtt_min_us as u64;
                        }
                    }
                    (handlers.telemetry)(t);
                }
            }
            _ => {}
        }
    }

    fn wake(&self) {
        let mut q = self.q.lock().unwrap();
        q.wake = true;
        self.cv.notify_one();
    }

    fn peer_target(&self, token: u32) -> Option<(SocketAddr, u64)> {
        let peers = self.peers.read().unwrap();
        let p = peers.get(&token)?;
        Some((p.addr?, p.rtt_us))
    }

    fn peer_tx_info(&self, token: u32) -> Option<PeerTxInfo> {
        let peers = self.peers.read().unwrap();
        let p = peers.get(&token)?;
        Some(PeerTxInfo {
            to: p.addr?,
            packet_size: p.packet_size,
            fec_group: p.fec_group,
            fec_mode: p.fec_mode,
            loopback_fast: p.loopback_fast,
        })
    }

    #[cfg(test)]
    fn target_for(&self, token: u32) -> Option<SocketAddr> {
        self.peers.read().unwrap().get(&token).and_then(|p| p.addr)
    }

    fn send_raw(&self, pkt: &[u8], to: SocketAddr) {
        let mut last_err = None;
        for attempt in 0..4 {
            match self.sock.send_to(pkt, to) {
                Ok(_) => return,
                Err(e) if attempt < 3 && send_buffer_full(&e) => {
                    last_err = Some(e);
                    std::thread::sleep(Duration::from_micros(50));
                }
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        let total = self.stats.send_errors.fetch_add(1, Relaxed) + 1;
        let now = now_us();
        let prev = self.stats.last_err_log_us.load(Relaxed);
        if now.saturating_sub(prev) >= 2_000_000
            && self.stats.last_err_log_us.compare_exchange(prev, now, Relaxed, Relaxed).is_ok()
        {
            if let Some(err) = last_err {
                log(format!("udp send_to {to} failed: {err} (total send_errors={total})"));
            }
        }
    }
}

fn send_buffer_full(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::ENOBUFS) {
        return true;
    }
    e.kind() == std::io::ErrorKind::WouldBlock
}

#[cfg(windows)]
pub fn raise_priority() {
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(not(windows))]
pub fn raise_priority() {}

struct Entry {
    data: Vec<u8>,
    flags: u8,
    capture_us: u64,
    frame_id: u32,
    token: u32,
    count: usize,
    unit: usize,
    sent: Cell<usize>,
    rtx_at: Vec<Cell<u64>>,
}

/// Pops the next video job, jumping ahead ONLY for the *same token* to a newer full-screen
/// keyframe (`VIDEO_F_KEY && !VIDEO_F_REGION`) so neither region chains nor other popout tokens
/// are ever dropped.
fn pop_next_video(q: &mut VecDeque<VideoJob>, backlog: &AtomicI64) -> Option<VideoJob> {
    let front_tok = q.front()?.token;
    if let Some(last_key_pos) = q
        .iter()
        .rposition(|j| j.token == front_tok && j.flags & VIDEO_F_KEY != 0 && j.flags & VIDEO_F_REGION == 0)
    {
        if last_key_pos > 0 {
            let mut dropped = 0i64;
            let mut kept = VecDeque::with_capacity(q.len());
            for (idx, job) in q.drain(..).enumerate() {
                if idx < last_key_pos && job.token == front_tok {
                    dropped += job.data.len() as i64;
                } else {
                    kept.push_back(job);
                }
            }
            *q = kept;
            if dropped > 0 {
                backlog.fetch_sub(dropped, Relaxed);
            }
            if let Some(pos) = q.iter().position(|j| j.token == front_tok && j.flags & VIDEO_F_KEY != 0 && j.flags & VIDEO_F_REGION == 0) {
                return q.remove(pos);
            }
        }
    }
    q.pop_front()
}

/// State owned by the send thread.
struct Sender {
    udp: Arc<Udp>,
    gen: u64,
    history: HashMap<(u32, u32), Rc<Entry>>,
    order: VecDeque<(u32, u32)>,
    last_frame: HashMap<u32, (u32, Instant)>,
    pace_next: Option<Instant>,
    mbps: u64,
    scratch: Vec<u8>,
    fec_scratch: Vec<u8>,
    rs_pad: Vec<u8>,
    rs_enc: Option<(usize, usize, usize, reed_solomon_simd::ReedSolomonEncoder)>,
}

impl Sender {
    fn new(udp: Arc<Udp>) -> Self {
        Sender {
            udp,
            gen: 0,
            history: HashMap::new(),
            order: VecDeque::new(),
            last_frame: HashMap::new(),
            pace_next: None,
            mbps: DEFAULT_PACE_MBPS,
            scratch: vec![0u8; VIDEO_HEADER + MAX_PAYLOAD],
            fec_scratch: vec![0u8; FEC_HEADER + MAX_PAYLOAD],
            rs_pad: Vec::new(),
            rs_enc: None,
        }
    }

    fn prune_dead_tokens(&mut self) {
        let alive: std::collections::HashSet<u32> = self.udp.peers.read().unwrap().keys().copied().collect();
        self.history.retain(|(tok, _), _| alive.contains(tok));
        self.order.retain(|(tok, _)| alive.contains(tok));
        self.last_frame.retain(|tok, _| alive.contains(tok));
    }

    fn run(mut self) {
        while !self.udp.closed.load(Relaxed) {
            let mut video = None;
            let mut has_high;
            let mut pruned = false;
            {
                let mut q = self.udp.q.lock().unwrap();
                if q.gen != self.gen {
                    self.gen = q.gen;
                    pruned = true;
                }
                has_high = !q.nacks.is_empty() || !q.audio.is_empty();
                if !has_high {
                    video = pop_next_video(&mut q.video, &self.udp.backlog);
                }
                if !has_high && video.is_none() {
                    let wait = self
                        .last_frame
                        .values()
                        .map(|(_, t)| Duration::from_millis(20).saturating_sub(t.elapsed()))
                        .min()
                        .map(|d| d.max(Duration::from_millis(1)))
                        .unwrap_or(Duration::from_millis(50));
                    if !q.wake {
                        q = self.udp.cv.wait_timeout(q, wait).unwrap().0;
                    }
                    q.wake = false;
                    has_high = false;
                }
            }
            if pruned {
                self.prune_dead_tokens();
            }
            self.mbps = self.udp.pace_mbps.load(Relaxed);
            if has_high {
                self.drain_high();
            }
            if let Some(job) = video {
                self.process_video(job);
            }
            let due: Vec<(u32, u32)> = self
                .last_frame
                .iter()
                .filter(|(_, (fid, t))| *fid != 0 && t.elapsed() >= Duration::from_millis(20))
                .map(|(&tok, &(fid, _))| (tok, fid))
                .collect();
            for (tok, fid) in due {
                self.heartbeat(tok, fid);
            }
        }
    }

    fn charge(&mut self, wire: usize, allow_wait: bool) {
        let now = Instant::now();
        let burst = Duration::from_nanos(16_384 * 8_000 / self.mbps);
        let floor = now.checked_sub(burst).unwrap_or(now);
        let next = match self.pace_next {
            Some(t) if t >= floor => t,
            _ => floor,
        };
        let next = next + Duration::from_nanos(wire as u64 * 8_000 / self.mbps);
        self.pace_next = Some(next);
        if !allow_wait || next <= now {
            return;
        }
        let wait = next - now;
        if wait >= Duration::from_micros(80) {
            #[cfg(windows)]
            {
                if wait > Duration::from_millis(2) {
                    std::thread::sleep(wait - Duration::from_millis(1));
                }
                while Instant::now() < next {
                    std::hint::spin_loop();
                }
            }
            #[cfg(not(windows))]
            std::thread::sleep(wait.min(Duration::from_millis(2)));
        }
    }

    fn send_fragment(&mut self, e: &Entry, idx: usize, to: SocketAddr) -> usize {
        let start = idx * e.unit;
        let end = (start + e.unit).min(e.data.len());
        let n = end.saturating_sub(start);
        let s = &mut self.scratch;
        s[0..2].copy_from_slice(&MAGIC.to_le_bytes());
        s[2] = U_VIDEO;
        s[3] = e.flags;
        s[4..8].copy_from_slice(&e.token.to_le_bytes());
        s[8..12].copy_from_slice(&e.frame_id.to_le_bytes());
        s[12..14].copy_from_slice(&(idx as u16).to_le_bytes());
        s[14..16].copy_from_slice(&(e.count as u16).to_le_bytes());
        s[16..24].copy_from_slice(&e.capture_us.to_le_bytes());
        s[VIDEO_HEADER..VIDEO_HEADER + n].copy_from_slice(&e.data[start..end]);
        let len = VIDEO_HEADER + n;
        let pkt = std::mem::take(&mut self.scratch);
        self.udp.send_raw(&pkt[..len], to);
        self.scratch = pkt;
        len
    }

    fn drain_high(&mut self) {
        let (nacks, audio) = {
            let mut q = self.udp.q.lock().unwrap();
            (std::mem::take(&mut q.nacks), std::mem::take(&mut q.audio))
        };
        for (pkt, tok) in &audio {
            if let Some((to, _)) = self.udp.peer_target(*tok) {
                self.udp.send_raw(pkt, to);
            }
        }
        let mut retrans = 0u64;
        let mut deduped = 0u64;
        let now = now_us();
        let fresh = |e: &Entry, i: usize, dedupe: u64, deduped: &mut u64| {
            let t = e.rtx_at[i].get();
            if t != 0 && now.saturating_sub(t) < dedupe {
                *deduped += 1;
                return false;
            }
            e.rtx_at[i].set(now);
            true
        };
        for (fid, idx, tok) in nacks {
            let Some((to, rtt_us)) = self.udp.peer_target(tok) else { continue };
            let Some(e) = self.history.get(&(tok, fid)).cloned() else { continue };
            let dedupe = rtt_us.clamp(RTX_DEDUPE_US, RTX_DEDUPE_MAX_US);
            let limit = e.sent.get();
            if limit == 0 {
                continue;
            }
            if idx.is_empty() {
                for i in 0..limit {
                    if !fresh(&e, i, dedupe, &mut deduped) {
                        continue;
                    }
                    let len = self.send_fragment(&e, i, to);
                    retrans += 1;
                    self.charge(len + 42, limit > 4);
                }
            } else {
                let pace = idx.len() > 4;
                for i in idx {
                    if (i as usize) < limit && fresh(&e, i as usize, dedupe, &mut deduped) {
                        let len = self.send_fragment(&e, i as usize, to);
                        retrans += 1;
                        self.charge(len + 42, pace);
                    }
                }
            }
        }
        if retrans > 0 {
            self.udp.stats.retransmits.fetch_add(retrans, Relaxed);
        }
        if deduped > 0 {
            self.udp.stats.retx_deduped.fetch_add(deduped, Relaxed);
        }
    }

    fn process_video(&mut self, job: VideoJob) {
        let total = job.data.len() as i64;
        let Some(info) = self.udp.peer_tx_info(job.token) else {
            self.udp.backlog.fetch_sub(total, Relaxed);
            return;
        };
        let to = info.to;
        let (unit, size_flag) = info.packet_size.fragment();
        let count = job.data.len().div_ceil(unit).max(1);
        if count > u16::MAX as usize {
            self.udp.backlog.fetch_sub(total, Relaxed);
            return;
        }
        let tx_start = now_us();
        let encode_done_us = job.encode_done_us;
        let e = Rc::new(Entry {
            data: job.data,
            flags: job.flags | size_flag,
            capture_us: job.capture_us,
            frame_id: job.frame_id,
            token: job.token,
            count,
            unit,
            sent: Cell::new(0),
            rtx_at: vec![Cell::new(0); count],
        });
        let hkey = (e.token, e.frame_id);
        self.history.insert(hkey, e.clone());
        self.order.push_back(hkey);
        if self.order.len() > HISTORY * 4 {
            if let Some(old) = self.order.pop_front() {
                self.history.remove(&old);
            }
        }
        let skip_pace = info.loopback_fast && to.ip().is_loopback();
        let paced = !skip_pace && count > 16;
        let raw_fec_group = info.fec_group;
        let fec_mode = if skip_pace {
            FecMode::Off
        } else if info.fec_mode == FecMode::Off && raw_fec_group >= 2 && !info.loopback_fast {
            FecMode::Xor
        } else {
            info.fec_mode
        };
        let rs_parity = if fec_mode == FecMode::Rs {
            crate::adapt::fec::rs_parity_shards(raw_fec_group, count)
        } else {
            0
        };
        let fec_group = if rs_parity == 0 && fec_mode != FecMode::Off && raw_fec_group >= 2 && count >= 2 {
            raw_fec_group.min(16) as usize
        } else {
            0
        };
        let pkt_flags = e.flags;
        let mut unsent = total;
        for i in 0..count {
            let len = self.send_fragment(&e, i, to);
            e.sent.set(i + 1);
            let payload = (len - VIDEO_HEADER) as i64;
            unsent -= payload;
            self.udp.backlog.fetch_sub(payload, Relaxed);
            if fec_group >= 2 && ((i + 1) % fec_group == 0 || i + 1 == count) {
                let gstart = (i / fec_group) * fec_group;
                let gend = i + 1;
                let gsize = gend - gstart;
                if gsize >= 2 {
                    let mut max_len = 0usize;
                    let mut xor_len = 0u16;
                    for j in gstart..gend {
                        let s = j * e.unit;
                        let flen = (s + e.unit).min(e.data.len()).saturating_sub(s);
                        xor_len ^= flen as u16;
                        max_len = max_len.max(flen);
                    }
                    let fs = &mut self.fec_scratch;
                    fs[0..2].copy_from_slice(&MAGIC.to_le_bytes());
                    fs[2] = U_VIDEO_FEC;
                    fs[3] = pkt_flags;
                    fs[4..8].copy_from_slice(&e.token.to_le_bytes());
                    fs[8..12].copy_from_slice(&e.frame_id.to_le_bytes());
                    fs[12..14].copy_from_slice(&(count as u16).to_le_bytes());
                    fs[14..16].copy_from_slice(&(gstart as u16).to_le_bytes());
                    fs[16] = gsize as u8;
                    fs[17] = 0;
                    fs[18..20].copy_from_slice(&xor_len.to_le_bytes());
                    fs[20..28].copy_from_slice(&e.capture_us.to_le_bytes());
                    fs[FEC_HEADER..FEC_HEADER + max_len].fill(0);
                    for j in gstart..gend {
                        let s = j * e.unit;
                        let end = (s + e.unit).min(e.data.len());
                        let src = &e.data[s..end];
                        for (d, &b) in fs[FEC_HEADER..FEC_HEADER + src.len()].iter_mut().zip(src) {
                            *d ^= b;
                        }
                    }
                    let flen = FEC_HEADER + max_len;
                    let pkt = std::mem::take(&mut self.fec_scratch);
                    self.udp.send_raw(&pkt[..flen], to);
                    self.fec_scratch = pkt;
                    self.udp.stats.fec_sent.fetch_add(1, Relaxed);
                    self.charge(flen + 42, paced && i + 1 < count);
                }
            }
            if paced {
                if (i + 1) % 4 == 0 && i + 1 < count {
                    let has_high = {
                        let q = self.udp.q.lock().unwrap();
                        !q.nacks.is_empty() || !q.audio.is_empty()
                    };
                    if has_high {
                        self.drain_high();
                    }
                }
                self.charge(len + 42, i + 1 < count);
            } else {
                self.charge(len + 42, false);
            }
        }
        if unsent != 0 {
            self.udp.backlog.fetch_sub(unsent, Relaxed);
        }
        if rs_parity > 0
            && count >= 2
            && e.unit % 2 == 0
            && reed_solomon_simd::ReedSolomonEncoder::supports(count, rs_parity)
        {
            self.emit_rs_fec(&e, rs_parity, pkt_flags, to, paced);
        }
        self.heartbeat(e.token, e.frame_id);
        let tx_done = now_us();
        {
            let mut sm = self.udp.samplers.lock().unwrap();
            if encode_done_us != 0 {
                sm.send_queue.record(tx_start.saturating_sub(encode_done_us));
            }
            sm.tx_pace.record(tx_done.saturating_sub(tx_start));
            sm.cap_to_tx.record(tx_start.saturating_sub(e.capture_us));
        }
        let s = &self.udp.stats;
        s.frames.fetch_add(1, Relaxed);
        s.bytes.fetch_add(total as u64, Relaxed);
        s.cap_to_tx_sum_us.fetch_add(tx_start.saturating_sub(e.capture_us), Relaxed);
    }

    fn emit_rs_fec(&mut self, e: &Entry, parity: usize, pkt_flags: u8, to: SocketAddr, paced: bool) {
        let k = e.count;
        let unit = e.unit;
        let mut rs_state = match self.rs_enc.take() {
            Some((ck, cm, cu, mut enc)) if ck == k && cm == parity && cu == unit => {
                if enc.reset(k, parity, unit).is_err() {
                    return;
                }
                (k, parity, unit, enc)
            }
            _ => match reed_solomon_simd::ReedSolomonEncoder::new(k, parity, unit) {
                Ok(enc) => (k, parity, unit, enc),
                Err(_) => return,
            },
        };
        let enc = &mut rs_state.3;
        let last_len = e.data.len().saturating_sub((k - 1) * unit);
        for idx in 0..k {
            let s = idx * unit;
            let end = (s + unit).min(e.data.len());
            let ok = if end - s < unit {
                self.rs_pad.clear();
                self.rs_pad.extend_from_slice(&e.data[s..end]);
                self.rs_pad.resize(unit, 0);
                enc.add_original_shard(&self.rs_pad).is_ok()
            } else {
                enc.add_original_shard(&e.data[s..end]).is_ok()
            };
            if !ok {
                self.rs_enc = Some(rs_state);
                return;
            }
        }
        let Ok(result) = enc.encode() else {
            self.rs_enc = Some(rs_state);
            return;
        };
        let mut fs = std::mem::take(&mut self.fec_scratch);
        let flen = FEC_HEADER + unit;
        if fs.len() < flen {
            fs.resize(flen, 0);
        }
        for (pidx, shard) in result.recovery_iter().enumerate() {
            if pidx >= parity {
                break;
            }
            fs[0..2].copy_from_slice(&MAGIC.to_le_bytes());
            fs[2] = U_VIDEO_FEC_RS;
            fs[3] = pkt_flags;
            fs[4..8].copy_from_slice(&e.token.to_le_bytes());
            fs[8..12].copy_from_slice(&e.frame_id.to_le_bytes());
            fs[12..14].copy_from_slice(&(k as u16).to_le_bytes());
            fs[14..16].copy_from_slice(&(parity as u16).to_le_bytes());
            fs[16..18].copy_from_slice(&(pidx as u16).to_le_bytes());
            fs[18..20].copy_from_slice(&(last_len as u16).to_le_bytes());
            fs[20..28].copy_from_slice(&e.capture_us.to_le_bytes());
            fs[FEC_HEADER..FEC_HEADER + unit].copy_from_slice(shard);
            self.udp.send_raw(&fs[..flen], to);
            self.udp.stats.fec_sent.fetch_add(1, Relaxed);
            self.charge(flen + 42, paced && pidx + 1 < parity);
        }
        drop(result);
        self.fec_scratch = fs;
        self.rs_enc = Some(rs_state);
    }

    fn heartbeat(&mut self, token: u32, frame_id: u32) {
        self.last_frame.insert(token, (frame_id, Instant::now()));
        let Some((to, _)) = self.udp.peer_target(token) else { return };
        let mut w = Writer::with_capacity(12);
        w.udp_header(U_HEARTBEAT, 0, token).u32(frame_id);
        self.udp.send_raw(&w.0, to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fragment_is_resent_once_per_round_trip() {
        const TOKEN: u32 = 7;
        let udp = Udp::bind(0).unwrap();
        udp.start();
        let handlers = Handlers {
            ready: Box::new(|| {}),
            mouse_move: Box::new(|_, _| {}),
            mouse_rel: Box::new(|_, _| {}),
            telemetry: Box::new(|_| {}),
        };
        udp.begin_session(TOKEN, Ipv4Addr::LOCALHOST, true, handlers);
        let viewer = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        viewer.connect(("127.0.0.1", udp.port)).unwrap();
        let send = |ty: u8, body: &[u8]| {
            let mut w = Writer::with_capacity(8 + body.len());
            w.udp_header(ty, 0, TOKEN);
            viewer.send(&[&w.0[..], body].concat()).unwrap();
        };
        let copies = |ms: u64| {
            let (end, mut n, mut buf) = (Instant::now() + Duration::from_millis(ms), 0, [0u8; 2048]);
            while let Some(left) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
                viewer.set_read_timeout(Some(left)).unwrap();
                if viewer.recv(&mut buf).is_ok_and(|len| len > 2 && buf[2] == U_VIDEO) {
                    n += 1;
                }
            }
            n
        };
        let ask = || (0..5).map(|_| { send(U_NACK, &[1, 0, 0, 0, 1, 0, 0, 0]); copies(20) }).sum::<u32>();
        let report = |rtt_us: u32| {
            let mut b = vec![0u8; 112];
            b[0] = 2;
            b[12..16].copy_from_slice(&rtt_us.to_le_bytes());
            send(U_TELEMETRY, &b);
        };

        send(U_HELLO, &[]);
        let t = Instant::now();
        while udp.target_for(TOKEN).is_none() {
            assert!(t.elapsed() < Duration::from_secs(5), "no hello");
            std::thread::sleep(Duration::from_millis(1));
        }
        udp.send_frame(vec![1; 500], VIDEO_F_KEY, now_us(), 0, 1, TOKEN);
        assert_eq!(copies(100), 1);

        report(3_000);
        assert_eq!(ask(), 5);
        std::thread::sleep(Duration::from_millis(10));
        report(250_000);
        std::thread::sleep(Duration::from_millis(260));
        assert_eq!(ask(), 1);
        std::thread::sleep(Duration::from_millis(260));
        assert_eq!(ask(), 1);
        udp.close();
    }

    #[test]
    fn pending_mouse_coalesces_abs_and_accumulates_rel() {
        let mut m = PendingMouse::default();
        m.set_abs(1, 100, 200, ());
        m.set_abs(1, 300, 400, ());
        m.add_rel(1, 5, -3, ());
        m.add_rel(1, 10, 7, ());
        let (abs, rel) = m.take();
        assert_eq!(abs, Some((1, 300, 400, ())));
        assert_eq!(rel, Some((1, 15, 4, ())));
        m.add_rel(1, 9, 9, ());
        m.add_rel(2, 1, 2, ());
        assert_eq!(m.take().1, Some((2, 1, 2, ())));
        m.set_abs(2, 50, 60, ());
        m.clear();
        assert_eq!(m.take(), (None, None));
    }

    #[test]
    fn pop_next_video_prunes_to_full_keyframe_per_token_only() {
        let job = |tok: u32, id: u32, flags: u8, len: usize| VideoJob {
            data: vec![0u8; len],
            flags,
            capture_us: id as u64 * 1000,
            encode_done_us: 0,
            frame_id: id,
            token: tok,
        };
        let mut q = VecDeque::from([
            job(1, 1, 0, 100),
            job(2, 10, 0, 77),
            job(1, 2, VIDEO_F_KEY | VIDEO_F_REGION, 200),
            job(1, 3, VIDEO_F_KEY, 500),
            job(1, 4, VIDEO_F_REGION, 50),
        ]);
        let backlog = AtomicI64::new(927);
        let first = pop_next_video(&mut q, &backlog).unwrap();
        assert_eq!((first.token, first.frame_id), (1, 3));
        assert_eq!(backlog.load(Relaxed), 627);
        let second = pop_next_video(&mut q, &backlog).unwrap();
        assert_eq!((second.token, second.frame_id), (2, 10));
        let third = pop_next_video(&mut q, &backlog).unwrap();
        assert_eq!((third.token, third.frame_id), (1, 4));
    }

    #[test]
    fn fec_packet_propagates_region_flag_and_resets_on_new_session() {
        const TOKEN: u32 = 9;
        let udp = Udp::bind(0).unwrap();
        udp.start();
        let h = || Handlers {
            ready: Box::new(|| {}),
            mouse_move: Box::new(|_, _| {}),
            mouse_rel: Box::new(|_, _| {}),
            telemetry: Box::new(|_| {}),
        };
        udp.begin_session(TOKEN, Ipv4Addr::LOCALHOST, false, h());
        let viewer = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        viewer.connect(("127.0.0.1", udp.port)).unwrap();
        viewer.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut w = Writer::with_capacity(8);
        w.udp_header(U_HELLO, 0, TOKEN);
        viewer.send(&w.0).unwrap();
        let t = Instant::now();
        while udp.target_for(TOKEN).is_none() {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        udp.set_packet_size(TOKEN, PacketSize::Tiny);
        udp.set_fec_group(TOKEN, 2);
        udp.send_frame(vec![0x5A; MAX_PAYLOAD * 2 + 50], VIDEO_F_REGION, now_us(), 0, 1, TOKEN);
        let mut saw_fec_region = false;
        let mut buf = [0u8; 2048];
        let end = Instant::now() + Duration::from_millis(200);
        while Instant::now() < end {
            if let Ok(n) = viewer.recv(&mut buf) {
                if matches!(buf[2], U_VIDEO | U_VIDEO_FEC) {
                    assert_ne!(buf[3] & VIDEO_F_TINY, 0);
                    assert!(n <= FEC_HEADER + TINY_PAYLOAD);
                }
                if n >= FEC_HEADER && buf[2] == U_VIDEO_FEC {
                    saw_fec_region |= buf[3] & VIDEO_F_REGION != 0;
                }
            } else {
                break;
            }
        }
        assert!(saw_fec_region, "expected U_VIDEO_FEC with VIDEO_F_REGION");
        udp.end_session(TOKEN);
        assert!(udp.peers.read().unwrap().get(&TOKEN).is_none());
        udp.begin_session(TOKEN + 1, Ipv4Addr::LOCALHOST, false, h());
        assert_eq!(udp.peers.read().unwrap().get(&(TOKEN + 1)).unwrap().fec_group, 0);
        udp.close();
    }

    #[test]
    fn loopback_fast_skips_fec_and_emits_rs_when_disabled() {
        const TOKEN: u32 = 11;
        let udp = Udp::bind(0).unwrap();
        udp.start();
        let h = || Handlers {
            ready: Box::new(|| {}),
            mouse_move: Box::new(|_, _| {}),
            mouse_rel: Box::new(|_, _| {}),
            telemetry: Box::new(|_| {}),
        };
        udp.begin_session(TOKEN, Ipv4Addr::LOCALHOST, false, h());
        let viewer = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        viewer.connect(("127.0.0.1", udp.port)).unwrap();
        viewer.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut w = Writer::with_capacity(8);
        w.udp_header(U_HELLO, 0, TOKEN);
        viewer.send(&w.0).unwrap();
        let t = Instant::now();
        while udp.target_for(TOKEN).is_none() {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        udp.set_fec_mode(TOKEN, FecMode::Rs);
        udp.set_fec_group(TOKEN, 4);
        udp.set_loopback_fast(TOKEN, true);
        udp.send_frame(vec![0x33; MAX_PAYLOAD * 4 + 99], VIDEO_F_KEY, now_us(), 0, 1, TOKEN);
        let mut buf = [0u8; 2048];
        let mut saw_fec = false;
        let end = Instant::now() + Duration::from_millis(120);
        while Instant::now() < end {
            match viewer.recv(&mut buf) {
                Ok(n) if n >= 3 && matches!(buf[2], U_VIDEO_FEC | U_VIDEO_FEC_RS) => saw_fec = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(!saw_fec, "loopback_fast must skip video FEC");

        udp.set_loopback_fast(TOKEN, false);
        udp.send_frame(vec![0x44; MAX_PAYLOAD * 4 + 99], VIDEO_F_KEY, now_us(), 0, 2, TOKEN);
        let mut rs_count = 0usize;
        let end = Instant::now() + Duration::from_millis(120);
        while Instant::now() < end {
            match viewer.recv(&mut buf) {
                Ok(n) if n >= FEC_HEADER && buf[2] == U_VIDEO_FEC_RS => rs_count += 1,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert_eq!(rs_count, crate::adapt::fec::rs_parity_shards(4, 5));
        udp.close();
    }
}
