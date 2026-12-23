//! Floating status bar shown on the Windows host while a remote viewer is connected.
//! Excluded from Desktop Duplication / GDI capture (`WDA_EXCLUDEFROMCAPTURE`) so the viewer
//! never sees it, and non-activating (`WS_EX_NOACTIVATE`) so it never steals focus.
//! Provides one-click freeze/resume remote input, one-click disconnect, and a local-only
//! `Ctrl+Alt+L` hotkey.

use super::log;
use anyhow::{anyhow, Result};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_MENU, VK_RCONTROL, VK_RMENU,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("uulan.hosthud");
const WDA_EXCLUDEFROMCAPTURE: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x11);
const WM_APP_HIDDEN: u32 = WM_APP + 1;
const WM_APP_FROZEN: u32 = WM_APP + 2;
const TIMER_TOPMOST: usize = 1;
const VK_L: u32 = 0x4C;

pub struct Options {
    pub peer: String,
    pub on_toggle_freeze: Arc<dyn Fn() -> bool + Send + Sync>,
    pub on_disconnect: Arc<dyn Fn() + Send + Sync>,
}

pub struct Hud {
    thread_id: u32,
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
}

impl Hud {
    pub fn start(opts: Options) -> Result<Hud> {
        let (tx, rx) = sync_channel::<Result<(u32, isize)>>(1);
        let thread = std::thread::Builder::new().name("host-hud".into()).spawn(move || unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let tid = GetCurrentThreadId();
            let hmod = GetModuleHandleW(None).unwrap_or_default();
            let cls = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: hmod.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassExW(&cls);

            let (w, h) = hud_size(96, false);
            let (x, y) = initial_pos(w);
            // Start layered + click-through (`WS_EX_TRANSPARENT`) so remote injected clicks always
            // pass straight through the invisible HUD; `on_mouse` clears `WS_EX_TRANSPARENT` when
            // a real local physical mouse moves on the host.
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                CLASS,
                w!("uulan 状态条"),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                w,
                h,
                None,
                None,
                hmod,
                None,
            );
            let Ok(hwnd) = hwnd else {
                let _ = tx.send(Err(anyhow!("CreateWindowExW failed")));
                return;
            };
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let dpi = GetDpiForWindow(hwnd).max(96);
            let (w, h) = hud_size(dpi, false);
            let (x, y) = initial_pos(w);
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            apply_round_region(hwnd, w, h, dpi);

            let font = make_font(dpi);
            STATE.with(|s| {
                *s.borrow_mut() = Some(HudState {
                    hwnd,
                    peer: opts.peer,
                    frozen: false,
                    collapsed: false,
                    hidden: false,
                    pass_through: true,
                    dpi,
                    font,
                    hover: None,
                    dragging: None,
                    on_toggle_freeze: opts.on_toggle_freeze,
                    on_disconnect: opts.on_disconnect,
                });
            });

            KEYS.with(|k| *k.borrow_mut() = ModState::default());
            let kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), hmod, 0)
                .inspect_err(|e| log(format!("host hud: no Ctrl+Alt+L hook ({e})")))
                .ok();
            let mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), hmod, 0)
                .inspect_err(|e| log(format!("host hud: no mouse pass-through hook ({e})")))
                .ok();
            let timer = SetTimer(hwnd, TIMER_TOPMOST, 1000, None);
            let _ = tx.send(Ok((tid, hwnd.0 as isize)));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if timer != 0 {
                let _ = KillTimer(hwnd, timer);
            }
            if let Some(hk) = mouse_hook {
                let _ = UnhookWindowsHookEx(hk);
            }
            if let Some(hk) = kb_hook {
                let _ = UnhookWindowsHookEx(hk);
            }
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().take() {
                    if !st.font.is_invalid() {
                        let _ = DeleteObject(st.font);
                    }
                }
            });
        })?;

        match rx.recv() {
            Ok(Ok((thread_id, hwnd))) => Ok(Hud { thread_id, hwnd, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(anyhow!("host hud thread died")),
        }
    }

    pub fn set_hidden(&self, hidden: bool) {
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_APP_HIDDEN, WPARAM(hidden as usize), LPARAM(0));
        }
    }

    #[allow(dead_code)]
    pub fn set_frozen_ui(&self, frozen: bool) {
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_APP_FROZEN, WPARAM(frozen as usize), LPARAM(0));
        }
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HitBtn {
    Freeze,
    Disconnect,
    Collapse,
}

#[derive(Default)]
struct ModState {
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
}

impl ModState {
    fn ctrl_alt(&self) -> bool {
        (self.lctrl || self.rctrl) && (self.lalt || self.ralt)
    }
}

