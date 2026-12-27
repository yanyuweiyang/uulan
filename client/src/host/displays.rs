//! This PC's monitors, as the DXGI outputs Desktop Duplication captures.

use crate::proto::DisplayInfo;
use std::collections::HashMap;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::*;

#[derive(Clone, Debug)]
pub struct Display {
    /// N of `\\.\DISPLAYN`: stable while the monitor stays plugged in.
    pub id: u32,
    pub name: String,
    /// GDI device name, `\\.\DISPLAYN`.
    pub device: String,
    /// Desktop coordinates in physical pixels.
    pub rect: RECT,
    pub main: bool,
    pub vendor: u32,
    pub adapter: String,
    /// A Virtual Display Driver monitor (vdisplay.rs): no screen anyone looks at here.
    pub virt: bool,
}

impl Display {
    pub fn width(&self) -> u32 {
        (self.rect.right - self.rect.left).max(0) as u32
    }
    pub fn height(&self) -> u32 {
        (self.rect.bottom - self.rect.top).max(0) as u32
    }
}

fn wide(s: &[u16]) -> String {
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..n])
}

/// Every attached output of every hardware adapter, sorted by id.
pub fn all() -> Vec<Display> {
    let names = unsafe { friendly_names() };
    let mut out = Vec::new();
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        for a in 0.. {
            let Ok(ad) = f.EnumAdapters1(a) else { break };
            let Ok(desc) = ad.GetDesc1() else { continue };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            for o in 0.. {
                let Ok(output) = ad.EnumOutputs(o) else { break };
                let Ok(d) = output.GetDesc() else { continue };
                if !d.AttachedToDesktop.as_bool() {
                    continue;
                }
                let device = wide(&d.DeviceName);
                let digits: String = device.chars().rev().take_while(|c| c.is_ascii_digit()).collect();
                let id = digits.chars().rev().collect::<String>().parse().unwrap_or(out.len() as u32 + 1);
                let rect = d.DesktopCoordinates;
                out.push(Display {
                    id,
                    name: match names.get(&device) {
                        Some((_, true)) => "uulan 虚拟显示器".into(),
                        Some((n, false)) if !n.is_empty() => n.clone(),
                        _ => format!("显示器 {id}"),
                    },
                    virt: names.get(&device).is_some_and(|n| n.1),
                    device,
                    rect,
                    main: rect.left == 0 && rect.top == 0,
                    vendor: desc.VendorId,
                    adapter: wide(&desc.Description),
                });
            }
        }
    }
    out.sort_by_key(|d| d.id);
    out
}

pub fn infos(v: &[Display]) -> Vec<DisplayInfo> {
    v.iter()
        .map(|d| DisplayInfo {
            id: d.id,
            width: d.width().min(65535) as u16,
            height: d.height().min(65535) as u16,
            main: d.main,
            name: d.name.clone(),
        })
        .collect()
}

/// The display a viewer asked for, else the main one, else the first.
pub fn choose(v: &[Display], id: u32) -> Option<Display> {
    v.iter().find(|d| d.id == id).or_else(|| v.iter().find(|d| d.main)).or(v.first()).cloned()
}

/// Finds the adapter and output of `d` again (COM objects stay on the thread that uses them).
pub fn open(d: &Display) -> Option<(IDXGIAdapter1, IDXGIOutput1)> {
    unsafe {
        let f = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        for a in 0.. {
            let ad = f.EnumAdapters1(a).ok()?;
            for o in 0.. {
                let Ok(output) = ad.EnumOutputs(o) else { break };
                let Ok(desc) = output.GetDesc() else { continue };
                if wide(&desc.DeviceName) == d.device {
                    return Some((ad, windows::core::Interface::cast(&output).ok()?));
                }
            }
        }
        None
    }
}

/// The monitor on target `id` of adapter `adapter` (a display config path's target) is a
/// virtual display managed by uulan (SudoVDA).
pub unsafe fn virtual_target(adapter: windows::Win32::Foundation::LUID, id: u32) -> bool {
    if super::vdisplay::is_managed_target(adapter, id) {
        return true;
    }
    use windows::Win32::Devices::Display::*;
    let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    tgt.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
    tgt.header.adapterId = adapter;
    tgt.header.id = id;
    DisplayConfigGetDeviceInfo(&mut tgt.header) == 0
        && is_virtual_monitor(&tgt.monitorDevicePath, &tgt.monitorFriendlyDeviceName)
}

