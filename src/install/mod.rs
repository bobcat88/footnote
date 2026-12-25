//! Plug-and-play registration: point every detected agent at this corpus.
//!
//! Each agent's MCP entry runs `footnote --db <DB> mcp`, a thin stdio
//! front-end. The daemon, token and audit log are automatic, so the only thing
//! written here is "where is the corpus" — no secrets, no per-agent tuning.
use anyhow::{Context, Result, bail};
use footnote_core::portable;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const SERVER: &str = "footnote";

fn home() -> Result<PathBuf> {
    crate::home::home_dir().context("cannot determine the home directory")
}

/// Claude Code profiles besides the default one (#578). Claude Code reads `<dir>/settings.json` and `<dir>/.claude.json`
/// when started with `CLAUDE_CONFIG_DIR=<dir>`, so a profile kept that way never saw Footnote's hooks or MCP server.
/// Found from `CLAUDE_CONFIG_DIR` and from any other `~/.claude*` folder holding both `projects/` (its sessions) and
/// `.claude.json`, since the installer often runs without the variable. Only folders inside the home folder count.
/// Each is returned with its label, e.g. `claude-code (.claude-2)`.
fn claude_profiles(home: &Path) -> Vec<(String, PathBuf)> {
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    let default = canon(&home.join(".claude"));
    let home_canon = canon(home);
    let mut found: Vec<PathBuf> = Vec::new();
    let mut consider = |dir: PathBuf| {
        let Some(c) = canon(&dir) else { return };
        let inside = home_canon
            .as_ref()
            .is_some_and(|h| c.starts_with(h) && &c != h);
        if inside
            && Some(&c) != default.as_ref()
            && !found.iter().any(|f| canon(f).as_ref() == Some(&c))
        {
            found.push(dir);
        }
    };
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        let dir = PathBuf::from(dir);
        if dir.join("projects").is_dir() || dir.join("settings.json").is_file() {
            consider(dir);
        }
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".claude") && n != ".claude")
                && p.join("projects").is_dir()
                && p.join(".claude.json").is_file()
        })
        .collect();
    entries.sort();
    for dir in entries {
        consider(dir);
    }
    found
        .into_iter()
        .map(|dir| {
            let name = dir.file_name().map_or_else(
                || dir.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            (format!("claude-code ({name})"), dir)
        })
        .collect()
}

mod io;
mod lean;
mod memory;
mod quoting;
#[cfg(test)]
mod tests;

pub use lean::{lean, remove_rtk, uninstall_lean};
#[cfg(feature = "memory")]
pub use memory::{memory, memory_registrations, uninstall_memory};

#[cfg(not(windows))]
use io::append_once;
#[cfg(all(test, feature = "memory"))]
use io::remove_matching_hooks;
#[cfg(test)]
use io::{backup, merge_json, resolve_write_target};
use io::{write_codex_toml, write_json};
#[cfg(all(test, feature = "memory"))]
use lean::*;
use memory::agy_mcp_entry;
#[cfg(all(test, feature = "memory"))]
use memory::*;
use quoting::{checked, command};
#[cfg(not(windows))]
use quoting::{posix_path_entry, posix_path_line};
#[cfg(windows)]
use quoting::{windows_path_entry, windows_task_command};

