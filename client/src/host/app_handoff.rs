//! Windows single-app handoff adapter: enumerates visible top-level windows on the logged-in
//! user's Default desktop, binds each candidate to a composite `WindowIdentity` (preventing HWND
//! reuse bugs), persists an atomic crash-recovery snapshot before display topology changes,
//! positions/focuses the window onto the active capture display, and restores it cleanly by branch
//! (Normal / Maximized / Minimized / Missing Monitor) once physical displays return.

use super::log;
use crate::proto::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use uulan_host_core::{ActivationResult, ActiveDisplay, AppHandoff, DisplayRestore, PreparedApp, RestoreResult};
use windows::Win32::Foundation::{BOOL, CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

static NEXT_ITEM_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WindowIdentity {
    pub hwnd: u64,
    pub pid: u32,
    pub process_created_at: u64,
    pub thread_id: u32,
    pub session_id: u32,
    pub class_name: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SerRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl From<RECT> for SerRect {
    fn from(r: RECT) -> Self {
        Self { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

impl From<SerRect> for RECT {
    fn from(r: SerRect) -> Self {
        RECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PlacementData {
    flags: u32,
    show_cmd: u32,
    normal: SerRect,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AppSnapshot {
    version: u32,
    stage: String,
    identity: WindowIdentity,
    title: String,
    resizable: bool,
    placement: PlacementData,
    window_rect: SerRect,
    monitor_rect: SerRect,
    work_rect: SerRect,
    monitor_device: String,
    dpi: u32,
    was_maximized: bool,
    was_minimized: bool,
    was_topmost: bool,
}

fn recovery_path() -> PathBuf {
    let base = if super::system_mode() {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("uulan")
    } else {
        crate::config::data_dir().unwrap_or_else(|| std::env::temp_dir().join("uulan"))
    };
    base.join("handoff-recovery.json")
}

fn persist_snapshot(snap: &AppSnapshot) {
    let path = recovery_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    match serde_json::to_vec_pretty(snap) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(&tmp, &bytes) {
                log(format!("app handoff: write recovery tmp failed: {e}"));
                return;
            }
            if let Err(e) = std::fs::rename(&tmp, &path) {
                // On Windows rename fails if destination exists; fall back to remove + rename.
                let _ = std::fs::remove_file(&path);
                if let Err(e2) = std::fs::rename(&tmp, &path) {
                    log(format!("app handoff: persist recovery failed ({e} / {e2})"));
                }
            }
        }
        Err(e) => log(format!("app handoff: serialize recovery failed: {e}")),
    }
}

fn clear_snapshot() {
    let path = recovery_path();
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("json.tmp"));
}

fn current_session_id() -> u32 {
    let mut sid = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut sid);
    }
    sid
}

fn process_creation_time(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut create, mut exit, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let ok = GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(h);
        ok.then_some(((create.dwHighDateTime as u64) << 32) | (create.dwLowDateTime as u64))
    }
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize]).trim().to_string()
}

fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn build_identity(hwnd: HWND) -> Option<WindowIdentity> {
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0u32;
        let thread_id = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || thread_id == 0 {
            return None;
        }
        let mut sid = 0u32;
        let _ = ProcessIdToSessionId(pid, &mut sid);
        let process_created_at = process_creation_time(pid).unwrap_or(0);
        Some(WindowIdentity {
            hwnd: hwnd.0 as usize as u64,
            pid,
            process_created_at,
            thread_id,
            session_id: sid,
            class_name: window_class(hwnd),
        })
    }
}

fn verify_identity(id: &WindowIdentity) -> bool {
    let hwnd = HWND(id.hwnd as usize as *mut _);
    let Some(now) = build_identity(hwnd) else {
        return false;
    };
    now.pid == id.pid
        && now.thread_id == id.thread_id
        && now.session_id == id.session_id
        && now.class_name == id.class_name
        && (id.process_created_at == 0 || now.process_created_at == id.process_created_at)
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

fn is_excluded_class(class: &str) -> bool {
    matches!(
        class,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "ForegroundStaging"
            | "ApplicationManager_DesktopShellWindow"
            | "uulan.privacy"
            | "uulan.hud"
    )
}

fn query_monitor_info(hwnd: HWND) -> (String, RECT, RECT) {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
            let end = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
            let dev = String::from_utf16_lossy(&mi.szDevice[..end]);
            return (dev, mi.monitorInfo.rcMonitor, mi.monitorInfo.rcWork);
        }
        (String::new(), RECT::default(), RECT::default())
    }
}

struct MonArea {
    device: String,
    work: RECT,
    primary: bool,
}

