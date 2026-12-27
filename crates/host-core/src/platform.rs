//! What a platform implements: thin read / write / inject adapters, no protocol and no policy.
//!
//! A platform gives the engine one [`Host`]; for each viewer the host opens a [`HostSession`],
//! which hands out the per-feature adapters. Every adapter is optional except video: a platform
//! without one (no audio capture, no privacy screen) returns `None` and leaves the feature's
//! capability bit out of [`Host::caps`], so viewers don't offer it.

use crate::stats::StageSummary;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uulan_core::files::{Browse, FileLink};
use uulan_core::proto::DisplayInfo;

pub use crate::session::{FrameOut, SessionLink};

/// What the viewer asked for, as far as choosing and preparing a display goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayRequest {
    pub display_id: u32,
    /// Requested stream size (0x0 = the display's own).
    pub req: (u32, u32),
    pub fps: u32,
    /// The viewer's screen: pixels and scale in percent (a virtual display is made that size).
    pub screen: Option<(u16, u16, u16)>,
    /// True for an auxiliary popout display session (no audio, clipboard, privacy, or HUD).
    pub aux: bool,
}

/// A session the host can't start: the HelloAck status and why, for the viewer.
#[derive(Clone, Debug)]
pub struct Refusal {
    /// 3: failed (the viewer shows `why`); 4: needs the system service.
    pub status: u8,
    pub why: String,
}

/// An error from `start_video` that means "the lock screen or an elevation prompt is up and this
/// process can't capture it": the viewer is told to install the system service (status 4).
#[derive(Debug)]
pub struct NeedsService;

impl std::fmt::Display for NeedsService {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the secure desktop needs the system service")
    }
}

impl std::error::Error for NeedsService {}

/// An error with the words to show the viewer (otherwise it sees the error's own text).
#[derive(Debug)]
pub struct ForViewer(pub String);

impl std::fmt::Display for ForViewer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForViewer {}

/// The host as a whole (one per process).
pub trait Host: Send + Sync + 'static {
    /// OS_MAC / OS_WINDOWS.
    fn os(&self) -> u8;
    /// CAP_* bits: the features this host has an adapter for.
    fn caps(&self) -> u32;
    fn name(&self) -> String;
    /// This computer as the viewer's messages call it: "对方电脑", "对方 Mac".
    fn who(&self) -> &'static str {
        "对方电脑"
    }
    /// Displays as discovery and HelloAck list them.
    fn displays(&self) -> Vec<DisplayInfo>;
    /// Primary physical MAC address for Wake-on-LAN discovery replies.
    fn primary_mac(&self) -> Option<[u8; 6]> {
        None
    }
    /// Copied files and browsing: None if this host doesn't answer the file connection.
    fn files(&self) -> Option<Arc<dyn Files>> {
        None
    }
    /// Prepares displays for a viewer (wakes monitors, makes a virtual one if there is none) and
    /// picks one. `link` reaches the viewer for the whole session.
    fn open(&self, req: &DisplayRequest, link: Arc<SessionLink>) -> Result<Box<dyn HostSession>, Refusal>;
    /// The viewer's words for an error (`when`: e.g. "开始推流时").
    fn explain(&self, e: &anyhow::Error, when: &str) -> String {
        match e.downcast_ref::<ForViewer>().or_else(|| e.chain().find_map(|c| c.downcast_ref::<ForViewer>())) {
            Some(f) => f.0.clone(),
            None => crate::reason::failed(self.who(), when, e),
        }
    }
}

