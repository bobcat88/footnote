// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::engine::stop_install;
use crate::hotkey::{HOTKEY_OPERATION_LOCK, cursor_position, disable_global_hotkey};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

/// Set before an explicit quit/restart so `RunEvent::ExitRequested` lets the process exit with zero windows open.
pub(crate) static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Set by `restart_app` so `main` spawns a fresh instance (without `--tray`) after the event loop exits.
pub(crate) static RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Last active screen/view in the main window so reopening from the tray restores it.
pub(crate) static LAST_ROUTE: Mutex<Option<String>> = Mutex::new(None);
/// Per-window timestamp of the most recent window-creation request for reopen-to-first-paint instrumentation.
pub(crate) static REOPEN_START: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
/// Timestamp when the Quick Palette window was shown, to avoid spurious focus-loss during WebView2 startup.
pub(crate) static PALETTE_SHOWN_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// Monotonic generation tokens for windows built hidden until `report_ready` (#220).
pub(crate) static NEXT_WINDOW_TOKEN: AtomicU64 = AtomicU64::new(1);
pub(crate) static PENDING_REVEALS: Mutex<Option<HashMap<String, PendingReveal>>> = Mutex::new(None);

pub(crate) const PALETTE_WIDTH: f64 = 640.0;
pub(crate) const PALETTE_HEIGHT: f64 = 460.0;
pub(crate) const PALETTE_BLUR_GRACE: Duration = Duration::from_millis(500);
pub(crate) const READY_FALLBACK_TIMEOUT: Duration = Duration::from_millis(280);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingReveal {
    pub(crate) token: u64,
    pub(crate) size_before: Option<(u32, u32)>,
}

pub(crate) const MAIN_ONLY: &[&str] = &["main"];
pub(crate) const MAIN_OR_PALETTE: &[&str] = &["main", "palette"];
pub(crate) const PALETTE_ONLY: &[&str] = &["palette"];
pub(crate) const ALL_WINDOWS: &[&str] = &["main", "mini", "palette"];

pub(crate) fn window_allowed(label: &str, allowed: &[&str]) -> bool {
    allowed.contains(&label)
}

pub(crate) fn require_window(
    window: &tauri::WebviewWindow,
    allowed: &[&str],
) -> Result<(), String> {
    if window_allowed(window.label(), allowed) {
        Ok(())
    } else {
        Err(format!("not allowed from the {} window", window.label()))
    }
}

/// Docked physical position for the non-movable mini info bubble and the last tray anchor point.
pub(crate) static MINI_DOCK: Mutex<Option<tauri::PhysicalPosition<i32>>> = Mutex::new(None);
pub(crate) static MINI_LAST_SNAP: Mutex<Option<tauri::PhysicalPosition<i32>>> = Mutex::new(None);
pub(crate) static TRAY_ANCHOR: Mutex<Option<(i32, i32)>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BoxRect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: i32,
    pub(crate) h: i32,
}

