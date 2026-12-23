use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct LogState {
    initialized: bool,
    path: PathBuf,
}

static STATE: OnceLock<Mutex<LogState>> = OnceLock::new();
static VERBOSE: OnceLock<bool> = OnceLock::new();

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn file_path() -> PathBuf {
    exe_dir().join("WattLite.log")
}

pub fn verbose_enabled() -> bool {
    *VERBOSE.get_or_init(|| std::env::var("WATTLITE_VERBOSE_LOG").as_deref() == Ok("1"))
}

pub fn write(message: &str) {
    let lock = STATE.get_or_init(|| {
        Mutex::new(LogState {
            initialized: false,
            path: file_path(),
        })
    });

    let Ok(mut state) = lock.lock() else {
        return;
    };

    if !state.initialized {
        state.initialized = true;
        rotate_if_needed(&state.path);
    } else if fs::metadata(&state.path)
        .map(|m| m.len() > MAX_LOG_BYTES)
        .unwrap_or(false)
    {
        rotate_if_needed(&state.path);
    }

    let line = format!(
        "[{}] {}\r\n",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        message
    );
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&state.path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

pub fn write_verbose(message: &str) {
    if verbose_enabled() {
        write(message);
    }
}

fn rotate_if_needed(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() <= MAX_LOG_BYTES {
        return;
    }
    let backup = backup_path(path);
    let _ = fs::remove_file(&backup);
    let _ = fs::rename(path, &backup);
}

fn backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_path_appends_old() {
        assert_eq!(
            backup_path(Path::new(r"C:\app\WattLite.log")),
            PathBuf::from(r"C:\app\WattLite.log.old")
        );
    }

    #[test]
    fn rotate_moves_oversized_log() {
        let dir = std::env::temp_dir().join(format!("wattlite_log_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("WattLite.log");
        fs::write(&path, vec![b'a'; (MAX_LOG_BYTES + 16) as usize]).unwrap();

        rotate_if_needed(&path);

        assert!(!path.exists());
        assert!(backup_path(&path).exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
