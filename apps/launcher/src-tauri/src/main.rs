// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: one-c43199c3ba00503b
// One window to show them all, and in the engine bind them.

//! Footnote One's window. It draws from the `footnote` engine, run as a child process for each read: the window holds no
//! data of its own and can only run the commands in `allowed`: reads, turning a product on or off, and installing a model
//! (the one network step, started by a click, cancellable).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod allowlist;
mod daemon;
mod engine;
mod external;
mod folders;
mod hotkey;
mod memory_capture;
mod source_location;
mod updater;
mod windows;

#[cfg(test)]
pub(crate) use allowlist::allowed;
#[cfg(all(test, windows))]
use engine::windows_engine_on_path;
#[cfg(test)]
use engine::{
    cancellable, daemon_result, decode_engine_output, engine as resolve_current_engine,
    map_spawn_error, resolve_engine_path,
};
pub(crate) use engine::{model_name, plugin_name};
#[cfg(test)]
use external::{
    CODEX_START, is_known_project_path, normalize_windows_outside_target, paths_match, receipt_url,
};
#[cfg(all(test, windows))]
use external::{WindowsSystemTool, resolve_windows_folder_target};
#[cfg(test)]
pub(crate) use folders::allowed_browse_file;
#[cfg(test)]
use folders::browse_folders_at;
pub(crate) use hotkey::{
    HOTKEY_OPERATION_LOCK, enable_global_hotkey, read_hotkey_config, read_hotkey_config_with_retry,
    set_hotkey_error,
};
#[cfg(test)]
use hotkey::{build_hotkey_status, hotkey_error_message};
pub(crate) use memory_capture::ensure_no_symlinks;
#[cfg(all(test, windows))]
use memory_capture::windows_program_data;
#[cfg(test)]
use memory_capture::{
    MAX_SETTINGS_BYTES, build_remember_payload, read_json_object_bounded, read_limited,
    remember_memory_with, resolve_memory_settings_from, utc_date_from_secs,
};
pub(crate) use updater::restart_args;
#[cfg(test)]
use updater::{
    CREATE_NO_WINDOW, INSTALLER_ARGS, INSTALLER_PATH_ENV, LAUNCHER_PATH_ENV,
    build_installer_command_spec, installer_in_updates, prepare_installer_command_spec,
};
#[cfg(windows)]
pub(crate) use windows::round_mini;
#[cfg(test)]
use windows::{
    ALL_WINDOWS, BoxRect, MAIN_ONLY, MAIN_OR_PALETTE, PALETTE_BLUR_GRACE, PALETTE_ONLY,
    READY_FALLBACK_TIMEOUT, dock_position, main_route_init_script, palette_position,
    record_reopen_start_in, register_pending_reveal_in, resolve_reopen_route, sanitize_route,
    should_dismiss_palette_on_blur, should_redock_after_show, should_toggle_mini_close,
    take_pending_reveal_in, take_reopen_start_in, window_allowed,
};
pub(crate) use windows::{
    MINI_DOCK, MINI_LAST_SNAP, PALETTE_SHOWN_AT, QUIT_REQUESTED, RESTART_REQUESTED, destroy_window,
    dock_mini, has_pending_reveal, position_palette, request_quit, should_dismiss_palette_event,
    should_prevent_exit, should_snap_mini_moved, show, show_palette_at, toggle_mini, tray_anchor,
    tray_only,
};

use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tauri::Manager;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

