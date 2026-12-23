use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::log;

pub const BEGIN_MARK: &str = "# >>> WattLite 加速开始 >>>";
pub const END_MARK: &str = "# <<< WattLite 加速结束 <<<";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn hosts_path() -> PathBuf {
    let win_dir = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    win_dir
        .join("System32")
        .join("drivers")
        .join("etc")
        .join("hosts")
}

pub fn apply(domains: &[String], include_ipv6: bool) -> Result<(), String> {
    let path = hosts_path();
    let existing =
        fs::read(&path).map_err(|e| format!("读取 hosts 失败 ({}): {e}", path.display()))?;
    let updated = apply_bytes(&existing, domains, include_ipv6);
    write_atomic(&path, &updated)
        .map_err(|e| format!("写入 hosts 失败 ({}): {e}", path.display()))?;
    flush_dns();
    Ok(())
}

pub fn remove() -> Result<(), String> {
    let path = hosts_path();
    let existing =
        fs::read(&path).map_err(|e| format!("读取 hosts 失败 ({}): {e}", path.display()))?;
    let cleaned = strip_block_bytes(&existing);
    if cleaned != existing {
        write_atomic(&path, &cleaned)
            .map_err(|e| format!("清理 hosts 失败 ({}): {e}", path.display()))?;
    }
    flush_dns();
    Ok(())
}

/// Apply hosts block directly on raw bytes so non-UTF-8 (e.g. GBK) comments are preserved verbatim.
pub fn apply_bytes(existing: &[u8], domains: &[String], include_ipv6: bool) -> Vec<u8> {
    let stripped = strip_block_bytes(existing);
    let trimmed_len = stripped
        .iter()
        .rposition(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .map_or(0, |idx| idx + 1);

    let mut out = Vec::with_capacity(trimmed_len + domains.len() * 48 + 128);
    out.extend_from_slice(&stripped[..trimmed_len]);
    if trimmed_len > 0 {
        out.extend_from_slice(b"\r\n\r\n");
    }
    out.extend_from_slice(BEGIN_MARK.as_bytes());
    out.extend_from_slice(b"\r\n");
    for domain in domains {
        out.extend_from_slice(b"127.0.0.1 ");
        out.extend_from_slice(domain.as_bytes());
        out.extend_from_slice(b"\r\n");
        if include_ipv6 {
            out.extend_from_slice(b"::1 ");
            out.extend_from_slice(domain.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(END_MARK.as_bytes());
    out.extend_from_slice(b"\r\n");
    out
}

/// Remove all complete WattLite marker blocks while preserving surrounding raw bytes untouched.
pub fn strip_block_bytes(input: &[u8]) -> Vec<u8> {
    let begin = BEGIN_MARK.as_bytes();
    let end_mark = END_MARK.as_bytes();
    let mut out = Vec::with_capacity(input.len());
    let mut cursor = 0usize;

    while cursor < input.len() {
        let Some(rel_start) = find_subslice(&input[cursor..], begin) else {
            out.extend_from_slice(&input[cursor..]);
            break;
        };
        let start = cursor + rel_start;
        let Some(rel_end) = find_subslice(&input[start..], end_mark) else {
            out.extend_from_slice(&input[cursor..]);
            break;
        };
        out.extend_from_slice(&input[cursor..start]);
        let mut end = start + rel_end + end_mark.len();
        while end < input.len() && (input[end] == b'\r' || input[end] == b'\n') {
            end += 1;
        }
        cursor = end;
    }

    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn write_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!("hosts.wattlite.{}.tmp", std::process::id()));
    let write_res = fs::write(&tmp, content);
    if write_res.is_ok()
        && let Ok(()) = fs::rename(&tmp, path)
    {
        return Ok(());
    }
    let _ = fs::remove_file(&tmp);
    // Fallback to direct write if target volume/ACL denies rename-replace over hosts.
    fs::write(path, content)
}

fn flush_dns() {
    let mut child = match Command::new("ipconfig")
        .arg("/flushdns")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log::write(&format!("flushdns 启动失败: {e}"));
            return;
        }
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                log::write("flushdns 超时（5s）");
                return;
            }
            Err(e) => {
                log::write(&format!("flushdns 等待失败: {e}"));
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_and_strip_round_trip_ipv4_and_ipv6() {
        let base = b"127.0.0.1 localhost\r\n# user entry\r\n1.2.3.4 example.org\r\n";
        let domains = vec!["store.steampowered.com".into(), "github.com".into()];

        let applied = apply_bytes(base, &domains, true);
        let text = String::from_utf8(applied.clone()).unwrap();
        assert!(text.contains(BEGIN_MARK));
        assert!(text.contains("127.0.0.1 store.steampowered.com\r\n"));
        assert!(text.contains("::1 store.steampowered.com\r\n"));
        assert!(text.contains("127.0.0.1 github.com\r\n"));
        assert!(text.contains("::1 github.com\r\n"));
        assert!(text.contains(END_MARK));

        let stripped = String::from_utf8(strip_block_bytes(&applied)).unwrap();
        assert!(!stripped.contains(BEGIN_MARK));
        assert!(!stripped.contains(END_MARK));
        assert!(stripped.contains("1.2.3.4 example.org"));
    }

    #[test]
    fn apply_preserves_non_utf8_comments_and_entries_after_block() {
        // GBK bytes for "# 中文注释"
        let mut base = b"# \xd6\xd0\xce\xc4\xd7\xa2\xca\xcd\r\n".to_vec();
        base.extend_from_slice(BEGIN_MARK.as_bytes());
        base.extend_from_slice(b"\r\n127.0.0.1 old.com\r\n");
        base.extend_from_slice(END_MARK.as_bytes());
        base.extend_from_slice(b"\r\n5.6.7.8 after.example\r\n");

        let applied = apply_bytes(&base, &["new.com".into()], false);
        assert!(applied.starts_with(b"# \xd6\xd0\xce\xc4\xd7\xa2\xca\xcd\r\n"));
        assert!(find_subslice(&applied, b"5.6.7.8 after.example").is_some());
        assert!(find_subslice(&applied, b"old.com").is_none());
        assert!(find_subslice(&applied, b"127.0.0.1 new.com").is_some());
        assert!(find_subslice(&applied, b"::1 new.com").is_none());
    }

    #[test]
    fn strip_removes_multiple_blocks_and_handles_empty_or_unclosed() {
        let two = format!(
            "a\r\n{BEGIN_MARK}\r\n127.0.0.1 x.com\r\n{END_MARK}\r\nb\r\n{BEGIN_MARK}\r\n127.0.0.1 y.com\r\n{END_MARK}\r\nc"
        );
        assert_eq!(strip_block_bytes(two.as_bytes()), b"a\r\nb\r\nc");

        let broken = format!("127.0.0.1 localhost\r\n{BEGIN_MARK}\r\n127.0.0.1 a.com\r\n");
        assert_eq!(strip_block_bytes(broken.as_bytes()), broken.as_bytes());

        let empty_applied = apply_bytes(b"", &["a.com".into()], false);
        assert!(empty_applied.starts_with(BEGIN_MARK.as_bytes()));
    }
}
