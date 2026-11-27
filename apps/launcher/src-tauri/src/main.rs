//! Footnote One's window. It draws from the `footnote` engine, run as a child process for each read: the window holds no
//! data of its own and can only run the commands in `allowed`: reads, turning a product on or off, and installing a model
//! (the one network step, started by a click, cancellable).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The model download in progress, so `cancel_install` can stop it.
static INSTALL: Mutex<Option<Child>> = Mutex::new(None);
/// Set before an explicit quit/restart so `RunEvent::ExitRequested` lets the process exit with zero windows open.
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Last active screen/view in the main window so reopening from the tray restores it.
static LAST_ROUTE: Mutex<Option<String>> = Mutex::new(None);
/// Timestamp of the most recent `show_main` window-creation request for reopen-to-first-paint instrumentation.
static REOPEN_START: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_REOPEN_MS: Mutex<Option<u64>> = Mutex::new(None);
/// Timestamp when the Quick Palette window was shown, to avoid spurious focus-loss during WebView2 startup.
static PALETTE_SHOWN_AT: Mutex<Option<Instant>> = Mutex::new(None);

const QUICK_PALETTE_SHORTCUT: &str = "Ctrl+Shift+Space";
const PALETTE_WIDTH: f64 = 640.0;
const PALETTE_HEIGHT: f64 = 460.0;
const PALETTE_BLUR_GRACE: Duration = Duration::from_millis(350);

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

/// A skill or project name as an argument: never an option, no control characters, bounded.
fn plain(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && !s.starts_with('-') && !s.chars().any(char::is_control)
}

/// A valid model name: a catalogue one (lowercase ASCII, digits, dashes) or an imported one (also `_` and `.`), never a path.
fn model_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// A local file or folder path as an argument: bounded, no option prefix, no control characters, never a URL scheme.
fn local_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 1024
        && !s.starts_with('-')
        && !s.chars().any(char::is_control)
        && !s.contains("://")
}

