//! The Windows host's adapters for the shared engine (crates/host-core): Desktop Duplication +
//! Media Foundation / NVENC for video, SendInput, the cursor and audio threads, the clipboard
//! window, the privacy overlay and 熄屏 (displays off), virtual displays and keep-awake. No
//! protocol and no policy here: what to do when is written once in host-core.

use super::capture::{Capture, SecureDesktop};
use super::clipboard::{self, Clipboard};
use super::displays::{self, Display};
use super::encoder::{EncStats, Encoded, Encoder, Output};
use super::input::Injector;
use super::{log, reason};
use crate::files::{Browse, ClipFiles};
use crate::net::now_us;
use crate::proto::*;
use anyhow::Result;
use std::any::Any;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uulan_host_core::stats::StageSampler;
use uulan_host_core::stream::{base_size, effective_kbps, window_size};
use uulan_host_core::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_AYUV;

pub struct WinHost {
    pub name: String,
}

impl Host for WinHost {
    fn os(&self) -> u8 {
        OS_WINDOWS
    }

    fn caps(&self) -> u32 {
        let mut c = legacy_caps(OS_WINDOWS)
            | CAP_ALL_DISPLAYS
            | CAP_POWER_CTL
            | CAP_CLIP_RICH
            | CAP_FILE_MGMT
            | CAP_HOST_HUD
            | CAP_FEC
            | CAP_WAN_MODE
            | CAP_OPUS_AUDIO
            | CAP_P2P_FRAME_STREAMS
            | CAP_FEC_RS
            | CAP_POPOUT
            | CAP_APP_HANDOFF;
        #[cfg(target_arch = "x86_64")]
        {
            c |= CAP_RIV;
        }
        c
    }

    fn primary_mac(&self) -> Option<[u8; 6]> {
        crate::discovery::primary_mac()
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        displays::infos(&displays::all())
    }

    fn files(&self) -> Option<Arc<dyn Files>> {
        Some(Arc::new(WinFiles))
    }

    fn explain(&self, e: &anyhow::Error, when: &str) -> String {
        reason::for_viewer(e, when)
    }

    fn open(&self, req: &DisplayRequest, link: Arc<SessionLink>) -> Result<Box<dyn HostSession>, Refusal> {
        let want = super::vdisplay::Spec::new(req.screen, req.req, req.fps);
        if req.aux {
            if req.display_id == ALL_DISPLAYS {
                return Err(Refusal { status: 3, why: "独立副窗不支持「全部屏幕」".into() });
            }
            let all = displays::all();
            let Some(display) = all.iter().find(|d| d.id == req.display_id).cloned() else {
                log(format!("aux session: requested display {} not found", req.display_id));
                return Err(Refusal { status: 3, why: reason::NO_DISPLAY.into() });
            };
            let l = link.clone();
            let inj = Arc::new(Injector::new(display.rect, Box::new(move |app: Option<&str>| l.input_blocked(app))));
            return Ok(Box::new(WinSession {
                link,
                all,
                home: display,
                composite: None,
                want,
                aux: true,
                input: inj,
                hud: Arc::new(Mutex::new(None)),
                video: Mutex::new(None),
                virtual_display: Mutex::new(None),
                awake: Mutex::new(None),
                pointer: Mutex::new(None),
            }));
        }
        // Monitors that idle turned off come back on, and stay on while the session runs
        // (power.rs): one in deep standby may have dropped off the desktop, leaving nothing.
        let awake = super::power::Awake::hold();
        super::power::wake_monitors();
        let mut all = displays::all();
        if all.iter().all(|d| d.virt) {
            match super::power::wait_for_monitor(|| displays::all().iter().any(|d| !d.virt)) {
                Some(t) => {
                    log(format!("a monitor came on {} ms after waking", t.as_millis()));
                    all = displays::all();
                }
                None => log("no monitor came on after waking"),
            }
        }
        // No monitor of its own (off and dropped off, or unplugged): a virtual one the size of
        // the viewer's screen (vdisplay.rs).
        let mut virtual_display = None;
        if all.iter().all(|d| d.virt) || super::vdisplay::forced() {
            match super::vdisplay::acquire(want) {
                Ok(h) => {
                    virtual_display = Some(h);
                    all = displays::all();
                }
                Err(e) => log(format!("no monitor, and no virtual one: {e:#}")),
            }
        }
        let composite = (virtual_display.is_none() && req.display_id == ALL_DISPLAYS && all.len() > 1)
            .then(|| displays::CompositeLayout::compute(&all))
            .flatten();
        let chosen = if let Some(ref layout) = composite {
            let primary = all.iter().find(|d| d.main).or_else(|| all.first());
            Some(Display {
                id: ALL_DISPLAYS,
                name: format!("全部屏幕（{}）", layout.monitors.len()),
                device: "ALL_DISPLAYS".into(),
                rect: layout.virtual_rect,
                main: true,
                vendor: primary.map_or(0, |d| d.vendor),
                adapter: primary.map(|d| d.adapter.clone()).unwrap_or_default(),
                virt: false,
            })
        } else {
            match &virtual_display {
                Some(_) => all.iter().find(|d| d.virt).cloned(),
                None => None,
            }
            .or_else(|| displays::choose(&all, req.display_id))
        };
        let Some(display) = chosen else {
            log("no display to capture");
            return Err(Refusal { status: 3, why: reason::NO_DISPLAY.into() });
        };
        let l = link.clone();
        let inj = Arc::new(Injector::new(display.rect, Box::new(move |app: Option<&str>| l.input_blocked(app))));
        if let Some(ref layout) = composite {
            inj.set_composite(layout.clone());
        }
        let hud = Arc::new(Mutex::new(None));
        if should_show_hud() {
            let inj_hud = inj.clone();
            let link_hud = link.clone();
            let link_disc = link.clone();
            let opts = super::hud::Options {
                peer: "远程控制中".into(),
                on_toggle_freeze: Arc::new(move || {
                    let now = !inj_hud.is_host_frozen();
                    inj_hud.set_frozen(now);
                    link_hud.input_frozen(now);
                    log(if now { "host HUD: remote input frozen" } else { "host HUD: remote input resumed" });
                    now
                }),
                on_disconnect: Arc::new(move || {
                    link_disc.disconnect();
                }),
            };
            match super::hud::Hud::start(opts) {
                Ok(h) => *hud.lock().unwrap() = Some(h),
                Err(e) => log(format!("host hud unavailable: {e:#}")),
            }
        }
        Ok(Box::new(WinSession {
            link,
            all,
            home: display,
            composite,
            want,
            aux: false,
            input: inj,
            hud,
            video: Mutex::new(None),
            virtual_display: Mutex::new(virtual_display),
            awake: Mutex::new(awake),
            pointer: Mutex::new(Some(super::mouse::Pointer::hold())),
        }))
    }
}

