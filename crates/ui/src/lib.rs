//! uulan's main window (devices / this computer / settings / about) and tray icon, written
//! with GPUI for Windows. The remote-session window itself stays native (lowest latency);
//! this crate only starts sessions and the host through [`Platform`].

mod icon;
mod logs;
mod picture;
mod state;
mod theme;
#[cfg(windows)]
mod tray;
mod view;

use gpui_kit::*;
use uulan_core::session::{SessionCtl, SessionEnd, SessionRequest};
use std::path::PathBuf;
use std::sync::Arc;

pub use picture::set_privacy_image_file;
pub use state::{parse_target, AppState, LogExport, Msg, Page, TrayCmd};

/// Sends to the app's state from any thread (`Launch::on_ready`).
pub type MsgSender = futures::channel::mpsc::UnboundedSender<Msg>;
pub use theme::{apply as theme_apply, init as theme_init};
pub use view::{apply_theme as view_apply_theme, MainView};

/// What the platform layer provides to the shared UI.
#[derive(Clone)]
pub struct Platform {
    /// This computer's name as other devices see it.
    pub device_name: String,
    /// uulan_core::proto::OS_WINDOWS.
    pub os: u8,
    /// Whether this machine can decode HEVC (may be slow: called on a background thread).
    pub hevc_available: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Runs one viewer session to the end (called on its own thread).
    pub run_session: Arc<dyn Fn(SessionRequest, SessionCtl) -> SessionEnd + Send + Sync>,
    /// Sharing this computer's screen, if supported here.
    pub host: Option<Arc<dyn HostBackend>>,
    /// For 关于 → 导出日志 (called on a background thread).
    pub diagnostics: Arc<dyn Fn() -> Diagnostics + Send + Sync>,
    /// For 关于 → 网络诊断 (called on a background thread with configured relay URLs).
    pub run_doctor: Option<Arc<dyn Fn(Vec<String>) -> Result<String, String> + Send + Sync>>,
    /// For 设置 → P2P 设置 → 测速并排序: returns `(ordered_custom_urls, human_report)`.
    pub probe_relays: Option<Arc<dyn Fn(Vec<String>, bool) -> Result<(Vec<String>, String), String> + Send + Sync>>,
    /// Optional external EasyTier mesh plugin controller.
    pub easytier: Option<Arc<dyn EasyTierBackend>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EasyTierState {
    #[default]
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EasyTierPeer {
    pub hostname: String,
    pub ipv4: String,
    pub latency_ms: Option<u64>,
    pub cost: String,
    pub nat_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EasyTierStatus {
    pub state: EasyTierState,
    pub binary_path: Option<String>,
    pub local_ipv4: Option<String>,
    pub peers: Vec<EasyTierPeer>,
    pub last_log: Option<String>,
    pub error: Option<String>,
}

/// Optional user-supplied EasyTier mesh VPN plugin backend.
pub trait EasyTierBackend: Send + Sync {
    fn status(&self) -> EasyTierStatus;
    fn apply(&self, cfg: &uulan_core::config::EasyTierConfig) -> Result<EasyTierStatus, String>;
    fn stop(&self);
}

/// What 导出日志 packs, from the platform.
#[derive(Default)]
pub struct Diagnostics {
    /// Folders whose log files (*.log, *.jsonl) go into the zip, under each label ("" = top).
    pub log_dirs: Vec<(&'static str, PathBuf)>,
    /// This machine for the report: OS version, graphics adapters, video encoders.
    pub system: String,
    /// Where the zip goes (Windows: the Desktop). None: the temp folder.
    pub save_dir: Option<PathBuf>,
}

/// A system permission or optional service the host can use.
#[derive(Clone, Debug)]
pub struct Permission {
    pub name: &'static str,
    pub granted: bool,
    /// Hosting doesn't work without it. When one is missing with 允许被控 on, the app opens on 本机
    /// to ask for it. Windows' system service is optional (only for the lock screen and UAC prompts).
    pub required: bool,
    /// Shown while not granted: what doesn't work without it.
    pub hint: &'static str,
    /// The button that fixes it ("打开系统设置").
    pub action: &'static str,
    /// Shown once granted ("已允许").
    pub done: &'static str,
    /// Hosting works without it but breaks in everyday use, so while it is missing with 允许被控
    /// on the user is told at once: on top of 本机, in the sidebar, the status bar and the tray
    /// menu (Windows: neither the system service nor run as administrator).
    pub warning: Option<PermissionWarning>,
}

/// What a missing [`Permission`] breaks, in words for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PermissionWarning {
    /// One line for the status bar and the tray menu.
    pub short: &'static str,
    /// What goes wrong and how to fix it, on top of 本机.
    pub detail: &'static str,
}

/// The platform's host ("允许被控").
pub trait HostBackend: Send + Sync {
    fn p2p_status(&self) -> uulan_core::target::P2pStatus { Default::default() }

    fn set_p2p_config(&self, _cfg: &mut uulan_core::config::HostConfig) -> Result<(), String> {
        Err("当前平台暂不支持 P2P".into())
    }

    fn reset_p2p_key(&self, _cfg: &mut uulan_core::config::HostConfig) -> Result<(), String> {
        Err("当前平台暂不支持 P2P".into())
    }

    /// Starts listening. `on_status` receives the current viewer ("ip · size · display") or None,
    /// from any thread.
    fn start(&self, port: u16, password: &str, on_status: Box<dyn Fn(Option<String>) + Send + Sync>) -> anyhow::Result<()>;
    /// Stops listening and ends the current session.
    fn stop(&self);
    /// Ends the current session but keeps listening.
    fn disconnect(&self);
    /// Takes effect for the next connection.
    fn set_password(&self, password: &str);
    /// Permissions the host needs and whether they are granted (empty: none needed).
    fn permissions(&self) -> Vec<Permission> {
        Vec::new()
    }
    /// Opens the system settings page for `permissions()[index]` (or does what its action says).
    fn open_permission_settings(&self, _index: usize) {}
    /// 开机启动: whether uulan starts in the tray when the user signs in. None: not
    /// offered here.
    fn autostart(&self) -> Option<bool> {
        None
    }
    /// Turns 开机启动 on or off, from a background thread: it may wait for the user to approve
    /// (UAC). Err: what to tell the user.
    fn set_autostart(&self, _on: bool) -> Result<(), String> {
        Err("这里不支持开机启动".into())
    }
}

/// How the app starts.
#[derive(Default)]
pub struct Launch {
    /// Connect right away (command line `uulan <host>`).
    pub connect: Option<SessionRequest>,
    /// Start in the tray without opening the main window.
    pub background: bool,
    /// Called once the app runs, with a way to reach it from other threads (Windows: a later
    /// launch's command line, win/instance.rs).
    pub on_ready: Option<Box<dyn FnOnce(MsgSender)>>,
}

gpui_kit::assets::icon_assets!(ExtraIcons, [Monitor, ScreenShare, Sun, Moon, SunMoon]);

/// The component icons plus the few extra Lucide icons this UI uses.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

// The tray observer and message pump use weak handles. The app must own the
// receiver even at background startup and after the last window closes.
struct ResidentState {
    _state: Entity<AppState>,
}
impl Global for ResidentState {}

impl AppState {
    pub fn retain_for_app(state: &Entity<Self>, cx: &mut App) {
        cx.set_global(ResidentState { _state: state.clone() });
    }
}

/// Runs the GPUI application until the user quits.
pub fn run(platform: Platform, mut launch: Launch) {
    // Quit only through AppState::quit (tray 「退出」, or closing the main window with 「关闭窗口时留在
    // 托盘」 off). GPUI's default on Windows quits once the last window is closed, which ended the app
    // (and the host in it) even with that setting on, and left no tray icon to reopen it from.
    let app = gpui_kit::application().with_assets(AppAssets).with_quit_mode(QuitMode::Explicit);
    app.run(move |cx| {
        gpui_kit::init(cx);
        theme::init(cx);
        let background = launch.background;
        let on_ready = launch.on_ready.take();
        let state = cx.new(|cx| AppState::new(platform, cx));
        AppState::retain_for_app(&state, cx);
        let appearance = state.read(cx).cfg.ui.appearance;
        theme::apply(appearance, cx);
        state.update(cx, |s, cx| s.startup(launch, cx));
        if !background || state.read(cx).permission_needed() {
            view::open_main_window(&state, cx);
        }
        #[cfg(windows)]
        tray::install(&state, cx);
        if let Some(f) = on_ready {
            f(state.read(cx).sender());
        }
    });
}