/// The engine commands the window may run: read-only ones and a few reversible writes: a product's on/off switch, the
/// skill-rewriting switch (a company policy still wins, enforced by the engine), approving or refusing an agent's
/// pending skill change, switching installed models, browsing/forgetting memories, and managing corpora.
fn allowed(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["status"]
        | ["projects"]
        | ["projects", "--quick"]
        | ["activity"]
        | ["jobs"]
        | ["gain"]
        | ["models", "list"]
        | ["corpora"]
        | ["docs", "list"]
        | ["docs", "auto"]
        | ["memory-list"] => true,
        ["docs", "auto", project] => plain(project),
        ["docs", "auto", "--yes" | "--no", project] => plain(project),
        ["docs", "remove", site] => plain(site),
        ["docs", "remove", site, "--version", version] => plain(site) && plain(version),
        ["code", name, "--root", root] => !name.starts_with('-') && local_path(root),
        ["activity" | "usage" | "gain", "--days", d] => d.parse::<u16>().is_ok(),
        ["usage", "--days", d, "--sync-prices"] => d.parse::<u16>().is_ok(),
        ["code-map", "--root", root] => local_path(root),
        // Parser graph of one project (no `--deep`, so no project code runs). The engine refuses a missing folder.
        ["code-index", root] => plain(root),
        // The impact radius before a change: a read, like `code`.
        ["code-impact", name, "--root", root] => !name.starts_with('-') && local_path(root),
        // The query follows `--`, so text starting with a dash is never read as an option.
        ["find", "--", q] => !q.trim().is_empty() && q.chars().count() <= 500,
        // One model by its catalogue name; the engine refuses names it does not know.
        ["models", "install", name] => model_name(name),
        // Switch which installed models Memory uses (1 to 3 valid catalogue names).
        // Load a GGUF model (#556): the file the user picked in the window's browser; the engine checks it is an embedding model.
        ["models", "import", file] => plain(file) && file.to_ascii_lowercase().ends_with(".gguf"),
        ["models", "use", m1] => model_name(m1),
        ["models", "use", m1, m2] => model_name(m1) && model_name(m2),
        ["models", "use", m1, m2, m3] => model_name(m1) && model_name(m2) && model_name(m3),
        // Browse memories and forget one by numeric id from the Memory screen.
        ["memory-list", "--limit", l, "--offset", o] => {
            l.parse::<usize>().is_ok() && o.parse::<usize>().is_ok()
        }
        ["memory-list", "--project", p, "--limit", l, "--offset", o] => {
            plain(p) && l.parse::<usize>().is_ok() && o.parse::<usize>().is_ok()
        }
        ["memory-list", "--kind", k, "--limit", l, "--offset", o] => {
            plain(k) && l.parse::<usize>().is_ok() && o.parse::<usize>().is_ok()
        }
        [
            "memory-list",
            "--project",
            p,
            "--kind",
            k,
            "--limit",
            l,
            "--offset",
            o,
        ] => plain(p) && plain(k) && l.parse::<usize>().is_ok() && o.parse::<usize>().is_ok(),
        // Forget rejects a pending global preference (#207); memory-restore approves it.
        ["forget" | "memory-restore", id] => id.parse::<i64>().is_ok(),
        // Remove a corpus registration from Library (never deletes the database file on disk).
        ["corpora", "remove", p] => {
            !p.is_empty() && !p.starts_with('-') && !p.chars().any(char::is_control)
        }
        // Index a local folder offline and register its corpus, attach a Footnote `.db`, or install a local `.fnbundle` (#135).
        ["corpora", "index", folder] => local_path(folder),
        ["corpora", "add", file] => local_path(file) && file.to_ascii_lowercase().ends_with(".db"),
        ["docs", "install", file] => {
            local_path(file) && file.to_ascii_lowercase().ends_with(".fnbundle")
        }
        // Unregister every missing corpus path from `corpora.json` (never touches files on disk, #122).
        ["corpora", "prune", "--missing"] => true,
        [
            "config",
            "set",
            "memory.enabled"
            | "library.enabled"
            | "code.enabled"
            | "memory.skills"
            | "memory.skill_rewrite"
            | "memory.resident"
            | "library.embed_paused"
            | "library.auto_docs"
            | "library.crawler_enabled"
            | "launcher.quick_palette_hotkey"
            | "memory.lean_rules",
            "true" | "false",
        ] => true,
        // User-configured directory for locally indexed folder corpora (#123); empty resets to `<state>/corpora/`.
        ["config", "set", "library.corpora_dir", dir] => dir.is_empty() || local_path(dir),
        ["config", "get", "launcher.quick_palette_hotkey"] => true,
        [
            "config",
            "set",
            "library.embed_effort",
            "low" | "medium" | "high",
        ] => true,
        [
            "config",
            "set",
            "memory.lean_prose",
            "off" | "lite" | "full" | "ultra",
        ] => true,
        ["docs", "pause" | "resume"] => true,
        // Keep in memory (#555): how long the models stay loaded after the last recall, in whole seconds.
        ["config", "set", "memory.idle_seconds", s] => s.parse::<u32>().is_ok_and(|s| s > 0),
        // The options catalogue (what each option gains and costs) and the review queue: reads.
        ["options"] | ["memory-review"] | ["skills", "list"] | ["skills", "sync"] => true,
        // An agent's pending change to a skill's scripts: the user reads its diff (#472), then serves or refuses it (#457).
        // Nothing runs it.
        ["skills", "approve" | "reject" | "diff", name] => plain(name),
        [
            "skills",
            "approve" | "reject" | "diff",
            name,
            "--project",
            project,
        ] => plain(name) && plain(project),
        ["code-map", "--root", root, "--depth", d] => local_path(root) && d.parse::<u8>().is_ok(),
        // One block's files (#504): a folder path from the map, nothing else.
        ["code-map", "--root", root, "--block", b] => {
            local_path(root)
                && plain(b)
                && b.chars()
                    .all(|c| c.is_alphanumeric() || "/\\._- ".contains(c))
        }
        // The commit button (22 Nov 2026): queue or withdraw the engine's fixed commit-and-push request for the next agent
        // turn in a project. The window names the project only; the text is the engine's.
        ["agent-ask", project] | ["agent-ask", project, "--cancel"] => plain(project),
        // The commit button: the agent last used in the project commits and pushes now, unattended, with the engine's fixed
        // request (Claude Code may run git only).
        ["agent-commit", project] => plain(project),
        // The Projects screen's Ignore button and its undo: Footnote stops listing and recording a project (22 Nov 2026).
        ["projects", "ignore" | "unignore", project] => plain(project),
        // Add project: the folder the user picked in the window's folder browser.
        ["projects", "add", folder] => plain(folder),
        // Options (22 Nov 2026): compare with the latest GitHub release, fetch and verify its installer (run by
        // `install_update`, never by the page), and reconnect the agents whose hooks or MCP server are missing.
        ["update", "--check"] | ["update", "--download"] => true,
        // Opt-in Vulkan GPU add-on (#677): exact fixed subcommands only.
        ["gpu", "enable" | "disable" | "restart"] => true,
        ["install", "--memory"] => true,
        ["install", "--memory", "--agent", agent] => {
            matches!(
                *agent,
                "codex"
                    | "claude-code"
                    | "grok"
                    | "deepseek-harness"
                    | "antigravity"
                    | "antigravity (t3-code)"
                    | "antigravity (GEMINI_HOME)"
            ) || (plain(agent)
                && agent.ends_with(')')
                && (agent.starts_with("claude-code (.claude")
                    || agent.starts_with("antigravity (t3-code: ")))
        }
        _ => false,
    }
}

