//! Desktop icon layout protection using official Windows Shell COM APIs
//! (`IShellWindows` -> `IServiceProvider` -> `IShellBrowser` -> `IFolderView` / `IFolderView2`).
//! Zero injection into `explorer.exe`.
//!
//! When running as the SYSTEM service (`--system-host`), Shell COM cannot see the signed-in user's
//! desktop icons directly; instead we invoke short-lived child processes in the console user's
//! session (`--desktop-icons-snapshot <path>` / `--desktop-icons-restore <path>`), storing the
//! temporary JSON file inside `super::user_stage()`.

use super::log;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use windows::core::{Interface, VARIANT};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IServiceProvider, CLSCTX_LOCAL_SERVER,
};
use windows::Win32::UI::Shell::Common::{ITEMIDLIST, STRRET};
use windows::Win32::UI::Shell::{
    IFolderView, IFolderView2, IShellBrowser, IShellFolder, IShellWindows, ShellWindows,
    StrRetToBufW, CSIDL_DESKTOP, FWF_AUTOARRANGE, SHGDN_FORPARSING, SID_STopLevelBrowser,
    SVGIO_ALLVIEW, SVSI_POSITIONITEM, SWC_DESKTOP, SWFO_NEEDDISPATCH,
};

pub const SNAPSHOT_ARG: &str = "--desktop-icons-snapshot";
pub const RESTORE_ARG: &str = "--desktop-icons-restore";

const RESTORE_DELAY: Duration = Duration::from_millis(1200);

static AUTO_GUARD_PAUSED: AtomicUsize = AtomicUsize::new(0);
static RESTORE_GEN: AtomicU64 = AtomicU64::new(0);
static AUTO_SNAP: Mutex<Option<PathBuf>> = Mutex::new(None);
static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct IconPos {
    name: String,
    x: i32,
    y: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    items: Vec<IconPos>,
}

/// Ref-counted pause guard held by `display_off::Dark` so inner `vdisplay` calls don't clobber
/// the physical desktop icon snapshot taken before displays were turned off.
pub struct AutoGuardPause;

impl Drop for AutoGuardPause {
    fn drop(&mut self) {
        AUTO_GUARD_PAUSED.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn pause_auto_guard() -> AutoGuardPause {
    AUTO_GUARD_PAUSED.fetch_add(1, Ordering::AcqRel);
    // Cancel any delayed auto-restore queued before this transition took ownership.
    RESTORE_GEN.fetch_add(1, Ordering::AcqRel);
    *AUTO_SNAP.lock().unwrap() = None;
    AutoGuardPause
}

fn next_snapshot_path() -> PathBuf {
    let dir = super::user_stage();
    let _ = std::fs::create_dir_all(&dir);
    let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("desktop-icons-{}-{seq}.json", std::process::id()))
}

unsafe fn item_name(folder: &IShellFolder, pidl: *const ITEMIDLIST) -> Option<String> {
    let mut strret = STRRET::default();
    folder.GetDisplayNameOf(pidl, SHGDN_FORPARSING, &mut strret).ok()?;
    let mut buf = [0u16; 1024];
    StrRetToBufW(&mut strret, Some(pidl), &mut buf).ok()?;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

unsafe fn open_desktop_folder_view() -> Result<(IFolderView, IShellFolder)> {
    let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)
        .context("CoCreateInstance(ShellWindows)")?;
    let loc = VARIANT::from(CSIDL_DESKTOP as i32);
    let empty = VARIANT::default();
    let mut hwnd = 0i32;
    let disp = windows
        .FindWindowSW(&loc, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)
        .context("IShellWindows::FindWindowSW(SWC_DESKTOP)")?;
    let sp: IServiceProvider = disp.cast().context("cast IServiceProvider")?;
    let browser: IShellBrowser = sp
        .QueryService(&SID_STopLevelBrowser)
        .context("QueryService(SID_STopLevelBrowser)")?;
    let view = browser
        .QueryActiveShellView()
        .context("QueryActiveShellView")?;
    let fv: IFolderView = view.cast().context("cast IFolderView")?;
    let folder: IShellFolder = fv.GetFolder().context("IFolderView::GetFolder")?;
    Ok((fv, folder))
}

/// Snapshots the current user's desktop icons into `path` (JSON). Skips cleanly if Auto-Arrange is on.
pub fn snapshot_to_file(path: &Path) -> Result<usize> {
    let _com = crate::win::ComGuard::init_sta();
    unsafe {
        let (fv, folder) = open_desktop_folder_view()?;
        if let Ok(fv2) = fv.cast::<IFolderView2>() {
            if fv2.GetCurrentFolderFlags().unwrap_or(0) & FWF_AUTOARRANGE.0 as u32 != 0 {
                return Ok(0);
            }
        }
        let count = fv.ItemCount(SVGIO_ALLVIEW).context("IFolderView::ItemCount")?;
        let mut items = Vec::with_capacity(count.max(0) as usize);
        for i in 0..count {
            let Ok(pidl) = fv.Item(i) else { continue };
            if pidl.is_null() {
                continue;
            }
            if let (Some(name), Ok(pt)) = (item_name(&folder, pidl), fv.GetItemPosition(pidl)) {
                items.push(IconPos { name, x: pt.x, y: pt.y });
            }
            CoTaskMemFree(Some(pidl as *const _));
        }
        let n = items.len();
        let data = serde_json::to_vec(&Snapshot { items })?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &data)?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e
        })?;
        Ok(n)
    }
}

