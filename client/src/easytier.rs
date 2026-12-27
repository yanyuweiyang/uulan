//! Optional external EasyTier mesh VPN plugin manager (Windows).
//!
//! Never bundles or downloads EasyTier binaries: users supply `easytier-core.exe` (and
//! optionally `easytier-cli.exe`) in `%APPDATA%\uulan\plugins\easytier\`, next to `uulan.exe`,
//! on `PATH`, or via a custom path in Settings.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::Ipv4Addr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uulan_core::config::{easytier_plugin_dir, EasyTierConfig};
use uulan_ui::{EasyTierBackend, EasyTierPeer, EasyTierState, EasyTierStatus};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RPC_PORT: u16 = 15889;
const CORE_EXE: &str = "easytier-core.exe";
const CLI_EXE: &str = "easytier-cli.exe";
const MAX_LOG_LINES: usize = 24;
const CLI_TIMEOUT: Duration = Duration::from_millis(1500);

fn exe_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Locates `easytier-core.exe` across explicit path, plugin dir, exe dir, and `PATH`.
pub fn find_binary(custom_path: &str) -> Option<PathBuf> {
    let trimmed = custom_path.trim();
    if !trimmed.is_empty() {
        let p = PathBuf::from(trimmed);
        return p.is_file().then_some(p);
    }
    if let Some(dir) = easytier_plugin_dir() {
        let p = dir.join(CORE_EXE);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let p = parent.join("plugins").join("easytier").join(CORE_EXE);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    exe_in_path(CORE_EXE)
}

/// Locates `easytier-cli.exe` next to `core_path` or on `PATH`.
pub fn find_cli(core_path: &Path) -> Option<PathBuf> {
    let sibling = core_path.with_file_name(CLI_EXE);
    if sibling.is_file() {
        return Some(sibling);
    }
    exe_in_path(CLI_EXE)
}

fn has_control(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

fn validate_ipv4_or_cidr(raw: &str) -> bool {
    let (ip_part, prefix_part) = match raw.split_once('/') {
        Some((ip, p)) => (ip, Some(p)),
        None => (raw, None),
    };
    if ip_part.parse::<Ipv4Addr>().is_err() {
        return false;
    }
    match prefix_part {
        Some(p) => p.parse::<u8>().is_ok_and(|n| (1..=32).contains(&n)),
        None => true,
    }
}

fn valid_peer_url(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let ok_scheme = ["tcp://", "udp://", "wg://", "ws://", "wss://"]
        .iter()
        .any(|s| raw.starts_with(s) && raw.len() > s.len());
    ok_scheme
}

/// Validates EasyTier settings and constructs `easytier-core` CLI arguments.
pub fn build_args(cfg: &EasyTierConfig, hostname: &str, rpc_port: u16) -> Result<Vec<String>, String> {
    let net_name = cfg.network_name.trim();
    if net_name.is_empty() {
        return Err("请填写 EasyTier 网络名称（network_name）".into());
    }
    if has_control(net_name) {
        return Err("EasyTier 网络名称不能包含控制字符".into());
    }
    if has_control(&cfg.network_secret) {
        return Err("EasyTier 网络密钥不能包含控制字符".into());
    }
    let ipv4 = cfg.ipv4.trim();
    if !ipv4.is_empty() && !validate_ipv4_or_cidr(ipv4) {
        return Err(format!("无效的 EasyTier 静态 IPv4 地址：{ipv4}"));
    }
    for p in &cfg.peers {
        let p = p.trim();
        if !p.is_empty() && !valid_peer_url(p) {
            return Err(format!("无效的 EasyTier 节点地址（需以 tcp://、udp://、wg://、ws:// 或 wss:// 开头）：{p}"));
        }
    }
    for pf in &cfg.port_forwards {
        let pf = pf.trim();
        if !pf.is_empty() && pf.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!("无效的端口转发规则：{pf}"));
        }
    }

    let safe_host = if hostname.trim().is_empty() || has_control(hostname) {
        "uulan-node"
    } else {
        hostname.trim()
    };

    let mut args = vec![
        "--network-name".into(),
        net_name.into(),
    ];
    if !cfg.network_secret.is_empty() {
        args.push("--network-secret".into());
        args.push(cfg.network_secret.clone());
    }
    args.push("--hostname".into());
    args.push(safe_host.into());
    args.push("--rpc-portal".into());
    args.push(format!("127.0.0.1:{rpc_port}"));
    if ipv4.is_empty() {
        args.push("--dhcp".into());
    } else {
        args.push("-i".into());
        args.push(ipv4.into());
    }
    if cfg.no_tun {
        args.push("--no-tun".into());
    }
    for p in &cfg.peers {
        let p = p.trim();
        if !p.is_empty() {
            args.push("-p".into());
            args.push(p.into());
        }
    }
    for pf in &cfg.port_forwards {
        let pf = pf.trim();
        if !pf.is_empty() {
            args.push("--port-forward".into());
            args.push(pf.into());
        }
    }
    Ok(args)
}

