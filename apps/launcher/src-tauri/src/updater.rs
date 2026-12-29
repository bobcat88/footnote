// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::engine::{INSTALL, InstallState, run_footnote, stop_install_in};
#[cfg(windows)]
use crate::external::WindowsSystemTool;
use crate::external::paths_match;
use crate::hotkey::{HOTKEY_OPERATION_LOCK, disable_global_hotkey};
use crate::memory_capture::{ensure_no_symlinks, launcher_state_dir, read_json_object_bounded};
use crate::windows::{
    MAIN_ONLY, QUIT_REQUESTED, RESTART_REQUESTED, lock_unpoison, request_quit, require_window,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
#[cfg(any(windows, test))]
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub(crate) static UPDATE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn installer_in_updates(installer: &Path, state: &Path) -> bool {
    installer
        .parent()
        .is_some_and(|parent| paths_match(parent, &state.join("updates")))
}

/// What `install_update` checks before running the installer: a running download is not cancelled unless confirmed.
fn update_preflight(confirmed: bool, download_active: bool) -> Option<Value> {
    (download_active && !confirmed).then(|| json!({"download_active": true}))
}

/// Under `INSTALL`, check preflight, stop any active download when confirmed, and latch `update_launching`
/// so no new download can start before `run_installer` exits (or fails and clears the latch).
fn begin_update_launch(state: &mut InstallState, confirmed: bool) -> Option<Value> {
    if let Some(reply) = update_preflight(confirmed, state.child.is_some()) {
        return Some(reply);
    }
    if confirmed {
        stop_install_in(&mut state.child);
    }
    state.update_launching = true;
    None
}

/// Restart to update (22 Nov 2026): the page has already had the engine download and verify the installer
/// (`update --download`), so asking again returns the same verified file at once. This runs it with no window at all,
/// closes Footnote so its files can be replaced (the installer also stops the launcher and sets aside a `footnote.exe` an
/// agent still runs), and starts Footnote again when the installer is done. The path comes from the engine, never from
/// the page.
#[tauri::command]
pub(crate) async fn install_update(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    confirmed: Option<bool>,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        // The guard is leaked on success: the lock stays latched across the installer run and the quit, so a second
        // click cannot start another installer before the process exits. A failure drops it and lets the user retry.
        let guard = UPDATE_LOCK
            .try_lock()
            .map_err(|_| "an update is already in progress")?;
        let confirmed = confirmed == Some(true);
        if let Some(reply) = update_preflight(confirmed, lock_unpoison(&INSTALL).child.is_some()) {
            return Ok(reply);
        }
        if !cfg!(windows) {
            return Err(
                "in-app updates install the Windows installer; elsewhere run footnote-installer.sh"
                    .into(),
            );
        }
        let got = run_footnote(vec!["update".into(), "--download".into()])?;
        if got["up_to_date"] == true {
            return Ok(got);
        }
        let installer = PathBuf::from(
            got["installer"]
                .as_str()
                .ok_or("the engine named no installer")?,
        );
        let name = installer
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let in_updates = installer_in_updates(&installer, &launcher_state_dir()?);
        if !(installer.is_file()
            && in_updates
            && name.starts_with("Footnote-Setup-")
            && name.ends_with("-x64.exe"))
        {
            return Err(format!("not a Footnote installer: {}", installer.display()));
        }
        // Re-check after `update --download` in case a download started while the engine replied,
        // stop any active download when confirmed, and latch download admission before launching the installer.
        {
            let mut slot = lock_unpoison(&INSTALL);
            if let Some(reply) = begin_update_launch(&mut slot, confirmed) {
                return Ok(reply);
            }
        }
        if let Err(e) = run_installer(&installer, got["version"].as_str().unwrap_or("unknown")) {
            lock_unpoison(&INSTALL).update_launching = false;
            return Err(e);
        }
        std::mem::forget(guard);
        // Leave a moment for the reply to reach the page, then free the launcher's files for the installer.
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            request_quit(&app);
        });
        Ok(got)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(any(windows, test))]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(any(windows, test))]
