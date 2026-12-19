//! Windows clipboard access: plain text (CF_UNICODETEXT) and, for copy-paste of files, a file
//! list (CF_HDROP).

use std::sync::OnceLock;
use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;

fn cf_html() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("HTML Format")) })
}

fn cf_rtf() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("Rich Text Format")) })
}

/// Clipboard must already be open.
unsafe fn read_unicode_open() -> Option<String> {
    if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() {
        return None;
    }
    let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
    let g = HGLOBAL(h.0);
    let max_units = (GlobalSize(g) / 2).min(4 << 20);
    let p = GlobalLock(g) as *const u16;
    if p.is_null() {
        return None;
    }
    let mut n = 0usize;
    while n < max_units && *p.add(n) != 0 {
        n += 1;
    }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
    let _ = GlobalUnlock(g);
    Some(s.replace("\r\n", "\n"))
}

/// Clipboard must already be open (and emptied).
unsafe fn write_unicode_open(text: &str) -> bool {
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    put(CF_UNICODETEXT.0 as u32, wide.len() * 2, |dst| {
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, dst.as_mut_ptr(), wide.len() * 2);
    })
}

/// The clipboard may be held by another app for a moment: retry for `patience`.
unsafe fn open_patience(hwnd: HWND, patience: std::time::Duration) -> bool {
    let until = std::time::Instant::now() + patience;
    loop {
        if OpenClipboard(hwnd).is_ok() {
            return true;
        }
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// The clipboard may be held by another app for a moment: retry briefly.
unsafe fn open(hwnd: HWND) -> bool {
    open_patience(hwnd, std::time::Duration::from_millis(45))
}

#[derive(Debug, PartialEq, Eq)]
pub enum TextRead {
    Rich { format: u8, plain: String, rich: Vec<u8> },
    Text(String),
    Empty,
    Busy,
}

impl TextRead {
    /// Serializes a clipboard text/rich read for `--clipboard-text` stdout pipe transfer.
    pub fn encode_pipe(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            TextRead::Empty => out.push(b'E'),
            TextRead::Busy => out.push(b'B'),
            TextRead::Text(t) => {
                out.push(b'T');
                out.extend_from_slice(&(t.len() as u32).to_le_bytes());
                out.extend_from_slice(t.as_bytes());
            }
            TextRead::Rich { format, plain, rich } => {
                out.push(b'R');
                out.push(*format);
                out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
                out.extend_from_slice(&(rich.len() as u32).to_le_bytes());
                out.extend_from_slice(plain.as_bytes());
                out.extend_from_slice(rich);
            }
        }
        out
    }

    /// Parses `--clipboard-text` pipe bytes back into a `TextRead` (returns `None` on malformed/oversized data).
    pub fn decode_pipe(bytes: &[u8]) -> Option<Self> {
        use uulan_core::proto::{CLIP_HTML, CLIP_RICH_MAX_BYTES, CLIP_RTF};
        const MAX_TEXT: usize = 900 * 1024;
        let (&tag, rest) = bytes.split_first()?;
        match tag {
            b'E' if rest.is_empty() => Some(TextRead::Empty),
            b'B' if rest.is_empty() => Some(TextRead::Busy),
            b'T' => {
                if rest.len() < 4 {
                    return None;
                }
                let len = u32::from_le_bytes(rest[..4].try_into().ok()?) as usize;
                let body = &rest[4..];
                if len == 0 || len > MAX_TEXT || body.len() != len {
                    return None;
                }
                let text = String::from_utf8(body.to_vec()).ok()?;
                Some(TextRead::Text(text))
            }
            b'R' => {
                if rest.len() < 9 {
                    return None;
                }
                let format = rest[0];
                if !matches!(format, CLIP_HTML | CLIP_RTF) {
                    return None;
                }
                let plain_len = u32::from_le_bytes(rest[1..5].try_into().ok()?) as usize;
                let rich_len = u32::from_le_bytes(rest[5..9].try_into().ok()?) as usize;
                if rich_len == 0
                    || rich_len > CLIP_RICH_MAX_BYTES
                    || plain_len.saturating_add(rich_len).saturating_add(8) > CLIP_RICH_MAX_BYTES
                {
                    return None;
                }
                let body = &rest[9..];
                if body.len() != plain_len.checked_add(rich_len)? {
                    return None;
                }
                let plain = String::from_utf8(body[..plain_len].to_vec()).ok()?;
                let rich = body[plain_len..].to_vec();
                Some(TextRead::Rich { format, plain, rich })
            }
            _ => None,
        }
    }
}

/// Reads HTML/RTF rich text or plain Unicode text in one clipboard open, distinguishing a busy
/// clipboard (`Busy`) from absence of text (`Empty`). Skips rich payloads with empty plain text
/// when an image is also present so image sync handles "Copy Image" items.
pub fn read_text_or_rich(hwnd: HWND, max_text: usize, max_rich: usize, patience: std::time::Duration) -> TextRead {
    use uulan_core::proto::{CLIP_HTML, CLIP_RTF};
    let html_fmt = cf_html();
    let rtf_fmt = cf_rtf();
    unsafe {
        let has_html = html_fmt != 0 && IsClipboardFormatAvailable(html_fmt).is_ok();
        let has_rtf = rtf_fmt != 0 && IsClipboardFormatAvailable(rtf_fmt).is_ok();
        let has_unicode = IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok();
        if !has_html && !has_rtf && !has_unicode {
            return TextRead::Empty;
        }
        if !open_patience(hwnd, patience) {
            return TextRead::Busy;
        }
        let plain = if has_unicode { read_unicode_open().unwrap_or_default() } else { String::new() };
        let mut rich_hit = None;
        if has_html || has_rtf {
            let (code, fmt) = if has_html { (CLIP_HTML, html_fmt) } else { (CLIP_RTF, rtf_fmt) };
            let mut bytes = global_bytes(fmt, max_rich + 1).unwrap_or_default();
            while bytes.last() == Some(&0) {
                bytes.pop();
            }
            if !bytes.is_empty()
                && bytes.len() <= max_rich
                && plain.len().saturating_add(bytes.len()).saturating_add(8) <= max_rich
                && !(plain.is_empty() && has_image_format())
            {
                rich_hit = Some((code, bytes));
            }
        }
        let _ = CloseClipboard();
        if let Some((format, rich)) = rich_hit {
            return TextRead::Rich { format, plain, rich };
        }
        if !plain.is_empty() && plain.len() <= max_text {
            return TextRead::Text(plain);
        }
        TextRead::Empty
    }
}

pub fn get_text(hwnd: HWND) -> Option<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() || !open(hwnd) {
            return None;
        }
        let out = read_unicode_open();
        let _ = CloseClipboard();
        out
    }
}