fn skip_daemon_env_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn register_daemon(db: &Path, dry_run: bool) -> Value {
    let endpoint = crate::daemon::endpoint_name(db);
    let task = format!("footnote-{}", endpoint.trim_start_matches("footnote-"));
    let skip_daemon =
        skip_daemon_env_enabled(std::env::var_os("FOOTNOTE_INSTALL_SKIP_DAEMON").as_deref());
    #[cfg(windows)]
    {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => return json!({"task": task, "status": format!("error: {e}")}),
        };
        let command = match windows_task_command(&exe, db) {
            Ok(command) => command,
            Err(e) => return json!({"task": task, "status": format!("error: {e}")}),
        };
        if dry_run {
            return json!({"task": task, "status": "dry-run", "command": command});
        }
        if skip_daemon {
            return json!({"task": task, "status": "skipped", "command": command});
        }
        let schtasks = match footnote_core::windows_system_executable("schtasks.exe") {
            Ok(exe) => exe,
            Err(e) => {
                return json!({"task": task, "status": format!("error: {e}"), "command": command});
            }
        };
        let created = std::process::Command::new(&schtasks)
            .args([
                "/create", "/f", "/tn", &task, "/sc", "onlogon", "/tr", &command,
            ])
            .output();
        match created {
            Ok(out) if out.status.success() => {
                let status = match std::process::Command::new(&schtasks)
                    .args(["/run", "/tn", &task])
                    .output()
                {
                    Ok(run_out) if run_out.status.success() => {
                        "registered at logon and started now".to_string()
                    }
                    Ok(run_out) => {
                        format!(
                            "registered at logon, but start failed (exit {})",
                            run_out.status
                        )
                    }
                    Err(e) => format!("registered at logon, but start failed ({e})"),
                };
                json!({
                    "task": task,
                    "status": status,
                    "command": command,
                })
            }
            Ok(out) => json!({
                "task": task,
                "status": "not registered",
                "detail": String::from_utf8_lossy(&out.stderr).trim().to_string(),
                "command": command,
            }),
            Err(e) => json!({"task": task, "status": format!("error: {e}"), "command": command}),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = dry_run; // nothing is registered here, so a dry run and a real run answer the same
        if !dry_run && skip_daemon {
            return json!({"task": task, "status": "skipped"});
        }
        json!({
            "task": task,
            "status": "manual on this platform",
            "hint": "run `footnote --db <DB> serve --mcp --daemon` from your session manager",
        })
    }
}

/// Register the corpus in detected agents.
pub fn run(db: &Option<PathBuf>, dry_run: bool) -> Result<Value> {
    let Some(db) = db.as_deref() else {
        bail!("--db is required: install registers a specific corpus");
    };
    let db = std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf());
    if !db.exists() {
        bail!(
            "corpus database {} does not exist; index a root first",
            db.display()
        );
    }
    let home = home()?;
    if !dry_run {
        crate::find::record_corpus(&db);
    }
    let entry = command(&db)?;
    checked(&db)?; // before any agent file is touched
    let mut report: Vec<Value> = Vec::new();

    let claude = home.join(".claude.json");
    let codex = home.join(".codex/config.toml");

    let mut targets: Vec<(String, PathBuf, bool)> = vec![
        (
            "claude-code".into(),
            claude.clone(),
            claude.exists() || home.join(".claude").exists(),
        ),
        (
            "codex".into(),
            codex.clone(),
            codex.parent().is_some_and(Path::exists),
        ),
        // Grok lists only its own config.toml servers (Codex keys).
        (
            "grok".into(),
            home.join(".grok/config.toml"),
            home.join(".grok").exists(),
        ),
    ];
    for (agent, dir) in claude_profiles(&home) {
        targets.push((agent, dir.join(".claude.json"), true));
    }
    let agy_dirs = antigravity_config_dirs(&home);
    if agy_dirs.is_empty() {
        targets.push((
            "antigravity".into(),
            home.join(".gemini/config/mcp_config.json"),
            false,
        ));
    } else {
        for (agent, cfg) in agy_dirs {
            targets.push((agent, cfg.join("mcp_config.json"), true));
        }
    }
    for (agent, path, detected) in targets {
        if !detected {
            report.push(json!({"agent": agent, "status": "not detected", "path": portable(&path)}));
            continue;
        }
        let status = if agent == "codex" || agent == "grok" {
            write_codex_toml(&path, &db, dry_run)?
        } else if agent.starts_with("antigravity") {
            write_json(&path, &agy_mcp_entry(&entry), dry_run)?
        } else {
            write_json(&path, &entry, dry_run)?
        };
        report.push(json!({"agent": agent, "status": status, "path": portable(&path)}));
    }

    Ok(json!({
        "dry_run": dry_run,
        "corpus": portable(&db),
        "entry": entry,
        "targets": report,
        "daemon": register_daemon(&db, dry_run),
        "note": "each agent runs `footnote --db <DB> mcp`; the daemon, token and audit log are automatic",
    }))
}

fn has_antigravity(home: &Path) -> bool {
    let g = home.join(".gemini");
    g.join("config").exists()
        || g.join("antigravity").exists()
        || g.join("antigravity-cli").exists()
}

