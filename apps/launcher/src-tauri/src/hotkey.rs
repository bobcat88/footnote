// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::engine::run_footnote;
use crate::windows::{MAIN_ONLY, require_window, toggle_palette};
use serde_json::Value;
use std::sync::Mutex;

pub(crate) const QUICK_PALETTE_SHORTCUT: &str = "Ctrl+Shift+Space";
pub(crate) static HOTKEY_OPERATION_LOCK: Mutex<()> = Mutex::new(());

/// Format a Win32 `RegisterHotKey` error code into an actionable user message.
#[cfg(any(windows, test))]
pub(crate) fn hotkey_error_message(code: u32) -> String {
    const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;
    if code == ERROR_HOTKEY_ALREADY_REGISTERED {
        format!("{QUICK_PALETTE_SHORTCUT} is already used by another app.")
    } else {
        format!("Could not register {QUICK_PALETTE_SHORTCUT} (Windows error {code}).")
    }
}

#[cfg(windows)]
pub(crate) struct HotkeyHandle {
    thread_id: u32,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
pub(crate) static HOTKEY_STATE: Mutex<Option<HotkeyHandle>> = Mutex::new(None);

#[cfg(windows)]
pub(crate) fn is_hotkey_registered() -> bool {
    HOTKEY_STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some()
}

#[cfg(not(windows))]
pub(crate) fn is_hotkey_registered() -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn enable_global_hotkey(app: &tauri::AppHandle) -> Result<(), String> {
    #[repr(C)]
    #[derive(Default)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Msg {
        hwnd: isize,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterHotKey(hwnd: isize, id: i32, modifiers: u32, vk: u32) -> i32;
        fn UnregisterHotKey(hwnd: isize, id: i32) -> i32;
        fn PeekMessageW(
            msg: *mut Msg,
            hwnd: isize,
            filter_min: u32,
            filter_max: u32,
            remove: u32,
        ) -> i32;
        fn GetMessageW(msg: *mut Msg, hwnd: isize, filter_min: u32, filter_max: u32) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn GetLastError() -> u32;
    }
    const HOTKEY_ID: i32 = 0x464E;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_SHIFT: u32 = 0x0004;
    const MOD_NOREPEAT: u32 = 0x4000;
    const VK_SPACE: u32 = 0x20;
    const WM_HOTKEY: u32 = 0x0312;

    let mut guard = HOTKEY_STATE.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_some() {
        return Ok(());
    }
    let app_handle = app.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<u32, String>>(1);
    let join = std::thread::Builder::new()
        .name("footnote-hotkey".into())
        .spawn(move || {
            // SAFETY: Win32 thread-local message queue and global hotkey registration for this thread only.
            unsafe {
                let mut msg = Msg::default();
                PeekMessageW(&mut msg, 0, 0, 0, 0);
                let tid = GetCurrentThreadId();
                if RegisterHotKey(
                    0,
                    HOTKEY_ID,
                    MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                    VK_SPACE,
                ) == 0
                {
                    let err = GetLastError();
                    let _ = tx.send(Err(hotkey_error_message(err)));
                    return;
                }
                let _ = tx.send(Ok(tid));
                let result = loop {
                    let result = GetMessageW(&mut msg, 0, 0, 0);
                    if result <= 0 {
                        break result;
                    }
                    if msg.message == WM_HOTKEY && msg.w_param == HOTKEY_ID as usize {
                        let app_copy = app_handle.clone();
                        let _ = app_handle.run_on_main_thread(move || toggle_palette(&app_copy));
                    }
                };
                UnregisterHotKey(0, HOTKEY_ID);
                if result <= 0 {
                    let mut state = HOTKEY_STATE.lock().unwrap_or_else(|p| p.into_inner());
                    if state.as_ref().is_some_and(|h| h.thread_id == tid) {
                        state.take();
                    }
                }
            }
        })
        .map_err(|e| format!("failed to start hotkey thread: {e}"))?;