/// One viewer's session on the platform.
pub trait HostSession: Send + Sync {
    fn displays(&self) -> Vec<DisplayInfo>;
    /// The display streamed: id and name.
    fn display(&self) -> (u32, String);
    /// A new viewer wants `req`, and this session must end before displays are set up for it
    /// (its screens are dark, or it holds a virtual display of another size).
    fn blocks_display_setup(&self, _req: &DisplayRequest) -> bool {
        false
    }
    /// Opens capture + encode. Frames go to `out`.
    fn start_video(&self, spec: VideoSpec, out: FrameOut) -> anyhow::Result<Arc<dyn Video>>;
    fn input(&self) -> Option<Arc<dyn Input>>;
    /// Sends pointer shapes and positions with `SessionLink::send` until stopped.
    fn start_cursor(&self) -> Option<Box<dyn Cursor>> {
        None
    }
    fn start_audio(&self, _out: FrameOut) -> Option<Box<dyn Service>> {
        None
    }
    /// Watches the clipboard: copies go to `SessionLink::copied`. `files`: files and pictures too.
    fn start_clipboard(&self, _files: bool) -> Option<Arc<dyn Clipboard>> {
        None
    }
    fn privacy(&self) -> Option<Box<dyn Privacy>> {
        None
    }
    /// Single-app handoff adapter (window enumeration, snapshot, activate, restore).
    fn app_handoff(&self) -> Option<Box<dyn AppHandoff>> {
        None
    }
    /// What is copied here, for T_FILE_PULL.
    fn copied_files(&self) -> Result<Vec<PathBuf>, String> {
        Err("这台电脑不支持取回复制的文件".into())
    }
    /// Remote power action (`POWER_LOCK` .. `POWER_SHUTDOWN`).
    fn power_action(&self, _action: u8) -> Result<String, String> {
        Err("这台电脑不支持远程电源操作".into())
    }
    /// Whether the calling thread may wait for a privacy screen change to finish when the
    /// session ends. Not one the change itself needs (a Mac's main thread, for the cover).
    fn may_wait_here(&self) -> bool {
        true
    }
    /// The session is over: let go of displays, virtual displays, keep-awake.
    fn stop(&self);
}

