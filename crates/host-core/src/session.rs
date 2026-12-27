//! One viewer's session, written once: Hello/HelloAck, the control messages, the 500 ms control
//! loop (adaptation, window-sized stream, minimized viewer), privacy screen, clipboard and the
//! file connection. The platform only opens capture/encode, injects input and reads/writes its
//! clipboard (platform.rs).

use crate::adapt::{Action, Adaptation, AdaptiveController, FecController, HostInterval, PaceController};
use crate::hello::{self, Hello, HelloAck, HelloError};
use crate::platform::*;
use crate::privacy::PrivacyCtl;
use crate::regions::pace::Motion;
use crate::server::{Server, Status};
use crate::stream::{effective_kbps, hidden_kbps, Geometry, region_updates_active};
use crate::telemetry::{TelemetryDelta, TelemetryInbox};
use crate::telemetry_log::{self, TelemetryLog};
use serde_json::json;
use crate::udp::{Handlers, PacketSize, Udp};
use uulan_core::audio_codec;
use crate::{log, reason};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use uulan_core::files::{ClipFiles, Dir, EventFn, FileEvent, FileLink, Purpose, Shelf};
use uulan_core::net::{now_us, read_msg, write_msg};
use uulan_core::proto::*;

/// A viewer that went away without closing the connection (it slept, lost the network) would
/// otherwise keep the session, and the displays awake, forever.
const CLIENT_SILENCE_LIMIT_US: u64 = 20_000_000;
const TICK: Duration = Duration::from_millis(500);

/// Where encoded frames and audio go: the session's UDP peer.
#[derive(Clone)]
pub struct FrameOut {
    wan: bool,
    opus: Option<Arc<Mutex<audio_codec::Encoder>>>,
    udp: Arc<Udp>,
    token: u32,
}

impl FrameOut {
    pub fn new(udp: Arc<Udp>, token: u32) -> Self {
        FrameOut { udp, token, opus: None, wan: false }
    }

    /// One access unit. `capture_us`/`encode_done_us`: `uulan_core::net::now_us` time (0: unknown).
    pub fn send_frame(&self, data: Vec<u8>, key: bool, capture_us: u64, encode_done_us: u64, frame_id: u32) {
        let flags = if key { VIDEO_F_KEY } else { 0 };
        self.udp.send_frame(data, flags, capture_us, encode_done_us, frame_id, self.token);
    }

    /// One access unit that may be an H.264 LTR recovery P-frame (`ltr = true`).
    pub fn send_frame_ext(
        &self,
        data: Vec<u8>,
        key: bool,
        ltr: bool,
        capture_us: u64,
        encode_done_us: u64,
        frame_id: u32,
    ) {
        let flags = if key { VIDEO_F_KEY } else { 0 } | if ltr { VIDEO_F_LTR } else { 0 };
        self.udp.send_frame(data, flags, capture_us, encode_done_us, frame_id, self.token);
    }

    /// A region packet (`regions::RegionCoder::finish`; only once `VideoSpec::regions` is set).
    pub fn send_region(&self, data: Vec<u8>, capture_us: u64, encode_done_us: u64, frame_id: u32) {
        self.udp.send_frame(data, VIDEO_F_REGION, capture_us, encode_done_us, frame_id, self.token);
    }

    /// Recheck the local sender queue before encoding another WAN picture.
    /// The caller keeps capturing so a newer raw picture can replace the pending one.
    pub fn video_retry_delay(&self) -> Option<Duration> {
        if !self.wan { return None; }
        wan_queue_delay(self.backlog_us())
    }

    /// Interleaved s16 PCM.
    pub fn send_audio(&self, pcm: &[i16], channels: u8, rate: u32, capture_us: u64) {
        if let Some(encoder) = &self.opus {
            if channels == 2 && rate == 48_000 {
                if let Ok(frame) = pcm.try_into() {
                    let mut packet = [0; TINY_PAYLOAD];
                    if let Ok(len) = encoder.lock().unwrap().encode(frame, &mut packet) {
                        self.udp.send_opus(&packet[..len], capture_us, self.token);
                        return;
                    }
                }
            }
        }
        self.udp.send_audio(pcm, channels, rate, capture_us, self.token);
    }

    /// How long the video still waiting to be sent takes at the pacing rate.
    pub fn backlog_us(&self) -> u64 {
        self.udp.backlog_us()
    }
}

fn wan_queue_delay(backlog_us: u64) -> Option<Duration> {
    let excess = backlog_us.saturating_sub(crate::udp::BACKLOG_HOLD_US);
    (excess > 0).then(|| Duration::from_micros(excess.clamp(1_000, 8_000)))
}

#[cfg(test)]
mod wan_queue_tests {
    use super::*;

    #[test]
    fn queue_delay_tracks_excess_and_resumes_after_drain() {
        let budget = crate::udp::BACKLOG_HOLD_US;
        assert_eq!(wan_queue_delay(budget), None);
        assert_eq!(wan_queue_delay(budget + 1), Some(Duration::from_millis(1)));
        assert_eq!(wan_queue_delay(budget + 4_000), Some(Duration::from_millis(4)));
        assert_eq!(wan_queue_delay(u64::MAX), Some(Duration::from_millis(8)));
        assert_eq!(wan_queue_delay(0), None);
    }
}

enum Cmd {
    Viewport(u32, u32),
    Visible(bool),
    Switched(VideoInfo),
    Stop,
}

/// The session as the platform's adapters reach it: messages to the viewer and events.
/// Requires two confirmations for the same lost point before forcing a large IDR keyframe
/// (ported from `airhand`'s `refs::KeyframeGate`), avoiding giant IDRs while a fast repair is
/// already on the wire.
#[derive(Default)]
struct KeyframeGate {
    first: Option<(u32, u64)>,
}

impl KeyframeGate {
    const REPEAT_MIN_US: u64 = 50_000;
    const TTL_US: u64 = 5_000_000;

    fn confirm(&mut self, decoded: u32, now: u64) -> bool {
        match self.first {
            Some((d, at)) if d == decoded && now.saturating_sub(at) < Self::TTL_US => {
                let ok = now.saturating_sub(at) >= Self::REPEAT_MIN_US;
                if ok {
                    self.first = None;
                }
                ok
            }
            _ => {
                self.first = Some((decoded, now));
                false
            }
        }
    }
}

pub struct SessionLink {
    token: u32,
    ext_flags: AtomicU32,
    tcp: Mutex<TcpStream>,
    hello_sent: AtomicBool,
    stopped: AtomicBool,
    last_keyframe_us: AtomicU64,
    kf_gate: Mutex<KeyframeGate>,
    video: Mutex<Option<Arc<dyn Video>>>,
    cursor_scale: AtomicU32,
    secure_desktop: AtomicBool,
    fail: Mutex<Option<String>>,
    ctl: Mutex<Option<Sender<Cmd>>>,
    session: OnceLock<Weak<Session>>,
}

impl SessionLink {
    pub(crate) fn new(tcp: TcpStream, token: u32) -> Arc<Self> {
        Arc::new(SessionLink {
            token,
            ext_flags: AtomicU32::new(0),
            tcp: Mutex::new(tcp),
            hello_sent: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            last_keyframe_us: AtomicU64::new(0),
            kf_gate: Mutex::new(KeyframeGate::default()),
            video: Mutex::new(None),
            cursor_scale: AtomicU32::new(1f32.to_bits()),
            secure_desktop: AtomicBool::new(false),
            fail: Mutex::new(None),
            ctl: Mutex::new(None),
            session: OnceLock::new(),
        })
    }

    pub fn token(&self) -> u32 {
        self.token
    }