struct WinFiles;

impl Files for WinFiles {
    fn save_dir(&self) -> PathBuf {
        super::user_save_dir()
    }
    fn stage_dir(&self) -> PathBuf {
        super::user_stage()
    }
    fn browse(&self) -> Arc<Browse> {
        super::browse()
    }
    fn reveal(&self, p: &Path) {
        super::reveal(p)
    }
    fn as_user(&self) -> Box<dyn Any> {
        Box::new(super::as_user())
    }
}

struct WinSession {
    link: Arc<SessionLink>,
    all: Vec<Display>,
    /// The monitor picked at Hello, streamed again when 熄屏 ends.
    home: Display,
    composite: Option<displays::CompositeLayout>,
    /// The virtual monitor this viewer wants (its screen).
    want: super::vdisplay::Spec,
    /// Auxiliary popout session: shares primary lifecycle, no audio/clipboard/privacy/vdisplay/HUD.
    aux: bool,
    input: Arc<Injector>,
    hud: Arc<Mutex<Option<super::hud::Hud>>>,
    video: Mutex<Option<Arc<VideoCtl>>>,
    /// The virtual monitor this session streams, let go when it stops.
    virtual_display: Mutex<Option<super::vdisplay::Hold>>,
    /// Keeps the monitors and the PC on, let go when it stops.
    awake: Mutex<Option<super::power::Awake>>,
    /// Keeps a PC without a mouse showing its pointer, let go when it stops.
    pointer: Mutex<Option<super::mouse::Pointer>>,
}

impl HostSession for WinSession {
    fn displays(&self) -> Vec<DisplayInfo> {
        displays::infos(&self.all)
    }

    fn display(&self) -> (u32, String) {
        (self.home.id, self.home.name.clone())
    }

    fn blocks_display_setup(&self, req: &DisplayRequest) -> bool {
        !self.aux
            && self.virtual_display.lock().unwrap().is_some()
            && self.want != super::vdisplay::Spec::new(req.screen, req.req, req.fps)
    }

    fn start_video(&self, spec: VideoSpec, out: FrameOut) -> Result<Arc<dyn Video>> {
        let ctl = Arc::new(VideoCtl {
            link: self.link.clone(),
            stop: AtomicBool::new(false),
            keyframe: AtomicBool::new(false),
            ltr_wake: AtomicBool::new(false),
            ltr_hook: Mutex::new(None),
            fps: AtomicU32::new(30),
            kbps: AtomicU32::new(10_000),
            rate_changed: AtomicBool::new(false),
            resize: Mutex::new(None),
            switch_to: Mutex::new(None),
            info: Mutex::new(VideoInfo::default()),
            enc_stats: Arc::new(EncStats::default()),
            captured: AtomicU64::new(0),
            superseded: AtomicU64::new(0),
            desktop: AtomicU64::new(0),
            enc_queue: Mutex::new(StageSampler::new(256)),
            base: Mutex::new([0; 5]),
        });
        let (tx, rx) = sync_channel(1);
        {
            let (ctl, display, composite, aux) = (ctl.clone(), self.home.clone(), self.composite.clone(), self.aux);
            std::thread::Builder::new()
                .name("host-video".into())
                .spawn(move || video_main(ctl, display, composite, aux, spec, out, tx))?;
        }
        rx.recv().unwrap_or_else(|_| Err(reason::err(reason::VIDEO_THREAD_DIED))).map_err(|e| {
            if e.is::<SecureDesktop>() {
                anyhow::Error::new(NeedsService)
            } else {
                e
            }
        })?;
        *self.video.lock().unwrap() = Some(ctl.clone());
        Ok(Arc::new(WinVideo(ctl)))
    }

    fn input(&self) -> Option<Arc<dyn Input>> {
        Some(Arc::new(WinInput(self.input.clone())))
    }

    fn start_cursor(&self) -> Option<Box<dyn Cursor>> {
        let c = WinCursor { stop: Arc::new(AtomicBool::new(false)), scale: Arc::new(AtomicU32::new(1f32.to_bits())) };
        let (stop, scale, link) = (c.stop.clone(), c.scale.clone(), self.link.clone());
        std::thread::Builder::new()
            .name("host-cursor".into())
            .spawn(move || {
                super::cursor::run(&stop, &scale, |t, p| {
                    link.send(t, &p);
                })
            })
            .ok()?;
        Some(Box::new(c))
    }