/// T3 Code isolated Antigravity config dirs (`~/.t3/userdata/providers/antigravity/<hash>/config`)
/// and active `$GEMINI_HOME/config` when `GEMINI_HOME` points inside `home` (keeps isolated test homes clean).
pub(crate) fn t3_antigravity_config_dirs(home: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut push_unique = |label: &str, cfg: PathBuf| {
        let key = portable(&cfg).to_ascii_lowercase();
        if !out
            .iter()
            .any(|(_, p)| portable(p).to_ascii_lowercase() == key)
        {
            out.push((label.to_string(), cfg));
        }
    };
    let t3_root = home.join(".t3/userdata/providers/antigravity");
    if let Ok(entries) = std::fs::read_dir(&t3_root) {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| p.join("config").is_dir() || p.join("antigravity-acp").is_dir())
            .collect();
        dirs.sort();
        let multiple = dirs.len() > 1;
        for dir in dirs {
            let cfg = dir.join("config");
            if multiple {
                let Some(id) = dir.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                push_unique(&format!("antigravity (t3-code: {id})"), cfg);
            } else {
                push_unique("antigravity (t3-code)", cfg);
            }
        }
    }
    if let Some(gh) = std::env::var_os("GEMINI_HOME").filter(|v| !v.is_empty())
        && let Some(gh) = crate::home::canonical_subdir_of_home(&gh, home)
        && gh.is_dir()
    {
        push_unique("antigravity (GEMINI_HOME)", gh.join("config"));
    }
    out
}

/// All detected Antigravity config directories (`<cfg>` holding `mcp_config.json`, `hooks.json`, `skills/`):
/// 1. Standard `~/.gemini/config` when Antigravity is present.
/// 2. T3 Code isolated provider dirs `~/.t3/userdata/providers/antigravity/<hash>/config`.
/// 3. Active `$GEMINI_HOME/config` when `GEMINI_HOME` points inside `home` (keeps isolated test homes clean).
fn antigravity_config_dirs(home: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut push_unique = |label: String, cfg: PathBuf| {
        let key = portable(&cfg).to_ascii_lowercase();
        if !out
            .iter()
            .any(|(_, p)| portable(p).to_ascii_lowercase() == key)
        {
            out.push((label, cfg));
        }
    };
    if has_antigravity(home) {
        push_unique("antigravity".to_string(), home.join(".gemini/config"));
    }
    for (label, cfg) in t3_antigravity_config_dirs(home) {
        push_unique(label, cfg);
    }
    out
}