    match rx.recv() {
        Ok(Ok(thread_id)) => {
            *guard = Some(HotkeyHandle {
                thread_id,
                join: Some(join),
            });
            Ok(())
        }
        Ok(Err(msg)) => {
            let _ = join.join();
            Err(msg)
        }
        Err(_) => {
            let _ = join.join();
            Err(format!("Could not register {QUICK_PALETTE_SHORTCUT}."))
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn enable_global_hotkey(_app: &tauri::AppHandle) -> Result<(), String> {
    Err("Global shortcut is available on Windows.".into())
}

#[cfg(windows)]
pub(crate) fn disable_global_hotkey() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn PostThreadMessageW(thread_id: u32, msg: u32, w_param: usize, l_param: isize) -> i32;
    }
    const WM_QUIT: u32 = 0x0012;
    let taken = HOTKEY_STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(mut handle) = taken {
        // SAFETY: `thread_id` belongs to our live hotkey listener thread; WM_QUIT exits GetMessageW cleanly.
        let posted = unsafe { PostThreadMessageW(handle.thread_id, WM_QUIT, 0, 0) };
        if posted == 0 {
            eprintln!(
                "footnote-launcher: failed to stop hotkey listener: {}",
                std::io::Error::last_os_error()
            );
        }
        if let Some(join) = handle.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn disable_global_hotkey() {}

#[cfg(windows)]
pub(crate) fn cursor_position() -> Option<(i32, i32)> {
    #[repr(C)]
    #[derive(Default)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(pt: *mut Point) -> i32;
    }
    let mut pt = Point::default();
    // SAFETY: `pt` is a valid stack-allocated POINT.
    let ok = unsafe { GetCursorPos(&mut pt) };
    (ok != 0).then_some((pt.x, pt.y))
}

#[cfg(not(windows))]
pub(crate) fn cursor_position() -> Option<(i32, i32)> {
    None
}

pub(crate) static HOTKEY_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(crate) fn set_hotkey_error(err: Option<String>) {
    *HOTKEY_ERROR.lock().unwrap_or_else(|p| p.into_inner()) = err;
}

pub(crate) fn last_hotkey_error() -> Option<String> {
    HOTKEY_ERROR
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

pub(crate) fn parse_hotkey_config(v: &Value) -> (bool, bool, Option<String>) {
    (
        v["value"].as_bool().unwrap_or(false),
        v["locked"].as_bool().unwrap_or(false),
        v["reason"].as_str().map(String::from),
    )
}

pub(crate) const QUICK_PALETTE_HOTKEY_KEY: &str = "launcher.quick_palette_hotkey";

pub(crate) fn read_hotkey_config() -> Result<(bool, bool, Option<String>), String> {
    run_footnote(vec![
        "config".into(),
        "get".into(),
        QUICK_PALETTE_HOTKEY_KEY.into(),
    ])
    .map(|v| parse_hotkey_config(&v))
}

pub(crate) fn set_hotkey_config(enabled: bool) -> Result<Value, String> {
    run_footnote(vec![
        "config".into(),
        "set".into(),
        QUICK_PALETTE_HOTKEY_KEY.into(),
        if enabled { "true" } else { "false" }.into(),
    ])
}

pub(crate) fn read_hotkey_config_with_retry<F>(
    mut fetch: F,
    retry_delay: std::time::Duration,
) -> Result<(bool, bool, Option<String>), String>
where
    F: FnMut() -> Result<(bool, bool, Option<String>), String>,
{
    match fetch() {
        Ok(cfg) => Ok(cfg),
        Err(_) => {
            if !retry_delay.is_zero() {
                std::thread::sleep(retry_delay);
            }
            fetch()
        }
    }
}

pub(crate) fn hotkey_status_json(
    enabled: bool,
    locked: bool,
    reason: Option<String>,
    error: Option<String>,
    unknown: bool,
) -> Value {
    serde_json::json!({
        "enabled": enabled,
        "registered": is_hotkey_registered(),
        "supported": cfg!(windows),
        "shortcut": QUICK_PALETTE_SHORTCUT,
        "locked": locked,
        "reason": reason,
        "error": error,
        "unknown": unknown,
    })
}

pub(crate) fn build_hotkey_status(
    config: Result<(bool, bool, Option<String>), String>,
    last_error: Option<String>,
) -> Value {
    match config {
        Ok((enabled, locked, reason)) => {
            let err = if !enabled || is_hotkey_registered() {
                None
            } else {
                last_error
            };
            hotkey_status_json(enabled, locked, reason, err, false)
        }
        Err(err) => hotkey_status_json(
            false,
            false,
            None,
            Some(format!("Could not read shortcut setting: {err}")),
            true,
        ),
    }
}

#[tauri::command]
pub(crate) async fn get_quick_palette_hotkey(
    window: tauri::WebviewWindow,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(|| {
        let config = read_hotkey_config();
        if matches!(config, Ok((false, _, _))) || is_hotkey_registered() {
            set_hotkey_error(None);
        }
        Ok(build_hotkey_status(config, last_hotkey_error()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn set_quick_palette_hotkey(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = HOTKEY_OPERATION_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if enabled {
            set_hotkey_config(true)?;
            if let Err(err) = enable_global_hotkey(&app) {
                set_hotkey_error(Some(err.clone()));
                if let Err(rb_err) = set_hotkey_config(false) {
                    eprintln!(
                        "footnote-launcher: failed to rollback quick_palette_hotkey: {rb_err}"
                    );
                    return Err(format!("{err} (failed to reset setting: {rb_err})"));
                }
                return Err(err);
            }
            set_hotkey_error(None);
            Ok(hotkey_status_json(true, false, None, None, false))
        } else {
            set_hotkey_config(false)?;
            disable_global_hotkey();
            set_hotkey_error(None);
            Ok(hotkey_status_json(false, false, None, None, false))
        }
    })
    .await
    .map_err(|e| e.to_string())?
}