    fn start_audio(&self, out: FrameOut) -> Option<Box<dyn Service>> {
        if self.aux {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::Builder::new()
            .name("host-audio".into())
            .spawn(move || super::audio::run(&s, |pcm, us| out.send_audio(pcm, 2, 48_000, us)))
            .ok()?;
        Some(Box::new(StopFlag(stop)))
    }

    fn start_clipboard(&self, files: bool) -> Option<Arc<dyn uulan_host_core::Clipboard>> {
        if self.aux {
            return None;
        }
        let link = self.link.clone();
        Some(Arc::new(WinClipboard(clipboard::start(files, move |c| link.copied(c)))))
    }

    fn privacy(&self) -> Option<Box<dyn Privacy>> {
        if self.aux {
            return None;
        }
        let headless = self.virtual_display.lock().unwrap().is_some();
        Some(Box::new(WinPrivacy {
            overlay: None,
            dark: None,
            home: self.home.clone(),
            active: self.home.clone(),
            headless,
            want: self.want,
            input: self.input.clone(),
            hud: self.hud.clone(),
            video: self.video.lock().unwrap().clone(),
        }))
    }

    fn app_handoff(&self) -> Option<Box<dyn AppHandoff>> {
        if self.aux {
            return None;
        }
        Some(Box::new(super::app_handoff::WinAppHandoff::new()))
    }

    fn copied_files(&self) -> Result<Vec<PathBuf>, String> {
        super::copied_files()
    }

    fn power_action(&self, action: u8) -> Result<String, String> {
        match super::power::prepare_power_action(action) {
            Ok((msg, delayed)) => {
                if let Some(job) = delayed {
                    let _ = std::thread::Builder::new().name("host-power".into()).spawn(move || {
                        std::thread::sleep(Duration::from_millis(300));
                        job();
                    });
                }
                Ok(msg.to_string())
            }
            Err(err) => Err(err),
        }
    }

    fn stop(&self) {
        if let Some(v) = self.video.lock().unwrap().as_ref() {
            v.stop.store(true, Relaxed);
        }
        drop(self.hud.lock().unwrap().take());
        drop(self.virtual_display.lock().unwrap().take());
        drop(self.awake.lock().unwrap().take());
        drop(self.pointer.lock().unwrap().take());
    }
}

struct WinInput(Arc<Injector>);

impl Input for WinInput {
    fn key(&self, scancode: u16, down: bool, _repeat: bool) {
        self.0.key(scancode, down);
    }
    fn button(&self, b: u8, down: bool, x: u16, y: u16, at_current: bool) {
        self.0.button(b, down, x, y, at_current);
    }
    fn scroll(&self, dx: i16, dy: i16, _precise: bool) {
        self.0.scroll(dx, dy);
    }
    fn mouse_move(&self, x: u16, y: u16) {
        self.0.mouse_move(x, y);
    }
    fn mouse_rel(&self, dx: i16, dy: i16) {
        self.0.mouse_rel(dx, dy);
    }
    fn release_all(&self) {
        self.0.release_all();
    }
    fn paste(&self) {
        self.0.paste();
    }
    fn set_transition_frozen(&self, frozen: bool) {
        self.0.set_transition_frozen(frozen);
    }
}

struct WinCursor {
    stop: Arc<AtomicBool>,
    scale: Arc<AtomicU32>,
}

impl Cursor for WinCursor {
    fn set_scale(&self, s: f32) {
        self.scale.store(s.to_bits(), Relaxed);
    }
    fn stop(&self) {
        self.stop.store(true, Relaxed);
    }
}

struct StopFlag(Arc<AtomicBool>);

impl Service for StopFlag {
    fn stop(&self) {
        self.0.store(true, Relaxed);
    }
}

struct WinClipboard(Arc<Clipboard>);

impl uulan_host_core::Clipboard for WinClipboard {
    fn apply_text(&self, text: String) {
        self.0.apply(text);
    }
    fn apply_html(&self, plain: String, html: Vec<u8>) {
        self.0.apply_rich(CLIP_HTML, plain, html);
    }
    fn apply_rtf(&self, plain: String, rtf: Vec<u8>) {
        self.0.apply_rich(CLIP_RTF, plain, rtf);
    }
    fn offer_files(&self, clip: ClipFiles, link: LinkSource) {
        self.0.offer_files(clip, crate::win::clipfiles::ClipLink::Dynamic(link));
    }
    fn withdraw_files(&self) {
        self.0.withdraw_files();
    }
    fn begin_image(&self) -> u64 {
        self.0.begin_image()
    }
    fn apply_image(&self, gen: u64, png: Vec<u8>) {
        self.0.apply_image(gen, png);
    }
    fn paste_files(&self, items: Vec<PathBuf>, then: Box<dyn FnOnce() + Send>) {
        self.0.paste_files(items, then);
    }
    fn stop(&self) {
        self.0.stop();
    }
}

static DISPLAY_TOPOLOGY_LOCK: Mutex<()> = Mutex::new(());
static NEXT_SWITCH_OP: AtomicU64 = AtomicU64::new(1);

fn to_active_display(d: &Display) -> ActiveDisplay {
    ActiveDisplay {
        id: d.id,
        device: d.device.clone(),
        rect: DisplayRect { left: d.rect.left, top: d.rect.top, right: d.rect.right, bottom: d.rect.bottom },
        virt: d.virt,
    }
}

struct DisplaySwitch {
    #[allow(dead_code)]
    operation_id: u64,
    display: Display,
    composite: Option<displays::CompositeLayout>,
    done: Option<SyncSender<std::result::Result<ActiveDisplay, String>>>,
}

/// The privacy overlay (windows Desktop Duplication leaves out) and 熄屏: the monitors' outputs
/// off, the session moved to a virtual monitor (display_off.rs).
struct WinPrivacy {
    overlay: Option<super::privacy::Overlay>,
    dark: Option<super::display_off::Dark>,
    home: Display,
    active: Display,
    headless: bool,
    want: super::vdisplay::Spec,
    input: Arc<Injector>,
    hud: Arc<Mutex<Option<super::hud::Hud>>>,
    video: Option<Arc<VideoCtl>>,
}

impl WinPrivacy {
    fn update_hud(&self) {
        let hide = self.overlay.is_some() || self.dark.is_some();
        if let Some(h) = self.hud.lock().unwrap().as_ref() {
            h.set_hidden(hide);
        }
    }

    /// The session goes on with monitor `d` (or composite layout): input lands on it, video captures it.
    /// When `wait_video` is true, waits (bounded) for the video thread to confirm pipeline switch.
    fn switch_display(
        &mut self,
        d: Display,
        composite: Option<displays::CompositeLayout>,
        wait_video: bool,
    ) -> Result<ActiveDisplay> {
        self.active = d.clone();
        if let Some(ref layout) = composite {
            self.input.set_composite(layout.clone());
        } else {
            self.input.set_rect(d.rect);
        }
        let Some(v) = &self.video else {
            return Ok(to_active_display(&d));
        };
        let op_id = NEXT_SWITCH_OP.fetch_add(1, Relaxed);
        if wait_video && !v.stopped() {
            let (tx, rx) = sync_channel(1);
            let prev = v.switch_to.lock().unwrap().replace(DisplaySwitch {
                operation_id: op_id,
                display: d.clone(),
                composite,
                done: Some(tx),
            });
            if let Some(old) = prev {
                if let Some(old_tx) = old.done {
                    let _ = old_tx.send(Err("切屏请求已被更新的操作覆盖".into()));
                }
            }
            match rx.recv_timeout(Duration::from_secs(8)) {
                Ok(Ok(active)) => Ok(active),
                Ok(Err(e)) => Err(anyhow::anyhow!(e)),
                Err(_) => Err(anyhow::anyhow!("等待视频采集线程切换显示器超时")),
            }
        } else {
            let prev = v.switch_to.lock().unwrap().replace(DisplaySwitch {
                operation_id: op_id,
                display: d.clone(),
                composite,
                done: None,
            });
            if let Some(old) = prev {
                if let Some(old_tx) = old.done {
                    let _ = old_tx.send(Err("切屏请求已被更新的操作覆盖".into()));
                }
            }
            Ok(to_active_display(&d))
        }
    }
}

impl Privacy for WinPrivacy {
    fn cover(&mut self, image: Option<Vec<u8>>, on_hotkey: Box<dyn Fn() + Send + Sync>) -> Result<String> {
        if self.overlay.is_none() {
            self.overlay = Some(super::privacy::Overlay::start(super::privacy::Options { image, on_hotkey })?);
        }
        self.update_hud();
        Ok(self.overlay.as_ref().map(|o| o.how()).unwrap_or_default())
    }

