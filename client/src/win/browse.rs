//! 文件 › 文件管理器… (Windows viewer): dual-pane local/remote file browser over the
//! session (`FileLink::list_dir`, `send_to`, `download_to`, `mkdir`, `rename`, `delete`) with live
//! pause / resume / cancel transfer controls. Owned by the session window and run on its thread.

use super::{post, ComGuard};
use crate::files::{browse_dir, natural_cmp, size, Browse, Dir, DirEntry, DirList, EntryKind, FileEvent, FileLink};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::{w, HSTRING, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::{FileTimeToLocalFileTime, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::ApplicationInstallationAndServicing::{ActivateActCtx, CreateActCtxW, DeactivateActCtx, ACTCTXW};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SystemParametersInfoForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, GetKeyState, SetActiveWindow, SetFocus, VK_BACK, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_F2, VK_F5, VK_RETURN,
};
use windows::Win32::UI::Shell::{
    SHGetFileInfoW, SHGetStockIconInfo, SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGSI_SMALLICON,
    SHGSI_SYSICONINDEX, SHSTOCKICONINFO, SIID_DRIVEFIXED,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("uulan.browse");
const PROMPT_CLASS: PCWSTR = w!("uulan.browse.prompt");
const WM_LISTED: u32 = WM_APP + 40;
const WM_OP_DONE: u32 = WM_APP + 41;

/// SS_LEFT | SS_NOPREFIX | SS_CENTERIMAGE | SS_ENDELLIPSIS
const SS_STATUS: u32 = 0x80 | 0x200 | 0x4000;
const SS_HEADER: u32 = 0x80 | 0x200;

const ID_L_UP: i32 = 101;
const ID_L_REFRESH: i32 = 102;
const ID_L_PATH: i32 = 103;
const ID_L_LIST: i32 = 104;

const ID_R_UP: i32 = 201;
const ID_R_REFRESH: i32 = 202;
const ID_R_PATH: i32 = 203;
const ID_R_LIST: i32 = 204;

const ID_UPLOAD: i32 = 301;
const ID_DOWNLOAD: i32 = 302;
const ID_MKDIR: i32 = 303;
const ID_RENAME: i32 = 304;
const ID_DELETE: i32 = 305;
const ID_HIDDEN: i32 = 306;

const ID_STATUS: i32 = 401;
const ID_PAUSE: i32 = 402;
const ID_RESUME: i32 = 403;
const ID_CANCEL: i32 = 404;
const ID_CLOSE: i32 = IDCANCEL.0;

const SELECTED_FOCUSED: LIST_VIEW_ITEM_STATE_FLAGS = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);
const LOCAL_TOP: &str = "本机电脑";
const REMOTE_TOP: &str = "对方电脑";

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

struct Colors {
    bg: COLORREF,
    field: COLORREF,
    text: COLORREF,
    dim: COLORREF,
    error: COLORREF,
}

const DARK: Colors = Colors { bg: rgb(32, 32, 32), field: rgb(25, 25, 25), text: rgb(235, 235, 235), dim: rgb(160, 160, 160), error: rgb(255, 153, 164) };
const LIGHT: Colors = Colors { bg: rgb(243, 243, 243), field: rgb(255, 255, 255), text: rgb(27, 27, 27), dim: rgb(96, 96, 96), error: rgb(196, 43, 28) };

struct Row {
    e: DirEntry,
    icon: i32,
}

struct Pane {
    is_remote: bool,
    header: HWND,
    up: HWND,
    refresh: HWND,
    path: HWND,
    list: HWND,
    cur: DirList,
    rows: Vec<Row>,
    sort: (i32, bool),
    seq: u32,
    loading: bool,
    select: Option<String>,
    listed_once: bool,
}

#[derive(Clone)]
enum LastTransfer {
    Upload { paths: Vec<PathBuf>, dest_dir: String },
    Download { paths: Vec<String>, local_dir: Option<PathBuf> },
}

enum OpOutcome {
    Done { notice: String, select: Option<String> },
    Err(String),
}

struct Browser {
    hwnd: HWND,
    link: RefCell<FileLink>,
    mgmt: Cell<bool>,
    panes: [RefCell<Pane>; 2],
    active_pane: Cell<usize>,
    show_hidden: Cell<bool>,
    btn_upload: HWND,
    btn_download: HWND,
    btn_mkdir: HWND,
    btn_rename: HWND,
    btn_delete: HWND,
    chk_hidden: HWND,
    status: HWND,
    btn_pause: HWND,
    btn_resume: HWND,
    btn_cancel: HWND,
    btn_close: HWND,
    font: Cell<HFONT>,
    dark: bool,
    bg: HBRUSH,
    field: HBRUSH,
    failed: Cell<bool>,
    status_override: RefCell<Option<String>>,
    active_xfer: Cell<Option<(Dir, u32)>>,
    paused: Cell<bool>,
    last_xfer: RefCell<Option<LastTransfer>>,
    op_busy: Cell<bool>,
    title: String,
    list_slots: [Arc<Mutex<Option<(u32, String, Result<DirList, String>)>>>; 2],
    op_slot: Arc<Mutex<Option<OpOutcome>>>,
    icons: RefCell<HashMap<String, i32>>,
    on_notice: Box<dyn Fn(String)>,
    _com: ComGuard,
}

thread_local! {
    static OPEN: RefCell<Option<Rc<Browser>>> = const { RefCell::new(None) };
    static LAST_REMOTE: RefCell<(String, String)> = const { RefCell::new((String::new(), String::new())) };
    static LAST_LOCAL: RefCell<String> = const { RefCell::new(String::new()) };
}

fn current() -> Option<Rc<Browser>> {
    OPEN.with(|b| b.borrow().clone())
}

/// Opens the dual-pane file manager over `owner` (or brings it forward, updating `link`/`mgmt`).
pub fn open(owner: HWND, link: FileLink, title: &str, dark: bool, mgmt: bool, on_notice: Box<dyn Fn(String)>) {
    if let Some(b) = current() {
        *b.link.borrow_mut() = link;
        b.mgmt.set(mgmt);
        b.update();
        unsafe {
            let _ = ShowWindow(b.hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(b.hwnd);
        }
        return;
    }
    match unsafe { create(owner, link, title, dark, mgmt, on_notice) } {
        Ok(b) => {
            OPEN.with(|o| *o.borrow_mut() = Some(b.clone()));
            let local_start = LAST_LOCAL.with(|l| l.borrow().clone());
            let remote_start = LAST_REMOTE.with(|l| {
                let l = l.borrow();
                if l.0 == title { l.1.clone() } else { String::new() }
            });
            b.go(0, local_start, None);
            b.go(1, remote_start, None);
            unsafe {
                let _ = ShowWindow(b.hwnd, SW_SHOW);
                let _ = SetForegroundWindow(b.hwnd);
                let _ = SetFocus(b.panes[1].borrow().list);
            }
        }
        Err(e) => super::log_crumb(&format!("browse: can't open the window: {e:#}")),
    }
}

/// Updates the file manager when any `FileEvent` arrives on the session's `FileLink`.
pub fn on_file_event(e: &FileEvent) {
    let Some(b) = current() else { return };
    b.handle_file_event(e);
}

/// Closes the file manager window (e.g. when the file connection closes).
pub fn close() {
    if let Some(b) = current() {
        unsafe {
            let _ = DestroyWindow(b.hwnd);
        }
    }
}

/// Handles dialog navigation and Enter on list/path controls.
pub fn pre_translate(msg: &MSG) -> bool {
    let Some(b) = current() else { return false };
    unsafe {
        if msg.hwnd != b.hwnd && !IsChild(b.hwnd, msg.hwnd).as_bool() {
            return false;
        }
        if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_RETURN.0 as usize {
            let focus = GetFocus();
            if b.handle_enter(focus) {
                return true;
            }
        }
        IsDialogMessageW(b.hwnd, msg).as_bool()
    }
}

// ---- common controls & theming -----------------------------------------------------------

fn comctl6() -> Option<HANDLE> {
    static CTX: std::sync::OnceLock<Option<isize>> = std::sync::OnceLock::new();
    let h = *CTX.get_or_init(|| unsafe {
        let shell = LoadLibraryW(w!("shell32.dll")).ok()?;
        let ctx = ACTCTXW {
            cbSize: std::mem::size_of::<ACTCTXW>() as u32,
            dwFlags: 0x8 | 0x80,
            lpResourceName: PCWSTR(124 as *const u16),
            hModule: shell,
            ..Default::default()
        };
        CreateActCtxW(&ctx).ok().map(|h| h.0 as isize)
    });
    h.map(|h| HANDLE(h as *mut _))
}

fn allow_dark(hwnd: HWND) {
    static F: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let f = *F.get_or_init(|| unsafe {
        let ux = LoadLibraryW(w!("uxtheme.dll")).ok()?;
        GetProcAddress(ux, PCSTR(133 as *const u8)).map(|f| f as usize)
    });
    if let Some(f) = f {
        let f: unsafe extern "system" fn(HWND, BOOL) -> BOOL = unsafe { std::mem::transmute(f) };
        unsafe {
            let _ = f(hwnd, TRUE);
        }
    }
}

fn register(hinst: HINSTANCE) -> bool {
    static DONE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DONE.get_or_init(|| unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc_),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(hinst, PCWSTR(1 as *const u16)).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc) != 0
    })
}