/// Reads HTML or RTF rich text from the clipboard alongside plain Unicode text.
pub fn get_rich(hwnd: HWND, max_bytes: usize) -> Option<(u8, String, Vec<u8>)> {
    use uulan_core::proto::{CLIP_HTML, CLIP_RTF};
    let html_fmt = cf_html();
    let rtf_fmt = cf_rtf();
    unsafe {
        let has_html = html_fmt != 0 && IsClipboardFormatAvailable(html_fmt).is_ok();
        let has_rtf = rtf_fmt != 0 && IsClipboardFormatAvailable(rtf_fmt).is_ok();
        if (!has_html && !has_rtf) || !open(hwnd) {
            return None;
        }
        let plain = read_unicode_open().unwrap_or_default();
        let (code, fmt) = if has_html { (CLIP_HTML, html_fmt) } else { (CLIP_RTF, rtf_fmt) };
        let mut bytes = global_bytes(fmt, max_bytes + 1).unwrap_or_default();
        let _ = CloseClipboard();
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        if bytes.is_empty() || bytes.len() > max_bytes || (plain.is_empty() && has_image_format()) {
            return None;
        }
        Some((code, plain, bytes))
    }
}

/// Returns the clipboard sequence number after our write (to ignore our own update).
pub fn set_text(hwnd: HWND, text: &str) -> Option<u32> {
    unsafe {
        if !open(hwnd) {
            return None;
        }
        let _ = EmptyClipboard();
        let ok = write_unicode_open(text);
        let _ = CloseClipboard();
        ok.then(|| GetClipboardSequenceNumber())
    }
}