fn main() {
    let mut exit_code = tauri::Builder::default()
        // One Footnote at a time: launching it again (the shortcut, or startup while it runs) opens the running one's window
        // instead of a second tray icon.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !tray_only(&args) {
                show(app, "main");
            }
        }))
        .invoke_handler(tauri::generate_handler![
            engine::footnote,
            engine::cancel_install,
            external::open_support,
            external::open_codex,
            external::open_skill_folder,
            external::open_receipt,
            external::open_project_folder,
            external::open_source_location,
            folders::browse_folders,
            updater::install_update,
            updater::get_update_error,
            updater::dismiss_update_error,
            updater::restart_app,
            windows::show_mini,
            windows::show_main,
            windows::show_palette,
            windows::close_palette,
            hotkey::get_quick_palette_hotkey,
            hotkey::set_quick_palette_hotkey,
            memory_capture::remember_memory,
            windows::set_last_route,
            windows::report_ready
        ])
        // The tray (decided 15 Nov: a compact tray panel plus the full window): a left click toggles the taskbar-docked
        // mini info bubble; the menu opens either window, the Quick Palette, or quits. Quitting is only ever from this menu.
        .setup(|app| {
            let open = MenuItem::with_id(app, "open", "Open Footnote", true, None::<&str>)?;
            let palette = MenuItem::with_id(app, "palette", "Quick Palette", true, None::<&str>)?;
            let mini = MenuItem::with_id(app, "mini", "Mini mode", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit Footnote", true, None::<&str>)?;
            let mut tray = TrayIconBuilder::with_id("footnote")
                .tooltip("Footnote")
                .menu(&Menu::with_items(app, &[&open, &palette, &mini, &quit])?)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show(app, "main"),
                    "palette" => show_palette_at(app),
                    "mini" => show(app, "mini"),
                    "quit" => request_quit(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        position,
                        rect,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        let scale = app
                            .get_webview_window("mini")
                            .and_then(|w| w.scale_factor().ok())
                            .or_else(|| {
                                app.primary_monitor()
                                    .ok()
                                    .flatten()
                                    .map(|m| m.scale_factor())
                            })
                            .unwrap_or(1.0);
                        let anchor = tray_anchor(rect, position, scale);
                        toggle_mini(app, Some(anchor));
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            // Register the global Ctrl+Shift+Space hotkey ONLY if the user explicitly opted in via config.
            let hotkey_app = app.handle().clone();
            std::thread::spawn(move || {
                let _guard = crate::windows::lock_unpoison(&HOTKEY_OPERATION_LOCK);
                match read_hotkey_config_with_retry(
                    read_hotkey_config,
                    std::time::Duration::from_millis(250),
                ) {
                    Ok((enabled, locked, _)) => {
                        if enabled && !locked {
                            match enable_global_hotkey(&hotkey_app) {
                                Ok(()) => set_hotkey_error(None),
                                Err(err) => set_hotkey_error(Some(err)),
                            }
                        }
                    }
                    Err(err) => {
                        set_hotkey_error(Some(format!("Could not read shortcut setting: {err}")));
                    }
                }
            });
            // With `--tray`, no WebView2 window is created at startup.
            if !tray_only(&std::env::args().collect::<Vec<_>>()) {
                show(app.handle(), "main");
            }
            Ok(())
        })
        // Closing a window destroys its WebView2 process; the app stays in the tray until "Quit Footnote". Keep the mini
        // bubble stuck to its taskbar dock position if dragged or when display scaling changes, and release the Quick
        // Palette cleanly back to tray RAM when focus leaves it.
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::Moved(pos) if window.label() == "mini" => {
                if window.is_visible().unwrap_or(false) {
                    let target = *crate::windows::lock_unpoison(&MINI_DOCK);
                    let mut last_snap = crate::windows::lock_unpoison(&MINI_LAST_SNAP);
                    if let Some(snap_to) = should_snap_mini_moved(target, *pos, &mut last_snap) {
                        drop(last_snap);
                        let _ = window.set_position(tauri::Position::Physical(snap_to));
                    }
                }
            }
            tauri::WindowEvent::ScaleFactorChanged {
                scale_factor,
                new_inner_size,
                ..
            } if window.label() == "mini" => {
                // The shadowless window has no non-client frame, so its client and outer sizes match.
                #[cfg(windows)]
                round_mini(window, *new_inner_size, *scale_factor);
                #[cfg(not(windows))]
                let _ = (new_inner_size, scale_factor);
                if let Some(mini) = window.app_handle().get_webview_window("mini") {
                    dock_mini(&mini, None);
                }
            }
            tauri::WindowEvent::ScaleFactorChanged {
                scale_factor,
                new_inner_size,
                ..
            } if window.label() == "palette" => {
                #[cfg(windows)]
                round_mini(window, *new_inner_size, *scale_factor);
                #[cfg(not(windows))]
                let _ = (new_inner_size, scale_factor);
                if let Some(palette) = window.app_handle().get_webview_window("palette") {
                    position_palette(&palette);
                }
            }
            tauri::WindowEvent::Focused(false) if window.label() == "palette" => {
                let shown = *crate::windows::lock_unpoison(&PALETTE_SHOWN_AT);
                let visible = window.is_visible().unwrap_or(false);
                let pending = has_pending_reveal("palette");
                if should_dismiss_palette_event(visible, pending, shown, Instant::now()) {
                    let app = window.app_handle().clone();
                    let _ = window
                        .app_handle()
                        .run_on_main_thread(move || destroy_window(&app, "palette"));
                }
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .unwrap_or_else(|e| {
            eprintln!("could not build the Footnote window: {e}");
            std::process::exit(1);
        })
        .run_return(|_app, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = event
                && should_prevent_exit(QUIT_REQUESTED.load(Ordering::Acquire))
            {
                api.prevent_exit();
            }
        });
    if RESTART_REQUESTED.load(Ordering::Acquire) {
        let result = std::env::current_exe().and_then(|exe| {
            let args = restart_args(&std::env::args_os().collect::<Vec<_>>());
            Command::new(exe).args(args).spawn().map(|_| ())
        });
        exit_code = finalize_restart_exit(exit_code, result);
    }
    std::process::exit(exit_code);
}

fn finalize_restart_exit(exit_code: i32, result: std::io::Result<()>) -> i32 {
    match result {
        Ok(()) => exit_code,
        Err(e) => {
            eprintln!("could not restart Footnote: {e}");
            if exit_code == 0 { 1 } else { exit_code }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BoxRect, CODEX_START, CREATE_NO_WINDOW, INSTALLER_ARGS, INSTALLER_PATH_ENV,
        LAUNCHER_PATH_ENV, PALETTE_BLUR_GRACE, READY_FALLBACK_TIMEOUT, allowed,
        allowed_browse_file, build_installer_command_spec, build_remember_payload, cancellable,
        daemon_result, decode_engine_output, dock_position, hotkey_error_message,
        main_route_init_script, map_spawn_error, normalize_windows_outside_target,
        palette_position, plugin_name, prepare_installer_command_spec, receipt_url,
        register_pending_reveal_in, remember_memory_with, resolve_engine_path,
        resolve_memory_settings_from, resolve_reopen_route, sanitize_route,
        should_dismiss_palette_event, should_dismiss_palette_on_blur, should_prevent_exit,
        should_redock_after_show, take_pending_reveal_in, tray_only, utc_date_from_secs,
    };
    #[cfg(windows)]
    use super::{WindowsSystemTool, resolve_windows_folder_target, windows_engine_on_path};
    use std::time::{Duration, Instant};

    #[test]
    fn map_spawn_error_reports_missing_engine_or_os_message() {
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        assert_eq!(map_spawn_error(missing), "ENGINE_MISSING");
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied");
        assert_eq!(map_spawn_error(denied), "access denied");
    }

    #[cfg(windows)]
    fn exit_status(code: u32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code)
    }

    #[cfg(unix)]
    fn exit_status(code: u32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw((code as i32) << 8)
    }

    fn engine_output(code: u32, stdout: &str, stderr: &str) -> std::process::Output {
        std::process::Output {
            status: exit_status(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn decode_engine_output_returns_json_error_field_or_stderr() {
        assert_eq!(
            decode_engine_output(&engine_output(0, r#"{"ok":true}"#, "")),
            Ok(serde_json::json!({"ok": true}))
        );
        assert_eq!(
            decode_engine_output(&engine_output(0, r#"{"error":"bad key"}"#, "noise")),
            Err("bad key".to_string())
        );
        assert_eq!(
            decode_engine_output(&engine_output(2, r#"{"ok":true}"#, "  failed hard \n")),
            Err("failed hard".to_string())
        );
        assert_eq!(
            decode_engine_output(&engine_output(0, "not json", "\n parse trouble ")),
            Err("parse trouble".to_string())
        );
    }

    #[test]
    fn codex_start_quotes_the_window_title() {
        // Unquoted, `start Codex codex` runs `Codex` with the argument `codex`, a first prompt (#631).
        assert_eq!(CODEX_START, "start \"Codex\"");
    }

    #[test]
    fn daemon_reply_that_is_not_json_is_an_error_not_a_respawn() {
        use crate::daemon::Reply;
        assert_eq!(
            daemon_result(Reply::Output(r#"{"ok":true}"#.into())),
            Ok(serde_json::json!({"ok": true}))
        );
        assert_eq!(
            daemon_result(Reply::Output(r#"{"error":"bad"}"#.into())),
            Err("bad".to_string())
        );
        assert_eq!(
            daemon_result(Reply::Error("e".into())),
            Err("e".to_string())
        );
        assert!(daemon_result(Reply::Output("not json".into())).is_err());
    }

    #[test]
    fn mini_docks_to_taskbar_work_area_on_every_edge() {
        let mon = BoxRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let bottom_work = BoxRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1032,
        };
        assert_eq!(
            dock_position(mon, bottom_work, 380, 248, None, 1.0),
            (1528, 772)
        );
        assert_eq!(
            dock_position(mon, bottom_work, 380, 248, Some((1760, 1056)), 1.0),
            (1528, 772)
        );
        assert_eq!(
            dock_position(mon, bottom_work, 380, 248, Some((1400, 1056)), 1.0),
            (1210, 772)
        );
        assert_eq!(
            dock_position(mon, bottom_work, 380, 248, Some((2, 1056)), 1.0),
            (12, 772)
        );

        let top_work = BoxRect {
            x: 0,
            y: 48,
            w: 1920,
            h: 1032,
        };
        assert_eq!(
            dock_position(mon, top_work, 380, 248, Some((1700, 24)), 1.0),
            (1510, 60)
        );

        let left_work = BoxRect {
            x: 64,
            y: 0,
            w: 1856,
            h: 1080,
        };
        assert_eq!(
            dock_position(mon, left_work, 380, 248, Some((32, 900)), 1.0),
            (76, 776)
        );

        let right_work = BoxRect {
            x: 0,
            y: 0,
            w: 1856,
            h: 1080,
        };
        assert_eq!(
            dock_position(mon, right_work, 380, 248, Some((1888, 900)), 1.0),
            (1464, 776)
        );

        assert_eq!(
            dock_position(mon, mon, 380, 248, Some((1750, 1070)), 1.0),
            (1528, 820)
        );

        let hidpi_mon = BoxRect {
            x: 0,
            y: 0,
            w: 2880,
            h: 1620,
        };
        let hidpi_work = BoxRect {
            x: 0,
            y: 0,
            w: 2880,
            h: 1548,
        };
        assert_eq!(
            dock_position(hidpi_mon, hidpi_work, 570, 372, None, 1.5),
            (2292, 1158)
        );
    }

    /// #472: only `BENCHMARKS.md` (with optional lowercase section anchor) opens, and only on the project's site.
    #[test]
    fn only_measurement_reports_open_as_receipts() {
        assert_eq!(
            receipt_url("BENCHMARKS.md").as_deref(),
            Some("https://gitlab.com/johanproust/footnote/-/blob/main/BENCHMARKS.md")
        );
        assert_eq!(
            receipt_url("BENCHMARKS.md#embedding-model-comparison").as_deref(),
            Some(
                "https://gitlab.com/johanproust/footnote/-/blob/main/BENCHMARKS.md#embedding-model-comparison"
            )
        );
        for bad in [
            "BENCHMARKS.md#",
            "BENCHMARKS.md#../x",
            "BENCHMARKS.md?y=1",
            "bench/report.md",
            "docs/x.md",
            "https://example.com/BENCHMARKS.md",
            "",
        ] {
            assert!(receipt_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn tray_flag_starts_without_a_window() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(tray_only(&args(&["footnote-launcher.exe", "--tray"])));
        assert!(!tray_only(&args(&["footnote-launcher.exe"])));
        assert!(!tray_only(&args(&["footnote-launcher.exe", "--trayx"])));
    }

    #[test]
    fn exit_is_prevented_until_quit_is_requested() {
        assert!(should_prevent_exit(false));
        assert!(!should_prevent_exit(true));
    }

    #[test]
    fn route_sanitization_and_reopen_resolution() {
        assert_eq!(sanitize_route(None), "overview");
        assert_eq!(sanitize_route(Some("")), "overview");
        assert_eq!(sanitize_route(Some("#/memory")), "memory");
        assert_eq!(sanitize_route(Some("/code/symbol?mock=1")), "code/symbol");
        assert_eq!(sanitize_route(Some("../secret")), "overview");
        assert_eq!(sanitize_route(Some("a//b")), "overview");
        assert_eq!(resolve_reopen_route(None, None), "overview");
        assert_eq!(resolve_reopen_route(None, Some("library")), "library");
        assert_eq!(
            resolve_reopen_route(Some("usage"), Some("library")),
            "usage"
        );
        assert_eq!(
            main_route_init_script("code/symbol"),
            "window.location.hash = \"#/code/symbol\";"
        );
    }

    pub(crate) fn ok(a: &str) -> bool {
        allowed(&a.split(' ').map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn plugin_commands_pass_only_with_plain_ids_and_local_files() {
        assert!(ok("plugins list") && ok("plugins verify") && ok("plugins verify gpu-vulkan"));
        assert!(ok("plugins install gpu-vulkan") && ok("plugins install gpu-vulkan --yes"));
        assert!(ok(
            "plugins install gpu-vulkan --yes --from D:/offline/ggml-vulkan.dll"
        ));
        assert!(ok(
            "plugins install gpu-vulkan --yes --from D:/offline/ggml-vulkan.dll --sig D:/offline/ggml-vulkan.dll.sig"
        ));
        assert!(ok("plugins remove gpu-vulkan") && ok("plugins remove my_plugin2"));
        assert!(ok("plugins upgrade") && ok("plugins upgrade --yes"));
        // Bad ids: options, dot-led names, traversal, separators, upper case, too long, empty.
        for id in [
            "--yes",
            "-x",
            ".hidden",
            "../gpu",
            "a/b",
            r"a\b",
            "GPU",
            "gpu.vulkan",
            "a b",
            "",
        ] {
            let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert!(!allowed(&args(&["plugins", "install", id])), "{id}");
            assert!(!allowed(&args(&["plugins", "remove", id])), "{id}");
            assert!(!allowed(&args(&["plugins", "verify", id])), "{id}");
        }
        assert!(!plugin_name(&"a".repeat(65)) && plugin_name(&"a".repeat(64)));
        // Wrong shapes: missing subcommand, extra flags, reordered flags, `--sig` without `--from`, URLs.
        assert!(
            !ok("plugins")
                && !ok("plugins status")
                && !ok("plugins install")
                && !ok("plugins install gpu-vulkan --yes extra")
                && !ok("plugins install gpu-vulkan --from D:/x.dll")
                && !ok("plugins install gpu-vulkan --from D:/x.dll --yes")
                && !ok("plugins install gpu-vulkan --yes --sig D:/x.dll.sig")
                && !ok("plugins install gpu-vulkan --yes --from https://example.com/x.dll")
                && !ok(
                    "plugins install gpu-vulkan --yes --from D:/x.dll --sig https://example.com/x.sig"
                )
                && !ok("plugins install gpu-vulkan --yes --from --sig")
                && !ok("plugins remove gpu-vulkan --yes")
                && !ok("plugins verify gpu-vulkan extra")
                && !ok("plugins upgrade --yes extra")
                && !ok("plugins upgrade gpu-vulkan")
                && !ok("plugins list --all")
        );
        let c = |a: &str| cancellable(&a.split(' ').map(String::from).collect::<Vec<_>>());
        assert!(
            c("plugins install gpu-vulkan --yes")
                && c("plugins install gpu-vulkan --yes --from D:/x.dll")
                && c("plugins upgrade --yes")
                && c("models install jina-v5-nano")
                && c("gpu enable")
                && !c("plugins install gpu-vulkan")
                && !c("plugins upgrade")
                && !c("plugins remove gpu-vulkan")
                && !c("plugins verify")
                && !c("gpu disable")
        );
    }

    #[test]
    fn browse_file_allows_plugin_binaries_and_signatures() {
        let exts: Vec<String> = ["dll", "so", "dylib", "sig"].map(String::from).to_vec();
        for f in [
            "D:/p/ggml-vulkan.dll",
            "/p/libggml.so",
            "/p/libggml.DYLIB",
            "D:/p/ggml-vulkan.dll.sig",
        ] {
            assert!(
                allowed_browse_file(std::path::Path::new(f), None, Some(&exts)),
                "{f}"
            );
        }
        for f in ["D:/p/run.exe", "D:/p/readme.txt", "D:/p/noext"] {
            assert!(
                !allowed_browse_file(std::path::Path::new(f), None, Some(&exts)),
                "{f}"
            );
        }
        let bad: Vec<String> = ["exe", "ps1", "bat"].map(String::from).to_vec();
        assert!(!allowed_browse_file(
            std::path::Path::new("D:/p/run.exe"),
            None,
            Some(&bad)
        ));
        assert!(!allowed_browse_file(
            std::path::Path::new("D:/p/ggml.dll"),
            Some(true),
            None
        ));
    }

    /// #312: the Memory screen's health line and its lifetimes, and nothing around them.
    #[test]
    fn memory_health_commands_pass_and_nothing_else() {
        assert!(ok("memory health") && ok("memory health --last"));
        assert!(
            !ok("memory health --dry-run") && !ok("memory health --handoff-ttl 1") && !ok("memory")
        );
        assert!(
            ok("config set memory.handoff_ttl_hours 48")
                && ok("config set memory.handoff_ttl_hours 8760")
                && !ok("config set memory.handoff_ttl_hours 0")
                && !ok("config set memory.handoff_ttl_hours 8761")
                && !ok("config set memory.handoff_ttl_hours soon")
                && ok("config set memory.session_ttl_days 14")
                && ok("config set memory.session_ttl_days 365")
                && !ok("config set memory.session_ttl_days 0")
                && !ok("config set memory.session_ttl_days 366")
        );
    }

    /// #457: the Skills screen's reads and writes, and nothing around them.
    #[test]
    fn skill_review_commands_pass_and_nothing_else() {
        assert!(ok("options") && ok("memory-review") && ok("skills list") && ok("skills sync"));
        assert!(
            ok("config set memory.skill_rewrite true")
                && ok("config set memory.skill_rewrite false")
                && ok("config set memory.skills true")
                && ok("config set memory.skills false")
                && !ok("config set memory.skill_trial_uses 2")
                && !ok("skills sync --all")
                && !ok("skills index C:/tmp")
        );
        assert!(
            ok("skills approve css-transitions")
                && ok("skills reject css-transitions --project atlas-api")
                && ok("skills diff css-transitions")
                && ok("skills diff css-transitions --project atlas-api")
                && ok("skills approve plugin:name")
        );
        assert!(
            !ok("skills approve --project x")
                && !ok("skills reject a --project --force")
                && !ok("skills revise a")
                && !ok("skills drop a")
                && !ok("skills approve a b")
                && !ok("skills diff --project x")
                && !ok("memory-review --limit 5")
                && !ok("options --set")
        );
    }

    #[test]
    fn quick_palette_config_and_positioning_rules() {
        assert!(ok("config get launcher.quick_palette_hotkey"));
        assert!(ok("config set launcher.quick_palette_hotkey true"));
        assert!(ok("config set launcher.quick_palette_hotkey false"));
        assert!(!ok("config set launcher.quick_palette_hotkey maybe"));
        assert!(ok("config get launcher.update_check"));
        assert!(ok("config set launcher.update_check true"));
        assert!(ok("config set launcher.update_check false"));
        assert!(!ok("config set launcher.update_check maybe"));
        assert!(!ok("config get memory.enabled"));

        let work = BoxRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1032,
        };
        assert_eq!(palette_position(work, 640, 460, 1.0), (640, 186));

        let small = BoxRect {
            x: 100,
            y: 50,
            w: 700,
            h: 500,
        };
        let (sx, sy) = palette_position(small, 640, 460, 1.0);
        assert!(sx >= small.x && sx + 640 <= small.right());
        assert!(sy >= small.y && sy + 460 <= small.bottom());

        let now = Instant::now();
        assert!(!should_dismiss_palette_on_blur(Some(now), now));
        assert!(!should_dismiss_palette_on_blur(
            Some(now),
            now + Duration::from_millis(400)
        ));
        assert!(should_dismiss_palette_on_blur(
            Some(now),
            now + Duration::from_millis(550)
        ));
        assert!(should_dismiss_palette_on_blur(None, now));
        assert!(hotkey_error_message(1409).contains("already used"));
        assert!(hotkey_error_message(5).contains("error 5"));
    }

    #[test]
    fn hotkey_status_reports_failed_registration_and_unknown_config() {
        let failed_reg =
            super::build_hotkey_status(Ok((true, false, None)), Some(hotkey_error_message(1409)));
        assert_eq!(failed_reg["enabled"], true);
        assert_eq!(failed_reg["registered"], false);
        assert_eq!(failed_reg["unknown"], false);
        assert!(
            failed_reg["error"]
                .as_str()
                .unwrap_or("")
                .contains("already used")
        );

        let unknown = super::build_hotkey_status(Err("engine missing".into()), None);
        assert_eq!(unknown["enabled"], false);
        assert_eq!(unknown["locked"], false);
        assert_eq!(unknown["unknown"], true);
        assert!(
            unknown["error"]
                .as_str()
                .unwrap_or("")
                .contains("Could not read shortcut setting")
        );

        let mut attempts = 0;
        let retried = super::read_hotkey_config_with_retry(
            || {
                attempts += 1;
                if attempts == 1 {
                    Err("transient".into())
                } else {
                    Ok((true, false, None))
                }
            },
            std::time::Duration::ZERO,
        );
        assert_eq!(attempts, 2);
        assert_eq!(retried, Ok((true, false, None)));
    }

    #[test]
    fn remember_payload_validation_and_utc_date_formatting() {
        assert_eq!(utc_date_from_secs(0), "1970-01-01");
        assert_eq!(utc_date_from_secs(951_782_400), "2000-02-29");
        assert_eq!(utc_date_from_secs(1_795_564_800), "2026-11-25");

        let (json, project) = build_remember_payload(
            "Keep cursor pagination",
            "atlas-api",
            "fact",
            &["api".into(), "api".into()],
            "2026-11-25",
        )
        .unwrap();
        assert_eq!(project.as_deref(), Some("atlas-api"));
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["text"], "Keep cursor pagination");
        assert_eq!(parsed[0]["scope"], "atlas-api");
        assert_eq!(parsed[0]["kind"], "fact");
        assert_eq!(parsed[0]["observed_at"], "2026-11-25");
        assert_eq!(parsed[0]["tags"], serde_json::json!(["api"]));

        let (_, global_proj) =
            build_remember_payload("Small PRs", "user", "preference", &[], "2026-11-25").unwrap();
        assert!(global_proj.is_none());

        assert!(build_remember_payload("   ", "global", "fact", &[], "2026-11-25").is_err());
        assert!(build_remember_payload("hi", "--bad", "fact", &[], "2026-11-25").is_err());
        assert!(build_remember_payload("hi", "global", "unknown", &[], "2026-11-25").is_err());
        assert!(
            build_remember_payload("hi", "global", "fact", &["bad\ntag".into()], "2026-11-25")
                .is_err()
        );
    }

    struct TempTestDir(std::path::PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "footnote-launcher-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create test temp dir");
            Self(dir)
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn settings_loader_rejects_an_ntfs_junction_ancestor() {
        let tmp = TempTestDir::new("junction");
        let real = tmp.0.join("real");
        std::fs::create_dir_all(&real).expect("create real dir");
        std::fs::write(real.join("memory.json"), b"{}").expect("write settings");
        let junction = tmp.0.join("junction");
        // cmd reads `/x` as a switch, so hand it backslash paths only.
        let back = |p: &std::path::Path| p.to_string_lossy().replace('/', "\\");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", &back(&junction), &back(&real)])
            .output()
            .expect("run mklink");
        assert!(status.status.success(), "mklink /J failed: {status:?}");
        let through = junction.join("memory.json");
        let err =
            super::ensure_no_symlinks(&through).expect_err("junction ancestor must be rejected");
        assert!(
            err.contains("must not traverse a symlink or junction"),
            "{err}"
        );
        let err = super::read_json_object_bounded(&through).expect_err("junction must be rejected");
        assert!(
            err.contains("must not traverse a symlink or junction"),
            "{err}"
        );
        // Remove the junction itself, never its target.
        std::fs::remove_dir(&junction).expect("remove junction");
    }

    struct CountingReader {
        left: usize,
        served: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl std::io::Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.left).min(64 * 1024);
            buf[..n].fill(b' ');
            self.left -= n;
            self.served.set(self.served.get() + n);
            Ok(n)
        }
    }

    #[test]
    fn read_limited_stops_one_byte_past_the_limit() {
        let served = std::rc::Rc::new(std::cell::Cell::new(0));
        let reader = CountingReader {
            left: super::MAX_SETTINGS_BYTES * 8,
            served: served.clone(),
        };
        let bytes = super::read_limited(reader, super::MAX_SETTINGS_BYTES).expect("read");
        assert_eq!(bytes.len(), super::MAX_SETTINGS_BYTES + 1);
        assert!(
            served.get() <= super::MAX_SETTINGS_BYTES + 1,
            "read {} bytes from the source",
            served.get()
        );
    }

    #[test]
    fn settings_loader_rejects_an_oversized_file() {
        let tmp = TempTestDir::new("oversize");
        let path = tmp.0.join("memory.json");
        std::fs::write(&path, vec![b' '; super::MAX_SETTINGS_BYTES + 1]).expect("write big file");
        let err = super::read_json_object_bounded(&path).expect_err("oversized file rejected");
        assert!(err.contains("exceeds size limit"), "{err}");
        std::fs::write(&path, b"{}").expect("write small file");
        assert!(
            super::read_json_object_bounded(&path)
                .expect("small ok")
                .is_some()
        );
    }

    #[test]
    fn code_commands_validate_root_with_local_path() {
        let arms = |root: &str| -> [Vec<String>; 5] {
            [
                vec!["code".into(), "lookup".into(), "--root".into(), root.into()],
                vec!["code-map".into(), "--root".into(), root.into()],
                vec![
                    "code-impact".into(),
                    "lookup".into(),
                    "--root".into(),
                    root.into(),
                ],
                vec![
                    "code-map".into(),
                    "--root".into(),
                    root.into(),
                    "--depth".into(),
                    "2".into(),
                ],
                vec![
                    "code-map".into(),
                    "--root".into(),
                    root.into(),
                    "--block".into(),
                    "src".into(),
                ],
            ]
        };

        for valid in [
            "D:/p",
            r"C:\Users\Alice\My Project",
            "/home/alice/repo",
            ".",
        ] {
            for args in arms(valid) {
                assert!(
                    allowed(&args),
                    "expected valid --root `{valid}` in {args:?}"
                );
            }
        }

        let too_long = "a".repeat(1025);
        for invalid in [
            "",
            "-x",
            "--help",
            "D:/p\0evil",
            "D:/p\nevil",
            "D:/p\revil",
            "D:/p\tevil",
            "http://evil.example/repo",
            "https://evil.example/repo",
            "file:///etc/passwd",
            too_long.as_str(),
        ] {
            for args in arms(invalid) {
                assert!(
                    !allowed(&args),
                    "expected invalid --root `{invalid:?}` to be rejected in {args:?}"
                );
            }
        }
    }

    #[test]
    fn installer_command_spec_uses_env_vars_for_tricky_paths() {
        let base = std::env::temp_dir().join("footnote-spec-test");
        let tricky_cases = [
            ("%TEMP%", "dir-%TEMP%"),
            ("a&b", "dir-a&b"),
            ("a^b", "dir-a^b"),
            ("a!b", "dir-a!b"),
            ("a'b", "dir-a'b"),
            ("a\"b", "dir-a\"b"),
            ("dir with spaces", "other with spaces"),
            (
                "%TEMP% a&b a^b a!b a'b a\"b spaces",
                "%LOCALAPPDATA% & ^ ! ' \" spaces",
            ),
        ];

        for (installer_seg, launcher_seg) in tricky_cases {
            let installer = base
                .join(installer_seg)
                .join("Footnote-Setup-1.0.0-x64.exe");
            let launcher = base.join(launcher_seg).join("footnote-launcher.exe");
            let spec = build_installer_command_spec(&installer, &launcher)
                .expect("tricky absolute paths should build command spec");

            assert!(spec.program.is_absolute());
            assert_eq!(
                spec.args.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
                INSTALLER_ARGS
            );
            assert_eq!(spec.creation_flags, CREATE_NO_WINDOW);
            assert_eq!(
                spec.env.as_slice(),
                &[
                    (INSTALLER_PATH_ENV, installer.clone()),
                    (LAUNCHER_PATH_ENV, launcher.clone()),
                ]
            );
            let installer_str = installer.to_str().unwrap();
            let launcher_str = launcher.to_str().unwrap();
            for arg in &spec.args {
                assert!(!arg.contains(installer_str));
                assert!(!arg.contains(launcher_str));
                assert!(!arg.contains(installer_seg));
                assert!(!arg.contains(launcher_seg));
            }
        }

        let valid_abs = base.join("Footnote-Setup-1.0.0-x64.exe");
        let bad_paths = [
            std::path::PathBuf::from(""),
            std::path::PathBuf::from("relative/Footnote-Setup.exe"),
            base.join("..").join("Footnote-Setup.exe"),
            std::path::PathBuf::from(format!("{}/bad\0.exe", base.display())),
            std::path::PathBuf::from(format!("{}/bad\n.exe", base.display())),
            std::path::PathBuf::from(format!("{}/bad\r.exe", base.display())),
        ];
        for bad in &bad_paths {
            assert!(
                build_installer_command_spec(bad, &valid_abs).is_err(),
                "expected bad installer path `{}` to fail",
                bad.display()
            );
            assert!(
                build_installer_command_spec(&valid_abs, bad).is_err(),
                "expected bad launcher path `{}` to fail",
                bad.display()
            );
        }
    }

    #[test]
    fn prepare_installer_command_spec_validates_real_files_and_rejects_links() {
        let root = TempTestDir::new("installer");
        let tricky_dir = root.0.join("%TEMP% a&b a^b a!b a'b spaces");
        std::fs::create_dir_all(&tricky_dir).expect("create tricky dir");

        let installer = tricky_dir.join("Footnote-Setup-1.0.0-x64.exe");
        let launcher = tricky_dir.join("footnote-launcher.exe");
        std::fs::write(&installer, b"installer").expect("write installer");
        std::fs::write(&launcher, b"launcher").expect("write launcher");

        let spec = prepare_installer_command_spec(&installer, &launcher)
            .expect("real regular files in tricky dir should succeed");
        assert!(spec.program.is_absolute());
        assert_eq!(
            spec.env.as_slice(),
            &[
                (INSTALLER_PATH_ENV, installer.clone()),
                (LAUNCHER_PATH_ENV, launcher.clone()),
            ]
        );

        let missing = tricky_dir.join("missing.exe");
        assert!(prepare_installer_command_spec(&missing, &launcher).is_err());
        assert!(prepare_installer_command_spec(&installer, &missing).is_err());
        assert!(prepare_installer_command_spec(&tricky_dir, &launcher).is_err());
        assert!(prepare_installer_command_spec(&installer, &tricky_dir).is_err());
        assert!(
            prepare_installer_command_spec(
                std::path::Path::new("Footnote-Setup-1.0.0-x64.exe"),
                &launcher
            )
            .is_err()
        );
        let nul_path = std::path::PathBuf::from(format!("{}/bad\0.exe", tricky_dir.display()));
        assert!(prepare_installer_command_spec(&nul_path, &launcher).is_err());

        #[cfg(unix)]
        {
            let file_link = root.0.join("installer-link.exe");
            std::os::unix::fs::symlink(&installer, &file_link).expect("create file symlink");
            assert!(prepare_installer_command_spec(&file_link, &launcher).is_err());
            assert!(prepare_installer_command_spec(&installer, &file_link).is_err());

            let dir_link = root.0.join("dir-link");
            std::os::unix::fs::symlink(&tricky_dir, &dir_link).expect("create dir symlink");
            let linked_installer = dir_link.join("Footnote-Setup-1.0.0-x64.exe");
            let linked_launcher = dir_link.join("footnote-launcher.exe");
            assert!(prepare_installer_command_spec(&linked_installer, &launcher).is_err());
            assert!(prepare_installer_command_spec(&installer, &linked_launcher).is_err());
        }

        #[cfg(windows)]
        {
            let junction_dir = root.0.join("junction-dir");
            let status = std::process::Command::new(WindowsSystemTool::Cmd.resolve().unwrap())
                .args(["/C", "mklink", "/J"])
                .arg(&junction_dir)
                .arg(&tricky_dir)
                .status()
                .expect("run mklink /J");
            assert!(status.success(), "mklink /J failed");
            let junction_installer = junction_dir.join("Footnote-Setup-1.0.0-x64.exe");
            let junction_launcher = junction_dir.join("footnote-launcher.exe");
            assert!(prepare_installer_command_spec(&junction_installer, &launcher).is_err());
            assert!(prepare_installer_command_spec(&installer, &junction_launcher).is_err());
            let _ = std::fs::remove_dir(&junction_dir);

            let file_link = root.0.join("installer-link.exe");
            if std::os::windows::fs::symlink_file(&installer, &file_link).is_ok() {
                assert!(prepare_installer_command_spec(&file_link, &launcher).is_err());
                assert!(prepare_installer_command_spec(&installer, &file_link).is_err());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_system_tools_resolve_under_system_root() {
        use std::path::PathBuf;

        let root = PathBuf::from(std::env::var_os("SystemRoot").expect("Windows system root"));
        let launcher = std::env::current_exe().unwrap();
        let installer = launcher.with_file_name("Footnote-Setup-1.0.0-x64.exe");
        let spec = build_installer_command_spec(&installer, &launcher).unwrap();
        for (program, relative) in [
            (
                WindowsSystemTool::Explorer.resolve().unwrap(),
                "explorer.exe",
            ),
            (
                WindowsSystemTool::Cmd.resolve().unwrap(),
                r"System32\cmd.exe",
            ),
            (
                spec.program,
                r"System32\WindowsPowerShell\v1.0\powershell.exe",
            ),
        ] {
            assert!(program.is_absolute());
            assert_eq!(
                program.canonicalize().unwrap(),
                root.join(relative).canonicalize().unwrap()
            );
        }
    }

    #[test]
    fn windows_outside_target_normalizes_local_paths_and_preserves_urls() {
        let norm = |s: &str| normalize_windows_outside_target(std::ffi::OsStr::new(s));
        assert_eq!(norm("D:/work/repo"), r"D:\work\repo");
        assert_eq!(
            norm("C:/Users/Alice/.footnote/skills/my-skill"),
            r"C:\Users\Alice\.footnote\skills\my-skill"
        );
        assert_eq!(norm("//server/share/repo"), r"\\server\share\repo");
        assert_eq!(norm(r"\\?\D:\work\repo"), r"D:\work\repo");
        assert_eq!(norm(r"\\?\D:/work/repo"), r"D:\work\repo");
        assert_eq!(norm(r"\\?\UNC\server\share\repo"), r"\\server\share\repo");
        assert_eq!(norm("C:/folder/with:colon"), r"C:\folder\with:colon");

        for url in [
            "https://gitlab.com/johanproust/footnote/-/issues/new",
            "https://gitlab.com/johanproust/footnote/-/releases/permalink/latest",
            "https://gitlab.com/johanproust/footnote/-/blob/main/BENCHMARKS.md#embedding-model-comparison",
            "http://localhost:3000/docs/intro",
            "mailto:johan.velocity.lab@pm.me?subject=Footnote",
        ] {
            assert_eq!(norm(url), url, "URL should remain untouched: {url}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_folder_target_resolves_forward_slash_dir_without_verbatim_prefix() {
        let root = TempTestDir::new("open-folder");
        let sub = root.0.join("nested-project");
        std::fs::create_dir_all(&sub).expect("create nested dir");

        let forward = sub.to_string_lossy().replace('\\', "/");
        assert!(forward.contains('/'));

        let resolved = resolve_windows_folder_target(std::path::Path::new(&forward));
        let resolved_str = resolved.to_str().expect("valid UTF-8");
        assert!(
            !resolved_str.contains('/'),
            "unexpected '/': {resolved_str}"
        );
        assert!(
            !resolved_str.starts_with(r"\\?\"),
            "verbatim prefix should be stripped: {resolved_str}"
        );
        assert!(resolved_str.contains('\\'), "expected '\\': {resolved_str}");
        assert!(std::path::Path::new(resolved_str).is_dir());
    }

    #[test]
    fn engine_path_resolution_caches_oncelock_and_honors_footnote_bin_override() {
        let root = TempTestDir::new("engine-path");
        let beside_dir = root.0.join("app");
        let local_app_data = root.0.join("local");
        let installed_dir = local_app_data.join("Programs").join("footnote");
        std::fs::create_dir_all(&beside_dir).unwrap();
        std::fs::create_dir_all(&installed_dir).unwrap();

        let installed_bin = installed_dir.join("footnote.exe");
        std::fs::write(&installed_bin, b"installed").unwrap();
        assert_eq!(
            resolve_engine_path(
                "footnote.exe",
                Some(beside_dir.join("footnote.exe")),
                Some(local_app_data.clone()),
                true,
            ),
            Some(installed_bin)
        );

        let beside_bin = beside_dir.join("footnote.exe");
        std::fs::write(&beside_bin, b"beside").unwrap();
        assert_eq!(
            resolve_engine_path(
                "footnote.exe",
                Some(beside_bin.clone()),
                Some(local_app_data.clone()),
                true,
            ),
            Some(beside_bin)
        );

        let missing = root.0.join("none");
        assert_eq!(
            resolve_engine_path(
                "footnote.exe",
                Some(missing.join("footnote.exe")),
                None,
                true
            ),
            None
        );

        // Unix still delegates PATH lookup to the OS.
        assert_eq!(
            resolve_engine_path(
                "footnote",
                Some(missing.join("footnote")),
                Some(local_app_data),
                false,
            ),
            Some(std::path::PathBuf::from("footnote"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_engine_path_skips_current_and_relative_directories() {
        use std::path::Path;

        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_str().unwrap();
        let exe_dir = exe.parent().unwrap();
        let paths =
            std::env::join_paths([Path::new(""), std::path::Path::new("."), exe_dir]).unwrap();
        assert_eq!(windows_engine_on_path(name, &paths, exe_dir), None);

        let cwd = TempTestDir::new("engine-search-cwd");
        assert_eq!(
            windows_engine_on_path(name, &paths, &cwd.0),
            Some(exe.canonicalize().unwrap())
        );
    }

    #[test]
    fn empty_environment_overrides_are_unset_in_child() {
        if std::env::var_os("FOOTNOTE_TEST_EMPTY_ENV").is_some() {
            assert_ne!(
                super::resolve_current_engine(),
                std::env::current_dir().ok()
            );
            assert_ne!(super::daemon::state_dir(), Some(std::path::PathBuf::new()));
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::empty_environment_overrides_are_unset_in_child",
            ])
            .env("FOOTNOTE_TEST_EMPTY_ENV", "1")
            .env("FOOTNOTE_BIN", "")
            .env("FOOTNOTE_STATE_DIR", "")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn installer_requires_the_actual_state_updates_directory() {
        let root = TempTestDir::new("installer-location");
        let state = root.0.join("state");
        let correct = state.join("updates");
        let wrong = root.0.join("other").join("updates");
        std::fs::create_dir_all(&correct).unwrap();
        std::fs::create_dir_all(&wrong).unwrap();
        assert!(super::installer_in_updates(
            &correct.join("setup.exe"),
            &state
        ));
        assert!(!super::installer_in_updates(
            &wrong.join("setup.exe"),
            &state
        ));
    }

    #[test]
    fn security_policy_rejects_malformed_options() {
        let root = TempTestDir::new("bad-policy");
        let policy = root.0.join("policy.json");
        for value in [
            serde_json::json!({"other": true}),
            serde_json::json!({"options": {"memory.enabled": {}}}),
            serde_json::json!({"options": {"memory.enabled": {"value": null}}}),
        ] {
            std::fs::write(&policy, value.to_string()).unwrap();
            assert!(super::resolve_memory_settings_from(&root.0, Some(&policy)).is_err());
        }
    }

    #[test]
    fn missing_project_paths_never_match() {
        let root = TempTestDir::new("missing-project");
        assert!(!super::paths_match(
            &root.0.join("missing-a"),
            &root.0.join("missing-b")
        ));
        assert!(!super::paths_match(
            &root.0.join("missing-a"),
            &root.0.join("missing-a")
        ));
        assert!(super::paths_match(&root.0, &root.0));
    }

    #[test]
    fn folder_browser_rejects_remote_paths_and_sorts_before_limit() {
        for path in [
            r"\\server\share",
            r"\\.\device",
            r"\\?\C:\",
            "//server/share",
            r"\??\C:\",
            "C:foo",
            "C:",
        ] {
            assert!(super::browse_folders_at(Some(path.into()), None, None).is_err());
        }
        let root = TempTestDir::new("browse-sort");
        for i in (0..2001).rev() {
            std::fs::create_dir(root.0.join(format!("folder-{i:04}"))).unwrap();
        }
        let result =
            super::browse_folders_at(Some(root.0.to_string_lossy().into()), None, None).unwrap();
        let folders = result["folders"].as_array().unwrap();
        assert_eq!(folders.len(), 2000);
        assert_eq!(folders[0]["name"], "folder-0000");
        assert_eq!(folders[1999]["name"], "folder-1999");
    }

    #[test]
    fn ipc_arguments_have_path_and_name_bounds() {
        fn check(args: &[&str]) -> bool {
            super::allowed(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        }
        let long = "a".repeat(1025);
        let name = "a".repeat(201);
        assert!(!check(&["projects", "add", "https://example.test/x"]));
        assert!(!check(&["models", "import", "https://example.test/x.gguf"]));
        assert!(!check(&["corpora", "remove", &long]));
        assert!(!check(&["code", &name, "--root", "C:/project"]));
        assert!(!check(&["code-impact", &name, "--root", "C:/project"]));
        assert!(check(&["projects", "add", &"a".repeat(300)]));
        for bad in [
            r"\\server\share",
            "//server/share",
            r"\\.\C:",
            r"\??\C:\x",
            "C:foo",
        ] {
            assert!(!check(&["projects", "add", bad]), "{bad}");
            assert!(!check(&["code-map", "--root", bad]), "{bad}");
        }
        assert!(check(&["projects", "add", "C:/work"]) && check(&["projects", "add", r"C:\work"]));
        assert!(check(&["code-map", "--root", "/home/me/p"]));
    }

    #[test]
    fn memory_list_limit_and_code_map_block_are_bounded() {
        let check = |s: &str| ok(s);
        assert!(check("memory-list --limit 50 --offset 0"));
        assert!(check("memory-list --limit 200 --offset 400"));
        assert!(!check("memory-list --limit 0 --offset 0"));
        assert!(!check("memory-list --limit 201 --offset 0"));
        assert!(!check("memory-list --limit 4294967295 --offset 0"));
        assert!(!check("memory-list --project p --limit 99999 --offset 0"));
        assert!(check("code-map --root D:/p --block src/a"));
        assert!(!check("code-map --root D:/p --block ../x"));
        assert!(!check("code-map --root D:/p --block a/../x"));
        assert!(!check(r"code-map --root D:/p --block a\..\x"));
    }

    #[test]
    fn privileged_commands_check_the_caller_label() {
        assert!(super::window_allowed("main", super::MAIN_ONLY));
        assert!(
            !super::window_allowed("mini", super::MAIN_ONLY)
                && !super::window_allowed("palette", super::MAIN_ONLY)
        );
        assert!(
            super::window_allowed("palette", super::MAIN_OR_PALETTE)
                && !super::window_allowed("mini", super::MAIN_OR_PALETTE)
        );
        assert!(
            super::window_allowed("palette", super::PALETTE_ONLY)
                && !super::window_allowed("main", super::PALETTE_ONLY)
        );
        assert!(!super::window_allowed("other", super::ALL_WINDOWS));
    }

    #[test]
    fn relative_paths_are_checked_against_the_working_directory() {
        // `.` has no ancestors of its own; its real ones must still be inspected, and a plain tree passes.
        assert!(super::ensure_no_symlinks(std::path::Path::new(".")).is_ok());
        let root = TempTestDir::new("bounded-json");
        assert_eq!(
            super::read_json_object_bounded(&root.0.join("missing.json")).unwrap(),
            None
        );
        assert!(super::read_json_object_bounded(&root.0).is_err());
    }

    #[test]
    fn resolve_memory_settings_reads_config_and_enforces_policy_without_status_spawn() {
        let root = TempTestDir::new("mem-settings");
        let state = root.0.join("state");
        let policy = root.0.join("policy.json");
        std::fs::create_dir_all(&state).unwrap();

        // Default: enabled = true, db = <state>/memory.db.
        assert_eq!(
            resolve_memory_settings_from(&state, Some(&policy)).unwrap(),
            (true, state.join("memory.db"))
        );

        // Configured personal/encrypted DB path in memory.json.
        let personal_db = root.0.join("personal").join("memory.db");
        std::fs::write(
            state.join("memory.json"),
            serde_json::json!({"enabled": true, "db": personal_db.to_string_lossy()}).to_string(),
        )
        .unwrap();
        assert_eq!(
            resolve_memory_settings_from(&state, Some(&policy)).unwrap(),
            (true, personal_db.clone())
        );

        // Policy disabling memory.enabled wins over user memory.json.
        std::fs::write(
            &policy,
            serde_json::json!({
                "options": {
                    "memory.enabled": {"value": false, "reason": "policy"}
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            resolve_memory_settings_from(&state, Some(&policy)).unwrap(),
            (false, personal_db)
        );

        // Disabled memory stops remember_memory_with before spawning the engine.
        let (payload, project) =
            build_remember_payload("Fact to save", "alpha", "fact", &[], "2026-11-27").unwrap();
        let err = remember_memory_with(&payload, project.as_deref(), None, &state, Some(&policy))
            .unwrap_err();
        assert!(err.contains("switched off"), "{err}");
        std::fs::remove_file(&policy).unwrap();
        assert_eq!(
            remember_memory_with(&payload, project.as_deref(), None, &state, Some(&policy))
                .unwrap_err(),
            "ENGINE_MISSING"
        );
    }

    #[test]
    fn remember_memory_invokes_engine_directly_without_spawning_status() {
        let root = TempTestDir::new("remember-direct");
        let state = root.0.join("state");
        let policy = root.0.join("policy.json");
        let args_log = root.0.join("args.log");
        let stdin_log = root.0.join("stdin.log");
        let custom_db = root.0.join("encrypted").join("memory.db");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("memory.json"),
            serde_json::json!({"enabled": true, "db": custom_db.to_string_lossy()}).to_string(),
        )
        .unwrap();

        #[cfg(windows)]
        let stub = {
            let p = root.0.join("stub-footnote.cmd");
            let body = format!(
                "@echo off\r\nif \"%1\"==\"status\" exit /b 99\r\necho %* > \"{}\"\r\nfindstr \".*\" > \"{}\"\r\necho {{\"stored\":[{{\"id\":7}}]}}\r\n",
                args_log.display(),
                stdin_log.display(),
            );
            std::fs::write(&p, body).unwrap();
            p
        };
        #[cfg(not(windows))]
        let stub = {
            use std::os::unix::fs::PermissionsExt;
            let p = root.0.join("stub-footnote.sh");
            let body = format!(
                "#!/bin/sh\nif [ \"$1\" = \"status\" ]; then exit 99; fi\nprintf '%s\n' \"$*\" > '{}'\ncat > '{}'\nprintf '{{\"stored\":[{{\"id\":7}}]}}\\n'\n",
                args_log.display(),
                stdin_log.display(),
            );
            std::fs::write(&p, body).unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };

        let (payload, project) = build_remember_payload(
            "Direct remember skips status probes",
            "alpha",
            "fact",
            &["perf".into()],
            "2026-11-27",
        )
        .unwrap();
        let out = remember_memory_with(
            &payload,
            project.as_deref(),
            Some(&stub),
            &state,
            Some(&policy),
        )
        .unwrap();
        assert_eq!(out["stored"][0]["id"], 7);

        let recorded_args = std::fs::read_to_string(&args_log).unwrap();
        assert!(!recorded_args.contains("status"), "{recorded_args}");
        assert!(recorded_args.contains("--db"), "{recorded_args}");
        assert!(
            recorded_args.contains(&*custom_db.to_string_lossy()),
            "{recorded_args}"
        );
        assert!(recorded_args.contains("remember"), "{recorded_args}");
        assert!(recorded_args.contains("--project alpha"), "{recorded_args}");

        let recorded_stdin = std::fs::read_to_string(&stdin_log).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(recorded_stdin.trim()).unwrap();
        assert_eq!(parsed[0]["scope"], "alpha");
        assert_eq!(parsed[0]["text"], "Direct remember skips status probes");
    }

    #[test]
    fn pending_reveal_tokens_and_redock_dedup_rules_prevent_flashes_and_stale_timers() {
        assert!(
            (250..=300).contains(&READY_FALLBACK_TIMEOUT.as_millis()),
            "fallback timer should be ~250-300ms: {:?}",
            READY_FALLBACK_TIMEOUT
        );

        let mut pending = std::collections::HashMap::new();
        register_pending_reveal_in(&mut pending, "palette", 10, None);
        // Stale timer from an older window generation must not reveal the newer window.
        assert_eq!(
            take_pending_reveal_in(&mut pending, "palette", Some(9)),
            None
        );
        assert!(pending.contains_key("palette"));

        // Explicit `report_ready` consumes the entry regardless of token; later fallback timer is a no-op.
        let taken = take_pending_reveal_in(&mut pending, "palette", None).unwrap();
        assert_eq!(taken.token, 10);
        assert_eq!(
            take_pending_reveal_in(&mut pending, "palette", Some(10)),
            None
        );

        // `dock_mini` dedup: unchanged size skips redundant re-docking; changed or newly measured size re-docks.
        assert!(!should_redock_after_show(
            Some((380, 248)),
            Some((380, 248))
        ));
        assert!(should_redock_after_show(Some((380, 248)), Some((475, 310))));
        assert!(should_redock_after_show(None, Some((380, 248))));
        assert!(!should_redock_after_show(Some((380, 248)), None));
    }

    #[test]
    fn palette_blur_dismiss_guards_hidden_pending_and_grace_windows() {
        assert!(PALETTE_BLUR_GRACE >= Duration::from_millis(500));
        let now = Instant::now();
        let past_grace = now + PALETTE_BLUR_GRACE + Duration::from_millis(50);

        // Hidden or pending-reveal palette windows must never be dismissed by focus-loss events.
        assert!(!should_dismiss_palette_event(false, false, None, now));
        assert!(!should_dismiss_palette_event(
            false,
            false,
            Some(now),
            past_grace
        ));
        assert!(!should_dismiss_palette_event(
            true,
            true,
            Some(now),
            past_grace
        ));
        // Visible palette within grace window stays open; after grace it dismisses cleanly.
        assert!(!should_dismiss_palette_event(true, false, Some(now), now));
        assert!(should_dismiss_palette_event(
            true,
            false,
            Some(now),
            past_grace
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_program_data_resolves_to_existing_directory() {
        let dir = super::windows_program_data().expect("ProgramData path");
        assert!(
            dir.is_dir(),
            "{} must be an existing directory",
            dir.display()
        );
    }

    #[test]
    fn build_hotkey_status_clears_stale_error_when_disabled() {
        let status = super::build_hotkey_status(
            Ok((false, false, None)),
            Some("stale registration error".into()),
        );
        assert!(
            status["error"].is_null(),
            "disabled hotkey must not surface stale error: {status}"
        );
    }

    #[test]
    fn restart_args_strips_argv0_and_tray_flag() {
        let raw: Vec<std::ffi::OsString> = vec![
            "footnote-launcher.exe".into(),
            "--tray".into(),
            "--verbose".into(),
        ];
        assert_eq!(
            super::restart_args(&raw),
            vec![std::ffi::OsString::from("--verbose")]
        );
    }

    #[test]
    fn is_known_project_path_uses_canonical_matching() {
        let dir = TempTestDir::new("proj-match");
        let sub = dir.0.join("repo");
        std::fs::create_dir_all(&sub).unwrap();
        let projects = serde_json::json!({
            "projects": [{ "path": sub.to_string_lossy().replace('\\', "/") }]
        });
        assert!(super::is_known_project_path(&projects, &sub));
        assert!(super::is_known_project_path(&projects, &sub.join(".")));
        assert!(!super::is_known_project_path(&projects, &dir.0));
    }

    #[test]
    fn reopen_start_is_keyed_per_window() {
        let mut map = std::collections::HashMap::new();
        let t1 = Instant::now();
        let t2 = t1 + Duration::from_millis(25);
        super::record_reopen_start_in(&mut map, "main", t1);
        super::record_reopen_start_in(&mut map, "palette", t2);
        assert_eq!(super::take_reopen_start_in(&mut map, "palette"), Some(t2));
        assert_eq!(super::take_reopen_start_in(&mut map, "main"), Some(t1));
        assert_eq!(super::take_reopen_start_in(&mut map, "main"), None);
    }

    #[test]
    fn should_snap_mini_moved_breaks_os_clamp_loop() {
        let target = tauri::PhysicalPosition::new(100, 200);
        let clamped = tauri::PhysicalPosition::new(98, 200);
        let mut last_snap = None;
        // First move away from target snaps back.
        assert_eq!(
            super::should_snap_mini_moved(Some(target), clamped, &mut last_snap),
            Some(target)
        );
        // If OS clamps back to the same position, stop snapping to break the loop.
        assert_eq!(
            super::should_snap_mini_moved(Some(target), clamped, &mut last_snap),
            None
        );
        // Reaching target clears last_snap.
        assert_eq!(
            super::should_snap_mini_moved(Some(target), target, &mut last_snap),
            None
        );
        assert_eq!(last_snap, None);
    }

    #[test]
    fn toggle_mini_closes_when_visible_or_pending_reveal() {
        assert!(!super::should_toggle_mini_close(false, false));
        assert!(super::should_toggle_mini_close(true, false));
        assert!(super::should_toggle_mini_close(false, true));
    }

    #[test]
    fn finalize_restart_exit_preserves_code_on_ok_and_reports_error() {
        assert_eq!(super::finalize_restart_exit(0, Ok(())), 0);
        assert_eq!(super::finalize_restart_exit(2, Ok(())), 2);
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "missing binary");
        assert_eq!(super::finalize_restart_exit(0, Err(err)), 1);
        let err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert_eq!(super::finalize_restart_exit(42, Err(err)), 42);
    }
}
