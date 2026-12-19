//! Monitors that idle turned off are woken when a viewer connects, and the monitors and the PC
//! stay on while a session runs. (The Mac host's twin: Power.swift.)
//!
//! A monitor that idle powered off may still be on the desktop (black, so the stream shows
//! nothing until something changes) or, a DisplayPort monitor in deep standby, have dropped off
//! it altogether: with no monitor left there was nothing to capture, and the second session of
//! the day failed to start until someone touched the PC.

use super::log;
use std::time::Duration;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest,
    SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT};

/// REASON_CONTEXT.Version (SystemServices, a feature of its own for one constant).
const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;

/// Keeps the monitors and the PC on until dropped: a power request, listed by
/// `powercfg /requests` with its reason.
pub struct Awake(HANDLE);

// A kernel handle: any thread may clear and close it.
unsafe impl Send for Awake {}
unsafe impl Sync for Awake {}

impl Awake {
    pub fn hold() -> Option<Awake> {
        unsafe {
            let mut why: Vec<u16> = "uulan 正在被远程控制".encode_utf16().chain(std::iter::once(0)).collect();
            let ctx = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(why.as_mut_ptr()) },
            };
            let h = match PowerCreateRequest(&ctx) {
                Ok(h) => h,
                Err(e) => {
                    log(format!("power: can't keep the monitors on: {e}"));
                    return None;
                }
            };
            let _ = PowerSetRequest(h, PowerRequestDisplayRequired);
            let _ = PowerSetRequest(h, PowerRequestSystemRequired);
            Some(Awake(h))
        }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        unsafe {
            let _ = PowerClearRequest(self.0, PowerRequestDisplayRequired);
            let _ = PowerClearRequest(self.0, PowerRequestSystemRequired);
            let _ = CloseHandle(self.0);
        }
    }
}

/// Turns the monitors back on if idle turned them off, the way a touch of the mouse does: an
/// input event that moves nothing, on the input desktop (the lock screen's, if it is up; the
/// system host can reach it, the app's host can't and relies on the execution state).
pub fn wake_monitors() {
    let t = std::thread::Builder::new().name("host-wake".into()).spawn(|| unsafe {
        SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        let mut switched = None;
        if super::system_mode() {
            if let (Ok(input), Ok(own)) = (
                OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0)),
                GetThreadDesktop(GetCurrentThreadId()),
            ) {
                if SetThreadDesktop(input).is_ok() {
                    switched = Some((input, own));
                } else {
                    let _ = CloseDesktop(input);
                }
            }
        }
        let nudge = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: 0 },
            },
        };
        if SendInput(&[nudge], std::mem::size_of::<INPUT>() as i32) == 0 {
            log("power: wake input refused (secure desktop?)");
        }
        if let Some((input, own)) = switched {
            let _ = SetThreadDesktop(own);
            let _ = CloseDesktop(input);
        }
    });
    if let Ok(t) = t {
        let _ = t.join();
    }
}

/// After `wake_monitors`: waits for a monitor to come (back) onto the desktop when none is, up
/// to 5 s (a DisplayPort monitor waking from deep standby takes a few seconds), or 1 s once a
/// wait found nothing (a PC with no monitor at all, or one that stays off) until one shows up.
pub fn wait_for_monitor(have: impl Fn() -> bool) -> Option<Duration> {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    static NONE_LAST_TIME: AtomicBool = AtomicBool::new(false);
    let start = std::time::Instant::now();
    let limit = Duration::from_millis(if NONE_LAST_TIME.load(Relaxed) { 1000 } else { 5000 });
    loop {
        if have() {
            NONE_LAST_TIME.store(false, Relaxed);
            return Some(start.elapsed());
        }
        if start.elapsed() >= limit {
            NONE_LAST_TIME.store(true, Relaxed);
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Enables `SE_SHUTDOWN_NAME` on the current process token for `InitiateSystemShutdownExW`.
unsafe fn enable_shutdown_privilege() -> Result<(), String> {
    use windows::core::w;
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut tok = HANDLE::default();
    OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut tok)
        .map_err(|e| format!("无法打开进程权限令牌：{e}"))?;
    let mut luid = windows::Win32::Foundation::LUID::default();
    let res = LookupPrivilegeValueW(None, w!("SeShutdownPrivilege"), &mut luid);
    if let Err(e) = res {
        let _ = CloseHandle(tok);
        return Err(format!("无法查询关机权限：{e}"));
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
    };
    let adj = AdjustTokenPrivileges(tok, false, Some(&tp), 0, None, None);
    let _ = CloseHandle(tok);
    adj.map_err(|e| format!("无法启用关机权限：{e}"))
}

/// Validates and returns the delayed execution closure for a remote power action.
/// `POWER_LOCK` runs immediately; sleep/hibernate/restart/shutdown are returned as a closure
/// to run after a short delay so the TCP acknowledgement can flush first.
pub fn prepare_power_action(action: u8) -> Result<(&'static str, Option<Box<dyn FnOnce() + Send>>), String> {
    use crate::proto::*;
    use windows::Win32::System::Power::SetSuspendState;
    use windows::Win32::System::Shutdown::{
        InitiateSystemShutdownExW, LockWorkStation, SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_OTHER,
    };

    match action {
        POWER_LOCK => {
            if super::system_mode() {
                super::service::run_as_user("rundll32.exe user32.dll,LockWorkStation")
                    .map_err(|e| format!("锁屏失败：{e}"))?;
            } else {
                unsafe { LockWorkStation() }.map_err(|e| format!("锁屏失败：{e}"))?;
            }
            Ok(("已锁定对方电脑", None))
        }
        POWER_SLEEP => Ok((
            "对方电脑即将进入睡眠",
            Some(Box::new(|| {
                unsafe {
                    let _ = SetSuspendState(false, false, false);
                }
            })),
        )),
        POWER_HIBERNATE => Ok((
            "对方电脑即将进入休眠",
            Some(Box::new(|| {
                unsafe {
                    let _ = SetSuspendState(true, false, false);
                }
            })),
        )),
        POWER_RESTART | POWER_SHUTDOWN => {
            unsafe { enable_shutdown_privilege()? };
            let reboot = action == POWER_RESTART;
            let msg = if reboot { "对方电脑将在 3 秒后重启" } else { "对方电脑将在 3 秒后关机" };
            Ok((
                msg,
                Some(Box::new(move || unsafe {
                    let _ = InitiateSystemShutdownExW(
                        None,
                        None,
                        3,
                        false,
                        reboot,
                        SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
                    );
                })),
            ))
        }
        _ => Err("不支持的电源操作".into()),
    }
}