fn scale(px: i32, dpi: u32) -> i32 {
    (px * dpi.max(96) as i32 + 48) / 96
}

fn message_font(dpi: u32) -> HFONT {
    unsafe {
        let mut m = NONCLIENTMETRICSW { cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        if SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS.0, m.cbSize, Some(&mut m as *mut _ as *mut _), 0, dpi).is_ok() {
            return CreateFontIndirectW(&m.lfMessageFont);
        }
        HFONT(GetStockObject(DEFAULT_GUI_FONT).0)
    }
}

unsafe fn create_pane(hwnd: HWND, hinst: HINSTANCE, dark: bool, dpi: u32, is_remote: bool) -> anyhow::Result<Pane> {
    let base = if is_remote { 200 } else { 100 };
    let child = |class: PCWSTR, text: PCWSTR, style: u32, ex: WINDOW_EX_STYLE, id: i32| {
        CreateWindowExW(ex, class, text, WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE, 0, 0, 10, 10, hwnd, HMENU(id as isize as *mut _), hinst, None)
    };
    let button = BS_PUSHBUTTON as u32 | WS_TABSTOP.0;
    let field_border = if dark { WINDOW_EX_STYLE(0) } else { WS_EX_CLIENTEDGE };
    let header_title = if is_remote { w!("对方电脑") } else { w!("本机电脑") };
    let header = child(w!("STATIC"), header_title, SS_HEADER, WINDOW_EX_STYLE(0), base)?;
    let up = child(w!("BUTTON"), w!("↑ 上一级"), button, WINDOW_EX_STYLE(0), base + 1)?;
    let refresh = child(w!("BUTTON"), w!("刷新"), button, WINDOW_EX_STYLE(0), base + 2)?;
    let path = child(w!("EDIT"), w!(""), ES_AUTOHSCROLL as u32 | WS_TABSTOP.0 | if dark { WS_BORDER.0 } else { 0 }, field_border, base + 3)?;
    let list = child(
        WC_LISTVIEWW,
        w!(""),
        LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS | WS_TABSTOP.0,
        field_border,
        base + 4,
    )?;

    SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, WPARAM(0), LPARAM((LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize));
    let mut fi = SHFILEINFOW::default();
    let images = SHGetFileInfoW(
        w!("folder"),
        FILE_ATTRIBUTE_DIRECTORY,
        Some(&mut fi),
        std::mem::size_of::<SHFILEINFOW>() as u32,
        SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
    );
    SendMessageW(list, LVM_SETIMAGELIST, WPARAM(LVSIL_SMALL as usize), LPARAM(images as isize));
    for (i, (name, width, right)) in [("名称", 220, false), ("修改日期", 125, false), ("大小", 85, true)].into_iter().enumerate() {
        let mut text: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
            fmt: if right { LVCFMT_RIGHT } else { LVCFMT_LEFT },
            cx: scale(width, dpi),
            pszText: PWSTR(text.as_mut_ptr()),
            ..Default::default()
        };
        SendMessageW(list, LVM_INSERTCOLUMNW, WPARAM(i), LPARAM(&col as *const _ as isize));
    }

    let c = if dark { &DARK } else { &LIGHT };
    if dark {
        for h in [up, refresh, list] {
            allow_dark(h);
            let _ = SetWindowTheme(h, w!("DarkMode_Explorer"), None);
        }
        allow_dark(path);
        let _ = SetWindowTheme(path, w!("DarkMode_CFD"), None);
        let header_ctrl = HWND(SendMessageW(list, LVM_GETHEADER, WPARAM(0), LPARAM(0)).0 as *mut _);
        allow_dark(header_ctrl);
        let _ = SetWindowTheme(header_ctrl, w!("DarkMode_ItemsView"), None);
    } else {
        let _ = SetWindowTheme(list, w!("Explorer"), None);
    }
    SendMessageW(list, LVM_SETBKCOLOR, WPARAM(0), LPARAM(c.field.0 as isize));
    SendMessageW(list, LVM_SETTEXTBKCOLOR, WPARAM(0), LPARAM(c.field.0 as isize));
    SendMessageW(list, LVM_SETTEXTCOLOR, WPARAM(0), LPARAM(c.text.0 as isize));

    Ok(Pane {
        is_remote,
        header,
        up,
        refresh,
        path,
        list,
        cur: DirList::default(),
        rows: Vec::new(),
        sort: (0, true),
        seq: 0,
        loading: false,
        select: None,
        listed_once: false,
    })
}

