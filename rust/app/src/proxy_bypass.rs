use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Networking::WinInet::{
    INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED, InternetSetOptionW,
};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

use crate::log;

const INTERNET_SETTINGS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

const COLLAPSIBLE_ROOTS: &[&str] = &[
    "steampowered.com",
    "steamcommunity.com",
    "steamstatic.com",
    "github.com",
    "githubassets.com",
    "githubusercontent.com",
    "github.io",
    "twitch.tv",
    "twitchcdn.net",
    "nexusmods.com",
    "nexus-cdn.com",
    "fandom.com",
];

// Single lock serializes in-memory pattern state, registry updates, and state-file I/O.
static GATE: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

#[derive(Debug, Clone, Default)]
pub struct ProxyStatus {
    pub enabled: bool,
    pub server: String,
    pub bypass_applied: bool,
    pub pattern_count: usize,
}

fn gate() -> &'static Mutex<Vec<String>> {
    GATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn state_file_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|d| Path::new(&d).join("WattLite").join("proxy_bypass.json"))
}

pub fn get_status() -> ProxyStatus {
    let patterns = gate().lock().map(|g| g.clone()).unwrap_or_default();
    let (enabled, server, current_override) = read_system_proxy();
    let applied = enabled
        && !patterns.is_empty()
        && all_patterns_present(&split_override(&current_override), &patterns);
    ProxyStatus {
        enabled,
        server,
        bypass_applied: applied,
        pattern_count: patterns.len(),
    }
}

pub fn apply(hosts_domains: &[String]) -> ProxyStatus {
    let Ok(mut guard) = gate().lock() else {
        return ProxyStatus::default();
    };
    let patterns = build_compact_patterns(hosts_domains);
    *guard = patterns.clone();
    ensure_applied_core(&patterns, true)
}

pub fn refresh_if_needed() {
    let Ok(guard) = gate().lock() else {
        return;
    };
    if guard.is_empty() {
        return;
    }
    let _ = ensure_applied_core(&guard, false);
}

