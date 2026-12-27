//! Virtual monitor management powered by **SudoVDA** (MIT / CC0, dynamic IddCx virtual display
//! adapter). Supports dynamic hot-plug/removal over IOCTL without disabling the device tree,
//! 60–240 Hz refresh rates, multiple concurrent virtual monitors, per-monitor DPI scaling, and a
//! watchdog heartbeat so orphaned monitors disappear automatically if the host dies.
//!
//! Windows 11 (build >= 22621) uses the SudoMaker-signed `v1_10` (IddCx 1.10) package bundled in
//! `vdd\v1_10\`. Windows 10 (build 18362..22621) selects `v1_4` (IddCx 1.4 SDR) from `vdd\v1_4\`
//! when present. During install/upgrade, legacy `MttVDD` (`ROOT\UULANVDD`) devices and files are
//! cleanly removed.

use super::desktop_icons;
use super::displays;
use super::log;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_ITEMS, GENERIC_READ, GENERIC_WRITE,
    HANDLE, HWND, LUID,
};
use windows::Win32::Security::Cryptography::{
    CertAddEncodedCertificateToStore, CertCloseStore, CertOpenStore, CERT_OPEN_STORE_FLAGS,
    CERT_STORE_ADD_REPLACE_EXISTING, CERT_STORE_PROV_SYSTEM_W,
    CERT_SYSTEM_STORE_LOCAL_MACHINE_ID, CERT_SYSTEM_STORE_LOCATION_SHIFT, PKCS_7_ASN_ENCODING,
    X509_ASN_ENCODING,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::*;

/// SudoVDA hardware ID and control device interface GUID (from `sudovda-ioctl.h`).
pub const SUDOVDA_HWID: &str = r"root\sudomaker\sudovda";
pub const GUID_SUDOVDA: GUID =
    GUID::from_values(0xe5bcc234, 0x1e0c, 0x418a, [0xa0, 0xd4, 0xef, 0x8b, 0x75, 0x01, 0x41, 0x4d]);

const IOCTL_ADD_VIRTUAL_DISPLAY: u32 = 0x0022_2000;
const IOCTL_REMOVE_VIRTUAL_DISPLAY: u32 = 0x0022_2004;
const IOCTL_SET_RENDER_ADAPTER: u32 = 0x0022_2008;
const IOCTL_GET_WATCHDOG: u32 = 0x0022_200C;
const IOCTL_DRIVER_PING: u32 = 0x0022_2220;
const IOCTL_GET_PROTOCOL_VERSION: u32 = 0x0022_23FC;

const FILES: [&str; 4] = ["SudoVDA.inf", "SudoVDA.dll", "sudovda.cat", "sudovda.cer"];

/// Legacy MttVDD identifiers (removed automatically on upgrade / uninstall).
const LEGACY_MTT_HWID: &str = r"Root\MttVDD";
const LEGACY_MTT_DEVICE: &str = "UULANVDD";
const LEGACY_MTT_REG_KEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
const LEGACY_MTT_FILES: [&str; 4] = ["MttVDD.inf", "MttVDD.dll", "MttVDD.cat", "vdd_settings.xml"];

/// How long an unused virtual monitor lingers (so quick reconnects keep window placement).
const LINGER: Duration = Duration::from_secs(15);
const MAX_SLOT_GUIDS: u32 = 4;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Base `vdd` folder next to the installed exe (`v1_10\` and optional `v1_4\` live underneath).
pub fn dir() -> PathBuf {
    super::service::installed_exe().parent().unwrap().join("vdd")
}

// ---- SudoVDA IOCTL wire structs (exact ABI match with sudovda-ioctl.h) ----------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProtocolVersion {
    major: u8,
    minor: u8,
    incremental: u8,
    test_build: u8,
}
const _: () = assert!(size_of::<ProtocolVersion>() == 4);

#[repr(C)]
#[derive(Clone, Copy)]
struct AddParams {
    width: u32,
    height: u32,
    /// Millihertz (e.g. `120_000` for 120 Hz) so both Win11 HDR and Win10 SDR paths match.
    refresh_rate: u32,
    monitor_guid: GUID,
    device_name: [u8; 14],
    serial_number: [u8; 14],
}
const _: () = assert!(size_of::<AddParams>() == 56);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AddOut {
    adapter_luid: LUID,
    target_id: u32,
}
const _: () = assert!(size_of::<AddOut>() == 12);

#[repr(C)]
#[derive(Clone, Copy)]
struct RemoveParams {
    monitor_guid: GUID,
}
const _: () = assert!(size_of::<RemoveParams>() == 16);

#[repr(C)]
#[derive(Clone, Copy)]
struct SetRenderAdapterParams {
    adapter_luid: LUID,
}
const _: () = assert!(size_of::<SetRenderAdapterParams>() == 8);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WatchdogOut {
    timeout: u32,
    countdown: u32,
}
const _: () = assert!(size_of::<WatchdogOut>() == 8);

fn copy_ascii_14(s: &str) -> [u8; 14] {
    let mut out = [0u8; 14];
    let n = s.len().min(13);
    out[..n].copy_from_slice(&s.as_bytes()[..n]);
    out
}

/// Deterministic GUID for uulan virtual monitor slot `slot` (safe across crashes for cleanup).
fn slot_guid(slot: u32) -> GUID {
    GUID::from_values(
        0x5555_4c41, // "UULA"
        0x4e56,      // "NV"
        0x4449,      // "DI"
        [0x53, 0x50, 0x00, 0x01, (slot >> 24) as u8, (slot >> 16) as u8, (slot >> 8) as u8, slot as u8],
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverVariant {
    /// IddCx 1.10 (Windows 11 22H2+ / build >= 22621).
    V1_10,
    /// IddCx 1.4 SDR (Windows 10 1903+ / build 18362..22621).
    V1_4,
}

impl DriverVariant {
    pub fn subdir(self) -> &'static str {
        match self {
            Self::V1_10 => "v1_10",
            Self::V1_4 => "v1_4",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::V1_10 => "SudoVDA (IddCx 1.10)",
            Self::V1_4 => "SudoVDA (IddCx 1.4 SDR)",
        }
    }
}

pub fn select_variant_for_build(build: u32, has_iddcx: bool) -> Result<DriverVariant> {
    if !has_iddcx {
        bail!("系统缺少 IddCx 框架（IddCx.dll），无法安装虚拟显示器驱动");
    }
    if build >= 22621 {
        Ok(DriverVariant::V1_10)
    } else if build >= 18362 {
        Ok(DriverVariant::V1_4)
    } else {
        bail!("当前 Windows 版本过旧（Build {build}），需要 Windows 10 1903（18362）或更新版本");
    }
}

fn windows_build() -> Result<u32> {
    #[repr(C)]
    struct OsVersionInfoW {
        os_version_info_size: u32,
        major_version: u32,
        minor_version: u32,
        build_number: u32,
        platform_id: u32,
        csd_version: [u16; 128],
    }
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OsVersionInfoW) -> i32;
    unsafe {
        let ntdll = GetModuleHandleW(windows::core::w!("ntdll.dll")).context("GetModuleHandleW(ntdll.dll)")?;
        let proc = GetProcAddress(ntdll, windows::core::s!("RtlGetVersion"))
            .ok_or_else(|| anyhow!("RtlGetVersion not found in ntdll.dll"))?;
        let func: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info = OsVersionInfoW {
            os_version_info_size: size_of::<OsVersionInfoW>() as u32,
            major_version: 0,
            minor_version: 0,
            build_number: 0,
            platform_id: 0,
            csd_version: [0u16; 128],
        };
        let status = func(&mut info);
        if status != 0 {
            bail!("RtlGetVersion returned {status:#x}");
        }
        Ok(info.build_number)
    }
}

fn select_variant() -> Result<DriverVariant> {
    let sysroot = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let has_iddcx = sysroot.join(r"System32\drivers\UMDF\IddCx.dll").is_file();
    select_variant_for_build(windows_build()?, has_iddcx)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    /// Viewer screen scale in percent (100 = 1x, 150 = 1.5x, 200 = 2x...).
    pub scale: u16,
}

impl Spec {
    /// Picks a virtual display spec fitted to the viewer's screen and requested size, snapping
    /// refresh rate to `60 / 75 / 90 / 120 / 144 / 165 / 240` Hz.
    pub fn new(screen: Option<(u16, u16, u16)>, req: (u32, u32), fps: u32) -> Spec {
        let (mut w, mut h, mut scale) = match screen {
            Some((w, h, s)) if w > 0 && h > 0 => (w as u32, h as u32, s.max(100)),
            _ if req.0 >= 640 && req.1 >= 480 => (req.0, req.1, 100),
            _ => (1920, 1080, 100),
        };
        if req.0 >= 640 && req.1 >= 480 && (w > req.0 || h > req.1) {
            let k = (req.0 as f64 / w as f64).min(req.1 as f64 / h as f64).min(1.0);
            w = (w as f64 * k).round() as u32;
            h = (h as f64 * k).round() as u32;
            scale = ((scale as f64 * k).round() as u16).max(100);
        }
        let fit = (7680.0 / w as f64).min(4320.0 / h as f64).min(1.0);
        w = ((w as f64 * fit) as u32).max(640) & !1;
        h = ((h as f64 * fit) as u32).max(480) & !1;
        let hz = match fps {
            0..=60 => 60,
            61..=75 => 75,
            76..=90 => 90,
            91..=120 => 120,
            121..=144 => 144,
            145..=165 => 165,
            _ => 240,
        };
        Spec { width: w, height: h, hz, scale }
    }
}

// ---- device handles -------------------------------------------------------------------

struct DevSet(HDEVINFO);
impl Drop for DevSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

struct DeviceHandle(HANDLE);
unsafe impl Send for DeviceHandle {}
unsafe impl Sync for DeviceHandle {}

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

impl DeviceHandle {
    fn ioctl_raw(
        &self,
        code: u32,
        in_buf: Option<&[u8]>,
        out_buf: Option<&mut [u8]>,
    ) -> Result<u32> {
        let mut returned = 0u32;
        let (in_ptr, in_len) = match in_buf {
            Some(b) => (Some(b.as_ptr() as *const c_void), b.len() as u32),
            None => (None, 0),
        };
        let (out_ptr, out_len) = match out_buf {
            Some(b) => (Some(b.as_mut_ptr() as *mut c_void), b.len() as u32),
            None => (None, 0),
        };
        unsafe {
            DeviceIoControl(self.0, code, in_ptr, in_len, out_ptr, out_len, Some(&mut returned), None)
                .with_context(|| format!("SudoVDA IOCTL {code:#010x}"))?;
        }
        Ok(returned)
    }

    fn protocol_version(&self) -> Result<ProtocolVersion> {
        let mut ver = ProtocolVersion::default();
        let out = unsafe {
            std::slice::from_raw_parts_mut(&mut ver as *mut _ as *mut u8, size_of::<ProtocolVersion>())
        };
        let n = self.ioctl_raw(IOCTL_GET_PROTOCOL_VERSION, None, Some(out))?;
        if (n as usize) < size_of::<ProtocolVersion>() {
            bail!("SudoVDA IOCTL_GET_PROTOCOL_VERSION 返回字节不足：{n}");
        }
        Ok(ver)
    }

    fn watchdog_timeout_s(&self) -> u32 {
        let mut wd = WatchdogOut::default();
        let out = unsafe {
            std::slice::from_raw_parts_mut(&mut wd as *mut _ as *mut u8, size_of::<WatchdogOut>())
        };
        if self.ioctl_raw(IOCTL_GET_WATCHDOG, None, Some(out)).is_ok() && wd.timeout > 0 {
            wd.timeout
        } else {
            3
        }
    }

    fn ping(&self) -> Result<()> {
        let _ = self.ioctl_raw(IOCTL_DRIVER_PING, None, None)?;
        Ok(())
    }

    fn set_render_adapter(&self, luid: LUID) -> Result<()> {
        let params = SetRenderAdapterParams { adapter_luid: luid };
        let input = unsafe {
            std::slice::from_raw_parts(&params as *const _ as *const u8, size_of::<SetRenderAdapterParams>())
        };
        let _ = self.ioctl_raw(IOCTL_SET_RENDER_ADAPTER, Some(input), None)?;
        Ok(())
    }

    fn add_display(&self, guid: GUID, spec: Spec) -> Result<AddOut> {
        let params = AddParams {
            width: spec.width,
            height: spec.height,
            refresh_rate: spec.hz.saturating_mul(1000),
            monitor_guid: guid,
            device_name: copy_ascii_14("UULAN_VDISP"),
            serial_number: copy_ascii_14("UULAN0000001"),
        };
        let input = unsafe {
            std::slice::from_raw_parts(&params as *const _ as *const u8, size_of::<AddParams>())
        };
        let mut out = AddOut::default();
        let out_slice = unsafe {
            std::slice::from_raw_parts_mut(&mut out as *mut _ as *mut u8, size_of::<AddOut>())
        };
        let n = self
            .ioctl_raw(IOCTL_ADD_VIRTUAL_DISPLAY, Some(input), Some(out_slice))
            .context("SudoVDA IOCTL_ADD_VIRTUAL_DISPLAY")?;
        if (n as usize) < size_of::<AddOut>() {
            bail!("SudoVDA IOCTL_ADD_VIRTUAL_DISPLAY 返回字节不足：{n}");
        }
        Ok(out)
    }

    fn remove_display(&self, guid: GUID) -> Result<()> {
        let params = RemoveParams { monitor_guid: guid };
        let input = unsafe {
            std::slice::from_raw_parts(&params as *const _ as *const u8, size_of::<RemoveParams>())
        };
        let _ = self.ioctl_raw(IOCTL_REMOVE_VIRTUAL_DISPLAY, Some(input), None)?;
        Ok(())
    }
}

fn best_gpu_luid() -> Option<LUID> {
    use windows::Win32::Graphics::Dxgi::*;
    unsafe {
        let f = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        let mut best: Option<(usize, LUID)> = None;
        for i in 0.. {
            let Ok(ad) = f.EnumAdapters1(i) else { break };
            let Ok(desc) = ad.GetDesc1() else { continue };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let vram = desc.DedicatedVideoMemory;
            if best.is_none_or(|(bv, _)| vram > bv) {
                best = Some((vram, desc.AdapterLuid));
            }
        }
        best.map(|(_, l)| l)
    }
}

fn open_device() -> Result<DeviceHandle> {
    unsafe {
        let set = DevSet(
            SetupDiGetClassDevsW(
                Some(&GUID_SUDOVDA),
                PCWSTR::null(),
                HWND::default(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
            .context("未找到 SudoVDA 虚拟显示器驱动接口（请先安装系统服务）")?,
        );
        for i in 0.. {
            let mut if_data = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if let Err(e) = SetupDiEnumDeviceInterfaces(set.0, None, &GUID_SUDOVDA, i, &mut if_data) {
                if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
                    break;
                }
                continue;
            }
            let mut needed = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(set.0, &if_data, None, 0, Some(&mut needed), None);
            if needed == 0 {
                continue;
            }
            let mut buf = vec![0u8; needed as usize];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set.0, &if_data, Some(detail), needed, None, None).is_err() {
                continue;
            }
            let path = PCWSTR(&(*detail).DevicePath[0] as *const u16);
            // Synchronous handle (no FILE_FLAG_OVERLAPPED) for DeviceIoControl(..., None).
            let h = CreateFileW(
                path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            );
            if let Ok(h) = h {
                if !h.is_invalid() {
                    let dev = DeviceHandle(h);
                    let ver = dev.protocol_version().context("查询 SudoVDA 协议版本失败")?;
                    if ver.major != 0 || ver.minor < 2 {
                        bail!(
                            "SudoVDA 驱动协议版本不兼容：{}.{}.{}",
                            ver.major,
                            ver.minor,
                            ver.incremental
                        );
                    }
                    if let Some(luid) = best_gpu_luid() {
                        let _ = dev.set_render_adapter(luid);
                    }
                    return Ok(dev);
                }
            }
        }
        bail!("无法打开 SudoVDA 虚拟显示器驱动（请用安装程序安装/更新系统服务）")
    }
}

// ---- device enumeration, registry & legacy cleanup ------------------------------------

unsafe fn instance_id(set: &DevSet, d: &SP_DEVINFO_DATA) -> String {
    let mut buf = [0u16; 512];
    let mut n = 0u32;
    if SetupDiGetDeviceInstanceIdW(set.0, d, Some(&mut buf), Some(&mut n)).is_err() {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)])
}

unsafe fn hardware_ids(set: &DevSet, d: &SP_DEVINFO_DATA) -> Vec<String> {
    let mut buf = [0u8; 1024];
    if SetupDiGetDeviceRegistryPropertyW(set.0, d, SPDRP_HARDWAREID, None, Some(&mut buf), None).is_err() {
        return Vec::new();
    }
    let w: Vec<u16> = buf.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    w.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

unsafe fn find_hwid(hwid: &str) -> Result<(DevSet, Vec<SP_DEVINFO_DATA>)> {
    let set = DevSet(SetupDiGetClassDevsW(
        Some(&GUID_DEVCLASS_DISPLAY),
        PCWSTR::null(),
        HWND::default(),
        SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
    )?);
    let mut out = Vec::new();
    for i in 0.. {
        let mut d = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if let Err(e) = SetupDiEnumDeviceInfo(set.0, i, &mut d) {
            if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
                break;
            }
            continue;
        }
        if hardware_ids(&set, &d).iter().any(|h| h.eq_ignore_ascii_case(hwid)) {
            out.push(d);
        }
    }
    Ok((set, out))
}

unsafe fn set_devnode_state(set: &DevSet, d: &SP_DEVINFO_DATA, enable: bool) -> Result<()> {
    let p = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_PROPERTYCHANGE,
        },
        StateChange: if enable { DICS_ENABLE } else { DICS_DISABLE },
        Scope: DICS_FLAG_GLOBAL,
        HwProfile: 0,
    };
    SetupDiSetClassInstallParamsW(set.0, Some(d), Some(&p.ClassInstallHeader), size_of::<SP_PROPCHANGE_PARAMS>() as u32)?;
    SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(d))
        .with_context(|| if enable { "启用虚拟显示器设备" } else { "停用虚拟显示器设备" })?;
    Ok(())
}

unsafe fn remove_devnode(set: &DevSet, d: &SP_DEVINFO_DATA) -> Result<()> {
    let p = SP_REMOVEDEVICE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_REMOVE,
        },
        Scope: DI_REMOVEDEVICE_GLOBAL,
        HwProfile: 0,
    };
    SetupDiSetClassInstallParamsW(set.0, Some(d), Some(&p.ClassInstallHeader), size_of::<SP_REMOVEDEVICE_PARAMS>() as u32)?;
    SetupDiCallClassInstaller(DIF_REMOVE, set.0, Some(d))?;
    Ok(())
}

fn read_uulan_reg_sz(value_name: &str) -> Option<String> {
    unsafe {
        let mut key = HKEY::default();
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, windows::core::w!(r"Software\uulan"), 0, KEY_READ, &mut key)
            .ok()
            .ok()?;
        let mut buf = [0u16; 260];
        let mut len = (buf.len() * 2) as u32;
        let name = wide(value_name);
        let r = RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, None, Some(buf.as_mut_ptr() as *mut u8), Some(&mut len));
        let _ = RegCloseKey(key);
        r.ok().ok()?;
        Some(String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)])).filter(|s| !s.is_empty())
    }
}

fn write_uulan_reg_sz(value_name: &str, value: Option<&str>) {
    unsafe {
        let mut key = HKEY::default();
        if RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            windows::core::w!(r"Software\uulan"),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS,
            None,
            &mut key,
            None,
        )
        .is_err()
        {
            return;
        }
        let vname = wide(value_name);
        let _ = match value {
            Some(n) => {
                let v = wide(n);
                RegSetValueExW(
                    key,
                    PCWSTR(vname.as_ptr()),
                    0,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2)),
                )
            }
            None => RegDeleteValueW(key, PCWSTR(vname.as_ptr())),
        };
        let _ = RegCloseKey(key);
    }
}

fn read_uulan_reg_dword(value_name: &str) -> Option<u32> {
    unsafe {
        let mut key = HKEY::default();
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, windows::core::w!(r"Software\uulan"), 0, KEY_READ, &mut key)
            .ok()
            .ok()?;
        let mut v = 0u32;
        let mut len = size_of::<u32>() as u32;
        let name = wide(value_name);
        let r = RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, None, Some(&mut v as *mut u32 as *mut u8), Some(&mut len));
        let _ = RegCloseKey(key);
        r.ok().ok()?;
        Some(v)
    }
}

fn write_uulan_reg_dword(value_name: &str, value: Option<u32>) {
    unsafe {
        let mut key = HKEY::default();
        if RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            windows::core::w!(r"Software\uulan"),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS,
            None,
            &mut key,
            None,
        )
        .is_err()
        {
            return;
        }
        let vname = wide(value_name);
        let _ = match value {
            Some(n) => RegSetValueExW(key, PCWSTR(vname.as_ptr()), 0, REG_DWORD, Some(&n.to_le_bytes())),
            None => RegDeleteValueW(key, PCWSTR(vname.as_ptr())),
        };
        let _ = RegCloseKey(key);
    }
}

fn read_legacy_vddpath() -> Option<String> {
    unsafe {
        let mut key = HKEY::default();
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(wide(LEGACY_MTT_REG_KEY).as_ptr()), 0, KEY_READ, &mut key)
            .ok()
            .ok()?;
        let mut buf = [0u16; 520];
        let mut len = (buf.len() * 2) as u32;
        let r = RegQueryValueExW(
            key,
            windows::core::w!("VDDPATH"),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut len),
        );
        let _ = RegCloseKey(key);
        r.ok().ok()?;
        Some(String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]))
    }
}

fn same_dir(a: &str, b: &Path) -> bool {
    a.trim_end_matches('\\').eq_ignore_ascii_case(b.display().to_string().trim_end_matches('\\'))
}

/// Removes legacy uulan-owned MttVDD devices (`ROOT\UULANVDD\*`), driver store INF, registry path,
/// and loose files left behind by pre-SudoVDA releases. Foreign MttVDD installations are untouched.
pub fn uninstall_legacy_mttvdd(previous: Option<&Path>) {
    let mut foreign = false;
    unsafe {
        if let Ok((set, devs)) = find_hwid(LEGACY_MTT_HWID) {
            let prefix = format!(r"ROOT\{LEGACY_MTT_DEVICE}\");
            for d in &devs {
                let id = instance_id(&set, d).to_ascii_uppercase();
                if id.starts_with(&prefix) {
                    let _ = set_devnode_state(&set, d, false);
                    let _ = remove_devnode(&set, d);
                } else {
                    foreign = true;
                }
            }
        }
        if !foreign {
            if let Some(inf) = read_uulan_reg_sz("VddInf") {
                let _ = SetupUninstallOEMInfW(PCWSTR(wide(&inf).as_ptr()), 0, None);
            }
        }
    }
    write_uulan_reg_sz("VddInf", None);
    if read_legacy_vddpath().is_some_and(|p| same_dir(&p, &dir()) || previous.is_some_and(|o| same_dir(&p, o))) {
        unsafe {
            let mut key = HKEY::default();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(wide(LEGACY_MTT_REG_KEY).as_ptr()), 0, KEY_ALL_ACCESS, &mut key).is_ok() {
                let _ = RegDeleteValueW(key, windows::core::w!("VDDPATH"));
                let _ = RegCloseKey(key);
            }
        }
    }
    let d = dir();
    for f in LEGACY_MTT_FILES {
        let _ = std::fs::remove_file(d.join(f));
    }
}

fn install_cert_der(der: &[u8]) -> Result<()> {
    let flags = CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_LOCAL_MACHINE_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT);
    let enc = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;
    for store_name in ["Root", "TrustedPublisher"] {
        let w = wide(store_name);
        unsafe {
            let store = CertOpenStore(CERT_STORE_PROV_SYSTEM_W, enc, None, flags, Some(w.as_ptr() as *const c_void))
                .with_context(|| format!("打开证书存储 LocalMachine\\{store_name}"))?;
            let res = CertAddEncodedCertificateToStore(store, enc, der, CERT_STORE_ADD_REPLACE_EXISTING, None);
            let _ = CertCloseStore(store, 0);
            res.with_context(|| format!("导入 SudoVDA 签名证书到 LocalMachine\\{store_name}"))?;
        }
    }
    Ok(())
}

/// --install-service, as administrator: removes legacy MttVDD, selects `v1_10` (Win11) or `v1_4`
/// (Win10 IddCx 1.4), trusts `sudovda.cer`, installs into driver store, ensures a
/// `root\sudomaker\sudovda` device exists, and performs one Code 31 recovery cycle if needed.
pub fn install(src: &Path, previous: Option<&Path>) -> Result<()> {
    uninstall_legacy_mttvdd(previous);
    let variant = select_variant()?;
    let sub = variant.subdir();
    let dst = dir().join(sub);

    let candidate_src = if FILES.iter().all(|f| src.join(sub).join(f).exists()) {
        Some(src.join(sub))
    } else if variant == DriverVariant::V1_10 && FILES.iter().all(|f| src.join(f).exists()) {
        Some(src.to_path_buf())
    } else if FILES.iter().all(|f| dst.join(f).exists()) {
        Some(dst.clone())
    } else {
        None
    };

    let Some(pack_dir) = candidate_src else {
        if variant == DriverVariant::V1_4 {
            bail!(
                "当前为 Windows 10，需要 {} 驱动包（vdd\\v1_4\\），但安装包中未内置该变体。\
                 请使用 tools/build-sudovda-1_4.ps1 构建后重新打包",
                variant.label()
            );
        }
        bail!("安装包里缺少 {} 驱动文件（{}）", variant.label(), src.display());
    };

    std::fs::create_dir_all(&dst)?;
    if pack_dir.canonicalize().ok() != dst.canonicalize().ok() {
        for f in FILES {
            let from = pack_dir.join(f);
            let to = dst.join(f);
            if from.exists() {
                std::fs::copy(&from, &to).with_context(|| format!("复制 {f}"))?;
            }
        }
    }

    let cer_bytes = std::fs::read(dst.join("sudovda.cer")).context("读取 sudovda.cer")?;
    install_cert_der(&cer_bytes)?;

    let inf = dst.join("SudoVDA.inf");
    let inf_w = wide(&inf.display().to_string());
    unsafe {
        let mut oem = [0u16; 260];
        let mut comp = PWSTR::null();
        SetupCopyOEMInfW(
            PCWSTR(inf_w.as_ptr()),
            PCWSTR::null(),
            SPOST_PATH,
            SP_COPY_STYLE(0),
            Some(&mut oem),
            None,
            Some(&mut comp),
        )
        .context("将 SudoVDA 驱动加入驱动库失败")?;
        if !comp.is_null() {
            write_uulan_reg_sz("SudoVdaInf", Some(&comp.to_string().unwrap_or_default()));
        }

        let (set, existing) = find_hwid(SUDOVDA_HWID)?;
        let created = existing.is_empty();
        drop(set);
        if created {
            let list = DevSet(SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_DISPLAY), HWND::default())?);
            let mut d = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            SetupDiCreateDeviceInfoW(
                list.0,
                windows::core::w!("SudoVDA"),
                &GUID_DEVCLASS_DISPLAY,
                windows::core::w!("SudoMaker Virtual Display Adapter"),
                HWND::default(),
                DICD_GENERATE_ID,
                Some(&mut d),
            )?;
            let ids: Vec<u8> = wide(SUDOVDA_HWID)
                .into_iter()
                .chain(Some(0))
                .flat_map(|c| c.to_le_bytes())
                .collect();
            SetupDiSetDeviceRegistryPropertyW(list.0, &mut d, SPDRP_HARDWAREID, Some(&ids))?;
            SetupDiCallClassInstaller(DIF_REGISTERDEVICE, list.0, Some(&d)).context("创建 SudoVDA 设备节点")?;
            write_uulan_reg_dword("SudoVdaCreated", Some(1));
        }

        let mut reboot = windows::Win32::Foundation::BOOL(0);
        if let Err(e) = UpdateDriverForPlugAndPlayDevicesW(
            HWND::default(),
            PCWSTR(wide(SUDOVDA_HWID).as_ptr()),
            PCWSTR(inf_w.as_ptr()),
            INSTALLFLAG_FORCE,
            Some(&mut reboot),
        ) {
            if e.code() != ERROR_NO_MORE_ITEMS.to_hresult() {
                if created {
                    if let Ok((s, devs)) = find_hwid(SUDOVDA_HWID) {
                        for d in &devs {
                            let _ = remove_devnode(&s, d);
                        }
                    }
                    write_uulan_reg_dword("SudoVdaCreated", None);
                }
                return Err(anyhow!(e).context("绑定 SudoVDA 驱动失败"));
            }
        }

        // Recover once if the devnode reports Code 31 / disabled / problem status.
        if let Ok((s, devs)) = find_hwid(SUDOVDA_HWID) {
            for d in &devs {
                let (mut status, mut problem) = (CM_DEVNODE_STATUS_FLAGS(0), CM_PROB(0));
                if CM_Get_DevNode_Status(&mut status, &mut problem, d.DevInst, 0) == CR_SUCCESS
                    && (status.0 & DN_HAS_PROBLEM.0 != 0 || status.0 & DN_STARTED.0 == 0)
                {
                    let _ = set_devnode_state(&s, d, false);
                    std::thread::sleep(Duration::from_millis(200));
                    let _ = set_devnode_state(&s, d, true);
                }
            }
        }
    }
    log(format!("{} installed from {}", variant.label(), dst.display()));
    Ok(())
}

/// --uninstall-service: cleans up legacy MttVDD and removes SudoVDA only if uulan created the node.
pub fn uninstall(previous: Option<&Path>) {
    cleanup();
    uninstall_legacy_mttvdd(previous);
    if read_uulan_reg_dword("SudoVdaCreated") == Some(1) {
        unsafe {
            if let Ok((set, devs)) = find_hwid(SUDOVDA_HWID) {
                for d in &devs {
                    let _ = remove_devnode(&set, d);
                }
            }
            if let Some(inf) = read_uulan_reg_sz("SudoVdaInf") {
                let _ = SetupUninstallOEMInfW(PCWSTR(wide(&inf).as_ptr()), 0, None);
            }
        }
        write_uulan_reg_sz("SudoVdaInf", None);
        write_uulan_reg_dword("SudoVdaCreated", None);
    }
}

// ---- active session & watchdog lifecycle ----------------------------------------------

/// UULAN_VIRTUAL_DISPLAY=always: sessions stream a virtual monitor even when real ones exist.
pub fn forced() -> bool {
    std::env::var("UULAN_VIRTUAL_DISPLAY").is_ok_and(|v| v == "always")
}

struct ActiveDisplay {
    spec: Spec,
    adapter_luid: LUID,
    target_id: u32,
    users: usize,
    gen: u64,
}

#[derive(Default)]
struct State {
    dev: Option<Arc<DeviceHandle>>,
    watchdog_stop: Option<Arc<AtomicBool>>,
    watchdog_thread: Option<JoinHandle<()>>,
    displays: HashMap<u32, ActiveDisplay>,
    gen: u64,
}

fn state() -> &'static Mutex<State> {
    static STATE: std::sync::OnceLock<Mutex<State>> = std::sync::OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

/// True if `(adapter, target_id)` belongs to a virtual monitor currently managed by uulan.
pub fn is_managed_target(adapter: LUID, target_id: u32) -> bool {
    let st = state().lock().unwrap();
    st.displays.values().any(|d| {
        d.target_id == target_id
            && d.adapter_luid.LowPart == adapter.LowPart
            && d.adapter_luid.HighPart == adapter.HighPart
    })
}

fn ensure_device_and_watchdog(st: &mut State) -> Result<Arc<DeviceHandle>> {
    if let Some(dev) = &st.dev {
        if dev.ping().is_ok() {
            return Ok(dev.clone());
        }
        stop_watchdog(st);
        st.dev = None;
    }
    let dev = Arc::new(open_device()?);
    let timeout_s = dev.watchdog_timeout_s();
    let ping_every = Duration::from_millis(((timeout_s as u64 * 1000) / 3).clamp(500, 1500));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let dev_t = dev.clone();
    let handle = std::thread::Builder::new()
        .name("sudovda-watchdog".into())
        .spawn(move || {
            while !stop_t.load(Relaxed) {
                if let Err(e) = dev_t.ping() {
                    log(format!("SudoVDA watchdog ping failed: {e:#}"));
                    break;
                }
                let steps = (ping_every.as_millis() / 100).max(1) as usize;
                for _ in 0..steps {
                    if stop_t.load(Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .ok();
    st.dev = Some(dev.clone());
    st.watchdog_stop = Some(stop);
    st.watchdog_thread = handle;
    Ok(dev)
}

fn stop_watchdog(st: &mut State) {
    if let Some(stop) = st.watchdog_stop.take() {
        stop.store(true, Relaxed);
    }
    if let Some(t) = st.watchdog_thread.take() {
        let _ = t.join();
    }
}

fn remove_slot(slot: u32, immediate: bool) {
    let mut st = state().lock().unwrap();
    let Some(entry) = st.displays.get_mut(&slot) else { return };
    entry.users = entry.users.saturating_sub(1);
    if entry.users > 0 {
        return;
    }
    if !immediate {
        let my_gen = st.gen + 1;
        st.gen = my_gen;
        if let Some(entry) = st.displays.get_mut(&slot) {
            entry.gen = my_gen;
        }
        drop(st);
        let _ = std::thread::Builder::new().name("vdisplay-linger".into()).spawn(move || {
            std::thread::sleep(LINGER);
            finalize_remove_slot(slot, Some(my_gen));
        });
        return;
    }
    drop(st);
    finalize_remove_slot(slot, None);
}

fn finalize_remove_slot(slot: u32, expect_gen: Option<u64>) {
    let (dev, should_restore) = {
        let mut st = state().lock().unwrap();
        let matches = st
            .displays
            .get(&slot)
            .is_some_and(|e| e.users == 0 && expect_gen.is_none_or(|g| e.gen == g));
        if !matches {
            return;
        }
        st.displays.remove(&slot);
        let dev = st.dev.clone();
        let empty = st.displays.is_empty();
        if empty {
            stop_watchdog(&mut st);
            st.dev = None;
        }
        (dev, empty)
    };
    if let Some(dev) = dev {
        let _ = dev.remove_display(slot_guid(slot));
        log(format!("virtual monitor slot {slot} removed"));
    }
    if should_restore {
        desktop_icons::auto_restore();
    }
}

/// Held by a session streaming the virtual monitor; dropping it lets the monitor go after LINGER.
pub struct Hold {
    slot: u32,
}

impl Drop for Hold {
    fn drop(&mut self) {
        remove_slot(self.slot, false);
    }
}

impl Hold {
    /// Removes the virtual monitor immediately (used when 熄屏 ends and physical displays return).
    pub fn release_now(self) {
        let slot = self.slot;
        std::mem::forget(self);
        remove_slot(slot, true);
    }
}

/// --setup-stop: removes any active uulan SudoVDA monitors and disables legacy MttVDD if present.
pub fn disable_for_setup() {
    cleanup();
    unsafe {
        if let Ok((set, devs)) = find_hwid(LEGACY_MTT_HWID) {
            let prefix = format!(r"ROOT\{LEGACY_MTT_DEVICE}\");
            for d in &devs {
                if instance_id(&set, d).to_ascii_uppercase().starts_with(&prefix) {
                    let _ = set_devnode_state(&set, d, false);
                }
            }
        }
    }
}

/// Removes any lingering uulan virtual monitors left behind by an earlier host process.
pub fn cleanup() {
    {
        let mut st = state().lock().unwrap();
        st.displays.clear();
        stop_watchdog(&mut st);
        st.dev = None;
    }
    if let Ok(dev) = open_device() {
        for slot in 0..MAX_SLOT_GUIDS {
            let _ = dev.remove_display(slot_guid(slot));
        }
    }
}

/// Dynamically adds or reuses uulan virtual monitor slot `0` at `spec`.
pub fn acquire(spec: Spec) -> Result<Hold> {
    let slot = 0u32;
    let mut need_icon_snap = false;
    let (dev, _) = {
        let mut st = state().lock().unwrap();
        st.gen += 1;
        if let Some(existing) = st.displays.get_mut(&slot) {
            if existing.users > 0 || existing.spec == spec {
                existing.users += 1;
                return Ok(Hold { slot });
            }
            let dev = st.dev.clone();
            if let Some(dev) = dev {
                let _ = dev.remove_display(slot_guid(slot));
            }
            st.displays.remove(&slot);
        }
        if st.displays.is_empty() {
            need_icon_snap = true;
        }
        let dev = ensure_device_and_watchdog(&mut st)?;
        (dev, false)
    };
    if need_icon_snap {
        desktop_icons::auto_capture();
    }
    let added = dev.add_display(slot_guid(slot), spec)?;
    {
        let mut st = state().lock().unwrap();
        let gen = st.gen;
        st.displays.insert(
            slot,
            ActiveDisplay {
                spec,
                adapter_luid: added.adapter_luid,
                target_id: added.target_id,
                users: 1,
                gen,
            },
        );
    }
    let hold = Hold { slot };
    let end = Instant::now() + Duration::from_secs(8);
    let m = loop {
        if let Some(m) = displays::all().into_iter().find(|m| m.virt) {
            break m;
        }
        if Instant::now() >= end {
            hold.release_now();
            bail!("SudoVDA 虚拟显示器 8 秒内没有出现");
        }
        std::thread::sleep(Duration::from_millis(150));
    };
    let mut note = String::new();
    let cur = current_mode(&m.device).unwrap_or((m.width(), m.height(), 0));
    if cur != (spec.width, spec.height, spec.hz) {
        note = match set_mode(&m.device, spec) {
            Ok(hz) => {
                let wait_end = Instant::now() + Duration::from_secs(3);
                while Instant::now() < wait_end
                    && !displays::all()
                        .iter()
                        .any(|d| d.virt && (d.width(), d.height()) == (spec.width, spec.height))
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
                format!(", set to {}x{} @{hz}Hz", spec.width, spec.height)
            }
            Err(e) => format!(", stays {}x{} @{}Hz: {e:#}", cur.0, cur.1, cur.2),
        };
    }
    if let Some(applied) = set_dpi_scale(&m.device, spec.scale) {
        note += &format!(", scale {applied}%");
    }
    log(format!(
        "virtual monitor {} on via SudoVDA (wanted {}x{} @{}Hz {}%){note}",
        m.device, spec.width, spec.height, spec.hz, spec.scale
    ));
    Ok(hold)
}

fn current_mode(device: &str) -> Option<(u32, u32, u32)> {
    use windows::Win32::Graphics::Gdi::*;
    let name = wide(device);
    let mut dm = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() }
        .then_some((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency))
}

/// Switches monitor `device` to `s`, falling back through descending standard refresh rates.
fn set_mode(device: &str, s: Spec) -> Result<u32> {
    use windows::Win32::Graphics::Gdi::*;
    super::desktop::follow();
    let name = wide(device);
    let mut rates = vec![s.hz];
    for r in [144u32, 120, 60] {
        if r <= s.hz && !rates.contains(&r) {
            rates.push(r);
        }
    }
    let mut last = DISP_CHANGE_SUCCESSFUL;
    for hz in rates {
        let dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
            dmPelsWidth: s.width,
            dmPelsHeight: s.height,
            dmDisplayFrequency: hz,
            ..Default::default()
        };
        last = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(name.as_ptr()),
                Some(&dm),
                HWND::default(),
                CDS_UPDATEREGISTRY | CDS_GLOBAL,
                None,
            )
        };
        if last == DISP_CHANGE_SUCCESSFUL {
            return Ok(hz);
        }
    }
    bail!("ChangeDisplaySettingsEx {}", last.0)
}

/// Best-effort per-monitor DPI scaling using DisplayConfig DPI scale info (-3 / -4).
fn set_dpi_scale(device: &str, want_pct: u16) -> Option<u16> {
    use windows::Win32::Devices::Display::*;
    const STEPS: [u16; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];
    #[repr(C)]
    struct GetDpi {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        min_rel: i32,
        cur_rel: i32,
        max_rel: i32,
    }
    #[repr(C)]
    struct SetDpi {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        rel: i32,
    }
    super::desktop::follow();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).ok().ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None)
            .ok()
            .ok()?;
        let source = paths[..np as usize].iter().find(|p| {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                return false;
            }
            let n = src.viewGdiDeviceName.iter().position(|&c| c == 0).unwrap_or(src.viewGdiDeviceName.len());
            String::from_utf16_lossy(&src.viewGdiDeviceName[..n]).eq_ignore_ascii_case(device)
        })?;
        let mut get = GetDpi {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-3),
                size: size_of::<GetDpi>() as u32,
                adapterId: source.sourceInfo.adapterId,
                id: source.sourceInfo.id,
            },
            min_rel: 0,
            cur_rel: 0,
            max_rel: 0,
        };
        if DisplayConfigGetDeviceInfo(&mut get.header) != 0 || get.min_rel > 0 {
            return None;
        }
        let rec_idx = -get.min_rel;
        let want_idx = STEPS
            .iter()
            .enumerate()
            .min_by_key(|(_, &s)| s.abs_diff(want_pct))
            .map(|(i, _)| i as i32)
            .unwrap_or(0);
        let rel = (want_idx - rec_idx).clamp(get.min_rel, get.max_rel);
        let applied_idx = (rec_idx + rel).clamp(0, (STEPS.len() - 1) as i32) as usize;
        if rel == get.cur_rel {
            return Some(STEPS[applied_idx]);
        }
        let set = SetDpi {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-4),
                size: size_of::<SetDpi>() as u32,
                adapterId: source.sourceInfo.adapterId,
                id: source.sourceInfo.id,
            },
            rel,
        };
        if DisplayConfigSetDeviceInfo(&set.header) == 0 {
            Some(STEPS[applied_idx])
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudovda_ioctl_codes_and_abi_sizes() {
        assert_eq!(IOCTL_ADD_VIRTUAL_DISPLAY, 0x0022_2000);
        assert_eq!(IOCTL_REMOVE_VIRTUAL_DISPLAY, 0x0022_2004);
        assert_eq!(IOCTL_SET_RENDER_ADAPTER, 0x0022_2008);
        assert_eq!(IOCTL_GET_WATCHDOG, 0x0022_200C);
        assert_eq!(IOCTL_DRIVER_PING, 0x0022_2220);
        assert_eq!(IOCTL_GET_PROTOCOL_VERSION, 0x0022_23FC);
        assert_eq!(size_of::<AddParams>(), 56);
        assert_eq!(size_of::<AddOut>(), 12);
        assert_eq!(size_of::<RemoveParams>(), 16);
        assert_eq!(size_of::<WatchdogOut>(), 8);
    }

    #[test]
    fn variant_selection_matches_windows_build() {
        assert_eq!(select_variant_for_build(26300, true).unwrap(), DriverVariant::V1_10);
        assert_eq!(select_variant_for_build(22621, true).unwrap(), DriverVariant::V1_10);
        assert_eq!(select_variant_for_build(19045, true).unwrap(), DriverVariant::V1_4);
        assert_eq!(select_variant_for_build(18362, true).unwrap(), DriverVariant::V1_4);
        assert!(select_variant_for_build(17763, true).is_err());
        assert!(select_variant_for_build(26300, false).is_err());
    }

    #[test]
    fn spec_matches_screen_req_and_refresh_range() {
        let s = Spec::new(Some((3840, 2160, 200)), (2560, 1440), 144);
        assert_eq!(s, Spec { width: 2560, height: 1440, hz: 144, scale: 133 });
        let s = Spec::new(Some((3840, 2160, 200)), (0, 0), 120);
        assert_eq!(s, Spec { width: 3840, height: 2160, hz: 120, scale: 200 });
        assert_eq!(Spec::new(Some((1920, 1080, 100)), (2560, 1440), 60).hz, 60);
        assert_eq!(Spec::new(Some((1920, 1080, 100)), (0, 0), 75).hz, 75);
        assert_eq!(Spec::new(Some((1920, 1080, 100)), (0, 0), 90).hz, 90);
        assert_eq!(Spec::new(Some((1920, 1080, 100)), (0, 0), 165).hz, 165);
        assert_eq!(Spec::new(Some((1920, 1080, 100)), (0, 0), 240).hz, 240);
    }

    #[test]
    fn slot_guids_are_distinct() {
        assert_ne!(slot_guid(0), slot_guid(1));
    }
}