unsafe fn create(owner: HWND, link: FileLink, title: &str, dark: bool, mgmt: bool, on_notice: Box<dyn Fn(String)>) -> anyhow::Result<Rc<Browser>> {
    let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
    if !register(hinst) {
        anyhow::bail!("RegisterClassExW failed");
    }
    let com = ComGuard::init_sta();
    let mut cookie = 0usize;
    let ctx = comctl6().filter(|h| ActivateActCtx(*h, &mut cookie).is_ok());
    let r = (|| -> anyhow::Result<Rc<Browser>> {
        let icc = INITCOMMONCONTROLSEX { dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES };
        let _ = InitCommonControlsEx(&icc);
        let dpi = GetDpiForWindow(owner).max(96);
        let (w, h) = (scale(980, dpi), scale(620, dpi));
        let mut or = RECT::default();
        let _ = GetWindowRect(owner, &mut or);
        let (mut x, mut y) = (or.left + (or.right - or.left - w) / 2, or.top + (or.bottom - or.top - h) / 2);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
            let wa = mi.rcWork;
            x = x.min(wa.right - w).max(wa.left);
            y = y.min(wa.bottom - h).max(wa.top);
        }
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            CLASS,
            &HSTRING::from(title),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            owner,
            None,
            hinst,
            None,
        )?;
        if dark {
            let v = BOOL::from(true);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &v as *const _ as *const _, 4);
            allow_dark(hwnd);
        }
        let left_pane = create_pane(hwnd, hinst, dark, dpi, false)?;
        let right_pane = create_pane(hwnd, hinst, dark, dpi, true)?;

        let child = |class: PCWSTR, text: PCWSTR, style: u32, id: i32| {
            CreateWindowExW(WINDOW_EX_STYLE(0), class, text, WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE, 0, 0, 10, 10, hwnd, HMENU(id as isize as *mut _), hinst, None)
        };
        let button = BS_PUSHBUTTON as u32 | WS_TABSTOP.0;
        let btn_upload = child(w!("BUTTON"), w!("上传 →"), button, ID_UPLOAD)?;
        let btn_download = child(w!("BUTTON"), w!("← 下载"), button, ID_DOWNLOAD)?;
        let btn_mkdir = child(w!("BUTTON"), w!("新建文件夹"), button, ID_MKDIR)?;
        let btn_rename = child(w!("BUTTON"), w!("重命名"), button, ID_RENAME)?;
        let btn_delete = child(w!("BUTTON"), w!("删除"), button, ID_DELETE)?;
        let chk_hidden = child(w!("BUTTON"), w!("显示隐藏文件"), BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0, ID_HIDDEN)?;

        let status = child(w!("STATIC"), w!(""), SS_STATUS, ID_STATUS)?;
        let btn_pause = child(w!("BUTTON"), w!("暂停"), button, ID_PAUSE)?;
        let btn_resume = child(w!("BUTTON"), w!("继续"), button, ID_RESUME)?;
        let btn_cancel = child(w!("BUTTON"), w!("取消"), button, ID_CANCEL)?;
        let btn_close = child(w!("BUTTON"), w!("关闭"), button, ID_CLOSE)?;

        if dark {
            for h in [btn_upload, btn_download, btn_mkdir, btn_rename, btn_delete, chk_hidden, btn_pause, btn_resume, btn_cancel, btn_close] {
                allow_dark(h);
                let _ = SetWindowTheme(h, w!("DarkMode_Explorer"), None);
            }
        }

        let c = if dark { &DARK } else { &LIGHT };
        let b = Rc::new(Browser {
            hwnd,
            link: RefCell::new(link),
            mgmt: Cell::new(mgmt),
            panes: [RefCell::new(left_pane), RefCell::new(right_pane)],
            active_pane: Cell::new(1),
            show_hidden: Cell::new(false),
            btn_upload,
            btn_download,
            btn_mkdir,
            btn_rename,
            btn_delete,
            chk_hidden,
            status,
            btn_pause,
            btn_resume,
            btn_cancel,
            btn_close,
            font: Cell::new(HFONT::default()),
            dark,
            bg: CreateSolidBrush(c.bg),
            field: CreateSolidBrush(c.field),
            failed: Cell::new(false),
            status_override: RefCell::new(None),
            active_xfer: Cell::new(None),
            paused: Cell::new(false),
            last_xfer: RefCell::new(None),
            op_busy: Cell::new(false),
            title: title.to_string(),
            list_slots: [Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None))],
            op_slot: Arc::new(Mutex::new(None)),
            icons: RefCell::new(HashMap::new()),
            on_notice,
            _com: com,
        });
        b.set_font(dpi);
        b.layout();
        b.sort_arrows(0);
        b.sort_arrows(1);
        b.update();
        Ok(b)
    })();
    if let Some(h) = ctx {
        let _ = h;
        let _ = DeactivateActCtx(0, cookie);
    }
    r
}

// ---- behavior ---------------------------------------------------------------------------