/// Writes both plain Unicode text and rich text (`CLIP_HTML` or `CLIP_RTF`) atomically.
pub fn set_rich(hwnd: HWND, format: u8, plain: &str, rich: &[u8]) -> Option<u32> {
    use uulan_core::proto::{CLIP_HTML, CLIP_RTF};
    let fmt = match format {
        CLIP_HTML => cf_html(),
        CLIP_RTF => cf_rtf(),
        _ => return set_text(hwnd, plain),
    };
    if fmt == 0 || rich.is_empty() {
        return set_text(hwnd, plain);
    }
    unsafe {
        if !open(hwnd) {
            return None;
        }
        let _ = EmptyClipboard();
        let mut ok = if !plain.is_empty() { write_unicode_open(plain) } else { false };
        ok |= put(fmt, rich.len() + 1, |dst| {
            dst[..rich.len()].copy_from_slice(rich);
            dst[rich.len()] = 0;
        });
        let _ = CloseClipboard();
        ok.then(|| GetClipboardSequenceNumber())
    }
}

/// Puts `paths` on the clipboard as copied files (CF_HDROP, "Preferred DropEffect" = copy), as
/// Explorer's Ctrl+C does. Returns the sequence number after our write.
pub fn set_files(hwnd: HWND, paths: &[std::path::PathBuf]) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::w;
    // DROPFILES { pFiles, pt, fNC, fWide } then the paths, each 0-terminated, and one more 0.
    let mut list: Vec<u16> = Vec::new();
    for p in paths {
        list.extend(p.as_os_str().encode_wide());
        list.push(0);
    }
    list.push(0);
    const HEAD: usize = 20;
    let bytes = HEAD + list.len() * 2;
    unsafe {
        if !open(hwnd) {
            return None;
        }
        let _ = EmptyClipboard();
        let mut ok = false;
        if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
            let p = GlobalLock(g) as *mut u8;
            if !p.is_null() {
                std::ptr::write_bytes(p, 0, HEAD);
                std::ptr::copy_nonoverlapping((HEAD as u32).to_le_bytes().as_ptr(), p, 4);
                std::ptr::copy_nonoverlapping(1u32.to_le_bytes().as_ptr(), p.add(16), 4); // fWide
                std::ptr::copy_nonoverlapping(list.as_ptr() as *const u8, p.add(HEAD), list.len() * 2);
                let _ = GlobalUnlock(g);
                ok = SetClipboardData(15 /* CF_HDROP */, HANDLE(g.0)).is_ok();
            }
            if !ok {
                let _ = GlobalFree(g);
            }
        }
        if ok {
            let effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
            if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, 4) {
                let p = GlobalLock(g) as *mut u32;
                let mut effect_ok = false;
                if !p.is_null() {
                    *p = 1; // DROPEFFECT_COPY
                    let _ = GlobalUnlock(g);
                    effect_ok = SetClipboardData(effect, HANDLE(g.0)).is_ok();
                }
                if !effect_ok {
                    let _ = GlobalFree(g);
                }
            }
        }
        let _ = CloseClipboard();
        ok.then(|| GetClipboardSequenceNumber())
    }
}

/// Empties the clipboard (what we put there is no longer valid).
pub fn clear(hwnd: HWND) {
    unsafe {
        if open(hwnd) {
            let _ = EmptyClipboard();
            let _ = CloseClipboard();
        }
    }
}

/// Files copied (CF_HDROP) are on the clipboard; cheap (does not open it).
pub fn has_files() -> bool {
    unsafe { IsClipboardFormatAvailable(15).is_ok() }
}

pub fn has_text() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() }
}

/// Put there by a program through OLE (Explorer does).
pub fn has_ole_data() -> bool {
    unsafe {
        let f = RegisterClipboardFormatW(windows::core::w!("DataObject"));
        f != 0 && IsClipboardFormatAvailable(f).is_ok()
    }
}

