//! Cross-platform networking: TCP control, UDP video reassembly + NACK, clock sync, input sending.

use crate::proto::*;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static START: OnceLock<Instant> = OnceLock::new();

/// Monotonic microseconds since process start (client clock).
/// now_us() at the top of the last udp-rx loop iteration (stall watchdog on Windows).
pub static HB_UDP: AtomicU64 = AtomicU64::new(0);

pub fn now_us() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

#[derive(Clone, Debug)]
pub struct Params {
    /// Use WAN transport limits and advertise WAN-only extensions.
    pub wan: bool,
    /// 0x0 = the display's native resolution.
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub hevc: bool,
    pub riv: bool,
    pub chroma_444: bool,
    pub cursor_in_video: bool,
    pub audio: bool,
    pub clipboard: bool,
    /// 0 = the host's main display.
    pub display_id: u32,
    pub password: String,
    pub swap_ctrl_cmd: bool,
    /// The window's video area in physical pixels, when the window already exists (an in-place
    /// reconnect): sent after the password so the host starts the stream at that size.
    pub viewport: Option<(u16, u16)>,
    /// The screen the session is shown on: physical pixels and scale in percent (100 = 1x). A host
    /// with no display of its own (its monitor is off or unplugged) makes a virtual one this size.
    pub screen: Option<(u16, u16, u16)>,
    /// Ask for HEVC region updates (`regions`; a viewer that composes them: Windows).
    pub regions: bool,
    /// When `Some`, opens an auxiliary popout control session tied to the primary session's token.
    pub parent_token: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct SessionInfo {
    /// The host's control address (the file connection goes here too).
    pub addr: SocketAddr,
    pub token: u32,
    pub udp_port: u16,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub hevc: bool,
    pub riv: bool,
    pub chroma_444: bool,
    pub audio: bool,
    pub clipboard: bool,
    /// Files can be copied and pasted between the two computers (F_FILE_CLIP).
    pub file_clip: bool,
    /// Bidirectional virtual file clipboard is supported by both ends (F_FILE_CLIP_BIDIR).
    pub file_clip_bidir: bool,
    /// The host's files can be browsed and downloaded (F_FILE_BROWSE).
    pub file_browse: bool,
    /// The host draws its mouse pointer into the video (F_CURSOR_IN_VIDEO granted), so the viewer
    /// hides its own. Hosts that can't (older Windows hosts) keep sending pointer shapes instead.
    pub cursor_in_video: bool,
    pub telemetry: bool,
    pub display_id: u32,
    pub displays: Vec<DisplayInfo>,
    pub host_name: String,
    /// OS_MAC / OS_WINDOWS (HelloAck trailer).
    pub host_os: u8,
    /// CAP_* bits (HelloAck trailer after the OS; `legacy_caps` for older hosts).
    pub caps: u32,
    /// The host sends HEVC region updates (asked for with `Params::regions`, granted).
    pub regions: bool,
    pub dual_atlas: bool,
}

impl SessionInfo {
    pub fn display(&self) -> Option<&DisplayInfo> {
        self.displays.iter().find(|d| d.id == self.display_id)
    }
}

pub struct Frame {
    pub id: u32,
    pub key: bool,
    /// An H.264 LTR recovery frame: clears skip-until-key without flushing the decoder DPB.
    pub ltr: bool,
    /// A region packet (`regions::Update`), not an access unit.
    pub region: bool,
    pub data: Vec<u8>,
    /// Capture time translated to the client clock (None until clock sync converges).
    pub capture_us: Option<u64>,
    /// Client monotonic time when the first packet of this frame arrived.
    #[allow(dead_code)]
    pub first_pkt_us: u64,
    /// Client monotonic time when this frame finished reassembly and was enqueued.
    #[allow(dead_code)]
    pub assembled_us: u64,
    /// True if any NACK was sent for this frame before completion.
    #[allow(dead_code)]
    pub had_nack: bool,
}

pub enum Event {
    CursorShape { id: u32, hot_x: u16, hot_y: u16, w: u16, h: u16, bgra: Vec<u8> },
    CursorSet(u32),
    Clipboard(String),
    /// Files were copied on the host (F_FILE_CLIP).
    ClipboardFiles(crate::files::ClipFiles),
    StreamTargets {
        #[allow(dead_code)]
        reason: u8,
        #[allow(dead_code)]
        fps: u16,
        #[allow(dead_code)]
        kbps: u32,
        #[allow(dead_code)]
        revision: u32,
    },
    /// The host is about to close the session on purpose (BYE_* reason).
    Bye(u8),
    /// Privacy screen state on the host (PRIVACY_*).
    Privacy(u8),
    /// The host shows its lock screen / a UAC prompt and can't capture it (T_SECURE_DESKTOP).
    SecureDesktop(bool),
    /// Windows drops the viewer's input on the host: the window in front (this exe) runs as
    /// administrator and the host doesn't (T_INPUT_BLOCKED). None: input goes through again.
    InputBlocked(Option<String>),
    /// The host is ending the session because of a problem on its side (T_HOST_ERROR): what to
    /// tell the user, and whether reconnecting may help.
    HostError { retry: bool, text: String },
    /// The host's chroma subsampling changed mid-session (T_CHROMA): false = 4:2:0, true = 4:4:4.
    Chroma(bool),
    /// Something the user should know; the session goes on.
    Notice(String),
    /// Rich text clipboard content (CLIP_HTML / CLIP_RTF).
    ClipboardRich { format: u8, plain: String, rich: Vec<u8> },
    /// Result of a remote power action (T_POWER_ACTION).
    PowerResult { ok: bool, message: String },
    /// Host paused or resumed remote input via its floating HUD / local hotkey (T_INPUT_FROZEN).
    InputFrozen(bool),
    /// Candidate top-level application windows on the host (T_APP_LIST).
    AppList(AppListReply),
    /// Single-app handoff state update from the host (T_APP_STATE).
    AppState(AppHandoffState),
    Disconnected(String),
}

/// PCM from the host, waiting to be played. The player pulls; the UDP thread pushes.
#[derive(Default)]
pub struct AudioQueue {
    inner: Mutex<AudioInner>,
    pub packets: AtomicU64,
    pub lost: AtomicU64,
}

#[derive(Default)]
struct AudioInner {
    samples: VecDeque<i16>,
    rate: u32,
    channels: u16,
    last_seq: u32,
    playing: bool,
}

impl AudioQueue {
    /// (sample rate, channels) of the stream, once the first packet arrived.
    pub fn format(&self) -> Option<(u32, u16)> {
        let i = self.inner.lock().unwrap();
        (i.rate != 0).then_some((i.rate, i.channels))
    }

    fn push(&self, seq: u32, rate: u32, channels: u16, pcm: &[u8]) {
        self.push_samples(seq, rate, channels, false, pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
    }

    fn push_samples(&self, seq: u32, rate: u32, channels: u16, ordered: bool, samples: impl IntoIterator<Item = i16>) {
        let mut i = self.inner.lock().unwrap();
        if i.rate != rate || i.channels != channels {
            i.samples.clear();
            i.rate = rate;
            i.channels = channels;
        } else if i.last_seq != 0 && seq != i.last_seq.wrapping_add(1) {
            let gap = seq.wrapping_sub(i.last_seq).wrapping_sub(1);
            if ordered || gap < 1000 {
                self.lost.fetch_add(gap as u64, Relaxed);
            } else {
                return; // late duplicate / reordered packet
            }
        }
        i.last_seq = seq;
        i.samples.extend(samples);
        // Never let latency build up: keep at most ~120 ms queued.
        let max = (rate as usize * channels as usize) * 120 / 1000;
        let len = i.samples.len();
        if len > max {
            let target = (rate as usize * channels as usize) * 40 / 1000;
            let drop = len - target;
            i.samples.drain(..drop - drop % channels.max(1) as usize);
        }
        self.packets.fetch_add(1, Relaxed);
    }

    /// Fills `out` (interleaved). Waits for `prebuffer_ms` after an underrun so playback
    /// doesn't stutter; returns how many samples were real audio.
    pub fn pop(&self, out: &mut [i16], prebuffer_ms: u32) -> usize {
        let mut i = self.inner.lock().unwrap();
        let per_ms = (i.rate as usize * i.channels as usize) / 1000;
        if !i.playing {
            if per_ms == 0 || i.samples.len() < per_ms * prebuffer_ms as usize {
                out.fill(0);
                return 0;
            }
            i.playing = true;
        }
        let n = out.len().min(i.samples.len());
        for (o, s) in out.iter_mut().zip(i.samples.drain(..n)) {
            *o = s;
        }
        out[n..].fill(0);
        if n < out.len() {
            i.playing = false; // underrun: rebuffer
        }
        n
    }

    pub fn queued_ms(&self) -> u32 {
        let i = self.inner.lock().unwrap();
        let per_ms = (i.rate as usize * i.channels as usize) / 1000;
        if per_ms == 0 { 0 } else { (i.samples.len() / per_ms) as u32 }
    }
}

/// Closes a connection on drop: stops the UDP thread and shuts the TCP socket so the
/// host ends the session immediately.
pub struct Closer {
    stop: Arc<AtomicBool>,
    tcp: TcpStream,
}

impl Drop for Closer {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        let _ = self.tcp.shutdown(std::net::Shutdown::Both);
    }
}

const MAX_TELEM_SAMPLES: usize = 512;
const KEYFRAME_COOLDOWN_US: u64 = 200_000;
const NACK_TRIES: u8 = u8::MAX;
const UDP_SILENCE_REPROBE_US: u64 = 1_500_000;
const UDP_REPROBE_INTERVAL_US: u64 = 500_000;
const UDP_SILENCE_TIMEOUT_US: u64 = 6_000_000;

/// Full-size video packets missing this long, while this many heartbeats arrived: the network
/// drops them for their size, so ask for small ones.
const BIG_LOST_US: u64 = 800_000;
const BIG_LOST_HEARTBEATS: u32 = 15;
/// A host asked for small packets that still sent none after this long doesn't know how.
const SMALL_ANSWER_US: u64 = 3_000_000;

/// Hosts that needed small packets since this process started: asked for right away next time.
static SMALL_PACKET_HOSTS: Mutex<Vec<std::net::IpAddr>> = Mutex::new(Vec::new());

const SMALL_PACKETS_UNSUPPORTED: &str = "收得到对方的小数据包，但画面的大数据包全被网络丢掉了（常见于 VPN、隧道这类 MTU 偏小的线路）。\
     需要改用小包传画面，对方的 uulan 版本较旧还不支持，请把对方更新到最新版";

#[derive(Default)]
struct TelemetrySamples {
    rtt: Vec<u32>,
    cap_to_rx: Vec<u32>,
    reasm: Vec<u32>,
    queue: Vec<u32>,
    decode: Vec<u32>,
    present: Vec<u32>,
    e2e: Vec<u32>,
}

fn push_capped(v: &mut Vec<u32>, us: u64) {
    if v.len() < MAX_TELEM_SAMPLES {
        v.push(us.min(u32::MAX as u64) as u32);
    }
}

fn p95_index(len: usize) -> usize {
    ((len * 95 + 99) / 100).saturating_sub(1).min(len - 1)
}

fn avg_p95(v: &mut [u32]) -> (u32, u32) {
    if v.is_empty() {
        return (0, 0);
    }
    let sum: u64 = v.iter().map(|&x| x as u64).sum();
    let avg = (sum / v.len() as u64).min(u32::MAX as u64) as u32;
    v.sort_unstable();
    let p95 = v[p95_index(v.len())];
    (avg, p95)
}

fn min_p95(v: &mut [u32]) -> (u32, u32) {
    if v.is_empty() {
        return (0, 0);
    }
    v.sort_unstable();
    (v[0], v[p95_index(v.len())])
}

#[derive(Default)]
pub struct Stats {
    // 1 s HUD / console counters (reset by take())
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    pub nacks: AtomicU64,
    pub dropped: AtomicU64,
    pub keyframe_requests: AtomicU64,
    pub rendered: AtomicU64,
    pub fec_recovered: AtomicU64,
    pub lat_sum: AtomicU64,
    pub lat_n: AtomicU64,
    pub lat_max: AtomicU64,
    pub net_sum: AtomicU64,
    pub net_n: AtomicU64,
    pub queue_sum: AtomicU64,
    pub queue_n: AtomicU64,
    pub decode_sum: AtomicU64,
    pub decode_n: AtomicU64,
    pub present_sum: AtomicU64,
    pub present_n: AtomicU64,
    pub rtt_us: AtomicU64,

    // Live adaptive targets from host (T_STREAM_TARGETS) & display flags
    pub target_fps: AtomicU32,
    pub target_kbps: AtomicU32,
    pub flag_vsync: AtomicBool,
    pub flag_tearing: AtomicBool,
    /// Set true once renderer + decoder (or headless consumer) are ready to receive video.
    pub video_ready: AtomicBool,
    /// Announced stream size change: w << 48 | h << 32 | first frame id (0 = none pending).
    pub pending_size: AtomicU64,

    // Dedicated telemetry cumulative u32 counters (never reset by take())
    pub direct_path: AtomicBool,
    telem_frames_rx: AtomicU32,
    telem_frames_rendered: AtomicU32,
    telem_drops_net: AtomicU32,
    telem_drops_decode: AtomicU32,
    telem_nacks_sent: AtomicU32,
    telem_keyframe_reqs: AtomicU32,
    telem_pkts_expected: AtomicU32,
    telem_pkts_missing_orig: AtomicU32,
    /// Same, for large frames only: burst loss hits these, random loss hits all frames alike.
    telem_pkts_expected_big: AtomicU32,
    telem_pkts_missing_big: AtomicU32,

    // Dedicated telemetry 500 ms interval state (drained only by UdpRx::send_telemetry)
    telem_mft_queued_max: AtomicU32,
    telem_decode_queue_max: AtomicU32,
    telem_samples: Mutex<TelemetrySamples>,
}

pub struct StatsSnapshot {
    pub frames: u64,
    pub bytes: u64,
    pub nacks: u64,
    pub dropped: u64,
    pub keyframe_requests: u64,
    pub rendered: u64,
    #[allow(dead_code)]
    pub latency_avg_ms: f64,
    pub latency_max_ms: f64,
    pub net_avg_ms: f64,
    #[allow(dead_code)]
    pub queue_avg_ms: f64,
    #[allow(dead_code)]
    pub decode_avg_ms: f64,
    #[allow(dead_code)]
    pub present_avg_ms: f64,
    pub rtt_ms: f64,
    #[allow(dead_code)]
    pub target_fps: u32,
    #[allow(dead_code)]
    pub target_kbps: u32,
}

impl Stats {
    pub fn record_rtt(&self, us: u64) {
        self.rtt_us.store(us, Relaxed);
        push_capped(&mut self.telem_samples.lock().unwrap().rtt, us);
    }

    pub fn record_cap_to_rx(&self, us: u64) {
        push_capped(&mut self.telem_samples.lock().unwrap().cap_to_rx, us);
    }

    pub fn record_reasm(&self, us: u64) {
        push_capped(&mut self.telem_samples.lock().unwrap().reasm, us);
    }

    #[allow(dead_code)]
    pub fn record_queue_wait(&self, us: u64) {
        self.queue_sum.fetch_add(us, Relaxed);
        self.queue_n.fetch_add(1, Relaxed);
        push_capped(&mut self.telem_samples.lock().unwrap().queue, us);
    }

    pub fn record_end_to_end(&self, us: u64) {
        self.lat_sum.fetch_add(us, Relaxed);
        self.lat_n.fetch_add(1, Relaxed);
        self.lat_max.fetch_max(us, Relaxed);
        push_capped(&mut self.telem_samples.lock().unwrap().e2e, us);
    }

    #[allow(dead_code)]
    pub fn record_decode(&self, us: u64) {
        self.decode_sum.fetch_add(us, Relaxed);
        self.decode_n.fetch_add(1, Relaxed);
        push_capped(&mut self.telem_samples.lock().unwrap().decode, us);
    }

    #[allow(dead_code)]
    pub fn record_present(&self, us: u64) {
        self.present_sum.fetch_add(us, Relaxed);
        self.present_n.fetch_add(1, Relaxed);
        push_capped(&mut self.telem_samples.lock().unwrap().present, us);
    }

    pub fn record_frame_rx(&self) {
        self.frames.fetch_add(1, Relaxed);
        self.telem_frames_rx.fetch_add(1, Relaxed);
    }

    pub fn record_rendered(&self) {
        self.rendered.fetch_add(1, Relaxed);
        self.telem_frames_rendered.fetch_add(1, Relaxed);
    }

