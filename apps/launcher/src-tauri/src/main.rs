// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: one-c43199c3ba00503b
// One window to show them all, and in the engine bind them.

//! Footnote One's window. It draws from the `footnote` engine, run as a child process for each read: the window holds no
//! data of its own and can only run the commands in `allowed`: reads, turning a product on or off, and installing a model
//! (the one network step, started by a click, cancellable).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod allowlist;
mod daemon;
mod source_location;

use allowlist::{allowed, plain};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The model, GPU add-on or plugin download in progress, so `cancel_install` can stop it.
static INSTALL: Mutex<Option<Child>> = Mutex::new(None);
/// Set before an explicit quit/restart so `RunEvent::ExitRequested` lets the process exit with zero windows open.
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Set by `restart_app` so `main` spawns a fresh instance (without `--tray`) after the event loop exits.
static RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Last active screen/view in the main window so reopening from the tray restores it.
static LAST_ROUTE: Mutex<Option<String>> = Mutex::new(None);
/// Per-window timestamp of the most recent window-creation request for reopen-to-first-paint instrumentation.
static REOPEN_START: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
static LAST_REOPEN_MS: Mutex<Option<u64>> = Mutex::new(None);
/// Timestamp when the Quick Palette window was shown, to avoid spurious focus-loss during WebView2 startup.
static PALETTE_SHOWN_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// Cached non-override path to the `footnote` engine binary (#232).
static ENGINE_PATH: OnceLock<PathBuf> = OnceLock::new();
/// Monotonic generation tokens for windows built hidden until `report_ready` (#220).
static NEXT_WINDOW_TOKEN: AtomicU64 = AtomicU64::new(1);
static PENDING_REVEALS: Mutex<Option<HashMap<String, PendingReveal>>> = Mutex::new(None);

const QUICK_PALETTE_SHORTCUT: &str = "Ctrl+Shift+Space";
const PALETTE_WIDTH: f64 = 640.0;
const PALETTE_HEIGHT: f64 = 460.0;
const PALETTE_BLUR_GRACE: Duration = Duration::from_millis(500);
const READY_FALLBACK_TIMEOUT: Duration = Duration::from_millis(280);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingReveal {
    token: u64,
    size_before: Option<(u32, u32)>,
}

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

/// A valid model name: a catalogue one (lowercase ASCII, digits, dashes) or an imported one (also `_` and `.`), never a path.
fn model_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// An engine plugin id as `footnote plugins list` shows it (`gpu-vulkan`): lowercase ASCII, digits, `-` and `_`, never a
/// path or an option.
fn plugin_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