impl BoxRect {
    pub(crate) fn right(self) -> i32 {
        self.x + self.w
    }
    pub(crate) fn bottom(self) -> i32 {
        self.y + self.h
    }
    pub(crate) fn contains(self, (px, py): (i32, i32)) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

pub(crate) fn clamp_range(val: i32, min: i32, max: i32) -> i32 {
    if max < min { min } else { val.clamp(min, max) }
}

/// Compute physical top-left coordinates for the mini info bubble inside `work`, hugging whichever edge holds the taskbar
/// (inferred from `work` vs `monitor`) and centered near `anchor` along that edge when known.
pub(crate) fn dock_position(
    monitor: BoxRect,
    work: BoxRect,
    win_w: i32,
    win_h: i32,
    anchor: Option<(i32, i32)>,
    scale: f64,
) -> (i32, i32) {
    let gap = (12.0 * scale.max(1.0)).round() as i32;
    let min_x = work.x + gap;
    let max_x = (work.right() - gap - win_w).max(work.x);
    let min_y = work.y + gap;
    let max_y = (work.bottom() - gap - win_h).max(work.y);

    let x_near = anchor.map_or(max_x, |(ax, _)| clamp_range(ax - win_w / 2, min_x, max_x));
    let y_near = anchor.map_or(max_y, |(_, ay)| clamp_range(ay - win_h / 2, min_y, max_y));

    if work.bottom() < monitor.bottom() {
        (x_near, max_y)
    } else if work.y > monitor.y {
        (x_near, min_y)
    } else if work.x > monitor.x {
        (min_x, y_near)
    } else if work.right() < monitor.right() {
        (max_x, y_near)
    } else {
        (x_near, max_y)
    }
}

pub(crate) fn tray_anchor(
    rect: tauri::Rect,
    click: tauri::PhysicalPosition<f64>,
    scale: f64,
) -> (i32, i32) {
    let pos = rect.position.to_physical::<f64>(scale);
    let size = rect.size.to_physical::<u32>(scale);
    if size.width > 0 && size.height > 0 {
        (
            (pos.x + f64::from(size.width) / 2.0).round() as i32,
            (pos.y + f64::from(size.height) / 2.0).round() as i32,
        )
    } else {
        (click.x.round() as i32, click.y.round() as i32)
    }
}

pub(crate) fn monitor_box(m: &tauri::Monitor) -> BoxRect {
    let p = m.position();
    let s = m.size();
    BoxRect {
        x: p.x,
        y: p.y,
        w: i32::try_from(s.width).unwrap_or(i32::MAX),
        h: i32::try_from(s.height).unwrap_or(i32::MAX),
    }
}

pub(crate) fn dock_mini(window: &tauri::WebviewWindow, anchor: Option<(i32, i32)>) {
    let effective_anchor = {
        let mut stored = TRAY_ANCHOR.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pt) = anchor {
            *stored = Some(pt);
        }
        *stored
    };
    let monitor = effective_anchor
        .and_then(|pt| {
            window
                .available_monitors()
                .ok()
                .and_then(|list| list.into_iter().find(|m| monitor_box(m).contains(pt)))
        })
        .or_else(|| window.primary_monitor().ok().flatten())
        .or_else(|| window.current_monitor().ok().flatten());
    let Some(m) = monitor else {
        return;
    };
    let scale = m.scale_factor();
    let mon_rect = monitor_box(&m);
    let wa = m.work_area();
    let work_rect = BoxRect {
        x: wa.position.x,
        y: wa.position.y,
        w: i32::try_from(wa.size.width).unwrap_or(i32::MAX),
        h: i32::try_from(wa.size.height).unwrap_or(i32::MAX),
    };
    let outer = window
        .outer_size()
        .ok()
        .filter(|s| s.width > 0 && s.height > 0);
    let win_w = outer
        .and_then(|s| i32::try_from(s.width).ok())
        .unwrap_or_else(|| (380.0 * scale.max(1.0)).round() as i32);
    let win_h = outer
        .and_then(|s| i32::try_from(s.height).ok())
        .unwrap_or_else(|| (248.0 * scale.max(1.0)).round() as i32);
    let (x, y) = dock_position(mon_rect, work_rect, win_w, win_h, effective_anchor, scale);
    let pos = tauri::PhysicalPosition::new(x, y);
    *MINI_LAST_SNAP.lock().unwrap_or_else(|p| p.into_inner()) = None;
    *MINI_DOCK.lock().unwrap_or_else(|p| p.into_inner()) = Some(pos);
    let _ = window.set_position(tauri::Position::Physical(pos));
}

pub(crate) fn should_snap_mini_moved(
    target: Option<tauri::PhysicalPosition<i32>>,
    pos: tauri::PhysicalPosition<i32>,
    last_snap: &mut Option<tauri::PhysicalPosition<i32>>,
) -> Option<tauri::PhysicalPosition<i32>> {
    let target = target?;
    if pos == target {
        *last_snap = None;
        return None;
    }
    if *last_snap == Some(pos) {
        return None;
    }
    *last_snap = Some(pos);
    Some(target)
}

pub(crate) fn request_quit(app: &tauri::AppHandle) {
    stop_install();
    {
        let _guard = HOTKEY_OPERATION_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        disable_global_hotkey();
    }
    QUIT_REQUESTED.store(true, Ordering::Release);
    app.exit(0);
}