/// Where the engine is: `FOOTNOTE_BIN`, beside this app, the per-user install folder on Windows, then PATH.
fn engine() -> PathBuf {
    if let Some(p) = std::env::var_os("FOOTNOTE_BIN") {
        return p.into();
    }
    let exe = if cfg!(windows) {
        "footnote.exe"
    } else {
        "footnote"
    };
    let beside = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(exe)));
    let installed = std::env::var_os("LOCALAPPDATA")
        .map(|l| PathBuf::from(l).join("Programs").join("footnote").join(exe));
    [beside, installed.filter(|_| cfg!(windows))]
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
        .unwrap_or_else(|| exe.into())
}

/// Run one allowed engine command and return its JSON. Errors are the engine's own message, or `ENGINE_MISSING`.
#[tauri::command(async)]
fn footnote(args: Vec<String>) -> Result<Value, String> {
    if !allowed(&args) {
        return Err(format!(
            "not allowed from the window: footnote {}",
            args.join(" ")
        ));
    }
    let mut cmd = Command::new(engine());
    cmd.args(&args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashes over the app
    }
    let missing = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => "ENGINE_MISSING".to_string(),
        _ => e.to_string(),
    };
    let out = if (args.first().is_some_and(|a| a == "models")
        && args.get(1).is_some_and(|a| a == "install"))
        || args.as_slice() == ["gpu", "enable"]
    {
        install(cmd).map_err(missing)?
    } else {
        cmd.output().map_err(missing)?
    };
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

/// Run a model install so it can be cancelled: the child stays in `INSTALL` while it runs. The engine downloads to `.partial`
/// files renamed only when complete and hash-checked, so a cancelled install leaves no model half-installed.
fn install(mut cmd: Command) -> std::io::Result<std::process::Output> {
    let mut slot = INSTALL.lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return Err(std::io::Error::other("another download is in progress"));
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let pid = child.id();
    let (out, err) = (
        child.stdout.take().expect("piped"),
        child.stderr.take().expect("piped"),
    );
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
                *slot = None;
                return Err(e);
            }
            None => return Err(std::io::Error::other("cancelled")),
        }
        drop(slot);
        std::thread::sleep(std::time::Duration::from_millis(200));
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