fn strip_cidr(raw: &str) -> String {
    let s = raw.trim();
    s.split('/').next().unwrap_or(s).trim().to_string()
}

fn extract_ipv4_value(v: &serde_json::Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let ip = strip_cidr(s);
        if ip.parse::<Ipv4Addr>().is_ok() {
            return Some(ip);
        }
    }
    if let Some(obj) = v.as_object() {
        if let Some(addr) = obj.get("address").and_then(extract_ipv4_value) {
            return Some(addr);
        }
        if let Some(addr) = obj.get("addr").and_then(serde_json::Value::as_u64) {
            let ip = Ipv4Addr::from(addr as u32);
            return Some(ip.to_string());
        }
    }
    None
}

fn parse_latency_ms(v: &serde_json::Value) -> Option<u64> {
    if let Some(n) = v.as_f64() {
        return (n >= 0.0).then_some(n.round() as u64);
    }
    if let Some(s) = v.as_str() {
        let cleaned = s.trim().trim_end_matches("ms").trim();
        if let Ok(n) = cleaned.parse::<f64>() {
            return (n >= 0.0).then_some(n.round() as u64);
        }
    }
    None
}

/// Extracts the local virtual IPv4 from `easytier-cli -o json node` output.
pub fn parse_cli_node_json(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    for candidate in [
        v.get("virtual_ipv4"),
        v.get("ipv4"),
        v.get("node_info").and_then(|n| n.get("virtual_ipv4")),
        v.get("node_info").and_then(|n| n.get("ipv4")),
    ] {
        if let Some(ip) = candidate.and_then(extract_ipv4_value) {
            return Some(ip);
        }
    }
    None
}

/// Extracts `(local_ipv4, remote_peers)` from `easytier-cli -o json peer` output.
pub fn parse_cli_peers_json(raw: &str) -> (Option<String>, Vec<EasyTierPeer>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
        return (None, Vec::new());
    };
    let arr = match v {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(ref o) => o
            .get("peers")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => return (None, Vec::new()),
    };
    let mut local_ip = None;
    let mut peers = Vec::new();
    for item in &arr {
        let Some(obj) = item.as_object() else { continue };
        let hostname = obj
            .get("hostname")
            .or_else(|| obj.get("host_name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let ipv4 = obj
            .get("ipv4")
            .or_else(|| obj.get("virtual_ipv4"))
            .and_then(extract_ipv4_value)
            .unwrap_or_default();
        let cost = obj
            .get("cost")
            .or_else(|| obj.get("route_cost"))
            .map(|c| match c {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let nat_type = obj
            .get("nat")
            .or_else(|| obj.get("nat_type"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let latency_ms = obj
            .get("lat_ms")
            .or_else(|| obj.get("latency_ms"))
            .or_else(|| obj.get("latency"))
            .and_then(parse_latency_ms);
        if cost.eq_ignore_ascii_case("Local") {
            if !ipv4.is_empty() {
                local_ip = Some(ipv4);
            }
            continue;
        }
        if !ipv4.is_empty() || !hostname.is_empty() {
            peers.push(EasyTierPeer { hostname, ipv4, latency_ms, cost, nat_type });
        }
    }
    (local_ip, peers)
}

fn push_log(logs: &Arc<Mutex<VecDeque<String>>>, line: &str, secret: &str) {
    let sanitized = if !secret.is_empty() {
        line.replace(secret, "***")
    } else {
        line.to_string()
    };
    let mut g = logs.lock().unwrap();
    if g.len() >= MAX_LOG_LINES {
        g.pop_front();
    }
    g.push_back(sanitized);
}

fn spawn_pipe_reader(stream: impl Read + Send + 'static, logs: Arc<Mutex<VecDeque<String>>>, secret: String) {
    let _ = std::thread::Builder::new().name("easytier-log".into()).spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                push_log(&logs, trimmed, &secret);
            }
        }
    });
}

fn run_cli_with_timeout(cli_path: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(cli_path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        buf
    });
    let start = Instant::now();
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break false,
        }
    };
    let out = reader.join().ok()?;
    ok.then_some(out)
}