struct HudState {
    hwnd: HWND,
    peer: String,
    frozen: bool,
    collapsed: bool,
    hidden: bool,
    pass_through: bool,
    dpi: u32,
    font: HFONT,
    hover: Option<HitBtn>,
    dragging: Option<(i32, i32)>,
    on_toggle_freeze: Arc<dyn Fn() -> bool + Send + Sync>,
    on_disconnect: Arc<dyn Fn() + Send + Sync>,
}

thread_local! {
    static STATE: RefCell<Option<HudState>> = const { RefCell::new(None) };
    static KEYS: RefCell<ModState> = const { RefCell::new(ModState { lctrl: false, rctrl: false, lalt: false, ralt: false }) };
}

static DISCONNECTING: AtomicBool = AtomicBool::new(false);

fn scale_px(logical: i32, dpi: u32) -> i32 {
    (logical * dpi.max(96) as i32 + 48) / 96
}

fn hud_size(dpi: u32, collapsed: bool) -> (i32, i32) {
    if collapsed {
        (scale_px(114, dpi), scale_px(28, dpi))
    } else {
        (scale_px(372, dpi), scale_px(34, dpi))
    }
}

unsafe fn initial_pos(w: i32) -> (i32, i32) {
    let pt = POINT { x: 0, y: 0 };
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let rc = if GetMonitorInfoW(mon, &mut mi).as_bool() {
        mi.rcWork
    } else {
        RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
    };
    let x = rc.left + ((rc.right - rc.left) - w) / 2;
    (x.max(rc.left), rc.top + 8)
}

unsafe fn apply_round_region(hwnd: HWND, w: i32, h: i32, dpi: u32) {
    let r = scale_px(14, dpi);
    let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, r, r);
    let _ = SetWindowRgn(hwnd, rgn, true);
}

unsafe fn make_font(dpi: u32) -> HFONT {
    let px = -scale_px(12, dpi);
    CreateFontW(
        px,
        0,
        0,
        0,
        FW_MEDIUM.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
        w!("Microsoft YaHei UI"),
    )
}

