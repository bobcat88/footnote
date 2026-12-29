// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::allowlist::{allowed, allowed_for_window};
use crate::daemon;
#[cfg(windows)]
use crate::updater::CREATE_NO_WINDOW;
use crate::windows::{MAIN_ONLY, window_allowed};
use serde_json::Value;
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};

/// Download slot and update-launch admission flag guarded by one mutex so an in-app update
/// cannot race with a new model, GPU add-on or plugin download before process exit.
#[derive(Default)]
pub(crate) struct InstallState {
    pub(crate) child: Option<Child>,
    pub(crate) update_launching: bool,
}

/// The model, GPU add-on or plugin download in progress, so `cancel_install` can stop it.
pub(crate) static INSTALL: Mutex<InstallState> = Mutex::new(InstallState {
    child: None,
    update_launching: false,
});

/// Check whether a new download may start under `INSTALL`.
pub(crate) fn admit_install(state: &InstallState) -> std::io::Result<()> {
    if state.update_launching {
        return Err(std::io::Error::other("an update is in progress"));
    }
    if state.child.is_some() {
        return Err(std::io::Error::other("another download is in progress"));
    }
    Ok(())
}
/// Cached non-override path to the `footnote` engine binary (#232).
pub(crate) static ENGINE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// A valid model name: a catalogue one (lowercase ASCII, digits, dashes) or an imported one (also `_` and `.`), never a path.
pub(crate) fn model_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// An engine plugin id as `footnote plugins list` shows it (`gpu-vulkan`): lowercase ASCII, digits, `-` and `_`, never a
/// path or an option.
pub(crate) fn plugin_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

pub(crate) fn resolve_engine_path(
    exe: &str,
    beside: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    is_windows: bool,
) -> Option<PathBuf> {
    let installed = local_app_data
        .filter(|_| is_windows)
        .map(|l| l.join("Programs").join("footnote").join(exe));
    [beside, installed]
        .into_iter()
        .flatten()
        .find(|p| (!is_windows || p.is_absolute()) && p.is_file())
        .or_else(|| (!is_windows).then(|| PathBuf::from(exe)))
}

#[cfg(windows)]
pub(crate) fn windows_engine_on_path(
    exe: &str,
    path: &std::ffi::OsStr,
    cwd: &Path,
) -> Option<PathBuf> {
    let cwd = cwd.canonicalize().ok()?;
    // Check both the PATH directory and the executable's final location after following links.
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| dir.canonicalize().ok())
        .filter(|dir| dir != &cwd)
        .filter_map(|dir| dir.join(exe).canonicalize().ok())
        .find(|file| file.parent().is_some_and(|dir| dir != cwd) && file.is_file())
}

/// Check `FOOTNOTE_BIN`, beside this app, the per-user Windows install, then PATH.
pub(crate) fn engine() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FOOTNOTE_BIN").filter(|v| !v.is_empty()) {
        #[cfg(windows)]
        return std::path::absolute(p).ok();
        #[cfg(not(windows))]
        return Some(p.into());
    }
    if let Some(path) = ENGINE_PATH.get() {
        return Some(path.clone());
    }
    let exe = if cfg!(windows) {
        "footnote.exe"
    } else {
        "footnote"
    };
    let beside = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(exe)));
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    if let Some(path) = resolve_engine_path(exe, beside, local, cfg!(windows)) {
        return Some(ENGINE_PATH.get_or_init(|| path).clone());
    }
    #[cfg(windows)]
    {
        let path = windows_engine_on_path(
            exe,
            &std::env::var_os("PATH")?,
            &std::env::current_dir().ok()?,
        )?;
        Some(ENGINE_PATH.get_or_init(|| path).clone())
    }
    #[cfg(not(windows))]
    None
}

/// Map a failed engine spawn to `ENGINE_MISSING` when the binary is absent, else to the OS message.
pub(crate) fn map_spawn_error(e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "ENGINE_MISSING".to_string(),
        _ => e.to_string(),
    }
}

/// Decode an engine reply: its JSON on success, else its `error` field, else its trimmed stderr.
pub(crate) fn decode_engine_output(out: &std::process::Output) -> Result<Value, String> {
    let json: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| String::from_utf8_lossy(&out.stderr).trim().to_string())?;
    match json.get("error").and_then(Value::as_str) {
        Some(e) => Err(e.to_string()),
        None if !out.status.success() => {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
        None => Ok(json),
    }
}

/// A daemon's answer as the window gets it. Only a missing answer (`daemon::read` gives `None`) falls back to spawning
/// the engine: a reply that is not JSON is an error, not a second round trip and a process (#640).
pub(crate) fn daemon_result(reply: daemon::Reply) -> Result<Value, String> {
    match reply {
        daemon::Reply::Error(e) => Err(e),
        daemon::Reply::Output(text) => match serde_json::from_str::<Value>(&text) {
            Ok(json) => match json.get("error").and_then(Value::as_str) {
                Some(e) => Err(e.to_string()),
                None => Ok(json),
            },
            Err(_) => Err("the engine daemon sent a reply that is not JSON".to_string()),
        },
    }
}

/// Run one allowed engine command and return its JSON. Errors are the engine's own message, or `ENGINE_MISSING`.
pub(crate) fn run_footnote(args: Vec<String>) -> Result<Value, String> {
    if !allowed(&args) {
        return Err(format!(
            "not allowed from the window: footnote {}",
            args.join(" ")
        ));
    }
    // An allowlisted read goes to the resident daemon when one runs (no process to spawn, #258); anything else, and any
    // failure of that path, spawns the engine as before.
    if let Some(reply) = daemon::read(&args) {
        return daemon_result(reply);
    }
    let mut cmd = Command::new(engine().ok_or("ENGINE_MISSING")?);
    cmd.args(&args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW); // no console flashes over the app
    }
    let out = if cancellable(&args) {
        install(cmd).map_err(map_spawn_error)?
    } else {
        cmd.output().map_err(map_spawn_error)?
    };
    decode_engine_output(&out)
}