/// Center the Quick Palette horizontally and place it in the upper-middle third of `work`.
pub(crate) fn palette_position(work: BoxRect, win_w: i32, win_h: i32, scale: f64) -> (i32, i32) {
    let margin = (12.0 * scale.max(1.0)).round() as i32;
    let min_x = work.x + margin;
    let max_x = (work.right() - margin - win_w).max(work.x);
    let min_y = work.y + margin;
    let max_y = (work.bottom() - margin - win_h).max(work.y);
    let x = clamp_range(work.x + (work.w - win_w) / 2, min_x, max_x);
    let desired_y = work.y + ((f64::from(work.h) * 0.18).round() as i32);
    let y = clamp_range(desired_y, min_y, max_y);
    (x, y)
}

pub(crate) fn should_dismiss_palette_on_blur(shown_at: Option<Instant>, now: Instant) -> bool {
    shown_at.is_none_or(|t| now.saturating_duration_since(t) >= PALETTE_BLUR_GRACE)
}

pub(crate) fn should_dismiss_palette_event(
    is_visible: bool,
    has_pending_reveal: bool,
    shown_at: Option<Instant>,
    now: Instant,
) -> bool {
    is_visible && !has_pending_reveal && should_dismiss_palette_on_blur(shown_at, now)
}

pub(crate) fn position_palette(window: &tauri::WebviewWindow) {
    let cursor = cursor_position();
    let monitor = cursor
        .and_then(|pt| {
            window
                .available_monitors()
                .ok()
                .and_then(|list| list.into_iter().find(|m| monitor_box(m).contains(pt)))
        })
        .or_else(|| window.primary_monitor().ok().flatten())
        .or_else(|| window.current_monitor().ok().flatten());
    let Some(m) = monitor else {
        return;
    };
    let scale = m.scale_factor();
    let wa = m.work_area();
    let work_rect = BoxRect {
        x: wa.position.x,
        y: wa.position.y,
        w: i32::try_from(wa.size.width).unwrap_or(i32::MAX),
        h: i32::try_from(wa.size.height).unwrap_or(i32::MAX),
    };
    let outer = window
        .outer_size()
        .ok()
        .filter(|s| s.width > 0 && s.height > 0);
    let win_w = outer
        .and_then(|s| i32::try_from(s.width).ok())
        .unwrap_or_else(|| (PALETTE_WIDTH * scale.max(1.0)).round() as i32);
    let win_h = outer
        .and_then(|s| i32::try_from(s.height).ok())
        .unwrap_or_else(|| (PALETTE_HEIGHT * scale.max(1.0)).round() as i32);
    let (x, y) = palette_position(work_rect, win_w, win_h, scale);
    let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
        x, y,
    )));
}

pub(crate) fn should_prevent_exit(quit_requested: bool) -> bool {
    !quit_requested
}

pub(crate) fn sanitize_route(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "overview".into();
    };
    let trimmed = raw
        .trim()
        .trim_start_matches('#')
        .trim_start_matches('/')
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let ok = !trimmed.is_empty()
        && trimmed.len() <= 64
        && !trimmed.contains("..")
        && trimmed.split('/').all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        });
    if ok {
        trimmed.into()
    } else {
        "overview".into()
    }
}

pub(crate) fn resolve_reopen_route(requested: Option<&str>, last: Option<&str>) -> String {
    match requested {
        Some(r) => sanitize_route(Some(r)),
        None => sanitize_route(last),
    }
}

pub(crate) fn main_route_init_script(route: &str) -> String {
    let hash = serde_json::to_string(&format!("#/{}", sanitize_route(Some(route))))
        .unwrap_or_else(|_| "\"#/overview\"".into());
    format!("window.location.hash = {hash};")
}

pub(crate) fn register_pending_reveal_in(
    map: &mut HashMap<String, PendingReveal>,
    label: &str,
    token: u64,
    size_before: Option<(u32, u32)>,
) {
    map.insert(label.to_string(), PendingReveal { token, size_before });
}