/// Restores desktop icon positions from `path`. Skips cleanly if Auto-Arrange is on or file missing.
pub fn restore_from_file(path: &Path) -> Result<usize> {
    let Ok(bytes) = std::fs::read(path) else { return Ok(0) };
    let snap: Snapshot = serde_json::from_slice(&bytes).context("parse icon snapshot")?;
    if snap.items.is_empty() {
        return Ok(0);
    }
    let map: HashMap<String, POINT> = snap
        .items
        .into_iter()
        .map(|it| (it.name, POINT { x: it.x, y: it.y }))
        .collect();
    let _com = crate::win::ComGuard::init_sta();
    unsafe {
        let (fv, folder) = open_desktop_folder_view()?;
        if let Ok(fv2) = fv.cast::<IFolderView2>() {
            if fv2.GetCurrentFolderFlags().unwrap_or(0) & FWF_AUTOARRANGE.0 as u32 != 0 {
                return Ok(0);
            }
        }
        let count = fv.ItemCount(SVGIO_ALLVIEW).context("IFolderView::ItemCount")?;
        let mut owned_pidls: Vec<*mut ITEMIDLIST> = Vec::new();
        let mut pidl_ptrs: Vec<*const ITEMIDLIST> = Vec::new();
        let mut points: Vec<POINT> = Vec::new();
        for i in 0..count {
            let Ok(pidl) = fv.Item(i) else { continue };
            if pidl.is_null() {
                continue;
            }
            if let Some(pt) = item_name(&folder, pidl).and_then(|n| map.get(&n).copied()) {
                owned_pidls.push(pidl);
                pidl_ptrs.push(pidl as *const _);
                points.push(pt);
            } else {
                CoTaskMemFree(Some(pidl as *const _));
            }
        }
        let applied = pidl_ptrs.len();
        let res = if applied > 0 {
            fv.SelectAndPositionItems(
                applied as u32,
                pidl_ptrs.as_ptr(),
                Some(points.as_ptr()),
                SVSI_POSITIONITEM.0 as u32,
            )
            .context("IFolderView::SelectAndPositionItems")
        } else {
            Ok(())
        };
        for pidl in owned_pidls {
            CoTaskMemFree(Some(pidl as *const _));
        }
        res?;
        Ok(applied)
    }
}

/// CLI helper (`uulan.exe --desktop-icons-snapshot <path>`).
pub fn cli_snapshot(args: &[String]) -> Result<()> {
    let path = args.first().ok_or_else(|| anyhow!("missing snapshot path"))?;
    let n = snapshot_to_file(Path::new(path))?;
    println!("{n}");
    Ok(())
}