pub fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn listen(hwnd: HWND, on: bool) {
    unsafe {
        let _ = if on { AddClipboardFormatListener(hwnd) } else { RemoveClipboardFormatListener(hwnd) };
    }
}

// ---- pictures (a screenshot, "Copy image") -------------------------------------------------

const CF_DIB: u32 = 8;

fn png_format() -> u32 {
    unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) }
}

fn has_image_format() -> bool {
    unsafe { IsClipboardFormatAvailable(png_format()).is_ok() || IsClipboardFormatAvailable(CF_DIB).is_ok() }
}

/// A picture is on the clipboard, without text: cells copied from Excel or Word come with a
/// picture of themselves, and their text is what should be pasted. Cheap (does not open it).
pub fn has_image() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() && has_image_format() }
}

/// The copied picture as PNG: the copying app's own PNG, or its bitmap encoded. Ok(None) when
/// there is none (see has_image); Err when it is bigger than `max` (as PNG) or can't be read.
pub fn get_image(hwnd: HWND, max: usize) -> Result<Option<Vec<u8>>, String> {
    if !has_image() {
        return Ok(None);
    }
    let png = png_format();
    let raw = unsafe {
        if !open(hwnd) {
            return Err("the clipboard is held by another program".into());
        }
        let raw = if IsClipboardFormatAvailable(png).is_ok() {
            global_bytes(png, max).filter(|b| b.starts_with(b"\x89PNG")).map(|b| (true, b))
        } else {
            None
        };
        // A bitmap is about 4 bytes a pixel, its PNG a good deal less.
        let raw = raw.or_else(|| global_bytes(CF_DIB, max.saturating_mul(4)).map(|b| (false, b)));
        let _ = CloseClipboard();
        raw
    };
    match raw {
        Some((true, mut b)) => {
            // The block can be bigger than what was put in it: end at the PNG's IEND chunk.
            if let Some(i) = b.windows(4).rposition(|w| w == b"IEND") {
                b.truncate((i + 8).min(b.len()));
            }
            Ok(Some(b))
        }
        Some((false, dib)) => match dib_to_png(&dib) {
            Ok(b) if b.len() <= max => Ok(Some(b)),
            Ok(b) => Err(format!("too big ({} bytes as PNG)", b.len())),
            Err(e) => Err(format!("{e:#}")),
        },
        None => Err("too big, or no data".into()),
    }
}

/// Puts a picture (PNG) on the clipboard: as PNG (keeps transparency, what Office and browsers
/// read) and as a bitmap (CF_DIB, what everything else reads). Returns the sequence number after
/// our write.
pub fn set_image(hwnd: HWND, png: &[u8]) -> Result<u32, String> {
    let (w, h, px) = unsafe { wic::decode_bgra(png) }.map_err(|e| format!("can't decode the picture: {e:#}"))?;
    let row = w as usize * 4;
    unsafe {
        if !open(hwnd) {
            return Err("the clipboard is held by another program".into());
        }
        let _ = EmptyClipboard();
        let mut ok = put(png_format(), png.len(), |b| b.copy_from_slice(png));
        ok |= put(CF_DIB, 40 + px.len(), |b| {
            // BITMAPINFOHEADER, bottom-up 32-bit BI_RGB.
            b[..40].fill(0);
            b[0..4].copy_from_slice(&40u32.to_le_bytes());
            b[4..8].copy_from_slice(&(w as i32).to_le_bytes());
            b[8..12].copy_from_slice(&(h as i32).to_le_bytes());
            b[12..14].copy_from_slice(&1u16.to_le_bytes());
            b[14..16].copy_from_slice(&32u16.to_le_bytes());
            b[20..24].copy_from_slice(&(px.len() as u32).to_le_bytes());
            for (y, src) in px.chunks_exact(row).enumerate() {
                let at = 40 + (h as usize - 1 - y) * row;
                b[at..at + row].copy_from_slice(src);
            }
        });
        let _ = CloseClipboard();
        if ok {
            Ok(GetClipboardSequenceNumber())
        } else {
            Err("can't put the picture on the clipboard".into())
        }
    }
}