    pub fn record_drop_net(&self, n: u64) {
        if n > 0 {
            self.dropped.fetch_add(n, Relaxed);
            self.telem_drops_net.fetch_add(n as u32, Relaxed);
        }
    }

    #[allow(dead_code)]
    pub fn record_drop_decode(&self, n: u64) {
        if n > 0 {
            self.dropped.fetch_add(n, Relaxed);
            self.telem_drops_decode.fetch_add(n as u32, Relaxed);
        }
    }

    pub fn record_nack_sent(&self) {
        self.nacks.fetch_add(1, Relaxed);
        self.telem_nacks_sent.fetch_add(1, Relaxed);
    }

    pub fn record_keyframe_req(&self) {
        self.keyframe_requests.fetch_add(1, Relaxed);
        self.telem_keyframe_reqs.fetch_add(1, Relaxed);
    }

    pub fn add_pkts_expected(&self, n: u32, big: bool) {
        if n > 0 {
            self.telem_pkts_expected.fetch_add(n, Relaxed);
            if big {
                self.telem_pkts_expected_big.fetch_add(n, Relaxed);
            }
        }
    }

    pub fn add_pkts_missing_orig(&self, n: u32, big: bool) {
        if n > 0 {
            self.telem_pkts_missing_orig.fetch_add(n, Relaxed);
            if big {
                self.telem_pkts_missing_big.fetch_add(n, Relaxed);
            }
        }
    }

    #[allow(dead_code)]
    pub fn record_mft_queued(&self, depth: u32) {
        self.telem_mft_queued_max.fetch_max(depth, Relaxed);
    }

    #[allow(dead_code)]
    pub fn record_decode_queue_len(&self, len: u32) {
        self.telem_decode_queue_max.fetch_max(len, Relaxed);
    }

    fn drain_telemetry_samples(&self) -> (TelemetrySamples, u16, u16) {
        let samples = std::mem::take(&mut *self.telem_samples.lock().unwrap());
        let mft_max = self.telem_mft_queued_max.swap(0, Relaxed).min(u16::MAX as u32) as u16;
        let q_max = self.telem_decode_queue_max.swap(0, Relaxed).min(u16::MAX as u32) as u16;
        (samples, mft_max, q_max)
    }

    pub fn take(&self) -> StatsSnapshot {
        let avg = |s: &AtomicU64, n: &AtomicU64| {
            let s = s.swap(0, Relaxed);
            let n = n.swap(0, Relaxed);
            if n == 0 { 0.0 } else { s as f64 / n as f64 / 1000.0 }
        };
        StatsSnapshot {
            frames: self.frames.swap(0, Relaxed),
            bytes: self.bytes.swap(0, Relaxed),
            nacks: self.nacks.swap(0, Relaxed),
            dropped: self.dropped.swap(0, Relaxed),
            keyframe_requests: self.keyframe_requests.swap(0, Relaxed),
            rendered: self.rendered.swap(0, Relaxed),
            latency_max_ms: self.lat_max.swap(0, Relaxed) as f64 / 1000.0,
            latency_avg_ms: avg(&self.lat_sum, &self.lat_n),
            net_avg_ms: avg(&self.net_sum, &self.net_n),
            queue_avg_ms: avg(&self.queue_sum, &self.queue_n),
            decode_avg_ms: avg(&self.decode_sum, &self.decode_n),
            present_avg_ms: avg(&self.present_sum, &self.present_n),
            rtt_ms: self.rtt_us.load(Relaxed) as f64 / 1000.0,
            target_fps: self.target_fps.load(Relaxed),
            target_kbps: self.target_kbps.load(Relaxed),
        }
    }
}

/// NTP-style offset estimate from UDP ping/pong; keeps the lowest-RTT sample.
#[derive(Default)]
pub struct ClockSync {
    offset: AtomicI64,
    valid: AtomicBool,
    samples: Mutex<Vec<(u64, i64)>>,
}

impl ClockSync {
    fn add(&self, rtt: u64, offset: i64) {
        let mut s = self.samples.lock().unwrap();
        s.push((rtt, offset));
        if s.len() > 32 {
            s.remove(0);
        }
        if let Some(best) = s.iter().min_by_key(|(r, _)| *r) {
            self.offset.store(best.1, Relaxed);
            self.valid.store(true, Relaxed);
        }
    }

    pub fn is_valid(&self) -> bool {
        self.valid.load(Relaxed)
    }

    pub fn host_to_local(&self, host_us: u64) -> Option<u64> {
        if !self.valid.load(Relaxed) {
            return None;
        }
        let v = host_us as i64 - self.offset.load(Relaxed);
        (v >= 0).then_some(v as u64)
    }
}

/// One line in client.log (Windows) or stderr.
fn crumb(msg: &str) {
    crate::crumb(msg);
}

pub fn enable_tcp_keepalive(stream: &TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(5))
        .with_interval(Duration::from_secs(2));
    let sock = socket2::SockRef::from(stream);
    let _ = sock.set_keepalive(true);
    let _ = sock.set_tcp_keepalive(&ka);
}

pub fn write_msg(s: &mut TcpStream, ty: u8, payload: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(payload.len() + 5);
    buf.extend_from_slice(&((payload.len() + 1) as u32).to_le_bytes());
    buf.push(ty);
    buf.extend_from_slice(payload);
    s.write_all(&buf)
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub fn read_msg(s: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > 1 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad message length"));
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body)?;
    let ty = body[0];
    body.remove(0);
    Ok((ty, body))
}

/// Everything the UI thread needs to send input. Mouse moves go over UDP
/// (newest wins), everything that must not be lost goes over TCP.
pub struct InputSender {
    /// Messages for the "tcp-tx" thread. Callers (UDP thread, renderer, UI) never touch the
    /// socket themselves, so a slow or stuck TCP write can't freeze video reception.
    tcp: Mutex<Sender<Vec<u8>>>,
    udp: UdpSocket,
    host_udp: SocketAddr,
    token: u32,
    seq: AtomicU32,
    pressed: Mutex<HashMap<u16, std::time::Instant>>,
    stats: Arc<Stats>,
    last_kf_req_us: AtomicU64,
    /// Ctrl <-> Win swap; switchable during the session.
    pub swap_ctrl_cmd: AtomicBool,
    /// Hash of the privacy-screen picture last sent on this TCP connection (None = not synced yet,
    /// Some(None) = cleared/black, Some(Some(h)) = sent that picture).
    sent_privacy_image: Mutex<Option<Option<u64>>>,
}

impl InputSender {
    fn tcp_send(&self, ty: u8, payload: &[u8]) {
        let mut buf = Vec::with_capacity(payload.len() + 5);
        buf.extend_from_slice(&((payload.len() + 1) as u32).to_le_bytes());
        buf.push(ty);
        buf.extend_from_slice(payload);
        if let Ok(tx) = self.tcp.lock() {
            let _ = tx.send(buf);
        }
    }

    /// T_SMALL_PACKETS.
    fn small_packets(&self) {
        self.tcp_send(T_SMALL_PACKETS, &[1]);
    }

    pub fn mouse_move(&self, x: u16, y: u16) {
        let seq = self.seq.fetch_add(1, Relaxed).wrapping_add(1);
        let mut w = Writer::with_capacity(16);
        w.udp_header(U_MOUSE_MOVE, 0, self.token).u32(seq).u16(x).u16(y);
        let _ = self.udp.send_to(&w.0, self.host_udp);
    }

    pub fn mouse_button(&self, button: u8, down: bool, x: u16, y: u16) {
        let mut w = Writer::with_capacity(14);
        w.u8(button).u8(down as u8).u16(x).u16(y).u64(now_us());
        self.tcp_send(T_MOUSE_BUTTON, &w.0);
    }

    /// Game mode: press/release wherever the remote pointer currently is.
    pub fn mouse_button_here(&self, button: u8, down: bool) {
        let mut w = Writer::with_capacity(14);
        w.u8(button).u8(down as u8 | 2).u16(0).u16(0).u64(now_us());
        self.tcp_send(T_MOUSE_BUTTON, &w.0);
    }

    /// Game mode: raw mouse deltas.
    pub fn mouse_relative(&self, mut dx: i32, mut dy: i32) {
        while dx != 0 || dy != 0 {
            let sx = dx.clamp(i16::MIN as i32, i16::MAX as i32);
            let sy = dy.clamp(i16::MIN as i32, i16::MAX as i32);
            dx -= sx;
            dy -= sy;
            let seq = self.seq.fetch_add(1, Relaxed).wrapping_add(1);
            let mut w = Writer::with_capacity(16);
            w.udp_header(U_MOUSE_REL, 0, self.token).u32(seq).i16(sx as i16).i16(sy as i16);
            let _ = self.udp.send_to(&w.0, self.host_udp);
        }
    }

    /// Plain text for the remote clipboard.
    pub fn clipboard(&self, text: &str) {
        let mut w = Writer::with_capacity(text.len() + 1);
        w.u8(CLIP_TEXT).bytes(text.as_bytes());
        if w.0.len() < (1 << 20) - 16 {
            self.tcp_send(T_CLIPBOARD, &w.0);
        }
    }

    /// Rich text (HTML / RTF) for the remote clipboard, falling back to plain text if too large.
    pub fn clipboard_rich(&self, format: u8, plain: &str, rich: &[u8]) {
        if let Some(payload) = encode_rich_clipboard(format, plain, rich) {
            self.tcp_send(T_CLIPBOARD, &payload);
        } else {
            self.clipboard(plain);
        }
    }

    /// Ask the host to execute a power action (`POWER_LOCK` .. `POWER_SHUTDOWN`).
    pub fn send_power_action(&self, action: u8) {
        self.tcp_send(T_POWER_ACTION, &[action]);
    }

    /// Ask the host to enumerate visible top-level application windows for handoff.
    pub fn send_app_list_req(&self, request_id: u32) {
        let mut w = Writer::with_capacity(4);
        w.u32(request_id);
        self.tcp_send(T_APP_LIST_REQ, &w.0);
    }

    /// Request single-app handoff attach for `item_id` with `privacy_mode` (`PRIVACY_MODE_*`).
    pub fn send_app_attach(
        &self,
        operation_id: u32,
        item_id: u64,
        privacy_mode: u8,
        screen: Option<crate::session::Screen>,
    ) {
        if privacy_mode != PRIVACY_MODE_OFF {
            self.sync_privacy_image();
        }
        let payload = encode_app_handoff(&AppHandoffReq {
            operation_id,
            action: APP_ACTION_ATTACH,
            item_id,
            privacy_mode,
            screen,
        });
        self.tcp_send(T_APP_HANDOFF, &payload);
    }

    /// Request returning the handed-off app back to its original display and ending handoff.
    pub fn send_app_detach(&self, operation_id: u32) {
        let payload = encode_app_handoff(&AppHandoffReq {
            operation_id,
            action: APP_ACTION_DETACH,
            item_id: 0,
            privacy_mode: PRIVACY_MODE_OFF,
            screen: None,
        });
        self.tcp_send(T_APP_HANDOFF, &payload);
    }

    /// Announce copied files on the viewer's clipboard to the host (T_CLIPBOARD format 1).
    /// Only effective when `SessionInfo::file_clip_bidir` is true.
    pub fn clipboard_files(&self, clip: &crate::files::ClipFiles) {
        let payload = clip.encode();
        if payload.len() < (1 << 20) - 16 {
            self.tcp_send(T_CLIPBOARD, &payload);
        }
    }

    /// Press `keys` in order and release them in reverse, bypassing the Ctrl/Win swap
    /// (scancodes are what the Mac should see: 0xE05B = Command, 0x38 = Option, 0x1D = Control).
    pub fn combo(&self, keys: &[u16]) {
        let ts = now_us();
        for &k in keys {
            let mut w = Writer::with_capacity(11);
            w.u16(k).u8(1).u64(ts);
            self.tcp_send(T_KEY, &w.0);
        }
        for &k in keys.iter().rev() {
            let mut w = Writer::with_capacity(11);
            w.u16(k).u8(0).u64(ts);
            self.tcp_send(T_KEY, &w.0);
        }
    }

    /// Units of 1/120 wheel notch; dy > 0 scrolls up. `precise`: continuous scrolling (trackpad,
    /// touch), not wheel notches.
    pub fn scroll(&self, dx: i16, dy: i16, precise: bool) {
        let mut w = Writer::with_capacity(13);
        w.i16(dx).i16(dy).u8(if precise { SCROLL_F_PRECISE } else { 0 }).u64(now_us());
        self.tcp_send(T_SCROLL, &w.0);
    }

    fn remap(&self, sc: u16) -> u16 {
        if !self.swap_ctrl_cmd.load(Relaxed) {
            return sc;
        }
        // Ctrl <-> Win so that Ctrl+C/V/Z on Windows become Cmd+C/V/Z on the Mac.
        match sc {
            0x001D => 0xE05B,
            0xE05B => 0x001D,
            0xE01D => 0xE05C,
            0xE05C => 0xE01D,
            x => x,
        }
    }

    /// `scancode`: PC Set-1, extended keys as 0xE0xx.
    pub fn key(&self, scancode: u16, down: bool) {
        let sc = self.remap(scancode);
        let repeat = {
            let mut p = self.pressed.lock().unwrap();
            let now = std::time::Instant::now();
            if down {
                match p.insert(sc, now) {
                    // Auto-repeat comes every <= 0.5 s after <= 1 s delay. An older entry means the
                    // key-up was lost (window switch, swallowed by another hook): lift it first so the
                    // Mac sees a fresh press instead of a "repeat" that input methods ignore.
                    Some(prev) if now.duration_since(prev) > std::time::Duration::from_millis(1100) => {
                        let msg = format!("key heal: sc=0x{sc:x} stuck {} ms", now.duration_since(prev).as_millis());
                        crate::crumb(&msg);
                        let mut w = Writer::with_capacity(11);
                        w.u16(sc).u8(0).u64(now_us());
                        self.tcp_send(T_KEY, &w.0);
                        false
                    }
                    Some(_) => true,
                    None => false,
                }
            } else {
                p.remove(&sc);
                false
            }
        };
        let mut w = Writer::with_capacity(11);
        w.u16(sc).u8(down as u8 | (repeat as u8) << 1).u64(now_us());
        self.tcp_send(T_KEY, &w.0);
    }

    /// Whether pressing `scancode` now (before the Ctrl/Win swap, as passed to `key`) would be the
    /// paste shortcut on a host running `host_os` (OS_WINDOWS / OS_MAC).
    pub fn is_paste(&self, scancode: u16, host_os: u8) -> bool {
        let held: Vec<u16> = self.pressed.lock().unwrap().keys().copied().collect();
        crate::files::is_paste_combo(&held, self.remap(scancode), host_os)
    }

    /// Lift every key we pressed (focus lost) so nothing sticks on the Mac.
    pub fn release_all(&self) {
        let keys: Vec<u16> = self.pressed.lock().unwrap().drain().map(|(k, _)| k).collect();
        for sc in keys {
            let mut w = Writer::with_capacity(3);
            w.u16(sc).u8(0);
            self.tcp_send(T_KEY, &w.0);
        }
        self.tcp_send(T_RELEASE_ALL, &[]);
    }

    /// The window's video area in physical pixels: the host streams at most that much
    /// (same aspect ratio), so a small window costs less and is shown 1:1 without rescaling.
    pub fn viewport(&self, w: u32, h: u32) {
        let mut wr = Writer::with_capacity(4);
        wr.u16(w.min(65535) as u16).u16(h.min(65535) as u16);
        self.tcp_send(T_VIEWPORT, &wr.0);
    }

    /// Sends (or clears, when `None` or empty) the picture for the host's privacy screen in
    /// chunks over the control TCP stream. Deduplicates unchanged images on the same connection.
    pub fn send_privacy_image(&self, bytes: Option<&[u8]>) {
        let data = bytes.filter(|b| !b.is_empty());
        let tag = data.map(fnv64);
        {
            let mut sent = self.sent_privacy_image.lock().unwrap();
            if *sent == Some(tag) {
                return;
            }
            // Nothing was sent yet and there is no picture: the host already defaults to black.
            if sent.is_none() && tag.is_none() {
                *sent = Some(None);
                return;
            }
            *sent = Some(tag);
        }
        match data {
            None => {
                let mut w = Writer::with_capacity(8);
                w.u32(0).u32(0);
                self.tcp_send(T_PRIVACY_IMAGE, &w.0);
            }
            Some(b) => {
                if b.len() as u64 > crate::config::PRIVACY_IMAGE_MAX || crate::config::picture_kind(b).is_none() {
                    return;
                }
                let total = b.len() as u32;
                let mut offset = 0usize;
                while offset < b.len() {
                    let end = (offset + PRIVACY_IMAGE_CHUNK).min(b.len());
                    let chunk = &b[offset..end];
                    let mut w = Writer::with_capacity(8 + chunk.len());
                    w.u32(total).u32(offset as u32).bytes(chunk);
                    self.tcp_send(T_PRIVACY_IMAGE, &w.0);
                    offset = end;
                }
            }
        }
    }