/// How to open the video pipeline.
pub struct VideoSpec {
    pub req: (u32, u32),
    /// HEVC region updates granted (`regions::CAP_REGIONS`, `CAP_TIERS`, `CAP_DUAL_ATLAS`, `CAP_444`; 0: plain video). A
    /// platform that sends them sets `VideoInfo::regions` and sends with `FrameOut::send_region`.
    pub regions: u32,
    /// The viewer's window: start at its size.
    pub viewport: Option<(u32, u32)>,
    pub hevc: bool,
    pub riv: bool,
    pub chroma_444: bool,
    pub cursor_in_video: bool,
    /// The viewer gets audio: a platform that captures it with the video starts it here
    /// (`start_audio` then only turns the forwarding on).
    pub audio: bool,
    /// The frame rate and bitrate for a session size (`base`) and stream size: the platform
    /// picks `base` with `stream::base_size` (it knows whether its encoder runs on the CPU) and
    /// the stream size with `stream::window_size`, then asks here.
    pub rates: Box<dyn Fn((u32, u32), (u32, u32)) -> (u32, u32) + Send + Sync>,
    /// Whether the viewer is dragging or scrolling (the session's input goes through it), for
    /// region updates' refinement.
    pub motion: Arc<crate::regions::pace::Motion>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoInfo {
    /// The display's size in pixels.
    pub native: (u32, u32),
    /// The session size (what was negotiated).
    pub base: (u32, u32),
    /// The stream's size now.
    pub size: (u32, u32),
    pub hevc: bool,
    pub riv: bool,
    pub chroma_444: bool,
    /// Sending HEVC region updates.
    pub regions: bool,
    /// For the log: encoder and GPU.
    pub encoder: String,
    pub adapter: String,
}

/// Counters since the last `take_stats` (the 500 ms control tick).
#[derive(Clone, Copy, Debug, Default)]
pub struct VideoStats {
    /// Pictures offered to the encoder at the stream's frame rate (what `superseded` is a share
    /// of). Not the ones a capture faster than that rate leaves out on purpose.
    pub captured: u32,
    pub encoded: u32,
    /// Captured frames replaced by a newer one before the encoder took them.
    pub superseded: u32,
    pub dropped: u32,
    pub keyframes: u32,
    /// Whole pictures among `encoded`, where region updates can take their place (None: they
    /// can't, every picture is a whole one).
    pub whole: Option<u32>,
    /// Times the screen changed, where the platform can tell (Windows; a Mac capturing with
    /// CGDisplayStream): with `captured` it tells a still screen from a pipeline that can't keep up.
    pub desktop: Option<u32>,
    /// Waiting for the encoder.
    pub enc_queue: StageSummary,
    /// In the encoder.
    pub encode: StageSummary,
    /// From the display's frame time to the capture callback (where the platform can tell).
    pub capture_delay: StageSummary,
}

pub trait Video: Send + Sync {
    fn info(&self) -> VideoInfo;
    fn set_rate(&self, fps: u32, kbps: u32);
    /// Re-creates the encoder at `size`, frame ids going on. Before the first frame of the new
    /// size is sent, calls `announce(first frame id, 4:4:4)`: the viewer must hear first.
    fn resize(&self, size: (u32, u32), fps: u32, kbps: u32, announce: Box<dyn FnOnce(u32, bool) + Send>) -> anyhow::Result<()>;
    fn request_keyframe(&self);
    /// Attempts to recover from a loss after `decoded_frame_id` using a Long-Term Reference (LTR)
    /// P-frame instead of a full IDR keyframe. Returns `true` if the encoder accepted LTR recovery.
    fn recover_ltr(&self, _decoded_frame_id: u32) -> bool {
        false
    }
    fn take_stats(&self) -> VideoStats;
    fn stop(&self);
}

pub trait Input: Send + Sync {
    /// `scancode`: USB HID-style set-1 scancode as the viewer sends it.
    fn key(&self, scancode: u16, down: bool, repeat: bool);
    /// `at_current`: press where the pointer is (x, y ignored).
    fn button(&self, button: u8, down: bool, x: u16, y: u16, at_current: bool);
    /// 1/120 notch units. `precise`: continuous scrolling from a trackpad or touch screen (or a
    /// wheel the viewer already smoothed), not wheel notches.
    fn scroll(&self, dx: i16, dy: i16, precise: bool);
    /// Stream pixels.
    fn mouse_move(&self, x: u16, y: u16);
    fn mouse_rel(&self, dx: i16, dy: i16);
    fn release_all(&self);
    /// The platform's paste shortcut, where the focus is.
    fn paste(&self) {}
    /// Temporarily freezes remote input during display/app-handoff transitions without clobbering
    /// the host user's own HUD freeze toggle.
    fn set_transition_frozen(&self, _frozen: bool) {}
}

pub trait Cursor: Send {
    /// Stream pixels per display pixel: how big the pointer is drawn.
    fn set_scale(&self, scale: f32);
    fn stop(&self);
}

/// Something running for the session (audio capture).
pub trait Service: Send {
    fn stop(&self);
}

/// Waits up to the given time for the session's file connection.
pub type LinkSource = Arc<dyn Fn(Duration) -> Option<FileLink> + Send + Sync>;

/// The platform clipboard. Copies made here go to `SessionLink::copied`.
pub trait Clipboard: Send + Sync {
    fn apply_text(&self, text: String);
    fn apply_html(&self, plain: String, _html: Vec<u8>) {
        self.apply_text(plain);
    }
    fn apply_rtf(&self, plain: String, _rtf: Vec<u8>) {
        self.apply_text(plain);
    }
    /// The viewer copied files: offer them here, fetched over `link` when pasted.
    fn offer_files(&self, clip: uulan_core::files::ClipFiles, link: LinkSource);
    fn withdraw_files(&self);
    /// The viewer copied a picture: a generation for `apply_image` (a newer copy wins).
    fn begin_image(&self) -> u64;
    fn apply_image(&self, gen: u64, png: Vec<u8>);
    /// Files the viewer pasted: onto the clipboard, then `then` (the paste shortcut).
    fn paste_files(&self, items: Vec<PathBuf>, then: Box<dyn FnOnce() + Send>);
    fn stop(&self);
}

/// What was copied on the host.
#[derive(Debug)]
pub enum Copied {
    Text(String),
    Html(String, Vec<u8>),
    Rtf(String, Vec<u8>),
    Files(Vec<PathBuf>),
    Image(Vec<u8>),
    /// Files were copied and now something else was: withdraw them.
    ClearFiles,
}

/// Screen rectangle in physical desktop coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// The active display currently captured by the host video pipeline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveDisplay {
    pub id: u32,
    pub device: String,
    pub rect: DisplayRect,
    pub virt: bool,
}