fn button_rects(w: i32, h: i32, dpi: u32, collapsed: bool) -> Vec<(HitBtn, RECT)> {
    let pad_y = scale_px(5, dpi);
    let gap = scale_px(6, dpi);
    let col_w = scale_px(24, dpi);
    let right_pad = scale_px(8, dpi);
    if collapsed {
        return vec![(
            HitBtn::Collapse,
            RECT { left: w - right_pad - col_w, top: pad_y - 1, right: w - right_pad, bottom: h - pad_y + 1 },
        )];
    }
    let disc_w = scale_px(48, dpi);
    let freeze_w = scale_px(76, dpi);
    let col_rc = RECT { left: w - right_pad - col_w, top: pad_y, right: w - right_pad, bottom: h - pad_y };
    let disc_rc = RECT { left: col_rc.left - gap - disc_w, top: pad_y, right: col_rc.left - gap, bottom: h - pad_y };
    let freeze_rc = RECT { left: disc_rc.left - gap - freeze_w, top: pad_y, right: disc_rc.left - gap, bottom: h - pad_y };
    vec![(HitBtn::Freeze, freeze_rc), (HitBtn::Disconnect, disc_rc), (HitBtn::Collapse, col_rc)]
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

unsafe fn draw_round_rect(hdc: HDC, rc: &RECT, r: i32, fill_c: COLORREF, border: Option<COLORREF>) {
    let br = CreateSolidBrush(fill_c);
    let pen = match border {
        Some(c) => CreatePen(PS_SOLID, 1, c),
        None => HPEN(GetStockObject(NULL_PEN).0),
    };
    let ob = SelectObject(hdc, br);
    let op = SelectObject(hdc, pen);
    let _ = RoundRect(hdc, rc.left, rc.top, rc.right + 1, rc.bottom + 1, r, r);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
    if border.is_some() {
        let _ = DeleteObject(pen);
    }
    let _ = DeleteObject(br);
}

unsafe fn draw_text_rect(hdc: HDC, s: &str, rc: &RECT, color: COLORREF, align: DRAW_TEXT_FORMAT) {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    if wide.is_empty() {
        return;
    }
    let mut r = *rc;
    SetTextColor(hdc, color);
    DrawTextW(hdc, &mut wide, &mut r, align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
}

unsafe fn paint_hud(st: &HudState) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(st.hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(st.hwnd, &mut rc);
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    if w > 0 && h > 0 {
        let mem = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem, bmp);
        let old_font = SelectObject(mem, st.font);
        SetBkMode(mem, TRANSPARENT);

        draw_round_rect(mem, &rc, scale_px(14, st.dpi), rgb(26, 28, 34), Some(rgb(64, 68, 80)));

        // Status indicator dot.
        let dot_sz = scale_px(8, st.dpi);
        let dot_x = scale_px(12, st.dpi);
        let dot_y = (h - dot_sz) / 2;
        let dot_rc = RECT { left: dot_x, top: dot_y, right: dot_x + dot_sz, bottom: dot_y + dot_sz };
        let dot_col = if st.frozen { rgb(245, 158, 11) } else { rgb(46, 204, 113) };
        draw_round_rect(mem, &dot_rc, dot_sz, dot_col, None);

        let btns = button_rects(w, h, st.dpi, st.collapsed);
        let text_right = btns.iter().map(|(_, r)| r.left).min().unwrap_or(w) - scale_px(8, st.dpi);
        let label_rc = RECT { left: dot_x + dot_sz + scale_px(8, st.dpi), top: 0, right: text_right, bottom: h };
        let status_text = if st.collapsed {
            if st.frozen { "已冻结".to_string() } else { "被控中".to_string() }
        } else if st.frozen {
            format!("已冻结输入 · {}", st.peer)
        } else {
            format!("正在被 {} 控制", st.peer)
        };
        draw_text_rect(mem, &status_text, &label_rc, rgb(236, 239, 244), DT_LEFT | DT_END_ELLIPSIS);

        let btn_r = scale_px(8, st.dpi);
        for (btn, brc) in &btns {
            let hovered = st.hover == Some(*btn);
            let (bg, fg, label) = match btn {
                HitBtn::Freeze => {
                    let bg = if st.frozen {
                        if hovered { rgb(217, 119, 6) } else { rgb(180, 83, 9) }
                    } else if hovered {
                        rgb(68, 74, 88)
                    } else {
                        rgb(48, 52, 64)
                    };
                    (bg, rgb(255, 255, 255), if st.frozen { "恢复输入" } else { "冻结输入" })
                }
                HitBtn::Disconnect => {
                    let bg = if hovered { rgb(220, 38, 38) } else { rgb(185, 28, 28) };
                    (bg, rgb(255, 255, 255), "断开")
                }
                HitBtn::Collapse => {
                    let bg = if hovered { rgb(68, 74, 88) } else { rgb(42, 46, 56) };
                    (bg, rgb(200, 206, 218), if st.collapsed { "»" } else { "«" })
                }
            };
            draw_round_rect(mem, brc, btn_r, bg, None);
            draw_text_rect(mem, label, brc, fg, DT_CENTER);
        }

        let _ = BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old_font);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
    }
    let _ = EndPaint(st.hwnd, &ps);
}