    fn uncover(&mut self) {
        self.overlay = None;
        self.update_hud();
    }

    fn set_image(&mut self, image: Option<Vec<u8>>) {
        if let Some(o) = &self.overlay {
            o.set_image(image);
        }
    }

    fn hotkey_installed(&self) -> bool {
        self.overlay.as_ref().is_some_and(|o| o.hotkey_installed())
    }

    fn current_display(&self) -> ActiveDisplay {
        to_active_display(&self.active)
    }

    fn is_headless(&self) -> bool {
        self.headless
    }

    fn is_all_displays(&self) -> bool {
        self.home.id == ALL_DISPLAYS
    }

    fn displays_off(&mut self, screen: Option<(u16, u16, u16)>, wait_video: bool) -> Result<ActiveDisplay> {
        let _guard = DISPLAY_TOPOLOGY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let spec = match screen {
            Some(s) => super::vdisplay::Spec::new(Some(s), (0, 0), self.want.hz),
            None => self.want,
        };
        let (d, virt) = super::display_off::Dark::start(spec)?;
        self.dark = Some(d);
        self.update_hud();
        match self.switch_display(virt, None, wait_video) {
            Ok(active) => Ok(active),
            Err(e) => {
                // Video pipeline switch failed: roll back displays-off immediately.
                if let Some(dark) = self.dark.take() {
                    let _ = dark.end(&self.home);
                }
                self.update_hud();
                Err(e)
            }
        }
    }

    fn displays_on(&mut self, wait_video: bool) -> DisplayRestore {
        let _guard = DISPLAY_TOPOLOGY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(d) = self.dark.take() else {
            return if self.headless {
                DisplayRestore::Headless(to_active_display(&self.active))
            } else {
                DisplayRestore::Restored(to_active_display(&self.active))
            };
        };
        let outcome = d.end(&self.home);
        self.update_hud();
        match outcome {
            super::display_off::RestoreOutcome::Restored(back) => {
                if self.home.id == ALL_DISPLAYS {
                    let all = displays::all();
                    if let Some(layout) = (all.len() > 1).then(|| displays::CompositeLayout::compute(&all)).flatten() {
                        let primary = all.iter().find(|d| d.main).or_else(|| all.first());
                        let synth = Display {
                            id: ALL_DISPLAYS,
                            name: format!("全部屏幕（{}）", layout.monitors.len()),
                            device: "ALL_DISPLAYS".into(),
                            rect: layout.virtual_rect,
                            main: true,
                            vendor: primary.map_or(0, |d| d.vendor),
                            adapter: primary.map(|d| d.adapter.clone()).unwrap_or_default(),
                            virt: false,
                        };
                        let active = self.switch_display(synth, Some(layout), wait_video).unwrap_or_else(|_| to_active_display(&back));
                        return DisplayRestore::Restored(active);
                    }
                }
                let active = self.switch_display(back.clone(), None, wait_video).unwrap_or_else(|_| to_active_display(&back));
                DisplayRestore::Restored(active)
            }
            super::display_off::RestoreOutcome::OriginalMissing(back) => {
                let active = self.switch_display(back.clone(), None, wait_video).unwrap_or_else(|_| to_active_display(&back));
                DisplayRestore::OriginalMonitorMissing(active)
            }
            super::display_off::RestoreOutcome::Failed(err) => DisplayRestore::Failed(err),
        }
    }
}

fn should_show_hud() -> bool {
    if super::system_mode() {
        super::service::user_config().map_or(true, |c| c.host.show_hud)
    } else {
        crate::config::Config::load().host.show_hud
    }
}

/// One capture -> encode pipeline per display id at a time. Different monitors can stream
/// concurrently for popout windows while switches on the same monitor wait for the old encoder
/// and duplication handle to finish closing.
static PIPELINE_BUSY: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
static PIPELINE_FREE: Condvar = Condvar::new();

fn pipeline_busy() -> &'static Mutex<HashSet<u32>> {
    PIPELINE_BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}

struct PipelineGate {
    display_id: u32,
}

impl PipelineGate {
    /// Waits for the previous pipeline on `display_id` (at most `d`; a wedged one must not block
    /// every new session). Returns the gate and how long it waited.
    fn acquire(display_id: u32, d: Duration) -> (PipelineGate, Duration) {
        let t0 = Instant::now();
        let busy = pipeline_busy().lock().unwrap();
        let (mut busy, timeout) = PIPELINE_FREE.wait_timeout_while(busy, d, |s| s.contains(&display_id)).unwrap();
        if timeout.timed_out() {
            log(format!("previous video pipeline for display {display_id} still closing after 3 s; starting anyway"));
        }
        busy.insert(display_id);
        (PipelineGate { display_id }, t0.elapsed())
    }
}

impl Drop for PipelineGate {
    fn drop(&mut self) {
        pipeline_busy().lock().unwrap().remove(&self.display_id);
        PIPELINE_FREE.notify_all();
    }
}

struct Resize {
    size: (u32, u32),
    fps: u32,
    kbps: u32,
    announce: Box<dyn FnOnce(u32, bool) + Send>,
    done: SyncSender<Result<()>>,
}