/// The page's way to the engine: each window runs only the commands its own view needs (#1020).
#[tauri::command]
pub(crate) async fn footnote(
    window: tauri::WebviewWindow,
    args: Vec<String>,
) -> Result<Value, String> {
    if !allowed_for_window(window.label(), &args) {
        return Err(format!(
            "not allowed from the {} window: footnote {}",
            window.label(),
            args.join(" ")
        ));
    }
    tauri::async_runtime::spawn_blocking(move || run_footnote(args))
        .await
        .map_err(|e| e.to_string())?
}

/// Downloads `cancel_install` can stop: model installs, the GPU add-on and consented plugin installs and upgrades.
pub(crate) fn cancellable(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    matches!(
        a.as_slice(),
        ["models", "install", ..]
            | ["gpu", "enable"]
            | ["plugins", "install", _, "--yes", ..]
            | ["plugins", "upgrade", "--yes"]
    )
}

/// Run a model install so it can be cancelled: the child stays in `INSTALL` while it runs. The engine downloads to `.partial`
/// files renamed only when complete and hash-checked, so a cancelled install leaves no model half-installed.
pub(crate) fn install(mut cmd: Command) -> std::io::Result<std::process::Output> {
    let mut slot = crate::windows::lock_unpoison(&INSTALL);
    admit_install(&slot)?;
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let pid = child.id();
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(std::io::Error::other("engine output pipes unavailable"));
    };
    let read = |mut r: Box<dyn std::io::Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            b
        })
    };
    let (read_out, read_err) = (read(Box::new(out)), read(Box::new(err)));
    slot.child = Some(child);
    drop(slot);
    let mut delay_ms = 25;
    let status = loop {
        let mut slot = crate::windows::lock_unpoison(&INSTALL);
        match slot
            .child
            .as_mut()
            .filter(|child| child.id() == pid)
            .map(Child::try_wait)
        {
            Some(Ok(Some(status))) => {
                slot.child = None;
                break status;
            }
            Some(Ok(None)) => {}
            Some(Err(e)) => {
                if let Some(mut c) = slot.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                return Err(e);
            }
            None => return Err(std::io::Error::other("cancelled")),
        }
        drop(slot);
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        delay_ms = (delay_ms * 2).min(200);
    };
    Ok(std::process::Output {
        status,
        stdout: read_out.join().unwrap_or_default(),
        stderr: read_err.join().unwrap_or_default(),
    })
}

/// Stop the model, GPU add-on or plugin download in progress, if any. Returns whether one was running.
#[tauri::command]
pub(crate) async fn cancel_install(window: tauri::WebviewWindow) -> bool {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return false;
    }
    tauri::async_runtime::spawn_blocking(stop_install)
        .await
        .unwrap_or(false)
}

/// Stop the download in `INSTALL`, if any. Returns whether one was running.
pub(crate) fn stop_install() -> bool {
    let mut slot = crate::windows::lock_unpoison(&INSTALL);
    stop_install_in(&mut slot.child)
}

/// Stop the download in `slot` only if it is still running. An already-exited child stays in the slot so `install`
/// can collect and report its real result.
pub(crate) fn stop_install_in(slot: &mut Option<Child>) -> bool {
    match slot.as_mut().map(Child::try_wait) {
        Some(Ok(None)) => {
            if let Some(mut c) = slot.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            true
        }
        Some(Ok(Some(_))) | Some(Err(_)) | None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_exit_command(code: i32) -> Child {
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", &format!("exit {code}")])
                .spawn()
                .expect("spawn cmd exit")
        }
        #[cfg(not(windows))]
        {
            Command::new("sh")
                .args(["-c", &format!("exit {code}")])
                .spawn()
                .expect("spawn sh exit")
        }
    }

    fn spawn_sleep_command() -> Child {
        #[cfg(windows)]
        {
            Command::new("powershell")
                .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
                .spawn()
                .expect("spawn sleep")
        }
        #[cfg(not(windows))]
        {
            Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep")
        }
    }

    #[test]
    fn stop_install_keeps_exited_child_and_returns_false() {
        let mut child = spawn_exit_command(7);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            child.try_wait().unwrap().is_some(),
            "child should have exited"
        );
        let mut slot = Some(child);
        assert!(!stop_install_in(&mut slot));
        assert!(slot.is_some(), "exited child must remain in slot");
        assert_eq!(slot.take().unwrap().wait().unwrap().code(), Some(7));
    }

    #[test]
    fn stop_install_kills_running_child_and_returns_true() {
        let mut slot = Some(spawn_sleep_command());
        assert!(stop_install_in(&mut slot));
        assert!(slot.is_none());
    }

    #[test]
    fn stop_install_on_empty_slot_returns_false() {
        let mut slot = None;
        assert!(!stop_install_in(&mut slot));
    }

    #[test]
    fn admit_install_rejects_while_update_launching_or_download_active() {
        let idle = InstallState::default();
        assert!(admit_install(&idle).is_ok());

        let launching = InstallState {
            child: None,
            update_launching: true,
        };
        assert_eq!(
            admit_install(&launching).unwrap_err().to_string(),
            "an update is in progress"
        );

        let busy = InstallState {
            child: Some(spawn_sleep_command()),
            update_launching: false,
        };
        assert_eq!(
            admit_install(&busy).unwrap_err().to_string(),
            "another download is in progress"
        );
        let mut child = busy.child;
        assert!(stop_install_in(&mut child));
    }
}