    /// The session has ended: adapters stop their threads.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Relaxed)
    }

    /// A message to the viewer on the control connection.
    pub fn send(&self, ty: u8, payload: &[u8]) -> bool {
        let mut s = self.tcp.lock().unwrap();
        write_msg(&mut s, ty, payload).is_ok()
    }

    /// Stream pixels per display pixel (the pointer's size).
    pub fn cursor_scale(&self) -> f32 {
        f32::from_bits(self.cursor_scale.load(Relaxed))
    }

    /// A keyframe for the viewer; at most one forced keyframe per 400 ms (they are large, and
    /// on a lossy link back-to-back ones pile up and make the loss worse).
    pub fn request_keyframe(&self) {
        self.request_recovery(None);
    }

    /// Network-loss recovery: when `decoded` is `Some(id)`, tries a compact LTR recovery P-frame
    /// immediately; otherwise gates IDR keyframes via `KeyframeGate` (2-strike confirmation for
    /// the same lost point) and the 400 ms cooldown.
    pub fn request_recovery(&self, decoded: Option<u32>) {
        let now = now_us();
        let last = self.last_keyframe_us.load(Relaxed);
        if last != 0 && now.saturating_sub(last) < 400_000 {
            return;
        }
        let v = self.video.lock().unwrap().clone();
        let Some(v) = v else { return };
        if let Some(d) = decoded.filter(|&id| id > 0) {
            if v.recover_ltr(d) {
                self.last_keyframe_us.store(now, Relaxed);
                self.kf_gate.lock().unwrap().first = None;
                return;
            }
            if !self.kf_gate.lock().unwrap().confirm(d, now) {
                return;
            }
        } else {
            self.kf_gate.lock().unwrap().first = None;
        }
        self.last_keyframe_us.store(now, Relaxed);
        v.request_keyframe();
    }

    /// The lock screen or an elevation prompt is up (or gone): the viewer says it can't be seen.
    pub fn secure_desktop(&self, on: bool) {
        if !self.hello_sent.load(Relaxed) || self.secure_desktop.swap(on, Relaxed) == on {
            return;
        }
        self.send(T_SECURE_DESKTOP, &[on as u8]);
        log(if on { "lock screen / elevation prompt up: the viewer can't see it" } else { "back on the desktop" });
    }

    /// Injected input goes nowhere: `app` (an elevated window) has the focus. None: it works again.
    pub fn input_blocked(&self, app: Option<&str>) {
        let mut b = vec![app.is_some() as u8];
        b.extend_from_slice(app.unwrap_or("").as_bytes());
        self.send(T_INPUT_BLOCKED, &b);
    }

    /// Tells the viewer that the host HUD/hotkey froze or resumed remote input (only if negotiated).
    pub fn input_frozen(&self, frozen: bool) {
        if self.ext_flags.load(Relaxed) & CAP_HOST_HUD != 0 {
            self.send(T_INPUT_FROZEN, &[frozen as u8]);
        }
    }

    /// Ends the session cleanly from the host side (e.g. HUD Disconnect button).
    pub fn disconnect(&self) {
        if let Some(s) = self.session.get().and_then(|w| w.upgrade()) {
            s.stop("disconnected on the host", BYE_CLOSED_ON_HOST);
        }
    }

    /// Ends the session from a worker thread: the viewer is told why (worth a reconnect), then
    /// the control thread sees the connection close.
    pub fn fail(&self, why: String, for_viewer: String) {
        self.fail_with(why, for_viewer, true);
    }

    /// `fail`; `retry`: whether the viewer should offer to reconnect (not when the person at the
    /// host stopped the sharing on purpose).
    pub fn fail_with(&self, why: String, for_viewer: String, retry: bool) {
        *self.fail.lock().unwrap() = Some(why);
        if self.hello_sent.load(Relaxed) {
            let mut b = vec![if retry { HOST_ERROR_RETRY } else { 0 }];
            b.extend_from_slice(for_viewer.as_bytes());
            self.send(T_HOST_ERROR, &b);
        }
        let _ = self.tcp.lock().unwrap().shutdown(Shutdown::Both);
    }

    /// The platform moved the stream to another display (熄屏, or back) with `first_id` the
    /// first frame of it. Call before that frame is sent.
    pub fn video_switched(&self, info: VideoInfo, first_id: u32, chroma_changed: bool) {
        self.announce_size(info.size, first_id);
        if chroma_changed {
            self.send(T_CHROMA, &[info.chroma_444 as u8]);
        }
        log(format!("streaming another display now, {}x{}", info.size.0, info.size.1));
        if let Some(tx) = self.ctl.lock().unwrap().as_ref() {
            let _ = tx.send(Cmd::Switched(info));
        }
        self.last_keyframe_us.store(0, Relaxed);
        self.request_keyframe();
    }

    /// The encoder fell back to 4:2:0 (or got 4:4:4) mid-stream.
    pub fn chroma(&self, on: bool) {
        self.send(T_CHROMA, &[on as u8]);
    }

    /// The viewer's address.
    pub fn peer(&self) -> Option<std::net::SocketAddr> {
        self.tcp.lock().unwrap().peer_addr().ok()
    }

    /// The control connection's socket (for the platform to look at its interface).
    #[cfg(unix)]
    pub fn raw_fd(&self) -> i32 {
        use std::os::fd::AsRawFd;
        self.tcp.lock().unwrap().as_raw_fd()
    }

    /// The session's file connection, waiting up to `timeout` for the viewer to open it.
    pub fn file_link(&self, timeout: Duration) -> Option<FileLink> {
        self.session.get().and_then(Weak::upgrade)?.wait_file_link(timeout)
    }

    /// A message the viewer shows as a toast (over the file connection; dropped without one).
    pub fn notice(&self, text: &str) {
        if let Some(l) = self.file_link(Duration::ZERO) {
            l.notice(text);
        }
    }

    /// Something was copied on the host.
    pub fn copied(&self, c: Copied) {
        let Some(s) = self.session.get().and_then(Weak::upgrade) else { return };
        s.copied(c);
    }

    fn announce_size(&self, size: (u32, u32), first_id: u32) {
        let mut w = Writer::with_capacity(8);
        w.u16(size.0 as u16).u16(size.1 as u16).u32(first_id);
        self.send(T_STREAM_SIZE, &w.0);
    }
}

/// Drops stale input that queued behind a network stall (> 2 s behind baseline) so a reconnect
/// or Wi-Fi recovery never replays old clicks/keystrokes, ported from `airhand`'s `InputClock`.
#[derive(Default)]
struct InputClock {
    baseline: Option<(i64, u64)>,
    late_since: Option<u64>,
    stale_released: bool,
}

impl InputClock {
    const STALE_US: i64 = 2_000_000;
    const RESET_LATE_US: u64 = 5_000_000;

    /// Returns `Ok(())` to inject the event, or `Err(release_all)` to drop it (with `true` the
    /// first time a stale burst begins so held keys are released).
    fn check(&mut self, sent_us: u64, recv_us: u64) -> Result<(), bool> {
        let offset = recv_us as i64 - sent_us as i64;
        let Some((mut base, base_at)) = self.baseline else {
            self.baseline = Some((offset, recv_us));
            self.late_since = None;
            self.stale_released = false;
            return Ok(());
        };
        // Allow at most +1 ms/s upward baseline drift to absorb clock skew.
        let elapsed_us = recv_us.saturating_sub(base_at);
        let drifted = base.saturating_add((elapsed_us / 1000) as i64);
        if offset > drifted.saturating_add(Self::STALE_US) {
            let since = *self.late_since.get_or_insert(recv_us);
            if recv_us.saturating_sub(since) >= Self::RESET_LATE_US {
                // Path itself became slower for 5 s straight: re-anchor baseline.
                self.baseline = Some((offset, recv_us));
                self.late_since = None;
                self.stale_released = false;
                return Ok(());
            }
            let release = !self.stale_released;
            self.stale_released = true;
            return Err(release);
        }
        self.late_since = None;
        self.stale_released = false;
        if offset < base {
            base = offset;
            self.baseline = Some((base, recv_us));
        } else if drifted > base && offset <= drifted {
            self.baseline = Some((drifted.min(offset), recv_us));
        }
        Ok(())
    }
}

pub struct Session {
    pub link: Arc<SessionLink>,
    pub(crate) ip: Ipv4Addr,
    host: Arc<dyn Host>,
    server: Weak<Server>,
    udp: Arc<Udp>,
    platform: OnceLock<Arc<dyn HostSession>>,
    files: Mutex<Option<FileLink>>,
    files_cv: Condvar,
    /// Files copied here, for the viewer to paste.
    shelf: Arc<Shelf>,
    file_clip_bidir: AtomicBool,
    ext_flags: u32,
    input: Mutex<Option<Arc<dyn Input>>>,
    input_clock: Mutex<InputClock>,
    clipboard: Mutex<Option<Arc<dyn Clipboard>>>,
    cursor: Mutex<Option<Box<dyn Cursor>>>,
    audio: Mutex<Option<Box<dyn Service>>>,
    privacy: OnceLock<Arc<PrivacyCtl>>,
    inbox: Mutex<TelemetryInbox>,
    is_aux: bool,
    pub(crate) started: AtomicBool,
    pub(crate) stopped: AtomicBool,
    cleanup: Arc<(Mutex<bool>, Condvar)>,
}

/// Runs its function once both parties are done, on the thread of the second.
struct AfterBoth(Mutex<(u8, Option<Box<dyn FnOnce() + Send>>)>);

impl AfterBoth {
    fn new(f: impl FnOnce() + Send + 'static) -> Self {
        AfterBoth(Mutex::new((2, Some(Box::new(f)))))
    }