/// Structured outcome of restoring physical displays after 熄屏.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayRestore {
    Restored(ActiveDisplay),
    OriginalMonitorMissing(ActiveDisplay),
    Headless(ActiveDisplay),
    Failed(String),
}

/// Result of positioning/focusing a handed-off application window on the target display.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivationResult {
    pub title: String,
    pub focused: bool,
    pub note: String,
}

/// Result of restoring a handed-off application window back to its original physical placement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreResult {
    pub restored: bool,
    pub note: String,
}

/// Prepared application target holding its pre-handoff window snapshot and verified identity.
pub trait PreparedApp: Send {
    fn title(&self) -> &str;
    fn activate(&mut self, display: &ActiveDisplay) -> Result<ActivationResult, String>;
    fn is_alive(&self) -> bool;
    fn restore(&mut self, display: &DisplayRestore) -> RestoreResult;
}

/// Platform adapter for single-app handoff (window enumeration + snapshot creation).
pub trait AppHandoff: Send {
    fn list_apps(&mut self) -> Result<Vec<uulan_core::proto::AppEntry>, String>;
    fn prepare(&mut self, item_id: u64) -> Result<Box<dyn PreparedApp>, String>;
}

/// The privacy screen: windows over the displays (the capture leaves them out), and the
/// displays dark (熄屏).
pub trait Privacy: Send {
    /// Puts the cover up. `on_hotkey`: the shortcut typed at the host to take it down.
    /// Returns how (for the log).
    fn cover(&mut self, image: Option<Vec<u8>>, on_hotkey: Box<dyn Fn() + Send + Sync>) -> anyhow::Result<String>;
    fn uncover(&mut self);
    fn set_image(&mut self, image: Option<Vec<u8>>);
    /// Whether the local emergency-exit hotkey (Ctrl+Alt+P) is actually installed for the active cover.
    fn hotkey_installed(&self) -> bool {
        true
    }
    /// Current display being streamed by this session.
    fn current_display(&self) -> ActiveDisplay {
        ActiveDisplay::default()
    }
    /// True when the session started headless on a virtual monitor (no physical monitors to turn off).
    fn is_headless(&self) -> bool {
        false
    }
    /// True when the session is streaming the composite ALL_DISPLAYS view.
    fn is_all_displays(&self) -> bool {
        false
    }
    /// Displays dark. `screen`: the viewer's screen, for a virtual display that size (超级屏);
    /// the platform moves the stream to it (`SessionLink::video_switched`).
    /// When `wait_video` is true, blocks (bounded) until the video pipeline confirms the new display.
    fn displays_off(&mut self, screen: Option<(u16, u16, u16)>, wait_video: bool) -> anyhow::Result<ActiveDisplay>;
    /// Displays back (and optionally waits for the video stream to return to the restored display).
    fn displays_on(&mut self, wait_video: bool) -> DisplayRestore;
}

/// Files and folders on the host, for the file connection.
pub trait Files: Send + Sync {
    /// Where files the viewer sends are saved.
    fn save_dir(&self) -> PathBuf;
    /// Where files fetched for pasting are staged.
    fn stage_dir(&self) -> PathBuf;
    fn browse(&self) -> Arc<Browse>;
    /// Shows a saved file (Explorer / Finder).
    fn reveal(&self, _p: &Path) {}
    /// Held while counting copied files: the system host does that as the signed-in user.
    fn as_user(&self) -> Box<dyn Any> {
        Box::new(())
    }
}
