use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::Mutex as AsyncMutex;
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DispatchMessageW, GetCursorPos, GetMessageW, IDI_APPLICATION, IMAGE_ICON, KillTimer,
    LR_DEFAULTSIZE, LoadIconW, LoadImageW, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSW,
};

use crate::log;
use crate::proxy_bypass::{self, ProxyStatus};
use crate::session::AcceleratorSession;

const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_APP_OP_DONE: u32 = WM_APP + 2;
const WM_APP_EXIT: u32 = WM_APP + 3;
const WM_APP_QUIT: u32 = WM_APP + 4;
const WM_APP_TOGGLE: u32 = WM_APP + 5;

const TIMER_AUTOSTART: usize = 1;
const TIMER_PROXY_GUARD: usize = 2;

const CMD_START: u32 = 1001;
const CMD_STOP: u32 = 1002;
const CMD_OPEN_LOG: u32 = 1003;
const CMD_OPEN_DIR: u32 = 1004;
const CMD_EXIT: u32 = 1005;

const TRAY_UID: u32 = 1;
const WINDOW_CLASS: &str = "WattLiteTrayHiddenWindow";

enum OpKind {
    Start,
    Stop,
}

struct OpResult {
    kind: OpKind,
    outcome: Result<ProxyStatus, String>,
}

struct TrayState {
    hwnd_raw: usize,
    hicon_raw: usize,
    owns_icon: bool,
    runtime: Arc<Runtime>,
    session: Arc<AsyncMutex<AcceleratorSession>>,
    busy: bool,
    exiting: bool,
    running: bool,
    status_text: String,
    tooltip_text: String,
}

impl TrayState {
    fn hwnd(&self) -> HWND {
        self.hwnd_raw as HWND
    }

    fn hicon(&self) -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
        self.hicon_raw as windows_sys::Win32::UI::WindowsAndMessaging::HICON
    }
}

static TRAY_STATE: Mutex<Option<TrayState>> = Mutex::new(None);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