    fn done(&self) {
        let f = {
            let mut g = self.0.lock().unwrap();
            g.0 = g.0.saturating_sub(1);
            if g.0 == 0 {
                g.1.take()
            } else {
                None
            }
        };
        if let Some(f) = f {
            f();
        }
    }
}

impl Session {
    pub fn token(&self) -> u32 {
        self.link.token
    }

    pub(crate) fn blocks_display_setup(&self, req: &DisplayRequest) -> bool {
        self.privacy.get().is_some_and(|p| p.is_dark() || p.is_handoff_active())
            || self.platform.get().is_some_and(|p| p.blocks_display_setup(req))
    }

    pub(crate) fn is_handoff_active(&self) -> bool {
        self.privacy.get().is_some_and(|p| p.is_handoff_active())
    }

    /// Waits (bounded) for this stopped session's display/window cleanup to complete so a new
    /// session does not race `host.open()` against an in-flight display restore.
    pub(crate) fn wait_cleanup(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.cleanup;
        let mut done = lock.lock().unwrap();
        while !*done {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            done = cv.wait_timeout(done, rem).unwrap().0;
        }
    }

    fn wait_file_link(&self, timeout: Duration) -> Option<FileLink> {
        let deadline = Instant::now() + timeout;
        let mut g = self.files.lock().unwrap();
        loop {
            if self.stopped.load(Relaxed) {
                return None;
            }
            if let Some(l) = g.as_ref().filter(|l| !l.is_closed()) {
                return Some(l.clone());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            g = self.files_cv.wait_timeout(g, rem).unwrap().0;
        }
    }

    fn link_source(self: &Arc<Self>) -> LinkSource {
        let weak = Arc::downgrade(self);
        Arc::new(move |t| weak.upgrade().and_then(|s| s.wait_file_link(t)))
    }

    pub fn stop(&self, why: &str, bye: u8) {
        if self.stopped.swap(true, Relaxed) {
            return;
        }
        self.link.stopped.store(true, Relaxed);
        if let Some(tx) = self.link.ctl.lock().unwrap().take() {
            let _ = tx.send(Cmd::Stop);
        }
        self.files_cv.notify_all();
        self.shelf.clear();
        self.udp.end_session(self.link.token);
        if let Some(i) = self.input.lock().unwrap().take() {
            i.release_all();
        }
        // The displays come back on here if they were dark (熄屏), and the cover comes down. If
        // that is still going up on its thread and this thread may not wait for it (a Mac's main
        // thread: the cover needs it), it comes down there after; the platform's session, which
        // it needs till then, goes last either way.
        let platform = self.platform.get().cloned();
        let may_wait = platform.as_ref().is_none_or(|p| p.may_wait_here());
        let cleanup = self.cleanup.clone();
        let let_go = Arc::new(AfterBoth::new(move || {
            if let Some(p) = platform {
                p.stop();
            }
            let (lock, cv) = &*cleanup;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }));
        let privacy_down = let_go.clone();
        match self.privacy.get() {
            Some(p) => p.end(may_wait, Box::new(move || privacy_down.done())),
            None => privacy_down.done(),
        }
        if let Some(f) = self.files.lock().unwrap().take() {
            f.close();
        }
        if let Some(c) = self.clipboard.lock().unwrap().take() {
            c.stop();
        }
        if let Some(c) = self.cursor.lock().unwrap().take() {
            c.stop();
        }
        if let Some(a) = self.audio.lock().unwrap().take() {
            a.stop();
        }
        if let Some(v) = self.link.video.lock().unwrap().take() {
            v.stop();
        }
        let_go.done();
        let started = self.started.load(Relaxed);
        if bye != 0 && started {
            self.link.send(T_BYE, &[bye]);
        }
        let _ = self.link.tcp.lock().unwrap().shutdown(Shutdown::Both);
        if started {
            log(format!("session ended ({why})"));
            if let Some(t) = self.server.upgrade().and_then(|s| s.tlog.clone()) {
                t.event("session_end", json!({ "reason": why }));
                t.flush();
            }
        }
        // Over now, not when the reader sees the connection close: on Windows a shutdown doesn't
        // wake a blocked recv, so that waits for the viewer to close its end.
        if let Some(s) = self.server.upgrade() {
            s.finished(self);
        }
    }

    /// `stop` ran while the session was starting: stop what was started after it.
    fn stop_late(&self) {
        if let Some(c) = self.clipboard.lock().unwrap().take() {
            c.stop();
        }
        if let Some(c) = self.cursor.lock().unwrap().take() {
            c.stop();
        }
        if let Some(a) = self.audio.lock().unwrap().take() {
            a.stop();
        }
        if let Some(v) = self.link.video.lock().unwrap().take() {
            v.stop();
        }
        // Nothing was asked of it yet (and the platform's session is stopped already).
        if let Some(p) = self.privacy.get() {
            p.end(true, Box::new(|| {}));
        }
        if let Some(tx) = self.link.ctl.lock().unwrap().take() {
            let _ = tx.send(Cmd::Stop);
        }
    }

    fn copied(&self, c: Copied) {
        let send = |b: &[u8]| self.link.send(T_CLIPBOARD, b);
        match c {
            Copied::Text(text) => {
                // The files copied before are not on the clipboard any more: not fetched from now on.
                self.shelf.clear();
                let mut w = Writer::with_capacity(text.len() + 1);
                w.u8(CLIP_TEXT).bytes(text.as_bytes());
                send(&w.0);
            }
            Copied::Html(plain, html) => {
                self.shelf.clear();
                if self.ext_flags & CAP_CLIP_RICH != 0 {
                    if let Some(payload) = encode_rich_clipboard(CLIP_HTML, &plain, &html) {
                        send(&payload);
                        return;
                    }
                }
                let mut w = Writer::with_capacity(plain.len() + 1);
                w.u8(CLIP_TEXT).bytes(plain.as_bytes());
                send(&w.0);
            }
            Copied::Rtf(plain, rtf) => {
                self.shelf.clear();
                if self.ext_flags & CAP_CLIP_RICH != 0 {
                    if let Some(payload) = encode_rich_clipboard(CLIP_RTF, &plain, &rtf) {
                        send(&payload);
                        return;
                    }
                }
                let mut w = Writer::with_capacity(plain.len() + 1);
                w.u8(CLIP_TEXT).bytes(plain.as_bytes());
                send(&w.0);
            }
            Copied::Files(paths) => {
                let clip = {
                    // Counted as the user who copied them (the files are sent that way too).
                    let _user = self.host.files().map(|f| f.as_user());
                    self.shelf.offer(paths)
                };
                log(format!("copied here: {} ({:?} files, {:?} bytes), clip {}", clip.label(), clip.files, clip.total, clip.id));
                send(&clip.encode());
            }
            Copied::Image(png) => match self.shelf.offer_image(&png) {
                Some(clip) => {
                    log(format!("copied here: a picture ({} bytes), clip {}", png.len(), clip.id));
                    send(&clip.encode());
                }
                None => {
                    send(&ClipFiles::empty().encode());
                }
            },
            Copied::ClearFiles => {
                self.shelf.clear();
                send(&ClipFiles::empty().encode());
            }
        }
    }

    fn dispatch(self: &Arc<Self>, ty: u8, body: &[u8]) {
        let mut r = Reader::new(body);
        let input = || self.input.lock().unwrap().clone();
        let cmd = |c: Cmd| {
            if let Some(tx) = self.link.ctl.lock().unwrap().as_ref() {
                let _ = tx.send(c);
            }
        };
        let accept_input = |sent_us: Option<u64>, i: &Arc<dyn Input>| -> bool {
            let Some(ts) = sent_us else { return true };
            match self.input_clock.lock().unwrap().check(ts, now_us()) {
                Ok(()) => true,
                Err(release) => {
                    if release {
                        log("input: dropping stale queued input (>2s) and releasing keys");
                        i.release_all();
                    }
                    false
                }
            }
        };
        match ty {
            T_KEY => {
                if let (Some(sc), Some(f), Some(i)) = (r.u16(), r.u8(), input()) {
                    if accept_input(r.u64(), &i) {
                        i.key(sc, f & 1 != 0, f & 2 != 0);
                    }
                }
            }
            T_MOUSE_BUTTON => {
                if let (Some(b), Some(f), Some(x), Some(y), Some(i)) = (r.u8(), r.u8(), r.u16(), r.u16(), input()) {
                    if accept_input(r.u64(), &i) {
                        i.button(b, f & 1 != 0, x, y, f & 2 != 0);
                    }
                }
            }
            T_SCROLL => {
                if let (Some(dx), Some(dy), Some(i)) = (r.u16(), r.u16(), input()) {
                    // Viewers before the flag: a wheel sends whole notches (120), a trackpad or a
                    // finger drag anything in between.
                    let (precise, sent_us) = match r.u8() {
                        Some(f) => (f & SCROLL_F_PRECISE != 0, r.u64()),
                        None => (dx as i16 % 120 != 0 || dy as i16 % 120 != 0, None),
                    };
                    if accept_input(sent_us, &i) {
                        i.scroll(dx as i16, dy as i16, precise);
                    }
                }
            }
            T_RELEASE_ALL => {
                if let Some(i) = input() {
                    i.release_all();
                }
            }
            T_REQUEST_KEYFRAME => self.link.request_recovery(r.u32()),
            T_SMALL_PACKETS => {
                let Some(size) = r.u8().and_then(PacketSize::from_mode) else { return };
                if self.ext_flags & CAP_WAN_MODE != 0 && size != PacketSize::Tiny { return; }
                self.udp.set_packet_size(self.link.token, size);
                self.link.request_keyframe();
            }
            T_VIEWPORT => {
                if let (Some(w), Some(h)) = (r.u16(), r.u16()) {
                    cmd(Cmd::Viewport(w as u32, h as u32));
                }
            }
            T_VISIBILITY => {
                if let Some(v) = r.u8() {
                    cmd(Cmd::Visible(v != 0));
                }
            }
            T_FILE_PULL => {
                // Off this thread: the clipboard may be busy for a moment, and the viewer asks as
                // soon as its file connection is answered, which can be just before it is in place.
                let weak = Arc::downgrade(self);
                let _ = std::thread::Builder::new().name("host-file-pull".into()).spawn(move || {
                    let Some(s) = weak.upgrade() else { return };
                    let Some(link) = s.wait_file_link(Duration::from_secs(5)) else {
                        return log("file pull without a file connection");
                    };
                    let copied = match s.platform.get() {
                        Some(p) => p.copied_files(),
                        None => Err(String::new()),
                    };
                    match copied {
                        Ok(paths) => {
                            log(format!("sending {} copied item(s) to the viewer", paths.len()));
                            link.send(paths);
                        }
                        Err(why) => link.notice(&why),
                    }
                });
            }
            T_PRIVACY => {
                let mode = r.u8().unwrap_or(PRIVACY_MODE_OFF);
                let screen = match (r.u16(), r.u16(), r.u16()) {
                    (Some(w), Some(h), Some(s)) if w > 0 && h > 0 => Some((w, h, s)),
                    _ => None,
                };
                if mode == PRIVACY_MODE_DISPLAYS_OFF && !self.is_aux {
                    if let Some(srv) = self.server.upgrade() {
                        srv.stop_all_aux("primary entered display-off", BYE_CLOSED_ON_HOST);
                    }
                }
                if let Some(p) = self.privacy.get() {
                    p.request(mode, screen);
                }
            }
            T_PRIVACY_IMAGE => {
                if let Some(p) = self.privacy.get() {
                    p.image_chunk(&mut r);
                }
            }
            T_APP_LIST_REQ => {
                if self.is_aux || self.ext_flags & CAP_APP_HANDOFF == 0 {
                    return;
                }
                let Some(request_id) = r.u32() else { return };
                if let Some(p) = self.privacy.get() {
                    p.list_apps(request_id);
                }
            }
            T_APP_HANDOFF => {
                if self.is_aux || self.ext_flags & CAP_APP_HANDOFF == 0 {
                    return;
                }
                let Some(req) = decode_app_handoff(body) else { return };
                if let Some(p) = self.privacy.get() {
                    p.app_handoff(req);
                }
            }
            T_POWER_ACTION => {
                let Some(action) = r.u8() else { return };
                let res = if self.ext_flags & CAP_POWER_CTL == 0 {
                    Err("被控端未启用远程电源控制".into())
                } else {
                    match self.platform.get() {
                        Some(p) => p.power_action(action),
                        None => Err("会话尚未就绪".into()),
                    }
                };
                let (status, msg) = match res {
                    Ok(m) => (0u8, m),
                    Err(m) => (1u8, m),
                };
                let mut w = Writer::with_capacity(1 + msg.len());
                w.u8(status).bytes(msg.as_bytes());
                self.link.send(T_POWER_ACTION, &w.0);
            }
            T_CLIPBOARD => {
                let Some(cb) = self.clipboard.lock().unwrap().clone() else { return };
                let bidir = self.file_clip_bidir.load(Relaxed);
                match r.u8() {
                    Some(CLIP_TEXT) => {
                        if let Ok(text) = String::from_utf8(r.rest().to_vec()) {
                            cb.apply_text(text);
                        }
                    }
                    Some(CLIP_HTML) => {
                        if let Some((plain, html)) = decode_rich_clipboard(r.rest()) {
                            cb.apply_html(plain, html);
                        }
                    }
                    Some(CLIP_RTF) => {
                        if let Some((plain, rtf)) = decode_rich_clipboard(r.rest()) {
                            cb.apply_rtf(plain, rtf);
                        }
                    }
                    Some(CLIP_FILES) if bidir => {
                        if let Some(clip) = ClipFiles::decode(r.rest()) {
                            if clip.tops.is_empty() {
                                cb.withdraw_files();
                            } else {
                                cb.offer_files(clip, self.link_source());
                            }
                        }
                    }
                    Some(f @ CLIP_IMAGE) if bidir => {
                        let Some(clip) = ClipFiles::decode_msg(&[&[f][..], r.rest()].concat()) else { return };
                        let gen = cb.begin_image();
                        let source = self.link_source();
                        let _ = std::thread::Builder::new().name("host-clip-image".into()).spawn(move || {
                            let png = source(Duration::from_secs(5))
                                .ok_or_else(|| "no file connection".to_string())
                                .and_then(|link| link.fetch_clip(clip.id).recv().unwrap_or_else(|_| Err("connection closed".into())))
                                .and_then(|paths| {
                                    let p = paths.first().ok_or("nothing came")?;
                                    let b = std::fs::read(p).map_err(|e| e.to_string());
                                    let _ = std::fs::remove_file(p);
                                    b
                                });
                            match png {
                                Ok(png) => cb.apply_image(gen, png),
                                Err(e) => log(format!("picture copied on the viewer: {e}")),
                            }
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// A connection while the host takes none: read the viewer's Hello, then say why.
pub(crate) fn refuse_off(mut stream: TcpStream, why: &str) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    if let Ok((T_HELLO, _)) = read_msg(&mut stream) {
        let _ = write_msg(&mut stream, T_HELLO_ACK, &hello::refusal(3, why));
    }
}

fn codec_name(info: &VideoInfo) -> &'static str {
    if info.riv {
        return "RIV";
    }
    match (info.hevc, info.chroma_444, info.regions) {
        (true, true, true) => "HEVC 4:4:4 regions",
        (true, _, true) => "HEVC regions",
        (true, true, _) => "HEVC 4:4:4",
        (true, false, _) => "HEVC",
        _ => "H.264",
    }
}

fn codec_id(info: &VideoInfo) -> &'static str {
    if info.riv {
        return "RIV";
    }
    match (info.hevc, info.chroma_444, info.regions) {
        (true, true, true) => "HEVC_444_REGIONS",
        (true, _, true) => "HEVC_REGIONS",
        (true, true, _) => "HEVC_444",
        (true, false, _) => "HEVC",
        _ => "H264",
    }
}

fn random_token() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(now_us());
    (h.finish() as u32).max(1)
}

/// One control connection, from its first message to its end.
pub(crate) fn run(server: Arc<Server>, stream: TcpStream) {
    let Ok(peer) = stream.peer_addr() else { return };
    let IpAddr::V4(ip) = peer.ip() else { return };
    let _ = stream.set_nodelay(true);
    uulan_core::net::enable_tcp_keepalive(&stream);
    log(format!("TCP connection from {peer}"));
    let Ok(mut rd) = stream.try_clone() else { return };
    let _ = rd.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok((ty, body)) = read_msg(&mut rd) else { return };
    let _ = rd.set_read_timeout(None);
    if ty == FILE_HELLO {
        return files_connect(&server, stream, ip, &body);
    }
    let (is_aux, parent_token, hello_body) = if ty == T_POPOUT_HELLO {
        if body.len() < 4 {
            return;
        }
        let parent = u32::from_le_bytes(body[0..4].try_into().unwrap());
        (true, Some(parent), &body[4..])
    } else if ty == T_HELLO {
        (false, None, &body[..])
    } else {
        return;
    };
    let host = server.host.clone();
    let who = host.who();
    let refuse = |rd: &mut TcpStream, status: u8, why: &str| {
        let _ = write_msg(rd, T_HELLO_ACK, &hello::refusal(status, why));
    };
    let hello = match Hello::parse(hello_body) {
        Ok(h) => h,
        Err(HelloError::Version(v)) => {
            log(format!("client protocol v{v}, host v{VERSION}: rejected"));
            return refuse(&mut rd, 2, &reason::version_mismatch(who, v));
        }
        Err(HelloError::Malformed) => {
            log("malformed Hello: rejected");
            return refuse(&mut rd, 3, &reason::bad_hello(who));
        }
    };
    if !is_aux {
        if let Err(status) = server.authenticate(ip, &hello.password) {
            let why = if status == 3 { "尝试次数过多，请稍后重试" } else { "" };
            return refuse(&mut rd, status, why);
        }
    }
    // A viewer whose network died must not hold the send lock (and so the disconnect) for long.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let fps = hello.fps.clamp(10, server.opts.max_fps);
    let kbps = hello.kbps.clamp(2_000, server.opts.max_kbps);
    let req = DisplayRequest { display_id: hello.display_id, req: hello.req, fps, screen: hello.screen, aux: is_aux };
    if !is_aux {
        // If the outgoing session has its displays dark, or holds a virtual display of another
        // size, end it first so this one sees the real displays or can make its own.
        server.release_before_display_setup(&req);
    }

    let mut granted = hello::grant(hello.flags, !is_aux && host.files().is_some());
    if is_aux {
        granted &= !(F_AUDIO | F_CLIPBOARD | F_FILE_CLIP | F_FILE_CLIP_BIDIR | F_FILE_BROWSE);
    }
    let telemetry = granted & F_TELEMETRY != 0;
    let cursor_in_video = granted & F_CURSOR_IN_VIDEO != 0;
    let token = random_token();
    let ext_flags = hello.ext_flags & host.caps();
    let wan_mode = ext_flags & CAP_WAN_MODE != 0;
    let link = SessionLink::new(stream, token);
    link.ext_flags.store(ext_flags, Relaxed);
    let session = Arc::new(Session {
        link: link.clone(),
        ip,
        host: host.clone(),
        server: Arc::downgrade(&server),
        udp: server.udp.clone(),
        platform: OnceLock::new(),
        files: Mutex::new(None),
        files_cv: Condvar::new(),
        shelf: Arc::new(Shelf::default()),
        file_clip_bidir: AtomicBool::new(granted & F_FILE_CLIP_BIDIR != 0),
        ext_flags,
        input: Mutex::new(None),
        input_clock: Mutex::new(InputClock::default()),
        clipboard: Mutex::new(None),
        cursor: Mutex::new(None),
        audio: Mutex::new(None),
        privacy: OnceLock::new(),
        inbox: Mutex::new(TelemetryInbox::default()),
        is_aux,
        started: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
        cleanup: Arc::new((Mutex::new(false), Condvar::new())),
    });
    let _ = link.session.set(Arc::downgrade(&session));
    if let Some(parent) = parent_token {
        if let Err(why) = server.register_aux(parent, ip, &session) {
            return refuse(&mut rd, 3, why);
        }
    } else {
        server.activate(&session);
    }

    let end = |session: &Arc<Session>, why: &str| {
        session.stop(why, 0);
        server.finished(session);
    };
    let platform: Arc<dyn HostSession> = match host.open(&req, link.clone()) {
        Ok(p) => Arc::from(p),
        Err(r) => {
            log(format!("failed to start: {}", r.why));
            refuse(&mut rd, r.status, &r.why);
            return end(&session, "start failed");
        }
    };
    let _ = session.platform.set(platform.clone());
    if session.stopped.load(Relaxed) {
        platform.stop();
        return refuse(&mut rd, 3, &reason::replaced(who));
    }
    let motion = Arc::new(Motion::default());
    let input = platform.input().map(|i| Arc::new(Watched { input: i, motion: motion.clone() }) as Arc<dyn Input>);
    *session.input.lock().unwrap() = input.clone();
    {
        let (i1, i2) = (input.clone(), input.clone());
        let (l, s) = (Arc::downgrade(&link), Arc::downgrade(&session));
        server.udp.begin_session(
            token,
            ip,
            telemetry,
            Handlers {
                mouse_move: Box::new(move |x, y| {
                    if let Some(i) = &i1 {
                        i.mouse_move(x, y)
                    }
                }),
                mouse_rel: Box::new(move |dx, dy| {
                    if let Some(i) = &i2 {
                        i.mouse_rel(dx, dy)
                    }
                }),
                ready: Box::new(move || {
                    if let Some(l) = l.upgrade() {
                        l.request_keyframe()
                    }
                }),
                telemetry: Box::new(move |t| {
                    if let Some(s) = s.upgrade() {
                        s.inbox.lock().unwrap().push(t, now_us());
                    }
                }),
            },
        );
    }

    let pace = PaceController::new(server.opts.pace_max_mbps, wan_mode);
    if wan_mode {
        server.udp.set_packet_size(token, PacketSize::Tiny);
        server.udp.set_pace_mbps(pace.mbps() as u64);
    }
    if ext_flags & CAP_P2P_FRAME_STREAMS != 0 {
        server.udp.set_loopback_fast(token, true);
        server.udp.set_fec_mode(token, crate::udp::FecMode::Off);
    } else if ext_flags & CAP_FEC_RS != 0 {
        server.udp.set_fec_mode(token, crate::udp::FecMode::Rs);
    } else if ext_flags & CAP_FEC != 0 {
        server.udp.set_fec_mode(token, crate::udp::FecMode::Xor);
    }
    let riv = hello.riv && (host.caps() & CAP_RIV != 0);
    let stream = if riv { 0 } else { hello.grant_stream(host.caps()) };
    let spec = VideoSpec {
        req: hello.req,
        regions: stream,
        viewport: hello.viewport,
        hevc: !riv && hello.hevc,
        riv,
        chroma_444: !wan_mode && !riv && hello.hevc && hello.flags & F_CHROMA_444 != 0,
        cursor_in_video,
        audio: granted & F_AUDIO != 0,
        rates: Box::new(move |base, size| {
            let c = AdaptiveController::new(base.0, base.1, fps, kbps, 0, wan_mode);
            (c.fps(), effective_kbps(c.kbps(), base, size))
        }),
        motion,
    };
    let mut out = FrameOut::new(server.udp.clone(), token);
    out.wan = wan_mode;
    if spec.audio && wan_mode && ext_flags & CAP_OPUS_AUDIO != 0 {
        match audio_codec::Encoder::new() {
            Ok(enc) => out.opus = Some(Arc::new(Mutex::new(enc))),
            Err(err) => log(format!("Opus initialization failed: {err}")),
        }
    }
    let video = match platform.start_video(spec, out.clone()) {
        Ok(v) => v,
        Err(e) => {
            log(format!("failed to start: {e:#}"));
            if e.downcast_ref::<NeedsService>().is_some() || e.chain().any(|c| c.is::<NeedsService>()) {
                refuse(&mut rd, 4, "");
            } else {
                refuse(&mut rd, 3, &host.explain(&e, "开始推流时"));
            }
            return end(&session, "start failed");
        }
    };
    if session.stopped.load(Relaxed) {
        video.stop();
        refuse(&mut rd, 3, &reason::replaced(who));
        return end(&session, "replaced while starting");
    }
    *link.video.lock().unwrap() = Some(video.clone());
    let info = video.info();
    if info.chroma_444 {
        granted |= F_CHROMA_444;
    }
    let ctrl = AdaptiveController::new(info.base.0, info.base.1, fps, kbps, now_us(), wan_mode);
    let (display_id, display_name) = platform.display();
    let ack = HelloAck {
        token,
        udp_port: server.udp.port,
        size: info.size,
        fps: ctrl.fps(),
        kbps: ctrl.kbps(),
        hevc: info.hevc,
        riv: info.riv,
        granted,
        display_id,
        displays: platform.displays(),
        name: host.name(),
        os: host.os(),
        caps: host.caps(),
        stream: hello.stream.map(|_| if info.regions { stream } else { 0 }),
    };
    let geometry = Geometry::new(info.native, info.base, info.size, hello.viewport);
    link.cursor_scale.store(geometry.cursor_scale().to_bits(), Relaxed);
    link.send(T_HELLO_ACK, &ack.encode());
    if telemetry {
        link.send(T_STREAM_TARGETS, &hello::stream_targets(REASON_INIT, ctrl.fps(), ctrl.kbps(), ctrl.revision()));
    }
    link.hello_sent.store(true, Relaxed);
    session.started.store(true, Relaxed);
    let status = Status {
        peer: ip.to_string(),
        size: info.size,
        fps: ctrl.fps(),
        kbps: ctrl.kbps(),
        hevc: info.hevc,
        display: display_name.clone(),
        audio: granted & F_AUDIO != 0,
    };
    log(format!(
        "session started for {ip}: {display_name} {}x{}@{} {} kbps (cap {fps} fps, {kbps} kbps) {} via {} on {} audio={} clipboard={} file_clip={} bidir={} cursor_in_video={cursor_in_video} telemetry={telemetry}",
        info.size.0,
        info.size.1,
        ctrl.fps(),
        ctrl.kbps(),
        codec_name(&info),
        info.encoder,
        info.adapter,
        granted & F_AUDIO != 0,
        granted & F_CLIPBOARD != 0,
        granted & F_FILE_CLIP != 0,
        granted & F_FILE_CLIP_BIDIR != 0,
    ));
    if !is_aux {
        server.status(Some(status.clone()));
    }
    if let Some(t) = &server.tlog {
        t.event(
            "session_start",
            json!({
                "peer": ip.to_string(),
                "aux": is_aux,
                "display": display_name,
                "width": info.size.0,
                "height": info.size.1,
                "codec": codec_id(&info),
                "chroma_444": info.chroma_444,
                "negotiated_fps": fps,
                "negotiated_kbps": kbps,
                "target_fps": ctrl.fps(),
                "target_kbps": ctrl.kbps(),
                "telemetry_enabled": telemetry,
                "host_os": host.os(),
            }),
        );
    }

    // Messages the adapters send (pointer shapes, clipboard) only after HelloAck is on the wire.
    if !is_aux {
        let srv_weak = Arc::downgrade(&server);
        let on_before_dark: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(srv) = srv_weak.upgrade() {
                srv.stop_all_aux("primary entered app-handoff", BYE_CLOSED_ON_HOST);
            }
        });
        let input_ref = session.input.lock().unwrap().clone();
        let _ = session.privacy.set(PrivacyCtl::new_full(
            platform.privacy(),
            platform.app_handoff(),
            input_ref,
            Some(on_before_dark),
            &link,
        ));
    }
    if !cursor_in_video {
        if let Some(c) = platform.start_cursor() {
            c.set_scale(geometry.cursor_scale());
            *session.cursor.lock().unwrap() = Some(c);
        }
    }
    if !is_aux && granted & F_AUDIO != 0 {
        *session.audio.lock().unwrap() = platform.start_audio(out);
    }
    if !is_aux && granted & F_CLIPBOARD != 0 {
        *session.clipboard.lock().unwrap() = platform.start_clipboard(granted & F_FILE_CLIP != 0);
    }
    let (tx, rx) = channel();
    *link.ctl.lock().unwrap() = Some(tx);
    {
        let control = Control {
            session: session.clone(),
            video,
            adapt: Adaptation::new(ctrl, pace, telemetry),
            fec: FecController::new(wan_mode),
            geometry,
            hidden: false,
            resize_due: false,
            telemetry,
            status,
            ticks: 0,
            five: FiveSec::default(),
            tlog: server.tlog.clone(),
        };
        server.udp.set_pace_mbps(control.adapt.pace.mbps() as u64);
        let _ = std::thread::Builder::new().name("host-control".into()).spawn(move || control.run(rx));
    }
    // Stopped while starting (replaced): don't leave the adapters running.
    if session.stopped.load(Relaxed) {
        session.stop_late();
    }

    while let Ok((ty, body)) = read_msg(&mut rd) {
        session.dispatch(ty, &body);
    }
    let why = link.fail.lock().unwrap().take().unwrap_or_else(|| "connection closed".into());
    end(&session, &why);
}

/// The 5 s log line's sums.
#[derive(Default)]
struct FiveSec {
    /// Screen changes, when the platform counts them.
    desktop: Option<u64>,
    cap: u64,
    enc: u64,
    enc_sum_us: u64,
    enc_max_us: u64,
    dropped: u64,
    keys: u64,
    bytes: u64,
    retx: u64,
    errors: u64,
    c2t_sum_us: u64,
    c2t_n: u64,
    e2e_p95: u32,
    dec_p95: u32,
    pres_p95: u32,
    client: bool,
}

/// The session's control loop: owns the adaptation and the stream geometry.
struct Control {
    session: Arc<Session>,
    video: Arc<dyn Video>,
    adapt: Adaptation,
    fec: FecController,
    geometry: Geometry,
    hidden: bool,
    resize_due: bool,
    telemetry: bool,
    status: Status,
    ticks: u64,
    five: FiveSec,
    tlog: Option<Arc<TelemetryLog>>,
}

impl Control {
    fn run(mut self, rx: Receiver<Cmd>) {
        let mut next = Instant::now() + TICK;
        loop {
            match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Cmd::Viewport(w, h)) => {
                    self.geometry.viewport = Some((w, h));
                    self.resize_due = true;
                    self.try_resize("window");
                }
                Ok(Cmd::Visible(v)) => self.set_hidden(!v),
                Ok(Cmd::Switched(info)) => {
                    // The size the stream has now, not the one it opened at: a resize this thread
                    // asked for before it heard of the switch (sized for the old display) may
                    // have been done on the new one since.
                    let size = self.video.info().size;
                    self.geometry = Geometry::new(info.native, info.base, size, self.geometry.viewport);
                    self.adapt.full_resolution();
                    self.cursor_scale();
                    self.resize_due = true;
                    if self.status.size != size {
                        self.status.size = size;
                        self.publish();
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.tick();
                    next += TICK;
                    if next < Instant::now() {
                        next = Instant::now() + TICK;
                    }
                }
            }
            if self.session.stopped.load(Relaxed) {
                return;
            }
        }
    }

    fn link(&self) -> &SessionLink {
        &self.session.link
    }

    /// The frame rate and bitrate aimed for, at the session's full size.
    fn targets(&self) -> (u32, u32) {
        let c = &self.adapt.ctrl;
        (c.fps(), c.kbps())
    }

    /// What the encoder gets: for the stream's size, and for a minimized viewer.
    fn rate_now(&self) -> (u32, u32) {
        let (fps, kbps) = self.targets();
        let kbps = effective_kbps(kbps, self.geometry.base, self.geometry.cur);
        if self.hidden {
            (fps, hidden_kbps(kbps, fps))
        } else {
            (fps, kbps)
        }
    }

    /// Puts changed targets into effect and tells the viewer.
    fn retarget(&mut self, reason: Option<u8>) {
        let (fps, kbps) = self.targets();
        if (fps, kbps) == (self.status.fps, self.status.kbps) {
            return;
        }
        if !self.hidden {
            let (fps, kbps) = self.rate_now();
            self.video.set_rate(fps, kbps);
        }
        if self.telemetry {
            let reason = reason.unwrap_or(REASON_PROBE);
            self.session.link.send(T_STREAM_TARGETS, &hello::stream_targets(reason, fps, kbps, self.adapt.ctrl.revision()));
        }
        self.status.fps = fps;
        self.status.kbps = kbps;
        self.publish();
    }

    /// Apply the background bitrate when the viewer is minimized.
    fn set_hidden(&mut self, h: bool) {
        if h == self.hidden {
            return;
        }
        self.hidden = h;
        let (fps, kbps) = self.rate_now();
        self.video.set_rate(fps, kbps);
        log(format!("viewer {}: {fps} fps / {kbps} kbps", if h { "minimized" } else { "restored" }));
    }

    fn cursor_scale(&self) {
        let s = self.geometry.cursor_scale();
        self.link().cursor_scale.store(s.to_bits(), Relaxed);
        if let Some(c) = self.session.cursor.lock().unwrap().as_ref() {
            c.set_scale(s);
        }
    }

    fn try_resize(&mut self, why: &str) {
        if !self.resize_due {
            return;
        }
        let now = now_us();
        let size = match self.geometry.wanted(now) {
            Ok(Some(s)) => s,
            Ok(None) => {
                self.resize_due = false;
                return;
            }
            Err(()) => return, // too soon: the next tick tries again
        };
        self.resize_due = false;
        let old = self.geometry.cur;
        self.geometry.cur = size;
        let (fps, kbps) = self.rate_now();
        let link = Arc::downgrade(&self.session.link);
        let was_444 = self.video.info().chroma_444;
        let announce = Box::new(move |first: u32, c444: bool| {
            if let Some(l) = link.upgrade() {
                l.announce_size(size, first);
                // The encoder can't do 4:4:4 at every size: the stream is 4:2:0 from here on.
                if c444 != was_444 {
                    log(format!("4:4:4 {} at {}x{}", if c444 { "back" } else { "not available" }, size.0, size.1));
                    l.chroma(c444);
                }
            }
        });
        match self.video.resize(size, fps, kbps, announce) {
            Ok(()) => {
                self.geometry.resized(size, now_us());
                self.cursor_scale();
                log(format!(
                    "stream {}x{} -> {}x{} ({why}; window {:?}, congestion step {})",
                    old.0, old.1, size.0, size.1, self.geometry.viewport, self.geometry.congest
                ));
                if size != old {
                    self.status.size = size;
                    self.publish();
                }
                if let Some(t) = &self.tlog {
                    let (vw, vh) = self.geometry.viewport.unwrap_or((0, 0));
                    t.event(
                        "stream_resize",
                        json!({ "reason": why, "width": size.0, "height": size.1, "viewport_w": vw, "viewport_h": vh, "congest_level": self.geometry.congest }),
                    );
                }
            }
            Err(e) => {
                self.geometry.cur = old;
                log(format!("resize to {}x{} failed: {e:#}", size.0, size.1));
                let host = self.session.host.clone();
                self.link().fail(format!("encoder restart failed: {e:#}"), host.explain(&e, "推流中途"));
            }
        }
    }

    /// One 500 ms interval for the telemetry log: the host's stages and, if the viewer reported,
    /// its latest report and the counters since the last interval.
    fn interval_json(&self, v: &VideoStats, u: &crate::udp::IntervalStats, deltas: &[TelemetryDelta]) -> serde_json::Value {
        let (fps, kbps) = self.targets();
        let mut o = json!({
            "target_fps": fps,
            "target_kbps": kbps,
            "width": self.geometry.cur.0,
            "height": self.geometry.cur.1,
            "hidden": self.hidden,
            "congest_level": self.geometry.congest,
            "host": {
                "cap_fps": v.captured as f64 * 2.0,
                "cap_delay_avg_us": v.capture_delay.avg_us,
                "cap_delay_p95_us": v.capture_delay.p95_us,
                "enc_fps": v.encoded as f64 * 2.0,
                "enc_queue_avg_us": v.enc_queue.avg_us,
                "enc_queue_p95_us": v.enc_queue.p95_us,
                "encode_avg_us": v.encode.avg_us,
                "encode_count": v.encode.count,
                "encode_p50_us": v.encode.p50_us,
                "encode_p99_us": v.encode.p99_us,
                "encode_max_us": v.encode.max_us,
                "encode_p95_us": v.encode.p95_us,
                "enc_superseded": v.superseded,
                "enc_dropped": v.dropped,
                "keyframes": v.keyframes,
                "send_queue_avg_us": u.send_queue.avg_us,
                "send_queue_p95_us": u.send_queue.p95_us,
                "tx_pace_avg_us": u.tx_pace.avg_us,
                "tx_pace_p95_us": u.tx_pace.p95_us,
                "cap_to_tx_avg_us": u.cap_to_tx.avg_us,
                "cap_to_tx_p95_us": u.cap_to_tx.p95_us,
                "send_kbps": u.bytes as f64 * 8.0 * 2.0 / 1000.0,
                "retransmits": u.retransmits,
                "send_errors": u.send_errors,
                "pace_mbps": self.adapt.pace.mbps(),
            },
        });
        if let Some(last) = deltas.last() {
            let r = &last.raw;
            let sum = |f: fn(&TelemetryDelta) -> u32| deltas.iter().map(f).fold(0u32, u32::wrapping_add);
            let (expected, missing) = (sum(|d| d.pkts_expected), sum(|d| d.pkts_missing_orig));
            let clock_valid = r.flags & TELEM_F_CLOCK_VALID != 0;
            o["client"] = json!({
                "seq": r.seq,
                "last_frame_id": r.last_frame_id,
                "interval_ms": r.interval_ms,
                "clock_valid": clock_valid,
                "vsync": r.flags & TELEM_F_VSYNC != 0,
                "tearing": r.flags & TELEM_F_TEARING != 0,
                "direct_rx_kbps": r.direct_rx_kbps,
                "rtt_min_us": r.rtt_min_us,
                "rtt_p95_us": r.rtt_p95_us,
                "cap_to_rx_avg_us": r.cap_to_rx_avg_us,
                "cap_to_rx_p95_us": r.cap_to_rx_p95_us,
                "net_transit_est_avg_us": if clock_valid && r.cap_to_rx_avg_us > 0 {
                    (r.cap_to_rx_avg_us as i64 - u.cap_to_tx.avg_us as i64).max(0)
                } else {
                    0
                },
                "reasm_avg_us": r.reasm_avg_us,
                "reasm_p95_us": r.reasm_p95_us,
                "queue_avg_us": r.queue_avg_us,
                "queue_p95_us": r.queue_p95_us,
                "decode_avg_us": r.decode_avg_us,
                "decode_p95_us": r.decode_p95_us,
                "present_avg_us": r.present_avg_us,
                "present_p95_us": r.present_p95_us,
                "e2e_avg_us": r.e2e_avg_us,
                "e2e_p95_us": r.e2e_p95_us,
                "d_frames_rx": sum(|d| d.frames_rx),
                "d_frames_rendered": sum(|d| d.frames_rendered),
                "d_drops_net": sum(|d| d.drops_net),
                "d_drops_decode": sum(|d| d.drops_decode),
                "d_nacks_sent": sum(|d| d.nacks_sent),
                "d_keyframe_reqs": sum(|d| d.keyframe_reqs),
                "d_pkts_expected": expected,
                "d_pkts_missing_orig": missing,
                "d_pkts_expected_big": sum(|d| d.pkts_expected_big),
                "d_pkts_missing_big": sum(|d| d.pkts_missing_big),
                "loss_pct": if expected > 0 { missing as f64 * 100.0 / expected as f64 } else { 0.0 },
                "mft_queued_max": deltas.iter().map(|d| d.raw.mft_queued_max).max().unwrap_or(0),
                "decode_queue_max": deltas.iter().map(|d| d.raw.decode_queue_max).max().unwrap_or(0),
            });
        }
        o
    }

    fn publish(&self) {
        if let Some(s) = self.session.server.upgrade() {
            if s.is_current(&self.session) {
                s.status(Some(self.status.clone()));
            }
        }
    }

    fn tick(&mut self) {
        let s = self.session.clone();
        let token = s.link.token;
        if let Some(silent) = s.udp.client_silence_us(token).filter(|t| *t > CLIENT_SILENCE_LIMIT_US) {
            let secs = silent / 1_000_000;
            s.link.fail(format!("nothing from the client for {secs} s"), reason::client_silent(s.host.who(), secs));
            return;
        }
        let v = self.video.take_stats();
        let u = s.udp.take_interval();
        let (deltas, last_rx) = s.inbox.lock().unwrap().take();
        let now = now_us();
        let mut reason = None;
        let host = HostInterval {
            cap_frames: v.captured,
            enc_frames: v.encoded,
            enc_superseded: v.superseded,
            enc_queue: v.enc_queue,
            encode: v.encode,
            send_queue: u.send_queue,
            send_errors: u.send_errors as u32,
            regions: region_updates_active(v.encoded, v.whole),
        };
        for act in self.adapt.tick(&host, &deltas, last_rx, self.hidden, now) {
            match act {
                Action::Pace { old, new } => {
                    s.udp.set_pace_mbps(new as u64);
                    log(format!("pace {old} -> {new} Mbit/s"));
                    if let Some(t) = &self.tlog {
                        let sum = |f: fn(&TelemetryDelta) -> u32| deltas.iter().map(f).sum::<u32>();
                        t.event(
                            "pace_change",
                            json!({
                                "old_mbps": old, "new_mbps": new,
                                "pkts_expected": sum(|d| d.pkts_expected), "pkts_missing": sum(|d| d.pkts_missing_orig),
                                "pkts_expected_big": sum(|d| d.pkts_expected_big), "pkts_missing_big": sum(|d| d.pkts_missing_big),
                                "drops_net": sum(|d| d.drops_net),
                            }),
                        );
                    }
                }
                Action::Rate(c) => {
                    reason = Some(c.reason);
                    log(format!(
                        "adapt [{}] rev={}: {} fps / {} kbps -> {} fps / {} kbps (net cap {} kbps)",
                        reason_name(c.reason),
                        c.revision,
                        c.old_fps,
                        c.old_kbps,
                        c.new_fps,
                        c.new_kbps,
                        c.net_cap_kbps
                    ));
                    if let Some(t) = &self.tlog {
                        t.event("rate_change", telemetry_log::rate_change(&c));
                    }
                }
                Action::Congest { level, reason } => {
                    self.geometry.congest = level;
                    self.resize_due = true;
                    self.try_resize(reason);
                }
            }
        }
        if s.ext_flags & CAP_P2P_FRAME_STREAMS == 0 && (s.ext_flags & (CAP_FEC | CAP_FEC_RS) != 0) {
            let mut g = self.fec.group_size();
            for d in &deltas {
                g = self.fec.on_delta(d);
            }
            s.udp.set_fec_group(token, g);
        }
        self.retarget(reason);
        self.try_resize("window");
        if let Some(t) = &self.tlog {
            t.event("interval", self.interval_json(&v, &u, &deltas));
        }

        let f = &mut self.five;
        if let Some(n) = v.desktop {
            *f.desktop.get_or_insert(0) += n as u64;
        }
        f.cap += v.captured as u64;
        f.enc += v.encoded as u64;
        f.enc_sum_us += v.encode.sum_us;
        f.enc_max_us = f.enc_max_us.max(v.encode.max_us);
        f.dropped += (v.dropped + v.superseded) as u64;
        f.keys += v.keyframes as u64;
        f.bytes += u.bytes;
        f.retx += u.retransmits;
        f.errors += u.send_errors;
        f.c2t_sum_us += u.cap_to_tx.sum_us;
        f.c2t_n += u.cap_to_tx.count;
        if let Some(d) = deltas.last() {
            f.client = true;
            f.e2e_p95 = f.e2e_p95.max(d.raw.e2e_p95_us);
            f.dec_p95 = f.dec_p95.max(d.raw.decode_p95_us);
            f.pres_p95 = f.pres_p95.max(d.raw.present_p95_us);
        }
        self.ticks += 1;
        if self.ticks % 10 == 0 {
            let f = std::mem::take(&mut self.five);
            let (fps, kbps) = self.targets();
            let mut line = format!(
                "{}x{} target {} fps / {} kbps | {}capture {:.0} fps | encode {:.0} fps avg {:.1} max {:.1} ms (drop {}, key {}) | capture→send {:.1} ms | send {:.1} Mbit/s, retx {}, err {} | pace {} Mbit/s",
                self.geometry.cur.0,
                self.geometry.cur.1,
                fps,
                kbps,
                f.desktop.map(|n| format!("desktop {:.0}/s, ", n as f64 / 5.0)).unwrap_or_default(),
                f.cap as f64 / 5.0,
                f.enc as f64 / 5.0,
                f.enc_sum_us as f64 / f.enc.max(1) as f64 / 1000.0,
                f.enc_max_us as f64 / 1000.0,
                f.dropped,
                f.keys,
                f.c2t_sum_us as f64 / f.c2t_n.max(1) as f64 / 1000.0,
                f.bytes as f64 * 8.0 / 5.0 / 1e6,
                f.retx,
                f.errors,
                self.adapt.pace.mbps(),
            );
            if f.client {
                line += &format!(
                    " | viewer p95 e2e {:.1} decode {:.1} present {:.1} ms",
                    f.e2e_p95 as f64 / 1000.0,
                    f.dec_p95 as f64 / 1000.0,
                    f.pres_p95 as f64 / 1000.0
                );
            }
            log(line);
        }
    }
}

pub fn reason_name(r: u8) -> &'static str {
    match r {
        REASON_INIT => "init",
        REASON_ENCODE => "encode",
        REASON_DECODE => "decode",
        REASON_NETWORK => "network",
        REASON_PROBE => "probe",
        REASON_ROLLBACK => "rollback",
        _ => "unknown",
    }
}

/// The viewer's file connection (FILE_HELLO with the current session's token, from its address).
fn files_connect(server: &Server, stream: TcpStream, ip: Ipv4Addr, body: &[u8]) {
    let token = FileLink::hello_token(body);
    let (Some(files), Some(s)) = (
        server.host.files(),
        server.current().filter(|s| {
            Some(s.link.token) == token && s.ip == ip && s.started.load(Relaxed) && !s.stopped.load(Relaxed)
        }),
    ) else {
        log(format!("file connection from {ip} refused: no such session"));
        return FileLink::reject(stream);
    };
    let weak = Arc::downgrade(&s);
    let reveal = files.clone();
    let ev: EventFn = Arc::new(move |e: FileEvent| {
        if let Some(line) = e.log_line() {
            log(line);
        }
        match e {
            FileEvent::Done { dir: Dir::Recv, purpose: Purpose::Save, items, .. } => {
                if let Some(p) = items.first() {
                    reveal.reveal(p);
                }
            }
            // Files the viewer pasted: onto the clipboard, then the paste shortcut.
            FileEvent::Paste(items) => {
                let Some(s) = weak.upgrade() else { return };
                let (cb, inj) = (s.clipboard.lock().unwrap().clone(), s.input.lock().unwrap().clone());
                match cb {
                    Some(cb) => cb.paste_files(
                        items,
                        Box::new(move || {
                            if let Some(i) = inj {
                                i.paste()
                            }
                        }),
                    ),
                    None => log("paste: clipboard sync is off"),
                }
            }
            _ => {}
        }
    });
    let dest_files = files.clone();
    let dest: uulan_core::files::DestFn = Arc::new(move |p| match p {
        Purpose::Save => dest_files.save_dir(),
        _ => dest_files.stage_dir(),
    });
    match FileLink::accept(stream, dest, ev) {
        Ok(link) => {
            log(format!("file connection from {ip}"));
            link.set_shelf(s.shelf.clone());
            link.set_browse(files.browse());
            link.set_mgmt(s.ext_flags & CAP_FILE_MGMT != 0);
            if let Some(old) = s.files.lock().unwrap().replace(link) {
                old.close();
            }
            s.files_cv.notify_all();
            if s.stopped.load(Relaxed) {
                if let Some(l) = s.files.lock().unwrap().take() {
                    l.close();
                }
            }
        }
        Err(e) => log(format!("file connection from {ip}: {e:#}")),
    }
}

/// The platform's input, watched on the way for drags and scrolls ([`Motion`]).
struct Watched {
    input: Arc<dyn Input>,
    motion: Arc<Motion>,
}

impl Input for Watched {
    fn key(&self, scancode: u16, down: bool, repeat: bool) {
        self.input.key(scancode, down, repeat);
    }