struct Inner {
    child: Option<Child>,
    binary_path: Option<PathBuf>,
    cli_path: Option<PathBuf>,
    last_error: Option<String>,
    logs: Arc<Mutex<VecDeque<String>>>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            child: None,
            binary_path: None,
            cli_path: None,
            last_error: None,
            logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES))),
        }
    }
}

pub struct WinEasyTier {
    inner: Mutex<Inner>,
}

impl Default for WinEasyTier {
    fn default() -> Self {
        Self { inner: Mutex::new(Inner::default()) }
    }
}

impl WinEasyTier {
    fn stop_locked(inner: &mut Inner) {
        if let Some(mut child) = inner.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn build_status(&self, custom_binary_hint: &str) -> EasyTierStatus {
        let (running, binary_path, cli_path, last_log, error) = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(child) = inner.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        inner.child = None;
                        inner.last_error = Some(format!("easytier-core 已退出（{st}）"));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        inner.child = None;
                        inner.last_error = Some(format!("查询进程状态失败：{e}"));
                    }
                }
            }
            let bin = inner
                .binary_path
                .clone()
                .or_else(|| find_binary(custom_binary_hint));
            let cli = inner
                .cli_path
                .clone()
                .or_else(|| bin.as_deref().and_then(find_cli));
            let last_log = inner.logs.lock().unwrap().back().cloned();
            (
                inner.child.is_some(),
                bin,
                cli,
                last_log,
                inner.last_error.clone(),
            )
        };

        let mut local_ipv4 = None;
        let mut peers = Vec::new();
        if running {
            if let Some(cli) = cli_path.as_deref() {
                let rpc = format!("127.0.0.1:{RPC_PORT}");
                if let Some(out) = run_cli_with_timeout(cli, &["--rpc-portal", &rpc, "-o", "json", "node"], CLI_TIMEOUT) {
                    local_ipv4 = parse_cli_node_json(&out);
                }
                if let Some(out) = run_cli_with_timeout(cli, &["--rpc-portal", &rpc, "-o", "json", "peer"], CLI_TIMEOUT) {
                    let (peer_local, list) = parse_cli_peers_json(&out);
                    if local_ipv4.is_none() {
                        local_ipv4 = peer_local;
                    }
                    peers = list;
                }
            }
        }
        if local_ipv4.is_none() {
            local_ipv4 = uulan_p2p::easytier_ipv4().map(|ip| ip.to_string());
        }

        let state = if running {
            EasyTierState::Running
        } else if error.is_some() {
            EasyTierState::Error
        } else if binary_path.is_none() {
            EasyTierState::NotInstalled
        } else {
            EasyTierState::Stopped
        };

        EasyTierStatus {
            state,
            binary_path: binary_path.map(|p| p.display().to_string()),
            local_ipv4,
            peers,
            last_log,
            error,
        }
    }
}

impl EasyTierBackend for WinEasyTier {
    fn status(&self) -> EasyTierStatus {
        let cfg = uulan_core::config::Config::load().easytier;
        self.build_status(&cfg.binary_path)
    }