pub(crate) fn take_pending_reveal_in(
    map: &mut HashMap<String, PendingReveal>,
    label: &str,
    expected_token: Option<u64>,
) -> Option<PendingReveal> {
    let entry = map.get(label).copied()?;
    if expected_token.is_some_and(|t| entry.token != t) {
        return None;
    }
    map.remove(label)
}

pub(crate) fn should_redock_after_show(
    before: Option<(u32, u32)>,
    after: Option<(u32, u32)>,
) -> bool {
    after.is_some() && before != after
}

pub(crate) fn mini_outer_size(window: &tauri::WebviewWindow) -> Option<(u32, u32)> {
    window
        .outer_size()
        .ok()
        .filter(|s| s.width > 0 && s.height > 0)
        .map(|s| (s.width, s.height))
}

pub(crate) fn has_pending_reveal(label: &str) -> bool {
    PENDING_REVEALS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .is_some_and(|map| map.contains_key(label))
}

pub(crate) fn clear_pending_reveal(label: &str) {
    if let Some(map) = PENDING_REVEALS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_mut()
    {
        map.remove(label);
    }
}

pub(crate) fn destroy_window(app: &tauri::AppHandle, label: &str) {
    clear_pending_reveal(label);
    if let Some(map) = REOPEN_START
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_mut()
    {
        map.remove(label);
    }
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.destroy();
    }
}

#[tauri::command]
pub(crate) fn set_last_route(window: tauri::WebviewWindow, route: String) {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return;
    }
    let clean = sanitize_route(Some(&route));
    *LAST_ROUTE.lock().unwrap_or_else(|p| p.into_inner()) = Some(clean);
}

pub(crate) fn record_reopen_start_in(
    map: &mut HashMap<String, Instant>,
    label: &str,
    now: Instant,
) {
    map.insert(label.to_string(), now);
}

pub(crate) fn take_reopen_start_in(
    map: &mut HashMap<String, Instant>,
    label: &str,
) -> Option<Instant> {
    map.remove(label)
}

