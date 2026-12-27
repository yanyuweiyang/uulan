//! 熄屏 on the Windows host: this PC's monitors show nothing (their outputs are turned off, the way
//! Win+P's 仅第二屏幕 does it) while the session streams a virtual monitor the size of the viewer's
//! screen instead (vdisplay.rs: needs the system service, which installs its driver). The
//! monitors go into standby with no signal; the privacy screen stays up underneath in case one
//! comes back on its own. Ending it puts the layout back as it was.
//!
//! A host that dies with it on leaves that to the next system host: vdisplay::cleanup removes
//! the virtual monitor, and `recover` asks Windows for the layout it keeps for the real monitors.

use super::desktop_icons;
use super::displays::{self, Display};
use super::log;
use super::vdisplay::{self, Spec};
use anyhow::{anyhow, bail, Result};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::POINTL;
use windows::Win32::Graphics::Gdi::{DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID};

#[derive(Clone)]
struct Layout {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

/// The active display paths and their modes.
fn query() -> Result<Layout> {
    unsafe {
        for _ in 0..3 {
            let (mut np, mut nm) = (0u32, 0u32);
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).ok()?;
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let r = QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None);
            // The layout changed between the two calls: again.
            if r == windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            r.ok()?;
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok(Layout { paths, modes });
        }
        bail!("QueryDisplayConfig: the layout keeps changing")
    }
}

fn apply(l: Option<&Layout>, flags: SET_DISPLAY_CONFIG_FLAGS) -> Result<()> {
    let r = unsafe { SetDisplayConfig(l.map(|l| &l.paths[..]), l.map(|l| &l.modes[..]), flags) };
    if r != 0 {
        bail!("SetDisplayConfig: error {r}");
    }
    Ok(())
}

