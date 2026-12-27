//! Read-only P2P network diagnostics built on `iroh`'s `net_report`.
//!
//! Spins up a temporary `iroh::Endpoint` with the user's configured relays (plus N0 defaults
//! when no custom relay is set), waits for the initial `NetReport`, checks local adapters/DNS
//! for Fake-IP (`198.18.0.0/15`) and proxy TUN interference, and produces a human-readable
//! Chinese summary for both the UI (`关于 → 网络诊断`) and `--doctor`.

use crate::{adapter_scan, bind_with_fallback, is_fake_ip_v4, is_proxy_tun_adapter};
use anyhow::Result;
use iroh::{unstable_net_report::Probe, Watcher};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::ToSocketAddrs,
    time::Duration,
};

const REPORT_TIMEOUT: Duration = Duration::from_secs(7);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayProbeResult {
    pub url: String,
    pub https_ms: Option<u64>,
    pub qad_v4_ms: Option<u64>,
    pub qad_v6_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub udp_v4: bool,
    pub udp_v6: bool,
    pub global_v4: Option<String>,
    pub global_v6: Option<String>,
    pub nat_symmetric_v4: Option<bool>,
    pub nat_symmetric_v6: Option<bool>,
    pub captive_portal: Option<bool>,
    pub preferred_relay: Option<String>,
    pub relays: Vec<RelayProbeResult>,
    pub proxy_tun_detected: bool,
    pub fake_ip_detected: bool,
    pub dns_warnings: Vec<String>,
    pub firewall_note: Option<String>,
    pub summary_advice: Vec<String>,
}

impl DoctorReport {
    pub fn build_advice(&mut self) {
        self.summary_advice.clear();
        if !self.udp_v4 && !self.udp_v6 {
            self.summary_advice.push(
                "IPv4 与 IPv6 UDP 探测均失败：当前网络可能屏蔽了 UDP，跨网将回退到中继；可在「设置 → P2P 设置 → 测速并排序」优选就近中继，或启用可选 EasyTier 组网插件。".into(),
            );
        } else {
            if self.nat_symmetric_v4 == Some(true) {
                self.summary_advice.push(
                    "检测到 IPv4 对称型 NAT（映射随目标变化）：纯 IPv4 打洞成功率偏低，建议启用 IPv6、在「设置 → P2P 设置 → 测速并排序」优选就近中继，或启用可选 EasyTier 组网插件。".into(),
                );
            }
            if !self.udp_v4 && self.udp_v6 {
                self.summary_advice.push("IPv4 UDP 不可用，但 IPv6 UDP 正常；双端支持 IPv6 时仍可直接打洞。".into());
            }
        }
        if self.captive_portal == Some(true) {
            self.summary_advice.push("检测到可能处于认证门户（Captive Portal）网络，请先完成网页登录后再重试。".into());
        }
        if self.fake_ip_detected {
            self.summary_advice.push(
                "检测到代理 Fake-IP（198.18.0.0/15）或代理 TUN 接管流量：UULan 已尝试绕开代理 TUN 绑定物理网卡，若仍异常请将 uulan.exe 或中继域名加入直连规则。".into(),
            );
        } else if self.proxy_tun_detected {
            self.summary_advice.push(
                "检测到活动中的代理 TUN 虚拟网卡：若直连/打洞异常，请将 uulan.exe 加入代理分流白名单。".into(),
            );
        }
        if self.relays.is_empty() {
            self.summary_advice.push("未收到任何中继节点的延迟响应：请检查 DNS、TLS 连接或自定义中继 URL。".into());
        }
        if self.summary_advice.is_empty() {
            self.summary_advice.push("网络环境良好：UDP 探测正常且中继可达，具备 P2P 直连条件。".into());
        }
    }