pub(crate) fn record_reopen_start(label: &str) {
    let mut guard = REOPEN_START.lock().unwrap_or_else(|p| p.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    record_reopen_start_in(map, label, Instant::now());
}

pub(crate) fn record_reopen_ready(label: &str) -> Option<u64> {
    let start = {
        let mut guard = REOPEN_START.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_mut()
            .and_then(|map| take_reopen_start_in(map, label))
    }?;
    let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(path) = std::env::var_os("FOOTNOTE_BENCH_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            && let Err(err) = writeln!(f, "reopen_first_paint_ms={ms}")
        {
            eprintln!("footnote-launcher: cannot write benchmark log: {err}");
        }
    }
    Some(ms)
}

pub(crate) fn reveal_pending_window(
    app: &tauri::AppHandle,
    label: &str,
    expected_token: Option<u64>,
) -> bool {
    let pending = {
        let mut guard = PENDING_REVEALS.lock().unwrap_or_else(|p| p.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        take_pending_reveal_in(map, label, expected_token)
    };
    let Some(pending) = pending else {
        return false;
    };
    let Some(w) = app.get_webview_window(label) else {
        return false;
    };
    if label == "palette" {
        *PALETTE_SHOWN_AT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    }
    let _ = w.show();
    let _ = w.set_focus();
    if label == "mini" && should_redock_after_show(pending.size_before, mini_outer_size(&w)) {
        #[cfg(windows)]
        if let (Ok(size), Ok(scale)) = (w.outer_size(), w.scale_factor()) {
            round_mini(&w.as_ref().window(), size, scale);
        }
        dock_mini(&w, None);
    }
    true
}

pub(crate) fn schedule_reveal_fallback(
    app: &tauri::AppHandle,
    label: &str,
    size_before: Option<(u32, u32)>,
) {
    let token = NEXT_WINDOW_TOKEN.fetch_add(1, Ordering::Relaxed);
    {
        let mut guard = PENDING_REVEALS.lock().unwrap_or_else(|p| p.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        register_pending_reveal_in(map, label, token, size_before);
    }
    let app_handle = app.clone();
    let label_owned = label.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(READY_FALLBACK_TIMEOUT);
        let app_inner = app_handle.clone();
        let _ = app_handle.run_on_main_thread(move || {
            reveal_pending_window(&app_inner, &label_owned, Some(token));
        });
    });
}

#[tauri::command]
pub(crate) fn report_ready(window: tauri::WebviewWindow) -> Option<u64> {
    let label = window.label().to_string();
    reveal_pending_window(window.app_handle(), &label, None);
    record_reopen_ready(&label)
}

pub(crate) fn show_main_at(app: &tauri::AppHandle, route: Option<&str>) {
    let target_route = {
        let mut slot = LAST_ROUTE.lock().unwrap_or_else(|p| p.into_inner());
        let resolved = resolve_reopen_route(route, slot.as_deref());
        *slot = Some(resolved.clone());
        resolved
    };
    if let Some(w) = app.get_webview_window("main") {
        clear_pending_reveal("main");
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        if route.is_some() {
            let _ = w.emit("footnote-go", &target_route);
        }
        destroy_window(app, "mini");
        destroy_window(app, "palette");
        return;
    }
    record_reopen_start("main");
    if WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .initialization_script(main_route_init_script(&target_route))
        .title("Footnote")
        .inner_size(1440.0, 900.0)
        .min_inner_size(1100.0, 680.0)
        .decorations(false)
        .visible(false)
        .build()
        .is_ok()
    {
        schedule_reveal_fallback(app, "main", None);
        destroy_window(app, "mini");
        destroy_window(app, "palette");
    }
}

pub(crate) fn show_mini_at(app: &tauri::AppHandle, anchor: Option<(i32, i32)>) {
    if let Some(w) = app.get_webview_window("mini") {
        clear_pending_reveal("mini");
        let _ = w.unminimize();
        dock_mini(&w, anchor);
        let size_before = mini_outer_size(&w);
        let _ = w.show();
        #[cfg(windows)]
        if let (Ok(size), Ok(scale)) = (w.outer_size(), w.scale_factor()) {
            round_mini(&w.as_ref().window(), size, scale);
        }
        if should_redock_after_show(size_before, mini_outer_size(&w)) {
            dock_mini(&w, None);
        }
        let _ = w.set_focus();
        destroy_window(app, "main");
        destroy_window(app, "palette");
        return;
    }
    if let Ok(w) = WebviewWindowBuilder::new(app, "mini", WebviewUrl::App("index.html".into()))
        .title("Footnote")
        .inner_size(380.0, 248.0)
        .resizable(false)
        .always_on_top(true)
        .decorations(false)
        .shadow(false)
        .visible(false)
        .skip_taskbar(true)
        .build()
    {
        #[cfg(windows)]
        if let (Ok(size), Ok(scale)) = (w.outer_size(), w.scale_factor()) {
            round_mini(&w.as_ref().window(), size, scale);
        }
        dock_mini(&w, anchor);
        let size_before = mini_outer_size(&w);
        schedule_reveal_fallback(app, "mini", size_before);
        destroy_window(app, "main");
        destroy_window(app, "palette");
    }
}

pub(crate) fn finish_palette_show(
    app: &tauri::AppHandle,
    w: &tauri::WebviewWindow,
    size_before: Option<(u32, u32)>,
) {
    clear_pending_reveal("palette");
    *PALETTE_SHOWN_AT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    let _ = w.show();
    #[cfg(windows)]
    if let (Ok(size), Ok(scale)) = (w.outer_size(), w.scale_factor()) {
        round_mini(&w.as_ref().window(), size, scale);
    }
    if should_redock_after_show(size_before, mini_outer_size(w)) {
        position_palette(w);
    }
    let _ = w.set_focus();
    *PALETTE_SHOWN_AT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    destroy_window(app, "mini");
}

pub(crate) fn show_palette_at(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("palette") {
        let _ = w.unminimize();
        position_palette(&w);
        let size_before = mini_outer_size(&w);
        finish_palette_show(app, &w, size_before);
        return;
    }
    // Stamp before building so an init-time blur event never dismisses the Quick Palette, and show synchronously to
    // preserve Windows foreground activation granted to WM_HOTKEY / tray menu clicks (#250).
    *PALETTE_SHOWN_AT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    record_reopen_start("palette");
    if let Ok(w) = WebviewWindowBuilder::new(app, "palette", WebviewUrl::App("index.html".into()))
        .initialization_script("window.location.hash = \"#/palette\";")
        .title("Footnote Quick Palette")
        .inner_size(PALETTE_WIDTH, PALETTE_HEIGHT)
        .resizable(false)
        .always_on_top(true)
        .decorations(false)
        .shadow(false)
        .visible(false)
        .skip_taskbar(true)
        .build()
    {
        position_palette(&w);
        let size_before = mini_outer_size(&w);
        finish_palette_show(app, &w, size_before);
    }
}

#[cfg(windows)]
pub(crate) fn toggle_palette(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("palette")
        && w.is_visible().unwrap_or(false)
    {
        let _ = w.destroy();
        return;
    }
    show_palette_at(app);
}

pub(crate) fn should_toggle_mini_close(is_visible: bool, has_pending_reveal: bool) -> bool {
    is_visible || has_pending_reveal
}

pub(crate) fn toggle_mini(app: &tauri::AppHandle, anchor: Option<(i32, i32)>) {
    if let Some(w) = app.get_webview_window("mini")
        && should_toggle_mini_close(w.is_visible().unwrap_or(false), has_pending_reveal("mini"))
    {
        destroy_window(app, "mini");
        return;
    }
    show_mini_at(app, anchor);
}

#[tauri::command(async)]
pub(crate) fn show_mini(window: tauri::WebviewWindow, app: tauri::AppHandle) {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || show_mini_at(&app_copy, None));
}