unsafe fn hit_at(st: &HudState, x: i32, y: i32) -> Option<HitBtn> {
    let mut rc = RECT::default();
    let _ = GetClientRect(st.hwnd, &mut rc);
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    button_rects(w, h, st.dpi, st.collapsed)
        .into_iter()
        .find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|(b, _)| b)
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            STATE.with(|s| {
                if let Some(st) = s.borrow().as_ref() {
                    paint_hud(st);
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TOPMOST => {
            STATE.with(|s| {
                if let Some(st) = s.borrow().as_ref() {
                    if !st.hidden {
                        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    }
                }
            });
            LRESULT(0)
        }
        WM_APP_HIDDEN => {
            let hide = wparam.0 != 0;
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.hidden = hide;
                    let _ = ShowWindow(hwnd, if hide { SW_HIDE } else { SW_SHOWNOACTIVATE });
                }
            });
            LRESULT(0)
        }
        WM_APP_FROZEN => {
            let frozen = wparam.0 != 0;
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.frozen = frozen;
                    let _ = InvalidateRect(hwnd, None, false);
                }
            });
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let drag = STATE.with(|s| {
                let mut b = s.borrow_mut();
                let Some(st) = b.as_mut() else { return None };
                if let Some((start_sx, start_wx)) = st.dragging {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    return Some((start_wx + (pt.x - start_sx), st.collapsed, st.dpi));
                }
                let h = hit_at(st, x, y);
                if st.hover != h {
                    st.hover = h;
                    let _ = InvalidateRect(hwnd, None, false);
                }
                None
            });
            if let Some((nx, collapsed, dpi)) = drag {
                let mut rc = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rc);
                let (w, h) = hud_size(dpi, collapsed);
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, nx, rc.top, w, h, SWP_NOACTIVATE);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            enum ClickAct {
                None,
                ToggleFreeze(Arc<dyn Fn() -> bool + Send + Sync>),
                Disconnect(Arc<dyn Fn() + Send + Sync>),
                ToggleCollapse,
            }
            let act = STATE.with(|s| {
                let mut b = s.borrow_mut();
                let Some(st) = b.as_mut() else { return ClickAct::None };
                match hit_at(st, x, y) {
                    Some(HitBtn::Freeze) => ClickAct::ToggleFreeze(st.on_toggle_freeze.clone()),
                    Some(HitBtn::Disconnect) => ClickAct::Disconnect(st.on_disconnect.clone()),
                    Some(HitBtn::Collapse) => {
                        st.collapsed = !st.collapsed;
                        let (nw, nh) = hud_size(st.dpi, st.collapsed);
                        let mut rc = RECT::default();
                        let _ = GetWindowRect(hwnd, &mut rc);
                        let center = (rc.left + rc.right) / 2;
                        let _ = SetWindowPos(hwnd, HWND_TOPMOST, center - nw / 2, rc.top, nw, nh, SWP_NOACTIVATE);
                        apply_round_region(hwnd, nw, nh, st.dpi);
                        let _ = InvalidateRect(hwnd, None, false);
                        ClickAct::ToggleCollapse
                    }
                    None => {
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        let mut rc = RECT::default();
                        let _ = GetWindowRect(hwnd, &mut rc);
                        st.dragging = Some((pt.x, rc.left));
                        SetCapture(hwnd);
                        ClickAct::None
                    }
                }
            });
            match act {
                ClickAct::ToggleFreeze(cb) => {
                    let now = cb();
                    STATE.with(|s| {
                        if let Some(st) = s.borrow_mut().as_mut() {
                            st.frozen = now;
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    });
                }
                ClickAct::Disconnect(cb) => {
                    if !DISCONNECTING.swap(true, Relaxed) {
                        std::thread::spawn(move || {
                            cb();
                            DISCONNECTING.store(false, Relaxed);
                        });
                    }
                }
                ClickAct::ToggleCollapse | ClickAct::None => {}
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    if st.dragging.take().is_some() {
                        let _ = ReleaseCapture();
                    }
                }
            });
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Local-only Ctrl+Alt+L hotkey to toggle freezing remote input.
unsafe extern "system" fn on_key(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // Ignore remote viewer's own injected keystrokes.
        if k.flags.0 & LLKHF_INJECTED.0 == 0 {
            let up = k.flags.0 & LLKHF_UP.0 != 0;
            let vk = k.vkCode;
            let trigger = KEYS.with(|ks| {
                let mut m = ks.borrow_mut();
                if vk == VK_LCONTROL.0 as u32 || vk == VK_CONTROL.0 as u32 {
                    m.lctrl = !up;
                } else if vk == VK_RCONTROL.0 as u32 {
                    m.rctrl = !up;
                } else if vk == VK_LMENU.0 as u32 || vk == VK_MENU.0 as u32 {
                    m.lalt = !up;
                } else if vk == VK_RMENU.0 as u32 {
                    m.ralt = !up;
                } else if vk == VK_L && !up && m.ctrl_alt() {
                    return true;
                }
                false
            });
            if trigger {
                let cb = STATE.with(|s| s.borrow().as_ref().map(|st| st.on_toggle_freeze.clone()));
                if let Some(cb) = cb {
                    let now = cb();
                    STATE.with(|s| {
                        if let Some(st) = s.borrow_mut().as_mut() {
                            st.frozen = now;
                            let _ = InvalidateRect(st.hwnd, None, false);
                        }
                    });
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Makes the HUD click-through (`WS_EX_TRANSPARENT`) for remote `SendInput` mouse events
/// (`LLMHF_INJECTED`) so invisible HUD areas never block remote clicks, while keeping it
/// interactive for a local physical mouse on the host.
unsafe extern "system" fn on_mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let m = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let want_pass = (m.flags & LLMHF_INJECTED) != 0;
        STATE.with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                if st.pass_through != want_pass {
                    st.pass_through = want_pass;
                    let ex = GetWindowLongW(st.hwnd, GWL_EXSTYLE) as u32;
                    let next = if want_pass {
                        ex | WS_EX_TRANSPARENT.0
                    } else {
                        ex & !WS_EX_TRANSPARENT.0
                    };
                    if next != ex {
                        SetWindowLongW(st.hwnd, GWL_EXSTYLE, next as i32);
                    }
                }
            }
        });
    }
    CallNextHookEx(None, code, wparam, lparam)
}