fn all_monitor_areas() -> Vec<MonArea> {
    unsafe extern "system" fn cb(hmon: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let out = &mut *(data.0 as *mut Vec<MonArea>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
            let end = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
            out.push(MonArea {
                device: String::from_utf16_lossy(&mi.szDevice[..end]),
                work: mi.monitorInfo.rcWork,
                primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        BOOL(1)
    }
    let mut out = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(HDC::default(), None, Some(cb), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

fn clamp_rect_into(r: RECT, bounds: RECT) -> RECT {
    let bw = (bounds.right - bounds.left).max(200);
    let bh = (bounds.bottom - bounds.top).max(150);
    let w = (r.right - r.left).clamp(160, bw);
    let h = (r.bottom - r.top).clamp(120, bh);
    let left = r.left.clamp(bounds.left, bounds.right - w);
    let top = r.top.clamp(bounds.top, bounds.bottom - h);
    RECT { left, top, right: left + w, bottom: top + h }
}

fn ensure_user_desktop() -> Result<(), String> {
    if !super::desktop::is_default_user_desktop() {
        return Err("被控端当前处于锁屏或 UAC 安全桌面，暂不可进行应用接力".into());
    }
    Ok(())
}

fn capture_snapshot(id: &WindowIdentity) -> Result<AppSnapshot, String> {
    let hwnd = HWND(id.hwnd as usize as *mut _);
    unsafe {
        let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if GetWindowPlacement(hwnd, &mut wp).is_err() {
            return Err("无法读取目标窗口位置快照".into());
        }
        let mut wr = RECT::default();
        let _ = GetWindowRect(hwnd, &mut wr);
        let (monitor_device, monitor_rect, work_rect) = query_monitor_info(hwnd);
        let dpi = GetDpiForWindow(hwnd);
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let was_minimized = IsIconic(hwnd).as_bool() || wp.showCmd == SW_SHOWMINIMIZED.0 as u32;
        let was_maximized = IsZoomed(hwnd).as_bool() || wp.showCmd == SW_SHOWMAXIMIZED.0 as u32;
        let was_topmost = (ex_style & WS_EX_TOPMOST.0) != 0;
        let resizable = (style & WS_THICKFRAME.0) != 0;
        Ok(AppSnapshot {
            version: 1,
            stage: "Prepared".into(),
            identity: id.clone(),
            title: window_text(hwnd),
            resizable,
            placement: PlacementData {
                flags: wp.flags.0,
                show_cmd: wp.showCmd,
                normal: wp.rcNormalPosition.into(),
            },
            window_rect: wr.into(),
            monitor_rect: monitor_rect.into(),
            work_rect: work_rect.into(),
            monitor_device,
            dpi,
            was_maximized,
            was_minimized,
            was_topmost,
        })
    }
}

fn restore_from_snapshot(snap: &mut AppSnapshot, display: Option<&DisplayRestore>) -> RestoreResult {
    if !super::desktop::is_default_user_desktop() {
        return RestoreResult { restored: false, note: "当前处于安全桌面，稍后将尝试恢复窗口".into() };
    }
    if !verify_identity(&snap.identity) {
        clear_snapshot();
        return RestoreResult { restored: true, note: String::new() };
    }
    if let Some(DisplayRestore::Failed(err)) = display {
        return RestoreResult { restored: false, note: format!("实体显示器恢复失败（{err}），已保留窗口恢复记录") };
    }

    snap.stage = "Restoring".into();
    persist_snapshot(snap);

    let hwnd = HWND(snap.identity.hwnd as usize as *mut _);
    let monitors = all_monitor_areas();
    let orig_present = !snap.monitor_device.is_empty() && monitors.iter().any(|m| m.device == snap.monitor_device);
    let fallback_work = monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .map(|m| m.work)
        .unwrap_or(RECT { left: 0, top: 0, right: 1280, bottom: 720 });

    let mut normal_rect: RECT = snap.placement.normal.into();
    let mut degraded_note = String::new();
    if !orig_present {
        normal_rect = clamp_rect_into(normal_rect, fallback_work);
        degraded_note = "原显示器已断开，窗口已安全归位到当前主屏".into();
    }

    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return RestoreResult { restored: false, note: "目标应用无响应，暂未能归位窗口".into() };
        }
        let wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            flags: WINDOWPLACEMENT_FLAGS(snap.placement.flags),
            showCmd: if snap.was_minimized {
                SW_SHOWMINNOACTIVE.0 as u32
            } else if snap.was_maximized {
                SW_SHOWMAXIMIZED.0 as u32
            } else {
                SW_SHOWNORMAL.0 as u32
            },
            ptMinPosition: POINT::default(),
            ptMaxPosition: POINT::default(),
            rcNormalPosition: normal_rect,
        };

        // Branch restoration so maximized / minimized flags are never clobbered by a blind SetWindowPos.
        if snap.was_minimized {
            let _ = SetWindowPlacement(hwnd, &wp);
        } else if snap.was_maximized {
            // First place the normal rect on the target monitor, then restore maximized state.
            let mut norm_wp = wp;
            norm_wp.showCmd = SW_SHOWNORMAL.0 as u32;
            let _ = SetWindowPlacement(hwnd, &norm_wp);
            let _ = SetWindowPlacement(hwnd, &wp);
        } else {
            let _ = SetWindowPlacement(hwnd, &wp);
            // Compensate only if actual screen rect drifted noticeably (e.g. DPI or work-area offset).
            if orig_present {
                let target: RECT = snap.window_rect.into();
                let mut cur = RECT::default();
                if GetWindowRect(hwnd, &mut cur).is_ok() {
                    let drift = (cur.left - target.left).abs()
                        + (cur.top - target.top).abs()
                        + (cur.right - target.right).abs()
                        + (cur.bottom - target.bottom).abs();
                    if drift > 8 {
                        let z = if snap.was_topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
                        let _ = SetWindowPos(
                            hwnd,
                            z,
                            target.left,
                            target.top,
                            (target.right - target.left).max(160),
                            (target.bottom - target.top).max(120),
                            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
                        );
                    }
                }
            }
        }
        // Ensure we never leave a non-topmost window stuck TOPMOST.
        if !snap.was_topmost {
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
            );
        }
    }

    snap.stage = "Completed".into();
    clear_snapshot();
    RestoreResult { restored: true, note: degraded_note }
}

/// Startup recovery hook: if an earlier host crashed mid-handoff, restore any still-valid window
/// after displays are back and remove the stale recovery record.
pub(crate) fn recover_pending() {
    let path = recovery_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut snap) = serde_json::from_slice::<AppSnapshot>(&bytes) else {
        clear_snapshot();
        return;
    };
    if snap.stage == "Completed" {
        clear_snapshot();
        return;
    }
    if snap.identity.session_id != 0 && snap.identity.session_id != current_session_id() {
        return;
    }
    log(format!("app handoff: recovering interrupted session window {:?}", snap.title));
    let res = restore_from_snapshot(&mut snap, None);
    log(format!("app handoff: recovery result restored={} note={:?}", res.restored, res.note));
}