/// The clipboard must be open.
unsafe fn global_bytes(format: u32, max: usize) -> Option<Vec<u8>> {
    let h = GetClipboardData(format).ok()?;
    let g = HGLOBAL(h.0);
    let n = GlobalSize(g);
    if n == 0 || n > max {
        return None;
    }
    let p = GlobalLock(g) as *const u8;
    if p.is_null() {
        return None;
    }
    let v = std::slice::from_raw_parts(p, n).to_vec();
    let _ = GlobalUnlock(g);
    Some(v)
}

/// The clipboard must be open (and emptied by us): on success it owns the memory.
unsafe fn put(format: u32, len: usize, fill: impl FnOnce(&mut [u8])) -> bool {
    let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, len) else { return false };
    let p = GlobalLock(g) as *mut u8;
    let mut ok = false;
    if !p.is_null() {
        fill(std::slice::from_raw_parts_mut(p, len));
        let _ = GlobalUnlock(g);
        ok = SetClipboardData(format, HANDLE(g.0)).is_ok();
    }
    if !ok {
        let _ = GlobalFree(g);
    }
    ok
}

/// A packed DIB (CF_DIB) as PNG: made a .bmp file in memory for WIC to read.
fn dib_to_png(dib: &[u8]) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(dib.len() >= 40, "bitmap too short");
    let le32 = |at: usize| u32::from_le_bytes(dib[at..at + 4].try_into().unwrap());
    let head = le32(0);
    let bits = u16::from_le_bytes([dib[14], dib[15]]) as u32;
    let compression = le32(16);
    let used = le32(32);
    // BI_BITFIELDS / BI_ALPHABITFIELDS masks follow a BITMAPINFOHEADER; later headers hold them.
    let masks = match (head, compression) {
        (40, 3) => 12,
        (40, 6) => 16,
        _ => 0,
    };
    let colors = if used != 0 { used } else if bits <= 8 { 1 << bits } else { 0 };
    let off = 14 + head + masks + colors * 4;
    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&off.to_le_bytes());
    bmp.extend_from_slice(dib);
    unsafe { wic::encode_png(&bmp) }
}

mod wic {
    use anyhow::{anyhow, Result};
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::*;

    /// Pictures with more pixels than this are not put on the clipboard.
    const MAX_PIXELS: u64 = 120_000_000;

    unsafe fn factory() -> Result<IWICImagingFactory> {
        // Any apartment will do (WIC is free-threaded); a thread that has one keeps it.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        Ok(CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?)
    }

    unsafe fn first_frame(f: &IWICImagingFactory, bytes: &[u8]) -> Result<(IWICBitmapFrameDecode, u32, u32)> {
        let stream = f.CreateStream()?;
        stream.InitializeFromMemory(bytes)?;
        let dec = f.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let frame = dec.GetFrame(0)?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h)?;
        if w == 0 || h == 0 || w as u64 * h as u64 > MAX_PIXELS {
            return Err(anyhow!("picture size {w}x{h}"));
        }
        Ok((frame, w, h))
    }

    /// Any picture Windows reads -> (width, height, top-down BGRA rows).
    pub unsafe fn decode_bgra(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
        let f = factory()?;
        let (frame, w, h) = first_frame(&f, bytes)?;
        let conv = f.CreateFormatConverter()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let mut px = vec![0u8; w as usize * h as usize * 4];
        conv.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
        Ok((w, h, px))
    }

    /// Any picture Windows reads -> PNG.
    pub unsafe fn encode_png(bytes: &[u8]) -> Result<Vec<u8>> {
        let f = factory()?;
        let (frame, w, h) = first_frame(&f, bytes)?;
        let out = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let enc = f.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        enc.Initialize(&out, WICBitmapEncoderNoCache)?;
        let mut fe = None;
        let mut props = None;
        enc.CreateNewFrame(&mut fe, &mut props)?;
        let fe = fe.ok_or_else(|| anyhow!("no PNG frame"))?;
        fe.Initialize(props.as_ref())?;
        fe.SetSize(w, h)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        fe.SetPixelFormat(&mut format)?;
        fe.WriteSource(&frame, std::ptr::null())?;
        fe.Commit()?;
        enc.Commit()?;
        let mut end = 0u64;
        out.Seek(0, STREAM_SEEK_END, Some(&mut end))?;
        out.Seek(0, STREAM_SEEK_SET, None)?;
        let mut buf = vec![0u8; end as usize];
        let mut read = 0u32;
        out.Read(buf.as_mut_ptr() as *mut _, end as u32, Some(&mut read)).ok()?;
        buf.truncate(read as usize);
        Ok(buf)
    }
}

