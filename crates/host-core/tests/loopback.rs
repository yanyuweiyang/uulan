//! The engine with fake adapters, against the real viewer (uulan_core::net) over loopback: what
//! any platform gets by implementing the adapters.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uulan_core::net::{self, Event, Params};
use uulan_core::proto::*;
use uulan_host_core::stream::{base_size, window_size};
use uulan_host_core::*;

const NATIVE: (u32, u32) = (2560, 1440);

#[derive(Default)]
struct Seen {
    keys: Vec<(u16, bool)>,
    moves: Vec<(u16, u16)>,
    scrolls: Vec<(i16, i16, bool)>,
    rates: Vec<(u32, u32)>,
    resizes: Vec<(u32, u32)>,
    privacy: Vec<&'static str>,
    texts: Vec<String>,
    stopped: bool,
}

#[derive(Default)]
struct FakeHost {
    seen: Arc<Mutex<Seen>>,
    /// More than the ones below.
    caps: u32,
}

impl Host for FakeHost {
    fn os(&self) -> u8 {
        OS_MAC
    }
    fn caps(&self) -> u32 {
        self.caps | CAP_PRIVACY_COVER | CAP_SMALL_PACKETS | CAP_STREAM_RESIZE
    }
    fn name(&self) -> String {
        "fake".into()
    }
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo { id: 1, width: NATIVE.0 as u16, height: NATIVE.1 as u16, main: true, name: "Fake".into() }]
    }
    fn open(&self, _req: &DisplayRequest, link: Arc<SessionLink>) -> Result<Box<dyn HostSession>, Refusal> {
        Ok(Box::new(FakeSession { seen: self.seen.clone(), link }))
    }
}

struct FakeSession {
    seen: Arc<Mutex<Seen>>,
    link: Arc<SessionLink>,
}

impl HostSession for FakeSession {
    fn displays(&self) -> Vec<DisplayInfo> {
        FakeHost::default().displays()
    }
    fn display(&self) -> (u32, String) {
        (1, "Fake".into())
    }
    fn start_video(&self, spec: VideoSpec, out: FrameOut) -> anyhow::Result<Arc<dyn Video>> {
        let base = base_size(NATIVE, spec.req, spec.hevc, false);
        let size = window_size(NATIVE, base, spec.viewport, 0);
        let (fps, _) = (spec.rates)(base, size);
        let v = Arc::new(FakeVideo {
            info: Mutex::new(VideoInfo {
                native: NATIVE,
                base,
                size,
                hevc: spec.hevc,
                riv: spec.riv,
                chroma_444: spec.chroma_444,
                regions: spec.regions != 0,
                encoder: "fake".into(),
                ..Default::default()
            }),
            fps: AtomicU32::new(fps),
            next_id: AtomicU32::new(1),
            key: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            encoded: AtomicU32::new(0),
            seen: self.seen.clone(),
        });
        let (v2, link) = (v.clone(), self.link.clone());
        std::thread::spawn(move || {
            while !v2.stop.load(Relaxed) && !link.stopped() {
                let id = v2.next_id.fetch_add(1, Relaxed);
                let key = v2.key.swap(false, Relaxed) || id == 1;
                // A frame whose bytes say which frame it is (and big enough to span packets).
                let mut data = vec![(id % 251) as u8; 3000 + (id as usize % 7) * 1000];
                data[..4].copy_from_slice(&id.to_le_bytes());
                let t = net::now_us();
                out.send_frame(data, key, t, t, id);
                if spec.audio {
                    let pcm = std::array::from_fn::<_, { uulan_core::audio_codec::SAMPLES }, _>(
                        |i| (((i / 2) as f32 * 0.1).sin() * 12000.0) as i16,
                    );
                    out.send_audio(&pcm, 2, 48_000, t);
                }
                v2.encoded.fetch_add(1, Relaxed);
                std::thread::sleep(Duration::from_millis(1000 / v2.fps.load(Relaxed).max(1) as u64));
            }
        });
        Ok(v)
    }
    fn input(&self) -> Option<Arc<dyn Input>> {
        Some(Arc::new(FakeInput(self.seen.clone())))
    }
    fn start_clipboard(&self, _files: bool) -> Option<Arc<dyn Clipboard>> {
        Some(Arc::new(FakeClipboard(self.seen.clone())))
    }
    fn privacy(&self) -> Option<Box<dyn Privacy>> {
        Some(Box::new(FakePrivacy(self.seen.clone())))
    }
    fn stop(&self) {
        self.seen.lock().unwrap().stopped = true;
    }
}