struct WinPreparedApp {
    snap: AppSnapshot,
}

impl PreparedApp for WinPreparedApp {
    fn title(&self) -> &str {
        &self.snap.title
    }

    fn activate(&mut self, display: &ActiveDisplay) -> Result<ActivationResult, String> {
        ensure_user_desktop()?;
        if !verify_identity(&self.snap.identity) {
            clear_snapshot();
            return Err("目标应用窗口已关闭或已失效".into());
        }
        let hwnd = HWND(self.snap.identity.hwnd as usize as *mut _);
        unsafe {
            if IsHungAppWindow(hwnd).as_bool() {
                return Err("目标应用当前无响应，已取消接力".into());
            }
            self.snap.stage = "DisplayChanging".into();
            persist_snapshot(&self.snap);

            let dx = display.rect.left;
            let dy = display.rect.top;
            let dw = (display.rect.right - display.rect.left).max(320);
            let dh = (display.rect.bottom - display.rect.top).max(240);

            if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                std::thread::sleep(std::time::Duration::from_millis(60));
            }

            if self.snap.resizable {
                // Fill the full active capture monitor rect (covering secondary/virtual taskbar)
                // without mutating permanent HWND_TOPMOST ownership.
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    dx,
                    dy,
                    dw,
                    dh,
                    SWP_NOOWNERZORDER | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS,
                );
            } else {
                let mut wr = RECT::default();
                let _ = GetWindowRect(hwnd, &mut wr);
                let w = (wr.right - wr.left).max(160);
                let h = (wr.bottom - wr.top).max(120);
                let cx = dx + ((dw - w) / 2).max(0);
                let cy = dy + ((dh - h) / 2).max(0);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    cx,
                    cy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS,
                );
            }

            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetForegroundWindow(hwnd);
            std::thread::sleep(std::time::Duration::from_millis(30));
            let focused = GetForegroundWindow() == hwnd;

            self.snap.stage = "WindowMoved".into();
            let live_title = window_text(hwnd);
            if !live_title.is_empty() {
                self.snap.title = live_title;
            }
            persist_snapshot(&self.snap);

            let note = if !self.snap.resizable {
                "该应用为固定尺寸窗口，已居中显示在接力画面中".into()
            } else if !focused {
                "窗口已移至接力画面，点击画面即可聚焦输入".into()
            } else {
                String::new()
            };
            Ok(ActivationResult { title: self.snap.title.clone(), focused, note })
        }
    }

    fn is_alive(&self) -> bool {
        if !super::desktop::is_default_user_desktop() {
            // Do not falsely treat a transient lock/UAC desktop switch as app exit.
            return true;
        }
        verify_identity(&self.snap.identity)
    }

    fn restore(&mut self, display: &DisplayRestore) -> RestoreResult {
        restore_from_snapshot(&mut self.snap, Some(display))
    }
}