pub fn run() -> i32 {
    let runtime = match Runtime::new() {
        Ok(rt) => Arc::new(rt),
        Err(e) => {
            log::write(&format!("创建 Tokio 运行时失败: {e}"));
            return 1;
        }
    };
    let session = Arc::new(AsyncMutex::new(AcceleratorSession::new()));

    let class_name = to_wide(WINDOW_CLASS);
    // SAFETY: GetModuleHandleW(null) returns the current executable module handle.
    let hinstance = unsafe { GetModuleHandleW(null()) };

    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
    };

    // SAFETY: `wc` is valid for the duration of RegisterClassW.
    unsafe {
        RegisterClassW(&wc);
    }

    let window_title = to_wide("WattLite");
    // SAFETY: Creates a hidden message-only top-level window for tray callbacks and timers.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        // SAFETY: Query Win32 error code immediately after failed call.
        let err = unsafe { GetLastError() };
        log::write(&format!("创建隐藏窗口失败: error={err}"));
        return 1;
    }

    let (hicon, owns_icon) = load_app_icon(hinstance);
    let taskbar_msg_name = to_wide("TaskbarCreated");
    // SAFETY: Valid null-terminated string passed to RegisterWindowMessageW.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };
    TASKBAR_CREATED_MSG.store(taskbar_created_msg, Ordering::Relaxed);

    {
        let Ok(mut guard) = TRAY_STATE.lock() else {
            return 1;
        };
        *guard = Some(TrayState {
            hwnd_raw: hwnd as usize,
            hicon_raw: hicon as usize,
            owns_icon,
            runtime,
            session,
            busy: false,
            exiting: false,
            running: false,
            status_text: "状态：启动中…".to_string(),
            tooltip_text: "WattLite - 启动中…".to_string(),
        });
    }

    add_tray_icon(hwnd, hicon, "WattLite - 启动中…");
    show_balloon(
        hwnd,
        hicon,
        "WattLite",
        "已启动，正在自动开启加速…",
        NIIF_INFO,
    );

    // SAFETY: Set Win32 timers bound to our valid message window.
    unsafe {
        SetTimer(hwnd, TIMER_AUTOSTART, 300, None);
        SetTimer(hwnd, TIMER_PROXY_GUARD, 5000, None);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: Standard Win32 message loop for the thread that owns `hwnd`.
    unsafe {
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    cleanup_icon_and_state();
    0
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);

    if taskbar_msg != 0 && msg == taskbar_msg {
        let icon_info = TRAY_STATE.lock().ok().and_then(|g| {
            g.as_ref()
                .map(|s| (s.hwnd(), s.hicon(), s.tooltip_text.clone()))
        });
        if let Some((h, icon, tip)) = icon_info {
            add_tray_icon(h, icon, &tip);
        }
        return 0;
    }

    match msg {
        WM_TIMER => {
            if wparam == TIMER_AUTOSTART {
                // SAFETY: Valid timer ID on our window.
                unsafe {
                    KillTimer(hwnd, TIMER_AUTOSTART);
                }
                trigger_operation(OpKind::Start);
            } else if wparam == TIMER_PROXY_GUARD {
                let runtime_opt = TRAY_STATE.lock().ok().and_then(|g| {
                    g.as_ref()
                        .filter(|s| s.running && !s.busy && !s.exiting)
                        .map(|s| Arc::clone(&s.runtime))
                });
                if let Some(rt) = runtime_opt {
                    rt.spawn_blocking(proxy_bypass::refresh_if_needed);
                    refresh_state_text();
                }
            }
            0
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                let _ = crate::hosts::remove();
                proxy_bypass::restore();
                remove_tray_icon(hwnd);
            }
            0
        }
        WM_TRAY_ICON => {
            let event = (lparam & 0xFFFF) as u32;
            match event {
                WM_RBUTTONUP => show_context_menu(hwnd),
                WM_LBUTTONDBLCLK => {
                    // SAFETY: PostMessageW sends toggle to run outside callback.
                    unsafe {
                        PostMessageW(hwnd, WM_APP_TOGGLE, 0, 0);
                    }
                }
                _ => {}
            }
            0
        }
        WM_APP_TOGGLE => {
            let kind = TRAY_STATE.lock().ok().and_then(|g| {
                g.as_ref().map(|s| {
                    if s.running {
                        OpKind::Stop
                    } else {
                        OpKind::Start
                    }
                })
            });
            if let Some(k) = kind {
                trigger_operation(k);
            }
            0
        }
        WM_APP_OP_DONE => {
            if lparam != 0 {
                // SAFETY: Pointer was allocated via Box::into_raw exclusively for this message.
                let result = unsafe { Box::from_raw(lparam as *mut OpResult) };
                handle_op_done(*result);
            }
            0
        }
        WM_APP_EXIT | WM_CLOSE => {
            begin_exit();
            0
        }
        WM_APP_QUIT => {
            remove_tray_icon(hwnd);
            // SAFETY: Ends the message loop cleanly after tray icon removal.
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            // SAFETY: Ensures message loop terminates if window is destroyed externally.
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        // SAFETY: Unhandled messages delegated to DefWindowProcW.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn trigger_operation(kind: OpKind) {
    let (hwnd, hicon, tip, runtime, session) = {
        let Ok(mut guard) = TRAY_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.busy || state.exiting {
            return;
        }
        state.busy = true;
        match kind {
            OpKind::Start => {
                state.status_text = "状态：启动中…".to_string();
                state.tooltip_text = "WattLite - 启动中…".to_string();
            }
            OpKind::Stop => {
                state.status_text = "状态：停止中…".to_string();
                state.tooltip_text = "WattLite - 停止中…".to_string();
            }
        }
        (
            state.hwnd(),
            state.hicon(),
            state.tooltip_text.clone(),
            Arc::clone(&state.runtime),
            Arc::clone(&state.session),
        )
    };
    modify_tray_tooltip(hwnd, hicon, &tip);
    let hwnd_usize = hwnd as usize;

    runtime.spawn(async move {
        let outcome = match kind {
            OpKind::Start => session.lock().await.start().await,
            OpKind::Stop => {
                session.lock().await.stop().await;
                Ok(ProxyStatus::default())
            }
        };
        let boxed = Box::into_raw(Box::new(OpResult { kind, outcome }));
        // SAFETY: Send ownership of `boxed` back to UI thread via WM_APP_OP_DONE.
        let posted =
            unsafe { PostMessageW(hwnd_usize as HWND, WM_APP_OP_DONE, 0, boxed as LPARAM) };
        if posted == 0 {
            // SAFETY: PostMessageW failed so UI thread never received ownership.
            unsafe {
                drop(Box::from_raw(boxed));
            }
        }
    });
}

fn handle_op_done(result: OpResult) {
    let (hwnd, hicon, balloon) = {
        let Ok(mut guard) = TRAY_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        state.busy = false;
        if state.exiting {
            return;
        }

        let balloon = match (result.kind, result.outcome) {
            (OpKind::Start, Ok(ps)) => {
                state.running = true;
                let msg = if ps.enabled && ps.bypass_applied {
                    format!("加速已开启（已自动绕过系统代理 {}）。", ps.server)
                } else {
                    "加速已开启（Steam / GitHub / Twitch 等）。".to_string()
                };
                Some(("WattLite", msg, NIIF_INFO))
            }
            (OpKind::Stop, Ok(_)) => {
                state.running = false;
                Some((
                    "WattLite",
                    "加速已停止，hosts 与代理配置已还原。".to_string(),
                    NIIF_INFO,
                ))
            }
            (_, Err(err)) => {
                log::write(&format!("操作失败: {err}"));
                Some(("WattLite 出错", err, NIIF_ERROR))
            }
        };
        (state.hwnd(), state.hicon(), balloon)
    };

    refresh_state_text();
    if let Some((title, text, flags)) = balloon {
        show_balloon(hwnd, hicon, title, &text, flags);
    }
}

fn refresh_state_text() {
    let tip_update = {
        let Ok(mut guard) = TRAY_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.exiting || state.busy {
            return;
        }

        if state.running {
            let ps = proxy_bypass::get_status();
            if ps.enabled && ps.bypass_applied {
                state.status_text = format!("状态：加速中（已绕过系统代理 {}）", ps.server);
                state.tooltip_text = "WattLite - 加速中（已绕过系统代理）".to_string();
            } else {
                state.status_text = "状态：加速中（Steam / GitHub / Twitch）".to_string();
                state.tooltip_text = "WattLite - 加速中（Steam/GitHub/Twitch）".to_string();
            }
        } else {
            state.status_text = "状态：未加速".to_string();
            state.tooltip_text = "WattLite - 未加速（Steam/GitHub/Twitch）".to_string();
        }
        (state.hwnd(), state.hicon(), state.tooltip_text.clone())
    };
    modify_tray_tooltip(tip_update.0, tip_update.1, &tip_update.2);
}

fn begin_exit() {
    let (hwnd, hicon, tip, runtime, session) = {
        let Ok(mut guard) = TRAY_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.exiting {
            return;
        }
        state.exiting = true;
        state.tooltip_text = "WattLite - 正在退出…".to_string();
        (
            state.hwnd(),
            state.hicon(),
            state.tooltip_text.clone(),
            Arc::clone(&state.runtime),
            Arc::clone(&state.session),
        )
    };
    modify_tray_tooltip(hwnd, hicon, &tip);

    // SAFETY: Valid timer IDs on our window.
    unsafe {
        KillTimer(hwnd, TIMER_AUTOSTART);
        KillTimer(hwnd, TIMER_PROXY_GUARD);
    }

    // Watchdog matching TrayContext.cs (15s forced exit if message loop stalls).
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(15));
        log::write("退出超时（15s），强制结束进程");
        std::process::exit(0);
    });

    let hwnd_usize = hwnd as usize;
    runtime.spawn(async move {
        // Bound session lock wait to 3s; if start() is still stalled, force hosts/proxy cleanup anyway.
        let lock_res = tokio::time::timeout(Duration::from_secs(3), session.lock()).await;
        match lock_res {
            Ok(mut guard) => {
                match tokio::time::timeout(Duration::from_secs(12), guard.stop()).await {
                    Ok(()) => log::write("退出前已停止加速"),
                    Err(_) => {
                        log::write("退出时停止加速超时（12s），执行兜底清理");
                        let _ = tokio::task::spawn_blocking(|| {
                            let _ = crate::hosts::remove();
                            proxy_bypass::restore();
                        })
                        .await;
                    }
                }
            }
            Err(_) => {
                log::write("等待当前操作超时（3s），执行兜底清理");
                let _ = tokio::task::spawn_blocking(|| {
                    let _ = crate::hosts::remove();
                    proxy_bypass::restore();
                })
                .await;
            }
        }
        // SAFETY: Notify UI thread to remove tray icon and exit message loop.
        let posted = unsafe { PostMessageW(hwnd_usize as HWND, WM_APP_QUIT, 0, 0) };
        if posted == 0 {
            std::process::exit(0);
        }
    });
}