    pub fn format_human(&self) -> String {
        let mut lines = Vec::new();
        let yn = |b: bool| if b { "可用" } else { "不可用" };
        let nat = |v: Option<bool>| match v {
            Some(true) => "对称型（较难直连）",
            Some(false) => "圆锥型（利于打洞）",
            None => "未知",
        };
        lines.push(format!(
            "UDP 探测：IPv4 {}  |  IPv6 {}",
            yn(self.udp_v4),
            yn(self.udp_v6)
        ));
        if let Some(v4) = &self.global_v4 {
            lines.push(format!("公网映射 IPv4：{v4}（NAT：{}）", nat(self.nat_symmetric_v4)));
        } else {
            lines.push(format!("公网映射 IPv4：未获取（NAT：{}）", nat(self.nat_symmetric_v4)));
        }
        if let Some(v6) = &self.global_v6 {
            lines.push(format!("公网映射 IPv6：{v6}（NAT：{}）", nat(self.nat_symmetric_v6)));
        }
        if let Some(cp) = self.captive_portal {
            lines.push(format!("认证门户（Captive Portal）：{}", if cp { "是" } else { "否" }));
        }
        lines.push(format!(
            "代理 TUN：{}  |  Fake-IP (198.18.0.0/15)：{}",
            if self.proxy_tun_detected { "检测到" } else { "未检测到" },
            if self.fake_ip_detected { "检测到" } else { "未检测到" }
        ));
        for w in &self.dns_warnings {
            lines.push(format!("DNS 提示：{w}"));
        }
        if let Some(fw) = &self.firewall_note {
            lines.push(format!("防火墙：{fw}"));
        }
        if let Some(pref) = &self.preferred_relay {
            lines.push(format!("首选路径中继：{pref}"));
        }
        if self.relays.is_empty() {
            lines.push("中继延迟：无响应".into());
        } else {
            lines.push("中继延迟：".into());
            for r in &self.relays {
                let fmt_ms = |v: Option<u64>| v.map_or("-".into(), |m| format!("{m} ms"));
                lines.push(format!(
                    "  {}  HTTPS={}  QAD-v4={}  QAD-v6={}",
                    r.url,
                    fmt_ms(r.https_ms),
                    fmt_ms(r.qad_v4_ms),
                    fmt_ms(r.qad_v6_ms)
                ));
            }
        }
        if !self.summary_advice.is_empty() {
            lines.push("建议：".into());
            for tip in &self.summary_advice {
                lines.push(format!("  - {tip}"));
            }
        }
        lines.join("\n")
    }
}

fn check_relay_dns_for_fake_ip(urls: &[String], include_defaults: bool) -> (bool, Vec<String>) {
    let mut fake = false;
    let mut warnings = Vec::new();
    let mut hosts: Vec<String> = Vec::new();
    for u in urls {
        if let Ok(parsed) = crate::relay::normalize_relay_url(u) {
            if let Some(h) = parsed.host_str() {
                if !hosts.iter().any(|x| x == h) {
                    hosts.push(h.to_string());
                }
            }
        }
    }
    if hosts.is_empty() || include_defaults {
        for def in crate::relay::default_relay_urls() {
            if let Ok(parsed) = crate::relay::normalize_relay_url(&def) {
                if let Some(h) = parsed.host_str() {
                    if !hosts.iter().any(|x| x == h) {
                        hosts.push(h.to_string());
                    }
                }
            }
        }
    }
    for host in hosts {
        let Ok(addrs) = (host.as_str(), 443u16).to_socket_addrs() else { continue };
        for addr in addrs {
            if let std::net::SocketAddr::V4(v4) = addr {
                if is_fake_ip_v4(*v4.ip()) {
                    fake = true;
                    warnings.push(format!("{host} 解析到 Fake-IP {}", v4.ip()));
                    break;
                }
            }
        }
    }
    (fake, warnings)
}

/// Runs a read-only `iroh` network diagnostic probe (up to ~8 seconds).
pub fn run_doctor(relay_urls: &[String]) -> Result<DoctorReport> {
    run_doctor_with_fallback(relay_urls, true)
}

