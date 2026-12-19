//! The Windows host behind the shared UI's "允许被控" switch.
//!
//! With the uulan service running (host/service.rs) the app hosts nothing itself: the system
//! host takes port / password / on-off from the config.json the UI saves, and reports the
//! current viewer in service-status.json, which this polls.

use crate::host::{self, service, HostOptions, Server};
use std::path::PathBuf;
use uulan_core::config::{Config, HostConfig};
use uulan_core::target::P2pStatus;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

type StatusFn = Box<dyn Fn(Option<String>) + Send + Sync>;

#[derive(Default)]
pub struct WinHost {
    /// Started on first use and kept (sockets stay bound); switching off only gates it.
    server: Mutex<Option<Arc<Server>>>,
    system_p2p: Arc<Mutex<P2pStatus>>,
    device_id: OnceLock<Mutex<Option<String>>>,
    /// Service mode: where the status poller reports (set once it runs).
    service_status: Arc<Mutex<Option<StatusFn>>>,
}

fn app_dir() -> Option<PathBuf> {
    uulan_core::config::data_dir()
}

impl WinHost {
    /// The service hosts (and this app hasn't opened its own host before it was installed).
    fn service_mode(&self) -> bool {
        self.server.lock().unwrap().is_none() && service::running()
    }

    fn device_id(&self) -> &Mutex<Option<String>> {
        self.device_id.get_or_init(|| Mutex::new(uulan_p2p::endpoint_id(&Config::load().host.p2p_secret_key).ok()))
    }

    fn watch_service(&self, on_status: StatusFn) {
        let first = self.service_status.lock().unwrap().replace(on_status).is_none();
        if !first {
            return;
        }
        let cb = self.service_status.clone();
        let system_p2p = self.system_p2p.clone();
        let _ = std::thread::Builder::new().name("service-status".into()).spawn(move || {
            let mut last: Option<Option<String>> = None;
            loop {
                let (now, p2p) = app_dir().and_then(|d| service::read_status(&d)).unwrap_or_default();
                *system_p2p.lock().unwrap() = p2p;
                if last.as_ref() != Some(&now) {
                    if let Some(f) = cb.lock().unwrap().as_ref() {
                        f(now.clone());
                    }
                    last = Some(now);
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
}

impl uulan_ui::HostBackend for WinHost {
    fn start(&self, port: u16, password: &str, on_status: StatusFn) -> anyhow::Result<()> {
        if self.service_mode() {
            // The UI saves enabled / password right after this; the system host picks them up.
            self.watch_service(on_status);
            return Ok(());
        }
        let mut g = self.server.lock().unwrap();
        let server = match g.as_ref() {
            Some(s) => s.clone(),
            None => {
                let s = host::start(HostOptions { port, password: password.to_string(), ..Default::default() })?;
                *g = Some(s.clone());
                s
            }
        };
        server.set_password(password);
        let mut config = Config::load().host;
        config.password = password.to_owned();
        if server.configure_p2p(&config, true).is_err() {
            host::log("P2P endpoint startup failed; check the device key and relay configuration");
        }
        server.set_on_status(on_status);
        server.set_enabled(true);
        Ok(())
    }

    fn stop(&self) {
        if let Some(s) = self.server.lock().unwrap().as_ref() {
            s.stop_p2p();
            s.set_enabled(false);
        }
    }

    fn disconnect(&self) {
        if let Some(s) = self.server.lock().unwrap().as_ref() {
            return s.disconnect();
        }
        if let Some(d) = app_dir() {
            service::request_disconnect(&d);
        }
    }

    fn set_password(&self, password: &str) {
        if let Some(s) = self.server.lock().unwrap().as_ref() {
            s.set_password(password);
        }
    }

    fn p2p_status(&self) -> P2pStatus {
        let mut status = match self.server.lock().unwrap().as_ref() {
            Some(s) => s.p2p_status(),
            None => self.system_p2p.lock().unwrap().clone(),
        };
        if status.endpoint_id.is_none() {
            status.endpoint_id = self.device_id().lock().unwrap().clone();
        }
        status
    }

    fn set_p2p_config(&self, cfg: &mut HostConfig) -> Result<(), String> {
        if cfg.p2p_enabled && cfg.p2p_secret_key.is_empty() {
            cfg.p2p_secret_key = uulan_p2p::generate_secret_key();
        }
        if let Some(s) = self.server.lock().unwrap().as_ref() {
            if s.configure_p2p(cfg, cfg.enabled).is_err() {
                // The UI only saves accepted edits. Restore its previous endpoint.
                let previous = Config::load().host;
                let _ = s.configure_p2p(&previous, previous.enabled);
                return Err("无法启动 P2P，请检查设备密钥与中继地址".to_owned());
            }
        }
        *self.device_id().lock().unwrap() = uulan_p2p::endpoint_id(&cfg.p2p_secret_key).ok();
        Ok(())
    }

    fn reset_p2p_key(&self, cfg: &mut HostConfig) -> Result<(), String> {
        cfg.p2p_secret_key = uulan_p2p::generate_secret_key();
        self.set_p2p_config(cfg)
    }

    fn permissions(&self) -> Vec<uulan_ui::Permission> {
        let state = service::state();
        let running = state == Some(windows::Win32::System::Services::SERVICE_RUNNING);
        let current = running && service::up_to_date();
        // This app hosts (no service running): as administrator it can at least reach elevated
        // windows; otherwise Windows drops the viewer's input to them (host/input.rs).
        let elevated = host::self_elevated();
        let hint = match (state, running) {
            (None, _) if elevated => {
                "未安装：uulan 以管理员身份运行，能操作管理员窗口；但锁屏、登录界面和 UAC 授权弹窗出现时，对方看不到也操作不了"
            }
            (None, _) => "未安装：管理员窗口在前台时对方操作不了；锁屏、登录界面和 UAC 授权弹窗出现时，对方看不到也操作不了",
            (Some(_), false) => "服务已安装但没有运行",
            (Some(_), true) if !current => "服务还是旧版本，点「更新服务」更新",
            _ => "",
        };
        let warning = (!running && !elevated).then_some(uulan_ui::PermissionWarning {
            short: "没装系统服务：管理员窗口会挡住远程操作",
            detail: "uulan 现在以普通权限运行。这台电脑上以管理员身份运行的窗口（任务管理器、安装程序、\
                     UU 远程等远程软件的窗口）在前台时，Windows 会挡住对方的鼠标和键盘，看起来就像鼠标失灵了；\
                     锁屏、登录界面和 UAC 授权弹窗出现时，对方也看不到。点下面的按钮装上系统服务就好，\
                     或者退出 uulan 后右键它选「以管理员身份运行」。",
        });
        vec![uulan_ui::Permission {
            name: "锁屏和 UAC 弹窗（系统服务）",
            granted: current,
            required: false,
            hint,
            action: if state.is_some() { "更新服务" } else { "安装服务" },
            done: "已安装",
            warning,
        }]
    }

    fn autostart(&self) -> Option<bool> {
        Some(crate::autostart::enabled())
    }

    fn set_autostart(&self, on: bool) -> Result<(), String> {
        crate::autostart::set(on)
    }

    /// Installs the service (UAC prompt), then starts the app again: the system host needs the
    /// port this app is listening on.
    fn open_permission_settings(&self, _index: usize) {
        let _ = std::thread::Builder::new().name("install-service".into()).spawn(|| {
            if service::install_elevated() {
                crate::win::instance::release();
                if let Ok(me) = std::env::current_exe() {
                    let _ = std::process::Command::new(me).spawn();
                }
                std::process::exit(0);
            }
        });
    }
}