impl Browser {
    fn colors(&self) -> &'static Colors {
        if self.dark {
            &DARK
        } else {
            &LIGHT
        }
    }

    fn set_font(&self, dpi: u32) {
        let f = message_font(dpi);
        let old = self.font.replace(f);
        let l = self.panes[0].borrow();
        let r = self.panes[1].borrow();
        let handles = [
            l.header, l.up, l.refresh, l.path, l.list, r.header, r.up, r.refresh, r.path, r.list, self.btn_upload, self.btn_download,
            self.btn_mkdir, self.btn_rename, self.btn_delete, self.chk_hidden, self.status, self.btn_pause, self.btn_resume, self.btn_cancel,
            self.btn_close,
        ];
        for h in handles {
            unsafe {
                SendMessageW(h, WM_SETFONT, WPARAM(f.0 as usize), LPARAM(1));
            }
        }
        if !old.is_invalid() {
            unsafe {
                let _ = DeleteObject(old);
            }
        }
    }

    fn layout(&self) {
        unsafe {
            let dpi = GetDpiForWindow(self.hwnd).max(96);
            let s = |v| scale(v, dpi);
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            let (w, h) = (rc.right, rc.bottom);
            let (m, row, gap) = (s(12), s(28), s(8));
            let mv = |hwnd: HWND, x: i32, y: i32, cx: i32, cy: i32| {
                let _ = MoveWindow(hwnd, x, y, cx.max(0), cy.max(0), TRUE);
            };
            let pane_w = ((w - 3 * m) / 2).max(160);
            let x0 = m;
            let x1 = m + pane_w + m;
            let right_w = (w - m - x1).max(160);

            let hdr_y = m;
            let hdr_h = s(22);
            let chk_w = s(120);
            mv(self.panes[0].borrow().header, x0, hdr_y, pane_w, hdr_h);
            mv(self.panes[1].borrow().header, x1, hdr_y, (right_w - chk_w - gap).max(80), hdr_h);
            mv(self.chk_hidden, w - m - chk_w, hdr_y, chk_w, hdr_h);

            let nav_y = hdr_y + hdr_h + s(4);
            let (bw, rw) = (s(84), s(64));
            for (idx, (px, pw)) in [(x0, pane_w), (x1, right_w)].into_iter().enumerate() {
                let p = self.panes[idx].borrow();
                mv(p.up, px, nav_y, bw, row);
                mv(p.refresh, px + bw + gap, nav_y, rw, row);
                let path_x = px + bw + gap + rw + gap;
                mv(p.path, path_x, nav_y + s(2), (px + pw - path_x).max(40), row - s(4));
            }

            let list_y = nav_y + row + gap;
            let bottom_y = h - m - row;
            let act_y = bottom_y - gap - row;
            let list_h = (act_y - gap - list_y).max(80);
            mv(self.panes[0].borrow().list, x0, list_y, pane_w, list_h);
            mv(self.panes[1].borrow().list, x1, list_y, right_w, list_h);

            // Action toolbar: Upload, Download, Mkdir, Rename, Delete.
            let mut ax = m;
            for (btn, bw) in [
                (self.btn_upload, s(86)),
                (self.btn_download, s(86)),
                (self.btn_mkdir, s(98)),
                (self.btn_rename, s(76)),
                (self.btn_delete, s(68)),
            ] {
                mv(btn, ax, act_y, bw, row);
                ax += bw + gap;
            }

            // Bottom transfer status strip + Pause/Resume/Cancel/Close.
            let cw = s(78);
            let sw = s(64);
            let mut rx = w - m;
            rx -= cw;
            mv(self.btn_close, rx, bottom_y, cw, row);
            rx -= gap + sw;
            mv(self.btn_cancel, rx, bottom_y, sw, row);
            rx -= gap + sw;
            mv(self.btn_resume, rx, bottom_y, sw, row);
            rx -= gap + sw;
            mv(self.btn_pause, rx, bottom_y, sw, row);
            mv(self.status, m, bottom_y, (rx - gap - m).max(80), row);
        }
    }

    fn go(&self, pane_idx: usize, path: String, select: Option<String>) {
        let (is_remote, seq) = {
            let mut p = self.panes[pane_idx].borrow_mut();
            p.seq = p.seq.wrapping_add(1);
            p.loading = true;
            p.select = select;
            (p.is_remote, p.seq)
        };
        let hidden = self.show_hidden.get();
        self.set_status_msg("正在读取…", false);
        self.update();
        let slot = self.list_slots[pane_idx].clone();
        let hwnd = self.hwnd.0 as isize;
        let link = self.link.borrow().clone();
        let _ = std::thread::Builder::new().name("files-browse".into()).spawn(move || {
            let r = if is_remote {
                link.list_dir(&path, hidden, Duration::from_secs(20))
            } else {
                let local = Browse::plain(|| crate::win::shell::browse_places(None));
                browse_dir(&path, hidden, &local)
            };
            *slot.lock().unwrap() = Some((seq, path, r));
            post(hwnd, WM_LISTED, pane_idx);
        });
    }

    fn on_listed(&self, pane_idx: usize) {
        if pane_idx > 1 {
            return;
        }
        let Some((seq, path, r)) = self.list_slots[pane_idx].lock().unwrap().take() else { return };
        let (cur_seq, is_remote, listed_once) = {
            let p = self.panes[pane_idx].borrow();
            (p.seq, p.is_remote, p.listed_once)
        };
        if seq != cur_seq {
            return;
        }
        self.panes[pane_idx].borrow_mut().loading = false;
        match r {
            Ok(list) => {
                if is_remote {
                    LAST_REMOTE.with(|l| *l.borrow_mut() = (self.title.clone(), list.dir.clone()));
                } else {
                    LAST_LOCAL.with(|l| *l.borrow_mut() = list.dir.clone());
                }
                let rows: Vec<Row> = list.entries.iter().map(|e| Row { icon: self.icon(e), e: e.clone() }).collect();
                {
                    let mut p = self.panes[pane_idx].borrow_mut();
                    p.listed_once = true;
                    p.rows = rows;
                    p.cur = list;
                }
                self.resort(pane_idx);
                let want = self.panes[pane_idx].borrow_mut().select.take();
                let at = want
                    .and_then(|target| self.panes[pane_idx].borrow().rows.iter().position(|r| r.e.path == target))
                    .unwrap_or(0);
                self.select_only(pane_idx, at);
                if self.active_xfer.get().is_none() {
                    self.failed.set(false);
                    *self.status_override.borrow_mut() = None;
                }
            }
            Err(_) if !listed_once && !path.is_empty() => return self.go(pane_idx, String::new(), None),
            Err(why) => self.set_status_msg(&why, true),
        }
        self.show_path(pane_idx);
        self.update();
    }

    fn show_path(&self, pane_idx: usize) {
        let p = self.panes[pane_idx].borrow();
        let top = if p.is_remote { REMOTE_TOP } else { LOCAL_TOP };
        let text = if p.cur.dir.is_empty() { top } else { p.cur.dir.as_str() };
        unsafe {
            let _ = SetWindowTextW(p.path, &HSTRING::from(text));
        }
    }

    fn go_typed(&self, pane_idx: usize) {
        let (path_hwnd, list_hwnd, top) = {
            let p = self.panes[pane_idx].borrow();
            (p.path, p.list, if p.is_remote { REMOTE_TOP } else { LOCAL_TOP })
        };
        let mut buf = [0u16; 2048];
        let n = unsafe { GetWindowTextW(path_hwnd, &mut buf) } as usize;
        let typed = String::from_utf16_lossy(&buf[..n]).trim().trim_matches('"').to_string();
        self.go(pane_idx, if typed == top { String::new() } else { typed }, None);
        unsafe {
            let _ = SetFocus(list_hwnd);
        }
    }

    fn go_up(&self, pane_idx: usize) {
        let (parent, from) = {
            let p = self.panes[pane_idx].borrow();
            (p.cur.parent.clone(), p.cur.dir.clone())
        };
        if let Some(par) = parent {
            self.go(pane_idx, par, Some(from));
        }
    }

    fn refresh(&self, pane_idx: usize) {
        let dir = self.panes[pane_idx].borrow().cur.dir.clone();
        let sel = self.selected(pane_idx).first().and_then(|&i| self.panes[pane_idx].borrow().rows.get(i).map(|r| r.e.path.clone()));
        self.go(pane_idx, dir, sel);
    }

    fn activate(&self, pane_idx: usize, row_idx: usize) {
        let row = self.panes[pane_idx].borrow().rows.get(row_idx).map(|r| (r.e.kind, r.e.path.clone()));
        match row {
            Some((k, path)) if k.is_folder() => self.go(pane_idx, path, None),
            Some(_) => {
                if pane_idx == 0 {
                    self.upload();
                } else {
                    self.download();
                }
            }
            None => {}
        }
    }

    fn selected(&self, pane_idx: usize) -> Vec<usize> {
        let list = self.panes[pane_idx].borrow().list;
        let mut out = Vec::new();
        let mut i = -1isize;
        loop {
            i = unsafe { SendMessageW(list, LVM_GETNEXTITEM, WPARAM(i as usize), LPARAM(LVNI_SELECTED as isize)).0 };
            if i < 0 {
                return out;
            }
            out.push(i as usize);
        }
    }

    fn select_only(&self, pane_idx: usize, i: usize) {
        let (list, len) = {
            let p = self.panes[pane_idx].borrow();
            (p.list, p.rows.len())
        };
        let set = |idx: isize, state: LIST_VIEW_ITEM_STATE_FLAGS| unsafe {
            let it = LVITEMW { stateMask: SELECTED_FOCUSED, state, ..Default::default() };
            SendMessageW(list, LVM_SETITEMSTATE, WPARAM(idx as usize), LPARAM(&it as *const _ as isize));
        };
        set(-1, LIST_VIEW_ITEM_STATE_FLAGS(0));
        if i < len {
            set(i as isize, SELECTED_FOCUSED);
            unsafe {
                SendMessageW(list, LVM_ENSUREVISIBLE, WPARAM(i), LPARAM(0));
            }
        }
    }

    fn select_all(&self, pane_idx: usize) {
        let list = self.panes[pane_idx].borrow().list;
        let it = LVITEMW { stateMask: LVIS_SELECTED, state: LVIS_SELECTED, ..Default::default() };
        unsafe {
            SendMessageW(list, LVM_SETITEMSTATE, WPARAM(usize::MAX), LPARAM(&it as *const _ as isize));
        }
    }

    fn selected_entries(&self, pane_idx: usize) -> Vec<DirEntry> {
        let sel = self.selected(pane_idx);
        let p = self.panes[pane_idx].borrow();
        sel.into_iter().filter_map(|i| p.rows.get(i).map(|r| r.e.clone())).collect()
    }

    fn upload(&self) {
        let remote_dir = self.panes[1].borrow().cur.dir.clone();
        if remote_dir.is_empty() {
            return self.set_status_msg("请先在右侧「对方电脑」打开目标文件夹再上传", true);
        }
        let paths: Vec<PathBuf> = self
            .selected_entries(0)
            .into_iter()
            .filter(|e| e.kind != EntryKind::Drive)
            .map(|e| PathBuf::from(e.path))
            .collect();
        if paths.is_empty() {
            return;
        }
        if self.link.borrow().send_to(paths.clone(), Some(remote_dir.clone())) {
            *self.last_xfer.borrow_mut() = Some(LastTransfer::Upload { paths, dest_dir: remote_dir });
            self.paused.set(false);
            self.set_status_msg("正在准备上传…", false);
            (self.on_notice)("正在上传选中文件到对方电脑当前目录…".into());
        } else {
            self.set_status_msg("文件传输连接已断开，请关闭后重试", true);
        }
        self.update();
    }

    fn download(&self) {
        let paths: Vec<String> = self
            .selected_entries(1)
            .into_iter()
            .filter(|e| e.kind != EntryKind::Drive)
            .map(|e| e.path)
            .collect();
        if paths.is_empty() {
            return;
        }
        let local_dir_str = self.panes[0].borrow().cur.dir.clone();
        let local_dir = (!local_dir_str.is_empty()).then(|| PathBuf::from(&local_dir_str));
        let first = self
            .panes[1]
            .borrow()
            .rows
            .iter()
            .find(|r| r.e.path == paths[0])
            .map(|r| r.e.name.clone())
            .unwrap_or_default();
        let label = match paths.len() {
            1 => format!("「{first}」"),
            n => format!("「{first}」等 {n} 项"),
        };
        if self.link.borrow().download_to(paths.clone(), local_dir.clone()) {
            *self.last_xfer.borrow_mut() = Some(LastTransfer::Download { paths, local_dir });
            self.paused.set(false);
            self.set_status_msg(&format!("正在请求对方发送{label}…"), false);
            (self.on_notice)(format!("正在请对方发送{label}…"));
        } else {
            self.set_status_msg("文件传输连接已断开，请关闭后重试", true);
        }
        self.update();
    }

    fn start_remote_op(&self, busy_msg: &str, f: impl FnOnce(FileLink) -> OpOutcome + Send + 'static) {
        if self.op_busy.replace(true) {
            return;
        }
        self.set_status_msg(busy_msg, false);
        self.update();
        let link = self.link.borrow().clone();
        let slot = self.op_slot.clone();
        let hwnd = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new().name("files-op".into()).spawn(move || {
            let outcome = f(link);
            *slot.lock().unwrap() = Some(outcome);
            post(hwnd, WM_OP_DONE, 0);
        });
    }

    fn on_op_done(&self) {
        self.op_busy.set(false);
        let Some(outcome) = self.op_slot.lock().unwrap().take() else { return };
        match outcome {
            OpOutcome::Done { notice, select } => {
                self.set_status_msg(&notice, false);
                let dir = self.panes[1].borrow().cur.dir.clone();
                self.go(1, dir, select);
            }
            OpOutcome::Err(e) => {
                self.set_status_msg(&e, true);
                self.update();
            }
        }
    }

    fn mkdir(&self) {
        if !self.mgmt.get() {
            return;
        }
        let remote_dir = self.panes[1].borrow().cur.dir.clone();
        if remote_dir.is_empty() {
            return;
        }
        let dpi = unsafe { GetDpiForWindow(self.hwnd).max(96) };
        let Some(name) = (unsafe { prompt_name(self.hwnd, "新建远程文件夹", "文件夹名称：", "", self.dark, dpi) }) else {
            return;
        };
        let select_path = PathBuf::from(&remote_dir).join(&name).to_string_lossy().into_owned();
        self.start_remote_op("正在创建文件夹…", move |link| {
            match link.mkdir(&remote_dir, &name, Duration::from_secs(15)) {
                Ok(()) => OpOutcome::Done { notice: format!("已创建文件夹「{name}」"), select: Some(select_path) },
                Err(e) => OpOutcome::Err(e),
            }
        });
    }

    fn rename_selected(&self) {
        if !self.mgmt.get() || self.panes[1].borrow().cur.dir.is_empty() {
            return;
        }
        let entries = self.selected_entries(1);
        let [entry] = entries.as_slice() else { return };
        if entry.kind == EntryKind::Drive || entry.kind == EntryKind::Place {
            return;
        }
        let dpi = unsafe { GetDpiForWindow(self.hwnd).max(96) };
        let Some(new_name) = (unsafe { prompt_name(self.hwnd, "重命名远程文件", "新名称：", &entry.name, self.dark, dpi) }) else {
            return;
        };
        if new_name == entry.name {
            return;
        }
        let old_path = entry.path.clone();
        let select_path = PathBuf::from(&old_path)
            .parent()
            .map(|p| p.join(&new_name).to_string_lossy().into_owned());
        self.start_remote_op("正在重命名…", move |link| {
            match link.rename(&old_path, &new_name, Duration::from_secs(15)) {
                Ok(()) => OpOutcome::Done { notice: format!("已重命名为「{new_name}」"), select: select_path },
                Err(e) => OpOutcome::Err(e),
            }
        });
    }

    fn delete_selected(&self) {
        if !self.mgmt.get() || self.panes[1].borrow().cur.dir.is_empty() {
            return;
        }
        let entries: Vec<DirEntry> = self
            .selected_entries(1)
            .into_iter()
            .filter(|e| e.kind == EntryKind::File || e.kind == EntryKind::Folder)
            .collect();
        if entries.is_empty() {
            return;
        }
        let msg = if entries.len() == 1 {
            format!("确定要永久删除对方电脑上的「{}」吗？此操作无法撤销。", entries[0].name)
        } else {
            format!("确定要永久删除对方电脑上选中的 {} 项吗？此操作无法撤销。", entries.len())
        };
        let ok = unsafe {
            MessageBoxW(
                self.hwnd,
                &HSTRING::from(msg),
                w!("确认删除远程文件"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            ) == IDYES
        };
        if !ok {
            return;
        }
        let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        let count = paths.len();
        self.start_remote_op("正在删除…", move |link| match link.delete(paths, Duration::from_secs(30)) {
            Ok(()) => OpOutcome::Done { notice: format!("已删除 {count} 项"), select: None },
            Err(e) => OpOutcome::Err(e),
        });
    }

    fn toggle_hidden(&self) {
        let checked = unsafe { SendMessageW(self.chk_hidden, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 } == 1;
        self.show_hidden.set(checked);
        self.refresh(0);
        self.refresh(1);
    }

    fn pause_active(&self) {
        if let Some((dir, _)) = self.active_xfer.get() {
            if self.link.borrow().pause(dir) {
                self.set_status_msg("正在暂停传输…", false);
            }
        }
        self.update();
    }

    fn resume_paused(&self) {
        let Some(last) = self.last_xfer.borrow().clone() else { return };
        let ok = match last {
            LastTransfer::Upload { paths, dest_dir } => self.link.borrow().send_to(paths, Some(dest_dir)),
            LastTransfer::Download { paths, local_dir } => self.link.borrow().download_to(paths, local_dir),
        };
        if ok {
            self.paused.set(false);
            self.set_status_msg("正在继续传输（断点续传）…", false);
        } else {
            self.set_status_msg("文件传输连接已断开", true);
        }
        self.update();
    }

    fn cancel_active(&self) {
        if let Some((dir, _)) = self.active_xfer.get() {
            if self.link.borrow().cancel(dir) {
                *self.last_xfer.borrow_mut() = None;
                self.paused.set(false);
                self.set_status_msg("正在取消传输…", false);
            }
        }
        self.update();
    }

    fn handle_file_event(&self, e: &FileEvent) {
        match e {
            FileEvent::Preparing { dir, id, label, .. } => {
                self.active_xfer.set(Some((*dir, *id)));
                self.paused.set(false);
                self.set_status_msg(&format!("正在准备{}{label}…", if *dir == Dir::Send { "上传" } else { "下载" }), false);
            }
            FileEvent::Progress { dir, id, label, done, total, bytes_per_s, .. } => {
                self.active_xfer.set(Some((*dir, *id)));
                self.paused.set(false);
                let pct = if *total > 0 { (*done as f64 / *total as f64 * 100.0).min(100.0) } else { 0.0 };
                let arrow = if *dir == Dir::Send { "↑" } else { "↓" };
                let rate = if *bytes_per_s >= 1.0 { format!("  {}/s", size(*bytes_per_s as u64)) } else { String::new() };
                self.set_status_msg(&format!("{arrow} {label}  {pct:.0}%  ({} / {}){rate}", size(*done), size(*total)), false);
            }
            FileEvent::Paused { dir, id, label, .. } => {
                if self.active_xfer.get() == Some((*dir, *id)) {
                    self.active_xfer.set(None);
                }
                self.paused.set(true);
                self.set_status_msg(&format!("已暂停{label}，可点击「继续」断点续传"), false);
            }
            FileEvent::Done { dir, id, label, total, .. } => {
                if self.active_xfer.get() == Some((*dir, *id)) {
                    self.active_xfer.set(None);
                }
                self.paused.set(false);
                *self.last_xfer.borrow_mut() = None;
                self.set_status_msg(
                    &format!("{}完成：{label}（{}）", if *dir == Dir::Send { "上传" } else { "下载" }, size(*total)),
                    false,
                );
                if *dir == Dir::Send {
                    self.refresh(1);
                } else {
                    self.refresh(0);
                }
            }
            FileEvent::Cancelled { dir, id, label, .. } => {
                if self.active_xfer.get() == Some((*dir, *id)) {
                    self.active_xfer.set(None);
                }
                self.paused.set(false);
                *self.last_xfer.borrow_mut() = None;
                self.set_status_msg(&format!("已取消：{label}"), false);
            }
            FileEvent::Failed { dir, id, label, why } => {
                if self.active_xfer.get() == Some((*dir, *id)) {
                    self.active_xfer.set(None);
                }
                if self.last_xfer.borrow().is_some() {
                    self.paused.set(true);
                }
                self.set_status_msg(&format!("传输失败 {label}：{why}"), true);
            }
            FileEvent::Closed(why) => {
                self.active_xfer.set(None);
                self.set_status_msg(&format!("文件连接已断开（{why}）"), true);
            }
            _ => return,
        }
        self.update();
    }

    fn set_status_msg(&self, text: &str, error: bool) {
        self.failed.set(error);
        *self.status_override.borrow_mut() = Some(text.to_string());
        unsafe {
            let _ = SetWindowTextW(self.status, &HSTRING::from(text));
            let _ = InvalidateRect(self.status, None, TRUE);
        }
    }

    fn update(&self) {
        let l_loading = self.panes[0].borrow().loading;
        let r_loading = self.panes[1].borrow().loading;
        let l_has_parent = self.panes[0].borrow().cur.parent.is_some();
        let r_has_parent = self.panes[1].borrow().cur.parent.is_some();
        let remote_dir = self.panes[1].borrow().cur.dir.clone();

        let l_sel = self.selected_entries(0);
        let r_sel = self.selected_entries(1);
        let can_upload = !l_loading && !remote_dir.is_empty() && !l_sel.is_empty() && l_sel.iter().all(|e| e.kind != EntryKind::Drive);
        let can_download = !r_loading && !r_sel.is_empty() && r_sel.iter().all(|e| e.kind != EntryKind::Drive);

        let mgmt_ok = self.mgmt.get() && !self.op_busy.get() && !r_loading && !remote_dir.is_empty();
        let can_mkdir = mgmt_ok;
        let can_rename = mgmt_ok && r_sel.len() == 1 && matches!(r_sel[0].kind, EntryKind::File | EntryKind::Folder);
        let can_delete = mgmt_ok && !r_sel.is_empty() && r_sel.iter().all(|e| matches!(e.kind, EntryKind::File | EntryKind::Folder));

        let xfer_active = self.active_xfer.get().is_some();
        let can_pause = xfer_active && self.mgmt.get();
        let can_resume = !xfer_active && self.paused.get() && self.last_xfer.borrow().is_some();

        unsafe {
            let _ = EnableWindow(self.panes[0].borrow().up, l_has_parent && !l_loading);
            let _ = EnableWindow(self.panes[1].borrow().up, r_has_parent && !r_loading);
            let _ = EnableWindow(self.btn_upload, can_upload);
            let _ = EnableWindow(self.btn_download, can_download);
            let _ = EnableWindow(self.btn_mkdir, can_mkdir);
            let _ = EnableWindow(self.btn_rename, can_rename);
            let _ = EnableWindow(self.btn_delete, can_delete);
            let _ = EnableWindow(self.btn_pause, can_pause);
            let _ = EnableWindow(self.btn_resume, can_resume);
            let _ = EnableWindow(self.btn_cancel, xfer_active);
        }

        if l_loading || r_loading || self.status_override.borrow().is_some() {
            return;
        }
        let pane_idx = self.active_pane.get().min(1);
        let picked = self.selected_entries(pane_idx);
        let total = self.panes[pane_idx].borrow().rows.len();
        let side = if pane_idx == 0 { "本机" } else { "对方" };
        let text = if picked.is_empty() {
            format!("{side}当前文件夹：{total} 项")
        } else if picked.iter().all(|e| e.kind == EntryKind::File) {
            let bytes: u64 = picked.iter().map(|e| e.size).sum();
            format!("{side}：共 {total} 项，已选 {} 项（{}）", picked.len(), size(bytes))
        } else {
            format!("{side}：共 {total} 项，已选 {} 项", picked.len())
        };
        unsafe {
            let _ = SetWindowTextW(self.status, &HSTRING::from(text));
            let _ = InvalidateRect(self.status, None, TRUE);
        }
    }

    fn resort(&self, pane_idx: usize) {
        let (list, n) = {
            let mut p = self.panes[pane_idx].borrow_mut();
            let (col, asc) = p.sort;
            if !p.cur.dir.is_empty() {
                p.rows.sort_by(|a, b| {
                    let o = match col {
                        1 => a.e.modified_ms.cmp(&b.e.modified_ms),
                        2 => a.e.size.cmp(&b.e.size),
                        _ => std::cmp::Ordering::Equal,
                    }
                    .then_with(|| natural_cmp(&a.e.name, &b.e.name));
                    let o = if asc { o } else { o.reverse() };
                    b.e.kind.is_folder().cmp(&a.e.kind.is_folder()).then(o)
                });
            }
            (p.list, p.rows.len())
        };
        unsafe {
            SendMessageW(list, LVM_SETITEMCOUNT, WPARAM(n), LPARAM(0));
            let _ = InvalidateRect(list, None, TRUE);
        }
    }

    fn on_column(&self, pane_idx: usize, col: i32) {
        {
            let mut p = self.panes[pane_idx].borrow_mut();
            let (c, asc) = p.sort;
            p.sort = if c == col { (col, !asc) } else { (col, col == 0) };
        }
        let keep: Vec<String> = self
            .selected(pane_idx)
            .into_iter()
            .filter_map(|i| self.panes[pane_idx].borrow().rows.get(i).map(|r| r.e.path.clone()))
            .collect();
        self.resort(pane_idx);
        self.sort_arrows(pane_idx);
        self.select_only(pane_idx, usize::MAX);
        let p = self.panes[pane_idx].borrow();
        for (i, r) in p.rows.iter().enumerate() {
            if keep.contains(&r.e.path) {
                let it = LVITEMW { stateMask: LVIS_SELECTED, state: LVIS_SELECTED, ..Default::default() };
                unsafe {
                    SendMessageW(p.list, LVM_SETITEMSTATE, WPARAM(i), LPARAM(&it as *const _ as isize));
                }
            }
        }
    }

    fn sort_arrows(&self, pane_idx: usize) {
        let (list, (col, asc)) = {
            let p = self.panes[pane_idx].borrow();
            (p.list, p.sort)
        };
        unsafe {
            let header = HWND(SendMessageW(list, LVM_GETHEADER, WPARAM(0), LPARAM(0)).0 as *mut _);
            for i in 0..3 {
                let mut it = HDITEMW { mask: HDI_FORMAT, ..Default::default() };
                SendMessageW(header, HDM_GETITEMW, WPARAM(i), LPARAM(&mut it as *mut _ as isize));
                it.fmt = HEADER_CONTROL_FORMAT_FLAGS(it.fmt.0 & !(HDF_SORTUP.0 | HDF_SORTDOWN.0));
                if i as i32 == col {
                    it.fmt = HEADER_CONTROL_FORMAT_FLAGS(it.fmt.0 | if asc { HDF_SORTUP.0 } else { HDF_SORTDOWN.0 });
                }
                SendMessageW(header, HDM_SETITEMW, WPARAM(i), LPARAM(&it as *const _ as isize));
            }
        }
    }

    fn icon(&self, e: &DirEntry) -> i32 {
        let key = match e.kind {
            EntryKind::Drive => "<drive>".to_string(),
            EntryKind::File => e.name.rsplit_once('.').map(|(_, x)| x.to_lowercase()).unwrap_or_default(),
            _ => "<folder>".to_string(),
        };
        if let Some(&i) = self.icons.borrow().get(&key) {
            return i;
        }
        let i = unsafe {
            if e.kind == EntryKind::Drive {
                let mut sii = SHSTOCKICONINFO { cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
                match SHGetStockIconInfo(SIID_DRIVEFIXED, SHGSI_SYSICONINDEX | SHGSI_SMALLICON, &mut sii) {
                    Ok(()) => sii.iSysImageIndex,
                    Err(_) => 0,
                }
            } else {
                let (name, attrs) = if e.kind == EntryKind::File { (format!("x.{key}"), FILE_ATTRIBUTE_NORMAL) } else { ("folder".into(), FILE_ATTRIBUTE_DIRECTORY) };
                let mut fi = SHFILEINFOW::default();
                SHGetFileInfoW(
                    &HSTRING::from(name),
                    attrs,
                    Some(&mut fi),
                    std::mem::size_of::<SHFILEINFOW>() as u32,
                    SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
                );
                fi.iIcon
            }
        };
        self.icons.borrow_mut().insert(key, i);
        i
    }

    unsafe fn disp_info(&self, pane_idx: usize, d: &mut NMLVDISPINFOW) {
        let p = self.panes[pane_idx].borrow();
        let Some(r) = p.rows.get(d.item.iItem as usize) else { return };
        if d.item.mask.0 & LVIF_IMAGE.0 != 0 {
            d.item.iImage = r.icon;
        }
        if d.item.mask.0 & LVIF_TEXT.0 != 0 && !d.item.pszText.is_null() && d.item.cchTextMax > 0 {
            let text = match d.item.iSubItem {
                0 => r.e.name.clone(),
                1 => date(r.e.modified_ms),
                2 if r.e.kind == EntryKind::File => size(r.e.size),
                _ => String::new(),
            };
            let max = d.item.cchTextMax as usize - 1;
            let mut n = 0;
            for (i, u) in text.encode_utf16().take(max).enumerate() {
                *d.item.pszText.0.add(i) = u;
                n = i + 1;
            }
            *d.item.pszText.0.add(n) = 0;
        }
    }

    unsafe fn on_notify(&self, n: &NMHDR, lparam: LPARAM) -> Option<LRESULT> {
        let pane_idx = match n.idFrom as i32 {
            ID_L_LIST => 0,
            ID_R_LIST => 1,
            _ => return None,
        };
        match n.code {
            NM_SETFOCUS => {
                self.active_pane.set(pane_idx);
                if self.active_xfer.get().is_none() && !self.failed.get() {
                    *self.status_override.borrow_mut() = None;
                }
                self.update();
            }
            LVN_GETDISPINFOW => self.disp_info(pane_idx, &mut *(lparam.0 as *mut NMLVDISPINFOW)),
            NM_DBLCLK => {
                self.active_pane.set(pane_idx);
                let a = &*(lparam.0 as *const NMITEMACTIVATE);
                if a.iItem >= 0 {
                    self.activate(pane_idx, a.iItem as usize);
                }
            }
            NM_RETURN => {
                self.active_pane.set(pane_idx);
                self.activate_selected(pane_idx);
            }
            LVN_COLUMNCLICK => self.on_column(pane_idx, (*(lparam.0 as *const NMLISTVIEW)).iSubItem),
            LVN_ITEMCHANGED | LVN_ODSTATECHANGED => {
                self.active_pane.set(pane_idx);
                if self.active_xfer.get().is_none() && !self.failed.get() {
                    *self.status_override.borrow_mut() = None;
                }
                self.update();
            }
            LVN_KEYDOWN => {
                self.active_pane.set(pane_idx);
                let k = (*(lparam.0 as *const NMLVKEYDOWN)).wVKey;
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                match k {
                    k if k == VK_BACK.0 => self.go_up(pane_idx),
                    k if k == VK_F5.0 => self.refresh(pane_idx),
                    k if k == VK_F2.0 && pane_idx == 1 => self.rename_selected(),
                    k if k == VK_DELETE.0 && pane_idx == 1 => self.delete_selected(),
                    k if k == VK_ESCAPE.0 => {
                        let _ = DestroyWindow(self.hwnd);
                    }
                    0x41 if ctrl => self.select_all(pane_idx),
                    _ => {}
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn activate_selected(&self, pane_idx: usize) {
        let sel = self.selected(pane_idx);
        if sel.is_empty() {
            return;
        }
        let is_single_folder = sel.len() == 1 && self.panes[pane_idx].borrow().rows.get(sel[0]).is_some_and(|r| r.e.kind.is_folder());
        if is_single_folder {
            self.activate(pane_idx, sel[0]);
        } else if pane_idx == 0 {
            self.upload();
        } else {
            self.download();
        }
    }

    fn handle_enter(&self, focus: HWND) -> bool {
        if focus == self.panes[0].borrow().path {
            self.go_typed(0);
            return true;
        }
        if focus == self.panes[1].borrow().path {
            self.go_typed(1);
            return true;
        }
        if focus == self.panes[0].borrow().list {
            self.activate_selected(0);
            return true;
        }
        if focus == self.panes[1].borrow().list {
            self.activate_selected(1);
            return true;
        }
        false
    }
}

/// Minimal Win32 modal input prompt for新建文件夹 / 重命名.
unsafe fn prompt_name(parent: HWND, title: &str, label_text: &str, initial: &str, dark: bool, dpi: u32) -> Option<String> {
    struct PromptState {
        edit: HWND,
        bg: HBRUSH,
        field: HBRUSH,
        font: HFONT,
        dark: bool,
        done: Option<Option<String>>,
    }
    thread_local! {
        static PROMPT_ST: RefCell<Option<PromptState>> = const { RefCell::new(None) };
    }
    unsafe extern "system" fn prompt_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_ERASEBKGND => {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                PROMPT_ST.with(|s| {
                    if let Some(st) = s.borrow().as_ref() {
                        FillRect(HDC(wparam.0 as *mut _), &rc, st.bg);
                    }
                });
                LRESULT(1)
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => PROMPT_ST.with(|s| {
                let b = s.borrow();
                if let Some(st) = b.as_ref() {
                    let c = if st.dark { &DARK } else { &LIGHT };
                    let dc = HDC(wparam.0 as *mut _);
                    SetTextColor(dc, c.text);
                    SetBkColor(dc, c.bg);
                    LRESULT(st.bg.0 as isize)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }),
            WM_CTLCOLOREDIT => PROMPT_ST.with(|s| {
                let b = s.borrow();
                if let Some(st) = b.as_ref() {
                    let c = if st.dark { &DARK } else { &LIGHT };
                    let dc = HDC(wparam.0 as *mut _);
                    SetTextColor(dc, c.text);
                    SetBkColor(dc, c.field);
                    LRESULT(st.field.0 as isize)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }),
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                if id == IDOK.0 {
                    let val = PROMPT_ST.with(|s| {
                        s.borrow().as_ref().map(|st| {
                            let mut buf = [0u16; 512];
                            let n = GetWindowTextW(st.edit, &mut buf) as usize;
                            String::from_utf16_lossy(&buf[..n]).trim().to_string()
                        })
                    });
                    if let Some(v) = val.filter(|v| !v.is_empty()) {
                        PROMPT_ST.with(|s| {
                            if let Some(st) = s.borrow_mut().as_mut() {
                                st.done = Some(Some(v));
                            }
                        });
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                } else if id == IDCANCEL.0 {
                    PROMPT_ST.with(|s| {
                        if let Some(st) = s.borrow_mut().as_mut() {
                            st.done = Some(None);
                        }
                    });
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                PROMPT_ST.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.done = Some(None);
                    }
                });
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    static REG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
    let _ = *REG.get_or_init(|| {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(prompt_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PROMPT_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc) != 0
    });

    let s = |v| scale(v, dpi);
    let (w, h) = (s(380), s(148));
    let mut pr = RECT::default();
    let _ = GetWindowRect(parent, &mut pr);
    let (x, y) = (pr.left + (pr.right - pr.left - w) / 2, pr.top + (pr.bottom - pr.top - h) / 2);

    let c = if dark { &DARK } else { &LIGHT };
    let font = message_font(dpi);
    let bg = CreateSolidBrush(c.bg);
    let field = CreateSolidBrush(c.field);

    let hwnd = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        PROMPT_CLASS,
        &HSTRING::from(title),
        WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
        x,
        y,
        w,
        h,
        parent,
        None,
        hinst,
        None,
    )
    .ok()?;
    if dark {
        let v = BOOL::from(true);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &v as *const _ as *const _, 4);
        allow_dark(hwnd);
    }

    let mut cr = RECT::default();
    let _ = GetClientRect(hwnd, &mut cr);
    let cw = cr.right;
    let m = s(14);
    let lbl = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        &HSTRING::from(label_text),
        WINDOW_STYLE(SS_STATUS) | WS_CHILD | WS_VISIBLE,
        m,
        m,
        cw - 2 * m,
        s(20),
        hwnd,
        None,
        hinst,
        None,
    )
    .ok()?;
    let edit = CreateWindowExW(
        if dark { WINDOW_EX_STYLE(0) } else { WS_EX_CLIENTEDGE },
        w!("EDIT"),
        &HSTRING::from(initial),
        WINDOW_STYLE(ES_AUTOHSCROLL as u32 | WS_TABSTOP.0 | if dark { WS_BORDER.0 } else { 0 }) | WS_CHILD | WS_VISIBLE,
        m,
        m + s(24),
        cw - 2 * m,
        s(26),
        hwnd,
        None,
        hinst,
        None,
    )
    .ok()?;
    let ok_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("确定"),
        WINDOW_STYLE(BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0) | WS_CHILD | WS_VISIBLE,
        cw - m - s(168),
        m + s(60),
        s(80),
        s(28),
        hwnd,
        HMENU(IDOK.0 as isize as *mut _),
        hinst,
        None,
    )
    .ok()?;
    let cancel_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(BS_PUSHBUTTON as u32 | WS_TABSTOP.0) | WS_CHILD | WS_VISIBLE,
        cw - m - s(80),
        m + s(60),
        s(80),
        s(28),
        hwnd,
        HMENU(IDCANCEL.0 as isize as *mut _),
        hinst,
        None,
    )
    .ok()?;
    if dark {
        allow_dark(edit);
        let _ = SetWindowTheme(edit, w!("DarkMode_CFD"), None);
        for b in [ok_btn, cancel_btn] {
            allow_dark(b);
            let _ = SetWindowTheme(b, w!("DarkMode_Explorer"), None);
        }
    }
    for h in [lbl, edit, ok_btn, cancel_btn] {
        SendMessageW(h, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }

    PROMPT_ST.with(|s| *s.borrow_mut() = Some(PromptState { edit, bg, field, font, dark, done: None }));
    let _ = EnableWindow(parent, false);
    let _ = SetFocus(edit);
    SendMessageW(edit, EM_SETSEL, WPARAM(0), LPARAM(-1));

    let mut msg = MSG::default();
    while IsWindow(hwnd).as_bool() && GetMessageW(&mut msg, None, 0, 0).0 > 0 {
        if !IsDialogMessageW(hwnd, &msg).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if PROMPT_ST.with(|s| s.borrow().as_ref().is_some_and(|st| st.done.is_some())) {
            break;
        }
    }
    let _ = EnableWindow(parent, true);
    let _ = SetActiveWindow(parent);
    if IsWindow(hwnd).as_bool() {
        let _ = DestroyWindow(hwnd);
    }
    let res = PROMPT_ST.with(|s| s.borrow_mut().take()).and_then(|st| {
        let _ = DeleteObject(st.bg);
        let _ = DeleteObject(st.field);
        let _ = DeleteObject(st.font);
        st.done.flatten()
    });
    res
}

fn date(ms: u64) -> String {
    if ms == 0 {
        return String::new();
    }
    let ft = ms * 10_000 + 116_444_736_000_000_000;
    let utc = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let mut local = FILETIME::default();
    if unsafe { FileTimeToLocalFileTime(&utc, &mut local) }.is_err() {
        return String::new();
    }
    let t = ((local.dwHighDateTime as u64) << 32 | local.dwLowDateTime as u64) / 10_000_000;
    let (days, secs) = ((t / 86_400) as i64 - 134_774, t % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y}/{m:02}/{d:02} {:02}:{:02}", secs / 3600, secs / 60 % 60)
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(b) = current().filter(|b| b.hwnd == hwnd) else { return DefWindowProcW(hwnd, msg, wparam, lparam) };
    match msg {
        WM_LISTED => b.on_listed(wparam.0),
        WM_OP_DONE => b.on_op_done(),
        WM_SIZE => b.layout(),
        WM_GETMINMAXINFO => {
            let mi = &mut *(lparam.0 as *mut MINMAXINFO);
            let dpi = GetDpiForWindow(hwnd).max(96);
            mi.ptMinTrackSize = POINT { x: scale(720, dpi), y: scale(440, dpi) };
        }
        WM_DPICHANGED => {
            let r = &*(lparam.0 as *const RECT);
            let dpi = (wparam.0 & 0xFFFF) as u32;
            b.set_font(dpi);
            let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            for idx in 0..2 {
                let list = b.panes[idx].borrow().list;
                for (i, w) in [220, 125, 85].into_iter().enumerate() {
                    SendMessageW(list, LVM_SETCOLUMNWIDTH, WPARAM(i), LPARAM(scale(w, dpi) as isize));
                }
            }
            b.layout();
        }
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            FillRect(HDC(wparam.0 as *mut _), &rc, b.bg);
            return LRESULT(1);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let dc = HDC(wparam.0 as *mut _);
            let c = b.colors();
            let fg = if lparam.0 == b.status.0 as isize {
                if b.failed.get() { c.error } else { c.dim }
            } else {
                c.text
            };
            SetTextColor(dc, fg);
            SetBkColor(dc, c.bg);
            return LRESULT(b.bg.0 as isize);
        }
        WM_CTLCOLOREDIT => {
            let dc = HDC(wparam.0 as *mut _);
            let c = b.colors();
            SetTextColor(dc, c.text);
            SetBkColor(dc, c.field);
            return LRESULT(b.field.0 as isize);
        }
        WM_NOTIFY => {
            if let Some(r) = b.on_notify(&*(lparam.0 as *const NMHDR), lparam) {
                return r;
            }
        }
        WM_COMMAND => {
            let (id, code) = ((wparam.0 & 0xFFFF) as i32, (wparam.0 >> 16) as u32);
            match id {
                ID_L_UP => b.go_up(0),
                ID_L_REFRESH => b.refresh(0),
                ID_L_PATH if code == EN_SETFOCUS => {
                    SendMessageW(b.panes[0].borrow().path, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
                ID_R_UP => b.go_up(1),
                ID_R_REFRESH => b.refresh(1),
                ID_R_PATH if code == EN_SETFOCUS => {
                    SendMessageW(b.panes[1].borrow().path, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
                ID_UPLOAD => b.upload(),
                ID_DOWNLOAD => b.download(),
                ID_MKDIR => b.mkdir(),
                ID_RENAME => b.rename_selected(),
                ID_DELETE => b.delete_selected(),
                ID_HIDDEN => b.toggle_hidden(),
                ID_PAUSE => b.pause_active(),
                ID_RESUME => b.resume_paused(),
                ID_CANCEL => b.cancel_active(),
                ID_CLOSE => {
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            OPEN.with(|o| *o.borrow_mut() = None);
            let _ = DeleteObject(b.font.get());
            let _ = DeleteObject(b.bg);
            let _ = DeleteObject(b.field);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
