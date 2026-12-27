//! Application state shared by the main window and the tray: settings, discovered devices,
//! the running viewer session and this computer's host.

use uulan_core::target::{P2pStatus, Target};
use crate::{EasyTierStatus, HostBackend, Launch, Permission, PermissionWarning, Platform};
use futures::{channel::mpsc, StreamExt};
use gpui_kit::*;
use uulan_core::config::{new_password, unix_now, Config, EasyTierConfig, SavedHost};
use uulan_core::discovery::{self, Found};
use uulan_core::proto::DEFAULT_PORT;
use uulan_core::session::{SessionCtl, SessionEnd, SessionRequest};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Devices,
    Host,
    Settings,
    About,
}

/// Something that happened off the main thread (or in the tray).
pub enum Msg {
    Found(Vec<Found>),
    Scanning(bool),
    Hevc(bool),
    /// The running session changed (connected / status line).
    Wake,
    SessionDone(SessionEnd),
    HostStatus(Option<String>),
    Tray(TrayCmd),
    /// Connect (Windows: `uulan <host>` started while the app was already running).
    Connect(SessionRequest),
    LogsExported(Result<std::path::PathBuf, String>),
    DoctorDone(Result<String, String>),
    RelayProbeDone(Result<(Vec<String>, String), String>),
    EasyTierUpdated(Result<EasyTierStatus, String>),
    WakeTick { addr: String, port: u16, elapsed: u8 },
    WakeOnline { addr: String, port: u16, connect: Option<SessionRequest> },
    WakeTimeout { addr: String, port: u16, name: String },
    WakeError(String),
}

#[derive(Clone, Debug)]
pub struct WakeTask {
    pub addr: String,
    pub port: u16,
    pub name: String,
    pub elapsed_secs: u8,
    pub cancel: Arc<AtomicBool>,
}

/// 关于 → 导出日志.
#[derive(Clone, Default)]
pub enum LogExport {
    #[default]
    Idle,
    Running,
    Done(std::path::PathBuf),
    Failed(String),
}

/// 关于 → 网络诊断.
#[derive(Clone, Default)]
pub enum DoctorState {
    #[default]
    Idle,
    Running,
    Done(String),
    Failed(String),
}

/// 设置 → P2P 设置 → 测速并排序.
#[derive(Clone, Default)]
pub enum RelayProbeState {
    #[default]
    Idle,
    Running,
    Done { ranked_custom: Vec<String>, report: String },
    Failed(String),
}

#[derive(Clone, Copy, Debug)]
pub enum TrayCmd {
    ShowWindow,
    /// Opens the window on 本机, where the host's warning is (AppState::host_warning).
    ShowHost,
    ToggleHost,
    CopyHostInfo,
    Disconnect,
    Quit,
}

pub struct Running {
    pub ctl: SessionCtl,
    pub addr: String,
    pub port: u16,
    pub password: String,
    pub remember: bool,
}

impl Running {
    pub fn connected(&self) -> bool {
        self.ctl.connected.load(Relaxed)
    }
}

pub struct Message {
    pub error: bool,
    pub text: String,
}

/// LAN discovery on a background thread, paused while a session runs.
struct Scanner {
    paused: Arc<AtomicBool>,
    kick: Arc<AtomicBool>,
    /// Recently used hosts, probed by unicast too: a broadcast reply can be dropped by a
    /// firewall (e.g. a network marked Public on Windows) while a direct request/reply passes.
    saved: Arc<Mutex<Vec<(String, u16)>>>,
}