#[tauri::command(async)]
pub(crate) fn show_main(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    route: Option<String>,
) {
    if !window_allowed(window.label(), ALL_WINDOWS) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || show_main_at(&app_copy, route.as_deref()));
}

#[tauri::command(async)]
pub(crate) fn show_palette(window: tauri::WebviewWindow, app: tauri::AppHandle) {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || show_palette_at(&app_copy));
}

#[tauri::command(async)]
pub(crate) fn close_palette(window: tauri::WebviewWindow, app: tauri::AppHandle) {
    if !window_allowed(window.label(), PALETTE_ONLY) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || destroy_window(&app_copy, "palette"));
}

/// Show one of the two windows and destroy the other: one Footnote WebView2 window at a time, zero while in tray.
pub(crate) fn show(app: &tauri::AppHandle, label: &str) {
    if label == "mini" {
        show_mini_at(app, None);
    } else {
        show_main_at(app, None);
    }
}

/// Clip the opaque, frameless mini window to the same radius as its CSS border.
#[cfg(windows)]
pub(crate) fn round_mini(window: &tauri::Window, size: tauri::PhysicalSize<u32>, scale: f64) {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attribute: u32, value: *const u32, size: u32) -> i32;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateRoundRectRgn(x1: i32, y1: i32, x2: i32, y2: i32, w: i32, h: i32) -> isize;
        fn DeleteObject(object: isize) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetWindowRgn(hwnd: isize, region: isize, redraw: i32) -> i32;
    }
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    let Ok(hwnd) = window.hwnd() else { return };
    if size.width == 0 || size.height == 0 {
        return;
    }
    let hwnd = hwnd.0 as isize;
    let diameter = (2.0 * 18.0 * scale).round() as i32; // --r-card in styles.css
    // SAFETY: HWND belongs to this live window. The region is transferred to Windows only on success.
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &DWMWA_COLOR_NONE, 4);
        // GDI's rounded rectangle excludes the bottom and right edges.
        let region = CreateRoundRectRgn(
            0,
            0,
            size.width as i32 + 1,
            size.height as i32 + 1,
            diameter,
            diameter,
        );
        if region != 0 && SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
        }
    }
}

/// `--tray`: start in the tray without opening a window. The installer's Windows startup entry passes it.
pub(crate) fn tray_only(args: &[String]) -> bool {
    args.iter().any(|a| a == "--tray")
}