/// `uulan --clipboard-image-test`: reads the picture on the clipboard as PNG, puts it back the
/// way a picture from the other side is put, and reads that again (a check on a real PC).
pub fn image_self_test() -> anyhow::Result<String> {
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE};
    let hwnd = unsafe {
        CreateWindowExW(WINDOW_EX_STYLE(0), windows::core::w!("STATIC"), None, WINDOW_STYLE(0), 0, 0, 0, 0, HWND_MESSAGE, None, None, None)?
    };
    let r = (|| {
        let first = get_image(hwnd, 64 << 20).map_err(anyhow::Error::msg)?.ok_or_else(|| anyhow::anyhow!("no picture on the clipboard"))?;
        let (w, h, _) = unsafe { wic::decode_bgra(&first)? };
        let seq = set_image(hwnd, &first).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(seq == sequence(), "sequence moved after our write");
        let again = get_image(hwnd, 64 << 20).map_err(anyhow::Error::msg)?.ok_or_else(|| anyhow::anyhow!("picture gone after set_image"))?;
        anyhow::ensure!(again == first, "PNG read back differs ({} vs {} bytes)", again.len(), first.len());
        let dib = unsafe {
            anyhow::ensure!(open(hwnd), "can't open the clipboard");
            let d = global_bytes(CF_DIB, 1 << 30);
            let _ = CloseClipboard();
            d.ok_or_else(|| anyhow::anyhow!("no CF_DIB after set_image"))?
        };
        let (dw, dh, _) = unsafe { wic::decode_bgra(&dib_to_png(&dib)?)? };
        Ok(format!("ok: {w}x{h}, PNG {} bytes; CF_DIB {} bytes, {dw}x{dh}", first.len(), dib.len()))
    })();
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::TextRead;
    use uulan_core::proto::{CLIP_HTML, CLIP_RICH_MAX_BYTES, CLIP_RTF};

    #[test]
    fn text_read_pipe_round_trip_and_bounds() {
        for item in [
            TextRead::Empty,
            TextRead::Busy,
            TextRead::Text("hello 世界\nline2".into()),
            TextRead::Rich {
                format: CLIP_HTML,
                plain: "hi".into(),
                rich: b"<b>hi</b>".to_vec(),
            },
            TextRead::Rich {
                format: CLIP_RTF,
                plain: String::new(),
                rich: b"{\\rtf1 hi}".to_vec(),
            },
        ] {
            let encoded = item.encode_pipe();
            assert_eq!(TextRead::decode_pipe(&encoded), Some(item));
        }

        // Empty text or truncated/corrupt payloads are rejected cleanly.
        assert_eq!(TextRead::decode_pipe(&[]), None);
        assert_eq!(TextRead::decode_pipe(b"T\x00\x00\x00\x00"), None);
        assert_eq!(TextRead::decode_pipe(b"T\x05\x00\x00\x00hi"), None);
        assert_eq!(TextRead::decode_pipe(b"Eextra"), None);
        assert_eq!(
            TextRead::decode_pipe(
                &TextRead::Rich {
                    format: CLIP_HTML,
                    plain: "a".into(),
                    rich: vec![b'x'; CLIP_RICH_MAX_BYTES],
                }
                .encode_pipe()
            ),
            None
        );
    }
}