impl Scanner {
    fn spawn(port: u16, tx: mpsc::UnboundedSender<Msg>) -> Scanner {
        let s = Scanner { paused: Arc::default(), kick: Arc::default(), saved: Arc::default() };
        let (paused, kick, saved) = (s.paused.clone(), s.kick.clone(), s.saved.clone());
        let _ = std::thread::Builder::new().name("discovery".into()).spawn(move || loop {
            if !paused.load(Relaxed) {
                let _ = tx.unbounded_send(Msg::Scanning(true));
                let mut f = discovery::discover(port, Duration::from_millis(800));
                let probes = saved.lock().unwrap().clone();
                for (addr, port) in probes {
                    if !Target::is_lan(&addr) || f.iter().any(|x| x.addr.to_string() == addr && x.port == port) {
                        continue;
                    }
                    if let Some(p) = discovery::probe(&addr, port, Duration::from_millis(450)) {
                        if !f.iter().any(|x| x.addr == p.addr && x.port == p.port) {
                            f.push(p);
                        }
                    }
                }
                discovery::finish(&mut f);
                if tx.unbounded_send(Msg::Found(f)).is_err() {
                    return;
                }
                let _ = tx.unbounded_send(Msg::Scanning(false));
            }
            for _ in 0..40 {
                if kick.swap(false, Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        s
    }
}

pub struct AppState {
    pub platform: Platform,
    pub cfg: Config,
    pub page: Page,
    pub found: Vec<Found>,
    pub scanning: bool,
    scanner: Scanner,
    pub hevc: Option<bool>,
    pub running: Option<Running>,
    pub message: Option<Message>,
    /// Display picked for the next connection (0 = the host's main display).
    pub display_id: u32,
    pub remember: bool,
    /// The host is listening.
    pub host_on: bool,
    /// Current viewer of this computer.
    pub host_peer: Option<String>,
    /// The host backend's Permission::warning, while that permission is missing (watched).
    perm_warning: Option<PermissionWarning>,
    pub host_error: Option<String>,
    /// Bumped when a session connects or ends, so windows can minimize / come back.
    pub session_epoch: u64,
    pub log_export: LogExport,
    pub doctor: DoctorState,
    pub relay_probe: RelayProbeState,
    pub easytier_status: EasyTierStatus,
    pub easytier_busy: bool,
    pub easytier_error: Option<String>,
    /// 开机启动 as the system has it (None: not offered), being changed, and why that failed.
    pub autostart: Option<bool>,
    pub autostart_busy: bool,
    pub autostart_error: Option<String>,
    pub waking: Option<WakeTask>,
    pub last_failed_target: Option<(String, u16)>,
    tx: mpsc::UnboundedSender<Msg>,
    _rx: Task<()>,
}

/// The warning of a missing permission that has one.
fn perm_warning(perms: &[Permission]) -> Option<PermissionWarning> {
    perms.iter().filter(|p| !p.granted).find_map(|p| p.warning)
}

/// A connection that would show this computer inside itself, endlessly: to its own address, or
/// back to the computer that is controlling it right now.
struct LoopCheck {
    p2p: P2pStatus,
    peer: Option<std::net::Ipv4Addr>,
    peer_name: Option<String>,
    same_name: bool,
}

impl LoopCheck {
    /// Why not to connect to `addr` (resolving a name may take a moment: the session thread).
    fn refuse(&self, addr: &str, port: u16) -> Option<String> {
        use std::net::{IpAddr, ToSocketAddrs};
        if let Ok(Target::P2p { endpoint_id, .. }) = Target::parse(addr, port) {
            return if self.p2p.endpoint_id.as_ref() == Some(&endpoint_id) {
                Some("这是本机的设备 ID，请选择另一台电脑".into())
            } else if self
                .p2p
                .remote_id
                .as_deref()
                .is_some_and(|r| r == endpoint_id || (r.len() >= 10 && endpoint_id.starts_with(r)))
            {
                Some("这台设备正在控制本机，请先断开连接".into())
            } else { None };
        }
        if !Target::is_lan(addr) { return Some("短 ID 解析服务尚未启用，请输入完整设备 ID".into()); }
        let ips: Vec<std::net::Ipv4Addr> = (addr, port)
            .to_socket_addrs()
            .map(|a| {
                a.filter_map(|s| match s.ip() {
                    IpAddr::V4(v) => Some(v),
                    IpAddr::V6(_) => None,
                })
                .collect()
            })
            .unwrap_or_default();
        if let Some(ip) = ips.iter().find(|ip| discovery::is_this_computer(**ip)) {
            return Some(format!(
                "{ip} 是这台电脑自己的地址：连自己会让画面一层套一层地无限嵌套。请连接另一台电脑；\
                 如果是以前保存的设备，它的地址可能已经变了，请在上方列表里重新选它"
            ));
        }
        if self.same_name || self.peer.is_some_and(|p| ips.contains(&p)) {
            let who = self.peer_name.clone().map_or_else(|| self.peer.map(|p| p.to_string()).unwrap_or_default(), |n| format!("「{n}」"));
            return Some(format!(
                "{who}正在控制这台电脑，再从这里连回它，两边画面会互相套住、无限嵌套。请先在任意一边断开那次控制"
            ));
        }
        None
    }
}

/// "addr" or "addr:port" -> (addr, port).
pub fn parse_target(s: &str) -> Option<(String, u16)> {
    Target::parse(s, DEFAULT_PORT).ok().map(|t| t.logical_address())
}

pub fn target_string(addr: &str, port: u16) -> String {
    if port == DEFAULT_PORT {
        addr.to_string()
    } else if addr.contains(':') {
        format!("[{addr}]:{port}")
    } else {
        format!("{addr}:{port}")
    }
}

impl AppState {
    /// Messages from other threads and the tray, handled on the main thread.
    fn message_pump(cx: &mut Context<Self>) -> (mpsc::UnboundedSender<Msg>, Task<()>) {
        let (tx, mut rx) = mpsc::unbounded::<Msg>();
        let task = cx.spawn(async move |this, cx| {
            while let Some(m) = rx.next().await {
                if this.update(cx, |s, cx| s.handle(m, cx)).is_err() {
                    break;
                }
            }
        });
        (tx, task)
    }

    pub fn new(platform: Platform, cx: &mut Context<Self>) -> Self {
        let (tx, rx_task) = Self::message_pump(cx);
        let cfg = Config::load();
        let scanner = Scanner::spawn(DEFAULT_PORT, tx.clone());
        *scanner.saved.lock().unwrap() = cfg.hosts.iter().map(|h| (h.addr.clone(), h.port)).collect();
        let autostart = platform.host.as_ref().and_then(|h| h.autostart());
        AppState {
            platform,
            cfg,
            page: Page::Devices,
            found: Vec::new(),
            scanning: true,
            scanner,
            hevc: None,
            running: None,
            message: None,
            display_id: 0,
            remember: true,
            host_on: false,
            host_peer: None,
            perm_warning: None,
            host_error: None,
            session_epoch: 0,
            log_export: LogExport::Idle,
            doctor: DoctorState::Idle,
            relay_probe: RelayProbeState::Idle,
            easytier_status: EasyTierStatus::default(),
            easytier_busy: false,
            easytier_error: None,
            autostart,
            autostart_busy: false,
            autostart_error: None,
            waking: None,
            last_failed_target: None,
            tx,
            _rx: rx_task,
        }
    }

    /// For the UI preview: a state that never touches the network.
    pub fn new_offline(platform: Platform, cfg: Config, found: Vec<Found>, cx: &mut Context<Self>) -> Self {
        let (tx, rx_task) = Self::message_pump(cx);
        let scanner = Scanner { paused: Arc::new(AtomicBool::new(true)), kick: Arc::default(), saved: Arc::default() };
        AppState {
            platform,
            cfg,
            page: Page::Devices,
            found,
            scanning: false,
            scanner,
            hevc: Some(true),
            running: None,
            message: None,
            display_id: 0,
            remember: true,
            host_on: false,
            host_peer: None,
            perm_warning: None,
            host_error: None,
            session_epoch: 0,
            log_export: LogExport::Idle,
            doctor: DoctorState::Idle,
            relay_probe: RelayProbeState::Idle,
            easytier_status: EasyTierStatus::default(),
            easytier_busy: false,
            easytier_error: None,
            autostart: None,
            autostart_busy: false,
            autostart_error: None,
            waking: None,
            last_failed_target: None,
            tx,
            _rx: rx_task,
        }
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<Msg> {
        self.tx.clone()
    }

    pub fn startup(&mut self, launch: Launch, cx: &mut Context<Self>) {
        let (probe, tx) = (self.platform.hevc_available.clone(), self.tx.clone());
        let _ = std::thread::Builder::new().name("hevc-probe".into()).spawn(move || {
            let _ = tx.unbounded_send(Msg::Hevc(probe()));
        });
        if self.cfg.host.enabled {
            self.host_start(cx);
        }
        if let Some(et) = self.platform.easytier.clone() {
            let tx = self.tx.clone();
            let cfg = self.cfg.easytier.clone();
            self.easytier_busy = true;
            let _ = std::thread::Builder::new().name("easytier-init".into()).spawn(move || {
                let res = if cfg.enabled { et.apply(&cfg) } else { Ok(et.status()) };
                let _ = tx.unbounded_send(Msg::EasyTierUpdated(res));
            });
        }
        self.watch_permissions(cx);
        if self.permission_needed() {
            self.page = Page::Host;
        }
        if let Some(req) = launch.connect {
            self.start_session(req, true, cx);
        }
    }

    fn handle(&mut self, m: Msg, cx: &mut Context<Self>) {
        match m {
            Msg::Found(f) => {
                let mut changed = false;
                for item in &f {
                    if let Some(mac) = item.mac {
                        let mac_str = uulan_core::wol::format_mac(mac);
                        if self.cfg.update_host_mac(&item.addr.to_string(), item.port, Some(mac_str)) {
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.cfg.save();
                }
                self.found = f;
            }
            Msg::Scanning(b) => self.scanning = b,
            Msg::Hevc(b) => self.hevc = Some(b),
            Msg::Wake => {
                if self.running.as_ref().is_some_and(|r| r.connected()) {
                    self.session_epoch += 1;
                }
            }
            Msg::SessionDone(end) => self.finish(end),
            Msg::HostStatus(p) => self.host_peer = p,
            Msg::Tray(c) => self.tray(c, cx),
            Msg::Connect(req) if self.running.is_none() => self.start_session(req, true, cx),
            Msg::Connect(req) => self.set_message(true, format!("已经有一个会话在进行，没有连接 {}", req.addr)),
            Msg::LogsExported(r) => {
                self.log_export = match r {
                    Ok(path) => {
                        cx.reveal_path(&path);
                        LogExport::Done(path)
                    }
                    Err(e) => LogExport::Failed(e),
                }
            }
            Msg::DoctorDone(r) => {
                self.doctor = match r {
                    Ok(text) => DoctorState::Done(text),
                    Err(e) => DoctorState::Failed(e),
                };
            }
            Msg::RelayProbeDone(r) => {
                self.relay_probe = match r {
                    Ok((ranked_custom, report)) => RelayProbeState::Done { ranked_custom, report },
                    Err(e) => RelayProbeState::Failed(e),
                };
            }
            Msg::EasyTierUpdated(r) => {
                self.easytier_busy = false;
                match r {
                    Ok(st) => {
                        self.easytier_error = st.error.clone();
                        self.easytier_status = st;
                    }
                    Err(e) => {
                        self.easytier_error = Some(e.clone());
                        self.easytier_status.state = crate::EasyTierState::Error;
                        self.easytier_status.error = Some(e);
                    }
                }
            }
            Msg::WakeTick { addr, port, elapsed } => {
                if let Some(w) = self.waking.as_mut().filter(|w| w.addr == addr && w.port == port) {
                    w.elapsed_secs = elapsed;
                }
            }
            Msg::WakeOnline { addr, port, connect } => {
                if self.waking.as_ref().is_some_and(|w| w.addr == addr && w.port == port) {
                    let name = self.waking.take().map(|w| w.name).unwrap_or_else(|| addr.clone());
                    self.last_failed_target = None;
                    self.refresh();
                    if let Some(req) = connect {
                        if self.running.is_none() {
                            self.start_session(req, self.remember, cx);
                        }
                    } else {
                        self.set_message(false, format!("「{name}」已唤醒上线，现在可以连接"));
                    }
                }
            }
            Msg::WakeTimeout { addr, port, name } => {
                if self.waking.as_ref().is_some_and(|w| w.addr == addr && w.port == port) {
                    self.waking = None;
                    self.set_message(
                        true,
                        format!(
                            "已向「{name}」发送 WOL 唤醒包，但 45 秒内未检测到上线。请确认被控端主板 BIOS 与网卡已开启 Wake-on-LAN（魔术包唤醒）。"
                        ),
                    );
                }
            }
            Msg::WakeError(e) => {
                self.waking = None;
                self.set_message(true, e);
            }
        }
        cx.notify();
    }

    fn tray(&mut self, c: TrayCmd, cx: &mut Context<Self>) {
        match c {
            // Not inside this update: building the window reads AppState.
            TrayCmd::ShowWindow => {
                let state = cx.entity();
                cx.defer(move |cx| crate::view::open_main_window(&state, cx));
            }
            TrayCmd::ShowHost => {
                self.page = Page::Host;
                let state = cx.entity();
                cx.defer(move |cx| crate::view::open_main_window(&state, cx));
            }
            TrayCmd::ToggleHost => {
                let on = !self.host_on;
                self.set_host_enabled(on, cx);
            }
            TrayCmd::CopyHostInfo => cx.write_to_clipboard(ClipboardItem::new_string(self.host_info_text())),
            TrayCmd::Disconnect => {
                if let Some(r) = &self.running {
                    r.ctl.stop.store(true, Relaxed);
                }
                if self.host_peer.is_some() {
                    if let Some(h) = &self.platform.host {
                        h.disconnect();
                    }
                }
            }
            TrayCmd::Quit => self.quit(cx),
        }
    }

    pub fn quit(&mut self, cx: &mut Context<Self>) {
        if let Some(r) = &self.running {
            r.ctl.stop.store(true, Relaxed);
        }
        if self.host_on {
            if let Some(h) = &self.platform.host {
                h.stop();
            }
        }
        if let Some(et) = &self.platform.easytier {
            et.stop();
        }
        self.cfg.save();
        // After this update: quitting closes windows, whose callbacks read AppState.
        cx.defer(|cx| cx.quit());
    }

    pub fn save(&self) {
        self.cfg.save();
    }

    pub fn refresh(&mut self) {
        self.scanner.kick.store(true, Relaxed);
    }

    pub fn forget(&mut self, addr: &str, port: u16) {
        self.cfg.hosts.retain(|h| !(h.addr == addr && h.port == port));
        *self.scanner.saved.lock().unwrap() = self.cfg.hosts.iter().map(|h| (h.addr.clone(), h.port)).collect();
        self.cfg.save();
    }

    pub fn found_for(&self, addr: &str, port: u16) -> Option<&Found> {
        self.found.iter().find(|f| f.addr.to_string() == addr && f.port == port)
    }

    /// Native size of the display that would be streamed from `target`, if known.
    pub fn native_size(&self, target: Option<&(String, u16)>) -> Option<(u32, u32)> {
        let f = target.and_then(|(a, p)| self.found_for(a, *p))?;
        let d = f.displays.iter().find(|x| x.id == self.display_id).or_else(|| f.displays.iter().find(|x| x.main))?;
        Some((d.width as u32, d.height as u32))
    }

    pub fn set_message(&mut self, error: bool, text: impl Into<String>) {
        self.message = Some(Message { error, text: text.into() });
    }

    /// 网络诊断: probes UDP NAT traversal, proxy Fake-IP and relay latency in the background.
    pub fn start_doctor(&mut self) {
        if matches!(self.doctor, DoctorState::Running) {
            return;
        }
        let Some(run) = self.platform.run_doctor.clone() else {
            self.doctor = DoctorState::Failed("当前平台暂不支持网络诊断".into());
            return;
        };
        self.doctor = DoctorState::Running;
        let relays = self.cfg.host.p2p_relay_urls.clone();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("net-doctor".into()).spawn(move || {
            let r = run(relays);
            let _ = tx.unbounded_send(Msg::DoctorDone(r));
        });
        if let Err(e) = spawned {
            self.doctor = DoctorState::Failed(e.to_string());
        }
    }

    /// 设置 → P2P 设置 → 测速并排序.
    pub fn start_relay_probe(&mut self, custom_urls: Vec<String>, include_defaults: bool) {
        if matches!(self.relay_probe, RelayProbeState::Running) {
            return;
        }
        let Some(probe) = self.platform.probe_relays.clone() else {
            self.relay_probe = RelayProbeState::Failed("当前平台暂不支持中继测速".into());
            return;
        };
        self.relay_probe = RelayProbeState::Running;
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("relay-probe".into()).spawn(move || {
            let r = probe(custom_urls, include_defaults);
            let _ = tx.unbounded_send(Msg::RelayProbeDone(r));
        });
        if let Err(e) = spawned {
            self.relay_probe = RelayProbeState::Failed(e.to_string());
        }
    }

    pub fn apply_easytier(&mut self, cfg: EasyTierConfig) {
        let Some(et) = self.platform.easytier.clone() else {
            self.easytier_error = Some("当前平台暂不支持 EasyTier 插件".into());
            return;
        };
        self.cfg.easytier = cfg.clone();
        self.cfg.save();
        self.easytier_busy = true;
        self.easytier_error = None;
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("easytier-apply".into()).spawn(move || {
            let r = et.apply(&cfg);
            let _ = tx.unbounded_send(Msg::EasyTierUpdated(r));
        });
        if let Err(e) = spawned {
            self.easytier_busy = false;
            self.easytier_error = Some(e.to_string());
        }
    }

    pub fn refresh_easytier(&mut self) {
        let Some(et) = self.platform.easytier.clone() else { return };
        if self.easytier_busy {
            return;
        }
        self.easytier_busy = true;
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("easytier-status".into()).spawn(move || {
            let st = et.status();
            let _ = tx.unbounded_send(Msg::EasyTierUpdated(Ok(st)));
        });
        if let Err(e) = spawned {
            self.easytier_busy = false;
            self.easytier_error = Some(e.to_string());
        }
    }

    /// 导出日志: packs the logs into a zip on a background thread, then shows it in Explorer /
    /// Finder.
    pub fn export_logs(&mut self) {
        if matches!(self.log_export, LogExport::Running) {
            return;
        }
        self.log_export = LogExport::Running;
        let app = self.diagnostics_text();
        let (platform, tx) = (self.platform.clone(), self.tx.clone());
        let spawned = std::thread::Builder::new().name("export-logs".into()).spawn(move || {
            let r = crate::logs::export(&platform, &app).map_err(|e| format!("{e:#}"));
            let _ = tx.unbounded_send(Msg::LogsExported(r));
        });
        if let Err(e) = spawned {
            self.log_export = LogExport::Failed(e.to_string());
        }
    }

    /// The app's side of the report: host switch, the last message, viewer settings (no passwords).
    fn diagnostics_text(&self) -> String {
        let v = &self.cfg.settings;
        let mut s = format!(
            "允许被控：{}，端口 {}\n控制设置：{:?} {} fps {:?} {:?} 4:4:4={}\n中继回退 N0：{}\nEasyTier：enabled={} state={:?} ip={} peers={}\n",
            if self.host_on { "开" } else { "关" },
            self.cfg.host.port,
            v.resolution,
            v.fps,
            v.quality,
            v.codec,
            v.chroma_444,
            self.cfg.host.p2p_relay_fallback,
            self.cfg.easytier.enabled,
            self.easytier_status.state,
            self.easytier_status.local_ipv4.as_deref().unwrap_or("-"),
            self.easytier_status.peers.len()
        );
        if let Some(e) = &self.host_error {
            s += &format!("被控端错误：{e}\n");
        }
        if let Some(p) = &self.host_peer {
            s += &format!("正在被控制：{p}\n");
        }
        if let Some(m) = &self.message {
            s += &format!("最近的提示：{}\n", m.text);
        }
        match &self.doctor {
            DoctorState::Done(report) => {
                s += &format!("\n--- 最近一次网络诊断 ---\n{report}\n");
            }
            DoctorState::Failed(err) => {
                s += &format!("\n--- 最近一次网络诊断失败 ---\n{err}\n");
            }
            DoctorState::Idle | DoctorState::Running => {}
        }
        s
    }

    /// Connect button.
    pub fn connect(&mut self, target: &str, password: &str, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let req = match self.build_connect_request(target, password) {
            Ok(req) => req,
            Err(e) => { self.set_message(true, e); return; }
        };
        let remember = self.remember;
        self.last_failed_target = None;
        self.cancel_wake();
        self.start_session(req, remember, cx);
    }

    pub fn cancel_wake(&mut self) {
        if let Some(w) = self.waking.take() {
            w.cancel.store(true, Relaxed);
        }
    }

    pub fn set_host_mac(&mut self, addr: &str, port: u16, mac: Option<String>) {
        if self.cfg.update_host_mac(addr, port, mac) {
            self.cfg.save();
        }
    }

    pub fn build_connect_request(&self, target: &str, password: &str) -> Result<SessionRequest, &'static str> {
        let target = Target::parse(target, DEFAULT_PORT).map_err(|_| "请输入被控端 IP 或设备 ID")?;
        let (addr, port) = target.logical_address();
        let wan = matches!(target, Target::P2p { .. });
        let password = match &target {
            Target::P2p { password: Some(pw), .. } => pw.as_str(),
            Target::ShortId(_) => return Err("短 ID 解析服务尚未启用，请输入完整设备 ID"),
            _ => password,
        };
        if password.is_empty() {
            return Err("请输入密码（被控端的「本机」页或托盘图标里可以看到）");
        }
        let native = self.native_size(Some(&(addr.clone(), port)));
        let host_os = self.found_for(&addr, port).map(|f| f.os);
        let mut p2p_hints = Vec::new();
        if let Target::P2p { endpoint_id, .. } = &target {
            for f in &self.found {
                if let Some((id, udp_port)) = &f.p2p {
                    if id == endpoint_id && *udp_port > 0 {
                        let sa = std::net::SocketAddr::from((f.addr, *udp_port));
                        if !p2p_hints.contains(&sa) {
                            p2p_hints.push(sa);
                        }
                    }
                }
            }
        }
        Ok(SessionRequest {
            wan,
            addr,
            port,
            password: password.to_string(),
            display_id: self.display_id,
            native,
            host_os,
            settings: self.cfg.settings.clone(),
            hevc_available: self.hevc.unwrap_or(true),
            size_override: None,
            bitrate_override: None,
            screen: None,
            parent_token: None,
            popout: false,
            p2p_hints,
        })
    }

    /// Sends a WOL magic packet and polls for the host to come online (up to 45 s).
    /// When `connect` is `Some`, automatically starts the session once reachable.
    pub fn wake_host(&mut self, addr: &str, port: u16, connect: Option<SessionRequest>, cx: &mut Context<Self>) {
        if !Target::is_lan(addr) { return; }
        let Some(saved) = self.cfg.host(addr, port).cloned() else {
            self.set_message(true, "未找到该设备的保存记录，请先填写 MAC 地址");
            cx.notify();
            return;
        };
        let Some(mac) = saved.mac.as_deref().and_then(uulan_core::wol::parse_mac) else {
            self.set_message(true, "该设备还没有记录 MAC 地址，请先在列表中点击「MAC」填写");
            cx.notify();
            return;
        };
        let broadcast = saved.broadcast.as_deref().and_then(|s| s.trim().parse::<std::net::Ipv4Addr>().ok());
        let name = if saved.name.is_empty() { saved.addr.clone() } else { saved.name.clone() };
        self.cancel_wake();
        let cancel = Arc::new(AtomicBool::new(false));
        self.waking = Some(WakeTask {
            addr: addr.to_string(),
            port,
            name: name.clone(),
            elapsed_secs: 0,
            cancel: cancel.clone(),
        });
        self.message = None;
        let tx = self.tx.clone();
        let addr_s = addr.to_string();
        let spawned = std::thread::Builder::new().name("wol-wake".into()).spawn(move || {
            if let Err(e) = uulan_core::wol::send_wol(mac, broadcast) {
                let _ = tx.unbounded_send(Msg::WakeError(format!("发送 WOL 唤醒包失败：{e}")));
                return;
            }
            use std::net::{TcpStream, ToSocketAddrs};
            for step in 0..23u8 {
                if cancel.load(Relaxed) {
                    return;
                }
                let elapsed = step * 2;
                let _ = tx.unbounded_send(Msg::WakeTick { addr: addr_s.clone(), port, elapsed });
                let online = discovery::probe(&addr_s, port, Duration::from_millis(550)).is_some()
                    || (addr_s.as_str(), port)
                        .to_socket_addrs()
                        .ok()
                        .and_then(|mut a| a.find(|s| s.is_ipv4()))
                        .is_some_and(|sa| TcpStream::connect_timeout(&sa, Duration::from_millis(550)).is_ok());
                if online {
                    let _ = tx.unbounded_send(Msg::WakeOnline { addr: addr_s, port, connect });
                    return;
                }
                for _ in 0..14 {
                    if cancel.load(Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            if !cancel.load(Relaxed) {
                let _ = tx.unbounded_send(Msg::WakeTimeout { addr: addr_s, port, name });
            }
        });
        if let Err(e) = spawned {
            self.waking = None;
            self.set_message(true, format!("无法启动唤醒线程：{e}"));
        }
        cx.notify();
    }

    fn start_session(&mut self, req: SessionRequest, remember: bool, cx: &mut Context<Self>) {
        let tx = self.tx.clone();
        let wake = self.tx.clone();
        let ctl = SessionCtl {
            notify: Some(Arc::new(move || {
                let _ = wake.unbounded_send(Msg::Wake);
            })),
            ..Default::default()
        };
        let (c2, run) = (ctl.clone(), self.platform.run_session.clone());
        let (addr, port, password) = (req.addr.clone(), req.port, req.password.clone());
        let loopback = self.loop_check(&req.addr);
        let spawned = std::thread::Builder::new().name("session".into()).spawn(move || {
            let end = match loopback.refuse(&req.addr, req.port) {
                Some(why) => SessionEnd {
                    settings: req.settings.clone(),
                    display_id: req.display_id,
                    host_name: None,
                    displays: Vec::new(),
                    host_os: None,
                    error: Some(why),
                },
                None => run(req, c2),
            };
            let _ = tx.unbounded_send(Msg::SessionDone(end));
        });
        match spawned {
            Ok(_) => {
                self.cfg.save();
                self.scanner.paused.store(true, Relaxed);
                self.message = None;
                self.running = Some(Running { ctl, addr, port, password, remember });
            }
            Err(e) => self.set_message(true, format!("无法启动会话线程：{e}")),
        }
        cx.notify();
    }

    /// What tells a connection that would loop back: the computer controlling this one right now
    /// (its address, and its name when known) and whether `target` is known to be it by name.
    fn loop_check(&self, target: &str) -> LoopCheck {
        let peer = self.host_peer.as_deref().and_then(|p| p.split(" · ").next()).and_then(|s| s.trim().parse().ok());
        let name_of = |ip: std::net::Ipv4Addr| {
            self.found
                .iter()
                .find(|f| f.addr == ip)
                .map(|f| f.name.clone())
                .or_else(|| self.cfg.hosts.iter().find(|h| h.addr == ip.to_string()).map(|h| h.name.clone()))
                .filter(|n| !n.is_empty())
        };
        let peer_name = peer.and_then(name_of);
        // The same computer reached on another of its addresses (wired and Wi-Fi).
        let target_name = target
            .parse()
            .ok()
            .and_then(name_of)
            .or_else(|| self.cfg.hosts.iter().find(|h| h.addr == target).map(|h| h.name.clone()));
        let same_name = peer_name.is_some() && target_name == peer_name;
        LoopCheck { peer, peer_name, same_name, p2p: self.p2p_status() }
    }

    pub fn stop_session(&mut self) {
        if let Some(r) = &self.running {
            r.ctl.stop.store(true, Relaxed);
        }
    }

    /// Notifies a running session (if any) that the saved privacy-screen picture changed.
    pub fn notify_privacy_image_changed(&self) {
        if let Some(r) = &self.running {
            r.ctl.privacy_image_rev.fetch_add(1, Relaxed);
            r.ctl.notify();
        }
    }

    fn finish(&mut self, end: SessionEnd) {
        let Some(r) = self.running.take() else { return };
        self.cfg.settings = end.settings;
        if let Some(name) = end.host_name {
            let mac = self.found_for(&r.addr, r.port).and_then(|f| f.mac).map(uulan_core::wol::format_mac);
            self.cfg.remember(SavedHost {
                addr: r.addr.clone(),
                port: r.port,
                name,
                password: if r.remember { r.password.clone() } else { String::new() },
                display_id: end.display_id,
                last_used: unix_now(),
                os: end.host_os,
                mac,
                broadcast: None,
            });
            self.display_id = end.display_id;
            *self.scanner.saved.lock().unwrap() = self.cfg.hosts.iter().map(|h| (h.addr.clone(), h.port)).collect();
        }
        self.cfg.save();
        self.last_failed_target = end.error.as_ref().map(|_| (r.addr.clone(), r.port));
        self.message = Some(match end.error {
            Some(e) => Message { error: true, text: e },
            None => Message { error: false, text: "会话已结束".into() },
        });
        self.session_epoch += 1;
        self.scanner.paused.store(false, Relaxed);
        self.scanner.kick.store(true, Relaxed);
    }

    // ---- this computer as a host ----

    pub fn host_supported(&self) -> bool {
        self.platform.host.is_some()
    }

    pub fn p2p_status(&self) -> P2pStatus {
        self.host().map_or_else(P2pStatus::default, |h| h.p2p_status())
    }

    pub fn update_p2p(&mut self, edit: impl FnOnce(&mut uulan_core::config::HostConfig), reset: bool, cx: &mut Context<Self>) {
        let Some(h) = self.host() else { return };
        let mut cfg = self.cfg.host.clone();
        edit(&mut cfg);
        let result = if reset { h.reset_p2p_key(&mut cfg) } else { h.set_p2p_config(&mut cfg) };
        match result {
            Ok(()) => { self.cfg.host = cfg; self.cfg.save(); self.host_error = None; }
            Err(error) => self.host_error = Some(error),
        }
        cx.notify();
    }

    fn host(&self) -> Option<Arc<dyn HostBackend>> {
        self.platform.host.clone()
    }

    /// Reads 开机启动 again (it can be changed in Task Manager or System Settings too).
    pub fn refresh_autostart(&mut self) {
        if !self.autostart_busy {
            self.autostart = self.host().and_then(|h| h.autostart());
        }
    }

    /// 开机启动 switched in 设置: may wait for a UAC prompt or System Settings.
    pub fn set_autostart(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(h) = self.host() else { return };
        self.autostart_busy = true;
        self.autostart_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let r = cx
                .background_executor()
                .spawn(async move {
                    let r = h.set_autostart(on);
                    (r, h.autostart())
                })
                .await;
            let _ = this.update(cx, |s, cx| {
                s.autostart_busy = false;
                s.autostart = r.1;
                s.autostart_error = r.0.err();
                cx.notify();
            });
        })
        .detach();
    }

    /// 允许被控 is on but a system permission it needs (macOS: Screen Recording, Accessibility)
    /// is missing: other devices can connect but see nothing, or can't type and click. The app
    /// then opens its window on 本机, which asks for them (also when started in the menu bar).
    pub fn permission_needed(&self) -> bool {
        self.cfg.host.enabled && self.host().is_some_and(|h| h.permissions().iter().any(|p| p.required && !p.granted))
    }

    /// 允许被控 is on but the host lacks something that breaks everyday use (Permission::warning).
    pub fn host_warning(&self) -> Option<PermissionWarning> {
        self.perm_warning.filter(|_| self.host_on)
    }

    /// Reads the permissions' warning again (the UI preview, after changing its fake host).
    pub fn refresh_permissions(&mut self) {
        self.perm_warning = self.host().and_then(|h| perm_warning(&h.permissions()));
    }

    /// Redraws when a permission is granted or taken away (System Settings, the Windows service
    /// installed or stopped), so 本机, the sidebar and the status bar update without reopening.
    fn watch_permissions(&mut self, cx: &mut Context<Self>) {
        let Some(h) = self.host() else { return };
        let perms = h.permissions();
        let snapshot = move |p: &[Permission]| (p.iter().map(|p| p.granted).collect::<Vec<_>>(), perm_warning(p));
        let mut last_p2p = h.p2p_status();
        let mut last = snapshot(&perms);
        self.perm_warning = last.1;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let now = snapshot(&h.permissions());
                let status = h.p2p_status();
                if now != last || status != last_p2p {
                    last_p2p = status;
                    last = now;
                    let warning = last.1;
                    if this
                        .update(cx, |s, cx| {
                            s.perm_warning = warning;
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn host_start(&mut self, cx: &mut Context<Self>) {
        let Some(h) = self.host() else { return };
        if self.cfg.host.password.is_empty() {
            self.cfg.host.password = new_password();
        }
        let tx = self.tx.clone();
        match h.start(
            self.cfg.host.port,
            &self.cfg.host.password,
            Box::new(move |s| {
                let _ = tx.unbounded_send(Msg::HostStatus(s));
            }),
        ) {
            Ok(()) => {
                self.host_on = true;
                self.host_error = None;
            }
            Err(e) => {
                self.host_on = false;
                self.host_error = Some(format!("{e:#}"));
            }
        }
        cx.notify();
    }

    pub fn set_host_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        if on == self.host_on {
            return;
        }
        if on {
            self.host_start(cx);
            self.cfg.host.enabled = self.host_on;
            // Turned on from the menu bar while a permission is missing: show what to allow.
            if self.permission_needed() {
                self.page = Page::Host;
                let state = cx.entity();
                cx.defer(move |cx| crate::view::open_main_window(&state, cx));
            }
        } else {
            if let Some(h) = self.host() {
                h.stop();
            }
            self.host_on = false;
            self.host_peer = None;
            self.host_error = None;
            self.cfg.host.enabled = false;
        }
        self.cfg.save();
        cx.notify();
    }

    pub fn host_new_password(&mut self, cx: &mut Context<Self>) {
        self.host_set_password(&new_password(), cx);
    }

    /// A password the person chose (checked with `config::check_password`). The Windows system
    /// host takes it from the saved config.
    pub fn host_set_password(&mut self, pw: &str, cx: &mut Context<Self>) {
        self.cfg.host.password = pw.to_string();
        if let Some(h) = self.host() {
            h.set_password(pw);
        }
        self.cfg.save();
        cx.notify();
    }

    pub fn host_disconnect(&mut self) {
        if let Some(h) = self.host() {
            h.disconnect();
        }
    }

    /// This computer's addresses with their link kind.
    pub fn local_addresses(&self) -> Vec<(String, &'static str)> {
        discovery::local_links()
            .into_iter()
            .map(|(ip, kind)| (ip.to_string(), if kind == 1 { "有线" } else if kind == 2 { "Wi-Fi" } else { "" }))
            .collect()
    }

    pub fn host_info_text(&self) -> String {
        let addrs: Vec<String> = self.local_addresses().into_iter().map(|(a, _)| a).collect();
        let port = self.cfg.host.port;
        let addr = match addrs.first() {
            Some(a) if port == DEFAULT_PORT => a.clone(),
            Some(a) => format!("{a}:{port}"),
            None => "（无网络）".into(),
        };
        format!("uulan {}  地址 {}  密码 {}", self.platform.device_name, addr, self.cfg.host.password)
    }
}

#[cfg(test)]
mod tests {
    use super::LoopCheck;

    #[test]
    fn refuses_local_and_controlling_endpoint_ids() {
        let id = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
        let target = format!("p2p:{id}");
        let mut check = LoopCheck { p2p: Default::default(), peer: None, peer_name: None, same_name: false };
        assert!(check.refuse(&target, 47800).is_none());
        check.p2p.endpoint_id = Some(id.into());
        assert!(check.refuse(&target, 47800).unwrap().contains("本机"));
        check.p2p.remote_id = check.p2p.endpoint_id.take();
        assert!(check.refuse(&target, 47800).unwrap().contains("正在控制"));
    }

    #[test]
    fn refuses_connections_that_loop_back() {
        let none = LoopCheck { p2p: Default::default(), peer: None, peer_name: None, same_name: false };
        assert!(none.refuse("127.0.0.1", 47800).unwrap().contains("自己的地址"));
        assert!(none.refuse("localhost", 47800).is_some());
        assert!(none.refuse("203.0.113.9", 47800).is_none());
        let controlled = LoopCheck { p2p: Default::default(), peer: Some("203.0.113.9".parse().unwrap()), peer_name: Some("MacMini".into()), same_name: false };
        assert!(controlled.refuse("203.0.113.9", 47800).unwrap().contains("「MacMini」正在控制这台电脑"));
        assert!(controlled.refuse("203.0.113.10", 47800).is_none());
        // The same computer on another of its addresses, known by name.
        let by_name = LoopCheck { same_name: true, ..controlled };
        assert!(by_name.refuse("203.0.113.10", 47800).is_some());
    }
}