/// CLI helper (`uulan.exe --desktop-icons-restore <path>`).
pub fn cli_restore(args: &[String]) -> Result<()> {
    let path = args.first().ok_or_else(|| anyhow!("missing snapshot path"))?;
    let n = restore_from_file(Path::new(path))?;
    println!("{n}");
    Ok(())
}

/// Captures a snapshot (delegating to the console user session in SYSTEM mode).
pub fn capture_explicit() -> Option<PathBuf> {
    let path = next_snapshot_path();
    let res = if super::system_mode() {
        let p = path.to_string_lossy().into_owned();
        super::service::output_as_user(&[SNAPSHOT_ARG, &p], Duration::from_secs(5))
            .map(|out| String::from_utf8_lossy(&out).trim().parse::<usize>().unwrap_or(0))
    } else {
        snapshot_to_file(&path)
    };
    match res {
        Ok(0) => {
            let _ = std::fs::remove_file(&path);
            None
        }
        Ok(n) => {
            log(format!("desktop icons: captured {n} positions"));
            Some(path)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            log(format!("desktop icons: snapshot skipped ({e:#})"));
            None
        }
    }
}

/// Schedules restoring `path` after Explorer settles following a display topology change.
pub fn schedule_restore_explicit(path: PathBuf) {
    let gen = RESTORE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = std::thread::Builder::new()
        .name("desktop-icons-restore".into())
        .spawn(move || {
            std::thread::sleep(RESTORE_DELAY);
            if RESTORE_GEN.load(Ordering::Acquire) != gen {
                let _ = std::fs::remove_file(&path);
                return;
            }
            let res = if super::system_mode() {
                let p = path.to_string_lossy().into_owned();
                super::service::output_as_user(&[RESTORE_ARG, &p], Duration::from_secs(5))
                    .map(|out| String::from_utf8_lossy(&out).trim().parse::<usize>().unwrap_or(0))
            } else {
                restore_from_file(&path)
            };
            match res {
                Ok(n) => log(format!("desktop icons: restored {n} positions")),
                Err(e) => log(format!("desktop icons: restore skipped ({e:#})")),
            }
            let _ = std::fs::remove_file(&path);
        });
}

/// Used automatically by standalone `vdisplay` sessions when not paused by `display_off::Dark`.
pub fn auto_capture() {
    if AUTO_GUARD_PAUSED.load(Ordering::Acquire) > 0 {
        return;
    }
    RESTORE_GEN.fetch_add(1, Ordering::AcqRel);
    if let Some(p) = capture_explicit() {
        if let Some(old) = AUTO_SNAP.lock().unwrap().replace(p) {
            let _ = std::fs::remove_file(old);
        }
    }
}

pub fn auto_restore() {
    if AUTO_GUARD_PAUSED.load(Ordering::Acquire) > 0 {
        return;
    }
    if let Some(p) = AUTO_SNAP.lock().unwrap().take() {
        schedule_restore_explicit(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_json_roundtrip() {
        let s = Snapshot {
            items: vec![
                IconPos { name: "C:\\Users\\Demo\\Desktop\\notes.txt".into(), x: 120, y: 240 },
                IconPos { name: "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}".into(), x: 0, y: 0 },
            ],
        };
        let bytes = serde_json::to_vec(&s).unwrap();
        let back: Snapshot = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn auto_guard_pause_nests_cleanly() {
        let before = AUTO_GUARD_PAUSED.load(Ordering::Acquire);
        {
            let _g1 = pause_auto_guard();
            assert_eq!(AUTO_GUARD_PAUSED.load(Ordering::Acquire), before + 1);
            {
                let _g2 = pause_auto_guard();
                assert_eq!(AUTO_GUARD_PAUSED.load(Ordering::Acquire), before + 2);
            }
            assert_eq!(AUTO_GUARD_PAUSED.load(Ordering::Acquire), before + 1);
        }
        assert_eq!(AUTO_GUARD_PAUSED.load(Ordering::Acquire), before);
    }
}
