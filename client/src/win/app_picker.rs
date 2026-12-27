//! Non-modal Win32 application picker for single-app handoff.
//!
//! Shares the viewer's main message loop (matching `browse.rs`'s main window architecture) so it
//! never nests a blocking `GetMessageW` loop or triggers `RefCell` re-entrancy panics.

use crate::proto::{
    AppEntry, AppListReply, APP_ELEV_ELEVATED, APP_ELEV_UNKNOWN, PRIVACY_MODE_COVER,
    PRIVACY_MODE_DISPLAYS_OFF,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, SetBkColor, SetBkMode, SetTextColor,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE, FW_NORMAL, HBRUSH, HDC, HFONT,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("uulan.app_picker");
const ID_LIST: usize = 101;
const ID_REFRESH: usize = 102;
const ID_RADIO_DARK: usize = 103;
const ID_RADIO_COVER: usize = 104;
const ID_ATTACH: usize = 105;
const ID_CANCEL: usize = 106;

type RefreshCb = Rc<dyn Fn() -> u32>;
type AttachCb = Rc<dyn Fn(u64, String, u8)>;

/// Immutable Win32 handles live directly on `Picker` (no outer `RefCell`), so synchronous
/// re-entrant Win32 messages (`WM_CTLCOLOR*`, `WM_SIZE`, `WM_ERASEBKGND`) triggered by
/// `SetWindowTextW` / `SendMessageW` / `EnableWindow` can never collide with mutable borrows.
struct Picker {
    hwnd: HWND,
    status: HWND,
    list: HWND,
    btn_refresh: HWND,
    radio_dark: HWND,
    radio_cover: HWND,
    btn_attach: HWND,
    btn_cancel: HWND,
    font: HFONT,
    bg: HBRUSH,
    field: HBRUSH,
    dark: bool,
    pending_req: Cell<u32>,
    items: RefCell<Vec<AppEntry>>,
    on_refresh: RefCell<RefreshCb>,
    on_attach: RefCell<AttachCb>,
}

thread_local! {
    static PICKER: RefCell<Option<Rc<Picker>>> = const { RefCell::new(None) };
}

fn current() -> Option<Rc<Picker>> {
    PICKER.with(|c| c.borrow().clone())
}

fn register() -> bool {
    static DONE: OnceLock<bool> = OnceLock::new();
    *DONE.get_or_init(|| unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc) != 0
    })
}

fn dpi_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    (if dpi == 0 { 96 } else { dpi }) as f32 / 96.0
}

fn make_font(scale: f32) -> HFONT {
    unsafe {
        CreateFontW(
            -(14.0 * scale) as i32,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            0,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Segoe UI"),
        )
    }
}

fn set_font(hwnd: HWND, font: HFONT) {
    unsafe {
        SendMessageW(hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
}

fn set_text(hwnd: HWND, s: &str) {
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(s));
    }
}

fn layout(p: &Picker) {
    unsafe {
        let mut rc = RECT::default();
        let _ = GetClientRect(p.hwnd, &mut rc);
        let s = dpi_scale(p.hwnd);
        let pad = (14.0 * s) as i32;
        let gap = (8.0 * s) as i32;
        let w = (rc.right - rc.left).max(320);
        let h = (rc.bottom - rc.top).max(260);
        let btn_w = (88.0 * s) as i32;
        let btn_h = (30.0 * s) as i32;
        let row_h = (24.0 * s) as i32;

        // Top row: status label + Refresh button
        let _ = MoveWindow(p.status, pad, pad + (4.0 * s) as i32, w - pad * 2 - btn_w - gap, row_h, true);
        let _ = MoveWindow(p.btn_refresh, w - pad - btn_w, pad, btn_w, btn_h, true);

        // Bottom controls
        let bottom_btn_y = h - pad - btn_h;
        let radio2_y = bottom_btn_y - gap - row_h;
        let radio1_y = radio2_y - (4.0 * s) as i32 - row_h;

        let list_top = pad + btn_h + gap;
        let list_h = (radio1_y - gap - list_top).max(80);
        let _ = MoveWindow(p.list, pad, list_top, w - pad * 2, list_h, true);

        let _ = MoveWindow(p.radio_dark, pad, radio1_y, w - pad * 2, row_h, true);
        let _ = MoveWindow(p.radio_cover, pad, radio2_y, w - pad * 2, row_h, true);

        let cancel_x = w - pad - btn_w;
        let attach_x = cancel_x - gap - (104.0 * s) as i32;
        let _ = MoveWindow(p.btn_attach, attach_x, bottom_btn_y, (104.0 * s) as i32, btn_h, true);
        let _ = MoveWindow(p.btn_cancel, cancel_x, bottom_btn_y, btn_w, btn_h, true);
    }
}

fn trigger_refresh(p: &Picker) {
    set_text(p.status, "正在刷新对方运行中的应用…");
    let cb = p.on_refresh.borrow().clone();
    let req = cb();
    p.pending_req.set(req);
}

