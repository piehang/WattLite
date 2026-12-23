#![windows_subsystem = "windows"]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::time::Duration;
use wattlite::session::AcceleratorSession;
use wattlite::{hosts, log, proxy_bypass, tls_provider, tray};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};

const SINGLE_INSTANCE_MUTEX: &str = r"Global\WattLite.SingleInstance";

struct MutexGuardHandle(HANDLE);

impl Drop for MutexGuardHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle was returned by CreateMutexW and is closed once on drop.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn main() {
    let _ = tls_provider().as_ref().clone().install_default();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first() {
        if first == "--cleanup" {
            run_cleanup();
            return;
        }
        if first == "--selftest" {
            let hold_seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
            let exit_code = run_selftest(hold_seconds);
            std::process::exit(exit_code);
        }
    }

    let Some(_mutex) = acquire_single_instance() else {
        show_already_running_box();
        return;
    };

    log::write("==== WattLite 启动（纯 Rust 独立版） ====");
    if let Err(e) = hosts::remove() {
        log::write(&format!("启动时清理 hosts 失败: {e}"));
    }
    proxy_bypass::restore();

    let exit_code = tray::run();
    log::write("==== WattLite 退出 ====");
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

fn run_cleanup() {
    match hosts::remove() {
        Ok(()) => log::write("已清理 hosts 中的 WattLite 区块"),
        Err(e) => log::write(&format!("清理 hosts 失败: {e}")),
    }
    proxy_bypass::restore();
}

fn run_selftest(hold_seconds: u64) -> i32 {
    log::write("==== 自检模式开始 ====");
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            log::write(&format!("SELFTEST: 创建运行时失败: {e}"));
            return 1;
        }
    };

    let code = rt.block_on(async {
        let mut session = AcceleratorSession::new();
        let mut failed = false;
        match session.start().await {
            Ok(ps) => {
                let proxy_desc = if ps.enabled {
                    ps.server.as_str()
                } else {
                    "未启用"
                };
                let bypass_desc = if ps.bypass_applied {
                    "已应用"
                } else {
                    "未应用"
                };
                log::write(&format!(
                    "SELFTEST: 启动成功（系统代理={proxy_desc}，绕过={bypass_desc}）"
                ));
                if hold_seconds > 0 {
                    log::write(&format!("SELFTEST: 保持 {hold_seconds}s"));
                    tokio::time::sleep(Duration::from_secs(hold_seconds)).await;
                }
            }
            Err(e) => {
                log::write(&format!("SELFTEST: 启动失败 {e}"));
                failed = true;
            }
        }
        session.stop().await;
        log::write("SELFTEST: 停止完成");
        i32::from(failed)
    });

    log::write("==== 自检模式结束 ====");
    code
}

fn acquire_single_instance() -> Option<MutexGuardHandle> {
    let name: Vec<u16> = OsStr::new(SINGLE_INSTANCE_MUTEX)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: Null-terminated wide name passed to CreateMutexW; no thread ownership needed for single-instance check.
    let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: Checked immediately after CreateMutexW.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return None;
    }
    Some(MutexGuardHandle(handle))
}

fn show_already_running_box() {
    let text: Vec<u16> = OsStr::new("WattLite 已在运行（请查看系统托盘）。")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let caption: Vec<u16> = OsStr::new("WattLite")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: Null-terminated wide strings passed to MessageBoxW.
    unsafe {
        MessageBoxW(
            null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}