fn resolve_engine_path(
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
fn windows_engine_on_path(exe: &str, path: &std::ffi::OsStr, cwd: &Path) -> Option<PathBuf> {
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
fn engine() -> Option<PathBuf> {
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
fn map_spawn_error(e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "ENGINE_MISSING".to_string(),
        _ => e.to_string(),
    }
}

/// Decode an engine reply: its JSON on success, else its `error` field, else its trimmed stderr.
fn decode_engine_output(out: &std::process::Output) -> Result<Value, String> {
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
fn daemon_result(reply: daemon::Reply) -> Result<Value, String> {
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

/// Windows that may call a privileged command. Capabilities scope the plugin APIs per window; custom commands are
/// open to every window, so each handler checks the caller's label itself.
const MAIN_ONLY: &[&str] = &["main"];
const MAIN_OR_PALETTE: &[&str] = &["main", "palette"];
const PALETTE_ONLY: &[&str] = &["palette"];
const ALL_WINDOWS: &[&str] = &["main", "mini", "palette"];

fn window_allowed(label: &str, allowed: &[&str]) -> bool {
    allowed.contains(&label)
}

fn require_window(window: &tauri::WebviewWindow, allowed: &[&str]) -> Result<(), String> {
    if window_allowed(window.label(), allowed) {
        Ok(())
    } else {
        Err(format!("not allowed from the {} window", window.label()))
    }
}

/// Run one allowed engine command and return its JSON. Errors are the engine's own message, or `ENGINE_MISSING`.
fn run_footnote(args: Vec<String>) -> Result<Value, String> {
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

#[tauri::command]
async fn footnote(args: Vec<String>) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || run_footnote(args))
        .await
        .map_err(|e| e.to_string())?
}

/// Downloads `cancel_install` can stop: model installs, the GPU add-on and consented plugin installs and upgrades.
fn cancellable(args: &[String]) -> bool {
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
fn install(mut cmd: Command) -> std::io::Result<std::process::Output> {
    let mut slot = INSTALL.lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return Err(std::io::Error::other("another download is in progress"));
    }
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
    *slot = Some(child);
    drop(slot);
    let mut delay_ms = 25;
    let status = loop {
        let mut slot = INSTALL.lock().unwrap_or_else(|p| p.into_inner());
        match slot
            .as_mut()
            .filter(|child| child.id() == pid)
            .map(Child::try_wait)
        {
            Some(Ok(Some(status))) => {
                *slot = None;
                break status;
            }
            Some(Ok(None)) => {}
            Some(Err(e)) => {
                if let Some(mut c) = slot.take() {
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

/// True when `s` starts with a multi-character URI scheme (`https:`, `http:`, `mailto:`, etc.),
/// distinguishing URLs from Windows drive letters like `D:/...`.
#[cfg(any(windows, test))]
fn is_url_target(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let bytes = scheme.as_bytes();
    bytes.len() > 1
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Normalize a Windows target for `explorer.exe`: local filesystem paths convert `/` to `\`
/// and strip any `\\?\` verbatim prefix from canonicalization, while URLs stay unchanged (#203).
#[cfg(any(windows, test))]
fn normalize_windows_outside_target(target: &std::ffi::OsStr) -> std::ffi::OsString {
    let Some(s) = target.to_str() else {
        return target.to_os_string();
    };
    if is_url_target(s) {
        return target.to_os_string();
    }
    let normalized = s.replace('/', "\\");
    let stripped = if let Some(rest) = normalized
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| normalized.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\")
        && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && rest.as_bytes().get(1..3) == Some(b":\\")
    {
        rest.to_string()
    } else {
        normalized
    };
    std::ffi::OsString::from(stripped)
}

#[cfg(any(windows, test))]
fn resolve_windows_folder_target(folder: &std::path::Path) -> std::ffi::OsString {
    let resolved = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    normalize_windows_outside_target(resolved.as_os_str())
}

#[cfg(windows)]
enum WindowsSystemTool {
    Explorer,
    Cmd,
    PowerShell,
}

#[cfg(windows)]
impl WindowsSystemTool {
    fn resolve(self) -> Result<PathBuf, String> {
        static EXPLORER: OnceLock<PathBuf> = OnceLock::new();
        static CMD: OnceLock<PathBuf> = OnceLock::new();
        static POWERSHELL: OnceLock<PathBuf> = OnceLock::new();

        let slot = match self {
            Self::Explorer => &EXPLORER,
            Self::Cmd => &CMD,
            Self::PowerShell => &POWERSHELL,
        };
        if let Some(cached) = slot.get() {
            return Ok(cached.clone());
        }

        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
        }

        let mut buffer = [0; 260];
        // SAFETY: the buffer is writable for the given number of UTF-16 units.
        let len = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if len == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if len as usize >= buffer.len() {
            return Err("Windows directory exceeds the buffer".into());
        }
        let root = PathBuf::from(OsString::from_wide(&buffer[..len as usize]));
        let path = root.join(match self {
            Self::Explorer => "explorer.exe",
            Self::Cmd => r"System32\cmd.exe",
            Self::PowerShell => r"System32\WindowsPowerShell\v1.0\powershell.exe",
        });
        if !path.is_absolute() || !path.is_file() {
            return Err(format!(
                "missing Windows system executable: {}",
                path.display()
            ));
        }
        Ok(slot.get_or_init(|| path).clone())
    }
}

/// Open a web address or a folder in the system browser, mail app or file manager, outside the window.
fn open_outside(target: &std::ffi::OsStr) -> Result<(), String> {
    #[cfg(windows)]
    let normalized = normalize_windows_outside_target(target);
    #[cfg(windows)]
    let target = normalized.as_os_str();
    #[cfg(windows)]
    let mut cmd = Command::new(WindowsSystemTool::Explorer.resolve()?);
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    // explorer.exe returns 1 even when it opened the target, so only a failed start counts.
    cmd.arg(target).spawn().map(drop).map_err(|e| e.to_string())
}

fn open_folder(folder: &std::path::Path) -> Result<(), String> {
    if !folder.is_dir() {
        return Err(format!("{} is not a folder", folder.display()));
    }
    #[cfg(windows)]
    return open_outside(&resolve_windows_folder_target(folder));
    #[cfg(not(windows))]
    return open_outside(folder.as_os_str());
}

/// The `start` line that opens Codex: a quoted window title first, then the program.
#[cfg(any(windows, test))]
const CODEX_START: &str = r#"start "Codex" codex"#;

/// Open Codex in its own terminal window (#573): at start it lists the hooks that need review, so the user can trust
/// Footnote's. Fixed program and folder; the page passes nothing.
#[tauri::command]
async fn open_codex(window: tauri::WebviewWindow) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(|| {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .ok_or("no home folder")?;
        #[cfg(windows)]
        let mut cmd = {
            // `start` gives Codex a new console window, in front. The title must be quoted verbatim: `Command::args` leaves
            // `Codex` bare, `start` then runs it as the program and `codex` becomes the first prompt (#631).
            use std::os::windows::process::CommandExt;
            let mut c = Command::new(WindowsSystemTool::Cmd.resolve()?);
            c.arg("/c").raw_arg(CODEX_START);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("x-terminal-emulator");
            c.args(["-e", "codex"]);
            c
        };
        cmd.current_dir(home)
            .spawn()
            .map(drop)
            .map_err(|e| format!("could not start Codex: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The support links: only these fixed addresses can be opened (decided 17 Nov; the install page added for #472).
#[tauri::command]
async fn open_support(window: tauri::WebviewWindow, to: String) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    let url = match to.as_str() {
        "issues" => "https://gitlab.com/johanproust/footnote/-/issues/new",
        "install" => "https://gitlab.com/johanproust/footnote/-/releases/permalink/latest",
        "email" => "mailto:johan.velocity.lab@pm.me?subject=Footnote",
        "litellm" => "https://models.litellm.ai",
        // The licence texts the Models screen explains (22 Nov 2026).
        "license:mit" => "https://opensource.org/license/mit",
        "license:apache-2.0" => "https://www.apache.org/licenses/LICENSE-2.0",
        "license:cc-by-nc-4.0" => "https://creativecommons.org/licenses/by-nc/4.0/",
        _ => return Err("unknown support address".into()),
    };
    tauri::async_runtime::spawn_blocking(move || open_outside(url.as_ref()))
        .await
        .map_err(|e| e.to_string())?
}

/// A measurement report the catalogue cites (`BENCHMARKS.md` or `BENCHMARKS.md#<anchor>`), as its page on the
/// project's site. Anything else (another file, `..`, a query or a scheme) gives `None`.
fn receipt_url(path: &str) -> Option<String> {
    let ok = match path.strip_prefix("BENCHMARKS.md") {
        Some("") => true,
        Some(rest) => rest.strip_prefix('#').is_some_and(|anchor| {
            (1..=80).contains(&anchor.len())
                && anchor
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        }),
        None => false,
    };
    ok.then(|| format!("https://gitlab.com/johanproust/footnote/-/blob/main/{path}"))
}

/// Open the measurement behind an option's cost (#472), on the project's site.
#[tauri::command]
async fn open_receipt(window: tauri::WebviewWindow, path: String) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    let url = receipt_url(&path).ok_or("not a measurement report")?;
    tauri::async_runtime::spawn_blocking(move || open_outside(url.as_ref()))
        .await
        .map_err(|e| e.to_string())?
}

/// Open the folder holding an agent's pending skill change, so the user can read its files before approving (#472). The
/// window names the skill only: the folder comes from the engine's `skills diff`, never from the page.
#[tauri::command]
async fn open_skill_folder(
    window: tauri::WebviewWindow,
    name: String,
    project: Option<String>,
) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut args = vec!["skills".to_string(), "diff".into(), name];
        if let Some(p) = project {
            args.extend(["--project".into(), p]);
        }
        let diff = run_footnote(args)?;
        let folder = PathBuf::from(
            diff["folder"]
                .as_str()
                .ok_or("the engine named no folder")?,
        );
        open_folder(&folder)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn is_known_project_path(projects: &Value, candidate: &Path) -> bool {
    projects["projects"].as_array().is_some_and(|list| {
        list.iter().any(|p| {
            p["path"]
                .as_str()
                .is_some_and(|known_path| paths_match(Path::new(known_path), candidate))
        })
    })
}

/// Open a project's folder in the file manager (the Projects screen, 22 Nov 2026). Only a folder the engine's own project
/// list names opens, so the page cannot open an arbitrary path.
#[tauri::command]
async fn open_project_folder(window: tauri::WebviewWindow, path: String) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        // Names and folders only: the full list reads git in every project, which the click does not need.
        let projects = run_footnote(vec!["projects".into(), "--quick".into()])?;
        if !is_known_project_path(&projects, Path::new(&path)) {
            return Err("not a Footnote project".into());
        }
        open_folder(std::path::Path::new(&path))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Open a project source file at a specific line in the user's configured editor (#659).
/// Validates the path stays inside a known Footnote project root and returns a structured
/// fallback indicator when the file is missing or no editor is configured.
#[tauri::command]
async fn open_source_location(
    window: tauri::WebviewWindow,
    root: String,
    path: String,
    line: Option<u32>,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        let projects = run_footnote(vec!["projects".into(), "--quick".into()])?;
        let known = projects["projects"].as_array().is_some_and(|list| {
            list.iter().any(|p| {
                p["path"]
                    .as_str()
                    .is_some_and(|known_path| paths_match(Path::new(known_path), Path::new(&root)))
            })
        });
        if !known {
            return Err("not a Footnote project".into());
        }
        source_location::open_source_location(Path::new(&root), &path, line).map(|o| o.to_json())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn paths_match(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

static UPDATE_LOCK: Mutex<()> = Mutex::new(());
static HOTKEY_OPERATION_LOCK: Mutex<()> = Mutex::new(());

fn installer_in_updates(installer: &Path, state: &Path) -> bool {
    installer
        .parent()
        .is_some_and(|parent| paths_match(parent, &state.join("updates")))
}

/// Restart to update (22 Nov 2026): the page has already had the engine download and verify the installer
/// (`update --download`), so asking again returns the same verified file at once. This runs it with no window at all,
/// closes Footnote so its files can be replaced (the installer also stops the launcher and sets aside a `footnote.exe` an
/// agent still runs), and starts Footnote again when the installer is done. The path comes from the engine, never from
/// the page.
#[tauri::command]
async fn install_update(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        // The guard is leaked on success: the lock stays latched across the installer run and the quit, so a second
        // click cannot start another installer before the process exits. A failure drops it and lets the user retry.
        let guard = UPDATE_LOCK
            .try_lock()
            .map_err(|_| "an update is already in progress")?;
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
        run_installer(&installer)?;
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
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(any(windows, test))]
const INSTALLER_PATH_ENV: &str = "FOOTNOTE_INSTALLER_PATH";
#[cfg(any(windows, test))]
const LAUNCHER_PATH_ENV: &str = "FOOTNOTE_LAUNCHER_PATH";
#[cfg(any(windows, test))]
const INSTALLER_SCRIPT: &str = "Start-Process -FilePath $env:FOOTNOTE_INSTALLER_PATH -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait; Start-Process -FilePath $env:FOOTNOTE_LAUNCHER_PATH";
#[cfg(any(windows, test))]
const INSTALLER_ARGS: [&str; 6] = [
    "-NoProfile",
    "-NonInteractive",
    "-WindowStyle",
    "Hidden",
    "-Command",
    INSTALLER_SCRIPT,
];

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
struct InstallerCommandSpec {
    program: PathBuf,
    args: [&'static str; 6],
    env: [(&'static str, PathBuf); 2],
    creation_flags: u32,
}

fn is_link(p: &std::path::Path) -> bool {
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
fn validate_executable_path_syntax(path: &std::path::Path, label: &str) -> Result<(), String> {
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
fn validate_executable_path(path: &std::path::Path, label: &str) -> Result<(), String> {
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
fn build_installer_command_spec(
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
fn prepare_installer_command_spec(
    installer: &std::path::Path,
    launcher: &std::path::Path,
) -> Result<InstallerCommandSpec, String> {
    validate_executable_path(installer, "installer")?;
    validate_executable_path(launcher, "launcher")?;
    build_installer_command_spec(installer, launcher)
}

#[cfg(windows)]
fn run_installer(installer: &std::path::Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let spec = prepare_installer_command_spec(installer, &me)?;
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args).creation_flags(spec.creation_flags);
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    cmd.spawn().map(drop).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn run_installer(_: &std::path::Path) -> Result<(), String> {
    Err("in-app updates install the Windows installer; elsewhere run footnote-installer.sh".into())
}

fn restart_args(args: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    args.iter()
        .skip(1)
        .filter(|a| *a != "--tray")
        .cloned()
        .collect()
}

/// Cleanly stop any running Footnote daemon/embedding worker, finish any pending GPU add-on removal, and restart the
/// launcher (#677). Called silently when nothing is running, or after user confirmation when a worker is active.
#[tauri::command]
async fn restart_app(window: tauri::WebviewWindow, app: tauri::AppHandle) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        let got = run_footnote(vec!["gpu".into(), "restart".into()])?;
        stop_install();
        {
            let _guard = HOTKEY_OPERATION_LOCK
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            disable_global_hotkey();
        }
        RESTART_REQUESTED.store(true, Ordering::Release);
        QUIT_REQUESTED.store(true, Ordering::Release);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            app.exit(0);
        });
        Ok(got)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// File extensions the in-app picker may surface (#556, #135).
fn allowed_browse_file(
    path: &std::path::Path,
    gguf: Option<bool>,
    extensions: Option<&[String]>,
) -> bool {
    let Some(ext) = path.extension().and_then(|x| x.to_str()) else {
        return false;
    };
    if let Some(exts) = extensions {
        exts.iter()
            .map(|e| e.trim_start_matches('.'))
            .filter(|e| {
                ["gguf", "db", "fnbundle", "dll", "so", "dylib", "sig"]
                    .iter()
                    .any(|k| e.eq_ignore_ascii_case(k))
            })
            .any(|e| ext.eq_ignore_ascii_case(e))
    } else {
        gguf == Some(true) && ext.eq_ignore_ascii_case("gguf")
    }
}

/// One level of the app's folder browser (22 Nov 2026): the drives, or a folder's subfolders by name with whether each is
/// a git repository, plus matching `.gguf`, `.db` or `.fnbundle` files when requested (#556, #135). Names and sizes only,
/// nothing is read inside them; hidden and system entries are left out.
#[tauri::command]
async fn browse_folders(
    window: tauri::WebviewWindow,
    path: Option<String>,
    gguf: Option<bool>,
    extensions: Option<Vec<String>>,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || browse_folders_at(path, gguf, extensions))
        .await
        .map_err(|e| e.to_string())?
}

fn logical_drives() -> Vec<String> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLogicalDrives() -> u32;
        }
        // SAFETY: GetLogicalDrives takes no pointers and returns a 26-bit mask of present drives.
        let mask = unsafe { GetLogicalDrives() };
        (0..26u8)
            .filter(|i| mask & (1u32 << i) != 0)
            .map(|i| format!("{}:/", (b'A' + i) as char))
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec!["/".into()]
    }
}

fn browse_folders_at(
    path: Option<String>,
    gguf: Option<bool>,
    extensions: Option<Vec<String>>,
) -> Result<Value, String> {
    let drives = logical_drives();
    let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .ok();
        return Ok(
            serde_json::json!({"path": null, "parent": null, "drives": drives, "home": home, "folders": []}),
        );
    };
    if crate::allowlist::is_windows_special_path(&path) {
        return Err("network, device and drive-relative paths are not supported".into());
    }
    let dir = PathBuf::from(&path);
    ensure_no_symlinks(&dir)?;
    let canonical = dir
        .canonicalize()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let canon = canonical.to_string_lossy();
    if canon.starts_with(r"\\?\UNC\")
        || canon.starts_with(r"\\.\")
        || canon.starts_with(r"\??\UNC\")
    {
        return Err("network and device paths are not supported".into());
    }
    let has_git = |p: &Path| std::fs::symlink_metadata(p.join(".git")).is_ok();
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            !name.starts_with('.')
                && !name.starts_with('$')
                && e.file_type().is_ok_and(|t| !t.is_symlink())
                && !hidden(e)
        })
        .collect();
    entries.sort_by_cached_key(|e| e.file_name().to_string_lossy().to_lowercase());
    let show_files = gguf == Some(true) || extensions.as_ref().is_some_and(|e| !e.is_empty());
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for e in &entries {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if folders.len() < 2000 {
                let p = e.path();
                folders.push(serde_json::json!({
                    "name": e.file_name().to_string_lossy(),
                    "path": p.to_string_lossy().replace('\\', "/"),
                    "git": has_git(&p),
                }));
            }
        } else if show_files && ft.is_file() && files.len() < 2000 {
            let p = e.path();
            if allowed_browse_file(&p, gguf, extensions.as_deref()) {
                files.push(serde_json::json!({
                    "name": e.file_name().to_string_lossy(),
                    "path": p.to_string_lossy().replace('\\', "/"),
                    "bytes": e.metadata().map_or(0, |m| m.len()),
                }));
            }
        }
    }
    Ok(serde_json::json!({
        "path": dir.to_string_lossy().replace('\\', "/"),
        "parent": dir.parent().map(|p| p.to_string_lossy().replace('\\', "/")),
        "git": has_git(&dir),
        "drives": drives,
        "folders": folders,
        "files": files,
    }))
}

#[cfg(windows)]
fn hidden(e: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    e.metadata()
        .is_ok_and(|m| m.file_attributes() & (HIDDEN | SYSTEM) != 0)
}

#[cfg(not(windows))]
fn hidden(_: &std::fs::DirEntry) -> bool {
    false
}

/// Stop the model, GPU add-on or plugin download in progress, if any. Returns whether one was running.
#[tauri::command]
async fn cancel_install(window: tauri::WebviewWindow) -> bool {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return false;
    }
    tauri::async_runtime::spawn_blocking(stop_install)
        .await
        .unwrap_or(false)
}

/// Stop the download in `INSTALL`, if any. Returns whether one was running.
fn stop_install() -> bool {
    let mut slot = INSTALL.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mut c) = slot.take() {
        let _ = c.kill();
        let _ = c.wait();
        true
    } else {
        false
    }
}

/// Format a UNIX timestamp (seconds) as a UTC `YYYY-MM-DD` date without external crates.
fn utc_date_from_secs(secs: u64) -> String {
    // Howard Hinnant's civil-from-days algorithm (public domain).
    let z = (secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}

fn today_utc_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    utc_date_from_secs(secs)
}

/// Validate a quick-captured memory and serialize the JSON array sent on stdin to `footnote remember`.
fn build_remember_payload(
    text: &str,
    scope: &str,
    kind: &str,
    tags: &[String],
    observed_at: &str,
) -> Result<(String, Option<String>), String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("memory text cannot be empty".into());
    }
    if text.chars().count() > 2000 {
        return Err("memory text must be at most 2000 characters".into());
    }
    if !matches!(kind, "fact" | "preference" | "fix" | "session") {
        return Err(format!("unsupported memory kind: {kind}"));
    }
    let scope = scope.trim();
    let scope = if scope.is_empty() || scope.eq_ignore_ascii_case("user") {
        "global"
    } else {
        scope
    };
    if scope != "global" && !plain(scope) {
        return Err("invalid project scope".into());
    }
    if tags.len() > 10 {
        return Err("at most 10 tags are allowed".into());
    }
    let mut clean_tags = Vec::with_capacity(tags.len());
    for t in tags {
        let trimmed = t.trim();
        if trimmed.is_empty() || trimmed.len() > 40 || trimmed.chars().any(char::is_control) {
            return Err(format!("invalid tag: {trimmed}"));
        }
        if !clean_tags.iter().any(|x| x == trimmed) {
            clean_tags.push(trimmed.to_string());
        }
    }
    let payload = serde_json::json!([{
        "text": text,
        "kind": kind,
        "scope": scope,
        "observed_at": observed_at,
        "tags": clean_tags,
    }]);
    let json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    let project_arg = (scope != "global").then(|| scope.to_string());
    Ok((json, project_arg))
}

fn launcher_state_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("FOOTNOTE_STATE_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
    };
    base.map(|b| b.join("footnote"))
        .ok_or_else(|| "cannot determine per-user state directory".to_string())
}

#[cfg(windows)]
fn windows_program_data() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_ProgramData = {62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}
    const FOLDERID_PROGRAM_DATA: Guid = Guid {
        data1: 0x62AB_5D82,
        data2: 0xFDC1,
        data3: 0x4DC3,
        data4: [0xA9, 0xDD, 0x07, 0x0D, 0x1D, 0x49, 0x5D, 0x97],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            flags: u32,
            token: *mut core::ffi::c_void,
            out_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: `FOLDERID_PROGRAM_DATA` is a valid GUID and `raw` is a stack out-pointer;
    // any buffer allocated by `SHGetKnownFolderPath` is freed via `CoTaskMemFree`.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_PROGRAM_DATA,
            0,
            std::ptr::null_mut(),
            &raw mut raw,
        )
    };
    let path = if hr >= 0 && !raw.is_null() {
        let mut len = 0usize;
        // SAFETY: `SHGetKnownFolderPath` succeeded with a NUL-terminated UTF-16 buffer.
        while unsafe { *raw.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `raw` points to `len` valid `u16` elements.
        let slice = unsafe { std::slice::from_raw_parts(raw, len) };
        let os = OsString::from_wide(slice);
        (!os.is_empty()).then(|| PathBuf::from(os))
    } else {
        None
    };
    if !raw.is_null() {
        // SAFETY: `raw` was returned by `SHGetKnownFolderPath`.
        unsafe { CoTaskMemFree(raw.cast()) };
    }
    path
}

fn launcher_policy_path() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(p) = std::env::var_os("FOOTNOTE_POLICY_FILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    #[cfg(windows)]
    {
        windows_program_data().map(|d| d.join("footnote").join("policy.json"))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from("/etc/footnote/policy.json"))
    }
}

fn ensure_no_symlinks(path: &Path) -> Result<(), String> {
    // A relative path is resolved against the working directory first, so its ancestors are the real ones.
    let abs = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for ancestor in abs.ancestors() {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        match std::fs::symlink_metadata(ancestor) {
            // `is_link` also treats NTFS junctions and any reparse point as links.
            Ok(_) if is_link(ancestor) => {
                return Err(format!(
                    "{} must not traverse a symlink or junction",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", ancestor.display())),
        }
    }
    Ok(())
}

const MAX_SETTINGS_BYTES: usize = 4 * 1024 * 1024;

/// Reads at most `max + 1` bytes, so a caller can tell "over the limit" from
/// "fits" without ever holding more than one byte past the limit in memory.
fn read_limited<R: std::io::Read>(reader: R, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    reader.take(max as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_json_object_bounded(path: &Path) -> Result<Option<serde_json::Map<String, Value>>, String> {
    ensure_no_symlinks(path)?;
    // Open once and judge the open handle, so the file cannot change between an `exists()` and the read (TOCTOU).
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if meta.len() > MAX_SETTINGS_BYTES as u64 {
        return Err(format!("{} exceeds size limit", path.display()));
    }
    let bytes =
        read_limited(file, MAX_SETTINGS_BYTES).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(format!("{} exceeds size limit", path.display()));
    }
    let v: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let obj = v
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{} must hold a JSON object", path.display()))?;
    Ok(Some(obj))
}

fn resolve_memory_settings_from(
    state: &Path,
    policy_path: Option<&Path>,
) -> Result<(bool, PathBuf), String> {
    let policy_path =
        policy_path.ok_or_else(|| "cannot determine system company policy path".to_string())?;
    let mut settings = read_json_object_bounded(&state.join("memory.json"))?.unwrap_or_default();
    if let Some(policy) = read_json_object_bounded(policy_path)? {
        let empty = policy.is_empty() || (policy.len() == 1 && policy.contains_key("plugins"));
        let options = if empty {
            None
        } else {
            Some(
                policy
                    .get("options")
                    .and_then(Value::as_object)
                    .ok_or("company policy: expected an options object")?,
            )
        };
        for (key, forced) in options.into_iter().flatten() {
            if forced.get("value").is_none_or(Value::is_null) {
                return Err(format!(
                    "company policy: option {key} must have a non-null value"
                ));
            }
            if let Some(name) = key.strip_prefix("memory.") {
                settings.insert(name.to_string(), forced["value"].clone());
            }
        }
    }
    let enabled = settings
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let db = settings
        .get("db")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.join("memory.db"));
    Ok((enabled, db))
}

fn remember_memory_with(
    payload: &str,
    project_arg: Option<&str>,
    engine_bin: Option<&Path>,
    state: &Path,
    policy_path: Option<&Path>,
) -> Result<Value, String> {
    let (enabled, db) = resolve_memory_settings_from(state, policy_path)?;
    if !enabled {
        return Err("Footnote Memory is switched off. Turn it on from Overview.".into());
    }

    let mut cmd = Command::new(engine_bin.ok_or("ENGINE_MISSING")?);
    cmd.arg("--db").arg(&db).arg("remember");
    if let Some(project) = project_arg {
        cmd.args(["--project", project]);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(map_spawn_error)?;
    let write_result = if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin.write_all(payload.as_bytes())
    } else {
        Ok(())
    };
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    write_result.map_err(|e| format!("failed to send memory to engine: {e}"))?;
    decode_engine_output(&out)
}

/// Save one memory captured from the Quick Palette (#87, #220). Resolves `memory.enabled` and the database path locally
/// without spawning `footnote status`, then pipes the validated JSON payload directly to `footnote --db <db> remember`.
#[tauri::command]
async fn remember_memory(
    window: tauri::WebviewWindow,
    text: String,
    scope: Option<String>,
    kind: Option<String>,
    tags: Option<Vec<String>>,
) -> Result<Value, String> {
    require_window(&window, MAIN_OR_PALETTE)?;
    tauri::async_runtime::spawn_blocking(move || {
        let scope = scope.unwrap_or_else(|| "global".into());
        let kind = kind.unwrap_or_else(|| "fact".into());
        let tags = tags.unwrap_or_default();
        let (payload, project_arg) =
            build_remember_payload(&text, &scope, &kind, &tags, &today_utc_date())?;
        let state = launcher_state_dir()?;
        let policy_path = launcher_policy_path();
        remember_memory_with(
            &payload,
            project_arg.as_deref(),
            engine().as_deref(),
            &state,
            policy_path.as_deref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Format a Win32 `RegisterHotKey` error code into an actionable user message.
#[cfg(any(windows, test))]
fn hotkey_error_message(code: u32) -> String {
    const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;
    if code == ERROR_HOTKEY_ALREADY_REGISTERED {
        format!("{QUICK_PALETTE_SHORTCUT} is already used by another app.")
    } else {
        format!("Could not register {QUICK_PALETTE_SHORTCUT} (Windows error {code}).")
    }
}

#[cfg(windows)]
struct HotkeyHandle {
    thread_id: u32,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
static HOTKEY_STATE: Mutex<Option<HotkeyHandle>> = Mutex::new(None);

#[cfg(windows)]
fn is_hotkey_registered() -> bool {
    HOTKEY_STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some()
}

#[cfg(not(windows))]
fn is_hotkey_registered() -> bool {
    false
}

#[cfg(windows)]
fn enable_global_hotkey(app: &tauri::AppHandle) -> Result<(), String> {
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
fn enable_global_hotkey(_app: &tauri::AppHandle) -> Result<(), String> {
    Err("Global shortcut is available on Windows.".into())
}

#[cfg(windows)]
fn disable_global_hotkey() {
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
fn disable_global_hotkey() {}

#[cfg(windows)]
fn cursor_position() -> Option<(i32, i32)> {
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
fn cursor_position() -> Option<(i32, i32)> {
    None
}

static HOTKEY_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn set_hotkey_error(err: Option<String>) {
    *HOTKEY_ERROR.lock().unwrap_or_else(|p| p.into_inner()) = err;
}

fn last_hotkey_error() -> Option<String> {
    HOTKEY_ERROR
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

fn parse_hotkey_config(v: &Value) -> (bool, bool, Option<String>) {
    (
        v["value"].as_bool().unwrap_or(false),
        v["locked"].as_bool().unwrap_or(false),
        v["reason"].as_str().map(String::from),
    )
}

const QUICK_PALETTE_HOTKEY_KEY: &str = "launcher.quick_palette_hotkey";

fn read_hotkey_config() -> Result<(bool, bool, Option<String>), String> {
    run_footnote(vec![
        "config".into(),
        "get".into(),
        QUICK_PALETTE_HOTKEY_KEY.into(),
    ])
    .map(|v| parse_hotkey_config(&v))
}

fn set_hotkey_config(enabled: bool) -> Result<Value, String> {
    run_footnote(vec![
        "config".into(),
        "set".into(),
        QUICK_PALETTE_HOTKEY_KEY.into(),
        if enabled { "true" } else { "false" }.into(),
    ])
}

fn read_hotkey_config_with_retry<F>(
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

fn hotkey_status_json(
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

fn build_hotkey_status(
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
async fn get_quick_palette_hotkey(window: tauri::WebviewWindow) -> Result<Value, String> {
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
async fn set_quick_palette_hotkey(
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

/// Docked physical position for the non-movable mini info bubble and the last tray anchor point.
static MINI_DOCK: Mutex<Option<tauri::PhysicalPosition<i32>>> = Mutex::new(None);
static MINI_LAST_SNAP: Mutex<Option<tauri::PhysicalPosition<i32>>> = Mutex::new(None);
static TRAY_ANCHOR: Mutex<Option<(i32, i32)>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BoxRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl BoxRect {
    fn right(self) -> i32 {
        self.x + self.w
    }
    fn bottom(self) -> i32 {
        self.y + self.h
    }
    fn contains(self, (px, py): (i32, i32)) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

fn clamp_range(val: i32, min: i32, max: i32) -> i32 {
    if max < min { min } else { val.clamp(min, max) }
}

/// Compute physical top-left coordinates for the mini info bubble inside `work`, hugging whichever edge holds the taskbar
/// (inferred from `work` vs `monitor`) and centered near `anchor` along that edge when known.
fn dock_position(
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

fn tray_anchor(rect: tauri::Rect, click: tauri::PhysicalPosition<f64>, scale: f64) -> (i32, i32) {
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

fn monitor_box(m: &tauri::Monitor) -> BoxRect {
    let p = m.position();
    let s = m.size();
    BoxRect {
        x: p.x,
        y: p.y,
        w: i32::try_from(s.width).unwrap_or(i32::MAX),
        h: i32::try_from(s.height).unwrap_or(i32::MAX),
    }
}

fn dock_mini(window: &tauri::WebviewWindow, anchor: Option<(i32, i32)>) {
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

fn should_snap_mini_moved(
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

fn request_quit(app: &tauri::AppHandle) {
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
fn palette_position(work: BoxRect, win_w: i32, win_h: i32, scale: f64) -> (i32, i32) {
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

fn should_dismiss_palette_on_blur(shown_at: Option<Instant>, now: Instant) -> bool {
    shown_at.is_none_or(|t| now.saturating_duration_since(t) >= PALETTE_BLUR_GRACE)
}

fn should_dismiss_palette_event(
    is_visible: bool,
    has_pending_reveal: bool,
    shown_at: Option<Instant>,
    now: Instant,
) -> bool {
    is_visible && !has_pending_reveal && should_dismiss_palette_on_blur(shown_at, now)
}

fn position_palette(window: &tauri::WebviewWindow) {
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

fn should_prevent_exit(quit_requested: bool) -> bool {
    !quit_requested
}

fn sanitize_route(raw: Option<&str>) -> String {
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

fn resolve_reopen_route(requested: Option<&str>, last: Option<&str>) -> String {
    match requested {
        Some(r) => sanitize_route(Some(r)),
        None => sanitize_route(last),
    }
}

fn main_route_init_script(route: &str) -> String {
    let hash = serde_json::to_string(&format!("#/{}", sanitize_route(Some(route))))
        .unwrap_or_else(|_| "\"#/overview\"".into());
    format!("window.location.hash = {hash};")
}

fn register_pending_reveal_in(
    map: &mut HashMap<String, PendingReveal>,
    label: &str,
    token: u64,
    size_before: Option<(u32, u32)>,
) {
    map.insert(label.to_string(), PendingReveal { token, size_before });
}

fn take_pending_reveal_in(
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

fn should_redock_after_show(before: Option<(u32, u32)>, after: Option<(u32, u32)>) -> bool {
    after.is_some() && before != after
}

fn mini_outer_size(window: &tauri::WebviewWindow) -> Option<(u32, u32)> {
    window
        .outer_size()
        .ok()
        .filter(|s| s.width > 0 && s.height > 0)
        .map(|s| (s.width, s.height))
}

fn has_pending_reveal(label: &str) -> bool {
    PENDING_REVEALS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .is_some_and(|map| map.contains_key(label))
}

fn clear_pending_reveal(label: &str) {
    if let Some(map) = PENDING_REVEALS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_mut()
    {
        map.remove(label);
    }
}

fn destroy_window(app: &tauri::AppHandle, label: &str) {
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
fn set_last_route(window: tauri::WebviewWindow, route: String) {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return;
    }
    let clean = sanitize_route(Some(&route));
    *LAST_ROUTE.lock().unwrap_or_else(|p| p.into_inner()) = Some(clean);
}

fn record_reopen_start_in(map: &mut HashMap<String, Instant>, label: &str, now: Instant) {
    map.insert(label.to_string(), now);
}

fn take_reopen_start_in(map: &mut HashMap<String, Instant>, label: &str) -> Option<Instant> {
    map.remove(label)
}

fn record_reopen_start(label: &str) {
    let mut guard = REOPEN_START.lock().unwrap_or_else(|p| p.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    record_reopen_start_in(map, label, Instant::now());
}

fn record_reopen_ready(label: &str) -> Option<u64> {
    let start = {
        let mut guard = REOPEN_START.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_mut()
            .and_then(|map| take_reopen_start_in(map, label))
    }?;
    let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    *LAST_REOPEN_MS.lock().unwrap_or_else(|p| p.into_inner()) = Some(ms);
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

fn reveal_pending_window(app: &tauri::AppHandle, label: &str, expected_token: Option<u64>) -> bool {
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

fn schedule_reveal_fallback(app: &tauri::AppHandle, label: &str, size_before: Option<(u32, u32)>) {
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
fn report_ready(window: tauri::WebviewWindow) -> Option<u64> {
    let label = window.label().to_string();
    reveal_pending_window(window.app_handle(), &label, None);
    record_reopen_ready(&label)
}

fn show_main_at(app: &tauri::AppHandle, route: Option<&str>) {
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

fn show_mini_at(app: &tauri::AppHandle, anchor: Option<(i32, i32)>) {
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

fn finish_palette_show(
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

fn show_palette_at(app: &tauri::AppHandle) {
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
fn toggle_palette(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("palette")
        && w.is_visible().unwrap_or(false)
    {
        let _ = w.destroy();
        return;
    }
    show_palette_at(app);
}

fn should_toggle_mini_close(is_visible: bool, has_pending_reveal: bool) -> bool {
    is_visible || has_pending_reveal
}

fn toggle_mini(app: &tauri::AppHandle, anchor: Option<(i32, i32)>) {
    if let Some(w) = app.get_webview_window("mini")
        && should_toggle_mini_close(w.is_visible().unwrap_or(false), has_pending_reveal("mini"))
    {
        destroy_window(app, "mini");
        return;
    }
    show_mini_at(app, anchor);
}

#[tauri::command(async)]
fn show_mini(window: tauri::WebviewWindow, app: tauri::AppHandle) {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || show_mini_at(&app_copy, None));
}

#[tauri::command(async)]
fn show_main(window: tauri::WebviewWindow, app: tauri::AppHandle, route: Option<String>) {
    if !window_allowed(window.label(), ALL_WINDOWS) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || show_main_at(&app_copy, route.as_deref()));
}

#[tauri::command(async)]
fn show_palette(window: tauri::WebviewWindow, app: tauri::AppHandle) {
    if !window_allowed(window.label(), MAIN_ONLY) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || show_palette_at(&app_copy));
}

#[tauri::command(async)]
fn close_palette(window: tauri::WebviewWindow, app: tauri::AppHandle) {
    if !window_allowed(window.label(), PALETTE_ONLY) {
        return;
    }
    let app_copy = app.clone();
    let _ = app.run_on_main_thread(move || destroy_window(&app_copy, "palette"));
}

/// Show one of the two windows and destroy the other: one Footnote WebView2 window at a time, zero while in tray.
fn show(app: &tauri::AppHandle, label: &str) {
    if label == "mini" {
        show_mini_at(app, None);
    } else {
        show_main_at(app, None);
    }
}

/// Clip the opaque, frameless mini window to the same radius as its CSS border.
#[cfg(windows)]
fn round_mini(window: &tauri::Window, size: tauri::PhysicalSize<u32>, scale: f64) {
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
fn tray_only(args: &[String]) -> bool {
    args.iter().any(|a| a == "--tray")
}

fn main() {
    let exit_code = tauri::Builder::default()
        // One Footnote at a time: launching it again (the shortcut, or startup while it runs) opens the running one's window
        // instead of a second tray icon.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !tray_only(&args) {
                show(app, "main");
            }
        }))
        .invoke_handler(tauri::generate_handler![
            footnote,
            cancel_install,
            open_support,
            open_codex,
            open_skill_folder,
            open_receipt,
            open_project_folder,
            open_source_location,
            browse_folders,
            install_update,
            restart_app,
            show_mini,
            show_main,
            show_palette,
            close_palette,
            get_quick_palette_hotkey,
            set_quick_palette_hotkey,
            remember_memory,
            set_last_route,
            report_ready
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
                let _guard = HOTKEY_OPERATION_LOCK
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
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
                    let target = *MINI_DOCK.lock().unwrap_or_else(|p| p.into_inner());
                    let mut last_snap = MINI_LAST_SNAP.lock().unwrap_or_else(|p| p.into_inner());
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
                let shown = *PALETTE_SHOWN_AT.lock().unwrap_or_else(|p| p.into_inner());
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
    if RESTART_REQUESTED.load(Ordering::Acquire)
        && let Ok(exe) = std::env::current_exe()
    {
        let args = restart_args(&std::env::args_os().collect::<Vec<_>>());
        let _ = Command::new(exe).args(args).spawn();
    }
    std::process::exit(exit_code);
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
        resolve_memory_settings_from, resolve_reopen_route, resolve_windows_folder_target,
        sanitize_route, should_dismiss_palette_event, should_dismiss_palette_on_blur,
        should_prevent_exit, should_redock_after_show, take_pending_reveal_in, tray_only,
        utc_date_from_secs,
    };
    #[cfg(windows)]
    use super::{WindowsSystemTool, windows_engine_on_path};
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
        assert_eq!(CODEX_START, "start \"Codex\" codex");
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
            assert_ne!(super::engine(), std::env::current_dir().ok());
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
}