/// Waits up to `d` for `done` to hold for the monitors DXGI lists.
fn wait_for(d: Duration, done: impl Fn(&[Display]) -> bool) -> Option<Vec<Display>> {
    let end = Instant::now() + d;
    loop {
        let all = displays::all();
        if done(&all) {
            return Some(all);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The real monitors are dark while this lives.
pub struct Dark {
    /// The layout to put back (the real monitors, with the virtual one beside them).
    saved: Option<Layout>,
    hold: Option<vdisplay::Hold>,
    icon_snap: Option<PathBuf>,
    _icon_pause: desktop_icons::AutoGuardPause,
}

/// Structured result of restoring physical displays from 熄屏.
pub enum RestoreOutcome {
    Restored(Display),
    OriginalMissing(Display),
    Failed(String),
}

impl Dark {
    /// Turns the real monitors' outputs off, leaving the virtual one (at `spec`) on its own.
    /// Returns it, as Windows lists it once it is the only one.
    pub fn start(spec: Spec) -> Result<(Dark, Display)> {
        // The system host: the display layout is set from the input desktop.
        super::desktop::follow();
        let icon_pause = desktop_icons::pause_auto_guard();
        let icon_snap = desktop_icons::capture_explicit();
        let hold = vdisplay::acquire(spec)?;
        let mut dark = Dark { saved: None, hold: Some(hold), icon_snap, _icon_pause: icon_pause };
        let saved = query()?;
        let mut off = saved.clone();
        let mut kept = 0;
        for p in off.paths.iter_mut() {
            if unsafe { displays::virtual_target(p.targetInfo.adapterId, p.targetInfo.id) } {
                kept += 1;
                // The only monitor left: at the desktop's origin.
                let i = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
                if let Some(m) = off.modes.get_mut(i).filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE) {
                    m.Anonymous.sourceMode.position = POINTL { x: 0, y: 0 };
                }
            } else {
                p.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
                p.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
                p.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            }
        }
        if kept == 0 {
            bail!("虚拟显示器没有出现在显示布局里");
        }
        let real = off.paths.len() - kept;
        if real > 0 {
            let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
            if let Err(e) = apply(Some(&off), flags) {
                // Some drivers want the active paths only.
                log(format!("displays off: {e:#}; trying with the virtual monitor's path alone"));
                off.paths.retain(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0);
                apply(Some(&off), flags).map_err(|e| anyhow!("关不掉实体显示器：{e:#}"))?;
            }
            dark.saved = Some(saved);
            log(format!("displays off: {real} real monitor(s), streaming the virtual monitor"));
        }
        let all = wait_for(Duration::from_secs(5), |all| all.iter().all(|d| d.virt) && !all.is_empty())
            .ok_or_else(|| anyhow!("实体显示器 5 秒内没有关掉"))?;
        let v = all.into_iter().find(|d| d.virt).ok_or_else(|| anyhow!("虚拟显示器不见了"))?;
        Ok((dark, v))
    }

    /// The real monitors back on (and the virtual one gone): returns structured restoration status.
    pub fn end(mut self, home: &Display) -> RestoreOutcome {
        let was_dark = self.saved.is_some();
        if let Err(err) = self.restore_checked() {
            return RestoreOutcome::Failed(err);
        }
        let all = if was_dark {
            wait_for(Duration::from_secs(3), |all| !all.iter().any(|d| d.virt) && all.iter().any(|d| !d.virt))
                .unwrap_or_else(displays::all)
        } else {
            displays::all()
        };
        if let Some(exact) = all.iter().find(|d| d.device == home.device && !d.virt).cloned() {
            RestoreOutcome::Restored(exact)
        } else if let Some(fallback) = displays::choose(&all, home.id) {
            if was_dark && fallback.virt {
                RestoreOutcome::Failed("实体显示器未能恢复上线".into())
            } else if was_dark {
                RestoreOutcome::OriginalMissing(fallback)
            } else {
                RestoreOutcome::Restored(fallback)
            }
        } else {
            RestoreOutcome::Failed("恢复后未检测到任何可用显示器".into())
        }
    }

    fn restore_checked(&mut self) -> std::result::Result<(), String> {
        let mut real_ok = true;
        if let Some(l) = self.saved.take() {
            super::desktop::follow();
            let r = apply(Some(&l), SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES)
                .inspect_err(|e| log(format!("displays back: {e:#}; using the layout Windows keeps")))
                .or_else(|_| apply(None, SDC_APPLY | SDC_USE_DATABASE_CURRENT))
                .inspect_err(|e| log(format!("displays back: {e:#}; extending")))
                .or_else(|_| apply(None, SDC_APPLY | SDC_TOPOLOGY_EXTEND));
            match r {
                Ok(()) => {
                    // Before the virtual monitor goes: confirm a real monitor is actually back.
                    let back = wait_for(Duration::from_secs(5), |all| all.iter().any(|d| !d.virt));
                    if back.is_some() {
                        log("displays back on");
                    } else {
                        log("displays back: no real monitor after 5 s; keeping virtual monitor alive");
                        real_ok = false;
                    }
                }
                Err(e) => {
                    log(format!("displays back: {e:#} (Win+P brings them back)"));
                    real_ok = false;
                }
            }
        }
        if !real_ok {
            return Err("5 秒内未检测到实体显示器恢复".into());
        }
        if let Some(h) = self.hold.take() {
            h.release_now();
        }
        if let Some(snap) = self.icon_snap.take() {
            desktop_icons::schedule_restore_explicit(snap);
        }
        Ok(())
    }

    fn restore(&mut self) {
        let _ = self.restore_checked();
    }
}

impl Drop for Dark {
    fn drop(&mut self) {
        self.restore();
    }
}

/// The system host starting after one that may have died with 熄屏 on (vdisplay::cleanup just
/// removed the virtual monitor it left): if no real monitor is on, Windows' own layout for them.
pub fn recover() {
    if wait_for(Duration::from_secs(3), |all| all.iter().any(|d| !d.virt)).is_some() {
        return;
    }
    super::desktop::follow();
    let r = apply(None, SDC_APPLY | SDC_USE_DATABASE_CURRENT)
        .or_else(|_| apply(None, SDC_APPLY | SDC_TOPOLOGY_EXTEND));
    match r {
        Ok(()) => log("displays: none on after the virtual monitor went, put Windows' layout back"),
        Err(e) => log(format!("displays: none on, and {e:#}")),
    }
}