pub(crate) struct WinAppHandoff {
    items: HashMap<u64, WindowIdentity>,
}

impl WinAppHandoff {
    pub fn new() -> Self {
        Self { items: HashMap::new() }
    }
}

impl AppHandoff for WinAppHandoff {
    fn list_apps(&mut self) -> Result<Vec<AppEntry>, String> {
        ensure_user_desktop()?;
        let self_pid = unsafe { GetCurrentProcessId() };
        let my_sid = current_session_id();

        struct Collect {
            self_pid: u32,
            my_sid: u32,
            entries: Vec<(AppEntry, WindowIdentity)>,
        }

        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut Collect);
            if ctx.entries.len() >= APP_LIST_MAX_ITEMS {
                return BOOL(0);
            }
            if !IsWindowVisible(hwnd).as_bool() || is_cloaked(hwnd) {
                return BOOL(1);
            }
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
                return BOOL(1);
            }
            // Skip owned auxiliary popups unless explicitly marked as an app window.
            let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
            if !owner.0.is_null() && (ex_style & WS_EX_APPWINDOW.0) == 0 {
                return BOOL(1);
            }
            let title = window_text(hwnd);
            if title.is_empty() {
                return BOOL(1);
            }
            let Some(id) = build_identity(hwnd) else {
                return BOOL(1);
            };
            if id.pid == ctx.self_pid || is_excluded_class(&id.class_name) {
                return BOOL(1);
            }
            if ctx.my_sid != 0 && id.session_id != 0 && id.session_id != ctx.my_sid {
                return BOOL(1);
            }
            if !IsIconic(hwnd).as_bool() {
                let mut r = RECT::default();
                if GetWindowRect(hwnd, &mut r).is_err() || r.right - r.left < 60 || r.bottom - r.top < 40 {
                    return BOOL(1);
                }
            }
            let elevation = match super::input::process_elevated(id.pid) {
                Some(false) => APP_ELEV_NORMAL,
                Some(true) => APP_ELEV_ELEVATED,
                None => APP_ELEV_UNKNOWN,
            };
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let flags = if (style & WS_THICKFRAME.0) != 0 { APP_F_RESIZABLE } else { 0 };
            let exe = super::input::process_name(id.pid);
            let item_id = NEXT_ITEM_ID.fetch_add(1, Relaxed);
            let entry = AppEntry {
                item_id,
                hwnd: id.hwnd,
                pid: id.pid,
                elevation,
                flags,
                title,
                exe,
            };
            ctx.entries.push((entry, id));
            BOOL(1)
        }

        let mut collect = Collect { self_pid, my_sid, entries: Vec::new() };
        unsafe {
            let _ = EnumWindows(Some(enum_cb), LPARAM(&mut collect as *mut _ as isize));
        }
        self.items.clear();
        let mut out = Vec::with_capacity(collect.entries.len());
        for (entry, id) in collect.entries {
            self.items.insert(entry.item_id, id);
            out.push(entry);
        }
        Ok(out)
    }

    fn prepare(&mut self, item_id: u64) -> Result<Box<dyn PreparedApp>, String> {
        ensure_user_desktop()?;
        let Some(id) = self.items.get(&item_id).cloned() else {
            return Err("所选应用条目已过期，请刷新列表后重试".into());
        };
        if !verify_identity(&id) {
            return Err("所选应用窗口已关闭或已变化，请刷新列表后重试".into());
        }
        if !super::input::self_elevated() && super::input::process_elevated(id.pid) != Some(false) {
            return Err("该应用以管理员权限运行，请以系统服务或管理员身份运行被控端 uulan 后再接力".into());
        }
        let snap = capture_snapshot(&id)?;
        persist_snapshot(&snap);
        Ok(Box::new(WinPreparedApp { snap }))
    }
}