fn show_context_menu(hwnd: HWND) {
    let (status_text, start_enabled, stop_enabled) = {
        let Ok(guard) = TRAY_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_ref() else {
            return;
        };
        let enabled = !state.busy && !state.exiting;
        (
            state.status_text.clone(),
            enabled && !state.running,
            enabled && state.running,
        )
    };

    // SAFETY: Standard Win32 popup menu construction, display, and disposal.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        append_item(menu, 0, &status_text, false);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append_item(menu, CMD_START, "启动加速", start_enabled);
        append_item(menu, CMD_STOP, "停止加速", stop_enabled);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append_item(menu, CMD_OPEN_LOG, "查看日志", true);
        append_item(menu, CMD_OPEN_DIR, "打开程序目录", true);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append_item(menu, CMD_EXIT, "退出", true);

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | 0x0100, // TPM_RETURNCMD
            pt.x,
            pt.y,
            hwnd,
            null(),
        ) as u32;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);

        match cmd {
            CMD_START => trigger_operation(OpKind::Start),
            CMD_STOP => trigger_operation(OpKind::Stop),
            CMD_OPEN_LOG => open_path(&log::file_path()),
            CMD_OPEN_DIR => open_explorer(&log::exe_dir()),
            CMD_EXIT => {
                // Post exit outside menu processing so message loop never swallows quit.
                PostMessageW(hwnd, WM_APP_EXIT, 0, 0);
            }
            _ => {}
        }
    }
}