struct FakeVideo {
    info: Mutex<VideoInfo>,
    fps: AtomicU32,
    next_id: AtomicU32,
    key: AtomicBool,
    stop: AtomicBool,
    encoded: AtomicU32,
    seen: Arc<Mutex<Seen>>,
}

impl Video for FakeVideo {
    fn info(&self) -> VideoInfo {
        self.info.lock().unwrap().clone()
    }
    fn set_rate(&self, fps: u32, kbps: u32) {
        self.fps.store(fps, Relaxed);
        self.seen.lock().unwrap().rates.push((fps, kbps));
    }
    fn resize(&self, size: (u32, u32), fps: u32, _kbps: u32, announce: Box<dyn FnOnce(u32, bool) + Send>) -> anyhow::Result<()> {
        self.info.lock().unwrap().size = size;
        self.fps.store(fps, Relaxed);
        announce(self.next_id.load(Relaxed), false);
        self.key.store(true, Relaxed);
        self.seen.lock().unwrap().resizes.push(size);
        Ok(())
    }
    fn request_keyframe(&self) {
        self.key.store(true, Relaxed);
    }
    fn take_stats(&self) -> VideoStats {
        let n = self.encoded.swap(0, Relaxed);
        VideoStats { captured: n, encoded: n, ..Default::default() }
    }
    fn stop(&self) {
        self.stop.store(true, Relaxed);
    }
}

struct FakeInput(Arc<Mutex<Seen>>);

impl Input for FakeInput {
    fn key(&self, sc: u16, down: bool, _repeat: bool) {
        self.0.lock().unwrap().keys.push((sc, down));
    }
    fn button(&self, _: u8, _: bool, _: u16, _: u16, _: bool) {}
    fn scroll(&self, dx: i16, dy: i16, precise: bool) {
        self.0.lock().unwrap().scrolls.push((dx, dy, precise));
    }
    fn mouse_move(&self, x: u16, y: u16) {
        self.0.lock().unwrap().moves.push((x, y));
    }
    fn mouse_rel(&self, _: i16, _: i16) {}
    fn release_all(&self) {}
}

struct FakeClipboard(Arc<Mutex<Seen>>);

impl Clipboard for FakeClipboard {
    fn apply_text(&self, text: String) {
        self.0.lock().unwrap().texts.push(text);
    }
    fn offer_files(&self, _: uulan_core::files::ClipFiles, _: LinkSource) {}
    fn withdraw_files(&self) {}
    fn begin_image(&self) -> u64 {
        0
    }
    fn apply_image(&self, _: u64, _: Vec<u8>) {}
    fn paste_files(&self, _: Vec<std::path::PathBuf>, _: Box<dyn FnOnce() + Send>) {}
    fn stop(&self) {}
}

struct FakePrivacy(Arc<Mutex<Seen>>);

impl Privacy for FakePrivacy {
    fn cover(&mut self, _: Option<Vec<u8>>, _: Box<dyn Fn() + Send + Sync>) -> anyhow::Result<String> {
        self.0.lock().unwrap().privacy.push("cover");
        Ok("fake".into())
    }
    fn uncover(&mut self) {
        self.0.lock().unwrap().privacy.push("uncover");
    }
    fn set_image(&mut self, _: Option<Vec<u8>>) {}
    fn displays_off(&mut self, _: Option<(u16, u16, u16)>, _: bool) -> anyhow::Result<uulan_host_core::ActiveDisplay> {
        anyhow::bail!("not here")
    }
    fn displays_on(&mut self, _: bool) -> uulan_host_core::DisplayRestore {
        uulan_host_core::DisplayRestore::Restored(uulan_host_core::ActiveDisplay::default())
    }
}

