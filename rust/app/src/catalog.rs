use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::log;

pub const EMBEDDED_DOMAINS_JSON: &str = include_str!("../../../domains.json");

pub const GAME_GROUPS: &[&str] = &[
    "Steam 服务",
    "Twitch 直播",
    "Origin",
    "Uplay",
    "Roblox",
    "Nexus Mods",
    "Mod.io",
    "Github",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyType {
    /// `ProxyType.LocalAccelerate` (0): local reverse proxy preserving original Host header.
    Local,
    /// `ProxyType.Redirect` / direct forward (1): forward to target domain/host.
    Redirect,
    /// `ProxyType.ServerAccelerate` (4): requires official server-side token; skipped.
    ServerAccelerate,
    Other(i32),
}

impl From<i32> for ProxyType {
    fn from(value: i32) -> Self {
        match value {
            0 => Self::Local,
            1 => Self::Redirect,
            4 => Self::ServerAccelerate,
            other => Self::Other(other),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccelerateRule {
    pub name: String,
    pub port: u16,
    pub match_domains: Vec<String>,
    pub forward_domain: String,
    pub ignore_ssl: bool,
    pub fake_server_name: Option<String>,
    pub proxy_type: ProxyType,
    pub listen_domains: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CatalogLoadResult {
    pub rules: Vec<AccelerateRule>,
    pub skipped_server_proxy: usize,
    pub skipped_disabled: usize,
}

#[derive(Debug, Deserialize)]
struct RawGroup {
    name: String,
    items: Vec<RawItem>,
}

#[derive(Debug, Deserialize)]
struct RawItem {
    #[serde(default)]
    name: String,
    port: i32,
    #[serde(rename = "match", default)]
    match_raw: String,
    #[serde(default)]
    forward: String,
    #[serde(rename = "ignoreSsl", default)]
    ignore_ssl: bool,
    #[serde(rename = "fakeServerName")]
    fake_server_name: Option<String>,
    #[serde(rename = "proxyType")]
    proxy_type: i32,
    #[serde(default)]
    listen: String,
    #[serde(default)]
    disabled: bool,
}

#[derive(Debug, Clone)]
pub struct DomainMatcher {
    exact: std::collections::HashMap<String, usize>,
    wildcards: Vec<(String, usize)>,
}

impl DomainMatcher {
    pub fn build(rules: &[AccelerateRule]) -> Self {
        let mut exact = std::collections::HashMap::new();
        let mut wildcards = Vec::new();

        for (idx, rule) in rules.iter().enumerate() {
            for raw in &rule.match_domains {
                let normalized = strip_path_and_lower(raw);
                if normalized.is_empty() {
                    continue;
                }
                if let Some(suffix) = normalized.strip_prefix("*.") {
                    if !suffix.is_empty() {
                        wildcards.push((format!(".{suffix}"), idx));
                    }
                } else if !normalized.contains('*') {
                    // Preserve first exact rule matching original behavior.
                    exact.entry(normalized).or_insert(idx);
                }
            }
        }

        // Longest wildcard suffix first so more specific wildcards win; stable sort preserves rule order on ties.
        wildcards.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

        Self { exact, wildcards }
    }

    /// Match incoming hostname (with optional `:port` and trailing dot stripped) to rule index.
    /// Exact matches always beat wildcard matches (e.g. `passport.twitch.tv` beats `*.twitch.tv`).
    pub fn match_host(&self, host: &str) -> Option<usize> {
        let clean = normalize_host(host);
        if clean.is_empty() {
            return None;
        }
        if let Some(&idx) = self.exact.get(&clean) {
            return Some(idx);
        }
        for (suffix, idx) in &self.wildcards {
            if clean.ends_with(suffix.as_str()) && clean.len() > suffix.len() {
                return Some(*idx);
            }
        }
        None
    }
}

pub fn normalize_host(host: &str) -> String {
    let trimmed = host.trim();
    let without_port = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if let Some((h, port)) = trimmed.rsplit_once(':')
        && !h.contains(':')
        && !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
    {
        h
    } else {
        trimmed
    };
    without_port.trim_end_matches('.').to_ascii_lowercase()
}

pub fn load() -> Result<CatalogLoadResult, String> {
    let candidates = external_candidates();
    for path in candidates {
        if path.is_file() {
            let content = fs::read_to_string(&path)
                .map_err(|e| format!("读取外部域名配置失败 ({}): {e}", path.display()))?;
            let result = parse_json(&content, path.display().to_string())?;
            log::write(&format!(
                "从外部配置加载加速项目 {} 个: {}（跳过服务端令牌项 {} 个、失效/禁用项 {} 个）",
                result.rules.len(),
                path.display(),
                result.skipped_server_proxy,
                result.skipped_disabled
            ));
            return Ok(result);
        }
    }

    let result = parse_json(EMBEDDED_DOMAINS_JSON, "embedded:domains.json".to_string())?;
    log::write(&format!(
        "加载加速项目 {} 个（跳过服务端令牌项 {} 个、失效/禁用项 {} 个）",
        result.rules.len(),
        result.skipped_server_proxy,
        result.skipped_disabled
    ));
    Ok(result)
}

pub fn external_candidates() -> Vec<PathBuf> {
    let mut paths = vec![log::exe_dir().join("domains.json")];
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        paths.push(
            Path::new(&local_app_data)
                .join("WattLite")
                .join("domains.json"),
        );
    }
    paths
}

pub fn parse_json(json: &str, source: String) -> Result<CatalogLoadResult, String> {
    // Strip UTF-8 BOM emitted by PowerShell / Notepad (JsonDocument skips it automatically).
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    let groups: Vec<RawGroup> = serde_json::from_str(json)
        .map_err(|e| format!("解析 domains.json 失败 ({source}): {e}"))?;

    let mut rules = Vec::new();
    let mut skipped_server_proxy = 0usize;
    let mut skipped_disabled = 0usize;

    for group in groups {
        if !GAME_GROUPS
            .iter()
            .any(|g| g.eq_ignore_ascii_case(group.name.trim()))
        {
            continue;
        }

        for item in group.items {
            if item.disabled {
                skipped_disabled += 1;
                continue;
            }
            let proxy_type = ProxyType::from(item.proxy_type);
            if proxy_type == ProxyType::ServerAccelerate {
                skipped_server_proxy += 1;
                continue;
            }
            let port = u16::try_from(item.port)
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| format!("规则 '{}' 端口非法: {}", item.name, item.port))?;
            let forward_domain = item.forward.trim().to_string();
            if forward_domain.is_empty() {
                log::write(&format!("跳过空目标规则: {}", item.name));
                skipped_disabled += 1;
                continue;
            }
            if matches!(proxy_type, ProxyType::Other(_)) {
                log::write(&format!(
                    "跳过未知 proxyType 规则: {} ({:?})",
                    item.name, proxy_type
                ));
                skipped_disabled += 1;
                continue;
            }
            let fake_server_name = item
                .fake_server_name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            rules.push(AccelerateRule {
                name: item.name,
                port,
                match_domains: split_domains(&item.match_raw),
                forward_domain,
                ignore_ssl: item.ignore_ssl,
                fake_server_name,
                proxy_type,
                listen_domains: split_domains(&item.listen),
            });
        }
    }

    Ok(CatalogLoadResult {
        rules,
        skipped_server_proxy,
        skipped_disabled,
    })
}

/// Collect concrete hostnames for the Windows hosts file (case-insensitive dedup, sorted).
/// Mirrors `DomainCatalog.CollectHostsDomains`.
pub fn collect_hosts_domains(rules: &[AccelerateRule]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for rule in rules {
        for raw in rule.match_domains.iter().chain(rule.listen_domains.iter()) {
            let domain = strip_path_and_lower(raw);
            if domain.is_empty() || domain.contains('*') {
                continue;
            }
            set.insert(domain);
        }
    }
    set.into_iter().collect()
}

fn split_domains(raw: &str) -> Vec<String> {
    raw.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn strip_path_and_lower(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_path = trimmed.split('/').next().unwrap_or(trimmed);
    without_path
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_embedded_domains_json_with_expected_filters() {
        let res = parse_json(EMBEDDED_DOMAINS_JSON, "embedded".into()).unwrap();
        assert!(!res.rules.is_empty());
        assert!(res.skipped_server_proxy > 0);
        assert!(res.skipped_disabled > 0);
        assert!(
            res.rules
                .iter()
                .all(|r| r.proxy_type != ProxyType::ServerAccelerate)
        );
        assert!(res.rules.iter().all(|r| r.port == 443));

        let hosts = collect_hosts_domains(&res.rules);
        assert!(hosts.iter().any(|h| h == "store.steampowered.com"));
        assert!(hosts.iter().any(|h| h == "github.com"));
        assert!(hosts.iter().any(|h| h == "raw.githubusercontent.com"));
        assert!(hosts.iter().any(|h| h == "passport.twitch.tv"));
        assert!(hosts.iter().all(|h| !h.contains('*')));
        assert!(hosts.iter().all(|h| !h.contains('/')));
        // Ensure deduplication and sorting.
        for pair in hosts.windows(2) {
            assert!(pair[0] < pair[1], "hosts not strictly sorted: {:?}", pair);
        }
    }

    #[test]
    fn exact_match_beats_wildcard_match() {
        let res = parse_json(EMBEDDED_DOMAINS_JSON, "embedded".into()).unwrap();
        let matcher = DomainMatcher::build(&res.rules);

        let passport_idx = matcher.match_host("passport.twitch.tv:443").unwrap();
        assert_eq!(res.rules[passport_idx].proxy_type, ProxyType::Redirect);
        assert_eq!(
            res.rules[passport_idx].forward_domain,
            "passttv.steam302.xyz"
        );

        let www_idx = matcher.match_host("WWW.TWITCH.TV.").unwrap();
        assert_eq!(res.rules[www_idx].forward_domain, "twitch.rmbgame.net");

        let raw_gh = matcher.match_host("raw.githubusercontent.com").unwrap();
        assert_eq!(
            res.rules[raw_gh].fake_server_name.as_deref(),
            Some("Github")
        );
    }

    #[test]
    fn collect_hosts_strips_path_and_skips_wildcards() {
        let rules = vec![AccelerateRule {
            name: "test".into(),
            port: 443,
            match_domains: vec!["*.example.com".into(), "google.com/recaptcha".into()],
            forward_domain: "target.example".into(),
            ignore_ssl: true,
            fake_server_name: None,
            proxy_type: ProxyType::Local,
            listen_domains: vec!["sub.example.com".into(), "GOOGLE.COM".into()],
        }];
        let hosts = collect_hosts_domains(&rules);
        assert_eq!(hosts, vec!["google.com", "sub.example.com"]);
    }

    #[test]
    fn normalize_host_handles_ipv6_and_ports() {
        assert_eq!(
            normalize_host("Store.SteamPowered.COM:443"),
            "store.steampowered.com"
        );
        assert_eq!(normalize_host("example.com."), "example.com");
        assert_eq!(normalize_host("[::1]:443"), "::1");
        assert_eq!(normalize_host("::1"), "::1");
        assert_eq!(normalize_host("2001:db8::1"), "2001:db8::1");
    }
}