unsafe fn append_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    id: u32,
    text: &str,
    enabled: bool,
) {
    let wide = to_wide(text);
    let flags = if enabled {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };
    // SAFETY: Caller passes a valid HMENU and `wide` lives for the call.
    unsafe {
        AppendMenuW(menu, flags, id as usize, wide.as_ptr());
    }
}

fn open_path(path: &Path) {
    let op = to_wide("open");
    let target = to_wide(&path.to_string_lossy());
    // SAFETY: Null-terminated wide strings passed to ShellExecuteW.
    let res = unsafe { ShellExecuteW(null_mut(), op.as_ptr(), target.as_ptr(), null(), null(), 1) };
    if (res as isize) <= 32 {
        log::write(&format!(
            "打开路径失败 ({}): code={}",
            path.display(),
            res as isize
        ));
    }
}

fn open_explorer(dir: &Path) {
    let op = to_wide("open");
    let exe = to_wide("explorer.exe");
    let args = to_wide(&format!("\"{}\"", dir.to_string_lossy()));
    // SAFETY: Null-terminated wide strings passed to ShellExecuteW.
    let res = unsafe {
        ShellExecuteW(
            null_mut(),
            op.as_ptr(),
            exe.as_ptr(),
            args.as_ptr(),
            null(),
            1,
        )
    };
    if (res as isize) <= 32 {
        log::write(&format!(
            "打开程序目录失败 ({}): code={}",
            dir.display(),
            res as isize
        ));
    }
}