/// Shared by the engine (WinVideo) and the video thread.
struct VideoCtl {
    link: Arc<SessionLink>,
    stop: AtomicBool,
    keyframe: AtomicBool,
    ltr_wake: AtomicBool,
    ltr_hook: Mutex<Option<Arc<dyn Fn(u32) -> bool + Send + Sync>>>,
    fps: AtomicU32,
    kbps: AtomicU32,
    rate_changed: AtomicBool,
    resize: Mutex<Option<Resize>>,
    /// 熄屏 moved the session to another monitor: the video thread rebuilds its pipeline on it.
    switch_to: Mutex<Option<DisplaySwitch>>,
    info: Mutex<VideoInfo>,
    enc_stats: Arc<EncStats>,
    /// Pictures offered to the encoder at the stream's frame rate: the ones it took, and the
    /// superseded ones. Desktop Duplication isn't paced to that rate (a 144 Hz display gives up
    /// to 144 a second), so the pictures the frame-rate limit skips count as neither.
    captured: AtomicU64,
    /// Pictures that were due but replaced by a newer one while the encoder had no room.
    superseded: AtomicU64,
    /// Times the desktop changed (Desktop Duplication's accumulated frames): whether a low frame
    /// rate is the screen not changing or the pipeline not keeping up.
    desktop: AtomicU64,
    enc_queue: Mutex<StageSampler>,
    /// Counters at the last take_stats: captured, superseded, encoded, keyframes, desktop.
    base: Mutex<[u64; 5]>,
}

impl VideoCtl {
    fn stopped(&self) -> bool {
        self.stop.load(Relaxed) || self.link.stopped()
    }
}

struct WinVideo(Arc<VideoCtl>);

impl Video for WinVideo {
    fn info(&self) -> VideoInfo {
        self.0.info.lock().unwrap().clone()
    }

    fn set_rate(&self, fps: u32, kbps: u32) {
        self.0.fps.store(fps.max(1), Relaxed);
        self.0.kbps.store(kbps, Relaxed);
        self.0.rate_changed.store(true, Relaxed);
    }

    fn resize(&self, size: (u32, u32), fps: u32, kbps: u32, announce: Box<dyn FnOnce(u32, bool) + Send>) -> Result<()> {
        let (done, rx) = sync_channel(1);
        *self.0.resize.lock().unwrap() = Some(Resize { size, fps, kbps, announce, done });
        rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| Err(anyhow::anyhow!("the video thread did not answer")))
    }

    fn request_keyframe(&self) {
        self.0.keyframe.store(true, Relaxed);
    }

    fn recover_ltr(&self, decoded_frame_id: u32) -> bool {
        let hook = self.0.ltr_hook.lock().unwrap().clone();
        if let Some(f) = hook {
            if f(decoded_frame_id) {
                self.0.ltr_wake.store(true, Relaxed);
                return true;
            }
        }
        false
    }

    fn take_stats(&self) -> VideoStats {
        let c = &self.0;
        let s = &c.enc_stats;
        let now = [
            c.captured.load(Relaxed),
            c.superseded.load(Relaxed),
            s.frames.load(Relaxed),
            s.keyframes.load(Relaxed),
            c.desktop.load(Relaxed),
        ];
        let mut base = c.base.lock().unwrap();
        let d: [u64; 5] = std::array::from_fn(|i| now[i].wrapping_sub(base[i]));
        *base = now;
        drop(base);
        VideoStats {
            captured: d[0] as u32,
            superseded: d[1] as u32,
            encoded: d[2] as u32,
            keyframes: d[3] as u32,
            whole: None,
            dropped: 0,
            desktop: Some(d[4] as u32),
            enc_queue: c.enc_queue.lock().unwrap().take(),
            encode: s.times.lock().unwrap().take(),
            capture_delay: Default::default(),
        }
    }

    fn stop(&self) {
        self.0.stop.store(true, Relaxed);
    }
}

/// The capture, the encoder, the session and stream sizes, and how long each took to open.
type Pipeline = (Capture, Encoder, (u32, u32), (u32, u32), [u128; 2]);

struct Setup<'a> {
    ctl: &'a VideoCtl,
    spec: &'a VideoSpec,
    aux: bool,
    next_id: Arc<AtomicU32>,
    out: Output,
}

impl Setup<'_> {
    /// Opens capture and an encoder for `display` (or composite layout). `rate`: frame rate and
    /// bitrate to use, None for the session's starting ones.
    fn open(
        &self,
        display: &Display,
        composite: Option<&displays::CompositeLayout>,
        viewport: Option<(u32, u32)>,
        rate: Option<(u32, u32)>,
    ) -> Result<Pipeline> {
        let t0 = Instant::now();
        let mut cap = match composite {
            Some(layout) => Capture::new_composite(layout)?,
            None if self.aux => Capture::open_isolated(display, false)?,
            None => Capture::new(display)?,
        };
        cap.cursor_in_video = self.spec.cursor_in_video;
        let t1 = Instant::now();
        let mut software = cap.software;
        loop {
            let base = base_size(cap.native, self.spec.req, self.spec.hevc || self.spec.riv, software);
            let mut size = window_size(cap.native, base, viewport, 0);
            #[cfg(target_arch = "x86_64")]
            if self.spec.riv && !software {
                size = super::riv::clamp_riv_size(size);
            }
            let (fps, kbps) = match rate {
                Some((fps, kbps)) => (fps, effective_kbps(kbps, base, size)),
                None => (self.spec.rates)(base, size),
            };
            #[cfg(target_arch = "x86_64")]
            if self.spec.riv && !software {
                match Encoder::new_riv(
                    &cap.device,
                    size.0,
                    size.1,
                    fps,
                    kbps,
                    self.next_id.clone(),
                    self.out.clone(),
                    self.ctl.enc_stats.clone(),
                ) {
                    Ok(enc) => {
                        self.ctl.fps.store(fps, Relaxed);
                        self.ctl.kbps.store(kbps, Relaxed);
                        return Ok((cap, enc, base, size, [(t1 - t0).as_millis(), t1.elapsed().as_millis()]));
                    }
                    Err(e) => {
                        log(format!("RIV 编码器初始化失败，回退至常规编码器: {e:#}"));
                    }
                }
            }
            let mut want_444 = self.spec.hevc && self.spec.chroma_444;
            if want_444 && !cap.can_output(DXGI_FORMAT_AYUV, size) {
                log("4:4:4: the GPU can't convert the desktop to AYUV, streaming 4:2:0");
                want_444 = false;
            }
            let enc = Encoder::new(
                &cap.device,
                cap.vendor,
                size.0,
                size.1,
                fps,
                kbps,
                self.spec.hevc,
                want_444,
                software,
                self.next_id.clone(),
                self.out.clone(),
                self.ctl.enc_stats.clone(),
            )?;
            // No hardware encoder opened and the CPU took over: at about 1080p, not the full size.
            if enc.software && !software && base_size(cap.native, self.spec.req, self.spec.hevc, true) != base {
                drop(enc);
                software = true;
                continue;
            }
            self.ctl.fps.store(fps, Relaxed);
            self.ctl.kbps.store(kbps, Relaxed);
            return Ok((cap, enc, base, size, [(t1 - t0).as_millis(), t1.elapsed().as_millis()]));
        }
    }
}

