//! Multi-relay normalization, fallback merging, latency probing, and in-process ordering cache.

use crate::bind_with_fallback;
use anyhow::{ensure, Context, Result};
use iroh::{unstable_net_report::Probe, RelayMap, RelayUrl, Watcher};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const CACHE_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayRank {
    pub url: String,
    pub custom: bool,
    pub https_ms: Option<u64>,
    pub qad_v4_ms: Option<u64>,
    pub qad_v6_ms: Option<u64>,
    pub best_ms: Option<u64>,
    pub preferred: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayProbeSummary {
    pub preferred: Option<String>,
    pub ranked: Vec<RelayRank>,
}

impl RelayProbeSummary {
    /// Returns custom relay URLs ordered fastest-first (preserving unreachable ones at the end).
    pub fn fastest_custom_urls(&self) -> Vec<String> {
        self.ranked.iter().filter(|r| r.custom).map(|r| r.url.clone()).collect()
    }

    pub fn format_human(&self) -> String {
        let mut lines = Vec::new();
        if let Some(pref) = &self.preferred {
            lines.push(format!("首选路径中继：{pref}"));
        }
        if self.ranked.is_empty() {
            lines.push("未探测到任何中继节点。".into());
            return lines.join("\n");
        }
        lines.push("中继测速排序（按最低 RTT）：".into());
        for (idx, r) in self.ranked.iter().enumerate() {
            let tag = if r.custom { "自定义" } else { "默认" };
            let star = if r.preferred { " [首选]" } else { "" };
            let fmt = |v: Option<u64>| v.map_or("-".into(), |m| format!("{m} ms"));
            let best = r.best_ms.map_or("不可达".into(), |m| format!("{m} ms"));
            lines.push(format!(
                "  {}. [{}] {}  最优={}  HTTPS={}  QAD-v4={}  QAD-v6={}{}",
                idx + 1,
                tag,
                r.url,
                best,
                fmt(r.https_ms),
                fmt(r.qad_v4_ms),
                fmt(r.qad_v6_ms),
                star
            ));
        }
        lines.join("\n")
    }
}

struct CachedRelayOrder {
    at: Instant,
    include_defaults: bool,
    original_set: HashSet<String>,
    ordered_custom: Vec<String>,
}

static RELAY_CACHE: OnceLock<Mutex<Option<CachedRelayOrder>>> = OnceLock::new();

fn relay_cache() -> &'static Mutex<Option<CachedRelayOrder>> {
    RELAY_CACHE.get_or_init(|| Mutex::new(None))
}

/// Returns the default production N0 relay URLs from `iroh 1.7.0`.
pub fn default_relay_urls() -> Vec<String> {
    [
        iroh::defaults::prod::NA_EAST_RELAY_HOSTNAME,
        iroh::defaults::prod::NA_WEST_RELAY_HOSTNAME,
        iroh::defaults::prod::EU_RELAY_HOSTNAME,
        iroh::defaults::prod::AP_RELAY_HOSTNAME,
    ]
    .into_iter()
    .map(|host| format!("https://{host}"))
    .collect()
}

/// Normalizes a user-provided relay URL, adding `https://` when no scheme is supplied.
pub fn normalize_relay_url(raw: &str) -> Result<RelayUrl> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "relay URL is empty");
    let candidate = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = candidate
        .parse::<RelayUrl>()
        .with_context(|| format!("invalid relay URL: {trimmed}"))?;
    ensure!(url.host_str().is_some(), "relay URL missing host: {trimmed}");
    Ok(url)
}

fn normalize_list(custom_urls: &[String]) -> Result<Vec<RelayUrl>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in custom_urls {
        if raw.trim().is_empty() {
            continue;
        }
        let url = normalize_relay_url(raw)?;
        if seen.insert(url.to_string()) {
            out.push(url);
        }
    }
    Ok(out)
}