pub(crate) const INSTALLER_PATH_ENV: &str = "FOOTNOTE_INSTALLER_PATH";
#[cfg(any(windows, test))]
pub(crate) const LAUNCHER_PATH_ENV: &str = "FOOTNOTE_LAUNCHER_PATH";
#[cfg(any(windows, test))]
pub(crate) const INSTALLER_SCRIPT: &str = r#"$p = Start-Process -FilePath $env:FOOTNOTE_INSTALLER_PATH -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait -PassThru; try { if ($p.ExitCode -ne 0) { $errorData = @{ exit_code = $p.ExitCode; version = $env:FOOTNOTE_UPDATE_VERSION; message = 'The Footnote update failed.'; timestamp = [DateTime]::UtcNow.ToString('o') } | ConvertTo-Json -Compress; [IO.File]::WriteAllText($env:FOOTNOTE_UPDATE_ERROR_PATH, $errorData, [Text.UTF8Encoding]::new($false)) } else { Remove-Item -LiteralPath $env:FOOTNOTE_UPDATE_ERROR_PATH -Force -ErrorAction SilentlyContinue } } finally { Start-Process -FilePath $env:FOOTNOTE_LAUNCHER_PATH }"#;
#[cfg(any(windows, test))]
pub(crate) const INSTALLER_ARGS: [&str; 6] = [
    "-NoProfile",
    "-NonInteractive",
    "-WindowStyle",
    "Hidden",
    "-Command",
    INSTALLER_SCRIPT,
];

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InstallerCommandSpec {
    pub(crate) program: PathBuf,
    pub(crate) args: [&'static str; 6],
    pub(crate) env: [(&'static str, PathBuf); 2],
    pub(crate) creation_flags: u32,
}

pub(crate) fn is_link(p: &std::path::Path) -> bool {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        m.file_type().is_symlink()
    }
}

#[cfg(any(windows, test))]
pub(crate) fn validate_executable_path_syntax(
    path: &std::path::Path,
    label: &str,
) -> Result<(), String> {
    let raw = path
        .to_str()
        .ok_or_else(|| format!("{label} path must be valid UTF-8"))?;
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(format!(
            "{label} path is empty or contains control characters"
        ));
    }
    if !path.is_absolute() {
        return Err(format!("{label} path must be absolute"));
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!("{label} path cannot contain `..`"));
    }
    Ok(())
}

#[cfg(any(windows, test))]
pub(crate) fn validate_executable_path(path: &std::path::Path, label: &str) -> Result<(), String> {
    validate_executable_path_syntax(path, label)?;
    let abs = std::path::absolute(path).map_err(|e| format!("{label} path invalid: {e}"))?;
    if path.ancestors().any(is_link) || abs.ancestors().any(is_link) {
        return Err(format!(
            "{label} path cannot traverse a symlink or reparse point"
        ));
    }
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("{label} path is not accessible: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{label} path must point to a regular file"));
    }
    Ok(())
}

#[cfg(any(windows, test))]
pub(crate) fn build_installer_command_spec(
    installer: &std::path::Path,
    launcher: &std::path::Path,
) -> Result<InstallerCommandSpec, String> {
    validate_executable_path_syntax(installer, "installer")?;
    validate_executable_path_syntax(launcher, "launcher")?;
    Ok(InstallerCommandSpec {
        #[cfg(windows)]
        program: WindowsSystemTool::PowerShell.resolve()?,
        #[cfg(not(windows))]
        // Only the command specification tests run here.
        program: std::env::current_exe().map_err(|e| e.to_string())?,
        args: INSTALLER_ARGS,
        env: [
            (INSTALLER_PATH_ENV, installer.to_path_buf()),
            (LAUNCHER_PATH_ENV, launcher.to_path_buf()),
        ],
        creation_flags: CREATE_NO_WINDOW,
    })
}

#[cfg(any(windows, test))]
pub(crate) fn prepare_installer_command_spec(
    installer: &std::path::Path,
    launcher: &std::path::Path,
) -> Result<InstallerCommandSpec, String> {
    validate_executable_path(installer, "installer")?;
    validate_executable_path(launcher, "launcher")?;
    build_installer_command_spec(installer, launcher)
}