    fn apply(&self, cfg: &EasyTierConfig) -> Result<EasyTierStatus, String> {
        {
            let mut inner = self.inner.lock().unwrap();
            Self::stop_locked(&mut inner);
            inner.last_error = None;
            inner.logs.lock().unwrap().clear();
            inner.binary_path = find_binary(&cfg.binary_path);
            inner.cli_path = inner.binary_path.as_deref().and_then(find_cli);
        }

        if !cfg.enabled {
            return Ok(self.build_status(&cfg.binary_path));
        }

        let Some(bin) = find_binary(&cfg.binary_path) else {
            let hint = easytier_plugin_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|| r"%APPDATA%\uulan\plugins\easytier".into());
            let msg = format!("未找到 easytier-core.exe。请将其放入 {hint}、加入 PATH，或在上方填写完整路径。");
            self.inner.lock().unwrap().last_error = Some(msg.clone());
            return Err(msg);
        };

        let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "uulan-win".into());
        let args = build_args(cfg, &hostname, RPC_PORT)?;
        let cli = find_cli(&bin);
        let logs = {
            let inner = self.inner.lock().unwrap();
            inner.logs.clone()
        };

        let mut child = Command::new(&bin)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| {
                let msg = format!("启动 easytier-core 失败：{e}");
                self.inner.lock().unwrap().last_error = Some(msg.clone());
                msg
            })?;

        if let Some(stdout) = child.stdout.take() {
            spawn_pipe_reader(stdout, logs.clone(), cfg.network_secret.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_pipe_reader(stderr, logs.clone(), cfg.network_secret.clone());
        }

        std::thread::sleep(Duration::from_millis(250));
        if let Ok(Some(exit)) = child.try_wait() {
            let tail = logs.lock().unwrap().back().cloned().unwrap_or_default();
            let elev_hint = if !cfg.no_tun && !crate::host::self_elevated() {
                "（未以管理员身份运行，若无管理员权限请开启「无 TUN 模式」）"
            } else {
                ""
            };
            let msg = format!(
                "easytier-core 启动后立即退出（{exit}）{elev_hint}{}",
                if tail.is_empty() { String::new() } else { format!("：{tail}") }
            );
            self.inner.lock().unwrap().last_error = Some(msg.clone());
            return Err(msg);
        }

        {
            let mut inner = self.inner.lock().unwrap();
            inner.binary_path = Some(bin);
            inner.cli_path = cli;
            inner.child = Some(child);
        }
        Ok(self.build_status(&cfg.binary_path))
    }

    fn stop(&self) {
        let mut inner = self.inner.lock().unwrap();
        Self::stop_locked(&mut inner);
    }
}

impl Drop for WinEasyTier {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            Self::stop_locked(&mut inner);
        }
    }
}

/// Read-only status summary for `--easytier-status` and `--doctor`.
pub fn cli_status() -> String {
    let cfg = uulan_core::config::Config::load().easytier;
    let bin = find_binary(&cfg.binary_path);
    let cli = bin.as_deref().and_then(find_cli);
    let adapter_ip = uulan_p2p::easytier_ipv4();
    let plugin_dir = easytier_plugin_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| r"%APPDATA%\uulan\plugins\easytier".into());
    let mut lines = Vec::new();
    match bin {
        Some(p) => lines.push(format!("EasyTier 核心：已找到（{}）", p.display())),
        None => lines.push(format!("EasyTier 核心：未安装（可放置到 {plugin_dir} 或加入 PATH）")),
    }
    if let Some(p) = cli {
        lines.push(format!("EasyTier CLI：已找到（{}）", p.display()));
    } else {
        lines.push("EasyTier CLI：未找到（可选，用于查询虚拟 IP 与节点列表）".into());
    }
    lines.push(format!(
        "插件配置：enabled={}  no_tun={}  network_name={}  peers={} 条",
        cfg.enabled,
        cfg.no_tun,
        if cfg.network_name.is_empty() { "(未设置)" } else { &cfg.network_name },
        cfg.peers.len()
    ));
    if let Some(ip) = adapter_ip {
        lines.push(format!("检测到的 EasyTier 虚拟网卡 IPv4：{ip}"));
    } else {
        lines.push("检测到的 EasyTier 虚拟网卡 IPv4：无".into());
    }
    lines.join("\n")
}