/// Builds an `iroh::RelayMap` from normalized custom URLs, optionally appending N0 defaults.
/// Returns `Ok(None)` when `custom_urls` has no non-empty entries so callers use `RelayMode::Default`.
pub fn build_relay_map(custom_urls: &[String], include_defaults: bool) -> Result<Option<RelayMap>> {
    let mut urls = normalize_list(custom_urls)?;
    if urls.is_empty() {
        return Ok(None);
    }
    if include_defaults {
        let mut seen: HashSet<String> = urls.iter().map(|u| u.to_string()).collect();
        for def in default_relay_urls() {
            if let Ok(parsed) = normalize_relay_url(&def) {
                if seen.insert(parsed.to_string()) {
                    urls.push(parsed);
                }
            }
        }
    }
    Ok(Some(RelayMap::from_iter(urls)))
}

/// Reorders `custom_urls` fastest-first when a fresh probe cached results for the exact same set.
pub(crate) fn apply_cached_order(custom_urls: &[String], include_defaults: bool) -> Vec<String> {
    let Ok(norm) = normalize_list(custom_urls) else {
        return custom_urls.to_vec();
    };
    if norm.len() <= 1 {
        return norm.into_iter().map(|u| u.to_string()).collect();
    }
    let set: HashSet<String> = norm.iter().map(|u| u.to_string()).collect();
    if let Some(c) = relay_cache().lock().unwrap().as_ref() {
        if c.at.elapsed() <= CACHE_TTL
            && c.include_defaults == include_defaults
            && c.original_set == set
        {
            return c.ordered_custom.clone();
        }
    }
    norm.into_iter().map(|u| u.to_string()).collect()
}

fn rank_from_report(
    custom_norm: &[String],
    include_defaults: bool,
    preferred: Option<String>,
    latencies: &[(iroh::unstable_net_report::Probe, String, Duration)],
) -> RelayProbeSummary {
    let custom_set: HashSet<String> = custom_norm.iter().cloned().collect();
    let mut map: BTreeMap<String, RelayRank> = BTreeMap::new();
    for url in custom_norm {
        map.entry(url.clone()).or_insert_with(|| RelayRank {
            url: url.clone(),
            custom: true,
            preferred: preferred.as_deref() == Some(url.as_str()),
            ..Default::default()
        });
    }
    if custom_norm.is_empty() || include_defaults {
        for def in default_relay_urls() {
            let key = normalize_relay_url(&def).map(|u| u.to_string()).unwrap_or(def);
            map.entry(key.clone()).or_insert_with(|| RelayRank {
                custom: custom_set.contains(&key),
                preferred: preferred.as_deref() == Some(key.as_str()),
                url: key,
                ..Default::default()
            });
        }
    }
    for (probe, url, dur) in latencies {
        let key = normalize_relay_url(url).map(|u| u.to_string()).unwrap_or_else(|_| url.clone());
        let ms = dur.as_millis().max(1) as u64;
        let entry = map.entry(key.clone()).or_insert_with(|| RelayRank {
            custom: custom_set.contains(&key),
            preferred: preferred.as_deref() == Some(key.as_str()),
            url: key,
            ..Default::default()
        });
        match probe {
            Probe::Https => entry.https_ms = Some(entry.https_ms.map_or(ms, |old| old.min(ms))),
            Probe::QadIpv4 => entry.qad_v4_ms = Some(entry.qad_v4_ms.map_or(ms, |old| old.min(ms))),
            Probe::QadIpv6 => entry.qad_v6_ms = Some(entry.qad_v6_ms.map_or(ms, |old| old.min(ms))),
            _ => {}
        }
    }
    let mut ranked: Vec<RelayRank> = map.into_values().collect();
    for r in &mut ranked {
        r.best_ms = r.qad_v4_ms.into_iter().chain(r.qad_v6_ms).chain(r.https_ms).min();
        if !r.preferred && preferred.as_deref() == Some(r.url.as_str()) {
            r.preferred = true;
        }
    }
    ranked.sort_by_key(|r| (r.best_ms.is_none(), r.best_ms.unwrap_or(u64::MAX), !r.custom, r.url.clone()));
    RelayProbeSummary { preferred, ranked }
}