#[cfg(windows)]
pub(crate) fn run_installer(installer: &std::path::Path, version: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let spec = prepare_installer_command_spec(installer, &me)?;
    let marker = launcher_state_dir()?.join("update-error.json");
    ensure_no_symlinks(&marker)?;
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args).creation_flags(spec.creation_flags);
    cmd.env("FOOTNOTE_UPDATE_ERROR_PATH", marker);
    cmd.env("FOOTNOTE_UPDATE_VERSION", version);
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    cmd.spawn().map(drop).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
pub(crate) fn run_installer(_: &std::path::Path, _: &str) -> Result<(), String> {
    Err("in-app updates install the Windows installer; elsewhere run footnote-installer.sh".into())
}

fn read_update_error(path: &Path) -> Result<Option<Value>, String> {
    Ok(read_json_object_bounded(path)?.map(Value::Object))
}

fn clear_update_error(path: &Path) -> Result<(), String> {
    ensure_no_symlinks(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

// Both walk the path for links and touch the disk, so they run off the main thread.
#[tauri::command]
pub(crate) async fn get_update_error(
    window: tauri::WebviewWindow,
) -> Result<Option<Value>, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(|| {
        read_update_error(&launcher_state_dir()?.join("update-error.json"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn dismiss_update_error(window: tauri::WebviewWindow) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(|| {
        clear_update_error(&launcher_state_dir()?.join("update-error.json"))
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) fn restart_args(args: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    args.iter()
        .skip(1)
        .filter(|a| *a != "--tray")
        .cloned()
        .collect()
}

/// What `restart_app` does before it quits: the answer for the window, and whether the app may restart. A running
/// download is not cancelled unless the person confirmed, and a worker that could not be stopped blocks the restart.
/// `download_active` is checked again after `gpu_restart` so a download started in the meantime is kept.
fn restart_preflight(
    confirmed: bool,
    mut download_active: impl FnMut() -> bool,
    gpu_restart: impl FnOnce() -> Result<Value, String>,
) -> Result<(bool, Value), String> {
    if !confirmed && download_active() {
        return Ok((false, json!({"download_active": true})));
    }
    let got = gpu_restart()?;
    if got["live_worker_blocks_restart"] == true {
        return Ok((false, got));
    }
    if !confirmed && download_active() {
        return Ok((false, json!({"download_active": true})));
    }
    Ok((true, got))
}

/// Refuse `restart_app` while `update_lock` is held (e.g. an update is installing).
fn try_lock_for_restart(update_lock: &Mutex<()>) -> Result<std::sync::MutexGuard<'_, ()>, String> {
    update_lock
        .try_lock()
        .map_err(|_| "an update is already in progress".to_string())
}

/// Cleanly stop any running Footnote daemon/embedding worker, finish any pending GPU add-on removal, and restart the
/// launcher (#677). Called silently when nothing is running, or after user confirmation when a worker is active.
#[tauri::command]
pub(crate) async fn restart_app(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    confirmed: Option<bool>,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        let update_guard = try_lock_for_restart(&UPDATE_LOCK)?;
        let confirmed = confirmed == Some(true);
        let (proceed, got) = restart_preflight(
            confirmed,
            || lock_unpoison(&INSTALL).child.is_some(),
            || run_footnote(vec!["gpu".into(), "restart".into()]),
        )?;
        if !proceed {
            return Ok(got);
        }
        {
            let mut slot = lock_unpoison(&INSTALL);
            if !confirmed && slot.child.is_some() {
                return Ok(json!({"download_active": true}));
            }
            stop_install_in(&mut slot.child);
            slot.update_launching = true;
        }
        {
            let _guard = lock_unpoison(&HOTKEY_OPERATION_LOCK);
            disable_global_hotkey();
        }
        RESTART_REQUESTED.store(true, Ordering::Release);
        QUIT_REQUESTED.store(true, Ordering::Release);
        std::mem::forget(update_guard);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            app.exit(0);
        });
        Ok(got)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(all(test, windows))]
mod installer_exit_tests {
    use super::*;

    #[test]
    fn installer_records_failure_and_removes_stale_marker_on_success() {
        let dir = std::env::temp_dir().join(format!("footnote-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stub.rs");
        let stub = dir.join("stub.exe");
        std::fs::write(&source, "fn main() { std::process::exit(std::env::var(\"STUB_EXIT\").unwrap().parse().unwrap()); }").unwrap();
        assert!(
            Command::new("rustc")
                .arg(&source)
                .arg("-o")
                .arg(&stub)
                .status()
                .unwrap()
                .success()
        );
        let marker = dir.join("update-error.json");
        for code in [17, 0] {
            let status = Command::new(WindowsSystemTool::PowerShell.resolve().unwrap())
                .args(INSTALLER_ARGS)
                .env(INSTALLER_PATH_ENV, &stub)
                .env(
                    LAUNCHER_PATH_ENV,
                    std::env::var_os("SystemRoot")
                        .map(PathBuf::from)
                        .unwrap()
                        .join("System32")
                        .join("whoami.exe"),
                )
                .env("FOOTNOTE_UPDATE_ERROR_PATH", &marker)
                .env("FOOTNOTE_UPDATE_VERSION", "1.2.3")
                .env("STUB_EXIT", code.to_string())
                .status()
                .unwrap();
            assert!(status.success());
            if code == 17 {
                let value = read_update_error(&marker).unwrap().unwrap();
                assert_eq!(value["exit_code"], 17);
                assert_eq!(value["version"], "1.2.3");
                clear_update_error(&marker).unwrap();
                assert!(read_update_error(&marker).unwrap().is_none());
                std::fs::write(&marker, "stale").unwrap();
            } else {
                assert!(!marker.exists());
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;

    #[test]
    fn a_running_download_is_kept_until_the_restart_is_confirmed() {
        let asked =
            restart_preflight(false, || true, || panic!("nothing may be stopped yet")).unwrap();
        assert_eq!(asked, (false, json!({"download_active": true})));
        let confirmed = restart_preflight(true, || true, || Ok(json!({"stopped": 0}))).unwrap();
        assert!(confirmed.0);
    }

    #[test]
    fn a_download_started_during_gpu_restart_is_not_stopped_without_confirmation() {
        let active = std::sync::atomic::AtomicBool::new(false);
        let got = restart_preflight(
            false,
            || active.load(Ordering::Acquire),
            || {
                active.store(true, Ordering::Release);
                Ok(json!({"stopped": 0}))
            },
        )
        .unwrap();
        assert_eq!(got, (false, json!({"download_active": true})));
    }

    #[test]
    fn a_blocked_worker_stops_the_restart() {
        let blocked = json!({"live_worker_blocks_restart": true});
        let got = restart_preflight(false, || false, || Ok(blocked.clone())).unwrap();
        assert_eq!(got, (false, blocked));
        let free = json!({"live_worker_blocks_restart": false});
        assert!(restart_preflight(false, || false, || Ok(free)).unwrap().0);
    }

    #[test]
    fn restart_is_refused_while_update_lock_is_held() {
        let lock = Mutex::new(());
        let held = lock.lock().unwrap();
        let err = try_lock_for_restart(&lock).unwrap_err();
        assert_eq!(err, "an update is already in progress");
        drop(held);
        assert!(try_lock_for_restart(&lock).is_ok());
    }

    #[test]
    fn install_update_asks_before_cancelling_a_running_download() {
        assert_eq!(
            update_preflight(false, true),
            Some(json!({"download_active": true}))
        );
        assert_eq!(update_preflight(true, true), None);
        assert_eq!(update_preflight(false, false), None);
    }

    #[test]
    fn begin_update_launch_latches_admission_and_blocks_new_downloads() {
        let mut state = InstallState::default();
        assert_eq!(begin_update_launch(&mut state, false), None);
        assert!(state.update_launching);
        assert_eq!(
            crate::engine::admit_install(&state)
                .unwrap_err()
                .to_string(),
            "an update is in progress"
        );
        // Simulate run_installer failure resetting the latch.
        state.update_launching = false;
        assert!(crate::engine::admit_install(&state).is_ok());

        // Confirmed launch stops an active child and still latches admission.
        #[cfg(windows)]
        let child = Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .spawn()
            .expect("spawn sleep");
        #[cfg(not(windows))]
        let child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        state.child = Some(child);
        assert_eq!(
            begin_update_launch(&mut state, false),
            Some(json!({"download_active": true}))
        );
        assert!(!state.update_launching);
        assert!(state.child.is_some());

        assert_eq!(begin_update_launch(&mut state, true), None);
        assert!(state.child.is_none());
        assert!(state.update_launching);
        assert_eq!(
            crate::engine::admit_install(&state)
                .unwrap_err()
                .to_string(),
            "an update is in progress"
        );
    }
}