/// Opens (or focuses & refreshes) the single non-modal app handoff picker window for this session.
pub fn open(
    owner: HWND,
    dark: bool,
    on_refresh: Box<dyn Fn() -> u32>,
    on_attach: Box<dyn Fn(u64, String, u8)>,
) {
    let on_refresh: RefreshCb = Rc::from(on_refresh);
    let on_attach: AttachCb = Rc::from(on_attach);
    if let Some(existing) = current() {
        *existing.on_refresh.borrow_mut() = on_refresh;
        *existing.on_attach.borrow_mut() = on_attach;
        trigger_refresh(&existing);
        unsafe {
            let _ = ShowWindow(existing.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(existing.hwnd);
        }
        return;
    }
    if !register() {
        return;
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let s = dpi_scale(owner);
        let w = (540.0 * s) as i32;
        let h = (440.0 * s) as i32;
        let mut orc = RECT::default();
        let _ = GetWindowRect(owner, &mut orc);
        let x = orc.left + ((orc.right - orc.left - w) / 2).max(0);
        let y = orc.top + ((orc.bottom - orc.top - h) / 2).max(0);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("接力应用 — 选择对方电脑上的窗口"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            owner,
            None,
            hinst,
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        let dark_val: i32 = if dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );

        let font = make_font(dpi_scale(hwnd));
        let bg = CreateSolidBrush(COLORREF(if dark { 0x202020 } else { 0xF5F5F5 }));
        let field = CreateSolidBrush(COLORREF(if dark { 0x2B2B2B } else { 0xFFFFFF }));

        let mk = |cls: PCWSTR, text: PCWSTR, style: WINDOW_STYLE, ex: WINDOW_EX_STYLE, id: usize| -> Option<HWND> {
            let h = CreateWindowExW(ex, cls, text, WS_CHILD | WS_VISIBLE | style, 0, 0, 10, 10, hwnd, HMENU(id as *mut _), hinst, None).ok()?;
            set_font(h, font);
            Some(h)
        };

        let (Some(status), Some(btn_refresh), Some(list), Some(radio_dark), Some(radio_cover), Some(btn_attach), Some(btn_cancel)) = (
            mk(w!("STATIC"), w!("正在获取对方运行中的应用…"), WINDOW_STYLE(0), WINDOW_EX_STYLE(0), 0),
            mk(w!("BUTTON"), w!("刷新"), WINDOW_STYLE(BS_PUSHBUTTON as u32), WINDOW_EX_STYLE(0), ID_REFRESH),
            mk(
                w!("LISTBOX"),
                w!(""),
                WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32) | WS_VSCROLL | WS_BORDER | WS_TABSTOP,
                WINDOW_EX_STYLE(0),
                ID_LIST,
            ),
            mk(
                w!("BUTTON"),
                w!("关闭对方全部实体显示器（不支持时自动盖隐私屏）"),
                WINDOW_STYLE(BS_AUTORADIOBUTTON as u32) | WS_GROUP | WS_TABSTOP,
                WINDOW_EX_STYLE(0),
                ID_RADIO_DARK,
            ),
            mk(
                w!("BUTTON"),
                w!("仅盖隐私屏（不关闭对方显示器）"),
                WINDOW_STYLE(BS_AUTORADIOBUTTON as u32) | WS_TABSTOP,
                WINDOW_EX_STYLE(0),
                ID_RADIO_COVER,
            ),
            mk(w!("BUTTON"), w!("开始接力"), WINDOW_STYLE(BS_DEFPUSHBUTTON as u32) | WS_TABSTOP, WINDOW_EX_STYLE(0), ID_ATTACH),
            mk(w!("BUTTON"), w!("取消"), WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP, WINDOW_EX_STYLE(0), ID_CANCEL),
        ) else {
            let _ = DeleteObject(font);
            let _ = DeleteObject(bg);
            let _ = DeleteObject(field);
            let _ = DestroyWindow(hwnd);
            return;
        };

        // Default privacy policy: auto displays-off (falling back to cover).
        SendMessageW(radio_dark, BM_SETCHECK, WPARAM(1), LPARAM(0));
        let _ = EnableWindow(btn_attach, false);

        let picker = Rc::new(Picker {
            hwnd,
            status,
            list,
            btn_refresh,
            radio_dark,
            radio_cover,
            btn_attach,
            btn_cancel,
            font,
            bg,
            field,
            dark,
            pending_req: Cell::new(0),
            items: RefCell::new(Vec::new()),
            on_refresh: RefCell::new(on_refresh),
            on_attach: RefCell::new(on_attach),
        });
        PICKER.with(|c| *c.borrow_mut() = Some(picker.clone()));
        layout(&picker);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let req_id = {
            let cb = picker.on_refresh.borrow().clone();
            cb()
        };
        picker.pending_req.set(req_id);
    }
}

