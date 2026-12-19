//! Clipboard sync on the host: a message-only window listens for clipboard changes (and owns
//! what we write, which SetClipboardData requires). Text goes both ways; files copied here are
//! announced to the viewer (`ClipFiles`), and files copied on the viewer are offered here as
//! virtual files (`FileGroupDescriptorW` + `FileContents` `IStream` via `win::clipfiles::OleClip`,
//! or staged `CF_HDROP` for older viewers).

use crate::files::ClipFiles;
use crate::clip_watch::{ClipWatch, Copy, Do};
use crate::proto::{CLIP_HTML, CLIP_RICH_MAX_BYTES, CLIP_RTF};
use crate::win::clipboard::{self as clip, clear, get_image, read_text_or_rich, sequence, set_files, set_image, set_rich, set_text, TextRead};
use crate::win::clipfiles::{is_our_seq, is_writing, ClipLink, OleClip};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::AddClipboardFormatListener;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_SET_TEXT: u32 = WM_APP + 1;
const WM_SET_FILES: u32 = WM_APP + 2;
const WM_SET_IMAGE: u32 = WM_APP + 3;
const WM_SET_RICH: u32 = WM_APP + 4;
const TIMER_CLIP_RETRY: usize = 1;
const TIMER_CLIP_POLL: usize = 2;
const CLIP_POLL_MS: u32 = 150;
const CLIP_BUSY_RETRY_MS: u32 = 40;
const MAX_BUSY_RETRIES: u8 = 6;
const MAX_BYTES: usize = 900 * 1024;

type Then = Box<dyn FnOnce() + Send>;

pub struct Clipboard {
    hwnd: AtomicIsize,
    write_gen: AtomicU64,
    pending: Mutex<Option<(u64, String)>>,
    pending_rich: Mutex<Option<(u64, u8, String, Vec<u8>)>>,
    pending_files: Mutex<Option<(u64, Vec<PathBuf>, Then)>>,
    pending_image: Mutex<Option<(u64, Vec<u8>)>>,
    ole: OleClip,
}

/// What changed on this PC's clipboard (the engine announces it).
pub use uulan_host_core::Copied;