fn params(password: &str) -> Params {
    Params {
        wan: false,
        width: 0,
        height: 0,
        fps: 60,
        bitrate_kbps: 50_000,
        hevc: true,
        riv: false,
        chroma_444: false,
        cursor_in_video: true,
        audio: false,
        clipboard: true,
        display_id: 0,
        password: password.into(),
        swap_ctrl_cmd: false,
        viewport: None,
        screen: None,
        regions: false,
        parent_token: None,
    }
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn viewer_and_engine_over_loopback() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let host = Arc::new(FakeHost { seen: seen.clone(), caps: 0 });
    let tlog = std::env::temp_dir().join(format!("uulan-loopback-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&tlog);
    let opts = Options { port: 0, password: "pw".into(), discovery: false, telemetry_log: Some(tlog.clone()), ..Default::default() };
    let server = Server::start(host, opts).unwrap();
    let statuses = Arc::new(Mutex::new(Vec::new()));
    {
        let st = statuses.clone();
        server.set_on_status(move |s| st.lock().unwrap().push(s));
    }

    // Wrong password: refused with status 1.
    let err = net::connect("127.0.0.1", server.port(), &params("nope")).err().unwrap();
    assert!(!format!("{err:#}").is_empty());

    let client = net::connect("127.0.0.1", server.port(), &params("pw")).unwrap();
    assert_eq!((client.info.width, client.info.height), NATIVE);
    assert_eq!(client.info.host_os, OS_MAC);
    assert_eq!(client.info.caps, CAP_PRIVACY_COVER | CAP_SMALL_PACKETS | CAP_STREAM_RESIZE);
    assert!(client.info.telemetry && client.info.clipboard);
    client.signal_video_ready();

    // Frames arrive whole and in order.
    let mut got = Vec::new();
    let t = Instant::now();
    while got.len() < 20 && t.elapsed() < Duration::from_secs(5) {
        if let Ok(f) = client.frames.recv_timeout(Duration::from_millis(200)) {
            assert_eq!(u32::from_le_bytes(f.data[..4].try_into().unwrap()), f.id);
            assert_eq!(f.data.len(), 3000 + (f.id as usize % 7) * 1000);
            got.push(f.id);
        }
    }
    assert!(got.len() >= 20, "frames: {got:?}");
    assert!(got.windows(2).all(|w| w[0] < w[1]));

    // Input: keys over TCP, pointer over UDP.
    client.input.key(0x1E, true);
    client.input.key(0x1E, false);
    client.input.mouse_move(100, 200);
    client.input.clipboard("hello from the viewer");
    // A wheel notch, then trackpad pixels: the host is told which is which.
    client.input.scroll(0, 120, false);
    client.input.scroll(-3, 7, true);
    wait_for("input", || {
        let s = seen.lock().unwrap();
        s.keys.len() >= 2 && !s.moves.is_empty() && !s.texts.is_empty() && s.scrolls.len() >= 2
    });
    assert_eq!(seen.lock().unwrap().keys[..2], [(0x1E, true), (0x1E, false)]);
    assert_eq!(seen.lock().unwrap().scrolls[..2], [(0, 120, false), (-3, 7, true)]);
    assert_eq!(seen.lock().unwrap().texts[0], "hello from the viewer");

    // The window shrinks: the stream follows, announced before its first frame.
    client.input.viewport(1280, 800);
    wait_for("resize", || !seen.lock().unwrap().resizes.is_empty());
    assert_eq!(seen.lock().unwrap().resizes[0], (1280, 720));
    wait_for("stream size", || client.stats.pending_size.load(Relaxed) >> 32 == (1280u64 << 16 | 720));

    // Minimizing applies the background bitrate at the negotiated frame rate.
    let before = seen.lock().unwrap().rates.len();
    client.input.set_visible(false);
    wait_for("hidden rate", || seen.lock().unwrap().rates.len() > before);

    assert_eq!(seen.lock().unwrap().rates.last().unwrap().0, 60);

    // Privacy screen: cover up, then down.
    client.input.privacy(PRIVACY_MODE_COVER, None);
    let mut states = Vec::new();
    let t = Instant::now();
    while states.len() < 1 && t.elapsed() < Duration::from_secs(5) {
        if let Ok(Event::Privacy(p)) = client.events.recv_timeout(Duration::from_millis(100)) {
            states.push(p);
        }
    }
    assert_eq!(states, [PRIVACY_ON]);
    client.input.privacy(PRIVACY_MODE_DISPLAYS_OFF, None);
    client.input.privacy(PRIVACY_MODE_OFF, None);
    wait_for("cover down", || seen.lock().unwrap().privacy.contains(&"uncover"));

    // A status for the host's UI.
    let st = statuses.lock().unwrap().iter().flatten().next().cloned().unwrap();
    assert_eq!((st.peer.as_str(), st.display.as_str()), ("127.0.0.1", "Fake"));

    // At least one control tick (500 ms) for the telemetry log.
    std::thread::sleep(Duration::from_millis(600));

    // The host ends it: the viewer is told, the platform lets go.
    server.disconnect();
    let mut bye = None;
    let t = Instant::now();
    while bye.is_none() && t.elapsed() < Duration::from_secs(5) {
        match client.events.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Bye(b)) => bye = Some(b),
            Ok(_) | Err(_) => {}
        }
    }
    assert_eq!(bye, Some(BYE_CLOSED_ON_HOST));
    wait_for("platform stop", || seen.lock().unwrap().stopped);
    wait_for("status cleared", || statuses.lock().unwrap().last() == Some(&None));

    // The telemetry log has the session, its intervals and its end.
    server.flush_telemetry();
    let events: Vec<String> = std::fs::read_to_string(&tlog)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(events.first().map(String::as_str), Some("session_start"));
    assert_eq!(events.last().map(String::as_str), Some("session_end"));
    assert!(events.iter().any(|e| e == "interval"), "{events:?}");
    assert!(events.iter().any(|e| e == "stream_resize"), "{events:?}");
    let _ = std::fs::remove_file(&tlog);
}