/// Open a web address or a folder in the system browser, mail app or file manager, outside the window.
fn open_outside(target: &std::ffi::OsStr) -> Result<(), String> {
    #[cfg(windows)]
    let normalized = normalize_windows_outside_target(target);
    #[cfg(windows)]
    let target = normalized.as_os_str();
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("explorer.exe");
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

/// Open Codex in its own terminal window (#573): at start it lists the hooks that need review, so the user can trust
/// Footnote's. Fixed program and folder; the page passes nothing.
#[tauri::command]
fn open_codex() -> Result<(), String> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .ok_or("no home folder")?;
    #[cfg(windows)]
    let mut cmd = {
        // `start` gives Codex a new console window, in front.
        let mut c = std::process::Command::new("cmd.exe");
        c.args(["/c", "start", "Codex", "codex"]);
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
}

/// The support links: only these fixed addresses can be opened (decided 17 Nov; the install page added for #472).
#[tauri::command]
fn open_support(to: String) -> Result<(), String> {
    let url = match to.as_str() {
        "issues" => "https://github.com/bobcat88/footnote/issues/new",
        "install" => "https://github.com/bobcat88/footnote/releases/latest",
        "email" => "mailto:johan.velocity.lab@pm.me?subject=Footnote",
        "litellm" => "https://models.litellm.ai",
        // The licence texts the Models screen explains (22 Nov 2026).
        "license:mit" => "https://opensource.org/license/mit",
        "license:apache-2.0" => "https://www.apache.org/licenses/LICENSE-2.0",
        "license:cc-by-nc-4.0" => "https://creativecommons.org/licenses/by-nc/4.0/",
        _ => return Err("unknown support address".into()),
    };
    open_outside(url.as_ref())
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
    ok.then(|| format!("https://github.com/bobcat88/footnote/blob/main/{path}"))
}

/// Open the measurement behind an option's cost (#472), on the project's site.
#[tauri::command]
fn open_receipt(path: String) -> Result<(), String> {
    let url = receipt_url(&path).ok_or("not a measurement report")?;
    open_outside(url.as_ref())
}

/// Open the folder holding an agent's pending skill change, so the user can read its files before approving (#472). The
/// window names the skill only: the folder comes from the engine's `skills diff`, never from the page.
#[tauri::command(async)]
fn open_skill_folder(name: String, project: Option<String>) -> Result<(), String> {
    let mut args = vec!["skills".to_string(), "diff".into(), name];
    if let Some(p) = project {
        args.extend(["--project".into(), p]);
    }
    let diff = footnote(args)?;
    let folder = PathBuf::from(
        diff["folder"]
            .as_str()
            .ok_or("the engine named no folder")?,
    );
    open_folder(&folder)
}

/// Open a project's folder in the file manager (the Projects screen, 22 Nov 2026). Only a folder the engine's own project
/// list names opens, so the page cannot open an arbitrary path.
#[tauri::command(async)]
fn open_project_folder(path: String) -> Result<(), String> {
    // Names and folders only: the full list reads git in every project, which the click does not need.
    let projects = footnote(vec!["projects".into(), "--quick".into()])?;
    let known = projects["projects"].as_array().is_some_and(|list| {
        list.iter()
            .any(|p| p["path"].as_str() == Some(path.as_str()))
    });
    if !known {
        return Err("not a Footnote project".into());
    }
    open_folder(std::path::Path::new(&path))
}

/// Restart to update (22 Nov 2026): the page has already had the engine download and verify the installer
/// (`update --download`), so asking again returns the same verified file at once. This runs it with no window at all,
/// closes Footnote so its files can be replaced (the installer also stops the launcher and sets aside a `footnote.exe` an
/// agent still runs), and starts Footnote again when the installer is done. The path comes from the engine, never from
/// the page.
#[tauri::command(async)]
fn install_update(app: tauri::AppHandle) -> Result<Value, String> {
    let got = footnote(vec!["update".into(), "--download".into()])?;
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
    let in_updates = installer
        .parent()
        .and_then(|d| d.file_name())
        .is_some_and(|d| d == "updates");
    if !(installer.is_file()
        && in_updates
        && name.starts_with("Footnote-Setup-")
        && name.ends_with("-x64.exe"))
    {
        return Err(format!("not a Footnote installer: {}", installer.display()));
    }
    run_installer(&installer)?;
    // Leave a moment for the reply to reach the page, then free the launcher's files for the installer.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        request_quit(&app);
    });
    Ok(got)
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
    program: &'static str,
    args: [&'static str; 6],
    env: [(&'static str, PathBuf); 2],
    creation_flags: u32,
}

#[cfg(any(windows, test))]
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
        program: "powershell.exe",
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

/// Cleanly stop any running Footnote daemon/embedding worker, finish any pending GPU add-on removal, and restart the
/// launcher (#677). Called silently when nothing is running, or after user confirmation when a worker is active.
#[tauri::command(async)]
fn restart_app(app: tauri::AppHandle) -> Result<Value, String> {
    let got = footnote(vec!["gpu".into(), "restart".into()])?;
    QUIT_REQUESTED.store(true, Ordering::Release);
    app.request_restart();
    Ok(got)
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
    let lower = ext.to_ascii_lowercase();
    if let Some(exts) = extensions {
        exts.iter()
            .map(|e| e.trim_start_matches('.'))
            .filter(|e| matches!(e.to_ascii_lowercase().as_str(), "gguf" | "db" | "fnbundle"))
            .any(|e| lower == e.to_ascii_lowercase())
    } else {
        gguf == Some(true) && lower == "gguf"
    }
}

/// One level of the app's folder browser (22 Nov 2026): the drives, or a folder's subfolders by name with whether each is
/// a git repository, plus matching `.gguf`, `.db` or `.fnbundle` files when requested (#556, #135). Names and sizes only,
/// nothing is read inside them; hidden and system entries are left out.
#[tauri::command(async)]
fn browse_folders(
    path: Option<String>,
    gguf: Option<bool>,
    extensions: Option<Vec<String>>,
) -> Result<Value, String> {
    let drives: Vec<String> = if cfg!(windows) {
        (b'A'..=b'Z')
            .map(|c| format!("{}:/", c as char))
            .filter(|d| std::path::Path::new(d).is_dir())
            .collect()
    } else {
        vec!["/".into()]
    };
    let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .ok();
        return Ok(
            serde_json::json!({"path": null, "parent": null, "drives": drives, "home": home, "folders": []}),
        );
    };
    let dir = PathBuf::from(&path);
    let entries: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            !name.starts_with('.') && !name.starts_with('$') && !hidden(e)
        })
        .collect();
    let show_files = gguf == Some(true) || extensions.as_ref().is_some_and(|e| !e.is_empty());
    let mut files: Vec<Value> = entries
        .iter()
        .filter(|_| show_files)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| allowed_browse_file(&e.path(), gguf, extensions.as_deref()))
        .take(2000)
        .map(|e| {
            serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "path": e.path().to_string_lossy().replace('\\', "/"),
                "bytes": e.metadata().map_or(0, |m| m.len()),
            })
        })
        .collect();
    files.sort_by_key(|f| f["name"].as_str().unwrap_or_default().to_lowercase());
    let mut folders: Vec<Value> = entries
        .iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .take(2000)
        .map(|e| {
            let p = e.path();
            serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "path": p.to_string_lossy().replace('\\', "/"),
                "git": p.join(".git").exists(),
            })
        })
        .collect();
    folders.sort_by_key(|f| f["name"].as_str().unwrap_or_default().to_lowercase());
    Ok(serde_json::json!({
        "path": dir.to_string_lossy().replace('\\', "/"),
        "parent": dir.parent().map(|p| p.to_string_lossy().replace('\\', "/")),
        "git": dir.join(".git").exists(),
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

/// Stop the model download in progress, if any. Returns whether one was running.
#[tauri::command]
fn cancel_install() -> bool {
    let child = INSTALL.lock().unwrap_or_else(|p| p.into_inner()).take();
    child.is_some_and(|mut c| {
        let _ = c.kill();
        let _ = c.wait();
        true
    })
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

/// Save one memory captured from the Quick Palette (#87). Resolves the memory database path from `footnote status` so the
/// frontend never names a file path, then pipes the validated JSON payload to `footnote --db <db> remember`.
#[tauri::command(async)]
fn remember_memory(
    text: String,
    scope: Option<String>,
    kind: Option<String>,
    tags: Option<Vec<String>>,
) -> Result<Value, String> {
    let scope = scope.unwrap_or_else(|| "global".into());
    let kind = kind.unwrap_or_else(|| "fact".into());
    let tags = tags.unwrap_or_default();
    let (payload, project_arg) =
        build_remember_payload(&text, &scope, &kind, &tags, &today_utc_date())?;

    let status = footnote(vec!["status".into()])?;
    let mem = &status["products"]["memory"];
    if mem["built"] == false {
        return Err("Footnote Memory is not in this build.".into());
    }
    if mem["enabled"] == false {
        return Err("Footnote Memory is switched off. Turn it on from Overview.".into());
    }
    let db = mem["db"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("the engine reported no memory database path")?;

    let mut cmd = Command::new(engine());
    cmd.args(["--db", db, "remember"]);
    if let Some(project) = project_arg {
        cmd.args(["--project", &project]);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "ENGINE_MISSING".to_string(),
        _ => e.to_string(),
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin
            .write_all(payload.as_bytes())
            .map_err(|e| format!("failed to send memory to engine: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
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

/// Format a Win32 `RegisterHotKey` error code into an actionable user message.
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
                while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                    if msg.message == WM_HOTKEY && msg.w_param == HOTKEY_ID as usize {
                        let app_copy = app_handle.clone();
                        let _ = app_handle.run_on_main_thread(move || toggle_palette(&app_copy));
                    }
                }
                UnregisterHotKey(0, HOTKEY_ID);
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
        unsafe {
            PostThreadMessageW(handle.thread_id, WM_QUIT, 0, 0);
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

fn read_hotkey_config() -> (bool, bool, Option<String>) {
    match footnote(vec![
        "config".into(),
        "get".into(),
        "launcher.quick_palette_hotkey".into(),
    ]) {
        Ok(v) => (
            v["value"].as_bool().unwrap_or(false),
            v["locked"].as_bool().unwrap_or(false),
            v["reason"].as_str().map(String::from),
        ),
        Err(_) => (false, false, None),
    }
}

fn hotkey_status_json(
    enabled: bool,
    locked: bool,
    reason: Option<String>,
    error: Option<String>,
) -> Value {
    serde_json::json!({
        "enabled": enabled,
        "registered": is_hotkey_registered(),
        "supported": cfg!(windows),
        "shortcut": QUICK_PALETTE_SHORTCUT,
        "locked": locked,
        "reason": reason,
        "error": error,
    })
}

#[tauri::command(async)]
fn get_quick_palette_hotkey() -> Value {
    let (enabled, locked, reason) = read_hotkey_config();
    hotkey_status_json(enabled, locked, reason, None)
}

#[tauri::command(async)]
fn set_quick_palette_hotkey(app: tauri::AppHandle, enabled: bool) -> Result<Value, String> {
    if enabled {
        footnote(vec![
            "config".into(),
            "set".into(),
            "launcher.quick_palette_hotkey".into(),
            "true".into(),
        ])?;
        if let Err(err) = enable_global_hotkey(&app) {
            let _ = footnote(vec![
                "config".into(),
                "set".into(),
                "launcher.quick_palette_hotkey".into(),
                "false".into(),
            ]);
            return Err(err);
        }
        Ok(hotkey_status_json(true, false, None, None))
    } else {
        disable_global_hotkey();
        footnote(vec![
            "config".into(),
            "set".into(),
            "launcher.quick_palette_hotkey".into(),
            "false".into(),
        ])?;
        Ok(hotkey_status_json(false, false, None, None))
    }
}

/// Docked physical position for the non-movable mini info bubble and the last tray anchor point.
static MINI_DOCK: Mutex<Option<tauri::PhysicalPosition<i32>>> = Mutex::new(None);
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
    *MINI_DOCK.lock().unwrap_or_else(|p| p.into_inner()) = Some(pos);
    let _ = window.set_position(tauri::Position::Physical(pos));
}

fn request_quit(app: &tauri::AppHandle) {
    disable_global_hotkey();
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

fn destroy_window(app: &tauri::AppHandle, label: &str) {
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.destroy();
    }
}

#[tauri::command]
fn set_last_route(route: String) {
    let clean = sanitize_route(Some(&route));
    *LAST_ROUTE.lock().unwrap_or_else(|p| p.into_inner()) = Some(clean);
}

#[tauri::command]
fn report_ready() -> Option<u64> {
    let start = REOPEN_START
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()?;
    let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    *LAST_REOPEN_MS.lock().unwrap_or_else(|p| p.into_inner()) = Some(ms);
    if let Some(path) = std::env::var_os("FOOTNOTE_BENCH_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "reopen_first_paint_ms={ms}");
        }
    }
    Some(ms)
}

fn show_main_at(app: &tauri::AppHandle, route: Option<&str>) {
    let target_route = {
        let mut slot = LAST_ROUTE.lock().unwrap_or_else(|p| p.into_inner());
        let resolved = resolve_reopen_route(route, slot.as_deref());
        *slot = Some(resolved.clone());
        resolved
    };
    if let Some(w) = app.get_webview_window("main") {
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
    *REOPEN_START.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    if let Ok(w) = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .initialization_script(main_route_init_script(&target_route))
        .title("Footnote")
        .inner_size(1440.0, 900.0)
        .min_inner_size(1100.0, 680.0)
        .decorations(false)
        .visible(false)
        .build()
    {
        let _ = w.show();
        let _ = w.set_focus();
        destroy_window(app, "mini");
        destroy_window(app, "palette");
    }
}

fn show_mini_at(app: &tauri::AppHandle, anchor: Option<(i32, i32)>) {
    if let Some(w) = app.get_webview_window("mini") {
        let _ = w.unminimize();
        dock_mini(&w, anchor);
        let _ = w.show();
        dock_mini(&w, anchor);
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
        let _ = w.show();
        dock_mini(&w, anchor);
        let _ = w.set_focus();
        destroy_window(app, "main");
        destroy_window(app, "palette");
    }
}

fn show_palette_at(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("palette") {
        let _ = w.unminimize();
        position_palette(&w);
        *PALETTE_SHOWN_AT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        let _ = w.show();
        let _ = w.set_focus();
        destroy_window(app, "mini");
        return;
    }
    *REOPEN_START.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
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
        #[cfg(windows)]
        if let (Ok(size), Ok(scale)) = (w.outer_size(), w.scale_factor()) {
            round_mini(&w.as_ref().window(), size, scale);
        }
        position_palette(&w);
        *PALETTE_SHOWN_AT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        let _ = w.show();
        let _ = w.set_focus();
        destroy_window(app, "mini");
    }
}

fn toggle_palette(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("palette")
        && w.is_visible().unwrap_or(false)
    {
        let _ = w.destroy();
        return;
    }
    show_palette_at(app);
}

fn toggle_mini(app: &tauri::AppHandle, anchor: Option<(i32, i32)>) {
    if let Some(w) = app.get_webview_window("mini")
        && w.is_visible().unwrap_or(false)
    {
        let _ = w.destroy();
        return;
    }
    show_mini_at(app, anchor);
}

#[tauri::command(async)]
fn show_mini(app: tauri::AppHandle) {
    show_mini_at(&app, None);
}

#[tauri::command(async)]
fn show_main(app: tauri::AppHandle, route: Option<String>) {
    show_main_at(&app, route.as_deref());
}

#[tauri::command(async)]
fn show_palette(app: tauri::AppHandle) {
    show_palette_at(&app);
}

#[tauri::command(async)]
fn close_palette(app: tauri::AppHandle) {
    destroy_window(&app, "palette");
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
    tauri::Builder::default()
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
                let (enabled, locked, _) = read_hotkey_config();
                if enabled && !locked {
                    let _ = enable_global_hotkey(&hotkey_app);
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
                    if let Some(target) = target
                        && *pos != target
                    {
                        let _ = window.set_position(tauri::Position::Physical(target));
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
                if should_dismiss_palette_on_blur(shown, Instant::now()) {
                    let app = window.app_handle().clone();
                    let _ = window
                        .app_handle()
                        .run_on_main_thread(move || destroy_window(&app, "palette"));
                }
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("build the Footnote window")
        .run(|_app, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = event
                && should_prevent_exit(QUIT_REQUESTED.load(Ordering::Acquire))
            {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::{
        BoxRect, CREATE_NO_WINDOW, INSTALLER_ARGS, INSTALLER_PATH_ENV, LAUNCHER_PATH_ENV, allowed,
        allowed_browse_file, build_installer_command_spec, build_remember_payload, dock_position,
        hotkey_error_message, main_route_init_script, normalize_windows_outside_target,
        palette_position, prepare_installer_command_spec, receipt_url, resolve_reopen_route,
        resolve_windows_folder_target, sanitize_route, should_dismiss_palette_on_blur,
        should_prevent_exit, tray_only, utc_date_from_secs,
    };
    use std::time::{Duration, Instant};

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
            Some("https://github.com/bobcat88/footnote/blob/main/BENCHMARKS.md")
        );
        assert_eq!(
            receipt_url("BENCHMARKS.md#embedding-model-comparison").as_deref(),
            Some(
                "https://github.com/bobcat88/footnote/blob/main/BENCHMARKS.md#embedding-model-comparison"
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

    fn ok(a: &str) -> bool {
        allowed(&a.split(' ').map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn only_read_commands_pass() {
        assert!(
            ok("status")
                && ok("jobs")
                && ok("models list")
                && ok("code lookup --root D:/p")
                && ok("code-map --root . --depth 2")
        );
        assert!(!ok("jobs --bad"));
        assert!(
            ok("install --memory") && !ok("install --memory --dry-run") && !ok("install --lean")
        );
        assert!(ok("install --memory --agent codex"));
        assert!(!ok("install --memory --agent unknown") && !ok("install --memory --agent --help"));
        assert!(allowed(
            &[
                "install",
                "--memory",
                "--agent",
                "antigravity (t3-code: profile-2)"
            ]
            .map(String::from)
        ));
        assert!(!ok("models remove jina-v5-nano") && !ok("uninstall --memory"));
        assert!(
            ok("update --check")
                && ok("update --download")
                && !ok("update --from C:/x.exe")
                && !ok("rollback")
        );
        assert!(
            ok("gpu enable")
                && ok("gpu disable")
                && ok("gpu restart")
                && !ok("gpu")
                && !ok("gpu status")
                && !ok("gpu enable --url https://example.com")
                && !ok("gpu enable extra")
                && !ok("config set library.embed_gpu true")
        );
        assert!(ok("forget 12") && !ok("forget abc"));
        assert!(ok("agent-ask footnote") && ok("agent-ask footnote --cancel"));
        assert!(
            ok("docs auto")
                && ok("docs auto myproj")
                && ok("docs auto --yes myproj")
                && ok("docs auto --no myproj")
                && !ok("docs auto --yes")
                && !ok("docs auto --bad myproj")
                && !ok("docs auto --yes myproj extra")
                && ok("config set library.auto_docs true")
                && ok("config set library.auto_docs false")
                && !ok("config set library.auto_docs maybe")
        );
        assert!(
            ok("agent-commit footnote") && !ok("agent-commit --all") && !ok("agent-commit a b")
        );
        assert!(
            ok("projects --quick")
                && ok("projects ignore scratch")
                && ok("projects unignore scratch")
        );
        assert!(
            ok("projects add D:/work/shop")
                && !ok("projects add --help")
                && !ok("projects add a b")
        );
        assert!(
            !ok("projects ignore --all")
                && !ok("projects ignore a b")
                && !ok("projects forget scratch")
        );
        assert!(
            !ok("agent-ask --cancel")
                && !ok("agent-ask a b")
                && !ok("agent-ask footnote --text hi")
        );
        assert!(
            ok("memory-restore 12")
                && !ok("memory-restore 1;x")
                && ok("docs list")
                && !ok("docs add x")
        );
        assert!(ok("code-index D:/x") && !ok("code-index --deep") && !ok("code-index a b"));
        assert!(!ok("code --root . --root") && !ok("code-map --root . --depth 2;rm"));
        assert!(
            ok("code-map --root . --block crates/code/src") && ok("code-map --root . --block src")
        );
        assert!(
            !ok("code-map --root . --block src;rm") && !ok("code-map --root . --block --depth")
        );
        assert!(!ok("code-map --root . --block src --depth 2"));
        assert!(
            ok("usage --days 30")
                && ok("usage --days 7 --sync-prices")
                && ok("activity --days 7")
                && ok("gain")
                && ok("gain --days 7")
                && !ok("usage --days x")
        );
        assert!(ok("config set code.enabled false") && ok("config set memory.enabled true"));
        assert!(
            ok("models install jina-v5-nano")
                && ok("models use gte-small")
                && ok("models use bekko-a8m gte-small")
                && !ok("models install --all")
                && !ok("models install a b")
                && !ok("models install ../x")
                && !ok("models remove gte-small")
                && !ok("models use ../x")
        );
        assert!(
            ok("find -- daemon") && ok("find -- --db") && !ok("find daemon") && !ok("find -- ")
        );
        assert!(
            ok("corpora")
                && ok("corpora remove D:/old/k.db")
                && ok("corpora index D:/notes")
                && !ok("corpora index --flag")
                && !ok("corpora index https://example.com/docs")
                && !ok("corpora index D:/notes --extra")
                && ok("corpora add D:/docs/atlas.db")
                && !ok("corpora add D:/docs/notes.txt")
                && !ok("corpora add https://example.com/a.db")
                && ok("docs install D:/bundles/react.fnbundle")
                && !ok("docs install https://example.com/react.fnbundle")
                && !ok("docs install D:/docs/atlas.db")
                && ok("corpora prune --missing")
                && !ok("corpora prune")
                && !ok("corpora prune --missing --dry-run")
                && !ok("corpora prune --missing extra")
        );
        assert!(allowed(&[
            "docs".into(),
            "install".into(),
            "D:/bundles/react.fnbundle".into()
        ]));
        assert!(!allowed(&[
            "docs".into(),
            "install".into(),
            "D:/bundles/react.fnbundle".into(),
            "--trust-key".into(),
            "deadbeef".into()
        ]));
        let exts = vec!["db".to_string(), "fnbundle".to_string()];
        assert!(allowed_browse_file(
            std::path::Path::new("D:/docs/atlas.DB"),
            None,
            Some(&exts)
        ));
        assert!(allowed_browse_file(
            std::path::Path::new("D:/docs/react.fnbundle"),
            None,
            Some(&exts)
        ));
        assert!(!allowed_browse_file(
            std::path::Path::new("D:/docs/readme.txt"),
            None,
            Some(&exts)
        ));
        assert!(!allowed_browse_file(
            std::path::Path::new("D:/docs/run.exe"),
            None,
            Some(&["exe".to_string()])
        ));
        assert!(allowed_browse_file(
            std::path::Path::new("D:/models/embed.gguf"),
            Some(true),
            None
        ));
        assert!(
            ok("config set library.crawler_enabled true")
                && ok("config set library.crawler_enabled false")
                && !ok("config set library.crawler_enabled maybe")
        );
        assert!(
            ok("config set library.corpora_dir D:/corpora")
                && allowed(&[
                    "config".into(),
                    "set".into(),
                    "library.corpora_dir".into(),
                    "".into()
                ])
                && !ok("config set library.corpora_dir https://example.com/c")
                && !ok("config set library.corpora_dir --bad")
                && !allowed(&[
                    "config".into(),
                    "set".into(),
                    "library.corpora_dir".into(),
                    "D:/bad\ndir".into()
                ])
        );
        assert!(
            ok("config set memory.resident false")
                && ok("config set memory.idle_seconds 1800")
                && ok("config set library.embed_paused true")
                && ok("config set library.embed_paused false")
                && ok("config set library.embed_effort low")
                && ok("config set library.embed_effort medium")
                && ok("config set library.embed_effort high")
                && ok("docs pause")
                && ok("docs resume")
                && ok("docs remove serde")
                && ok("docs remove serde --version 1.0")
                && !ok("docs remove --bad")
                && !ok("docs remove serde --version --bad")
                && !ok("docs remove serde extra")
                && !ok("config set library.embed_paused maybe")
                && !ok("config set library.embed_effort turbo")
                && !ok("config set library.embed_effort 4")
                && !ok("config set memory.idle_seconds 0")
                && !ok("config set memory.idle_seconds -5")
                && !ok("config set memory.idle_seconds 30m")
                && !ok("config set memory.resident maybe")
                && !ok("config set code.enabled maybe")
                && !ok("config set code.enabled")
                && ok("config set memory.lean_rules true")
                && ok("config set memory.lean_rules false")
                && !ok("config set memory.lean_rules maybe")
                && ok("config set memory.lean_prose off")
                && ok("config set memory.lean_prose lite")
                && ok("config set memory.lean_prose full")
                && ok("config set memory.lean_prose ultra")
                && !ok("config set memory.lean_prose turbo")
                && !ok("config set memory.lean_prose ")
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
        assert!(should_dismiss_palette_on_blur(
            Some(now),
            now + Duration::from_millis(400)
        ));
        assert!(should_dismiss_palette_on_blur(None, now));
        assert!(hotkey_error_message(1409).contains("already used"));
        assert!(hotkey_error_message(5).contains("error 5"));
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

            assert_eq!(spec.program, "powershell.exe");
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
        assert_eq!(spec.program, "powershell.exe");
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
            let status = std::process::Command::new("cmd.exe")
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
            "https://github.com/bobcat88/footnote/issues/new",
            "https://github.com/bobcat88/footnote/releases/latest",
            "https://github.com/bobcat88/footnote/blob/main/BENCHMARKS.md#embedding-model-comparison",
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
}