fn info_of(cap: &Capture, enc: &Encoder, base: (u32, u32), size: (u32, u32)) -> VideoInfo {
    VideoInfo {
        native: cap.native,
        base,
        size,
        hevc: enc.hevc,
        riv: enc.riv,
        chroma_444: enc.chroma_444,
        regions: false,
        encoder: enc.name.clone(),
        adapter: cap.adapter.clone(),
    }
}

fn video_main(
    ctl: Arc<VideoCtl>,
    display: Display,
    composite: Option<displays::CompositeLayout>,
    aux: bool,
    spec: VideoSpec,
    frames: FrameOut,
    init: SyncSender<Result<()>>,
) {
    // Declared first, so it is released last: after the encoder and the capture below.
    let (_gate, waited) = PipelineGate::acquire(display.id, Duration::from_secs(3));
    let _com = crate::win::ComGuard::init();
    let _mf = match crate::win::MfGuard::startup() {
        Ok(m) => m,
        Err(e) => {
            let _ = init.send(Err(e.context(reason::ForViewer(reason::NO_MEDIA_FEATURES.into()))));
            return;
        }
    };
    if ctl.stopped() {
        let _ = init.send(Err(reason::err(reason::REPLACED_WHILE_STARTING)));
        return;
    }
    uulan_host_core::udp::raise_priority();
    let next_id = Arc::new(AtomicU32::new(1));
    let sender = frames.clone();
    let out: Output = Arc::new(move |e: Encoded| sender.send_frame_ext(e.data, e.key, e.ltr, e.capture_us, now_us(), e.id));
    let setup = Setup { ctl: &ctl, spec: &spec, aux, next_id: next_id.clone(), out };
    let (cap, enc, base, cur, ms) = match setup.open(&display, composite.as_ref(), spec.viewport, None) {
        Ok(x) => x,
        Err(e) => {
            let _ = init.send(Err(e));
            return;
        }
    };
    log(format!(
        "pipeline ready: waited {} ms for the previous one, capture {} ms ({}), encoder {} ms",
        waited.as_millis(),
        ms[0],
        cap.setup,
        ms[1]
    ));
    *ctl.info.lock().unwrap() = info_of(&cap, &enc, base, cur);
    *ctl.ltr_hook.lock().unwrap() = enc.ltr_hook();
    let _ = init.send(Ok(()));
    let mut cap = Some(cap);
    let mut enc = Some(enc);
    let mut cur = cur;
    let mut current = (display.device.clone(), display.virt);
    loop {
        let c = cap.as_mut().unwrap();
        let mut sw = match video_loop(&ctl, c, &mut enc, &mut cur, &setup, &frames) {
            Ok(None) => break,
            Ok(Some(x)) => x,
            Err(e) => {
                log(format!("video pipeline stopped: {e:#}"));
                ctl.link.fail(format!("video pipeline: {e:#}"), reason::for_viewer(&e, "推流中途"));
                break;
            }
        };
        // The same monitor (same GDI name, virtual flag and size): capture picks it up again.
        if sw.composite.is_none()
            && sw.display.device == current.0
            && sw.display.virt == current.1
            && (sw.display.width(), sw.display.height()) == c.native
        {
            if let Some(done) = sw.done.take() {
                let _ = done.send(Ok(to_active_display(&sw.display)));
            }
            continue;
        }
        current = (sw.display.device.clone(), sw.display.virt);
        // 熄屏 moved the session to another monitor: close the old pipeline first, then open one
        // for the new monitor, frame ids going on. Right after a display topology change, Desktop
        // Duplication can briefly return E_ACCESSDENIED while DWM finishes switching modes: retry.
        let prev_444 = enc.as_ref().is_some_and(|e| e.chroma_444);
        *ctl.ltr_hook.lock().unwrap() = None;
        enc = None;
        cap = None;
        let rate = Some((ctl.fps.load(Relaxed), ctl.kbps.load(Relaxed)));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut tries = 0u32;
        let switched = loop {
            tries += 1;
            match setup.open(&sw.display, sw.composite.as_ref(), None, rate) {
                Ok(x) => break Ok(x),
                Err(e) if !ctl.stopped() && Instant::now() < deadline => {
                    if tries == 1 {
                        log(format!("video pipeline for {} waiting for display ({e:#})", sw.display.name));
                    }
                    std::thread::sleep(Duration::from_millis(250));
                    if let Some(newer) = ctl.switch_to.lock().unwrap().take() {
                        if let Some(old_done) = sw.done.take() {
                            let _ = old_done.send(Err("切屏请求已被更新的操作覆盖".into()));
                        }
                        sw = newer;
                        current = (sw.display.device.clone(), sw.display.virt);
                    }
                }
                Err(e) => break Err(e),
            }
        };
        if ctl.stopped() {
            if let Some(done) = sw.done.take() {
                let _ = done.send(Err("会话已停止".into()));
            }
            break;
        }
        match switched {
            Ok((c, e, b, s, _)) => {
                let info = info_of(&c, &e, b, s);
                *ctl.info.lock().unwrap() = info.clone();
                *ctl.ltr_hook.lock().unwrap() = e.ltr_hook();
                let changed = e.chroma_444 != prev_444;
                cap = Some(c);
                enc = Some(e);
                cur = s;
                log(format!("streaming {} now", sw.display.name));
                ctl.link.video_switched(info, next_id.load(Relaxed), changed);
                if let Some(done) = sw.done.take() {
                    let _ = done.send(Ok(to_active_display(&sw.display)));
                }
            }
            Err(e) => {
                log(format!("video pipeline for {} failed: {e:#}", sw.display.name));
                if let Some(done) = sw.done.take() {
                    let _ = done.send(Err(format!("切换显示器采集失败：{e:#}")));
                }
                ctl.link.fail(format!("video pipeline: {e:#}"), reason::for_viewer(&e, "切换显示器时"));
                break;
            }
        }
    }
    // Any pending resize or display-switch waiter gets its answer now: no pipeline any more.
    drop(ctl.resize.lock().unwrap().take());
    if let Some(pending_sw) = ctl.switch_to.lock().unwrap().take() {
        if let Some(done) = pending_sw.done {
            let _ = done.send(Err("视频采集线程已停止".into()));
        }
    }
    let t = Instant::now();
    drop(enc);
    drop(cap);
    if t.elapsed() > Duration::from_millis(100) {
        log(format!("video pipeline closed in {} ms", t.elapsed().as_millis()));
    }
}