/// Runs a read-only `iroh` network diagnostic probe honoring `include_defaults`.
pub fn run_doctor_with_fallback(relay_urls: &[String], include_defaults: bool) -> Result<DoctorReport> {
    let worker = crate::Worker::new()?;
    let adapters = adapter_scan();
    let proxy_tun_detected = adapters.iter().any(|a| is_proxy_tun_adapter(&a.name, &a.description));
    let mut fake_ip_detected = adapters.iter().any(|a| {
        a.ipv4.iter().any(|(ip, _)| is_fake_ip_v4(*ip))
    });
    let (dns_fake, dns_warnings) = check_relay_dns_for_fake_ip(relay_urls, include_defaults);
    fake_ip_detected |= dns_fake;

    let mut report = DoctorReport {
        proxy_tun_detected,
        fake_ip_detected,
        dns_warnings,
        ..Default::default()
    };

    let net_res = worker.rt().block_on(async {
        let ep = tokio::time::timeout(
            Duration::from_secs(3),
            bind_with_fallback(None, relay_urls, include_defaults),
        )
        .await??;
        let nr = tokio::time::timeout(REPORT_TIMEOUT, ep.net_report().initialized()).await;
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, ep.close()).await;
        Ok::<_, anyhow::Error>(nr.ok())
    })?;

    if let Some(nr) = net_res {
        report.udp_v4 = nr.udp_v4;
        report.udp_v6 = nr.udp_v6;
        report.global_v4 = nr.global_v4.map(|a| a.to_string());
        report.global_v6 = nr.global_v6.map(|a| a.to_string());
        report.nat_symmetric_v4 = nr.mapping_varies_by_dest_ipv4;
        report.nat_symmetric_v6 = nr.mapping_varies_by_dest_ipv6;
        report.captive_portal = nr.captive_portal;
        report.preferred_relay = nr.preferred_relay.map(|u| u.to_string());

        let mut map: BTreeMap<String, RelayProbeResult> = BTreeMap::new();
        for (probe, url, dur) in nr.relay_latency.iter() {
            let key = url.to_string();
            let ms = dur.as_millis().max(1) as u64;
            let entry = map.entry(key.clone()).or_insert_with(|| RelayProbeResult {
                url: key,
                ..Default::default()
            });
            match probe {
                Probe::Https => {
                    entry.https_ms = Some(entry.https_ms.map_or(ms, |old| old.min(ms)));
                }
                Probe::QadIpv4 => {
                    entry.qad_v4_ms = Some(entry.qad_v4_ms.map_or(ms, |old| old.min(ms)));
                }
                Probe::QadIpv6 => {
                    entry.qad_v6_ms = Some(entry.qad_v6_ms.map_or(ms, |old| old.min(ms)));
                }
                _ => {}
            }
        }
        let mut relays: Vec<RelayProbeResult> = map.into_values().collect();
        relays.sort_by_key(|r| {
            r.qad_v4_ms
                .into_iter()
                .chain(r.qad_v6_ms)
                .chain(r.https_ms)
                .min()
                .unwrap_or(u64::MAX)
        });
        report.relays = relays;
    }

    report.build_advice();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_detects_symmetric_nat_and_fake_ip() {
        let mut r = DoctorReport {
            udp_v4: true,
            nat_symmetric_v4: Some(true),
            fake_ip_detected: true,
            proxy_tun_detected: true,
            relays: vec![RelayProbeResult {
                url: "https://example.invalid".into(),
                https_ms: Some(42),
                qad_v4_ms: Some(38),
                qad_v6_ms: None,
            }],
            ..Default::default()
        };
        r.build_advice();
        let text = r.format_human();
        assert!(text.contains("对称型"));
        assert!(text.contains("Fake-IP"));
        assert!(text.contains("38 ms"));
        assert!(text.contains("42 ms"));
    }

    #[test]
    fn advice_flags_blocked_udp_and_no_relay() {
        let mut r = DoctorReport::default();
        r.build_advice();
        let text = r.format_human();
        assert!(text.contains("UDP 探测均失败"));
        assert!(text.contains("未收到任何中继"));
    }
}
