//! The system host (a SYSTEM process in the signed-in user's session, started by the uulan
//! service, see service.rs) can see and drive the secure desktop: the lock screen, the sign-in
//! screen and UAC prompts are on the "Winlogon" desktop, everything else on "Default". The
//! threads that capture, inject input and read the cursor move to whichever is the input
//! desktop (a thread can switch only while it owns no windows or hooks; these own none).
//!
//! In the ordinary host (the app running as the user) this does nothing: the user's process
//! may not open the secure desktop.

use std::cell::Cell;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{GENERIC_ALL, HANDLE};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::Threading::GetCurrentThreadId;

thread_local! {
    /// The desktop handle this thread switched to (closed when it switches again).
    static OPENED: Cell<isize> = const { Cell::new(0) };
    static LAST_CHECK: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn name(d: HDESK) -> String {
    let mut buf = [0u16; 64];
    let mut need = 0u32;
    unsafe {
        let _ = GetUserObjectInformationW(
            HANDLE(d.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            (buf.len() * 2) as u32,
            Some(&mut need),
        );
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Moves this thread to the input desktop if it is on another one (system host only).
/// True when it moved.
pub fn follow() -> bool {
    if !super::system_mode() {
        return false;
    }
    unsafe {
        let Ok(input) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0)) else {
            return false;
        };
        let target = name(input);
        if let Ok(cur) = GetThreadDesktop(GetCurrentThreadId()) {
            if name(cur) == target {
                let _ = CloseDesktop(input);
                return false;
            }
        }
        if let Err(e) = SetThreadDesktop(input) {
            let _ = CloseDesktop(input);
            super::log(format!("{}: can't switch to desktop {target}: {e}", thread_name()));
            return false;
        }
        let prev = OPENED.with(|o| o.replace(input.0 as isize));
        if prev != 0 {
            let _ = CloseDesktop(HDESK(prev as *mut _));
        }
        super::log(format!("{}: now on desktop {target}", thread_name()));
        true
    }
}

/// `follow()`, at most once per `every` on this thread.
pub fn follow_every(every: Duration) -> bool {
    if !super::system_mode() {
        return false;
    }
    let now = Instant::now();
    let due = LAST_CHECK.with(|c| {
        let due = c.get().is_none_or(|t| now - t >= every);
        if due {
            c.set(Some(now));
        }
        due
    });
    due && follow()
}

fn thread_name() -> String {
    std::thread::current().name().unwrap_or("thread").to_string()
}

/// Switches to the current input desktop (when in system mode) and returns true only when the
/// active desktop is the signed-in user's ordinary `"Default"` desktop (not lock screen / UAC).
pub fn is_default_user_desktop() -> bool {
    follow();
    unsafe {
        if let Ok(input) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0001)) {
            let n = name(input);
            let _ = CloseDesktop(input);
            return n.eq_ignore_ascii_case("Default");
        }
        if super::system_mode() {
            return false;
        }
        GetThreadDesktop(GetCurrentThreadId())
            .map(|d| name(d).eq_ignore_ascii_case("Default"))
            .unwrap_or(false)
    }
}