    fn button(&self, button: u8, down: bool, x: u16, y: u16, at_current: bool) {
        self.motion.button(button, down, (!at_current).then_some((x, y)), now_us());
        self.input.button(button, down, x, y, at_current);
    }

    fn scroll(&self, dx: i16, dy: i16, precise: bool) {
        self.motion.scrolled(dx, dy, now_us());
        self.input.scroll(dx, dy, precise);
    }

    fn mouse_move(&self, x: u16, y: u16) {
        self.motion.moved(x, y, now_us());
        self.input.mouse_move(x, y);
    }

    fn mouse_rel(&self, dx: i16, dy: i16) {
        self.motion.moved_by(dx, dy, now_us());
        self.input.mouse_rel(dx, dy);
    }

    fn release_all(&self) {
        self.motion.released();
        self.input.release_all();
    }

    fn paste(&self) {
        self.input.paste();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_clock_drops_stale_burst_and_reanchors_after_route_slowdown() {
        let mut c = InputClock::default();
        assert_eq!(c.check(1_000_000, 1_010_000), Ok(()));
        assert_eq!(c.check(1_100_000, 1_120_000), Ok(()));
        // Input delayed 2.5 s behind baseline: dropped, first drop requests release_all.
        assert_eq!(c.check(1_200_000, 3_750_000), Err(true));
        // Second stale event in the same burst does not re-trigger release_all.
        assert_eq!(c.check(1_250_000, 3_800_000), Err(false));
        // Fresh input resumes cleanly.
        assert_eq!(c.check(3_900_000, 3_915_000), Ok(()));
        // Sustained 5 s route slowdown re-anchors baseline instead of dropping forever.
        assert_eq!(c.check(4_000_000, 6_500_000), Err(true));
        assert_eq!(c.check(9_100_000, 11_600_000), Ok(()));
    }

    #[test]
    fn keyframe_gate_requires_two_confirmations_spaced_by_50ms() {
        let mut g = KeyframeGate::default();
        assert!(!g.confirm(10, 1_000_000));
        // Duplicate within 50 ms does not trigger.
        assert!(!g.confirm(10, 1_020_000));
        // Second confirmation >= 50 ms later triggers and resets.
        assert!(g.confirm(10, 1_060_000));
        assert!(!g.confirm(10, 1_120_000));
        // Different decoded id starts a fresh gate.
        assert!(!g.confirm(11, 1_200_000));
        assert!(g.confirm(11, 1_260_000));
    }
}