pub fn restore() {
    let Ok(mut guard) = gate().lock() else {
        return;
    };
    guard.clear();

    let added = load_persisted_added();
    if added.is_empty() {
        return;
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut restored_ok = false;
    match hkcu.open_subkey_with_flags(INTERNET_SETTINGS_KEY, KEY_READ | KEY_WRITE) {
        Ok(key) => {
            let current: String = key.get_value("ProxyOverride").unwrap_or_default();
            let (remaining, removed_count) = remove_override_entries(&current, &added);

            if removed_count == 0 {
                restored_ok = true;
            } else if let Err(e) = key.set_value("ProxyOverride", &remaining) {
                log::write(&format!("还原系统代理绕过列表失败: {e}"));
            } else {
                notify_wininet();
                log::write(&format!("已从系统代理绕过列表还原 {removed_count} 条规则"));
                restored_ok = true;
            }
        }
        Err(e) => {
            log::write(&format!("打开系统代理注册表项失败: {e}"));
        }
    }

    // Only remove persisted rollback state after cleanup succeeded so failed restores can retry.
    if restored_ok {
        delete_persisted_state();
    }
}

fn ensure_applied_core(patterns: &[String], log_when_no_proxy: bool) -> ProxyStatus {
    let (enabled, server, current_override) = read_system_proxy();
    if !enabled || server.is_empty() {
        if log_when_no_proxy {
            log::write("未检测到启用的系统代理，直接使用 hosts 加速");
        }
        return ProxyStatus {
            enabled: false,
            server: String::new(),
            bypass_applied: false,
            pattern_count: patterns.len(),
        };
    }

    let (merged, to_add) = merge_override_entries(&current_override, patterns);
    if to_add.is_empty() {
        return ProxyStatus {
            enabled: true,
            server,
            bypass_applied: true,
            pattern_count: patterns.len(),
        };
    }

    let mut persisted: BTreeSet<String> = load_persisted_added()
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    for item in &to_add {
        persisted.insert(item.to_ascii_lowercase());
    }

    // Persist rollback entries BEFORE mutating ProxyOverride so a crash never leaks untracked entries.
    if !save_persisted_added(&persisted) {
        return ProxyStatus {
            enabled: true,
            server,
            bypass_applied: false,
            pattern_count: patterns.len(),
        };
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu.open_subkey_with_flags(INTERNET_SETTINGS_KEY, KEY_READ | KEY_WRITE) {
        Ok(key) => {
            if let Err(e) = key.set_value("ProxyOverride", &merged) {
                log::write(&format!("写入系统代理绕过列表失败: {e}"));
                return ProxyStatus {
                    enabled: true,
                    server,
                    bypass_applied: false,
                    pattern_count: patterns.len(),
                };
            }
            notify_wininet();
            log::write(&format!(
                "检测到系统代理 ({server})，已写入 {} 条代理绕过规则（ProxyOverride）",
                to_add.len()
            ));
            ProxyStatus {
                enabled: true,
                server,
                bypass_applied: true,
                pattern_count: patterns.len(),
            }
        }
        Err(e) => {
            log::write(&format!("写入系统代理注册表项失败: {e}"));
            ProxyStatus {
                enabled: true,
                server,
                bypass_applied: false,
                pattern_count: patterns.len(),
            }
        }
    }
}

pub fn merge_override_entries(
    current_override: &str,
    patterns: &[String],
) -> (String, Vec<String>) {
    let mut existing = split_override(current_override);
    let existing_set: HashSet<String> = existing.iter().map(|s| s.to_ascii_lowercase()).collect();
    let to_add: Vec<String> = patterns
        .iter()
        .filter(|p| !existing_set.contains(&p.to_ascii_lowercase()))
        .cloned()
        .collect();

    if to_add.is_empty() {
        return (existing.join(";"), to_add);
    }

    let had_local = {
        let before = existing.len();
        existing.retain(|e| !e.eq_ignore_ascii_case("<local>"));
        existing.len() != before
    };
    existing.extend(to_add.iter().cloned());
    if had_local {
        existing.push("<local>".to_string());
    }
    (existing.join(";"), to_add)
}

pub fn remove_override_entries(current_override: &str, added: &[String]) -> (String, usize) {
    let entries = split_override(current_override);
    let remove_set: HashSet<String> = added.iter().map(|s| s.to_ascii_lowercase()).collect();
    let remaining: Vec<String> = entries
        .iter()
        .filter(|e| !remove_set.contains(&e.to_ascii_lowercase()))
        .cloned()
        .collect();
    let removed_count = entries.len() - remaining.len();
    (remaining.join(";"), removed_count)
}

/// Fold concrete hostnames into compact WinINet/Chromium `ProxyOverride` entries.
/// Only collapses dedicated service roots; never wildcards shared CDNs like `akamaihd.net`.
pub fn build_compact_patterns(hosts_domains: &[String]) -> Vec<String> {
    let mut result = BTreeSet::new();
    let mut used_roots = BTreeSet::new();

    for raw in hosts_domains {
        let domain = raw.trim().trim_end_matches('.').to_ascii_lowercase();
        if domain.is_empty() {
            continue;
        }
        let matched_root = COLLAPSIBLE_ROOTS.iter().copied().find(|root| {
            domain == *root
                || (domain.len() > root.len()
                    && domain.ends_with(root)
                    && domain.as_bytes()[domain.len() - root.len() - 1] == b'.')
        });

        match matched_root {
            Some(root) if domain == root => {
                result.insert(root.to_string());
            }
            Some(root) => {
                used_roots.insert(root.to_string());
            }
            None => {
                result.insert(domain);
            }
        }
    }

    for root in used_roots {
        result.insert(format!("*.{root}"));
    }

    result.into_iter().collect()
}

fn read_system_proxy() -> (bool, String, String) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(INTERNET_SETTINGS_KEY, KEY_READ) else {
        return (false, String::new(), String::new());
    };
    let enable: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    let server: String = key.get_value("ProxyServer").unwrap_or_default();
    let override_val: String = key.get_value("ProxyOverride").unwrap_or_default();
    (enable != 0, server.trim().to_string(), override_val)
}

fn split_override(raw: &str) -> Vec<String> {
    raw.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn all_patterns_present(existing: &[String], patterns: &[String]) -> bool {
    let set: HashSet<String> = existing.iter().map(|s| s.to_ascii_lowercase()).collect();
    patterns
        .iter()
        .all(|p| set.contains(&p.to_ascii_lowercase()))
}

fn notify_wininet() {
    // SAFETY: InternetSetOptionW with null handle and null buffer broadcasts global
    // WinINet settings refresh as documented by Microsoft Win32 API.
    let (ok1, ok2) = unsafe {
        let a = InternetSetOptionW(
            std::ptr::null_mut(),
            INTERNET_OPTION_SETTINGS_CHANGED,
            std::ptr::null_mut(),
            0,
        );
        let b = InternetSetOptionW(
            std::ptr::null_mut(),
            INTERNET_OPTION_REFRESH,
            std::ptr::null_mut(),
            0,
        );
        (a != 0, b != 0)
    };
    if !ok1 || !ok2 {
        log::write(&format!(
            "InternetSetOptionW 刷新系统代理通知返回异常 (settings_changed={ok1}, refresh={ok2})"
        ));
    }
}

fn load_persisted_added() -> Vec<String> {
    let Some(path) = state_file_path() else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).unwrap_or_default()
}

fn save_persisted_added(items: &BTreeSet<String>) -> bool {
    let Some(path) = state_file_path() else {
        return false;
    };
    if let Some(parent) = path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        log::write(&format!("创建代理绕过状态目录失败: {e}"));
        return false;
    }
    let list: Vec<&String> = items.iter().collect();
    let Ok(json) = serde_json::to_string(&list) else {
        return false;
    };
    if let Err(e) = fs::write(&path, json) {
        log::write(&format!("保存代理绕过状态失败: {e}"));
        return false;
    }
    true
}