struct HighResTimer(windows::Win32::Foundation::HANDLE);

impl HighResTimer {
    fn new() -> Option<Self> {
        use windows::Win32::System::Threading::{
            CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
        };
        let h = unsafe {
            CreateWaitableTimerExW(
                None,
                windows::core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()?;
        (!h.is_invalid()).then_some(Self(h))
    }

    fn wait(&self, d: Duration) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
        let due_100ns = -((d.as_nanos() / 100).max(1) as i64);
        unsafe {
            if SetWaitableTimer(self.0, &due_100ns, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, 20);
            }
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Captures and encodes until stopped (None) or until 熄屏 moves the session (the display).
fn video_loop(
    ctl: &VideoCtl,
    cap: &mut Capture,
    enc_slot: &mut Option<Encoder>,
    cur: &mut (u32, u32),
    setup: &Setup,
    frames: &FrameOut,
) -> Result<Option<DisplaySwitch>> {
    let mut pending: Option<(u64, Instant)> = None;
    // The pending picture was due, but the encoder had no room for it.
    let mut pending_blocked = false;
    let mut pacer = super::pace::Pacer::new(ctl.fps.load(Relaxed).max(1));
    let mut retry_until: Option<Instant> = None;
    let mut cold_snapshot_tried = false;
    let mut refine_armed = false;
    let mut last_motion_submit: Option<Instant> = None;
    let hi_timer = HighResTimer::new();
    while !ctl.stopped() {
        if let Some(sw) = ctl.switch_to.lock().unwrap().take() {
            return Ok(Some(sw));
        }
        let (hevc, riv, software) =
            enc_slot.as_ref().map_or((false, false, cap.software), |e| (e.hevc, e.riv, e.software || cap.software));
        // The engine resized the stream: re-create the encoder at the new size, frame ids going on.
        let resize = ctl.resize.lock().unwrap().take();
        if let Some(r) = resize {
            let chroma_444 = enc_slot.as_ref().is_some_and(|e| e.chroma_444);
            *ctl.ltr_hook.lock().unwrap() = None;
            *enc_slot = None; // drained and shut down: no more ids from the old size
            let first = setup.next_id.load(Relaxed);
            #[cfg(target_arch = "x86_64")]
            let target_size = if riv { super::riv::clamp_riv_size(r.size) } else { r.size };
            #[cfg(not(target_arch = "x86_64"))]
            let target_size = r.size;
            let made = {
                #[cfg(target_arch = "x86_64")]
                if riv {
                    Encoder::new_riv(
                        &cap.device,
                        target_size.0,
                        target_size.1,
                        r.fps,
                        r.kbps,
                        setup.next_id.clone(),
                        setup.out.clone(),
                        ctl.enc_stats.clone(),
                    )
                } else {
                    let want_444 = chroma_444 && cap.can_output(DXGI_FORMAT_AYUV, target_size);
                    if chroma_444 && !want_444 {
                        log("4:4:4: the GPU can't convert the desktop to AYUV at this size, switching to 4:2:0");
                    }
                    Encoder::new(
                        &cap.device,
                        cap.vendor,
                        target_size.0,
                        target_size.1,
                        r.fps,
                        r.kbps,
                        hevc,
                        want_444,
                        software,
                        setup.next_id.clone(),
                        setup.out.clone(),
                        ctl.enc_stats.clone(),
                    )
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    let want_444 = chroma_444 && cap.can_output(DXGI_FORMAT_AYUV, target_size);
                    if chroma_444 && !want_444 {
                        log("4:4:4: the GPU can't convert the desktop to AYUV at this size, switching to 4:2:0");
                    }
                    Encoder::new(
                        &cap.device,
                        cap.vendor,
                        target_size.0,
                        target_size.1,
                        r.fps,
                        r.kbps,
                        hevc,
                        want_444,
                        software,
                        setup.next_id.clone(),
                        setup.out.clone(),
                        ctl.enc_stats.clone(),
                    )
                }
            };
            match made {
                Ok(e) => {
                    // The engine tells the viewer the size and, if it changed, the chroma.
                    (r.announce)(first, e.chroma_444);
                    ctl.fps.store(r.fps.max(1), Relaxed);
                    ctl.kbps.store(r.kbps, Relaxed);
                    ctl.info.lock().unwrap().size = target_size;
                    ctl.info.lock().unwrap().chroma_444 = e.chroma_444;
                    *cur = target_size;
                    *ctl.ltr_hook.lock().unwrap() = e.ltr_hook();
                    *enc_slot = Some(e);
                    let _ = r.done.send(Ok(()));
                    if cap.has_image() {
                        pending = Some((now_us(), Instant::now()));
                        pending_blocked = false;
                    }
                }
                Err(e) => {
                    let _ = r.done.send(Err(e));
                    return Ok(None);
                }
            }
        }
        let enc = enc_slot.as_ref().unwrap();
        let fps = ctl.fps.load(Relaxed).max(1);
        pacer.set_fps(fps);
        if ctl.rate_changed.swap(false, Relaxed) {
            enc.set_rate(fps, ctl.kbps.load(Relaxed));
        }
        let now_inst = Instant::now();
        let timeout = match pending {
            Some(_) => {
                let mut rem = pacer.wait(now_inst);
                if let Some(until) = retry_until {
                    rem = rem.max(until.saturating_duration_since(now_inst));
                }
                if rem.is_zero() {
                    0
                } else if rem < Duration::from_millis(2) {
                    if let Some(t) = &hi_timer {
                        t.wait(rem);
                        0
                    } else {
                        rem.as_micros().div_ceil(1000).min(16) as u32
                    }
                } else {
                    rem.as_micros().div_ceil(1000).min(16) as u32
                }
            }
            None => 16,
        };
        let got = cap.acquire(timeout)?;
        let acquired_inst = Instant::now();
        ctl.desktop.fetch_add(std::mem::take(&mut cap.updates), Relaxed);
        ctl.link.secure_desktop(cap.secure_desktop);
        if let Some(t) = got {
            // Only a picture the encoder had no room for is superseded. One replaced before it
            // was due is the frame-rate limit thinning a display that refreshes faster than the
            // stream: counting those read as encoder trouble and walked the frame rate down.
            if pending.is_some() && pending_blocked {
                ctl.superseded.fetch_add(1, Relaxed);
                ctl.captured.fetch_add(1, Relaxed);
            }
            pending = Some((t, acquired_inst));
            pending_blocked = false;
        } else if !cap.has_image() && !cold_snapshot_tried {
            cold_snapshot_tried = true;
            // GDI reads this thread's desktop: be on the input one (the lock screen, a UAC
            // prompt) so the first picture is what the screen shows.
            super::desktop::follow();
            match cap.snapshot() {
                Ok(Some(t)) => {
                    pending = Some((t, Instant::now()));
                    log("capture: cold-start GDI snapshot captured");
                }
                Ok(None) => {}
                Err(e) => log(format!("capture: cold-start GDI snapshot skipped: {e:#}")),
            }
        }
        // The pointer moved over a still desktop: a new picture with it in its new place.
        if pending.is_none() && cap.pointer_moved() {
            pending = Some((now_us(), Instant::now()));
        }
        if ctl.keyframe.swap(false, Relaxed) {
            enc.request_keyframe();
            // A still screen produces no new frames: re-send the last picture as the keyframe.
            if pending.is_none() && cap.has_image() {
                pending = Some((now_us(), Instant::now()));
            }
        }
        if ctl.ltr_wake.swap(false, Relaxed) && pending.is_none() && cap.has_image() {
            pending = Some((now_us(), Instant::now()));
        }
        if let Some(err) = enc.take_error() {
            return Err(anyhow::anyhow!(err));
        }
        if pending.is_none()
            && refine_armed
            && cap.has_image()
            && last_motion_submit.is_some_and(|t| t.elapsed() >= Duration::from_millis(if enc.riv { 200 } else { 110 }))
        {
            // One extra P-frame (or RIV idle lossless refinement) once the desktop goes still.
            refine_armed = false;
            if enc.riv {
                if enc.wait_ready(Duration::from_millis(2)) {
                    let _ = enc.submit_riv_refinement(now_us());
                }
            } else {
                pending = Some((now_us(), Instant::now()));
            }
        }
        let now_submit = Instant::now();
        let retry_ready = retry_until.is_none_or(|u| now_submit >= u);
        if let Some((t, cap_inst)) = pending.filter(|_| retry_ready && pacer.wait(now_submit).is_zero()) {
            if let Some(delay) = frames.video_retry_delay() {
                pending_blocked = false;
                retry_until = Some(Instant::now() + delay);
                continue;
            }
            retry_until = None;
            if !enc.wait_ready(Duration::from_millis(2)) {
                pending_blocked = true;
            } else {
                // No GPU video processor or encoder: the CPU converts, the software MFT encodes.
                let converted = if enc.software {
                    None
                } else if enc.riv {
                    Some(cap.convert_bgra(cur.0, cur.1))
                } else {
                    Some(cap.convert(cur.0, cur.1, enc.chroma_444))
                };
                let tex = match converted {
                    None => None,
                    Some(Ok(tex)) => Some(tex),
                    // 4:4:4 conversion failed after all: carry on in 4:2:0 (the viewer follows the
                    // SPS of the next keyframe) rather than ending the session.
                    Some(Err(e)) if enc.chroma_444 => {
                        log(format!("4:4:4: conversion failed ({e:#}), switching to 4:2:0"));
                        *ctl.ltr_hook.lock().unwrap() = None;
                        *enc_slot = None;
                        let replacement = Encoder::new(
                            &cap.device,
                            cap.vendor,
                            cur.0,
                            cur.1,
                            fps,
                            ctl.kbps.load(Relaxed),
                            hevc,
                            false,
                            software,
                            setup.next_id.clone(),
                            setup.out.clone(),
                            ctl.enc_stats.clone(),
                        )?;
                        *ctl.ltr_hook.lock().unwrap() = replacement.ltr_hook();
                        *enc_slot = Some(replacement);
                        ctl.info.lock().unwrap().chroma_444 = false;
                        ctl.link.chroma(false);
                        continue;
                    }
                    Some(Err(e)) => return Err(e),
                };
                ctl.enc_queue.lock().unwrap().record(now_us().saturating_sub(t));
                match tex {
                    Some(tex) => {
                        if let Err(e) = enc.submit(&tex, t) {
                            if !enc.falls_back() {
                                return Err(e);
                            }
                            // Quick Sync or NVENC failed mid-stream: the MFT takes over in the same
                            // codec, 4:2:0 (its first picture is a keyframe), this picture goes again.
                            log(format!("{}: 编码出错（{e:#}），改用 Media Foundation MFT", enc.name));
                            enc.give_up();
                            if enc.chroma_444 {
                                ctl.info.lock().unwrap().chroma_444 = false;
                                ctl.link.chroma(false);
                            }
                            *ctl.ltr_hook.lock().unwrap() = None;
                            *enc_slot = None;
                            let replacement = Encoder::new(
                                &cap.device,
                                cap.vendor,
                                cur.0,
                                cur.1,
                                fps,
                                ctl.kbps.load(Relaxed),
                                hevc,
                                false,
                                software,
                                setup.next_id.clone(),
                                setup.out.clone(),
                                ctl.enc_stats.clone(),
                            )?;
                            *ctl.ltr_hook.lock().unwrap() = replacement.ltr_hook();
                            *enc_slot = Some(replacement);
                            continue;
                        }
                    }
                    None => enc.submit_nv12(cap.convert_cpu(cur.0, cur.1)?, t)?,
                }
                ctl.captured.fetch_add(1, Relaxed);
                if got.is_some() {
                    refine_armed = true;
                    last_motion_submit = Some(Instant::now());
                }
                pending = None;
                pending_blocked = false;
                // Anchor the pacer timeline to the picture's capture timestamp so encode time
                // jitter does not accumulate into periodic frame skips.
                pacer.done(cap_inst);
            }
        }
    }
    Ok(None)
}