/// Probes configured custom relays (plus N0 defaults when `include_defaults` or no custom set)
/// and caches the fastest custom ordering for subsequent `iroh` binds.
pub fn probe_relays(custom_urls: &[String], include_defaults: bool) -> Result<RelayProbeSummary> {
    let custom_norm: Vec<String> = normalize_list(custom_urls)?.into_iter().map(|u| u.to_string()).collect();
    let worker = crate::Worker::new()?;
    let net_res = worker.rt().block_on(async {
        let ep = tokio::time::timeout(
            Duration::from_secs(3),
            bind_with_fallback(None, &custom_norm, include_defaults),
        )
        .await??;
        let nr = tokio::time::timeout(PROBE_TIMEOUT, ep.net_report().initialized()).await;
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, ep.close()).await;
        Ok::<_, anyhow::Error>(nr.ok())
    })?;

    let (preferred, latencies) = match net_res {
        Some(nr) => (
            nr.preferred_relay.map(|u| u.to_string()),
            nr.relay_latency
                .iter()
                .map(|(p, u, d)| (p.clone(), u.to_string(), d))
                .collect::<Vec<_>>(),
        ),
        None => (None, Vec::new()),
    };

    let summary = rank_from_report(&custom_norm, include_defaults, preferred, &latencies);
    let ordered_custom = summary.fastest_custom_urls();
    *relay_cache().lock().unwrap() = Some(CachedRelayOrder {
        at: Instant::now(),
        include_defaults,
        original_set: custom_norm.into_iter().collect(),
        ordered_custom,
    });
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_dedup_relay_urls() {
        let urls = vec![
            "relay.example.com".into(),
            "https://relay.example.com/".into(),
            "  http://10.0.0.1:3340  ".into(),
            "".into(),
        ];
        let norm = normalize_list(&urls).expect("normalize list");
        assert_eq!(norm.len(), 2);
        assert!(norm[0].as_str().starts_with("https://relay.example.com"));
        assert!(norm[1].as_str().starts_with("http://10.0.0.1:3340"));
        assert!(normalize_relay_url("   ").is_err());
        assert!(normalize_relay_url("not a url://bad host").is_err());
    }

    #[test]
    fn build_relay_map_combines_custom_and_defaults_when_fallback_enabled() {
        let custom = vec!["relay.example.com".into()];
        let empty = build_relay_map(&[], true).expect("empty");
        assert!(empty.is_none());

        let combined = build_relay_map(&custom, true).expect("combined").expect("some map");
        let count = combined.len();
        assert!(count >= 5, "expected custom + 4 defaults, got {count}");
    }

    #[test]
    fn build_relay_map_custom_only_when_fallback_disabled() {
        let custom = vec!["relay.example.com".into(), "https://relay2.example.com".into()];
        let only = build_relay_map(&custom, false).expect("custom only").expect("some map");
        assert_eq!(only.len(), 2);
    }

    #[test]
    fn summary_ranks_reachable_fastest_first_and_formats_human() {
        let custom = vec!["https://slow.example/".into(), "https://fast.example/".into(), "https://dead.example/".into()];
        let lat = vec![
            (Probe::Https, "https://slow.example/".into(), Duration::from_millis(180)),
            (Probe::QadIpv4, "https://fast.example/".into(), Duration::from_millis(35)),
            (Probe::Https, "https://fast.example/".into(), Duration::from_millis(60)),
        ];
        let summary = rank_from_report(&custom, false, Some("https://fast.example/".into()), &lat);
        assert_eq!(
            summary.fastest_custom_urls(),
            vec!["https://fast.example/", "https://slow.example/", "https://dead.example/"]
        );
        let text = summary.format_human();
        assert!(text.contains("35 ms"));
        assert!(text.contains("180 ms"));
        assert!(text.contains("不可达"));
        assert!(text.contains("[首选]"));
    }
}