    /// Syncs the viewer's configured privacy-screen picture (from data_dir()) to the host if it
    /// hasn't been sent (or has changed) on this connection.
    pub fn sync_privacy_image(&self) {
        let bytes = crate::config::privacy_image_bytes();
        self.send_privacy_image(bytes.as_deref());
    }

    /// Privacy screen on the host (PRIVACY_MODE_*): its own displays go black (or show the
    /// viewer's picture) or go dark; the stream doesn't. `screen`: for PRIVACY_MODE_DISPLAYS_OFF,
    /// the virtual monitor a Windows host shows meanwhile (超级屏); None: this viewer's screen.
    pub fn privacy(&self, mode: u8, screen: Option<crate::session::Screen>) {
        if mode != PRIVACY_MODE_OFF {
            self.sync_privacy_image();
        }
        let mut w = Writer::with_capacity(8);
        w.u8(mode);
        if let Some((width, height, scale)) = screen.filter(|_| mode == PRIVACY_MODE_DISPLAYS_OFF) {
            w.u16(width).u16(height).u16(scale);
        }
        self.tcp_send(T_PRIVACY, &w.0);
    }

    /// Ask the host to send the files on its clipboard (over the file connection).
    pub fn file_pull(&self) {
        self.tcp_send(T_FILE_PULL, &[]);
    }

    pub fn set_visible(&self, visible: bool) {
        self.tcp_send(T_VISIBILITY, &[visible as u8]);
    }

    /// Immediate keyframe request (manual refresh or new stream start).
    pub fn request_keyframe(&self) {
        let now = now_us().max(1);
        self.last_kf_req_us.store(now, Relaxed);
        self.tcp_send(T_REQUEST_KEYFRAME, &[]);
        self.stats.record_keyframe_req();
    }

    /// Shared 200 ms rate-limited keyframe request used by both UDP reassembly and decoder.
    pub fn request_keyframe_throttled(&self) -> bool {
        self.request_recovery_throttled(None)
    }

    /// Rate-limited recovery request. When `last_decoded` is `Some(id)` (network drop with intact
    /// decoder DPB), the host may emit a compact LTR recovery frame instead of a full IDR.
    pub fn request_recovery_throttled(&self, last_decoded: Option<u32>) -> bool {
        let now = now_us().max(1);
        loop {
            let prev = self.last_kf_req_us.load(Relaxed);
            if prev != 0 && now.saturating_sub(prev) < KEYFRAME_COOLDOWN_US {
                return false;
            }
            if self.last_kf_req_us.compare_exchange_weak(prev, now, Relaxed, Relaxed).is_ok() {
                match last_decoded.filter(|&id| id > 0) {
                    Some(id) => self.tcp_send(T_REQUEST_KEYFRAME, &id.to_le_bytes()),
                    None => self.tcp_send(T_REQUEST_KEYFRAME, &[]),
                }
                self.stats.record_keyframe_req();
                return true;
            }
        }
    }
}

/// Called on `udp-rx` with each complete frame, in place of sending it to `Client::frames`.
/// It must not block: it runs between packets, and the NACK timers run on that thread. The Mac
/// viewer only copies the frame and queues it for its display layer; going through the channel
/// to a thread of its own cost it a wake-up per frame, which on a busy Mac now and then took
/// several ms.
pub type FrameSink = Box<dyn FnMut(Frame) + Send>;

/// Where a consumer puts its FrameSink; `udp-rx` takes it with the next frame. Set it before
/// `signal_video_ready`, so no frame goes to the channel first.
#[derive(Clone, Default)]
pub struct FrameSinkSlot(Arc<Mutex<Option<FrameSink>>>);

impl FrameSinkSlot {
    pub fn set(&self, sink: FrameSink) {
        *self.0.lock().unwrap() = Some(sink);
    }
    fn take(&self) -> Option<FrameSink> {
        self.0.lock().unwrap().take()
    }
}

pub struct Client {
    pub info: SessionInfo,
    pub input: Arc<InputSender>,
    pub stats: Arc<Stats>,
    pub audio: Arc<AudioQueue>,
    pub frames: Receiver<Frame>,
    pub frame_sink: FrameSinkSlot,
    pub events: Receiver<Event>,
    pub closer: Closer,
}

impl Client {
    /// Signals `udp-rx` to send `U_HELLO` and start receiving video.
    pub fn signal_video_ready(&self) {
        self.stats.video_ready.store(true, Relaxed);
    }

    /// The control connection's socket (the Mac viewer asks which interface it uses).
    #[cfg(unix)]
    pub fn tcp_fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        self.closer.tcp.as_raw_fd()
    }
}

/// Receive threads must not wait behind the decoder or the UI: the highest priority an app
/// thread gets (Windows: time-critical; macOS: the user-interactive QoS class).
pub fn raise_thread_priority() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
    #[cfg(target_os = "ios")]
    unsafe {
        extern "C" {
            fn pthread_set_qos_class_self_np(qos: u32, relative_priority: i32) -> i32;
        }
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

/// A HelloAck too short to parse: not a uulan host of a compatible version.
const SHORT_HELLO_ACK: &str = "被控端的回复不完整：它可能不是 uulan，或两边的 uulan 版本不一致，请都更新到最新版";
/// No HelloAck in 15 s.
const HELLO_ACK_TIMEOUT: &str = "等了 15 秒被控端还没有回应：对方电脑可能卡住了或网络很差，请稍后再试";
/// Closed without a HelloAck: hosts before the refusal reasons, or not uulan at all.
const HELLO_ACK_CLOSED: &str = "被控端没有回应就断开了连接：对方的 uulan 可能太旧，请两边都更新到最新版后再试";

/// The Hello message. After the password, optional and in this order (older hosts stop reading
/// early): the window's video area (0×0 = none), then the screen it is shown on.
fn hello(p: &Params) -> Vec<u8> {
    let pw = p.password.as_bytes();
    let flags = if p.cursor_in_video { F_CURSOR_IN_VIDEO } else { 0 }
        | if p.audio { F_AUDIO } else { 0 }
        | if p.clipboard { F_CLIPBOARD | F_FILE_CLIP | F_FILE_CLIP_BIDIR } else { 0 }
        | F_TELEMETRY
        | F_FILE_BROWSE
        | if p.chroma_444 { F_CHROMA_444 } else { 0 };
    let mut w = Writer::default();
    w.u16(VERSION)
        .u16(p.width)
        .u16(p.height)
        .u16(p.fps)
        .u32(p.bitrate_kbps)
        .u8(if p.riv { CODEC_RIV } else if p.hevc { CODEC_HEVC } else { CODEC_H264 })
        .u8(flags)
        .u32(p.display_id)
        .u16(pw.len() as u16)
        .bytes(pw);
    let (vw, vh) = p.viewport.filter(|v| v.0 > 0 && v.1 > 0).unwrap_or((0, 0));
    let (sw, sh, scale) = p.screen.filter(|s| s.0 > 0 && s.1 > 0).unwrap_or((0, 0, 0));
    let stream_flags = if p.regions {
        use crate::regions::{CAP_444, CAP_DUAL_ATLAS, CAP_REGIONS, CAP_TIERS};
        CAP_REGIONS | CAP_TIERS | CAP_DUAL_ATLAS | if p.chroma_444 { CAP_444 } else { 0 }
    } else {
        0
    };
    // Fixed positional trailers so older v1.0.0 hosts read viewport/screen/stream normally and
    // ignore the trailing ext_flags u32.
    let mut ext = EXT_CAPS_VIEWER | if p.wan { CAP_OPUS_AUDIO | CAP_WAN_MODE } else { 0 };
    if p.parent_token.is_some() {
        ext &= !CAP_APP_HANDOFF;
    }
    w.u16(vw).u16(vh).u16(sw).u16(sh).u16(scale).u32(stream_flags).u32(ext);
    w.0
}

pub fn connect(host: &str, port: u16, p: &Params) -> Result<Client> {
    let addr = (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.find(|a| a.is_ipv4()))
        .ok_or_else(|| anyhow!(crate::session::host_not_found(host)))?;
    // Shown to the user as is (every viewer).
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| anyhow!(crate::session::connect_failed(addr, &e)))?;
    tcp.set_nodelay(true)?;
    enable_tcp_keepalive(&tcp);

    if let Some(parent_token) = p.parent_token {
        let mut aux = p.clone();
        aux.audio = false;
        aux.clipboard = false;
        aux.password.clear();
        let mut payload = Vec::with_capacity(4 + 64);
        payload.extend_from_slice(&parent_token.to_le_bytes());
        payload.extend_from_slice(&hello(&aux));
        write_msg(&mut tcp, T_POPOUT_HELLO, &payload)?;
    } else {
        write_msg(&mut tcp, T_HELLO, &hello(p))?;
    }

    let (body, early_events) = read_hello_ack(&mut tcp)?;
    let mut r = Reader::new(&body);
    let status = r.u8().ok_or_else(|| anyhow!(SHORT_HELLO_ACK))?;
    if status != 0 {
        bail!("{}", crate::session::hello_refused(status, r.rest()));
    }
    let parse = || -> Option<SessionInfo> {
        let mut r = Reader::new(&body[1..]);
        Some(SessionInfo {
            addr,
            token: r.u32()?,
            udp_port: r.u16()?,
            width: r.u16()? as u32,
            height: r.u16()? as u32,
            fps: r.u16()? as u32,
            bitrate_kbps: r.u32()?,
            hevc: false,
            riv: false,
            chroma_444: false,
            audio: false,
            clipboard: false,
            file_clip: false,
            file_clip_bidir: false,
            file_browse: false,
            cursor_in_video: false,
            telemetry: false,
            display_id: 0,
            displays: Vec::new(),
            host_name: String::new(),
            host_os: OS_MAC,
            caps: 0,
            regions: false,
            dual_atlas: false,
        })
        .and_then(|mut info| {
            let codec = r.u8()?;
            info.hevc = codec == CODEC_HEVC;
            info.riv = codec == CODEC_RIV;
            let granted = r.u8()?;
            info.audio = granted & F_AUDIO != 0;
            info.clipboard = granted & F_CLIPBOARD != 0;
            info.file_clip = granted & F_FILE_CLIP != 0 && info.clipboard;
            info.file_clip_bidir = granted & F_FILE_CLIP_BIDIR != 0 && info.file_clip;
            info.file_browse = granted & F_FILE_BROWSE != 0;
            info.cursor_in_video = granted & F_CURSOR_IN_VIDEO != 0;
            info.telemetry = granted & F_TELEMETRY != 0;
            info.chroma_444 = granted & F_CHROMA_444 != 0;
            info.display_id = r.u32()?;
            info.displays = read_displays(&mut r)?;
            info.host_name = r.str8()?;
            info.host_os = r.u8().unwrap_or(OS_MAC);
            info.caps = r.u32().unwrap_or_else(|| legacy_caps(info.host_os));
            let stream = if p.regions { r.u32().unwrap_or(0) } else { 0 };
            use crate::regions::{CAP_444, CAP_DUAL_ATLAS, CAP_REGIONS, CAP_TIERS};
            let needed = CAP_REGIONS | CAP_TIERS | if info.chroma_444 { CAP_444 } else { 0 };
            info.regions = info.hevc && stream & needed == needed;
            info.dual_atlas = info.regions && stream & CAP_DUAL_ATLAS != 0;
            Some(info)
        })
    };
    let info = parse().ok_or_else(|| anyhow!(SHORT_HELLO_ACK))?;

    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    // Big enough for a 4K keyframe burst; macOS caps it at kern.ipc.maxsockbuf (8 MB).
    for mb in [16, 8, 6, 4, 2] {
        if sock.set_recv_buffer_size(mb << 20).is_ok() {
            break;
        }
    }
    let _ = sock.set_send_buffer_size(1 << 20);
    let _ = sock.set_tos(0xB8);
    sock.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
    let udp: UdpSocket = sock.into();
    udp.set_read_timeout(Some(Duration::from_millis(2)))?;
    let host_udp = SocketAddr::new(addr.ip(), info.udp_port);

    let stats = Arc::new(Stats::default());
    stats.target_fps.store(info.fps.max(1), Relaxed);
    stats.target_kbps.store(info.bitrate_kbps, Relaxed);
    let audio = Arc::new(AudioQueue::default());
    let stop = Arc::new(AtomicBool::new(false));
    let closer = Closer { stop: stop.clone(), tcp: tcp.try_clone()? };
    let (tcp_tx, tcp_rx) = channel::<Vec<u8>>();
    {
        let mut w = tcp.try_clone()?;
        let _ = w.set_write_timeout(Some(Duration::from_secs(5)));
        std::thread::Builder::new().name("tcp-tx".into()).spawn(move || {
            while let Ok(msg) = tcp_rx.recv() {
                let t0 = Instant::now();
                if w.write_all(&msg).is_err() {
                    // Wake tcp-rx immediately instead of leaving it blocked on silent link loss.
                    let _ = w.shutdown(std::net::Shutdown::Both);
                    break;
                }
                let ms = t0.elapsed().as_millis();
                if ms >= 50 {
                    crumb(&format!("tcp write of {} bytes took {ms} ms", msg.len()));
                }
            }
        })?;
    }
    let input_bind: SocketAddr = match host_udp {
        SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
        SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
    };
    let input_udp = UdpSocket::bind(input_bind).context("bind input UDP socket")?;
    input_udp.set_nonblocking(true)?;
    let input = Arc::new(InputSender {
        tcp: Mutex::new(tcp_tx),
        udp: input_udp,
        host_udp,
        token: info.token,
        seq: AtomicU32::new(0),
        pressed: Mutex::new(HashMap::new()),
        stats: stats.clone(),
        last_kf_req_us: AtomicU64::new(0),
        // Ctrl<->Win only makes Ctrl+C mean Cmd+C on a Mac; a Windows host gets keys as they are.
        swap_ctrl_cmd: AtomicBool::new(p.swap_ctrl_cmd && info.host_os == OS_MAC),
        sent_privacy_image: Mutex::new(None),
    });

    let (ev_tx, ev_rx) = channel();
    for ev in early_events {
        let _ = ev_tx.send(ev);
    }

    let tcp_shutdown = tcp.try_clone()?;
    let notices = ev_tx.clone();
    {
        let mut tcp = tcp;
        let stop = stop.clone();
        let stats = stats.clone();
        std::thread::Builder::new().name("tcp-rx".into()).spawn(move || {
            #[cfg(target_os = "ios")]
            raise_thread_priority();
            let mut last_targets_rev: Option<u32> = None;
            let reason = loop {
                if stop.load(Relaxed) {
                    return; // closed on purpose: no Disconnected event
                }
                match read_msg(&mut tcp) {
                    Ok((ty, body)) => {
                        if ty == T_STREAM_SIZE && body.len() >= 8 {
                            let mut r = Reader::new(&body);
                            if let (Some(w), Some(h), Some(id)) = (r.u16(), r.u16(), r.u32()) {
                                stats.pending_size.store((w as u64) << 48 | (h as u64) << 32 | id as u64, Relaxed);
                            }
                            continue;
                        }
                        if let Some(ev) = parse_event(ty, &body) {
                            if let Event::StreamTargets { fps, kbps, revision, .. } = &ev {
                                let accept = last_targets_rev.map_or(true, |prev| *revision >= prev);
                                if accept {
                                    last_targets_rev = Some(*revision);
                                    if *fps > 0 {
                                        stats.target_fps.store(*fps as u32, Relaxed);
                                    }
                                    if *kbps > 0 {
                                        stats.target_kbps.store(*kbps, Relaxed);
                                    }
                                }
                            }
                            if ev_tx.send(ev).is_err() {
                                break "receiver gone".to_string();
                            }
                        }
                    }
                    Err(e) => break crate::session::connection_broke(&e),
                }
            };
            if stop.swap(true, Relaxed) {
                return;
            }
            let _ = ev_tx.send(Event::Disconnected(reason));
        })?;
    }

    let (mut rx, frame_rx) = UdpRx::new(udp, host_udp, info.token, info.telemetry, input.clone(), audio.clone(), stop, notices);
    rx.wan = p.wan;
    let opus_caps = CAP_OPUS_AUDIO | CAP_WAN_MODE;
    if p.wan && info.audio && info.caps & opus_caps == opus_caps {
        rx.opus = Some(Box::new(crate::audio_codec::Decoder::new().map_err(anyhow::Error::msg)?));
    }
    rx.regions = info.regions;
    rx.tcp_shutdown = Some(tcp_shutdown);
    if !p.wan && (std::env::var_os("UULAN_SMALL_PACKETS").is_some() || SMALL_PACKET_HOSTS.lock().unwrap().contains(&addr.ip())) {
        rx.ask_small_packets(now_us());
    }
    let frame_sink = rx.sink_slot.clone();
    std::thread::Builder::new().name("udp-rx".into()).spawn(move || rx.run())?;

    Ok(Client { info, input, stats, audio, frames: frame_rx, frame_sink, events: ev_rx, closer })
}