fn load_app_icon(
    hinstance: windows_sys::Win32::Foundation::HMODULE,
) -> (windows_sys::Win32::UI::WindowsAndMessaging::HICON, bool) {
    // winres embeds the application icon at resource ID 1 (MAKEINTRESOURCEW(1)).
    // SAFETY: Loads embedded icon resource ID 1 or falls back to system application icon.
    unsafe {
        let icon = LoadImageW(
            hinstance,
            std::ptr::without_provenance::<u16>(1),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE,
        );
        if !icon.is_null() {
            return (icon, true);
        }
        (LoadIconW(null_mut(), IDI_APPLICATION), false)
    }
}

fn add_tray_icon(
    hwnd: HWND,
    hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    tooltip: &str,
) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_ICON;
    nid.hIcon = hicon;
    copy_wide_truncated(&mut nid.szTip, tooltip, 63);
    // SAFETY: Properly initialized NOTIFYICONDATAW with exact cbSize.
    unsafe {
        Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn modify_tray_tooltip(
    hwnd: HWND,
    hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    tooltip: &str,
) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_ICON | NIF_TIP;
    nid.hIcon = hicon;
    copy_wide_truncated(&mut nid.szTip, tooltip, 63);
    // SAFETY: Properly initialized NOTIFYICONDATAW with exact cbSize.
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn show_balloon(
    hwnd: HWND,
    hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    title: &str,
    message: &str,
    info_flags: u32,
) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_ICON | NIF_INFO;
    nid.hIcon = hicon;
    nid.dwInfoFlags = info_flags;
    copy_wide_truncated(&mut nid.szInfoTitle, title, 63);
    copy_wide_truncated(&mut nid.szInfo, message, 255);
    // SAFETY: Properly initialized NOTIFYICONDATAW with exact cbSize.
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    // SAFETY: Removes tray icon owned by `hwnd` and `TRAY_UID`.
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn cleanup_icon_and_state() {
    if let Ok(mut guard) = TRAY_STATE.lock()
        && let Some(state) = guard.take()
        && state.owns_icon
        && !state.hicon().is_null()
    {
        // SAFETY: `owns_icon` is true only when LoadImageW created a non-shared icon handle.
        unsafe {
            DestroyIcon(state.hicon());
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn copy_wide_truncated(dst: &mut [u16], s: &str, max_units: usize) {
    let limit = max_units.min(dst.len().saturating_sub(1));
    let mut len = 0usize;
    for ch in s.chars() {
        let mut buf = [0u16; 2];
        let encoded = ch.encode_utf16(&mut buf);
        if len + encoded.len() > limit {
            break;
        }
        for &u in encoded.iter() {
            dst[len] = u;
            len += 1;
        }
    }
    if len < dst.len() {
        dst[len] = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_wide_truncated_respects_utf16_boundary() {
        let mut buf = [0u16; 8];
        copy_wide_truncated(&mut buf, "WattLite 🚀 加速", 10);
        assert_eq!(buf[7], 0);
        let mut small = [0u16; 6];
        copy_wide_truncated(&mut small, "ab🚀", 3);
        // "ab" takes 2 units; "🚀" needs 2 units (surrogate pair) so it must not be split.
        assert_eq!(&small[..3], &[b'a' as u16, b'b' as u16, 0]);
    }
}