fn delete_persisted_state() {
    if let Some(path) = state_file_path() {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_compact_patterns_folds_only_dedicated_roots() {
        let domains = vec![
            "store.steampowered.com".into(),
            "api.steampowered.com".into(),
            "steamcommunity.com".into(),
            "www.steamcommunity.com".into(),
            "steamcdn-a.akamaihd.net".into(),
            "origin-a.akamaihd.net".into(),
            "github.com".into(),
            "raw.githubusercontent.com".into(),
        ];
        let patterns = build_compact_patterns(&domains);
        assert!(patterns.contains(&"*.steampowered.com".to_string()));
        assert!(!patterns.contains(&"steampowered.com".to_string()));
        assert!(patterns.contains(&"steamcommunity.com".to_string()));
        assert!(patterns.contains(&"*.steamcommunity.com".to_string()));
        assert!(patterns.contains(&"steamcdn-a.akamaihd.net".to_string()));
        assert!(patterns.contains(&"origin-a.akamaihd.net".to_string()));
        assert!(!patterns.iter().any(|p| p == "*.akamaihd.net"));
        assert!(patterns.contains(&"github.com".to_string()));
        assert!(patterns.contains(&"*.githubusercontent.com".to_string()));
    }

    #[test]
    fn merge_and_remove_preserve_local_at_tail_and_dedup() {
        let (merged, added) = merge_override_entries(
            "localhost;*.GITHUB.COM;<local>",
            &["*.github.com".into(), "*.steampowered.com".into()],
        );
        assert_eq!(added, vec!["*.steampowered.com"]);
        assert_eq!(merged, "localhost;*.GITHUB.COM;*.steampowered.com;<local>");

        let (restored, count) = remove_override_entries(&merged, &added);
        assert_eq!(count, 1);
        assert_eq!(restored, "localhost;*.GITHUB.COM;<local>");
    }

    #[test]
    fn split_and_present_checks_are_case_insensitive() {
        let existing = split_override("localhost; *.GitHub.com ; <local> ");
        assert_eq!(existing, vec!["localhost", "*.GitHub.com", "<local>"]);
        assert!(all_patterns_present(
            &existing,
            &["*.github.com".into(), "<LOCAL>".into()]
        ));
    }
}