/// Identifies SudoVDA virtual monitors (EDID PNP ID `SMKD1CE` or friendly names) — matching both
/// our device name (`UULAN_VDISP`) and SudoVDA's default (`SudoMakerVDD`).
fn is_virtual_path_str(device_path: &str, friendly_name: &str) -> bool {
    let up = device_path.to_ascii_uppercase();
    let fn_up = friendly_name.to_ascii_uppercase();
    up.contains("#SMKD1CE#")
        || up.contains("#SMK") && fn_up.contains("SUDOMAKER")
        || fn_up == "UULAN_VDISP"
        || fn_up == "SUDOMAKERVDD"
}

fn is_virtual_monitor(device_path: &[u16], friendly_name: &[u16]) -> bool {
    is_virtual_path_str(&wide(device_path), &wide(friendly_name))
}

/// `\\.\DISPLAYN` -> monitor model name (e.g. "DELL U2723QE"), and whether it's a SudoVDA virtual
/// monitor.
unsafe fn friendly_names() -> HashMap<String, (String, bool)> {
    use windows::Win32::Devices::Display::*;
    let mut map = HashMap::new();
    let (mut np, mut nm) = (0u32, 0u32);
    if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
        return map;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
    if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() {
        return map;
    }
    for p in &paths[..np as usize] {
        let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        src.header.adapterId = p.sourceInfo.adapterId;
        src.header.id = p.sourceInfo.id;
        if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
            continue;
        }
        let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
        tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        tgt.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
        tgt.header.adapterId = p.targetInfo.adapterId;
        tgt.header.id = p.targetInfo.id;
        if DisplayConfigGetDeviceInfo(&mut tgt.header) != 0 {
            continue;
        }
        let virt = super::vdisplay::is_managed_target(p.targetInfo.adapterId, p.targetInfo.id)
            || is_virtual_monitor(&tgt.monitorDevicePath, &tgt.monitorFriendlyDeviceName);
        map.insert(wide(&src.viewGdiDeviceName), (wide(&tgt.monitorFriendlyDeviceName), virt));
    }
    map
}

/// Side-by-side layout of all physical (non-virtual) displays on this host.
#[derive(Clone, Debug)]
pub struct CompositeLayout {
    pub virtual_rect: RECT,
    pub monitors: Vec<Display>,
}

impl CompositeLayout {
    /// Computes a composite layout when at least two physical displays are attached.
    pub fn compute(displays: &[Display]) -> Option<CompositeLayout> {
        let mut monitors: Vec<Display> = displays.iter().filter(|d| !d.virt && d.width() > 0 && d.height() > 0).cloned().collect();
        if monitors.len() < 2 {
            return None;
        }
        monitors.sort_by_key(|d| (d.rect.left, d.rect.top, d.id));
        let mut virtual_rect = monitors[0].rect;
        for m in &monitors[1..] {
            virtual_rect.left = virtual_rect.left.min(m.rect.left);
            virtual_rect.top = virtual_rect.top.min(m.rect.top);
            virtual_rect.right = virtual_rect.right.max(m.rect.right);
            virtual_rect.bottom = virtual_rect.bottom.max(m.rect.bottom);
        }
        Some(CompositeLayout { virtual_rect, monitors })
    }

    pub fn width(&self) -> u32 {
        (self.virtual_rect.right - self.virtual_rect.left).max(1) as u32
    }

    pub fn height(&self) -> u32 {
        (self.virtual_rect.bottom - self.virtual_rect.top).max(1) as u32
    }

