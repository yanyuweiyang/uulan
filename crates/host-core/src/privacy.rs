//! Unified serial display-transaction executor for the host: coordinates the privacy screen
//! (T_PRIVACY), 熄屏 (displays off), and single-app handoff (T_APP_LIST_REQ / T_APP_HANDOFF).
//!
//! Keeping manual privacy and app handoff on a single worker thread prevents concurrent display
//! topology mutations, preserves strict ordering (`restore_display < uncover < restore_window`),
//! avoids an extra 500 ms watchdog thread, and guarantees `EmergencyOff` / `End` are never dropped.

use crate::log;
use crate::platform::{ActiveDisplay, AppHandoff, DisplayRestore, Input, PreparedApp, Privacy, RestoreResult};
use crate::session::SessionLink;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{channel, RecvTimeoutError, SendError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use uulan_core::config::{picture_kind, PRIVACY_IMAGE_MAX};
use uulan_core::proto::*;

/// Internal request: someone at the host pressed Ctrl+Alt+P / ⌃⌥P.
const OFF_AT_HOST: u8 = u8::MAX;
const LIVENESS_INTERVAL: Duration = Duration::from_millis(500);

type PrivacyReq = (u8, Option<(u16, u16, u16)>);
type Ending = (Arc<PrivacyCtl>, Box<dyn FnOnce() + Send>, Sender<()>);

enum Msg {
    SetPrivacy(PrivacyReq),
    ListApps(u32),
    Attach(AppHandoffReq),
    Detach(u32),
    EmergencyOff,
    End(Ending),
}

struct ActiveHandoff {
    op_id: u32,
    prepared: Box<dyn PreparedApp>,
    title: String,
    owns_overlay: bool,
    owns_dark: bool,
    headless: bool,
}

#[derive(Default)]
struct State {
    adapter: Option<Box<dyn Privacy>>,
    handoff: Option<Box<dyn AppHandoff>>,
    covered: bool,
    /// Manual 熄屏 is on, with the screen size that started it (None = the viewer's screen).
    dark: Option<Option<(u16, u16, u16)>>,
    active_handoff: Option<ActiveHandoff>,
    /// Picture for the privacy screen, sent over T_PRIVACY_IMAGE (None = black).
    image: Option<Vec<u8>>,
    /// Chunked T_PRIVACY_IMAGE being received: (total bytes, accumulated).
    image_rx: Option<(usize, Vec<u8>)>,
    ended: bool,
}

pub(crate) struct PrivacyCtl {
    state: Mutex<State>,
    tx: Mutex<Option<Sender<Msg>>>,
    input: Option<Arc<dyn Input>>,
    on_before_dark: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The executor thread is currently running a transaction (holding `state` or doing I/O).
    busy: AtomicBool,
    /// Fast atomic flag so session/server can query active handoff without locking `state`.
    handoff_active: AtomicBool,
    /// Fast atomic flag so `blocks_display_setup` doesn't block behind long `displays_off`.
    dark_active: AtomicBool,
    /// Urgent cancellation set by local Ctrl+Alt+P or session end.
    cancel: AtomicBool,
    /// The session is ending: no new request is accepted.
    ending: AtomicBool,
    link: Weak<SessionLink>,
}

impl PrivacyCtl {
    #[cfg(test)]
    pub fn new(adapter: Option<Box<dyn Privacy>>, link: &Arc<SessionLink>) -> Arc<Self> {
        Self::new_full(adapter, None, None, None, link)
    }

    pub fn new_full(
        adapter: Option<Box<dyn Privacy>>,
        handoff: Option<Box<dyn AppHandoff>>,
        input: Option<Arc<dyn Input>>,
        on_before_dark: Option<Arc<dyn Fn() + Send + Sync>>,
        link: &Arc<SessionLink>,
    ) -> Arc<Self> {
        Arc::new(PrivacyCtl {
            state: Mutex::new(State { adapter, handoff, ..Default::default() }),
            tx: Mutex::new(None),
            input,
            on_before_dark,
            busy: AtomicBool::new(false),
            handoff_active: AtomicBool::new(false),
            dark_active: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            link: Arc::downgrade(link),
        })
    }

    pub fn is_dark(&self) -> bool {
        self.dark_active.load(SeqCst)
    }

    pub fn is_handoff_active(&self) -> bool {
        self.handoff_active.load(SeqCst)
    }

    fn enqueue(self: &Arc<Self>, msg: Msg) {
        let mut tx = self.tx.lock().unwrap();
        if self.ending.load(SeqCst) {
            return;
        }
        if tx.is_none() {
            let (t, rx) = channel::<Msg>();
            let weak = Arc::downgrade(self);
            let spawned = std::thread::Builder::new().name("host-privacy-ctl".into()).spawn(move || {
                let mut queue: VecDeque<Msg> = VecDeque::new();
                let mut next_liveness: Option<Instant> = None;
                loop {
                    if queue.is_empty() {
                        let received = match next_liveness {
                            Some(deadline) => {
                                let wait = deadline.saturating_duration_since(Instant::now());
                                match rx.recv_timeout(wait) {
                                    Ok(m) => Some(m),
                                    Err(RecvTimeoutError::Timeout) => {
                                        let Some(me) = weak.upgrade() else { break };
                                        me.busy.store(true, SeqCst);
                                        if !me.ending.load(SeqCst) {
                                            me.check_handoff_liveness();
                                        }
                                        me.busy.store(false, SeqCst);
                                        next_liveness = me
                                            .handoff_active
                                            .load(SeqCst)
                                            .then(|| Instant::now() + LIVENESS_INTERVAL);
                                        continue;
                                    }
                                    Err(RecvTimeoutError::Disconnected) => break,
                                }
                            }
                            None => match rx.recv() {
                                Ok(m) => Some(m),
                                Err(_) => break,
                            },
                        };
                        if let Some(m) = received {
                            queue.push_back(m);
                        }
                    }
                    while let Ok(m) = rx.try_recv() {
                        queue.push_back(m);
                    }
                    let Some(mut msg) = queue.pop_front() else { continue };
                    // Only coalesce consecutive plain manual SetPrivacy requests.
                    if matches!(msg, Msg::SetPrivacy(_)) {
                        while matches!(queue.front(), Some(Msg::SetPrivacy(_))) {
                            msg = queue.pop_front().unwrap();
                        }
                    }
                    match msg {
                        Msg::End((me, then, done)) => {
                            me.finish();
                            then();
                            let _ = done.send(());
                            break;
                        }
                        other => {
                            let Some(me) = weak.upgrade() else { break };
                            me.busy.store(true, SeqCst);
                            if !me.ending.load(SeqCst) {
                                me.handle_msg(other);
                            }
                            me.busy.store(false, SeqCst);
                            next_liveness = if me.handoff_active.load(SeqCst) {
                                Some(next_liveness.unwrap_or_else(|| Instant::now() + LIVENESS_INTERVAL))
                            } else {
                                None
                            };
                        }
                    }
                }
            });
            if let Err(e) = spawned {
                return log(format!("privacy screen: no thread: {e}"));
            }
            *tx = Some(t);
        }
        if let Some(t) = tx.as_ref() {
            let _ = t.send(msg);
        }
    }

    /// T_PRIVACY from the viewer.
    pub fn request(self: &Arc<Self>, mode: u8, screen: Option<(u16, u16, u16)>) {
        self.enqueue(Msg::SetPrivacy((mode, screen)));
    }

    /// T_APP_LIST_REQ from the viewer.
    pub fn list_apps(self: &Arc<Self>, request_id: u32) {
        self.enqueue(Msg::ListApps(request_id));
    }

    /// T_APP_HANDOFF from the viewer.
    pub fn app_handoff(self: &Arc<Self>, req: AppHandoffReq) {
        match req.action {
            APP_ACTION_ATTACH => self.enqueue(Msg::Attach(req)),
            APP_ACTION_DETACH => self.enqueue(Msg::Detach(req.operation_id)),
            _ => {}
        }
    }

    /// Local Ctrl+Alt+P emergency exit (runs on the keyboard hook thread: MUST NOT block or join!).
    pub fn emergency_off(self: &Arc<Self>) {
        self.cancel.store(true, SeqCst);
        self.enqueue(Msg::EmergencyOff);
    }

    fn set_transition_frozen(&self, frozen: bool) {
        if let Some(i) = &self.input {
            i.set_transition_frozen(frozen);
        }
    }

    fn send_app_state(&self, st: &AppHandoffState) {
        if let Some(l) = self.link.upgrade() {
            l.send(T_APP_STATE, &encode_app_state(st));
        }
    }

    fn handle_msg(self: &Arc<Self>, msg: Msg) {
        match msg {
            Msg::SetPrivacy(req) => {
                if self.handoff_active.load(SeqCst) {
                    // Reject manual privacy changes while a handoff transaction owns display state.
                    if let Some(l) = self.link.upgrade() {
                        l.notice("单应用接力进行中，请先归还应用再切换隐私屏/熄屏");
                    }
                    return;
                }
                if let Some(state) = self.apply_privacy(req) {
                    if let Some(l) = self.link.upgrade() {
                        l.send(T_PRIVACY, &[state]);
                    }
                }
            }
            Msg::ListApps(request_id) => self.handle_list_apps(request_id),
            Msg::Attach(req) => self.handle_attach(req),
            Msg::Detach(op_id) => self.handle_detach(op_id, APP_REASON_USER_DETACH),
            Msg::EmergencyOff => self.handle_emergency_off(),
            Msg::End(_) => unreachable!(),
        }
    }

    fn handle_list_apps(&self, request_id: u32) {
        let mut st = self.state.lock().unwrap();
        let reply = match st.handoff.as_mut() {
            Some(h) => match h.list_apps() {
                Ok(items) => AppListReply { request_id, ok: true, items, message: String::new() },
                Err(msg) => AppListReply { request_id, ok: false, items: Vec::new(), message: msg },
            },
            None => AppListReply {
                request_id,
                ok: false,
                items: Vec::new(),
                message: "对方电脑不支持单应用接力".into(),
            },
        };
        drop(st);
        if let Some(l) = self.link.upgrade() {
            l.send(T_APP_LIST, &encode_app_list(&reply));
        }
    }

    fn handle_attach(self: &Arc<Self>, req: AppHandoffReq) {
        let fail = |reason: u8, msg: String| {
            self.send_app_state(&AppHandoffState {
                operation_id: req.operation_id,
                phase: APP_PHASE_FAILED,
                reason,
                effective_privacy: PRIVACY_OFF,
                title: String::new(),
                message: msg,
            });
        };

        // Admission checks (P0-7).
        {
            let st = self.state.lock().unwrap();
            if st.ended {
                return;
            }
            if st.handoff.is_none() || st.adapter.is_none() {
                return fail(APP_REASON_PRIVACY_FAILED, "对方电脑不支持单应用接力".into());
            }
            if st.active_handoff.is_some() {
                return fail(APP_REASON_BUSY_OR_CONFLICT, "当前已有接力中的应用，请先归还".into());
            }
            if st.covered || st.dark.is_some() {
                return fail(APP_REASON_BUSY_OR_CONFLICT, "请先关闭当前的隐私屏或熄屏模式，再发起应用接力".into());
            }
            if st.adapter.as_ref().is_some_and(|p| p.is_all_displays()) {
                return fail(APP_REASON_BUSY_OR_CONFLICT, "请先从「全部屏幕」切回单个显示器，再发起应用接力".into());
            }
        }

        // Clear any stale cancel flag from a previous completed hotkey before starting a new attach.
        if self.ending.load(SeqCst) {
            return;
        }
        self.cancel.store(false, SeqCst);
        self.handoff_active.store(true, SeqCst);

        self.send_app_state(&AppHandoffState {
            operation_id: req.operation_id,
            phase: APP_PHASE_PREPARING,
            reason: APP_REASON_NONE,
            effective_privacy: PRIVACY_OFF,
            title: String::new(),
            message: "正在准备接力应用…".into(),
        });

        // Step 1: Validate target window and snapshot BEFORE changing display topology!
        let mut prepared = {
            let mut st = self.state.lock().unwrap();
            match st.handoff.as_mut().unwrap().prepare(req.item_id) {
                Ok(p) => p,
                Err(msg) => {
                    self.handoff_active.store(false, SeqCst);
                    let reason = if msg.contains("管理员") {
                        APP_REASON_ELEVATED_DENIED
                    } else if msg.contains("安全桌面") || msg.contains("锁屏") {
                        APP_REASON_DESKTOP_UNAVAILABLE
                    } else {
                        APP_REASON_INVALID_TARGET
                    };
                    drop(st);
                    return fail(reason, msg);
                }
            }
        };
        let title = prepared.title().to_string();

        // Step 2: Close aux popouts & freeze transition input.
        if let Some(cb) = &self.on_before_dark {
            cb();
        }
        self.set_transition_frozen(true);

        // Step 3: Raise privacy cover + optional displays-off (SudoVDA), checking cancel at every gate.
        let mut owns_overlay = false;
        let mut owns_dark = false;
        let mut headless = false;
        let mut effective_privacy = PRIVACY_OFF;
        let mut target_display: Option<ActiveDisplay> = None;
        let mut setup_err: Option<(u8, String)> = None;

        if !self.cancel.load(SeqCst) && !self.ending.load(SeqCst) {
            let mut st = self.state.lock().unwrap();
            let image = st.image.clone();
            if let Some(p) = st.adapter.as_mut() {
                headless = p.is_headless();
                let weak = Arc::downgrade(self);
                let hotkey = Box::new(move || {
                    if let Some(me) = weak.upgrade() {
                        me.emergency_off();
                    }
                });
                match p.cover(image, hotkey) {
                    Ok(how) => {
                        if !headless && !p.hotkey_installed() {
                            log("app handoff: privacy cover started without Ctrl+Alt+P hotkey; rolling back");
                            p.uncover();
                            setup_err = Some((
                                APP_REASON_PRIVACY_FAILED,
                                "无法注册被控端本地退出快捷键（Ctrl+Alt+P），为安全起见已取消接力".into(),
                            ));
                        } else {
                            log(format!("app handoff: privacy cover on ({how})"));
                            owns_overlay = true;
                            effective_privacy = PRIVACY_ON;
                            if req.privacy_mode == PRIVACY_MODE_DISPLAYS_OFF && !headless {
                                match p.displays_off(req.screen, true) {
                                    Ok(active) => {
                                        owns_dark = true;
                                        self.dark_active.store(true, SeqCst);
                                        effective_privacy = PRIVACY_DISPLAYS_OFF;
                                        target_display = Some(active);
                                    }
                                    Err(e) => {
                                        log(format!("app handoff: displays off unavailable ({e:#}), fell back to cover"));
                                        target_display = Some(p.current_display());
                                    }
                                }
                            } else {
                                target_display = Some(p.current_display());
                            }
                        }
                    }
                    Err(e) => {
                        log(format!("app handoff: privacy cover failed: {e:#}"));
                        setup_err = Some((APP_REASON_PRIVACY_FAILED, format!("无法开启隐私屏：{e:#}")));
                    }
                }
            } else {
                setup_err = Some((APP_REASON_PRIVACY_FAILED, "被控端隐私适配器不可用".into()));
            }
        }

        // Check cancellation or setup error before activating the window.
        if self.cancel.load(SeqCst) || self.ending.load(SeqCst) || setup_err.is_some() {
            let (reason, msg) = if self.cancel.load(SeqCst) {
                (APP_REASON_HOST_HOTKEY, "被控端按快捷键取消了接力".into())
            } else {
                setup_err.unwrap_or((APP_REASON_DISPLAY_SWITCH_FAILED, "接力已取消".into()))
            };
            self.rollback_handoff(prepared, owns_overlay, owns_dark, headless, self.ending.load(SeqCst));
            self.handoff_active.store(false, SeqCst);
            self.set_transition_frozen(false);
            if !self.ending.load(SeqCst) {
                fail(reason, msg);
            }
            return;
        }

        // Step 4: Move & focus target window on the confirmed active display.
        let disp = target_display.unwrap_or_default();
        match prepared.activate(&disp) {
            Ok(act) => {
                let final_title = if act.title.is_empty() { title } else { act.title };
                {
                    let mut st = self.state.lock().unwrap();
                    st.active_handoff = Some(ActiveHandoff {
                        op_id: req.operation_id,
                        prepared,
                        title: final_title.clone(),
                        owns_overlay,
                        owns_dark,
                        headless,
                    });
                }
                self.set_transition_frozen(false);
                self.send_app_state(&AppHandoffState {
                    operation_id: req.operation_id,
                    phase: APP_PHASE_ATTACHED,
                    reason: APP_REASON_NONE,
                    effective_privacy,
                    title: final_title,
                    message: act.note,
                });
            }
            Err(err) => {
                log(format!("app handoff: activate failed: {err}"));
                self.rollback_handoff(prepared, owns_overlay, owns_dark, headless, self.ending.load(SeqCst));
                self.handoff_active.store(false, SeqCst);
                self.set_transition_frozen(false);
                if !self.ending.load(SeqCst) {
                    fail(APP_REASON_INVALID_TARGET, err);
                }
            }
        }
    }

    fn rollback_handoff(
        &self,
        mut prepared: Box<dyn PreparedApp>,
        owns_overlay: bool,
        owns_dark: bool,
        headless: bool,
        session_ending: bool,
    ) -> (DisplayRestore, RestoreResult) {
        let display_restore = {
            let mut st = self.state.lock().unwrap();
            if let Some(p) = st.adapter.as_mut() {
                let dr = if owns_dark {
                    let r = p.displays_on(!session_ending);
                    self.dark_active.store(false, SeqCst);
                    r
                } else if headless {
                    DisplayRestore::Headless(p.current_display())
                } else {
                    DisplayRestore::Restored(p.current_display())
                };
                if owns_overlay {
                    p.uncover();
                }
                dr
            } else {
                DisplayRestore::Failed("隐私适配器已释放".into())
            }
        };
        let restore_res = prepared.restore(&display_restore);
        (display_restore, restore_res)
    }

    fn handle_detach(&self, op_id: u32, reason: u8) {
        let active = {
            let mut st = self.state.lock().unwrap();
            st.active_handoff.take()
        };
        let Some(active) = active else {
            if reason == APP_REASON_USER_DETACH {
                self.send_app_state(&AppHandoffState {
                    operation_id: op_id,
                    phase: APP_PHASE_DETACHED,
                    reason,
                    effective_privacy: PRIVACY_OFF,
                    title: String::new(),
                    message: String::new(),
                });
            }
            return;
        };
        let emit_op = if op_id != 0 { op_id } else { active.op_id };
        self.set_transition_frozen(true);
        self.send_app_state(&AppHandoffState {
            operation_id: emit_op,
            phase: APP_PHASE_RESTORING,
            reason,
            effective_privacy: PRIVACY_OFF,
            title: active.title.clone(),
            message: "正在归还应用并恢复对方显示器…".into(),
        });

        let (dr, rr) = self.rollback_handoff(
            active.prepared,
            active.owns_overlay,
            active.owns_dark,
            active.headless,
            false,
        );
        self.handoff_active.store(false, SeqCst);
        self.set_transition_frozen(false);

        let incomplete = !rr.restored || matches!(dr, DisplayRestore::Failed(_));
        let phase = if reason == APP_REASON_APP_EXITED { APP_PHASE_EXITED } else { APP_PHASE_DETACHED };
        let final_reason = if incomplete { APP_REASON_RESTORE_INCOMPLETE } else { reason };
        let mut message = String::new();
        if let DisplayRestore::Failed(ref e) = dr {
            message = format!("恢复实体显示器异常：{e}");
        } else if !rr.note.is_empty() {
            message = rr.note;
        }
        self.send_app_state(&AppHandoffState {
            operation_id: emit_op,
            phase,
            reason: final_reason,
            effective_privacy: PRIVACY_OFF,
            title: active.title,
            message,
        });
    }

    fn handle_emergency_off(self: &Arc<Self>) {
        self.cancel.store(false, SeqCst);
        if self.handoff_active.load(SeqCst) {
            self.handle_detach(0, APP_REASON_HOST_HOTKEY);
            return;
        }
        if let Some(state) = self.apply_privacy((OFF_AT_HOST, None)) {
            if let Some(l) = self.link.upgrade() {
                l.send(T_PRIVACY, &[state]);
            }
        }
    }

    fn check_handoff_liveness(&self) {
        let alive = {
            let st = self.state.lock().unwrap();
            match st.active_handoff.as_ref() {
                Some(a) => a.prepared.is_alive(),
                None => return,
            }
        };
        if !alive {
            log("app handoff: target window closed, restoring displays");
            self.handle_detach(0, APP_REASON_APP_EXITED);
        }
    }

    /// Manual T_PRIVACY state machine. Returns the PRIVACY_* state to send to the viewer.
    fn apply_privacy(self: &Arc<Self>, (req, screen): PrivacyReq) -> Option<u8> {
        let mut st = self.state.lock().unwrap();
        if st.ended {
            return None;
        }
        let st = &mut *st;
        let Some(p) = st.adapter.as_mut() else {
            return Some(if req == PRIVACY_MODE_OFF || req == OFF_AT_HOST { PRIVACY_OFF } else { PRIVACY_UNSUPPORTED });
        };
        // Another size: the real displays come back in between (there must always be one).
        let mut was_dark = false;
        if req != PRIVACY_MODE_DISPLAYS_OFF || st.dark.is_some_and(|d| d != screen) {
            if st.dark.take().is_some() {
                let _ = p.displays_on(true);
                self.dark_active.store(false, SeqCst);
                was_dark = true;
            }
        }
        if req != PRIVACY_MODE_COVER && req != PRIVACY_MODE_DISPLAYS_OFF {
            let here = req == OFF_AT_HOST;
            if st.covered || was_dark {
                p.uncover();
                st.covered = false;
                log(if here { "privacy screen off (shortcut typed here)" } else { "privacy screen off" });
            }
            return Some(if here { PRIVACY_OFF_AT_HOST } else { PRIVACY_OFF });
        }
        if !st.covered {
            let weak = Arc::downgrade(self);
            let hotkey = Box::new(move || {
                if let Some(me) = weak.upgrade() {
                    me.emergency_off();
                }
            });
            match p.cover(st.image.clone(), hotkey) {
                Ok(how) => {
                    log(format!("privacy screen on ({how})"));
                    st.covered = true;
                }
                Err(e) => {
                    log(format!("privacy screen unavailable: {e:#}"));
                    // No displays off without the cover (it holds the shortcut to undo it).
                    return Some(PRIVACY_UNSUPPORTED);
                }
            }
        }
        if req == PRIVACY_MODE_COVER || st.dark.is_some() {
            return Some(if st.dark.is_some() { PRIVACY_DISPLAYS_OFF } else { PRIVACY_ON });
        }
        match p.displays_off(screen, false) {
            Ok(_) => {
                st.dark = Some(screen);
                self.dark_active.store(true, SeqCst);
                Some(PRIVACY_DISPLAYS_OFF)
            }
            Err(e) => {
                // The cover only (the viewer says it fell back).
                log(format!("displays off unavailable: {e:#}"));
                Some(PRIVACY_ON)
            }
        }
    }

    /// A T_PRIVACY_IMAGE chunk: u32 total, u32 offset, bytes (total 0: no picture).
    pub fn image_chunk(&self, r: &mut Reader) {
        let (Some(total), Some(offset)) = (r.u32(), r.u32()) else { return };
        let chunk = r.rest();
        let mut st = self.state.lock().unwrap();
        let done: Option<Option<Vec<u8>>> = if total == 0 {
            st.image_rx = None;
            Some(None)
        } else if total as u64 > PRIVACY_IMAGE_MAX || offset as usize + chunk.len() > total as usize {
            st.image_rx = None;
            None
        } else {
            if offset == 0 {
                st.image_rx = Some((total as usize, Vec::with_capacity((total as usize).min(4 << 20))));
            }
            match st.image_rx.as_mut() {
                Some((want, buf)) if *want == total as usize && buf.len() == offset as usize => {
                    buf.extend_from_slice(chunk);
                    if buf.len() < *want {
                        None
                    } else {
                        let img = st.image_rx.take().unwrap().1;
                        if picture_kind(&img).is_some() {
                            Some(Some(img))
                        } else {
                            log("privacy screen: the viewer sent a picture format this host can't show");
                            None
                        }
                    }
                }
                _ => {
                    st.image_rx = None;
                    None
                }
            }
        };
        if let Some(img) = done {
            st.image = img.clone();
            if st.covered || st.active_handoff.as_ref().is_some_and(|h| h.owns_overlay) {
                if let Some(p) = st.adapter.as_mut() {
                    p.set_image(img);
                }
            }
        }
    }

    /// The session ended: displays back on, cover down, handed-off window restored, then `then`
    /// (which lets the platform's session go).
    pub fn end(self: &Arc<Self>, wait: bool, then: Box<dyn FnOnce() + Send>) {
        self.cancel.store(true, SeqCst);
        self.ending.store(true, SeqCst);
        let tx = self.tx.lock().unwrap().take();
        let mut then = then;
        if let Some(tx) = tx.filter(|_| self.busy.load(SeqCst)) {
            let (done, over) = channel();
            match tx.send(Msg::End((self.clone(), then, done))) {
                Ok(()) => {
                    if wait {
                        let _ = over.recv();
                    }
                    return;
                }
                Err(SendError(Msg::End((_, t, _)))) => then = t,
                Err(_) => unreachable!(),
            }
        }
        self.finish();
        then();
    }

    fn finish(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.ended {
            return;
        }
        st.ended = true;
        // Session termination path: NEVER wait for video thread (link.stopped already exited it).
        if let Some(mut active) = st.active_handoff.take() {
            let dr = if let Some(p) = st.adapter.as_mut() {
                let dr = if active.owns_dark {
                    let r = p.displays_on(false);
                    self.dark_active.store(false, SeqCst);
                    r
                } else if active.headless {
                    DisplayRestore::Headless(p.current_display())
                } else {
                    DisplayRestore::Restored(p.current_display())
                };
                if active.owns_overlay {
                    p.uncover();
                    log("app handoff: privacy cover off (session ended)");
                }
                dr
            } else {
                DisplayRestore::Failed("隐私适配器已释放".into())
            };
            let _ = active.prepared.restore(&dr);
            self.handoff_active.store(false, SeqCst);
            self.set_transition_frozen(false);
        }
        let (dark, covered) = (st.dark.take().is_some(), std::mem::take(&mut st.covered));
        if let Some(p) = st.adapter.as_mut() {
            if dark {
                let _ = p.displays_on(false);
                self.dark_active.store(false, SeqCst);
            }
            if covered || dark {
                p.uncover();
                log("privacy screen off (session ended)");
            }
        }
        st.adapter = None;
        st.handoff = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{ActivationResult, DisplayRect, RestoreResult};
    use std::sync::mpsc::Receiver;
    use std::time::Duration;

    /// Puts the cover up only when the test lets it (a Mac's cover waits for the main thread).
    struct Gated {
        gate: Receiver<()>,
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Privacy for Gated {
        fn cover(&mut self, _: Option<Vec<u8>>, _: Box<dyn Fn() + Send + Sync>) -> anyhow::Result<String> {
            self.seen.lock().unwrap().push("cover going up");
            self.gate.recv()?;
            self.seen.lock().unwrap().push("cover");
            Ok("test".into())
        }
        fn uncover(&mut self) {
            self.seen.lock().unwrap().push("uncover");
        }
        fn set_image(&mut self, _: Option<Vec<u8>>) {}
        fn displays_off(&mut self, _: Option<(u16, u16, u16)>, _: bool) -> anyhow::Result<ActiveDisplay> {
            self.seen.lock().unwrap().push("displays_off");
            Ok(ActiveDisplay { id: 9, device: "VDD".into(), rect: DisplayRect { left: 0, top: 0, right: 1920, bottom: 1080 }, virt: true })
        }
        fn displays_on(&mut self, wait_video: bool) -> DisplayRestore {
            self.seen.lock().unwrap().push(if wait_video { "displays_on(wait)" } else { "displays_on(nowait)" });
            DisplayRestore::Restored(ActiveDisplay { id: 1, device: "MAIN".into(), rect: DisplayRect { left: 0, top: 0, right: 2560, bottom: 1440 }, virt: false })
        }
    }

    struct MockPrepared {
        seen: Arc<Mutex<Vec<&'static str>>>,
        alive: Arc<AtomicBool>,
    }

    impl PreparedApp for MockPrepared {
        fn title(&self) -> &str {
            "TestApp"
        }
        fn activate(&mut self, _display: &ActiveDisplay) -> Result<ActivationResult, String> {
            self.seen.lock().unwrap().push("activate");
            Ok(ActivationResult { title: "TestApp".into(), focused: true, note: String::new() })
        }
        fn is_alive(&self) -> bool {
            self.alive.load(SeqCst)
        }
        fn restore(&mut self, _display: &DisplayRestore) -> RestoreResult {
            self.seen.lock().unwrap().push("restore_window");
            RestoreResult { restored: true, note: String::new() }
        }
    }

    struct MockHandoff {
        seen: Arc<Mutex<Vec<&'static str>>>,
        alive: Arc<AtomicBool>,
    }

    impl AppHandoff for MockHandoff {
        fn list_apps(&mut self) -> Result<Vec<AppEntry>, String> {
            Ok(vec![AppEntry {
                item_id: 1,
                hwnd: 100,
                pid: 42,
                elevation: APP_ELEV_NORMAL,
                flags: APP_F_RESIZABLE,
                title: "TestApp".into(),
                exe: "test.exe".into(),
            }])
        }
        fn prepare(&mut self, _item_id: u64) -> Result<Box<dyn PreparedApp>, String> {
            self.seen.lock().unwrap().push("prepare");
            Ok(Box::new(MockPrepared { seen: self.seen.clone(), alive: self.alive.clone() }))
        }
    }

    fn link() -> Arc<SessionLink> {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let _peer = l.accept().unwrap();
        SessionLink::new(c, 1)
    }

    fn wait_for(seen: &Mutex<Vec<&'static str>>, what: &str) {
        for _ in 0..500 {
            if seen.lock().unwrap().iter().any(|s| *s == what) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("no {what}: {:?}", seen.lock().unwrap());
    }

    #[test]
    fn ending_while_the_cover_goes_up_does_not_wait_where_it_may_not() {
        let (open, gate) = channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let link = link();
        let p = PrivacyCtl::new(Some(Box::new(Gated { gate, seen: seen.clone() })), &link);
        p.request(PRIVACY_MODE_COVER, None);
        wait_for(&seen, "cover going up");
        let s = seen.clone();
        p.end(false, Box::new(move || s.lock().unwrap().push("let go")));
        assert_eq!(*seen.lock().unwrap(), ["cover going up"]);
        open.send(()).unwrap();
        wait_for(&seen, "let go");
        assert_eq!(*seen.lock().unwrap(), ["cover going up", "cover", "uncover", "let go"]);
        p.request(PRIVACY_MODE_COVER, None);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn ending_while_the_cover_goes_up_waits_where_it_may() {
        let (open, gate) = channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let link = link();
        let p = PrivacyCtl::new(Some(Box::new(Gated { gate, seen: seen.clone() })), &link);
        p.request(PRIVACY_MODE_COVER, None);
        wait_for(&seen, "cover going up");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            open.send(()).unwrap();
        });
        let s = seen.clone();
        p.end(true, Box::new(move || s.lock().unwrap().push("let go")));
        assert_eq!(*seen.lock().unwrap(), ["cover going up", "cover", "uncover", "let go"]);
    }

    #[test]
    fn ending_when_idle_is_done_at_once() {
        let (open, gate) = channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let link = link();
        let p = PrivacyCtl::new(Some(Box::new(Gated { gate, seen: seen.clone() })), &link);
        open.send(()).unwrap();
        p.request(PRIVACY_MODE_COVER, None);
        wait_for(&seen, "cover");
        while p.busy.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let s = seen.clone();
        p.end(false, Box::new(move || s.lock().unwrap().push("let go")));
        assert_eq!(*seen.lock().unwrap(), ["cover going up", "cover", "uncover", "let go"]);
    }

    #[test]
    fn handoff_attach_and_session_end_preserve_strict_restore_order() {
        let (open, gate) = channel();
        open.send(()).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let link = link();
        let p = PrivacyCtl::new_full(
            Some(Box::new(Gated { gate, seen: seen.clone() })),
            Some(Box::new(MockHandoff { seen: seen.clone(), alive })),
            None,
            None,
            &link,
        );
        p.app_handoff(AppHandoffReq {
            operation_id: 1,
            action: APP_ACTION_ATTACH,
            item_id: 1,
            privacy_mode: PRIVACY_MODE_DISPLAYS_OFF,
            screen: Some((1920, 1080, 100)),
        });
        wait_for(&seen, "activate");
        assert!(p.is_handoff_active());
        assert!(p.is_dark());
        let s = seen.clone();
        p.end(true, Box::new(move || s.lock().unwrap().push("release_platform")));
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "prepare",
                "cover going up",
                "cover",
                "displays_off",
                "activate",
                "displays_on(nowait)",
                "uncover",
                "restore_window",
                "release_platform",
            ]
        );
        assert!(!p.is_handoff_active());
        assert!(!p.is_dark());
    }

    #[test]
    fn handoff_app_exit_restores_automatically_via_liveness_poll() {
        let (open, gate) = channel();
        open.send(()).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let link = link();
        let p = PrivacyCtl::new_full(
            Some(Box::new(Gated { gate, seen: seen.clone() })),
            Some(Box::new(MockHandoff { seen: seen.clone(), alive: alive.clone() })),
            None,
            None,
            &link,
        );
        p.app_handoff(AppHandoffReq {
            operation_id: 2,
            action: APP_ACTION_ATTACH,
            item_id: 1,
            privacy_mode: PRIVACY_MODE_DISPLAYS_OFF,
            screen: None,
        });
        wait_for(&seen, "activate");
        alive.store(false, SeqCst);
        wait_for(&seen, "restore_window");
        while p.busy.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            *seen.lock().unwrap(),
            ["prepare", "cover going up", "cover", "displays_off", "activate", "displays_on(wait)", "uncover", "restore_window"]
        );
        assert!(!p.is_handoff_active());
    }

    #[test]
    fn handoff_emergency_hotkey_cancels_mid_prepare_without_activating() {
        let (open, gate) = channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let link = link();
        let p = PrivacyCtl::new_full(
            Some(Box::new(Gated { gate, seen: seen.clone() })),
            Some(Box::new(MockHandoff { seen: seen.clone(), alive })),
            None,
            None,
            &link,
        );
        p.app_handoff(AppHandoffReq {
            operation_id: 3,
            action: APP_ACTION_ATTACH,
            item_id: 1,
            privacy_mode: PRIVACY_MODE_DISPLAYS_OFF,
            screen: None,
        });
        wait_for(&seen, "cover going up");
        // User hits Ctrl+Alt+P while cover is going up.
        p.emergency_off();
        open.send(()).unwrap();
        wait_for(&seen, "restore_window");
        while p.busy.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let events = seen.lock().unwrap().clone();
        assert!(!events.contains(&"activate"), "must not activate after cancel: {events:?}");
        assert!(!p.is_handoff_active());
    }
}