fn read_hello_ack(tcp: &mut TcpStream) -> Result<(Vec<u8>, Vec<Event>)> {
    // Older Mac hosts (<= v0.4.0) started CursorMonitor before sending T_HELLO_ACK, so
    // T_CURSOR_SHAPE (0x07) / T_CURSOR_SET (0x08) could arrive ahead of T_HELLO_ACK.
    // Buffer a small number of those early cursor messages within the same 15 s deadline.
    const MAX_EARLY: usize = 16;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut early = Vec::new();
    let mut skipped = 0usize;
    let res = loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
            break Err(anyhow!(HELLO_ACK_TIMEOUT));
        };
        tcp.set_read_timeout(Some(rem))?;
        let (ty, body) = match read_msg(tcp) {
            Ok(m) => m,
            Err(e) => {
                break Err(match e.kind() {
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => anyhow!(HELLO_ACK_TIMEOUT),
                    io::ErrorKind::UnexpectedEof => anyhow!(HELLO_ACK_CLOSED),
                    io::ErrorKind::InvalidData => anyhow!(SHORT_HELLO_ACK),
                    _ => anyhow!(crate::session::connection_broke(&e)),
                })
            }
        };
        if ty == T_HELLO_ACK {
            break Ok((body, early));
        }
        if matches!(ty, T_CURSOR_SHAPE | T_CURSOR_SET) && skipped < MAX_EARLY {
            skipped += 1;
            if let Some(ev) = parse_event(ty, &body) {
                early.push(ev);
            }
            continue;
        }
        break Err(anyhow!("被控端的回复无法识别（类型 {ty:#04x}）：它可能不是 uulan，或两边的 uulan 版本不一致，请都更新到最新版"));
    };
    let _ = tcp.set_read_timeout(None);
    res
}

fn parse_event(ty: u8, body: &[u8]) -> Option<Event> {
    let mut r = Reader::new(body);
    match ty {
        T_CURSOR_SHAPE => {
            let id = r.u32()?;
            let hot_x = r.u16()?;
            let hot_y = r.u16()?;
            let w = r.u16()?;
            let h = r.u16()?;
            let bgra = r.bytes(w as usize * h as usize * 4)?.to_vec();
            Some(Event::CursorShape { id, hot_x, hot_y, w, h, bgra })
        }
        T_CURSOR_SET => Some(Event::CursorSet(r.u32()?)),
        T_BYE => Some(Event::Bye(r.u8()?)),
        T_STREAM_TARGETS => {
            if body.len() != 12 {
                return None;
            }
            let schema = r.u8()?;
            if schema != STREAM_TARGETS_SCHEMA {
                return None;
            }
            let reason = r.u8()?;
            let fps = r.u16()?;
            let kbps = r.u32()?;
            let revision = r.u32()?;
            Some(Event::StreamTargets { reason, fps, kbps, revision })
        }
        T_CLIPBOARD => match r.u8()? {
            CLIP_TEXT => Some(Event::Clipboard(String::from_utf8_lossy(r.rest()).into_owned())),
            f @ (CLIP_FILES | CLIP_IMAGE) => {
                crate::files::ClipFiles::decode_msg(&[&[f][..], r.rest()].concat()).map(Event::ClipboardFiles)
            }
            f @ (CLIP_HTML | CLIP_RTF) => {
                let (plain, rich) = decode_rich_clipboard(r.rest())?;
                Some(Event::ClipboardRich { format: f, plain, rich })
            }
            _ => None,
        },
        T_PRIVACY => Some(Event::Privacy(r.u8()?)),
        T_SECURE_DESKTOP => Some(Event::SecureDesktop(r.u8()? != 0)),
        T_INPUT_BLOCKED => Some(Event::InputBlocked(match r.u8()? {
            0 => None,
            _ => Some(String::from_utf8_lossy(r.rest()).into_owned()),
        })),
        T_HOST_ERROR => {
            let retry = r.u8()? & HOST_ERROR_RETRY != 0;
            let text = String::from_utf8_lossy(r.rest()).trim().to_string();
            (!text.is_empty()).then_some(Event::HostError { retry, text })
        }
        T_CHROMA => Some(Event::Chroma(r.u8()? != 0)),
        T_POWER_ACTION => {
            let ok = r.u8()? == 0;
            let message = String::from_utf8_lossy(r.rest()).trim().to_string();
            Some(Event::PowerResult { ok, message })
        }
        T_INPUT_FROZEN => Some(Event::InputFrozen(r.u8()? != 0)),
        T_APP_LIST => decode_app_list(body).map(Event::AppList),
        T_APP_STATE => decode_app_state(body).map(Event::AppState),
        _ => None,
    }
}

/// One XOR FEC parity group covering fragments `[start .. start + size)`.
struct FecGroup {
    start: u16,
    size: u8,
    xor_len: u16,
    payload: Vec<u8>,
}

/// One frame being reassembled. `count == 0` means "known missing, no packet seen yet".
struct Asm {
    count: u16,
    /// Bytes per fragment (all but the last).
    unit: usize,
    got: u16,
    have: Vec<bool>,
    counted_missing: Vec<bool>,
    whole_frame_missed: bool,
    data: Vec<u8>,
    last_len: usize,
    key: bool,
    ltr: bool,
    region: bool,
    cap: u64,
    first_seen: u64,
    last_nack: u64,
    nacks: u8,
    /// Highest fragment index received + 1 (0 = none yet).
    hi: u16,
    /// `hi` as of the previous tick: a hole below it is a loss, not a packet still on the wire.
    prev_hi: u16,
    /// Link-alive time (UdpRx::alive_now) when the frame was first known / a fragment last arrived.
    first_alive: u64,
    last_rx_alive: u64,
    /// When each fragment was last NACKed, link-alive time (0 = never). `last_nack` too.
    nacked_at: Vec<u64>,
    /// NACKs sent per fragment: the retry interval doubles each time, at most NACK_TRIES.
    nack_tries: Vec<u8>,
    fec_groups: Vec<FecGroup>,
    rs_parity: Vec<(u16, Vec<u8>)>,
    rs_parity_total: u16,
    rs_last_len: u16,
}

impl Asm {
    fn placeholder(now: u64, alive: u64) -> Self {
        Asm {
            count: 0,
            unit: MAX_PAYLOAD,
            got: 0,
            have: Vec::new(),
            counted_missing: Vec::new(),
            whole_frame_missed: false,
            data: Vec::new(),
            last_len: 0,
            key: false,
            ltr: false,
            region: false,
            cap: 0,
            first_seen: now,
            last_nack: 0,
            nacks: 0,
            hi: 0,
            prev_hi: 0,
            first_alive: alive,
            last_rx_alive: 0,
            nacked_at: Vec::new(),
            nack_tries: Vec::new(),
            fec_groups: Vec::new(),
            rs_parity: Vec::new(),
            rs_parity_total: 0,
            rs_last_len: 0,
        }
    }
    fn init(&mut self, count: u16, unit: usize, stats: &Stats) {
        self.count = count;
        self.unit = unit;
        self.have = vec![false; count as usize];
        self.counted_missing = vec![self.whole_frame_missed; count as usize];
        self.nacked_at = vec![0; count as usize];
        self.nack_tries = vec![0; count as usize];
        self.data = vec![0; count as usize * unit];
        stats.add_pkts_expected(count as u32, self.big());
        if self.whole_frame_missed {
            stats.add_pkts_missing_orig(count as u32, self.big());
        }
    }
    fn complete(&self) -> bool {
        self.count > 0 && self.got == self.count
    }
    fn big(&self) -> bool {
        self.count > BIG_FRAME_PKTS
    }
    fn count_remaining_missing(&mut self, stats: &Stats) {
        if self.count == 0 {
            return;
        }
        let mut newly = 0u32;
        for i in 0..self.count as usize {
            if !self.have[i] && !self.counted_missing[i] {
                self.counted_missing[i] = true;
                newly += 1;
            }
        }
        stats.add_pkts_missing_orig(newly, self.big());
    }
    fn try_recover_fec(&mut self, stats: &Stats) {
        if self.count == 0 || self.fec_groups.is_empty() {
            return;
        }
        let count = self.count as usize;
        loop {
            let mut progressed = false;
            let mut i = 0usize;
            while i < self.fec_groups.len() {
                let s = self.fec_groups[i].start as usize;
                let e = s + self.fec_groups[i].size as usize;
                if e > count {
                    self.fec_groups.swap_remove(i);
                    continue;
                }
                let mut missing = 0usize;
                let mut miss_idx = 0usize;
                for idx in s..e {
                    if !self.have[idx] {
                        missing += 1;
                        miss_idx = idx;
                        if missing > 1 {
                            break;
                        }
                    }
                }
                if missing == 0 {
                    self.fec_groups.swap_remove(i);
                    continue;
                }
                if missing > 1 {
                    i += 1;
                    continue;
                }
                let g = self.fec_groups.swap_remove(i);
                let mut rec_len = g.xor_len;
                for idx in s..e {
                    if idx != miss_idx {
                        let flen = if idx == count - 1 { self.last_len } else { self.unit };
                        rec_len ^= flen as u16;
                    }
                }
                let rlen = rec_len as usize;
                let ok_len = if miss_idx == count - 1 {
                    rlen > 0 && rlen <= self.unit && rlen <= g.payload.len()
                } else {
                    rlen == self.unit && rlen <= g.payload.len()
                };
                if !ok_len {
                    continue;
                }
                let dst_off = miss_idx * self.unit;
                let mut recovered = g.payload[..rlen].to_vec();
                for idx in s..e {
                    if idx != miss_idx {
                        let flen = if idx == count - 1 { self.last_len } else { self.unit };
                        let n = flen.min(rlen);
                        let src_off = idx * self.unit;
                        for (d, &b) in recovered[..n].iter_mut().zip(&self.data[src_off..src_off + n]) {
                            *d ^= b;
                        }
                    }
                }
                self.data[dst_off..dst_off + rlen].copy_from_slice(&recovered);
                self.have[miss_idx] = true;
                self.got += 1;
                self.hi = self.hi.max(miss_idx as u16 + 1);
                if miss_idx == count - 1 {
                    self.last_len = rlen;
                }
                stats.fec_recovered.fetch_add(1, Relaxed);
                progressed = true;
            }
            if !progressed || self.complete() || self.fec_groups.is_empty() {
                break;
            }
        }
    }

    fn try_recover_rs(&mut self, stats: &Stats) {
        if self.count == 0 || self.complete() || self.rs_parity_total == 0 || self.rs_parity.is_empty() {
            return;
        }
        let count = self.count as usize;
        let missing = count.saturating_sub(self.got as usize);
        if missing == 0 || self.rs_parity.len() < missing {
            return;
        }
        let shard_size = self.unit;
        if shard_size == 0 || shard_size % 2 != 0 {
            return;
        }
        let recovery_count = self.rs_parity_total as usize;
        if !reed_solomon_simd::ReedSolomonDecoder::supports(count, recovery_count) {
            return;
        }
        let Ok(mut dec) = reed_solomon_simd::ReedSolomonDecoder::new(count, recovery_count, shard_size) else {
            return;
        };
        let mut pad = Vec::new();
        for idx in 0..count {
            if !self.have[idx] {
                continue;
            }
            let off = idx * shard_size;
            let shard = if idx == count - 1 && self.last_len < shard_size {
                pad.clear();
                pad.extend_from_slice(&self.data[off..off + self.last_len]);
                pad.resize(shard_size, 0);
                &pad[..]
            } else {
                &self.data[off..off + shard_size]
            };
            if dec.add_original_shard(idx, shard).is_err() {
                return;
            }
        }
        for (pidx, payload) in &self.rs_parity {
            if payload.len() != shard_size {
                continue;
            }
            if dec.add_recovery_shard(*pidx as usize, payload).is_err() {
                return;
            }
        }
        let Ok(result) = dec.decode() else {
            return;
        };
        let mut recovered = 0u64;
        for (idx, shard) in result.restored_original_iter() {
            if idx >= count || self.have[idx] {
                continue;
            }
            let off = idx * shard_size;
            if idx == count - 1 {
                let rlen = self.rs_last_len as usize;
                if rlen == 0 || rlen > shard_size {
                    continue;
                }
                self.data[off..off + rlen].copy_from_slice(&shard[..rlen]);
                self.last_len = rlen;
            } else {
                self.data[off..off + shard_size].copy_from_slice(&shard[..shard_size]);
            }
            self.have[idx] = true;
            self.got += 1;
            self.hi = self.hi.max(idx as u16 + 1);
            recovered += 1;
        }
        if recovered > 0 {
            stats.fec_recovered.fetch_add(recovered, Relaxed);
        }
    }
}

struct UdpRx {
    wan: bool,
    opus: Option<Box<crate::audio_codec::Decoder>>,
    opus_seq: Option<u32>,
    /// Region packets were granted: others are dropped.
    regions: bool,
    sock: UdpSocket,
    host: SocketAddr,
    token: u32,
    telemetry_enabled: bool,
    video_interval_bytes: u64,
    telem_seq: u32,
    frames: BTreeMap<u32, Asm>,
    next: Option<u32>,
    max_seen: u32,
    /// Highest frame the host has finished sending (U_HEARTBEAT: hosts send one right after each
    /// frame, and every 20 ms when idle). Whatever of it is still missing was lost, not still on
    /// the wire, so it is NACKed at once instead of when the next frame shows up.
    sent_through: u32,
    /// Run `tick` now rather than at the next 1 ms (a heartbeat reported a frame still missing).
    tick_now: bool,
    waiting_key: bool,
    first_video_us: u64,
    first_activity_us: u64,
    hello_sent: bool,
    hello_sent_us: u64,
    last_hello: u64,
    last_reprobe_us: u64,
    last_ping: u64,
    last_telemetry: u64,
    last_tick: u64,
    last_delivered: u32,
    /// Smallest-recent RTT for the NACK timers (one late pong must not stretch them).
    rtt_us: u64,
    /// Link-alive clock: follows the wall clock while packets keep arriving, but a silence adds
    /// at most ALIVE_GAP_US. A Mac's Wi-Fi radio leaves the AP's channel for ~90 ms every ~0.5 s
    /// (AWDL); nothing arrives then and our NACKs wait in its queue. NACK retries and give-up
    /// timers run on this clock, so a stall doesn't become duplicate NACKs and dropped frames.
    last_rx_us: u64,
    alive_at_rx: u64,
    /// NACK -> repair delay (link-alive µs), following its recent peak: after a stall the AP
    /// sends its backlog first, so repairs take several RTTs and retrying sooner duplicates them.
    repair_us: u64,
    tx: Sender<Frame>,
    sink_slot: FrameSinkSlot,
    /// Taken from `sink_slot`: complete frames go here instead of to `tx`.
    sink: Option<FrameSink>,
    input: Arc<InputSender>,
    stats: Arc<Stats>,
    clock: Arc<ClockSync>,
    audio: Arc<AudioQueue>,
    stop: Arc<AtomicBool>,
    notices: Sender<Event>,
    tcp_shutdown: Option<TcpStream>,
    /// A full-size fragment is missing since then and none has arrived after it (0 = none is), and
    /// the heartbeats received meanwhile.
    big_lost_us: u64,
    big_lost_heartbeats: u32,
    /// When the host was asked for small packets (0 = it wasn't), and whether it sent some.
    small_asked_us: u64,
    small_seen: bool,
    small_told: bool,
    /// Debug: drop this fraction of incoming video packets (UULAN_DROP=percent).
    drop_rate: f64,
    /// Debug: drop video packets that don't fit this MTU (UULAN_MTU=bytes).
    mtu: usize,
    rng: u64,
}

const ALIVE_GAP_US: u64 = 2000;