/// Updates the open picker with an asynchronous `Event::AppList` reply from the host.
pub fn on_list(reply: &AppListReply) {
    let Some(p) = current() else {
        return;
    };
    let pending = p.pending_req.get();
    if pending != 0 && reply.request_id != 0 && reply.request_id < pending {
        return; // stale response
    }
    if !reply.ok {
        p.items.borrow_mut().clear();
        unsafe {
            SendMessageW(p.list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            let _ = EnableWindow(p.btn_attach, false);
        }
        set_text(
            p.status,
            if reply.message.is_empty() { "获取应用列表失败" } else { &reply.message },
        );
        return;
    }
    let lines: Vec<HSTRING> = reply
        .items
        .iter()
        .map(|item| {
            let badge = match item.elevation {
                APP_ELEV_ELEVATED => "  [管理员]",
                APP_ELEV_UNKNOWN => "  [高权限]",
                _ => "",
            };
            HSTRING::from(format!("{}  —  {}{}", item.title, item.exe, badge))
        })
        .collect();
    let count = reply.items.len();
    *p.items.borrow_mut() = reply.items.clone();

    unsafe {
        SendMessageW(p.list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        for wide in &lines {
            SendMessageW(p.list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        }
        if count == 0 {
            set_text(p.status, "对方当前没有可接力的可见应用窗口");
            let _ = EnableWindow(p.btn_attach, false);
        } else {
            set_text(p.status, &format!("共 {} 个应用（双击或点击「开始接力」）", count));
            SendMessageW(p.list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
            let _ = EnableWindow(p.btn_attach, true);
        }
    }
}

/// Keeps the picker open and shows an error message if attach failed.
pub fn on_error(msg: &str) {
    let Some(p) = current() else {
        return;
    };
    set_text(p.status, msg);
    unsafe {
        let has_sel = SendMessageW(p.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 >= 0;
        let _ = EnableWindow(p.btn_attach, has_sel);
    }
}

/// Closes the picker window if open (called on attach success, disconnect, or viewer teardown).
pub fn close() {
    if let Some(p) = current() {
        unsafe {
            let _ = DestroyWindow(p.hwnd);
        }
    }
}

/// Handles dialog navigation, Enter (attach), and Escape (close) inside the picker window.
pub fn pre_translate(msg: &MSG) -> bool {
    let Some(p) = current() else {
        return false;
    };
    unsafe {
        if msg.hwnd != p.hwnd && !IsChild(p.hwnd, msg.hwnd).as_bool() {
            return false;
        }
        if msg.message == WM_KEYDOWN {
            if msg.wParam.0 == VK_ESCAPE.0 as usize {
                let _ = DestroyWindow(p.hwnd);
                return true;
            }
            if msg.wParam.0 == VK_RETURN.0 as usize {
                trigger_attach(&p);
                return true;
            }
        }
        IsDialogMessageW(p.hwnd, msg).as_bool()
    }
}

fn trigger_attach(p: &Rc<Picker>) {
    let idx = unsafe { SendMessageW(p.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    if idx < 0 {
        return;
    }
    let picked = {
        let items = p.items.borrow();
        let Some(item) = items.get(idx as usize) else {
            return;
        };
        (item.item_id, item.title.clone())
    };
    let dark_checked = unsafe { SendMessageW(p.radio_dark, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 != 0 };
    let mode = if dark_checked { PRIVACY_MODE_DISPLAYS_OFF } else { PRIVACY_MODE_COVER };
    set_text(p.status, &format!("正在接力「{}」…", picked.1));
    unsafe {
        let _ = EnableWindow(p.btn_attach, false);
    }
    let cb = p.on_attach.borrow().clone();
    cb(picked.0, picked.1, mode);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(p) = current() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_SIZE => {
            layout(&p);
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut _);
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, COLORREF(if p.dark { 0xEAEAEA } else { 0x1A1A1A }));
            LRESULT(p.bg.0 as isize)
        }
        WM_CTLCOLORLISTBOX => {
            let hdc = HDC(wparam.0 as *mut _);
            SetBkColor(hdc, COLORREF(if p.dark { 0x2B2B2B } else { 0xFFFFFF }));
            SetTextColor(hdc, COLORREF(if p.dark { 0xEAEAEA } else { 0x1A1A1A }));
            LRESULT(p.field.0 as isize)
        }
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            windows::Win32::Graphics::Gdi::FillRect(HDC(wparam.0 as *mut _), &rc, p.bg);
            LRESULT(1)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as usize;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            match (id, code) {
                (ID_REFRESH, BN_CLICKED) => trigger_refresh(&p),
                (ID_LIST, LBN_SELCHANGE) => {
                    let has_sel = SendMessageW(p.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 >= 0;
                    let _ = EnableWindow(p.btn_attach, has_sel);
                }
                (ID_LIST, LBN_DBLCLK) | (ID_ATTACH, BN_CLICKED) => trigger_attach(&p),
                (ID_CANCEL, BN_CLICKED) => {
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let removed = PICKER.with(|c| c.borrow_mut().take());
            if let Some(rc) = removed {
                let _ = DeleteObject(rc.font);
                let _ = DeleteObject(rc.bg);
                let _ = DeleteObject(rc.field);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