struct State {
    send: Box<dyn Fn(Copied)>,
    own_seq: u32,
    last_seen_seq: u32,
    busy_seq: u32,
    busy_retries: u8,
    /// What we wrote last was a staged CF_HDROP file list (older viewer fallback).
    own_files: bool,
    /// What to announce (crate::clip_watch).
    watch: ClipWatch,
    shared: Arc<Clipboard>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

impl Clipboard {
    /// Text from the viewer.
    pub fn apply(&self, text: String) {
        let gen = self.write_gen.fetch_add(1, SeqCst) + 1;
        self.ole.invalidate();
        *self.pending_files.lock().unwrap() = None;
        *self.pending_rich.lock().unwrap() = None;
        *self.pending.lock().unwrap() = Some((gen, text));
        let h = self.hwnd.load(Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_SET_TEXT, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Rich text (`CLIP_HTML` / `CLIP_RTF`) from the viewer, written with plain text fallback.
    pub fn apply_rich(&self, format: u8, plain: String, rich: Vec<u8>) {
        let gen = self.write_gen.fetch_add(1, SeqCst) + 1;
        self.ole.invalidate();
        *self.pending_files.lock().unwrap() = None;
        *self.pending.lock().unwrap() = None;
        *self.pending_rich.lock().unwrap() = Some((gen, format, plain, rich));
        let h = self.hwnd.load(Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_SET_RICH, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// A picture is coming from the viewer (being fetched): what the clipboard got meanwhile is
    /// dropped. Returns the write to pass to `apply_image`.
    pub fn begin_image(&self) -> u64 {
        let gen = self.write_gen.fetch_add(1, SeqCst) + 1;
        *self.pending.lock().unwrap() = None;
        *self.pending_rich.lock().unwrap() = None;
        *self.pending_files.lock().unwrap() = None;
        *self.pending_image.lock().unwrap() = None;
        self.ole.withdraw();
        gen
    }

    /// The picture copied on the viewer (PNG), fetched: onto this PC's clipboard, unless something
    /// else arrived since `begin_image`.
    pub fn apply_image(&self, gen: u64, png: Vec<u8>) {
        if gen != self.write_gen.load(SeqCst) {
            return;
        }
        *self.pending_image.lock().unwrap() = Some((gen, png));
        let h = self.hwnd.load(Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_SET_IMAGE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Virtual files copied on the viewer: offered on this PC's clipboard via OLE IDataObject.
    pub fn offer_files(&self, clip: ClipFiles, link: ClipLink) {
        self.write_gen.fetch_add(1, SeqCst);
        *self.pending.lock().unwrap() = None;
        *self.pending_rich.lock().unwrap() = None;
        *self.pending_files.lock().unwrap() = None;
        self.ole.offer(clip, link);
    }

    /// Withdraws virtual files previously offered from the viewer.
    pub fn withdraw_files(&self) {
        self.write_gen.fetch_add(1, SeqCst);
        *self.pending.lock().unwrap() = None;
        *self.pending_rich.lock().unwrap() = None;
        *self.pending_files.lock().unwrap() = None;
        self.ole.withdraw();
    }

    /// Older-viewer fallback: staged files from the viewer put as CF_HDROP, then `then` (Ctrl+V).
    pub fn paste_files(&self, paths: Vec<PathBuf>, then: Then) {
        let gen = self.write_gen.fetch_add(1, SeqCst) + 1;
        self.ole.invalidate();
        *self.pending.lock().unwrap() = None;
        *self.pending_rich.lock().unwrap() = None;
        *self.pending_files.lock().unwrap() = Some((gen, paths, then));
        let h = self.hwnd.load(Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_SET_FILES, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn stop(&self) {
        self.write_gen.fetch_add(1, SeqCst);
        *self.pending.lock().unwrap() = None;
        *self.pending_rich.lock().unwrap() = None;
        *self.pending_files.lock().unwrap() = None;
        self.ole.shutdown();
        let h = self.hwnd.swap(0, Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Starts the clipboard thread; `send` gets this PC's new clipboard text, and the files copied
/// here when `files` is on.
pub fn start(files: bool, send: impl Fn(Copied) + Send + 'static) -> Arc<Clipboard> {
    let ole = OleClip::new(Arc::new(|msg| super::log(format!("clip files: {msg}"))));
    let shared = Arc::new(Clipboard {
        hwnd: AtomicIsize::new(0),
        write_gen: AtomicU64::new(0),
        pending: Mutex::new(None),
        pending_rich: Mutex::new(None),
        pending_files: Mutex::new(None),
        pending_image: Mutex::new(None),
        ole,
    });
    let s2 = shared.clone();
    let _ = std::thread::Builder::new().name("host-clipboard".into()).spawn(move || unsafe {
        let class = w!("uulan.host.clipboard");
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            hinst,
            None,
        ) else {
            super::log("clipboard: no message window");
            return;
        };
        let seq = sequence();
        STATE.with(|st| {
            *st.borrow_mut() = Some(State {
                send: Box::new(send),
                own_seq: seq,
                last_seen_seq: seq,
                busy_seq: 0,
                busy_retries: 0,
                own_files: false,
                watch: ClipWatch::new(files),
                shared: s2.clone(),
            })
        });
        s2.hwnd.store(hwnd.0 as isize, Relaxed);
        if let Err(e) = AddClipboardFormatListener(hwnd) {
            super::log(format!("clipboard: AddClipboardFormatListener failed ({e}); relying on sequence polling"));
        }
        let _ = SetTimer(hwnd, TIMER_CLIP_POLL, CLIP_POLL_MS, None);
        // Text / files that arrived before the window existed.
        if s2.pending.lock().unwrap().is_some() {
            let _ = PostMessageW(hwnd, WM_SET_TEXT, WPARAM(0), LPARAM(0));
        }
        if s2.pending_rich.lock().unwrap().is_some() {
            let _ = PostMessageW(hwnd, WM_SET_RICH, WPARAM(0), LPARAM(0));
        }
        if s2.pending_files.lock().unwrap().is_some() {
            let _ = PostMessageW(hwnd, WM_SET_FILES, WPARAM(0), LPARAM(0));
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        STATE.with(|st| *st.borrow_mut() = None);
    });
    shared
}

unsafe fn handle_clipboard_update(hwnd: HWND) {
    if is_writing() {
        let _ = SetTimer(hwnd, TIMER_CLIP_RETRY, 10, None);
        return;
    }
    STATE.with(|st| {
        let mut st = st.borrow_mut();
        let Some(s) = st.as_mut() else { return };
        let seq = sequence();
        if is_our_seq(seq) {
            s.watch.remote_files(); // files copied on the viewer
            s.busy_retries = 0;
            return;
        }
        if seq == s.own_seq || seq == s.last_seen_seq {
            return;
        }
        let files = if s.watch.files() { super::newly_copied_files() } else { Vec::new() };
        let copy = if !files.is_empty() {
            Copy::Files(files)
        } else {
            let mut text_read = read_text_or_rich(hwnd, MAX_BYTES, CLIP_RICH_MAX_BYTES, Duration::from_millis(50));
            if matches!(text_read, TextRead::Busy) {
                if s.busy_seq != seq {
                    s.busy_seq = seq;
                    s.busy_retries = 0;
                }
                if s.busy_retries < MAX_BUSY_RETRIES {
                    s.busy_retries += 1;
                    let _ = SetTimer(hwnd, TIMER_CLIP_RETRY, CLIP_BUSY_RETRY_MS, None);
                    return;
                }
                super::log(format!("clipboard: open busy after retries (seq={seq})"));
                if super::system_mode() {
                    text_read = super::read_copied_text_as_user(Duration::from_millis(80));
                }
            } else if matches!(text_read, TextRead::Empty) && super::system_mode() && !clip::has_image() {
                text_read = super::read_copied_text_as_user(Duration::from_millis(50));
                if matches!(text_read, TextRead::Busy) {
                    if s.busy_seq != seq {
                        s.busy_seq = seq;
                        s.busy_retries = 0;
                    }
                    if s.busy_retries < MAX_BUSY_RETRIES {
                        s.busy_retries += 1;
                        let _ = SetTimer(hwnd, TIMER_CLIP_RETRY, CLIP_BUSY_RETRY_MS, None);
                        return;
                    }
                    super::log(format!("clipboard: user-session open busy after retries (seq={seq})"));
                }
            }
            match text_read {
                TextRead::Rich { format: CLIP_HTML, plain, rich } => Copy::Html { plain, html: rich },
                TextRead::Rich { format: CLIP_RTF, plain, rich } => Copy::Rtf { plain, rtf: rich },
                TextRead::Rich { plain, .. } | TextRead::Text(plain) if !plain.is_empty() => Copy::Text(plain),
                _ => match s.watch.files().then(|| get_image(hwnd, crate::files::MAX_CLIP_IMAGE as usize)) {
                    Some(Ok(Some(png))) => Copy::Picture(png),
                    Some(Err(e)) => {
                        super::log(format!("clipboard: the copied picture is not synced: {e}"));
                        Copy::Other
                    }
                    _ => Copy::Other,
                },
            }
        };
        s.last_seen_seq = seq;
        s.busy_retries = 0;
        s.own_files = false;
        // A picture file 微信输入法 made is read as the user.
        let todo = {
            let _user = matches!(copy, Copy::Files(_)).then(super::as_user);
            s.watch.changed(copy)
        };
        match todo {
            Do::Nothing => {}
            Do::Text(t) => (s.send)(Copied::Text(t)),
            Do::Html { plain, html } => (s.send)(Copied::Html(plain, html)),
            Do::Rtf { plain, rtf } => (s.send)(Copied::Rtf(plain, rtf)),
            Do::Files(f) => (s.send)(Copied::Files(f)),
            Do::Picture(png) => (s.send)(Copied::Image(png)),
            Do::Withdraw => (s.send)(Copied::ClearFiles),
            Do::PutBack(png) => match set_image(hwnd, &png) {
                Ok(seq) => {
                    s.own_seq = seq;
                    s.last_seen_seq = seq;
                    super::log(format!("clipboard: 微信输入法 made the picture a file: put back ({} bytes)", png.len()));
                }
                Err(e) => super::log(format!("clipboard: 微信输入法 made the picture a file: {e}")),
            },
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            handle_clipboard_update(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_CLIP_RETRY => {
            let _ = KillTimer(hwnd, TIMER_CLIP_RETRY);
            handle_clipboard_update(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_CLIP_POLL => {
            handle_clipboard_update(hwnd);
            LRESULT(0)
        }
        WM_SET_FILES => {
            let job = STATE.with(|st| {
                let mut st = st.borrow_mut();
                let s = st.as_mut()?;
                let (gen, paths, then) = s.shared.pending_files.lock().unwrap().take()?;
                if gen != s.shared.write_gen.load(SeqCst) {
                    return None;
                }
                match set_files(hwnd, &paths) {
                    Some(seq) => {
                        s.own_seq = seq;
                        s.last_seen_seq = seq;
                        s.own_files = true;
                        s.watch.remote_files();
                        Some(then)
                    }
                    None => {
                        super::log("paste: can't put the files on the clipboard (held by another program?)");
                        None
                    }
                }
            });
            if let Some(then) = job {
                then();
            }
            LRESULT(0)
        }
        WM_SET_IMAGE => {
            STATE.with(|st| {
                if let Some(s) = st.borrow_mut().as_mut() {
                    let item = s.shared.pending_image.lock().unwrap().take();
                    if let Some((gen, png)) = item {
                        if gen == s.shared.write_gen.load(SeqCst) {
                            match set_image(hwnd, &png) {
                                Ok(seq) => {
                                    s.watch.remote_picture(&png);
                                    s.own_seq = seq;
                                    s.last_seen_seq = seq;
                                    s.own_files = false;
                                    super::log(format!("clipboard: picture copied on the viewer ({} bytes)", png.len()));
                                }
                                Err(e) => super::log(format!("clipboard: picture copied on the viewer: {e}")),
                            }
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_SET_RICH => {
            STATE.with(|st| {
                if let Some(s) = st.borrow_mut().as_mut() {
                    let item = s.shared.pending_rich.lock().unwrap().take();
                    if let Some((gen, format, plain, rich)) = item {
                        if gen == s.shared.write_gen.load(SeqCst) {
                            s.watch.remote_text();
                            if let Some(seq) = set_rich(hwnd, format, &plain, &rich) {
                                s.own_seq = seq;
                                s.last_seen_seq = seq;
                                s.busy_retries = 0;
                                s.own_files = false;
                            } else {
                                super::log("clipboard: can't write rich text from viewer (busy)");
                            }
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_SET_TEXT => {
            STATE.with(|st| {
                if let Some(s) = st.borrow_mut().as_mut() {
                    let item = s.shared.pending.lock().unwrap().take();
                    if let Some((gen, text)) = item {
                        if gen == s.shared.write_gen.load(SeqCst) {
                            s.watch.remote_text();
                            if let Some(seq) = set_text(hwnd, &text) {
                                s.own_seq = seq;
                                s.last_seen_seq = seq;
                                s.busy_retries = 0;
                                s.own_files = false;
                            } else {
                                super::log("clipboard: can't write text from viewer (busy)");
                            }
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = KillTimer(hwnd, TIMER_CLIP_RETRY);
            let _ = KillTimer(hwnd, TIMER_CLIP_POLL);
            // Files the viewer pasted are staged for the session only: don't leave them listed.
            STATE.with(|st| {
                if let Some(s) = st.borrow().as_ref() {
                    s.shared.ole.withdraw();
                    if s.own_files && sequence() == s.own_seq {
                        clear(hwnd);
                    }
                }
            });
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