fn video_payload_size(flags: u8) -> usize {
    if flags & VIDEO_F_TINY != 0 {
        TINY_PAYLOAD
    } else if flags & VIDEO_F_SMALL != 0 {
        SMALL_PAYLOAD
    } else {
        MAX_PAYLOAD
    }
}

impl UdpRx {
    /// The receive side of a session (`run` it on a thread of its own) and where its frames go
    /// unless a FrameSink is set.
    fn new(
        sock: UdpSocket,
        host: SocketAddr,
        token: u32,
        telemetry_enabled: bool,
        input: Arc<InputSender>,
        audio: Arc<AudioQueue>,
        stop: Arc<AtomicBool>,
        notices: Sender<Event>,
    ) -> (Self, Receiver<Frame>) {
        let (tx, frames) = channel();
        let rx = UdpRx {
            wan: false,
            opus: None,
            opus_seq: None,
            regions: false,
            sock,
            host,
            token,
            telemetry_enabled,
            video_interval_bytes: 0,
            telem_seq: 0,
            frames: BTreeMap::new(),
            next: None,
            max_seen: 0,
            sent_through: 0,
            tick_now: false,
            waiting_key: false,
            first_video_us: 0,
            first_activity_us: 0,
            hello_sent: false,
            hello_sent_us: 0,
            last_hello: 0,
            last_reprobe_us: 0,
            last_ping: 0,
            last_telemetry: 0,
            last_tick: 0,
            rtt_us: 0,
            last_rx_us: 0,
            alive_at_rx: 0,
            repair_us: 0,
            last_delivered: 0,
            tx,
            sink_slot: FrameSinkSlot::default(),
            sink: None,
            stats: input.stats.clone(),
            input,
            clock: Arc::new(ClockSync::default()),
            audio,
            stop,
            notices,
            tcp_shutdown: None,
            big_lost_us: 0,
            big_lost_heartbeats: 0,
            small_asked_us: 0,
            small_seen: false,
            small_told: false,
            mtu: std::env::var("UULAN_MTU").ok().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX),
            drop_rate: std::env::var("UULAN_DROP").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 100.0,
            rng: 0x9E37_79B9_7F4A_7C15 ^ now_us(),
        };
        (rx, frames)
    }

    fn alive_now(&self, now: u64) -> u64 {
        if self.last_rx_us == 0 {
            now
        } else {
            self.alive_at_rx + now.saturating_sub(self.last_rx_us).min(if self.wan { 100_000 } else { ALIVE_GAP_US })
        }
    }

    fn note_repair(&mut self, d: u64) {
        let d = d.min(if self.wan { 400_000 } else { 100_000 });
        // Peak-hold with a slow decay: one quick repair must not undo a slow one.
        self.repair_us = d.max(self.repair_us - self.repair_us / 16);
    }

    fn simulated_loss(&mut self) -> bool {
        if self.drop_rate <= 0.0 {
            return false;
        }
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng % 1_000_000) as f64 / 1_000_000.0 < self.drop_rate
    }

    fn ask_small_packets(&mut self, now: u64) {
        self.small_asked_us = now.max(1);
        self.input.small_packets();
    }

    /// Full-size fragments are known to be missing (NACKed, or frames nothing came of).
    fn note_big_lost(&mut self, now: u64) {
        if self.big_lost_us == 0 {
            self.big_lost_us = now.max(1);
            self.big_lost_heartbeats = 0;
        }
    }

    /// A path with a small MTU (VPN, tunnel) can drop every full-size packet without a word: the
    /// connection is up and small packets arrive, but the picture stays black. Ask for small ones.
    fn check_packet_size(&mut self, now: u64) {
        if self.big_lost_us == 0 || self.small_seen {
            return;
        }
        if self.small_asked_us == 0 {
            if now.saturating_sub(self.big_lost_us) >= BIG_LOST_US && self.big_lost_heartbeats >= BIG_LOST_HEARTBEATS {
                crumb("full-size video packets never arrive, small ones do: asking for small packets");
                self.ask_small_packets(now);
            }
        } else if !self.small_told && now.saturating_sub(self.small_asked_us.max(self.big_lost_us)) >= SMALL_ANSWER_US {
            self.small_told = true;
            crumb("the host doesn't know small packets");
            let _ = self.notices.send(Event::Notice(SMALL_PACKETS_UNSUPPORTED.into()));
        }
    }

    fn send_nack(&self, id: u32, missing: &[u16]) {
        let mut w = Writer::with_capacity(16 + missing.len() * 2);
        w.udp_header(U_NACK, 0, self.token).u32(id).u16(missing.len() as u16);
        for &i in missing {
            w.u16(i);
        }
        self.send(&w.0);
        self.stats.record_nack_sent();
    }

    fn send_hello(&mut self, now: u64) {
        self.last_hello = now;
        let mut w = Writer::with_capacity(12);
        w.udp_header(U_HELLO, 0, self.token).u32(self.last_delivered);
        self.send(&w.0);
    }

    fn send_ping(&mut self, now: u64) {
        self.last_ping = now;
        let mut w = Writer::with_capacity(16);
        w.udp_header(U_PING, 0, self.token).u64(now);
        self.send(&w.0);
    }

    fn send_telemetry(&mut self, interval_ms: u16) {
        self.telem_seq = self.telem_seq.wrapping_add(1);
        let (mut samples, mft_queued_max, decode_queue_max) = self.stats.drain_telemetry_samples();
        let (rtt_min_us, rtt_p95_us) = min_p95(&mut samples.rtt);
        let (cap_to_rx_avg_us, cap_to_rx_p95_us) = avg_p95(&mut samples.cap_to_rx);
        let (reasm_avg_us, reasm_p95_us) = avg_p95(&mut samples.reasm);
        let (queue_avg_us, queue_p95_us) = avg_p95(&mut samples.queue);
        let (decode_avg_us, decode_p95_us) = avg_p95(&mut samples.decode);
        let (present_avg_us, present_p95_us) = avg_p95(&mut samples.present);
        let (e2e_avg_us, e2e_p95_us) = avg_p95(&mut samples.e2e);

        let mut flags = 0u8;
        if self.clock.is_valid() {
            flags |= TELEM_F_CLOCK_VALID;
        }
        if self.stats.flag_vsync.load(Relaxed) {
            flags |= TELEM_F_VSYNC;
        }
        if self.stats.flag_tearing.load(Relaxed) {
            flags |= TELEM_F_TEARING;
        }

        let bytes = std::mem::take(&mut self.video_interval_bytes);
        let direct = self.wan && self.stats.direct_path.load(Relaxed) && interval_ms > 0;
        if direct { flags |= TELEM_F_DIRECT_RATE; }
        let mut w = Writer::with_capacity(8 + 116);
        w.udp_header(U_TELEMETRY, 0, self.token)
            .u8(TELEMETRY_SCHEMA)
            .u8(flags)
            .u16(interval_ms)
            .u32(self.telem_seq)
            .u32(self.last_delivered)
            .u32(rtt_min_us)
            .u32(rtt_p95_us)
            .u32(cap_to_rx_avg_us)
            .u32(cap_to_rx_p95_us)
            .u32(reasm_avg_us)
            .u32(reasm_p95_us)
            .u32(queue_avg_us)
            .u32(queue_p95_us)
            .u32(decode_avg_us)
            .u32(decode_p95_us)
            .u32(present_avg_us)
            .u32(present_p95_us)
            .u32(e2e_avg_us)
            .u32(e2e_p95_us)
            .u32(self.stats.telem_frames_rx.load(Relaxed))
            .u32(self.stats.telem_frames_rendered.load(Relaxed))
            .u32(self.stats.telem_drops_net.load(Relaxed))
            .u32(self.stats.telem_drops_decode.load(Relaxed))
            .u32(self.stats.telem_nacks_sent.load(Relaxed))
            .u32(self.stats.telem_keyframe_reqs.load(Relaxed))
            .u32(self.stats.telem_pkts_expected.load(Relaxed))
            .u32(self.stats.telem_pkts_missing_orig.load(Relaxed))
            .u16(mft_queued_max)
            .u16(decode_queue_max)
            .u32(self.stats.telem_pkts_expected_big.load(Relaxed))
            .u32(self.stats.telem_pkts_missing_big.load(Relaxed));
        if direct {
            w.u32((bytes * 8 / u64::from(interval_ms)).min(u32::MAX as u64) as u32);
        }
        self.send(&w.0);
    }

    fn run(mut self) {
        // Little CPU work but must never be starved by decoder/renderer threads.
        raise_thread_priority();

        // Send initial Ping immediately so clock sync converges before video starts;
        // defer U_HELLO until the consumer (renderer+decoder or headless) signals video_ready.
        let start = now_us();
        if self.stats.video_ready.load(Relaxed) {
            self.hello_sent = true;
            self.send_hello(start);
        }
        self.send_ping(start);
        self.last_telemetry = start;
        self.last_tick = start;

        let mut buf = vec![0u8; 2048];
        // Stall watchdog: the recv timeout is 2 ms, so any longer gap means this thread was
        // blocked or not scheduled. Written to client.log with the step that was running.
        let mut loop_end = now_us();
        let mut stall_logs = 0u32;
        while !self.stop.load(Relaxed) {
            HB_UDP.store(now_us(), Relaxed);
            let r = self.sock.recv_from(&mut buf);
            let t_recv = now_us();
            let mut what = "recv";
            let mut recv_err: Option<(io::ErrorKind, Option<i32>)> = None;
            match r {
                Ok((n, from)) if from.ip() == self.host.ip() => {
                    self.handle(&buf[..n]);
                    what = "handle";
                }
                Ok(_) => {}
                // Timeouts are our tick; Windows also reports ICMP port-unreachable
                // as WSAECONNRESET on UDP sockets, which is harmless here.
                Err(e) => {
                    recv_err = Some((e.kind(), e.raw_os_error()));
                }
            }
            let now = now_us();
            let recv_us = t_recv.saturating_sub(loop_end);
            let mut work_us = now.saturating_sub(t_recv);
            if now.saturating_sub(self.last_tick) >= 1000 || self.tick_now {
                self.tick_now = false;
                self.last_tick = now;
                self.tick(now);
                let t = now_us();
                if t.saturating_sub(now) > work_us {
                    work_us = t.saturating_sub(now);
                    what = "tick";
                }
            }
            loop_end = now_us();
            if (recv_us > 50_000 || work_us > 50_000) && stall_logs < 200 {
                stall_logs += 1;
                crumb(&format!(
                    "udp-rx stall: recv {} ms, {what} {} ms, err={recv_err:?}, frames pending {}, next {:?}, max_seen {}",
                    recv_us / 1000, work_us / 1000, self.frames.len(), self.next, self.max_seen
                ));
            }
        }
    }

    fn send(&self, pkt: &[u8]) {
        let _ = self.sock.send_to(pkt, self.host);
    }

    fn handle(&mut self, p: &[u8]) {
        let mut r = Reader::new(p);
        let (Some(magic), Some(ty), Some(flags), Some(tok)) = (r.u16(), r.u8(), r.u8(), r.u32()) else { return };
        if magic != MAGIC || tok != self.token {
            return;
        }
        let rx_now = now_us();
        self.alive_at_rx = self.alive_now(rx_now);
        self.last_rx_us = rx_now;
        match ty {
            U_VIDEO => {
                if self.simulated_loss() || p.len() + 28 > self.mtu {
                    return;
                }
                let (Some(fid), Some(idx), Some(count), Some(cap)) = (r.u32(), r.u16(), r.u16(), r.u64()) else { return };
                let payload = r.rest();
                self.on_video(fid, idx, count, flags, cap, payload);
            }
            U_VIDEO_FEC => {
                if self.simulated_loss() || p.len() + 28 > self.mtu {
                    return;
                }
                let (Some(fid), Some(count), Some(group_start), Some(group_size), Some(_res), Some(xor_len), Some(cap)) =
                    (r.u32(), r.u16(), r.u16(), r.u8(), r.u8(), r.u16(), r.u64())
                else {
                    return;
                };
                let payload = r.rest();
                self.on_video_fec(fid, count, group_start, group_size, xor_len, flags, cap, payload);
            }
            U_VIDEO_FEC_RS => {
                if self.simulated_loss() || p.len() + 28 > self.mtu {
                    return;
                }
                let (Some(fid), Some(data_shards), Some(parity_shards), Some(parity_idx), Some(last_len), Some(cap)) =
                    (r.u32(), r.u16(), r.u16(), r.u16(), r.u16(), r.u64())
                else {
                    return;
                };
                let payload = r.rest();
                self.on_video_fec_rs(fid, data_shards, parity_shards, parity_idx, last_len, flags, cap, payload);
            }
            U_PONG => {
                let (Some(c1), Some(h2)) = (r.u64(), r.u64()) else { return };
                let h3 = r.u64();
                let c4 = now_us();
                let (rtt, offset) = if let Some(h3) = h3 {
                    let host_proc = h3.saturating_sub(h2);
                    let rtt = c4.saturating_sub(c1).saturating_sub(host_proc);
                    let offset = (((h2 as i128) - (c1 as i128)) + ((h3 as i128) - (c4 as i128))) / 2;
                    (rtt, offset as i64)
                } else {
                    let rtt = c4.saturating_sub(c1);
                    let offset = (h2 as i128 - (c1 as i128 + (rtt as i128) / 2)) as i64;
                    (rtt, offset)
                };
                self.clock.add(rtt, offset);
                self.stats.record_rtt(rtt);
                self.rtt_us = if self.rtt_us == 0 { rtt } else { rtt.min((self.rtt_us * 7 + rtt) / 8 + 200) };
            }
            U_AUDIO => {
                let (Some(seq), Some(_cap), Some(rate), Some(ch), Some(frames)) = (r.u32(), r.u64(), r.u32(), r.u8(), r.u16())
                else {
                    return;
                };
                let pcm = r.rest();
                if flags & AUDIO_F_OPUS != 0 {
                    if rate == 48_000 && ch == 2 && frames as usize == crate::audio_codec::FRAMES && !pcm.is_empty() {
                        self.decode_opus(seq, pcm);
                    }
                    return;
                }
                if ch == 0 || pcm.len() != frames as usize * ch as usize * 2 {
                    return;
                }
                self.audio.push(seq, rate, ch as u16, pcm);
            }
            U_HEARTBEAT => {
                self.big_lost_heartbeats = self.big_lost_heartbeats.saturating_add(1);
                if let Some(last) = r.u32() {
                    if last > 0 && self.first_activity_us == 0 {
                        self.first_activity_us = now_us();
                    }
                    self.max_seen = self.max_seen.max(last);
                    if last > self.sent_through {
                        self.sent_through = last;
                        // A frame up to `last` is not delivered yet: some of it was lost.
                        self.tick_now = self.next.is_some_and(|n| n <= last);
                    }
                }
            }
            _ => {}
        }
    }

    fn decode_opus(&mut self, seq: u32, packet: &[u8]) {
        let Some(decoder) = &mut self.opus else { return };
        let mut samples = [0; crate::audio_codec::SAMPLES];
        if let Some(last) = self.opus_seq {
            let distance = seq.wrapping_sub(last) as i32;
            if distance <= 0 {
                return;
            }
            // Fill short gaps only. Replaying a long outage would add stale audio.
            let gap = (distance - 1) as u32;
            if gap <= 8 {
                for i in 1..=gap {
                    if decoder.decode(&[], &mut samples).is_ok() {
                        self.audio.push_samples(last.wrapping_add(i), 48_000, 2, true, samples);
                        self.opus_seq = Some(last.wrapping_add(i));
                        self.audio.lost.fetch_add(1, Relaxed);
                    } else {
                        break;
                    }
                }
            }
        }
        if decoder.decode(packet, &mut samples).is_ok() {
            self.audio.push_samples(seq, 48_000, 2, true, samples);
            self.opus_seq = Some(seq);
        }
    }

    fn on_video(&mut self, fid: u32, idx: u16, count: u16, flags: u8, cap: u64, payload: &[u8]) {
        let key = flags & VIDEO_F_KEY != 0;
        let ltr = flags & VIDEO_F_LTR != 0;
        let region = flags & VIDEO_F_REGION != 0;
        let unit = video_payload_size(flags);
        if count == 0 || idx >= count || payload.len() > unit || (region && (key || ltr || !self.regions)) {
            return;
        }
        if unit == TINY_PAYLOAD {
            self.small_seen = true;
        } else if unit == SMALL_PAYLOAD {
            if !self.small_seen {
                self.small_seen = true;
                let mut hosts = SMALL_PACKET_HOSTS.lock().unwrap();
                if !self.host.ip().is_loopback() && !hosts.contains(&self.host.ip()) {
                    hosts.push(self.host.ip());
                }
            }
        } else if payload.len() == MAX_PAYLOAD {
            self.big_lost_us = 0;
        }
        if let Some(n) = self.next {
            if fid < n {
                return; // already delivered or given up
            }
        }
        let now = now_us();
        if self.first_video_us == 0 {
            self.first_video_us = now;
        }
        if self.first_activity_us == 0 {
            self.first_activity_us = now;
        }
        self.max_seen = self.max_seen.max(fid);
        let alive = self.alive_now(now);
        let a = self.frames.entry(fid).or_insert_with(|| Asm::placeholder(now, alive));
        let mut repair = None;
        if a.count == 0 {
            a.init(count, unit, &self.stats);
            // First fragment of a frame we NACKed whole: a repair-delay sample.
            if a.last_nack != 0 {
                repair = Some(alive.saturating_sub(a.last_nack));
            }
        }
        let i = idx as usize;
        if a.count != count || a.unit != unit || a.have[i] || (a.got > 0 && (a.key != key || a.ltr != ltr || a.region != region)) {
            return;
        }
        if a.nacked_at[i] != 0 {
            repair = Some(alive.saturating_sub(a.nacked_at[i]));
        }
        a.have[i] = true;
        a.got += 1;
        a.hi = a.hi.max(idx + 1);
        a.last_rx_alive = alive;
        a.key = key;
        a.ltr = ltr;
        a.region = region;
        a.cap = cap;
        let off = i * unit;
        a.data[off..off + payload.len()].copy_from_slice(payload);
        if idx == count - 1 {
            a.last_len = payload.len();
        }
        self.video_interval_bytes += payload.len() as u64;
        self.stats.bytes.fetch_add(payload.len() as u64, Relaxed);
        if !a.complete() && !a.fec_groups.is_empty() {
            a.try_recover_fec(&self.stats);
        }
        if !a.complete() && !a.rs_parity.is_empty() {
            a.try_recover_rs(&self.stats);
        }
        let complete = a.complete();
        if let Some(d) = repair {
            self.note_repair(d);
        }
        if complete {
            self.try_deliver(now);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_video_fec(
        &mut self,
        fid: u32,
        count: u16,
        group_start: u16,
        group_size: u8,
        xor_len: u16,
        flags: u8,
        cap: u64,
        payload: &[u8],
    ) {
        let key = flags & VIDEO_F_KEY != 0;
        let ltr = flags & VIDEO_F_LTR != 0;
        let region = flags & VIDEO_F_REGION != 0;
        if region && !self.regions {
            return;
        }
        let unit = video_payload_size(flags);
        if count < 2
            || group_size < 2
            || group_size > 16
            || (group_start as usize) + (group_size as usize) > count as usize
            || payload.is_empty()
            || payload.len() > unit
        {
            return;
        }
        self.small_seen |= unit == TINY_PAYLOAD;
        if let Some(n) = self.next {
            if fid < n {
                return;
            }
        }
        let now = now_us();
        if self.first_video_us == 0 {
            self.first_video_us = now;
        }
        if self.first_activity_us == 0 {
            self.first_activity_us = now;
        }
        self.max_seen = self.max_seen.max(fid);
        let alive = self.alive_now(now);
        let a = self.frames.entry(fid).or_insert_with(|| Asm::placeholder(now, alive));
        if a.count == 0 {
            a.init(count, unit, &self.stats);
        }
        if a.count != count || a.unit != unit || a.complete() || (a.got > 0 && (a.key != key || a.ltr != ltr || a.region != region)) {
            return;
        }
        a.key = key;
        a.ltr = ltr;
        a.region = region;
        a.cap = cap;
        a.last_rx_alive = alive;
        if a.fec_groups.len() < 256 && !a.fec_groups.iter().any(|g| g.start == group_start) {
            a.fec_groups.push(FecGroup {
                start: group_start,
                size: group_size,
                xor_len,
                payload: payload.to_vec(),
            });
            a.try_recover_fec(&self.stats);
        }
        if a.complete() {
            self.try_deliver(now);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_video_fec_rs(
        &mut self,
        fid: u32,
        data_shards: u16,
        parity_shards: u16,
        parity_idx: u16,
        last_len: u16,
        flags: u8,
        cap: u64,
        payload: &[u8],
    ) {
        let key = flags & VIDEO_F_KEY != 0;
        let ltr = flags & VIDEO_F_LTR != 0;
        let region = flags & VIDEO_F_REGION != 0;
        if region && !self.regions {
            return;
        }
        let unit = video_payload_size(flags);
        if data_shards < 2
            || data_shards > 512
            || parity_shards == 0
            || parity_shards > 64
            || parity_idx >= parity_shards
            || last_len == 0
            || last_len as usize > unit
            || payload.len() != unit
        {
            return;
        }
        self.small_seen |= unit == TINY_PAYLOAD;
        if let Some(n) = self.next {
            if fid < n {
                return;
            }
        }
        let now = now_us();
        if self.first_video_us == 0 {
            self.first_video_us = now;
        }
        if self.first_activity_us == 0 {
            self.first_activity_us = now;
        }
        self.max_seen = self.max_seen.max(fid);
        let alive = self.alive_now(now);
        let a = self.frames.entry(fid).or_insert_with(|| Asm::placeholder(now, alive));
        if a.count == 0 {
            a.init(data_shards, unit, &self.stats);
        }
        if a.count != data_shards || a.unit != unit || a.complete() || (a.got > 0 && (a.key != key || a.ltr != ltr || a.region != region)) {
            return;
        }
        a.key = key;
        a.ltr = ltr;
        a.region = region;
        a.cap = cap;
        a.last_rx_alive = alive;
        a.rs_parity_total = parity_shards;
        a.rs_last_len = last_len;
        if a.rs_parity.len() < 64 && !a.rs_parity.iter().any(|(i, _)| *i == parity_idx) {
            a.rs_parity.push((parity_idx, payload.to_vec()));
            a.try_recover_rs(&self.stats);
        }
        if a.complete() {
            self.try_deliver(now);
        }
    }

    fn drop_before(&mut self, id: u32) {
        let keep = self.frames.split_off(&id);
        let dropped = std::mem::replace(&mut self.frames, keep);
        for (_, mut a) in dropped {
            a.count_remaining_missing(&self.stats);
        }
    }

    fn try_deliver(&mut self, now: u64) {
        loop {
            let next = match self.next {
                Some(n) => n,
                None => {
                    // Start at the newest complete keyframe.
                    let first_key = self.frames.iter().rev().find(|(_, a)| a.complete() && a.key).map(|(id, _)| *id);
                    match first_key {
                        Some(id) => {
                            self.drop_before(id);
                            self.next = Some(id);
                            id
                        }
                        None => return,
                    }
                }
            };
            if self.frames.get(&next).is_some_and(|a| a.complete()) {
                let a = self.frames.remove(&next).unwrap();
                self.next = Some(next.wrapping_add(1));
                if self.waiting_key && !a.key && !a.ltr {
                    self.stats.record_drop_net(1);
                    continue; // references a frame we gave up on
                }
                self.waiting_key = false;
                self.deliver(next, a, now);
                continue;
            }
            // Always jump to an already-complete newer keyframe (or LTR recovery frame when waiting).
            let key = self
                .frames
                .iter()
                .rev()
                .find(|(id, a)| **id > next && a.complete() && (a.key || (self.waiting_key && a.ltr)))
                .map(|(id, _)| *id);
            if let Some(kid) = key {
                let skipped = kid.saturating_sub(next) as u64;
                self.stats.record_drop_net(skipped);
                self.drop_before(kid);
                self.next = Some(kid);
                self.waiting_key = false;
                continue;
            }
            break;
        }
    }

    fn deliver(&mut self, id: u32, a: Asm, now: u64) {
        let len = (a.count as usize - 1) * a.unit + a.last_len;
        let mut data = a.data;
        data.truncate(len);
        let first_pkt_us = a.first_seen;
        let assembled_us = now;
        let had_nack = a.nacks > 0;
        let capture_us = self.clock.host_to_local(a.cap);
        self.stats.record_reasm(assembled_us.saturating_sub(first_pkt_us));
        if let Some(c) = capture_us {
            if !had_nack && first_pkt_us >= c {
                self.stats.record_cap_to_rx(first_pkt_us - c);
            }
            if now > c {
                self.stats.net_sum.fetch_add(now - c, Relaxed);
                self.stats.net_n.fetch_add(1, Relaxed);
            }
        }
        self.stats.record_frame_rx();
        self.last_delivered = id;
        let f = Frame { id, key: a.key, ltr: a.ltr, region: a.region, data, capture_us, first_pkt_us, assembled_us, had_nack };
        if self.sink.is_none() {
            self.sink = self.sink_slot.take();
        }
        match &mut self.sink {
            Some(sink) => sink(f),
            None => {
                let _ = self.tx.send(f);
            }
        }
    }

    fn tick(&mut self, now: u64) {
        // With telemetry, ping often: the host judges queueing by the smallest RTT of each
        // report, which a periodic Wi-Fi stall can't raise but a standing queue does.
        if now.saturating_sub(self.last_ping) >= if self.telemetry_enabled { 50_000 } else { 200_000 } {
            self.send_ping(now);
        }
        if !self.hello_sent {
            if !self.stats.video_ready.load(Relaxed) {
                return;
            }
            self.hello_sent = true;
            self.hello_sent_us = now.max(1);
            self.last_telemetry = now;
            self.send_hello(now);
        } else {
            let hello_every = if self.first_video_us == 0 { 50_000 } else { 1_000_000 };
            if now.saturating_sub(self.last_hello) >= hello_every {
                self.send_hello(now);
            }
        }
        if self.telemetry_enabled && now.saturating_sub(self.last_telemetry) >= 500_000 {
            let interval_ms = (now.saturating_sub(self.last_telemetry) / 1000).min(u16::MAX as u64) as u16;
            self.last_telemetry = now;
            self.send_telemetry(interval_ms);
        }
        if self.hello_sent_us != 0 {
            let ref_us = self.last_rx_us.max(self.hello_sent_us);
            let silent_us = now.saturating_sub(ref_us);
            let timeout = if self.wan { 12_000_000 } else { UDP_SILENCE_TIMEOUT_US };
            if silent_us >= timeout {
                crumb(&format!(
                    "udp-rx: no UDP packets from host for {} ms; disconnecting",
                    silent_us / 1000
                ));
                if !self.stop.swap(true, Relaxed) {
                    let _ = self.notices.send(Event::Disconnected(format!("网络传输中断（超过 {} 秒未收到画面与心跳）", timeout / 1_000_000)));
                }
                if let Some(t) = &self.tcp_shutdown {
                    let _ = t.shutdown(std::net::Shutdown::Both);
                }
                return;
            }
            if silent_us >= UDP_SILENCE_REPROBE_US && now.saturating_sub(self.last_reprobe_us) >= UDP_REPROBE_INTERVAL_US {
                self.last_reprobe_us = now;
                crumb(&format!("udp-rx: silent {} ms, reprobing UDP", silent_us / 1000));
                self.send_hello(now);
                self.send_ping(now);
                self.input.request_keyframe_throttled();
            }
        }

        match self.next {
            Some(next) => {
                // Frames we know exist (a newer one arrived / heartbeat) but saw nothing of.
                if self.max_seen >= next {
                    let end = self.max_seen.min(next.saturating_add(64));
                    for id in next..=end {
                        let alive = self.alive_now(now);
                        self.frames.entry(id).or_insert_with(|| Asm::placeholder(now, alive));
                    }
                }
            }
            None => {
                // Recover both partial startup video and static-screen startup where heartbeat
                // reports max_seen > 0 while first_video_us is still 0.
                let stall = if self.first_video_us != 0 {
                    now.saturating_sub(self.first_video_us) > if self.wan { (4 * self.rtt_us).max(200_000) } else { 200_000 }
                } else {
                    self.max_seen > 0 && now.saturating_sub(self.first_activity_us) > if self.wan { (2 * self.rtt_us).max(50_000) } else { 50_000 }
                };
                if stall {
                    self.input.request_keyframe_throttled();
                    self.note_big_lost(now);
                }
            }
        }

        // NACK only fragments that are really lost. A big frame is paced over several ms, so
        // "not here yet" means lost only when (a) a later fragment of the same frame arrived at
        // least one tick ago (a hole), (b) the host said it has sent the whole frame or a later
        // frame has started (it sends frames in order), or (c) the frame stopped making
        // progress. NACKing packets still on the wire doubled the traffic of every large frame
        // and made the loss look like 50-80 %. Retries and stalls count link-alive time.
        let alive = self.alive_now(now);
        let rtt = self.rtt_us.max(1000);
        let retry = (2 * rtt).max(4000).max(self.repair_us * 3 / 2).min(if self.wan { 400_000 } else { 60_000 });
        let tail_stall = (2 * rtt).max(3000);
        let max_seen = self.max_seen;
        let mut nacks: Vec<(u32, Vec<u16>)> = Vec::new();
        let mut big_lost = false;
        for (id, a) in self.frames.iter_mut() {
            if a.complete() || (self.waiting_key && !a.key && a.count > 0) {
                continue;
            }
            // The host said it has sent all of this frame / a newer frame has started.
            let sent = *id <= self.sent_through;
            let newer = *id < max_seen;
            // Either way all its fragments went out, so one still missing that was never NACKed
            // is lost (one NACKed has its own retry timer). Not in a frame NACKed whole: its
            // resent fragments are still arriving behind newer frames, none marked as NACKed.
            let all_out = (sent || newer) && !a.whole_frame_missed;
            if a.count == 0 {
                // Known to exist (a later frame or the heartbeat said so) but nothing arrived.
                if (sent || newer && now.saturating_sub(a.first_seen) >= 3000)
                    && (a.last_nack == 0 || alive.saturating_sub(a.last_nack) >= retry)
                {
                    a.whole_frame_missed = true;
                    a.last_nack = alive;
                    a.nacks = a.nacks.saturating_add(1);
                    nacks.push((*id, Vec::new()));
                }
                continue;
            }
            let stalled = alive.saturating_sub(a.last_rx_alive.max(a.first_alive)) >= tail_stall;
            let limit = if all_out || stalled { a.count } else { a.prev_hi };
            a.prev_hi = a.hi;
            let mut missing = Vec::new();
            let mut newly = 0u32;
            for i in 0..limit as usize {
                if a.have[i] {
                    continue;
                }
                let t = a.nacked_at[i];
                let tries = a.nack_tries[i];
                // Fixed retry interval: backing off or capping tries was tested on a saturated
                // link and only made keyframes take longer (or never) to complete.
                if tries >= NACK_TRIES || (t != 0 && alive.saturating_sub(t) < retry) {
                    continue;
                }
                a.nacked_at[i] = alive;
                a.nack_tries[i] = tries.saturating_add(1);
                if !a.counted_missing[i] {
                    a.counted_missing[i] = true;
                    newly += 1;
                }
                missing.push(i as u16);
                if missing.len() >= 600 {
                    break;
                }
            }
            self.stats.add_pkts_missing_orig(newly, a.big());
            if !missing.is_empty() {
                big_lost |= missing[0] + 1 < a.count;
                a.last_nack = alive;
                a.nacks = a.nacks.saturating_add(1);
                nacks.push((*id, missing));
            }
        }
        if !nacks.is_empty() && big_lost {
            self.note_big_lost(now);
        }
        if !self.wan {
            self.check_packet_size(now);
        }
        for (id, missing) in nacks {
            if self.wan && missing.len() > 480 {
                for chunk in missing.chunks(480) {
                    self.send_nack(id, chunk);
                }
            } else {
                self.send_nack(id, &missing);
            }
        }

        // Give up on the head-of-line frame only when it stops making progress (20-35 ms for
        // P-frames, 40-60 ms for keyframes / large frames since the last fragment arrived), so
        // a big frame that is still streaming in at a paced rate is never thrown away.
        if let Some(next) = self.next {
            if let Some(a) = self.frames.get(&next) {
                let is_key_or_large = a.key || a.count > 80;
                let base = if self.wan && is_key_or_large {
                    (4 * rtt + 30_000).clamp(80_000, 500_000)
                } else if self.wan {
                    (3 * rtt + 15_000).clamp(40_000, 350_000)
                } else if is_key_or_large {
                    (4 * rtt + 30_000).clamp(40_000, 60_000)
                } else {
                    (3 * rtt + 15_000).clamp(20_000, 35_000)
                };
                // Leave room for two repair attempts when repairs are slow (after a stall), and
                // count only time the link was alive (a radio off-channel is not a lost frame).
                let stall_timeout = base.max(2 * retry + rtt);
                let stalled = alive.saturating_sub(a.last_rx_alive.max(a.first_alive)) > stall_timeout;
                let too_old = now.saturating_sub(a.first_seen) > if self.wan { (6 * rtt).max(400_000) } else { 400_000 };
                if !a.complete() && (stalled || too_old) {
                    if let Some(mut dropped) = self.frames.remove(&next) {
                        dropped.count_remaining_missing(&self.stats);
                    }
                    self.next = Some(next.wrapping_add(1));
                    self.waiting_key = true;
                    self.stats.record_drop_net(1);
                    let decoded = (self.last_delivered > 0).then_some(self.last_delivered);
                    self.input.request_recovery_throttled(decoded);
                    self.try_deliver(now);
                }
            }
        }
        if self.waiting_key {
            let decoded = (self.last_delivered > 0).then_some(self.last_delivered);
            self.input.request_recovery_throttled(decoded);
        }
        while self.frames.len() > 256 {
            if let Some((evicted_id, mut a)) = self.frames.pop_first() {
                a.count_remaining_missing(&self.stats);
                if self.next.is_some_and(|n| evicted_id >= n) {
                    self.next = Some(evicted_id.wrapping_add(1));
                    self.waiting_key = true;
                    self.stats.record_drop_net(1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: u32 = 7;

    /// A receiver whose host is a socket of the test's: its NACKs arrive there.
    fn receiver() -> (UdpRx, UdpSocket, Receiver<Frame>) {
        let (rx, host, frames, _, _) = receiver_with_control();
        (rx, host, frames)
    }

    /// Also what it sends over TCP, and its events.
    #[allow(clippy::type_complexity)]
    fn receiver_with_control() -> (UdpRx, UdpSocket, Receiver<Frame>, Receiver<Vec<u8>>, Receiver<Event>) {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        // Loopback packets arrive through the kernel's input thread, not during `send_to`.
        host.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let stats = Arc::new(Stats::default());
        stats.video_ready.store(true, Relaxed);
        let ((tcp, control), (ev_tx, events)) = (channel(), channel());
        let input = Arc::new(InputSender {
            tcp: Mutex::new(tcp),
            udp: UdpSocket::bind("127.0.0.1:0").unwrap(),
            host_udp: host.local_addr().unwrap(),
            token: TOKEN,
            seq: AtomicU32::new(0),
            pressed: Mutex::new(HashMap::new()),
            stats,
            last_kf_req_us: AtomicU64::new(0),
            swap_ctrl_cmd: AtomicBool::new(false),
            sent_privacy_image: Mutex::new(None),
        });
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (rx, frames) = UdpRx::new(sock, host.local_addr().unwrap(), TOKEN, false, input, Arc::default(), Arc::default(), ev_tx);
        (rx, host, frames, control, events)
    }

    fn video(fid: u32, idx: u16, count: u16, key: bool) -> Vec<u8> {
        let mut w = Writer::with_capacity(24 + 100);
        w.udp_header(U_VIDEO, key as u8, TOKEN).u32(fid).u16(idx).u16(count).u64(0);
        w.0.extend_from_slice(&[0x55; 100]);
        w.0
    }

    /// Fragment `idx` of `data` cut into `unit`-byte fragments.
    fn fragment(fid: u32, idx: usize, data: &[u8], unit: usize) -> Vec<u8> {
        let mut w = Writer::with_capacity(24 + unit);
        let flags = VIDEO_F_KEY | if unit == SMALL_PAYLOAD { VIDEO_F_SMALL } else { 0 };
        w.udp_header(U_VIDEO, flags, TOKEN).u32(fid).u16(idx as u16).u16(data.len().div_ceil(unit) as u16).u64(0);
        w.0.extend_from_slice(&data[idx * unit..((idx + 1) * unit).min(data.len())]);
        w.0
    }

    /// The path drops what doesn't fit a 1280-byte MTU, for `ms`: keyframes of `data` come, only
    /// their last fragment gets through, and a heartbeat follows each. One every 16 ms by a clock
    /// of its own, from `start` at frame 0: a busy computer's sleeps took too long to count on.
    fn black_hole(rx: &mut UdpRx, data: &[u8], start: u64, first: u32, ms: u64) -> u32 {
        rx.mtu = 1280;
        let end = first + (ms / 16) as u32;
        for fid in first..end {
            for i in 0..data.len().div_ceil(MAX_PAYLOAD) {
                recv(rx, &fragment(fid, i, data, MAX_PAYLOAD));
            }
            recv(rx, &heartbeat(fid));
            rx.tick(start + fid as u64 * 16_000);
        }
        end
    }

    fn asked_for_small(control: &Receiver<Vec<u8>>) -> bool {
        control.try_iter().any(|m| m[4..] == [T_SMALL_PACKETS, 1])
    }

    #[test]
    fn small_mtu_path_gets_small_packets() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let (mut rx, _host, frames, control, events) = receiver_with_control();
        let start = now_us();
        let fid = black_hole(&mut rx, &data, start, 1, 600);
        assert!(!asked_for_small(&control), "too early");
        let fid = black_hole(&mut rx, &data, start, fid, 400);
        assert!(asked_for_small(&control));
        assert!(frames.try_recv().is_err());
        // The host does as asked: the whole picture arrives, byte for byte (last fragment first).
        for i in (0..data.len().div_ceil(SMALL_PAYLOAD)).rev() {
            recv(&mut rx, &fragment(fid, i, &data, SMALL_PAYLOAD));
        }
        assert_eq!(frames.try_recv().expect("a frame").data, data);
        rx.small_asked_us = 1; // long ago
        rx.tick(now_us());
        assert!(events.try_recv().is_err(), "nothing to tell");
    }

    #[test]
    fn old_host_without_small_packets_is_reported_once() {
        let data = vec![9u8; 5000];
        let (mut rx, _host, _frames, control, events) = receiver_with_control();
        black_hole(&mut rx, &data, now_us(), 1, 1000);
        assert!(asked_for_small(&control));
        rx.small_asked_us = 1; // three seconds ago and more
        rx.big_lost_us = 1;
        std::thread::sleep(Duration::from_millis(5));
        let late = now_us() + SMALL_ANSWER_US;
        rx.check_packet_size(late);
        rx.check_packet_size(late);
        assert!(matches!(events.try_recv(), Ok(Event::Notice(t)) if t.contains("更新")));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn ordinary_loss_keeps_full_size_packets() {
        let data = vec![3u8; 5000];
        let (mut rx, _host, _frames, control, _events) = receiver_with_control();
        // Every frame loses its second fragment for good, the others arrive.
        let until = now_us() + 1_100_000;
        let mut fid = 1;
        while now_us() < until {
            for i in [0, 2, 3] {
                recv(&mut rx, &fragment(fid, i, &data, MAX_PAYLOAD));
            }
            recv(&mut rx, &heartbeat(fid));
            rx.tick(now_us());
            fid += 1;
            std::thread::sleep(Duration::from_millis(16));
        }
        assert!(!asked_for_small(&control));
    }

    fn heartbeat(fid: u32) -> Vec<u8> {
        let mut w = Writer::with_capacity(12);
        w.udp_header(U_HEARTBEAT, 0, TOKEN).u32(fid);
        w.0
    }

    /// As `run` does: a packet, then a tick if one is due now.
    fn recv(rx: &mut UdpRx, p: &[u8]) {
        rx.handle(p);
        if std::mem::take(&mut rx.tick_now) {
            rx.tick(now_us());
        }
    }

    /// The NACKs the host got (waits 20 ms for more): (frame, fragments; empty = the whole frame).
    fn nacks(host: &UdpSocket) -> Vec<(u32, Vec<u16>)> {
        let mut out = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(n) = host.recv(&mut buf) {
            let mut r = Reader::new(&buf[..n]);
            let (_, Some(ty), _, _) = (r.u16(), r.u8(), r.u8(), r.u32()) else { continue };
            if ty == U_NACK {
                let (fid, count) = (r.u32().unwrap(), r.u16().unwrap());
                out.push((fid, (0..count).map(|_| r.u16().unwrap()).collect()));
            }
        }
        out
    }

    /// Keyframe 1 delivered; the session is streaming.
    fn streaming() -> (UdpRx, UdpSocket, Receiver<Frame>) {
        let (mut rx, host, frames) = receiver();
        recv(&mut rx, &video(1, 0, 1, true));
        rx.tick(now_us());
        assert_eq!(frames.try_recv().unwrap().id, 1);
        nacks(&host);
        (rx, host, frames)
    }

    #[test]
    fn frame_end_heartbeat_nacks_a_lost_last_fragment_at_once() {
        let (mut rx, host, _frames) = streaming();
        recv(&mut rx, &video(2, 0, 3, false));
        recv(&mut rx, &video(2, 1, 3, false));
        rx.tick(now_us());
        assert_eq!(nacks(&host), vec![], "fragment 2 may still be on the wire");
        recv(&mut rx, &heartbeat(2));
        assert_eq!(nacks(&host), vec![(2, vec![2])]);
    }

    #[test]
    fn frame_end_heartbeat_nacks_a_frame_lost_whole() {
        let (mut rx, host, _frames) = streaming();
        recv(&mut rx, &heartbeat(2));
        assert_eq!(nacks(&host), vec![(2, vec![])]);
    }

    #[test]
    fn frame_end_heartbeat_also_covers_a_frame_already_being_repaired() {
        let (mut rx, host, _frames) = streaming();
        for i in [0, 2] {
            recv(&mut rx, &video(2, i, 6, false));
        }
        rx.tick(now_us());
        recv(&mut rx, &video(2, 3, 6, false));
        rx.tick(now_us());
        assert_eq!(nacks(&host), vec![(2, vec![1])], "a hole below what arrived a tick ago");
        recv(&mut rx, &video(2, 4, 6, false));
        recv(&mut rx, &heartbeat(2));
        // Fragment 1 waits for its retry timer; the lost last one goes out now.
        assert_eq!(nacks(&host), vec![(2, vec![5])]);
    }

    #[test]
    fn frame_resent_whole_is_not_nacked_again_while_it_arrives() {
        let (mut rx, host, _frames) = streaming();
        recv(&mut rx, &heartbeat(2));
        assert_eq!(nacks(&host), vec![(2, vec![])]);
        // Its resent fragments come in one by one, behind newer frames.
        recv(&mut rx, &video(2, 0, 3, false));
        recv(&mut rx, &heartbeat(3));
        rx.tick(now_us());
        assert!(nacks(&host).iter().all(|(id, _)| *id != 2));
    }

    #[test]
    fn frame_sink_takes_frames_in_place_of_the_channel() {
        let (mut rx, _host, frames) = receiver();
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        rx.sink_slot.set(Box::new(move |f: Frame| g.lock().unwrap().push(f.id)));
        recv(&mut rx, &video(1, 0, 1, true));
        rx.tick(now_us());
        recv(&mut rx, &video(2, 0, 2, false));
        recv(&mut rx, &video(2, 1, 2, false));
        assert_eq!(*got.lock().unwrap(), vec![1, 2]);
        assert!(frames.try_recv().is_err());
    }

    #[test]
    fn input_blocked_event() {
        // The host's T_INPUT_BLOCKED body: u8 1 + exe name, or u8 0.
        let mut body = vec![1u8];
        body.extend_from_slice("任务管理器.exe".as_bytes());
        match parse_event(T_INPUT_BLOCKED, &body) {
            Some(Event::InputBlocked(Some(app))) => assert_eq!(app, "任务管理器.exe"),
            _ => panic!("expected InputBlocked(Some)"),
        }
        assert!(matches!(parse_event(T_INPUT_BLOCKED, &[0]), Some(Event::InputBlocked(None))));
        assert!(parse_event(T_INPUT_BLOCKED, &[]).is_none());
        assert!(crate::session::input_blocked_notice("Taskmgr.exe").contains("「Taskmgr.exe」"));
    }

    #[test]
    fn host_error_event() {
        let mut body = vec![HOST_ERROR_RETRY];
        body.extend_from_slice("对方电脑的显卡驱动重置了".as_bytes());
        match parse_event(T_HOST_ERROR, &body) {
            Some(Event::HostError { retry: true, text }) => assert_eq!(text, "对方电脑的显卡驱动重置了"),
            _ => panic!("expected HostError"),
        }
        assert!(matches!(parse_event(T_HOST_ERROR, b"\0x"), Some(Event::HostError { retry: false, .. })));
        // Nothing to show: ignored.
        assert!(parse_event(T_HOST_ERROR, &[1]).is_none());
        assert!(parse_event(T_HOST_ERROR, &[]).is_none());
    }

    #[test]
    fn chroma_event() {
        assert!(matches!(parse_event(T_CHROMA, &[0]), Some(Event::Chroma(false))));
        assert!(matches!(parse_event(T_CHROMA, &[1]), Some(Event::Chroma(true))));
        assert!(parse_event(T_CHROMA, &[]).is_none());
    }

    #[test]
    fn clipboard_files_event_round_trip() {
        let clip = crate::files::ClipFiles {
            id: 9,
            tops: vec![("报告.pdf".into(), false), ("目录".into(), true)],
            files: Some(3),
            total: Some(5u64 << 30),
            image: false,
        };
        let encoded = clip.encode();
        match parse_event(T_CLIPBOARD, &encoded) {
            Some(Event::ClipboardFiles(c)) => assert_eq!(c, clip),
            other => panic!("unexpected event: {}", other.is_some()),
        }
        let shelf = crate::files::Shelf::default();
        let png = b"\x89PNG\r\n\x1a\nnot really";
        let image = shelf.offer_image(png).expect("offered");
        assert!(image.image && image.total == Some(png.len() as u64));
        assert_eq!(image.encode()[0], CLIP_IMAGE);
        match parse_event(T_CLIPBOARD, &image.encode()) {
            Some(Event::ClipboardFiles(c)) => assert_eq!(c, image),
            other => panic!("unexpected event: {}", other.is_some()),
        }
        shelf.clear();
        let empty = crate::files::ClipFiles::empty();
        match parse_event(T_CLIPBOARD, &empty.encode()) {
            Some(Event::ClipboardFiles(c)) => assert!(c.tops.is_empty() && c.id == 0),
            _ => panic!("expected empty ClipboardFiles"),
        }
        // F_FILE_CLIP_BIDIR and F_CHROMA_444 are distinct Hello flag bits.
        let all = [
            F_CURSOR_IN_VIDEO,
            F_AUDIO,
            F_CLIPBOARD,
            F_TELEMETRY,
            F_FILE_CLIP,
            F_FILE_BROWSE,
            F_FILE_CLIP_BIDIR,
            F_CHROMA_444,
        ];
        let mut combined = 0u8;
        for f in all {
            assert_eq!(combined & f, 0);
            combined |= f;
        }
    }

    fn test_params() -> Params {
        Params {
            wan: false,
            width: 2560,
            height: 1440,
            fps: 120,
            bitrate_kbps: 58_000,
            hevc: false,
            riv: false,
            chroma_444: false,
            cursor_in_video: false,
            audio: true,
            clipboard: true,
            display_id: 0,
            password: "secret".into(),
            swap_ctrl_cmd: true,
            viewport: None,
            screen: None,
            regions: false,
            parent_token: None,
        }
    }

    #[test]
    fn hello_advertises_wan_extensions() {
        let mut params = test_params();
        params.wan = true;
        let bytes = hello(&params);
        let ext = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
        assert_eq!(ext, EXT_CAPS_VIEWER | CAP_WAN_MODE | CAP_OPUS_AUDIO);
    }

    #[test]
    fn wan_splits_nacks_and_keeps_high_rtt_frame() {
        let (mut rx, host, _) = streaming();
        rx.wan = true;
        rx.rtt_us = 100_000;
        rx.handle(&video(2, 0, 601, false));
        rx.sent_through = 2;
        let first = rx.frames[&2].first_seen;
        rx.tick(first + 5_000);
        let requests = nacks(&host);
        assert!(requests.iter().all(|(id, items)| *id == 2 && items.len() <= 480));
        assert_eq!(requests.into_iter().flat_map(|(_, items)| items).collect::<Vec<_>>(), (1..601).collect::<Vec<_>>());
        rx.tick(first + 410_000);
        assert!(rx.frames.contains_key(&2));
        rx.tick(first + 610_000);
        assert!(!rx.frames.contains_key(&2));
    }

    #[test]
    fn wan_audio_decodes_and_conceals_a_lost_packet() {
        use crate::audio_codec::{Decoder, Encoder, FRAMES, SAMPLES};
        let (mut rx, _, _) = receiver();
        rx.opus = Some(Box::new(Decoder::new().unwrap()));
        let mut encoder = Encoder::new().unwrap();
        let samples = std::array::from_fn::<_, SAMPLES, _>(|i| ((i / 2) as f32 * 0.1).sin().mul_add(12000., 0.) as i16);
        let mut payload = [0; 1024];
        for seq in 1..=4 {
            let n = encoder.encode(&samples, &mut payload).unwrap();
            if seq == 3 { continue; }
            let mut w = Writer::with_capacity(32 + n);
            w.udp_header(U_AUDIO, AUDIO_F_OPUS, TOKEN).u32(seq).u64(0).u32(48_000).u8(2).u16(FRAMES as u16).bytes(&payload[..n]);
            rx.handle(&w.0);
        }
        assert_eq!(rx.audio.lost.load(Relaxed), 1);
        assert_eq!(rx.audio.queued_ms(), 20);
        let mut out = [0; SAMPLES * 4];
        assert_eq!(rx.audio.pop(&mut out, 0), out.len());
        assert!(out.iter().any(|s| s.unsigned_abs() > 500));
    }

    #[test]
    fn hello_trailers() {
        let mut p = test_params();
        let base = 2 + 2 + 2 + 2 + 4 + 1 + 1 + 4 + 2 + p.password.len();
        let tail = |p: &Params| {
            let h = hello(p);
            h[base..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<u16>>()
        };
        let ext_lo = (EXT_CAPS_VIEWER & 0xFFFF) as u16;
        let ext_hi = (EXT_CAPS_VIEWER >> 16) as u16;
        assert_eq!(tail(&p), [0, 0, 0, 0, 0, 0, 0, ext_lo, ext_hi]);
        p.viewport = Some((1280, 720));
        assert_eq!(tail(&p), [1280, 720, 0, 0, 0, 0, 0, ext_lo, ext_hi]);
        p.screen = Some((3840, 2160, 150));
        assert_eq!(tail(&p), [1280, 720, 3840, 2160, 150, 0, 0, ext_lo, ext_hi]);
        p.viewport = None;
        assert_eq!(tail(&p), [0, 0, 3840, 2160, 150, 0, 0, ext_lo, ext_hi]);
        p.screen = Some((0, 0, 100));
        assert_eq!(tail(&p), [0, 0, 0, 0, 0, 0, 0, ext_lo, ext_hi]);
        p.screen = None;
        p.regions = true;
        assert_eq!(tail(&p), [0, 0, 0, 0, 0, 8 | 16 | 32, 0, ext_lo, ext_hi]);
        p.chroma_444 = true;
        assert_eq!(tail(&p), [0, 0, 0, 0, 0, 8 | 16 | 32 | 512, 0, ext_lo, ext_hi]);
    }

    #[test]
    fn ext_caps_and_new_events_round_trip() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let (ty, body) = read_msg(&mut s).unwrap();
            assert_eq!(ty, T_HELLO);
            let mut r = Reader::new(&body);
            let _ = (r.u16(), r.u16(), r.u16(), r.u16(), r.u32(), r.u8(), r.u8(), r.u32());
            let pw_len = r.u16().unwrap() as usize;
            let _ = r.bytes(pw_len);
            let _ = (r.u16(), r.u16(), r.u16(), r.u16(), r.u16());
            assert_eq!(r.u32(), Some(0)); // stream flags slot
            assert_eq!(r.u32(), Some(EXT_CAPS_VIEWER));
            let mut ack = hello_ack_payload();
            ack.extend_from_slice(&(CAP_POWER_CTL | CAP_CLIP_RICH).to_le_bytes());
            write_msg(&mut s, T_HELLO_ACK, &ack).unwrap();
            let _ = read_msg(&mut s);
        });
        let client = connect("127.0.0.1", port, &test_params()).expect("extended connect");
        assert_eq!(client.info.caps, CAP_POWER_CTL | CAP_CLIP_RICH);
        drop(client);
        srv.join().unwrap();

        assert!(matches!(
            parse_event(T_POWER_ACTION, b"\x00ok"),
            Some(Event::PowerResult { ok: true, ref message }) if message == "ok"
        ));
        assert!(matches!(parse_event(T_INPUT_FROZEN, &[1]), Some(Event::InputFrozen(true))));
        assert!(matches!(parse_event(T_INPUT_FROZEN, &[0]), Some(Event::InputFrozen(false))));
        let rich = encode_rich_clipboard(CLIP_HTML, "hello", b"<b>hello</b>").unwrap();
        match parse_event(T_CLIPBOARD, &rich) {
            Some(Event::ClipboardRich { format, plain, rich }) => {
                assert_eq!(format, CLIP_HTML);
                assert_eq!(plain, "hello");
                assert_eq!(rich, b"<b>hello</b>");
            }
            _ => panic!("expected ClipboardRich"),
        }
    }

    fn hello_ack_payload() -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(0) // status ok
            .u32(42) // token
            .u16(47801) // udp_port
            .u16(2228) // width
            .u16(1440) // height
            .u16(120) // fps
            .u32(58_000) // bitrate_kbps
            .u8(0) // H.264
            .u8(F_AUDIO | F_CLIPBOARD | F_TELEMETRY) // granted
            .u32(1); // display_id
        write_displays(
            &mut w,
            &[DisplayInfo { id: 1, width: 3456, height: 2234, main: true, name: "Built-in".into() }],
        );
        w.str8("MacBook Pro").u8(OS_MAC);
        w.0
    }

    #[test]
    fn connect_tolerates_early_cursor_shape_before_hello_ack() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let (ty, _) = read_msg(&mut s).unwrap();
            assert_eq!(ty, T_HELLO);
            // Simulate an older Mac host sending CursorShape (0x07) ahead of HelloAck (0x02).
            let mut cur = Writer::default();
            cur.u32(0x12345678).u16(1).u16(2).u16(2).u16(2).bytes(&[0u8; 16]);
            write_msg(&mut s, T_CURSOR_SHAPE, &cur.0).unwrap();
            write_msg(&mut s, T_HELLO_ACK, &hello_ack_payload()).unwrap();
            // Keep socket alive until client drops it.
            let _ = read_msg(&mut s);
        });

        let client = connect("127.0.0.1", port, &test_params()).expect("connect should succeed");
        assert_eq!(client.info.host_name, "MacBook Pro");
        assert_eq!(client.info.width, 2228);
        assert_eq!(client.info.height, 1440);
        // Asked for nothing it didn't grant: the viewer keeps drawing the pointer itself.
        assert!(client.info.audio && client.info.telemetry && !client.info.cursor_in_video);
        match client.events.recv_timeout(Duration::from_secs(2)).unwrap() {
            Event::CursorShape { id, hot_x, hot_y, w, h, bgra } => {
                assert_eq!((id, hot_x, hot_y, w, h, bgra.len()), (0x12345678, 1, 2, 2, 2, 16));
            }
            _ => panic!("expected early CursorShape event to be preserved"),
        }
        drop(client);
        srv.join().unwrap();
    }

    #[test]
    fn connect_rejects_unexpected_reply_type() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = read_msg(&mut s).unwrap();
            write_msg(&mut s, 0x55, &[1, 2, 3]).unwrap();
        });

        let err = connect("127.0.0.1", port, &test_params()).err().expect("should fail");
        assert!(err.to_string().contains("无法识别（类型 0x55）"), "got: {err}");
        srv.join().unwrap();
    }

    #[test]
    fn connect_reports_a_host_that_closes_without_answering() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = read_msg(&mut s).unwrap();
        });
        let err = connect("127.0.0.1", port, &test_params()).err().expect("should fail");
        assert_eq!(err.to_string(), HELLO_ACK_CLOSED);
        srv.join().unwrap();
    }

    #[test]
    fn fec_recovers_missing_middle_and_last_fragments_without_nack() {
        for (unit, flags) in [(MAX_PAYLOAD, VIDEO_F_KEY), (TINY_PAYLOAD, VIDEO_F_KEY | VIDEO_F_TINY)] {
            check_fec_recovery(unit, flags);
        }
    }

    fn check_fec_recovery(unit: usize, flags: u8) {
        let (mut rx, _host, frames) = receiver();

        let total = unit * 4 + 321;
        let orig: Vec<u8> = (0..total).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        let frags: Vec<&[u8]> = orig.chunks(unit).collect();
        assert_eq!(frags.len(), 5);

        let build_fec = |start: usize, size: usize, flags: u8| -> Vec<u8> {
            let mut max_len = 0usize;
            let mut xor_len = 0u16;
            for f in &frags[start..start + size] {
                xor_len ^= f.len() as u16;
                max_len = max_len.max(f.len());
            }
            let mut body = vec![0u8; max_len];
            for f in &frags[start..start + size] {
                for (d, &b) in body[..f.len()].iter_mut().zip(*f) {
                    *d ^= b;
                }
            }
            let mut w = Writer::with_capacity(28 + max_len);
            w.udp_header(U_VIDEO_FEC, flags, TOKEN)
                .u32(1)
                .u16(5)
                .u16(start as u16)
                .u8(size as u8)
                .u8(0)
                .u16(xor_len)
                .u64(1000)
                .bytes(&body);
            w.0
        };

        for idx in [0usize, 2, 3] {
            let mut w = Writer::with_capacity(24 + frags[idx].len());
            w.udp_header(U_VIDEO, flags, TOKEN)
                .u32(1)
                .u16(idx as u16)
                .u16(5)
                .u64(1000)
                .bytes(frags[idx]);
            rx.handle(&w.0);
        }
        assert!(frames.try_recv().is_err());

        rx.handle(&build_fec(0, 3, flags));
        rx.handle(&build_fec(3, 2, flags));
        let got = frames.try_recv().expect("frame should be recovered and delivered");
        assert_eq!(got.data, orig);
        assert!(!got.region);
        assert_eq!(rx.stats.fec_recovered.load(Relaxed), 2);
        assert_eq!(rx.stats.nacks.load(Relaxed), 0);
        assert_eq!(rx.small_seen, unit == TINY_PAYLOAD);
    }

    #[test]
    fn fec_preserves_region_flag() {
        let (mut rx, _host, frames) = receiver();
        rx.regions = true;
        rx.next = Some(1);
        let unit = MAX_PAYLOAD;
        let orig: Vec<u8> = (0..unit * 2 + 100).map(|i| (i & 0xFF) as u8).collect();
        let frags: Vec<&[u8]> = orig.chunks(unit).collect();
        let mut max_len = 0usize;
        let mut xor_len = 0u16;
        for f in &frags {
            xor_len ^= f.len() as u16;
            max_len = max_len.max(f.len());
        }
        let mut body = vec![0u8; max_len];
        for f in &frags {
            for (d, &b) in body[..f.len()].iter_mut().zip(*f) {
                *d ^= b;
            }
        }
        for idx in [0usize, 2] {
            let mut w = Writer::with_capacity(24 + frags[idx].len());
            w.udp_header(U_VIDEO, VIDEO_F_REGION, TOKEN)
                .u32(1)
                .u16(idx as u16)
                .u16(3)
                .u64(2000)
                .bytes(frags[idx]);
            rx.handle(&w.0);
        }
        let mut fec = Writer::with_capacity(28 + max_len);
        fec.udp_header(U_VIDEO_FEC, VIDEO_F_REGION, TOKEN)
            .u32(1)
            .u16(3)
            .u16(0)
            .u8(3)
            .u8(0)
            .u16(xor_len)
            .u64(2000)
            .bytes(&body);
        rx.handle(&fec.0);
        let got = frames.try_recv().expect("region frame should recover");
        assert!(got.region);
        assert_eq!(got.data, orig);
    }

    #[test]
    fn rs_fec_recovers_consecutive_burst_including_last_fragment() {
        let (mut rx, _host, frames) = receiver();
        rx.next = Some(1);
        let unit = MAX_PAYLOAD;
        let data_shards = 12usize;
        let parity_shards = 3usize;
        let last_len = 317usize;
        let total = (data_shards - 1) * unit + last_len;
        let orig: Vec<u8> = (0..total).map(|i| (i.wrapping_mul(73) ^ (i >> 3)) as u8).collect();
        let mut enc = reed_solomon_simd::ReedSolomonEncoder::new(data_shards, parity_shards, unit).unwrap();
        let mut pad = Vec::new();
        for idx in 0..data_shards {
            let s = idx * unit;
            let e = (s + unit).min(orig.len());
            if e - s < unit {
                pad.clear();
                pad.extend_from_slice(&orig[s..e]);
                pad.resize(unit, 0);
                enc.add_original_shard(&pad).unwrap();
            } else {
                enc.add_original_shard(&orig[s..e]).unwrap();
            }
        }
        let encoded = enc.encode().unwrap();
        // Drop 3 consecutive fragments including the last fragment (9, 10, 11).
        for idx in 0..9 {
            let s = idx * unit;
            let e = (s + unit).min(orig.len());
            let mut w = Writer::with_capacity(24 + (e - s));
            w.udp_header(U_VIDEO, VIDEO_F_KEY, TOKEN)
                .u32(1)
                .u16(idx as u16)
                .u16(data_shards as u16)
                .u64(5000)
                .bytes(&orig[s..e]);
            rx.handle(&w.0);
        }
        assert!(frames.try_recv().is_err());
        for pidx in 0..parity_shards {
            let shard = encoded.recovery(pidx).unwrap();
            let mut w = Writer::with_capacity(28 + unit);
            w.udp_header(U_VIDEO_FEC_RS, VIDEO_F_KEY, TOKEN)
                .u32(1)
                .u16(data_shards as u16)
                .u16(parity_shards as u16)
                .u16(pidx as u16)
                .u16(last_len as u16)
                .u64(5000)
                .bytes(shard);
            rx.handle(&w.0);
        }
        let got = frames.try_recv().expect("RS FEC should recover 3 consecutive lost fragments");
        assert_eq!(got.data, orig);
        assert!(got.key);
        assert_eq!(rx.stats.fec_recovered.load(Relaxed), 3);
        assert_eq!(rx.stats.nacks.load(Relaxed), 0);
    }

    #[test]
    fn udp_silence_reprobes_then_disconnects() {
        let (mut rx, host, _frames, control, events) = receiver_with_control();
        let t0 = now_us();
        rx.tick(t0);
        assert!(rx.hello_sent && rx.hello_sent_us != 0);

        let mut buf = [0u8; 256];
        while host.recv(&mut buf).is_ok() {}
        while control.try_recv().is_ok() {}

        let t_reprobe = rx.hello_sent_us + UDP_SILENCE_REPROBE_US;
        rx.tick(t_reprobe);
        let mut saw_hello = false;
        let mut saw_ping = false;
        while let Ok(n) = host.recv(&mut buf) {
            let mut r = Reader::new(&buf[..n]);
            if let (Some(_), Some(ty)) = (r.u16(), r.u8()) {
                saw_hello |= ty == U_HELLO;
                saw_ping |= ty == U_PING;
            }
        }
        assert!(saw_hello && saw_ping, "expected U_HELLO and U_PING reprobe");
        assert!(control.try_iter().any(|m| m[4..] == [T_REQUEST_KEYFRAME]));
        assert!(!rx.stop.load(Relaxed));
        assert!(events.try_recv().is_err());

        let mut pong = Writer::with_capacity(24);
        pong.udp_header(U_PONG, 0, TOKEN).u64(t_reprobe).u64(t_reprobe + 100);
        rx.handle(&pong.0);
        let after_pong = rx.last_rx_us + UDP_SILENCE_REPROBE_US - 10_000;
        rx.tick(after_pong);
        assert!(!rx.stop.load(Relaxed));
        assert!(events.try_recv().is_err());

        rx.tick(rx.last_rx_us + UDP_SILENCE_TIMEOUT_US);
        assert!(rx.stop.load(Relaxed));
        assert!(matches!(events.try_recv(), Ok(Event::Disconnected(_))));
    }

    #[test]
    fn waiting_key_skips_nacking_obsolete_p_frames() {
        let (mut rx, host, _frames) = streaming();
        rx.waiting_key = true;
        recv(&mut rx, &video(2, 0, 3, false));
        recv(&mut rx, &video(2, 2, 3, false));
        recv(&mut rx, &heartbeat(2));
        rx.tick(now_us());
        assert_eq!(nacks(&host), vec![], "obsolete P-frame must not be NACKed while waiting_key");

        recv(&mut rx, &video(3, 0, 3, true));
        recv(&mut rx, &video(3, 2, 3, true));
        recv(&mut rx, &heartbeat(3));
        rx.tick(now_us());
        assert_eq!(nacks(&host), vec![(3, vec![1])]);
    }
}