pub fn add_to_path(dry_run: bool) -> Result<Value> {
    let exe = std::env::current_exe().context("locate this executable")?;
    let dir = exe
        .parent()
        .context("locate parent folder of this executable")?;

    #[cfg(windows)]
    {
        let dir_str = dir.to_string_lossy().to_string();
        windows_path_entry(&dir_str)?;
        let powershell =
            footnote_core::windows_system_executable("WindowsPowerShell/v1.0/powershell.exe")?;
        let script = r#"
$ErrorActionPreference = 'Stop'
$dir = $env:FOOTNOTE_ADD_DIR
$dry = $env:FOOTNOTE_DRY_RUN -eq '1'
$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', -not $dry)
$cur = if ($k) { [string]$k.GetValue('Path', '', 'DoNotExpandEnvironmentNames') } else { '' }
$norm = { param($p) $p.Trim().Trim('"').TrimEnd('\').ToLowerInvariant() }
$target = & $norm $dir
$parts = @($cur -split ';' | Where-Object { $_.Trim() -ne '' })
if ($parts | Where-Object { (& $norm $_) -eq $target }) {
    Write-Output 'ALREADY'
    exit 0
}
if ($dry) {
    Write-Output 'WOULD_ADD'
    exit 0
}
if (-not $k) { $k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment') }
$next = ($parts + @($dir)) -join ';'
$k.SetValue('Path', $next, [Microsoft.Win32.RegistryValueKind]::ExpandString)
Add-Type -Namespace FnEnv -Name Native -MemberDefinition '[DllImport("user32.dll", SetLastError=true, CharSet=CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);'
$r = [UIntPtr]::Zero
[void][FnEnv.Native]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$r)
Write-Output 'ADDED'
"#;
        let out = std::process::Command::new(&powershell)
            .args(["-NoProfile", "-Command", script])
            .env("FOOTNOTE_ADD_DIR", &dir_str)
            .env("FOOTNOTE_DRY_RUN", if dry_run { "1" } else { "0" })
            .output()
            .context("update Windows User PATH")?;
        if !out.status.success() {
            bail!("failed to update Windows User PATH (exit {})", out.status);
        }
        let status_word = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if status_word == "ALREADY" {
            return Ok(json!({
                "dry_run": dry_run,
                "directory": portable(dir),
                "target": "Windows User PATH",
                "status": "already present",
            }));
        }
        Ok(json!({
            "dry_run": dry_run,
            "directory": portable(dir),
            "target": "Windows User PATH",
            "status": if dry_run { "would add" } else { "added" },
            "note": "open a new terminal or restart your agent so shells pick up the updated PATH",
        }))
    }

    #[cfg(not(windows))]
    {
        let home = home()?;
        let dir_posix = checked(dir)?;
        posix_path_entry(&dir_posix)?;
        let (_word, export_line) = posix_path_line(&dir_posix);
        let marker = export_line.trim_end_matches(" # footnote\n");
        let mut candidates = vec![home.join(".profile")];
        for rc in [".bashrc", ".zshrc"] {
            let p = home.join(rc);
            if p.exists() {
                candidates.push(p);
            }
        }
        let mut targets = Vec::new();
        for rc in candidates {
            let st = append_once(&rc, marker, &export_line, dry_run)?;
            let label = match (dry_run, st) {
                (true, "registered") => "would add",
                (false, "registered") => "added",
                (_, "already registered") => "already present",
                (_, other) => other,
            };
            targets.push(json!({"path": portable(&rc), "status": label}));
        }
        Ok(json!({
            "dry_run": dry_run,
            "directory": dir_posix,
            "targets": targets,
            "note": "open a new shell or source your profile so PATH takes effect",
        }))
    }
}

#[cfg(test)]
mod skip_daemon_tests {
    use super::{register_daemon, skip_daemon_env_enabled};
    use std::ffi::OsStr;
    use std::path::Path;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        prev: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(value: &str) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = std::env::var_os("FOOTNOTE_INSTALL_SKIP_DAEMON");
            // SAFETY: serialized by `ENV_LOCK`; nothing else in `install::` reads this var during tests.
            unsafe { std::env::set_var("FOOTNOTE_INSTALL_SKIP_DAEMON", value) };
            Self { prev, _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.prev.take() {
                // SAFETY: serialized by `self._lock`, restoring the prior environment state.
                Some(v) => unsafe { std::env::set_var("FOOTNOTE_INSTALL_SKIP_DAEMON", v) },
                // SAFETY: serialized by `self._lock`, restoring the prior environment state.
                None => unsafe { std::env::remove_var("FOOTNOTE_INSTALL_SKIP_DAEMON") },
            }
        }
    }

    #[test]
    fn register_daemon_honors_skip_daemon_env() {
        assert!(skip_daemon_env_enabled(Some(OsStr::new("1"))));
        assert!(skip_daemon_env_enabled(Some(OsStr::new("true"))));
        assert!(skip_daemon_env_enabled(Some(OsStr::new("TRUE"))));
        assert!(!skip_daemon_env_enabled(Some(OsStr::new("0"))));
        assert!(!skip_daemon_env_enabled(Some(OsStr::new(""))));
        assert!(!skip_daemon_env_enabled(None));

        for val in ["1", "true", "TRUE"] {
            let _guard = EnvGuard::set(val);
            let db = if cfg!(windows) {
                Path::new("C:/footnote-test/corpus.sqlite")
            } else {
                Path::new("/tmp/footnote-test/corpus.sqlite")
            };
            let out = register_daemon(db, false);
            assert_eq!(out["status"], "skipped", "value={val}, out={out}");
            if cfg!(windows) {
                assert!(out["command"].is_string(), "value={val}, out={out}");
            } else {
                assert!(out.get("command").is_none(), "value={val}, out={out}");
            }
        }
    }
}