    /// Maps normalized `0..65535` coordinates on the composite canvas to desktop pixel
    /// coordinates, clamping dead corners between unevenly sized monitors onto the nearest monitor.
    pub fn map_normalized(&self, nx: u16, ny: u16) -> (i32, i32) {
        let r = self.virtual_rect;
        let w = (r.right - r.left).max(1) as i64;
        let h = (r.bottom - r.top).max(1) as i64;
        let x = (r.left + (nx as i64 * w / 65536) as i32).clamp(r.left, r.right - 1);
        let y = (r.top + (ny as i64 * h / 65536) as i32).clamp(r.top, r.bottom - 1);
        for m in &self.monitors {
            if x >= m.rect.left && x < m.rect.right && y >= m.rect.top && y < m.rect.bottom {
                return (x, y);
            }
        }
        let mut best = (x, y);
        let mut best_d2 = i64::MAX;
        for m in &self.monitors {
            let cx = x.clamp(m.rect.left, m.rect.right - 1);
            let cy = y.clamp(m.rect.top, m.rect.bottom - 1);
            let dx = (cx - x) as i64;
            let dy = (cy - y) as i64;
            let d2 = dx * dx + dy * dy;
            if d2 < best_d2 {
                best_d2 = d2;
                best = (cx, cy);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(id: u32, left: i32, top: i32, w: i32, h: i32, main: bool) -> Display {
        Display {
            id,
            name: format!("M{id}"),
            device: format!(r"\\.\DISPLAY{id}"),
            rect: RECT { left, top, right: left + w, bottom: top + h },
            main,
            vendor: 0,
            adapter: "GPU".into(),
            virt: false,
        }
    }

    #[test]
    fn single_or_virtual_returns_none() {
        assert!(CompositeLayout::compute(&[mon(1, 0, 0, 1920, 1080, true)]).is_none());
        let mut v = mon(2, 1920, 0, 1920, 1080, false);
        v.virt = true;
        assert!(CompositeLayout::compute(&[mon(1, 0, 0, 1920, 1080, true), v]).is_none());
    }

    #[test]
    fn detects_sudovda_virtual_monitor_paths() {
        assert!(is_virtual_path_str(r"\\?\DISPLAY#SMKD1CE#1&2&3", ""));
        assert!(is_virtual_path_str(r"\\?\DISPLAY#OTHER#1", "UULAN_VDISP"));
        assert!(is_virtual_path_str(r"\\?\DISPLAY#OTHER#1", "SudoMakerVDD"));
        assert!(!is_virtual_path_str(r"\\?\DISPLAY#DELA1B2#1&2&3", "DELL U2723QE"));
        assert!(!is_virtual_path_str(r"\\?\DISPLAY#MTT1337#1&2&3", "VDD by MTT"));
    }

    #[test]
    fn horizontal_and_negative_coords() {
        let layout = CompositeLayout::compute(&[
            mon(2, 0, 0, 1920, 1080, true),
            mon(1, -1920, 0, 1920, 1080, false),
        ])
        .unwrap();
        assert_eq!(layout.width(), 3840);
        assert_eq!(layout.height(), 1080);
        assert_eq!(layout.monitors[0].id, 1);
        assert_eq!(layout.map_normalized(0, 0), (-1920, 0));
        assert_eq!(layout.map_normalized(65535, 65535), (1919, 1079));
        let mid = layout.map_normalized(32768, 32768);
        assert_eq!(mid, (0, 540));
    }

    #[test]
    fn mismatched_heights_clamp_dead_corner() {
        // Primary 4K (0..3840, 0..2160) + secondary 1080p (3840..5760, 0..1080).
        // Bottom-right quadrant (x >= 3840, y > 1080) is empty dead space.
        let layout = CompositeLayout::compute(&[
            mon(1, 0, 0, 3840, 2160, true),
            mon(2, 3840, 0, 1920, 1080, false),
        ])
        .unwrap();
        assert_eq!(layout.width(), 5760);
        assert_eq!(layout.height(), 2160);
        // Bottom-right corner (nx=65535, ny=65535 -> raw ~(5759, 2159)): closer to 4K right edge (3839, 2159)
        // or 1080p bottom edge (5759, 1079). Actually dx to 4K = 1920, dy to 1080p = 1080 -> clamps onto 1080p!
        let (x, y) = layout.map_normalized(65535, 65535);
        assert!(
            layout.monitors.iter().any(|m| x >= m.rect.left && x < m.rect.right && y >= m.rect.top && y < m.rect.bottom),
            "clamped point ({x}, {y}) must lie inside a real monitor"
        );
        // Point just below 1080p right next to 4K edge: should clamp to 4K right edge (3839, y).
        let (x2, y2) = layout.map_normalized(45000, 60000);
        assert!(
            layout.monitors.iter().any(|m| x2 >= m.rect.left && x2 < m.rect.right && y2 >= m.rect.top && y2 < m.rect.bottom),
            "clamped point ({x2}, {y2}) must lie inside a real monitor"
        );
    }

    #[test]
    fn vertical_stack() {
        let layout = CompositeLayout::compute(&[
            mon(1, 0, 0, 2560, 1440, true),
            mon(2, 0, -1080, 1920, 1080, false),
        ])
        .unwrap();
        assert_eq!(layout.width(), 2560);
        assert_eq!(layout.height(), 2520);
        assert_eq!(layout.map_normalized(0, 0), (0, -1080));
    }
}