#[test]
fn region_updates_and_full_chroma_are_agreed_on_together() {
    for caps in [0, CAP_HEVC_REGIONS] {
        let opts = Options { port: 0, password: "pw".into(), discovery: false, ..Default::default() };
        let server = Server::start(Arc::new(FakeHost { caps, ..Default::default() }), opts).unwrap();
        for (regions, chroma_444) in [(false, true), (true, false), (true, true)] {
            let client = net::connect("127.0.0.1", server.port(), &Params { regions, chroma_444, ..params("pw") }).unwrap();
            let granted = regions && caps != 0;
            let i = &client.info;
            assert_eq!((i.hevc, i.regions, i.dual_atlas, i.chroma_444), (true, granted, granted, chroma_444), "{caps} {regions}");
        }
    }
}

#[test]
fn wan_session_starts_at_wan_rates_and_reassembles_video() {
    let host = Arc::new(FakeHost { caps: CAP_WAN_MODE | CAP_OPUS_AUDIO, ..Default::default() });
    let opts = Options { port: 0, discovery: false, ..Default::default() };
    let server = Server::start(host, opts).unwrap();
    let p = Params { wan: true, audio: true, ..params("") };
    let client = net::connect("127.0.0.1", server.port(), &p).unwrap();
    assert_eq!(client.info.bitrate_kbps, 10_000);
    assert_eq!(server.udp.pace_mbps(), 25);
    client.signal_video_ready();
    let frame = client.frames.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(frame.data.len(), 3000 + (frame.id as usize % 7) * 1000);
    assert!(frame.data[4..].iter().all(|&b| b == (frame.id % 251) as u8));
    wait_for("WAN audio", || client.audio.queued_ms() >= 20);
    let mut pcm = [0; uulan_core::audio_codec::SAMPLES * 4];
    assert!(client.audio.pop(&mut pcm, 0) > 0);
    assert!(pcm.iter().any(|sample| sample.unsigned_abs() > 500));
    server.disconnect();
}

#[test]
fn popout_aux_session_runs_concurrently_and_closes_with_primary() {
    let host = Arc::new(FakeHost { caps: CAP_POPOUT, ..Default::default() });
    let opts = Options { port: 0, password: "pw".into(), discovery: false, ..Default::default() };
    let server = Server::start(host, opts).unwrap();

    // Primary session.
    let primary = net::connect("127.0.0.1", server.port(), &params("pw")).unwrap();
    primary.signal_video_ready();
    let f_primary_1 = primary.frames.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(f_primary_1.id >= 1);

    // Popout with wrong parent token must be refused.
    let bad = Params { parent_token: Some(primary.info.token.wrapping_add(1)), ..params("") };
    assert!(net::connect("127.0.0.1", server.port(), &bad).is_err());

    // Valid popout runs concurrently without replacing primary.
    let aux_p = Params { parent_token: Some(primary.info.token), display_id: 2, ..params("") };
    let popout = net::connect("127.0.0.1", server.port(), &aux_p).unwrap();
    assert_ne!(popout.info.token, primary.info.token);
    popout.signal_video_ready();

    let f_primary_2 = primary.frames.recv_timeout(Duration::from_secs(5)).unwrap();
    let f_popout = popout.frames.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(f_primary_2.id > f_primary_1.id);
    assert!(f_popout.id >= 1);

    // Closing primary cascades shutdown to popout.
    drop(primary);
    let closed = (|| {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if let Ok(Event::Bye(_) | Event::Disconnected(_)) = popout.events.recv_timeout(Duration::from_millis(100)) {
                return true;
            }
        }
        false
    })();
    assert!(closed, "popout session should close when primary ends");
}