/// One-line summary appended to `--doctor` output.
pub fn doctor_note() -> String {
    let cfg = uulan_core::config::Config::load().easytier;
    let bin = find_binary(&cfg.binary_path);
    let ip = uulan_p2p::easytier_ipv4();
    match (bin, ip) {
        (Some(_), Some(ip)) => format!("已安装，检测到活动虚拟网卡 {ip}"),
        (Some(_), None) if cfg.enabled => "已安装并启用配置，当前未检测到活动虚拟网卡".into(),
        (Some(_), None) => "已安装（未启用）".into(),
        (None, Some(ip)) => format!("检测到外部 EasyTier 虚拟网卡 {ip}"),
        (None, None) => "未安装（可选插件，用于严苛 NAT 破局）".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_args_validates_dhcp_and_static_modes() {
        let mut cfg = EasyTierConfig {
            enabled: true,
            network_name: "uulan-mesh".into(),
            network_secret: "s3cr3t".into(),
            peers: vec!["tcp://public.easytier.top:11010".into()],
            no_tun: true,
            port_forwards: vec!["udp://127.0.0.1:47801/10.126.126.2:47801".into()],
            ..Default::default()
        };
        let args = build_args(&cfg, "pc-1", 15889).expect("dhcp args");
        assert!(args.windows(2).any(|w| w == ["--network-name", "uulan-mesh"]));
        assert!(args.windows(2).any(|w| w == ["--network-secret", "s3cr3t"]));
        assert!(args.contains(&"--dhcp".to_string()));
        assert!(args.contains(&"--no-tun".to_string()));
        assert!(args.windows(2).any(|w| w == ["-p", "tcp://public.easytier.top:11010"]));
        assert!(args.windows(2).any(|w| w == ["--port-forward", "udp://127.0.0.1:47801/10.126.126.2:47801"]));

        cfg.ipv4 = "10.126.126.5/24".into();
        let static_args = build_args(&cfg, "pc-1", 15889).expect("static args");
        assert!(!static_args.contains(&"--dhcp".to_string()));
        assert!(static_args.windows(2).any(|w| w == ["-i", "10.126.126.5/24"]));
    }

    #[test]
    fn build_args_rejects_invalid_inputs() {
        let base = EasyTierConfig { network_name: "ok".into(), ..Default::default() };
        assert!(build_args(&EasyTierConfig::default(), "pc", 15889).is_err());
        assert!(build_args(&EasyTierConfig { network_name: "bad\nname".into(), ..base.clone() }, "pc", 15889).is_err());
        assert!(build_args(&EasyTierConfig { ipv4: "999.0.0.1".into(), ..base.clone() }, "pc", 15889).is_err());
        assert!(build_args(&EasyTierConfig { peers: vec!["http://bad.example".into()], ..base.clone() }, "pc", 15889).is_err());
        assert!(build_args(&EasyTierConfig { port_forwards: vec!["udp://bad space".into()], ..base }, "pc", 15889).is_err());
    }

    #[test]
    fn parse_cli_json_extracts_local_ip_and_peers() {
        let node = r#"{"virtual_ipv4":{"address":"10.126.126.10/24"}}"#;
        assert_eq!(parse_cli_node_json(node).as_deref(), Some("10.126.126.10"));

        let peers = r#"[
            {"hostname":"self","ipv4":"10.126.126.10/24","cost":"Local","nat":"NoPAT"},
            {"hostname":"office-pc","ipv4":"10.126.126.20/24","lat_ms":24.6,"cost":"p2p","nat":"FullCone"}
        ]"#;
        let (local, list) = parse_cli_peers_json(peers);
        assert_eq!(local.as_deref(), Some("10.126.126.10"));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].hostname, "office-pc");
        assert_eq!(list[0].ipv4, "10.126.126.20");
        assert_eq!(list[0].latency_ms, Some(25));
        assert_eq!(list[0].cost, "p2p");
    }
}
