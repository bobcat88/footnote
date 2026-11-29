//! Plug-and-play registration: point every detected agent at this corpus.
//!
//! Each agent's MCP entry runs `footnote --db <DB> mcp`, a thin stdio
//! front-end. The daemon, token and audit log are automatic, so the only thing
//! written here is "where is the corpus" — no secrets, no per-agent tuning.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const SERVER: &str = "footnote";

fn home() -> Result<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .context("cannot determine the home directory")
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

/// Normalise for config files: on Windows, forward slashes avoid TOML/JSON escaping traps. Elsewhere `\` is a file-name
/// character like any other, so the path is kept as it is.
fn portable(path: &Path) -> String {
    let p = path.to_string_lossy();
    if cfg!(windows) {
        p.replace('\\', "/")
    } else {
        p.into_owned()
    }
}

/// [`portable`] for a path written into an agent config, a shell profile or a hook command. A control character, a
/// Unicode line break or a Unicode noncharacter is refused: the line-based readers here would split on a line break,
/// TOML forbids control characters raw, YAML parsers reject U+FFFE and U+FFFF, and a shell line cannot carry them.
fn config_path(path: &Path) -> Result<String> {
    let p = portable(path);
    if p.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}' | '\u{FDD0}'..='\u{FDEF}')
            || u32::from(c) & 0xFFFE == 0xFFFE
    }) {
        bail!(
            "{p:?} contains a control character, a line break or a Unicode noncharacter, which no agent config can hold"
        );
    }
    Ok(p)
}

/// A path as a TOML basic string, which is also a YAML double-quoted scalar: JSON string syntax is both once
/// [`config_path`] has refused control characters.
fn quoted_string(path: &Path) -> Result<String> {
    Ok(serde_json::to_string(&config_path(path)?)?)
}

fn command(db: &Path) -> Result<Value> {
    let exe = std::env::current_exe().context("locate this executable")?;
    Ok(json!({
        "command": config_path(&exe)?,
        "args": ["--db", config_path(db)?, "mcp"],
    }))
}

fn backup(path: &Path) -> Result<()> {
    if path.exists() {
        let mut backup_path = path.to_path_buf();
        let name = format!(
            "{}.{SERVER}-backup",
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        );
        backup_path.set_file_name(name);
        if !backup_path.exists() {
            std::fs::copy(path, &backup_path)?;
        }
    }
    Ok(())
}

fn write_json(path: &Path, entry: &Value, dry_run: bool) -> Result<&'static str> {
    merge_json(path, dry_run, |root| {
        let servers = root
            .entry("mcpServers".to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .with_context(|| format!("{}: mcpServers is not an object", path.display()))?;
        if servers.get(SERVER).is_some() {
            return Ok(false);
        }
        servers.insert(SERVER.to_string(), entry.clone());
        Ok(true)
    })
}

/// Read a JSON object file (missing or empty: `{}`), let `change` edit it, and write it back only when it changed,
/// with a one-time backup and an atomic replace.
fn merge_json(
    path: &Path,
    dry_run: bool,
    change: impl FnOnce(&mut serde_json::Map<String, Value>) -> Result<bool>,
) -> Result<&'static str> {
    let stamp = file_stamp(path);
    let mut root: Value = if path.exists() {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw)
                .with_context(|| format!("{} is not valid JSON", path.display()))?
        }
    } else {
        json!({})
    };
    let object = root
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", path.display()))?;
    if !change(object)? {
        return Ok("already registered");
    }
    if !dry_run {
        backup(path)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        replace_atomically(
            path,
            &stamp,
            format!("{}\n", serde_json::to_string_pretty(&root)?),
        )?;
    }
    Ok("registered")
}

/// (modified time, length) of a file, to notice a concurrent writer.
fn file_stamp(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Replace `path` through a temp file and a rename, so a crash never leaves a
/// half-written agent config. Agents such as Claude Code rewrite their own file
/// while running: if it changed since we read it, stop instead of overwriting.
fn replace_atomically(
    path: &Path,
    read_stamp: &Option<(std::time::SystemTime, u64)>,
    text: String,
) -> Result<()> {
    if &file_stamp(path) != read_stamp {
        bail!(
            "{} changed while it was being updated (the agent is probably running); close it and re-run install",
            path.display()
        );
    }
    let mut temp = path.to_path_buf();
    temp.set_file_name(format!(
        "{}.footnote-tmp",
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    std::fs::write(&temp, text).with_context(|| format!("write {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))
}

fn write_codex_toml(path: &Path, db: &Path, dry_run: bool) -> Result<&'static str> {
    codex_server(path, SERVER, db, dry_run)
}

/// The `[mcp_servers.<name>]` table (`header`) that runs `exe --db <db> mcp`.
fn codex_block(header: &str, exe: &Path, db: &Path) -> Result<String> {
    Ok(format!(
        "\n{header}\ncommand = {}\nargs = [\"--db\", {}, \"mcp\"]\n",
        quoted_string(exe)?,
        quoted_string(db)?
    ))
}

fn codex_server(path: &Path, name: &str, db: &Path, dry_run: bool) -> Result<&'static str> {
    let exe = std::env::current_exe().context("locate this executable")?;
    let header = format!("[mcp_servers.{name}]");
    let block = codex_block(&header, &exe, db)?;
    if !path.exists() {
        return append_once(path, &header, &block, dry_run);
    }
    let existing =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if !existing.contains(&header) {
        return append_once(path, &header, &block, dry_run);
    }
    if existing.contains(block.trim()) {
        return Ok("already registered");
    }
    if let Some(stripped) = without_toml_table(&existing, name) {
        if !dry_run {
            backup(path)?;
            let mut text = if stripped.trim().is_empty() {
                String::new()
            } else {
                stripped
            };
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&block);
            std::fs::write(path, text)?;
        }
        return Ok("registered");
    }
    Ok("already registered")
}

/// Append `block` to a text file unless `marker` is already in it (creating the file and its folder if needed).
fn append_once(path: &Path, marker: &str, block: &str, dry_run: bool) -> Result<&'static str> {
    let existing = if path.exists() {
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?
    } else {
        String::new()
    };
    if existing.contains(marker) {
        return Ok("already registered");
    }
    if !dry_run {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        backup(path)?;
        let mut text = existing.clone();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(block);
        std::fs::write(path, text)?;
    }
    Ok("registered")
}

/// Register a logon task that keeps one daemon per corpus running, then start it.
///
/// Task Scheduler owns the process, so the daemon inherits no agent handles —
/// the reason the proxy must never spawn it itself.
fn register_daemon(db: &Path, dry_run: bool) -> Value {
    let endpoint = crate::daemon::endpoint_name(db);
    let task = format!("footnote-{}", endpoint.trim_start_matches("footnote-"));
    #[cfg(windows)]
    {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => return json!({"task": task, "status": format!("error: {e}")}),
        };
        let command = format!(
            "\"{}\" --db \"{}\" serve --mcp --daemon",
            portable(&exe),
            portable(db)
        );
        if dry_run {
            return json!({"task": task, "status": "dry-run", "command": command});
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
                let _ = std::process::Command::new(&schtasks)
                    .args(["/run", "/tn", &task])
                    .output();
                json!({
                    "task": task,
                    "status": "registered at logon and started now",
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
    let entry = command(&db)?;
    if !dry_run {
        crate::find::record_corpus(&db);
    }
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

/// All detected Antigravity config directories (`<cfg>` holding `mcp_config.json`, `hooks.json`, `skills/`):
/// 1. Standard `~/.gemini/config` when Antigravity is present.
/// 2. T3 Code isolated provider dirs `~/.t3/userdata/providers/antigravity/<hash>/config`.
/// 3. Active `$GEMINI_HOME/config` when `GEMINI_HOME` points inside `home` (keeps isolated test homes clean).
fn antigravity_config_dirs(home: &Path) -> Vec<(String, PathBuf)> {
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
    if has_antigravity(home) {
        push_unique("antigravity", home.join(".gemini/config"));
    }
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
    if let Some(gh) = std::env::var_os("GEMINI_HOME").filter(|v| !v.is_empty()) {
        let gh = PathBuf::from(gh);
        if gh.starts_with(home) && gh.is_dir() {
            push_unique("antigravity (GEMINI_HOME)", gh.join("config"));
        }
    }
    out
}

#[cfg(feature = "memory")]
const MEMORY_SERVER: &str = "footnote-memory";
#[cfg(feature = "memory")]
fn is_memory_hook(command: &str) -> bool {
    if command.contains("memory_hook.py") {
        return true; // migrate the installed Python hook in place
    }
    fn exe_name(exe: &str) -> Option<&str> {
        exe.trim()
            .trim_matches(['\'', '"'])
            .rsplit(['/', '\\'])
            .next()
    }
    command.trim().strip_suffix(" hook").is_some_and(|exe| {
        // The Docker daemon's hook (scripts/docker-agents.*): `<docker> exec -i <container> footnote hook`. Counted as
        // ours so install replaces it instead of adding a second memory hook, and uninstall removes it.
        if let Some((docker, rest)) = exe.split_once(" exec -i ") {
            let mut it = rest.split_whitespace();
            if it.next().is_some() && it.next() == Some("footnote") && it.next().is_none() {
                return matches!(exe_name(docker), Some("docker" | "docker.exe"));
            }
        }
        matches!(exe_name(exe), Some("footnote" | "footnote.exe"))
    })
}

#[cfg(feature = "memory")]
/// Add or update an MCP server entry under `mcpServers` when missing or different.
fn add_server(path: &Path, name: &str, entry: &Value, dry_run: bool) -> Result<&'static str> {
    merge_json(path, dry_run, |root| {
        let servers = root
            .entry("mcpServers".to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .with_context(|| format!("{}: mcpServers is not an object", path.display()))?;
        if servers.get(name) == Some(entry) {
            return Ok(false);
        }
        servers.insert(name.to_string(), entry.clone());
        Ok(true)
    })
}

#[cfg(feature = "memory")]
/// Add the memory hook command to every listed event of a Claude-format `hooks` object, once.
fn add_hooks(
    path: &Path,
    events: &[(&str, u64)],
    command: &str,
    dry_run: bool,
) -> Result<&'static str> {
    merge_json(path, dry_run, |root| {
        let hooks = root
            .entry("hooks".to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .with_context(|| format!("{}: hooks is not an object", path.display()))?;
        let mut changed = false;
        for (event, timeout) in events {
            let list = hooks
                .entry(event.to_string())
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .with_context(|| format!("{}: hooks.{event} is not an array", path.display()))?;
            let mut found = false;
            for group in list.iter_mut() {
                for hook in group["hooks"].as_array_mut().into_iter().flatten() {
                    if hook["command"].as_str().is_some_and(is_memory_hook) {
                        found = true;
                        if hook["command"] != command {
                            hook["command"] = json!(command);
                            for key in ["command_windows", "commandWindows"] {
                                if hook.get(key).is_some() {
                                    hook[key] = json!(if command.starts_with('"') {
                                        format!("& {command}")
                                    } else {
                                        command.to_string()
                                    });
                                }
                            }
                            changed = true;
                        }
                    }
                }
            }
            if !found {
                list.push(
                    json!({"hooks": [{"type": "command", "command": command, "timeout": timeout}]}),
                );
                changed = true;
            }
        }
        Ok(changed)
    })
}

#[cfg(feature = "memory")]
/// Add or update the named `"footnote-memory"` hook entry in Antigravity's `~/.gemini/config/hooks.json`,
/// leaving all other named hooks untouched.
fn add_agy_hooks(path: &Path, command: &str, dry_run: bool) -> Result<&'static str> {
    let desired = json!({
        "SessionStart": [{"type": "command", "command": command, "timeout": 15}],
        "PreInvocation": [{"type": "command", "command": command, "timeout": 10}],
        "PreToolUse": [{
            "matcher": "edit_file|write_file|run_command|create_issue|.*create_issue",
            "hooks": [{"type": "command", "command": command, "timeout": 5}],
        }],
        "PostToolUse": [{
            "matcher": "edit_file|write_file|run_command",
            "hooks": [{"type": "command", "command": command, "timeout": 5}],
        }],
        "Stop": [{"type": "command", "command": command, "timeout": 5}],
    });
    merge_json(path, dry_run, |root| {
        if root.get(MEMORY_SERVER) == Some(&desired) {
            return Ok(false);
        }
        root.insert(MEMORY_SERVER.to_string(), desired);
        Ok(true)
    })
}

/// The executable as the first word of a hook command.
fn shell_word(path: &Path, warnings: &mut Vec<String>) -> Result<String> {
    if cfg!(windows) {
        return Ok(windows_word(portable(path), warnings));
    }
    Ok(posix_word(&config_path(path)?))
}

/// Quote a path only when it must be: an unquoted command runs the same under bash (Claude Code), PowerShell (Grok) and cmd.
/// Windows keeps this rule, which quotes only a space, until quoting that suits all three is written and tested there.
fn windows_word(p: String, warnings: &mut Vec<String>) -> String {
    if p.contains(' ') {
        warnings.push(format!(
            "{p} contains a space: the hook command is quoted for bash; Grok runs hooks under PowerShell, so set GROK_SHELL=bash for it"
        ));
        format!("\"{p}\"")
    } else {
        p
    }
}

/// Linux and macOS, where sh runs hooks: a plain path stays bare. Any other path is double-quoted, unless it holds a
/// character sh still reads inside double quotes (`"`, `$`, `` ` ``, `\`): then single quotes, `'` written as `'\''`.
fn posix_word(p: &str) -> String {
    if p.chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '+' | '@' | '~'))
    {
        p.to_string()
    } else if p.contains(['"', '$', '`', '\\']) {
        format!("'{}'", p.replace('\'', r"'\''"))
    } else {
        format!("\"{p}\"")
    }
}

const LEAN_SERVER: &str = "footnote-lean";

fn is_lean_hook(command: &str) -> bool {
    command
        .trim()
        .strip_suffix(" hook lean")
        .is_some_and(|exe| {
            let exe = exe.trim_matches(['\'', '"']).replace('\\', "/");
            matches!(exe.rsplit('/').next(), Some("footnote" | "footnote.exe"))
        })
}

fn is_rtk_hook(command: &str) -> bool {
    let trimmed = command.trim();
    let Some((first, rest)) = trimmed.split_once(char::is_whitespace) else {
        return false;
    };
    let bin = first.trim_matches(['\'', '"']).replace('\\', "/");
    let exe = bin.rsplit('/').next().unwrap_or("");
    matches!(exe.to_ascii_lowercase().as_str(), "rtk" | "rtk.exe")
        && rest.trim_start().starts_with("hook")
}

#[cfg(feature = "memory")]
/// Register tool-moment hook matchers (`PreToolUse`, `PostToolUse`, `PostToolUseFailure`) for Claude-format hooks (#513).
fn add_memory_tool_hooks(
    path: &Path,
    command: &str,
    include_failure_event: bool,
    pre_matcher: &str,
    post_matcher: &str,
    dry_run: bool,
) -> Result<&'static str> {
    let s1 = add_matcher_hook(
        path,
        "PreToolUse",
        pre_matcher,
        5,
        command,
        is_memory_hook,
        dry_run,
    )?;
    let s2 = add_matcher_hook(
        path,
        "PostToolUse",
        post_matcher,
        5,
        command,
        is_memory_hook,
        dry_run,
    )?;
    let s3 = if include_failure_event {
        add_matcher_hook(
            path,
            "PostToolUseFailure",
            post_matcher,
            5,
            command,
            is_memory_hook,
            dry_run,
        )?
    } else {
        "already registered"
    };
    Ok(if [s1, s2, s3].contains(&"registered") {
        "registered"
    } else {
        "already registered"
    })
}

/// Add or update a Claude-format matcher hook entry (e.g. `PreToolUse` with `matcher: "Bash"`).
fn add_matcher_hook(
    path: &Path,
    event: &str,
    matcher: &str,
    timeout: u64,
    command: &str,
    is_ours: fn(&str) -> bool,
    dry_run: bool,
) -> Result<&'static str> {
    merge_json(path, dry_run, |root| {
        let hooks = root
            .entry("hooks".to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .with_context(|| format!("{}: hooks is not an object", path.display()))?;
        let list = hooks
            .entry(event.to_string())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("{}: hooks.{event} is not an array", path.display()))?;
        let mut changed = false;
        let mut found = false;
        for group in list.iter_mut() {
            for hook in group["hooks"].as_array_mut().into_iter().flatten() {
                if hook["command"].as_str().is_some_and(is_ours) {
                    found = true;
                    if hook["command"] != command {
                        hook["command"] = json!(command);
                        changed = true;
                    }
                }
            }
            // An older install's matcher is widened too (#240: Claude Code's lean hook now also sees Read).
            if group["hooks"]
                .as_array()
                .is_some_and(|h| h.iter().any(|h| h["command"].as_str().is_some_and(is_ours)))
                && group["matcher"] != matcher
            {
                group["matcher"] = json!(matcher);
                changed = true;
            }
        }
        if !found {
            list.push(json!({
                "matcher": matcher,
                "hooks": [{"type": "command", "command": command, "timeout": timeout}]
            }));
            changed = true;
        }
        Ok(changed)
    })
}

fn remove_matching_hooks(
    path: &Path,
    predicate: fn(&str) -> bool,
    dry_run: bool,
) -> Result<&'static str> {
    if !path.exists() {
        return Ok("not present");
    }
    let status = merge_json(path, dry_run, |root| {
        let mut changed = false;
        if let Some(events) = root.get_mut("hooks").and_then(Value::as_object_mut) {
            for list in events.values_mut().filter_map(Value::as_array_mut) {
                for group in list.iter_mut() {
                    if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                        let before = hooks.len();
                        hooks.retain(|h| !h["command"].as_str().is_some_and(predicate));
                        changed |= hooks.len() != before;
                    }
                }
                list.retain(|g| g["hooks"].as_array().is_none_or(|h| !h.is_empty()));
            }
            events.retain(|_, list| list.as_array().is_none_or(|l| !l.is_empty()));
        }
        Ok(changed)
    })?;
    Ok(if status == "registered" {
        "removed"
    } else {
        "not present"
    })
}

fn remove_mcp_entry(path: &Path, server: &str, dry_run: bool) -> Result<&'static str> {
    if !path.exists() {
        return Ok("not present");
    }
    let status = merge_json(path, dry_run, |root| {
        Ok(root
            .get_mut("mcpServers")
            .and_then(Value::as_object_mut)
            .is_some_and(|s| s.remove(server).is_some()))
    })?;
    Ok(if status == "registered" {
        "removed"
    } else {
        "not present"
    })
}

fn remove_rtk_entries(home: &Path, dry_run: bool) -> Result<Vec<Value>> {
    let mut removed = Vec::new();
    let mut push =
        |agent: &str, what: &str, path: &Path, status: Result<&'static str>| -> Result<()> {
            removed.push(
                json!({"agent": agent, "what": what, "path": portable(path), "status": status?}),
            );
            Ok(())
        };
    let claude_settings = home.join(".claude/settings.json");
    push(
        "claude-code + grok",
        "rtk hook",
        &claude_settings,
        remove_matching_hooks(&claude_settings, is_rtk_hook, dry_run),
    )?;
    let claude_mcp = home.join(".claude.json");
    push(
        "claude-code + grok",
        "rtk mcp server",
        &claude_mcp,
        remove_mcp_entry(&claude_mcp, "rtk", dry_run),
    )?;
    for (agent, dir) in claude_profiles(home) {
        let settings = dir.join("settings.json");
        push(
            &agent,
            "rtk hook",
            &settings,
            remove_matching_hooks(&settings, is_rtk_hook, dry_run),
        )?;
        let mcp = dir.join(".claude.json");
        push(
            &agent,
            "rtk mcp server",
            &mcp,
            remove_mcp_entry(&mcp, "rtk", dry_run),
        )?;
    }
    let codex_hooks = home.join(".codex/hooks.json");
    push(
        "codex",
        "rtk hook",
        &codex_hooks,
        remove_matching_hooks(&codex_hooks, is_rtk_hook, dry_run),
    )?;
    let codex_toml = home.join(".codex/config.toml");
    push(
        "codex",
        "rtk mcp server",
        &codex_toml,
        edit_text(&codex_toml, dry_run, |t| without_toml_table(t, "rtk")),
    )?;
    let codex_rules = home.join(".codex/rules/default.rules");
    push(
        "codex",
        "rtk prefix rule",
        &codex_rules,
        edit_text(&codex_rules, dry_run, without_legacy_rtk_rule),
    )?;
    let mut agy_dirs = antigravity_config_dirs(home);
    if agy_dirs.is_empty() {
        agy_dirs.push(("antigravity".into(), home.join(".gemini/config")));
    }
    for (agent, cfg) in agy_dirs {
        let agy_hooks = cfg.join("hooks.json");
        if agy_hooks.exists() {
            let st = merge_json(&agy_hooks, dry_run, |root| {
                let mut changed = root.remove("rtk").is_some();
                for val in root.values_mut() {
                    if let Some(obj) = val.as_object_mut() {
                        for list in obj.values_mut().filter_map(Value::as_array_mut) {
                            let before = list.len();
                            list.retain(|h| !h["command"].as_str().is_some_and(is_rtk_hook));
                            changed |= list.len() != before;
                        }
                    }
                }
                Ok(changed)
            })?;
            push(
                &agent,
                "rtk hook",
                &agy_hooks,
                Ok(if st == "registered" {
                    "removed"
                } else {
                    "not present"
                }),
            )?;
        }
        let agy_mcp = cfg.join("mcp_config.json");
        push(
            &agent,
            "rtk mcp server",
            &agy_mcp,
            remove_mcp_entry(&agy_mcp, "rtk", dry_run),
        )?;
    }
    Ok(removed)
}

/// `footnote install --lean [--remove-rtk]`: install Footnote Lean PreToolUse hooks across detected agents (#351).
pub fn lean(dry_run: bool, remove_rtk: bool) -> Result<Value> {
    let home = home()?;
    let exe = std::env::current_exe().context("locate this executable")?;
    let mut warnings = Vec::new();
    let command = format!("{} hook lean", shell_word(&exe, &mut warnings)?);
    let mut report = Vec::new();
    let mut add =
        |agent: &str, what: &str, path: &Path, status: Result<&'static str>| -> Result<()> {
            report.push(
                json!({"agent": agent, "what": what, "path": portable(path), "status": status?}),
            );
            Ok(())
        };

    let claude = home.join(".claude");
    if claude.exists() || home.join(".grok").exists() {
        let hooks = claude.join("settings.json");
        add(
            "claude-code + grok",
            "lean PreToolUse hook",
            &hooks,
            add_matcher_hook(
                &hooks,
                "PreToolUse",
                "Bash|PowerShell|Read",
                5,
                &command,
                is_lean_hook,
                dry_run,
            ),
        )?;
    }
    for (agent, dir) in claude_profiles(&home) {
        let hooks = dir.join("settings.json");
        add(
            &agent,
            "lean PreToolUse hook",
            &hooks,
            add_matcher_hook(
                &hooks,
                "PreToolUse",
                "Bash|PowerShell|Read",
                5,
                &command,
                is_lean_hook,
                dry_run,
            ),
        )?;
    }
    let codex = home.join(".codex");
    if codex.exists() {
        let hooks = codex.join("hooks.json");
        add(
            "codex",
            "lean PreToolUse hook",
            &hooks,
            add_matcher_hook(
                &hooks,
                "PreToolUse",
                "Bash",
                5,
                &command,
                is_lean_hook,
                dry_run,
            ),
        )?;
    }
    for (agent, cfg) in antigravity_config_dirs(&home) {
        let hooks = cfg.join("hooks.json");
        // Antigravity tool hooks (`PreToolUse`, `PostToolUse`) require grouped `{matcher, hooks}` entries.
        // Keep `run_command` as the first group and add a disjoint file/search matcher group (#65).
        let desired = json!({
            "PreToolUse": [
                {
                    "matcher": "run_command",
                    "hooks": [{"type": "command", "command": command, "timeout": 5}],
                },
                {
                    "matcher": "read_file|view_file|edit_file|write_file|grep_search",
                    "hooks": [{"type": "command", "command": command, "timeout": 5}],
                },
            ],
        });
        let st = merge_json(&hooks, dry_run, |root| {
            if root.get(LEAN_SERVER) == Some(&desired) {
                return Ok(false);
            }
            root.insert(LEAN_SERVER.to_string(), desired);
            Ok(true)
        });
        add(&agent, "lean PreToolUse hook", &hooks, st)?;
    }

    let rtk_removed = if remove_rtk {
        remove_rtk_entries(&home, dry_run)?
    } else {
        vec![]
    };

    if !crate::run::footnote_on_path() {
        warnings.push(
            "`footnote` is not on PATH yet (hooks fall back to the absolute binary path; run `footnote install --add-to-path` so bare `footnote` works in every shell)".into(),
        );
    }

    Ok(json!({
        "dry_run": dry_run,
        "hook": command,
        "targets": report,
        "rtk_removed": rtk_removed,
        "warnings": warnings,
        "note": "restart each agent to reload hooks; `footnote uninstall --lean` removes only Lean hooks without touching Memory",
    }))
}

/// `footnote install --add-to-path`: add the folder containing this binary to the user's `PATH`
/// (Windows User `PATH` registry entry, or POSIX `~/.profile` / `~/.bashrc` / `~/.zshrc`), idempotently.
pub fn add_to_path(dry_run: bool) -> Result<Value> {
    let exe = std::env::current_exe().context("locate this executable")?;
    let dir = exe
        .parent()
        .context("locate parent folder of this executable")?;

    #[cfg(windows)]
    {
        let dir_str = dir.to_string_lossy().to_string();
        let powershell =
            footnote_core::windows_system_executable("WindowsPowerShell/v1.0/powershell.exe")?;
        let current = std::process::Command::new(&powershell)
            .args([
                "-NoProfile",
                "-Command",
                "[Environment]::GetEnvironmentVariable('Path', 'User')",
            ])
            .output()
            .context("read Windows User PATH")?;
        if !current.status.success() {
            bail!("failed to read Windows User PATH (exit {})", current.status);
        }
        let cur_str = String::from_utf8_lossy(&current.stdout).trim().to_string();
        let already = cur_str
            .split(';')
            .any(|p| p.trim().eq_ignore_ascii_case(dir_str.trim()));
        if already {
            return Ok(json!({
                "dry_run": dry_run,
                "directory": portable(dir),
                "target": "Windows User PATH",
                "status": "already present",
            }));
        }
        if !dry_run {
            let next = if cur_str.is_empty() {
                dir_str.clone()
            } else {
                format!("{cur_str};{dir_str}")
            };
            let status = std::process::Command::new(&powershell)
                .args([
                    "-NoProfile",
                    "-Command",
                    "[Environment]::SetEnvironmentVariable('Path', $env:FOOTNOTE_NEXT_PATH, 'User')",
                ])
                .env("FOOTNOTE_NEXT_PATH", &next)
                .status()
                .context("update Windows User PATH")?;
            if !status.success() {
                bail!("failed to update Windows User PATH (exit {status})");
            }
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
        let path_line = PathLine::new(dir)?;
        let mut candidates = vec![home.join(".profile")];
        for rc in [".bashrc", ".zshrc"] {
            let p = home.join(rc);
            if p.exists() {
                candidates.push(p);
            }
        }
        let mut targets = Vec::new();
        for rc in candidates {
            let st = path_line.add_to(&rc, dry_run)?;
            let label = match (dry_run, st) {
                (true, "registered") => "would add",
                (false, "registered") => "added",
                (true, "updated") => "would update",
                (_, "already registered") => "already present",
                (_, other) => other,
            };
            targets.push(json!({"path": portable(&rc), "status": label}));
        }
        Ok(json!({
            "dry_run": dry_run,
            "directory": portable(dir),
            "targets": targets,
            "note": "open a new shell or source your profile so PATH takes effect",
        }))
    }
}

/// Footnote's line in a shell profile that puts a folder first on `PATH`.
#[cfg(any(not(windows), test))]
struct PathLine {
    /// The folder as written inside the line's double quotes: the marker a re-run looks for.
    entry: String,
    /// `export PATH="<entry>:$PATH" # footnote` and its newline.
    line: String,
    /// The lines installs before #293 wrote for the same folder, unescaped and with `\` turned into `/`, when they
    /// differ from `line` (without their newline).
    stale: Vec<String>,
}

#[cfg(any(not(windows), test))]
impl PathLine {
    /// Inside the double quotes a `\` keeps `"`, `$`, `` ` `` and `\` literal while `$PATH` still expands. `PATH` has no
    /// escape for its `:` separator, so a folder holding one is refused.
    fn new(dir: &Path) -> Result<Self> {
        let dir = config_path(dir)?;
        if dir.contains(':') {
            bail!("{dir} contains `:`, the PATH separator, so it cannot be added to PATH");
        }
        let mut entry = String::with_capacity(dir.len());
        for c in dir.chars() {
            if matches!(c, '"' | '$' | '`' | '\\') {
                entry.push('\\');
            }
            entry.push(c);
        }
        let line = format!("export PATH=\"{entry}:$PATH\" # footnote\n");
        // With `\` turned into `/` the line names another folder: when a footnote is installed there, the line is its own.
        let slashed = dir.replace('\\', "/");
        let slashed_is_stale = slashed != dir && !Path::new(&slashed).join("footnote").exists();
        let stale = std::iter::once(&dir)
            .chain(slashed_is_stale.then_some(&slashed))
            .map(|old| format!("export PATH=\"{old}:$PATH\" # footnote"))
            .filter(|old| old != line.trim_end())
            .collect();
        Ok(Self { entry, line, stale })
    }

    /// Add the line to one profile: in place of a stale line an earlier install wrote, else once at the end. Like
    /// [`append_once`], the profile is written in place: a symlinked one (stow, chezmoi, home-manager) stays a link to
    /// its edited target, the file keeps its mode, and a read-only target fails instead of being replaced.
    fn add_to(&self, rc: &Path, dry_run: bool) -> Result<&'static str> {
        if !self.stale.is_empty() && rc.exists() {
            let text =
                std::fs::read_to_string(rc).with_context(|| format!("read {}", rc.display()))?;
            if let Some(updated) = self.replace_stale(&text) {
                if !dry_run {
                    backup_before_edit(rc)?;
                    std::fs::write(rc, updated)
                        .with_context(|| format!("write {}", rc.display()))?;
                }
                return Ok("updated");
            }
        }
        append_once(rc, &self.entry, &self.line, dry_run)
    }

    /// `text` with its stale lines dropped and the first one replaced by `line`, unless `line` is already there; None
    /// without a stale line. Only whole lines in exactly Footnote's format are matched, never a line the user wrote.
    fn replace_stale(&self, text: &str) -> Option<String> {
        let mut placed = text.lines().any(|l| l == self.line.trim_end());
        let mut changed = false;
        let mut out = String::with_capacity(text.len() + self.line.len());
        for l in text.split_inclusive('\n') {
            if self
                .stale
                .iter()
                .any(|s| l.trim_end_matches(['\r', '\n']) == s)
            {
                changed = true;
                if !placed {
                    out.push_str(&self.line);
                    placed = true;
                }
            } else {
                out.push_str(l);
            }
        }
        changed.then_some(out)
    }
}

/// [`backup`] before an edit that rewrites what an earlier install wrote. An existing one-time backup predates that, so
/// this edit's starting point is kept beside it as `<name>.footnote-backup-<seconds>`.
#[cfg(any(not(windows), test))]
fn backup_before_edit(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !path
        .with_file_name(format!("{name}.{SERVER}-backup"))
        .exists()
    {
        return backup(path);
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("read the clock")?
        .as_secs();
    let versioned = path.with_file_name(format!("{name}.{SERVER}-backup-{seconds}"));
    std::fs::copy(path, &versioned).with_context(|| format!("write {}", versioned.display()))?;
    Ok(())
}

/// Refuse `install --add-to-path` before any other installer writes, when this binary's folder cannot be put on `PATH`,
/// so a combined install does not stop after the agent configs.
#[cfg(not(windows))]
pub fn check_add_to_path() -> Result<()> {
    let exe = std::env::current_exe().context("locate this executable")?;
    let dir = exe
        .parent()
        .context("locate parent folder of this executable")?;
    PathLine::new(dir).map(drop)
}

/// `footnote install --remove-rtk`: disconnect RTK hooks and MCP entries across detected agents (#351).
pub fn remove_rtk(dry_run: bool) -> Result<Value> {
    let home = home()?;
    let removed = remove_rtk_entries(&home, dry_run)?;
    Ok(json!({
        "dry_run": dry_run,
        "rtk_removed": removed,
        "note": "restart each agent to unload removed hooks; backups were kept as *.footnote-backup",
    }))
}

/// `footnote uninstall --lean`: remove Footnote Lean PreToolUse hooks without touching Memory hooks or data (#351).
pub fn uninstall_lean(dry_run: bool) -> Result<Value> {
    let home = home()?;
    let mut report = Vec::new();
    let mut add =
        |agent: &str, what: &str, path: &Path, status: Result<&'static str>| -> Result<()> {
            report.push(
                json!({"agent": agent, "what": what, "path": portable(path), "status": status?}),
            );
            Ok(())
        };
    let claude = home.join(".claude/settings.json");
    add(
        "claude-code + grok",
        "lean PreToolUse hook",
        &claude,
        remove_matching_hooks(&claude, is_lean_hook, dry_run),
    )?;
    for (agent, dir) in claude_profiles(&home) {
        let hooks = dir.join("settings.json");
        add(
            &agent,
            "lean PreToolUse hook",
            &hooks,
            remove_matching_hooks(&hooks, is_lean_hook, dry_run),
        )?;
    }
    let codex = home.join(".codex/hooks.json");
    add(
        "codex",
        "lean PreToolUse hook",
        &codex,
        remove_matching_hooks(&codex, is_lean_hook, dry_run),
    )?;
    // Uninstall compatibility for one release after retiring Gemini CLI (#563).
    let gemini = home.join(".gemini/settings.json");
    add(
        "gemini-cli",
        "lean PreToolUse hook",
        &gemini,
        remove_matching_hooks(&gemini, is_lean_hook, dry_run),
    )?;
    let mut agy_dirs = antigravity_config_dirs(&home);
    if agy_dirs.is_empty() {
        agy_dirs.push(("antigravity".into(), home.join(".gemini/config")));
    }
    for (agent, cfg) in agy_dirs {
        let agy_hooks = cfg.join("hooks.json");
        let agy_st = if !agy_hooks.exists() {
            Ok("not present")
        } else {
            let s = merge_json(&agy_hooks, dry_run, |root| {
                Ok(root.remove(LEAN_SERVER).is_some())
            })?;
            Ok(if s == "registered" {
                "removed"
            } else {
                "not present"
            })
        };
        add(&agent, "lean PreToolUse hook", &agy_hooks, agy_st)?;
    }
    Ok(json!({
        "dry_run": dry_run,
        "targets": report,
        "kept": "Footnote Memory hooks, memories, and usage/lean.jsonl ledger",
    }))
}

#[cfg(feature = "memory")]
fn upsert_dsh_block(
    path: &Path,
    marker: &str,
    tail: &str,
    block: &str,
    dry_run: bool,
) -> Result<&'static str> {
    if !path.exists() {
        return append_once(path, marker, block, dry_run);
    }
    let existing =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if let Some(start) = existing.find(marker)
        && let Some(rel_end) = existing[start..].find(tail)
    {
        let end = start + rel_end + tail.len();
        if &existing[start..end] == block {
            return Ok("already registered");
        }
        if !dry_run {
            backup(path)?;
            let updated = format!("{}{block}{}", &existing[..start], &existing[end..]);
            std::fs::write(path, updated)?;
        }
        return Ok("registered");
    }
    append_once(path, marker, block, dry_run)
}

/// DeepSeek Harness's profile patch: its Claude Code hooks bridge reading `hooks`, and an MCP client running `exe` on `db`.
#[cfg(feature = "memory")]
fn dsh_block(hooks: &Path, exe: &Path, db: &Path, home: &Path) -> Result<String> {
    Ok(format!(
        "# Footnote agent memory (footnote install --memory)\n- insert:\n    - id: {MEMORY_SERVER}-hooks\n      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n      config:\n        configPath: {}\n    - id: {MEMORY_SERVER}-mcp\n      name: \"@deepseek-ai/dsh-mcp-client\"\n      config:\n        transport: stdio\n        serverName: {MEMORY_SERVER}\n        command: {}\n        args: [\"--db\", {}, \"mcp\"]\n        env: {{}}\n        cwd: {}\n        toolCallTimeoutMs: 60000\n        closeTimeoutMs: 5000\n        expandTemplates: false\n        failOnStartupError: false\n",
        quoted_string(hooks)?,
        quoted_string(exe)?,
        quoted_string(db)?,
        quoted_string(home)?
    ))
}

#[cfg(feature = "memory")]
fn resolved_memory_db(state: &Path) -> Result<PathBuf> {
    let db = crate::status::memory_db(state)?;
    if db.as_os_str().is_empty() {
        Ok(state.join("memory.db"))
    } else {
        Ok(db)
    }
}

/// `install --memory`: one agent memory database for every detected agent, its MCP server, the memory hook and a
/// /remember command. Claude Code's files also serve Grok, which reads ~/.claude.json and ~/.claude/settings.json.
#[cfg(feature = "memory")]
pub fn memory(dry_run: bool, selected: Option<&str>) -> Result<Value> {
    let home = home()?;
    let state = crate::state::state_dir()?;
    memory_in(&home, &state, dry_run, selected)
}

#[cfg(feature = "memory")]
fn memory_in(home: &Path, state: &Path, dry_run: bool, selected: Option<&str>) -> Result<Value> {
    if let Some(name) = selected {
        let agents = memory_registrations_in(home, Some(state))?;
        let matches = agents
            .as_array()
            .into_iter()
            .flatten()
            .filter(|agent| agent["agent"] == name)
            .count();
        anyhow::ensure!(matches == 1, "unknown or ambiguous Memory agent: {name}");
    }
    let wants = |name: &str| selected.is_none_or(|target| target == name);
    let db = resolved_memory_db(state)?;
    let exe = std::env::current_exe().context("locate this executable")?;
    let mut warnings = Vec::new();
    let command = format!("{} hook", shell_word(&exe, &mut warnings)?);
    let entry = json!({"command": config_path(&exe)?, "args": ["--db", config_path(&db)?, "mcp"]});
    // The same three events everywhere: pack at start, recall per prompt, and at Stop the request that makes the agent save
    // its memories (Codex and DeepSeek's bridge have no compaction or end-of-session event, and none is needed).
    let events = [("SessionStart", 15), ("UserPromptSubmit", 10), ("Stop", 5)];
    // /remember is the save request itself: the agent writes its memories with the footnote_remember tool.
    let remember = "Footnote memory: save what is worth remembering from this conversation with the footnote_remember tool (MCP server footnote-memory). Each memory is one self-contained sentence with absolute dates. kind: preference (how the user likes to work), fact (a decision, convention or date), fix (a problem, its cause and the fix) or session (what was achieved, what is left). scope: this project's repository name in lower case by default (anything about this project, including project preferences; its name on its git remote, else its folder name); \"user\" only when it would still hold in an unrelated project; \"personal\" only for private-life data (owner-only, waits for review). observed_at: today's date. Skip what is already remembered or readable in the code. Then confirm in one short line.\n";
    let mut report: Vec<Value> = Vec::new();
    let mut add =
        |agent: &str, what: &str, path: &Path, status: Result<&'static str>| -> Result<()> {
            report.push(
                json!({"agent": agent, "what": what, "path": portable(path), "status": status?}),
            );
            Ok(())
        };

    if !dry_run {
        crate::state::ensure_private_dir(state)?;
        if !db.exists() && crate::app::personal_dir(&db).is_none() {
            drop(crate::app::open(&db, true)?); // empty memory database, so read tools work before the first memory
        }
    }
    let settings = state.join("memory.json");
    let defaults = json!({"footnote": portable(&exe), "db": portable(&db)});
    let status = merge_json(&settings, dry_run, |root| {
        let mut changed = false;
        for (k, v) in defaults.as_object().into_iter().flatten() {
            if root.get(k).is_none_or(Value::is_null) {
                root.insert(k.clone(), v.clone());
                changed = true;
            }
        }
        Ok(changed)
    })?;
    if selected.is_none() {
        add("all", "settings", &settings, Ok(status))?;
    }

    let claude = home.join(".claude");
    let grok = home.join(".grok");
    if (claude.exists() && wants("claude-code")) || (grok.exists() && wants("grok")) {
        let agent = selected.unwrap_or(match (claude.exists(), grok.exists()) {
            (true, true) => "claude-code + grok",
            (true, false) => "claude-code",
            _ => "grok (through Claude Code files)",
        });
        if selected != Some("grok") {
            let mcp = home.join(".claude.json");
            add(
                agent,
                "mcp server",
                &mcp,
                add_server(&mcp, MEMORY_SERVER, &entry, dry_run),
            )?;
        }
        let hooks = claude.join("settings.json");
        let h1 = add_hooks(&hooks, &events, &command, dry_run)?;
        let h2 = add_memory_tool_hooks(
            &hooks,
            &command,
            true,
            "Edit|MultiEdit|Write|edit_file|write_file|Bash|.*create_issue$",
            "Edit|MultiEdit|Write|edit_file|write_file|Bash|run_command",
            dry_run,
        )?;
        add(
            agent,
            "hooks",
            &hooks,
            Ok(if h1 == "registered" || h2 == "registered" {
                "registered"
            } else {
                h1
            }),
        )?;
        let cmd = claude.join("commands").join("remember.md");
        add(
            agent,
            "/remember",
            &cmd,
            append_once(&cmd, "Footnote", remember, dry_run),
        )?;
    }
    for (agent, dir) in claude_profiles(home)
        .into_iter()
        .filter(|(agent, _)| wants(agent))
    {
        let mcp = dir.join(".claude.json");
        add(
            &agent,
            "mcp server",
            &mcp,
            add_server(&mcp, MEMORY_SERVER, &entry, dry_run),
        )?;
        let hooks = dir.join("settings.json");
        let h1 = add_hooks(&hooks, &events, &command, dry_run)?;
        let h2 = add_memory_tool_hooks(
            &hooks,
            &command,
            true,
            "Edit|MultiEdit|Write|edit_file|write_file|Bash|.*create_issue$",
            "Edit|MultiEdit|Write|edit_file|write_file|Bash|run_command",
            dry_run,
        )?;
        add(
            &agent,
            "hooks",
            &hooks,
            Ok(if h1 == "registered" || h2 == "registered" {
                "registered"
            } else {
                h1
            }),
        )?;
        let cmd = dir.join("commands").join("remember.md");
        add(
            &agent,
            "/remember",
            &cmd,
            append_once(&cmd, "Footnote", remember, dry_run),
        )?;
    }
    if grok.exists() && wants("grok") {
        // Grok lists only its own config.toml servers; same TOML keys as Codex. Its hooks come from ~/.claude/settings.json.
        let config = grok.join("config.toml");
        add(
            "grok",
            "mcp server",
            &config,
            codex_server(&config, MEMORY_SERVER, &db, dry_run),
        )?;
    }
    let codex = home.join(".codex");
    if codex.exists() && wants("codex") {
        let config = codex.join("config.toml");
        add(
            "codex",
            "mcp server",
            &config,
            codex_server(&config, MEMORY_SERVER, &db, dry_run),
        )?;
        let hooks = codex.join("hooks.json");
        let h1 = add_hooks(&hooks, &events, &command, dry_run)?;
        let h2 = add_memory_tool_hooks(
            &hooks,
            &command,
            false,
            "Edit|MultiEdit|Write|Bash",
            "Edit|MultiEdit|Write|Bash",
            dry_run,
        )?;
        add(
            "codex",
            "hooks",
            &hooks,
            Ok(if h1 == "registered" || h2 == "registered" {
                "registered"
            } else {
                h1
            }),
        )?;
        let prompt = codex.join("prompts").join("remember.md");
        add(
            "codex",
            "/remember",
            &prompt,
            append_once(&prompt, "Footnote", remember, dry_run),
        )?;
    }
    let patch = home.join(".dsh/profiles/desktop/cordis.patch.yml");
    if wants("deepseek-harness") && (patch.exists() || selected == Some("deepseek-harness")) {
        // DeepSeek Harness: its Claude Code hooks bridge runs a dedicated hooks file (not all of Claude's hooks),
        // and an mcp-client entry serves the memory database.
        // The bridge package itself (@deepseek-ai/dsh-hooks-claude-code, pinned to the app's version) is installed with
        // DeepSeek's plugin manager.
        let hooks = home.join(".dsh").join("footnote-memory-hooks.json");
        let h1 = add_hooks(&hooks, &events, &command, dry_run)?;
        let h2 = add_memory_tool_hooks(
            &hooks,
            &command,
            true,
            "Edit|MultiEdit|Write|edit_file|write_file|Bash|.*create_issue$",
            "Edit|MultiEdit|Write|edit_file|write_file|Bash|run_command",
            dry_run,
        )?;
        add(
            "deepseek-harness",
            "hooks",
            &hooks,
            Ok(if h1 == "registered" || h2 == "registered" {
                "registered"
            } else {
                h1
            }),
        )?;
        let block = dsh_block(&hooks, &exe, &db, home)?;
        let marker = "# Footnote agent memory (footnote install --memory)\n";
        add(
            "deepseek-harness",
            "hooks bridge + mcp server",
            &patch,
            upsert_dsh_block(
                &patch,
                marker,
                "failOnStartupError: false\n",
                &block,
                dry_run,
            ),
        )?;
    }
    for (agent, cfg) in antigravity_config_dirs(home)
        .into_iter()
        .filter(|(agent, _)| wants(agent))
    {
        let mcp = cfg.join("mcp_config.json");
        add(
            &agent,
            "mcp server",
            &mcp,
            add_server(&mcp, MEMORY_SERVER, &entry, dry_run),
        )?;
        let hooks = cfg.join("hooks.json");
        add(
            &agent,
            "hooks",
            &hooks,
            add_agy_hooks(&hooks, &command, dry_run),
        )?;
        let skill = cfg.join("skills/remember/SKILL.md");
        let agy_skill = format!(
            "---\nname: remember\ndescription: >-\n  Save important preferences, project decisions, fixes and session summaries\n  from this conversation into Footnote Memory using footnote_remember.\n---\n\n{remember}"
        );
        add(
            &agent,
            "/remember",
            &skill,
            append_once(&skill, "Footnote", &agy_skill, dry_run),
        )?;
    }
    Ok(json!({
        "dry_run": dry_run,
        "memory_db": portable(&db),
        "hook": command,
        "targets": report,
        "warnings": warnings,
        "note": if selected.is_some() { "restart the selected agent to load the hooks" } else {
            "restart each agent to load the hooks; Grok asks once to trust a folder before it runs hooks. The agent writes memories through MCP; hooks and embeddings run in Rust without Python."
        },
    }))
}

/// Edit a text file through `change` (None: nothing of ours in it); backup, atomic replace, and an empty result deletes the file.
fn edit_text(
    path: &Path,
    dry_run: bool,
    change: impl FnOnce(&str) -> Option<String>,
) -> Result<&'static str> {
    if !path.exists() {
        return Ok("not present");
    }
    let stamp = file_stamp(path);
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let Some(new) = change(&text) else {
        return Ok("not present");
    };
    if !dry_run {
        backup(path)?;
        if new.trim().is_empty() {
            std::fs::remove_file(path)?;
        } else {
            replace_atomically(path, &stamp, new)?;
        }
    }
    Ok("removed")
}

/// Drop a TOML table and its sub-tables (`[mcp_servers.<name>]`, `[mcp_servers.<name>.env]`).
fn without_toml_table(text: &str, name: &str) -> Option<String> {
    let table = format!("[mcp_servers.{name}]");
    let sub = format!("[mcp_servers.{name}.");
    let mut out = String::new();
    let (mut skipping, mut found) = (false, false);
    for line in text.split_inclusive('\n') {
        let t = line.trim();
        if t.starts_with('[') {
            skipping = t == table || t.starts_with(&sub);
            found |= skipping;
        }
        if !skipping {
            out.push_str(line);
        }
    }
    found.then(|| out.trim_end().to_string() + "\n")
}

fn without_legacy_rtk_rule(text: &str) -> Option<String> {
    // Match the former mandatory RTK rule by its pattern, decision and justification.
    // Only take the preceding comment when it is the one shipped with that rule.
    let rule = regex::Regex::new(concat!(
        r"(?m)^(?:# RTK is mandatory for [^\r\n]+\. It is installed under\r?\n",
        r"# [^\r\n]+ and already present in Codex's\r?\n",
        r"# inherited PATH, but the elevated Windows sandbox cannot execute it directly\.\r?\n)?",
        r"prefix_rule\([ \t]*\r?\n",
        r#"[ \t]+pattern[ \t]*=[ \t]*\["rtk"\],[ \t]*\r?\n"#,
        r#"[ \t]+decision[ \t]*=[ \t]*"allow",[ \t]*\r?\n"#,
        r#"[ \t]+justification[ \t]*=[ \t]*"RTK is the required command wrapper for local development tasks",[ \t]*\r?\n"#,
        r"(?:[ \t]+[^\r\n]*\r?\n)*\)[ \t]*(?:\r?\n|\z)",
    ))
    .ok()?;
    let matched = rule.find(text)?;
    Some(format!(
        "{}{}",
        &text[..matched.start()],
        &text[matched.end()..]
    ))
}

/// `footnote uninstall --memory`: remove what `install --memory` added to every agent. Memories and settings stay.
#[cfg(feature = "memory")]
pub fn uninstall_memory(dry_run: bool) -> Result<Value> {
    let home = home()?;
    let mut report: Vec<Value> = Vec::new();
    let mut add =
        |agent: &str, what: &str, path: &Path, status: Result<&'static str>| -> Result<()> {
            let status = match status? {
                "registered" => "removed",
                "already registered" => "not present",
                s => s,
            };
            report.push(
                json!({"agent": agent, "what": what, "path": portable(path), "status": status}),
            );
            Ok(())
        };
    let remove_server = |path: &Path| {
        if !path.exists() {
            return Ok("not present");
        }
        merge_json(path, dry_run, |root| {
            Ok(root
                .get_mut("mcpServers")
                .and_then(Value::as_object_mut)
                .is_some_and(|s| s.remove(MEMORY_SERVER).is_some()))
        })
    };
    let remove_hooks = |path: &Path| {
        if !path.exists() {
            return Ok("not present");
        }
        merge_json(path, dry_run, |root| {
            let mut changed = false;
            if let Some(events) = root.get_mut("hooks").and_then(Value::as_object_mut) {
                for list in events.values_mut().filter_map(Value::as_array_mut) {
                    for group in list.iter_mut() {
                        if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                            let before = hooks.len();
                            hooks.retain(|h| !h["command"].as_str().is_some_and(is_memory_hook));
                            changed |= hooks.len() != before;
                        }
                    }
                    list.retain(|g| g["hooks"].as_array().is_none_or(|h| !h.is_empty()));
                }
                events.retain(|_, list| list.as_array().is_none_or(|l| !l.is_empty()));
            }
            Ok(changed)
        })
    };
    // The /remember command is one paragraph appended by install, starting with this sentence.
    let remove_remember = |path: &Path| {
        edit_text(path, dry_run, |text| {
            let kept: String = text
                .split_inclusive('\n')
                .filter(|l| !l.starts_with("Footnote memory: save what is worth remembering"))
                .collect();
            (kept.len() != text.len()).then_some(kept)
        })
    };

    let claude = home.join(".claude");
    let grok = home.join(".grok");
    let codex = home.join(".codex");
    if claude.exists() || grok.exists() {
        let mcp = home.join(".claude.json");
        add(
            "claude-code + grok",
            "mcp server",
            &mcp,
            remove_server(&mcp),
        )?;
        let hooks = claude.join("settings.json");
        add("claude-code + grok", "hooks", &hooks, remove_hooks(&hooks))?;
        let cmd = claude.join("commands").join("remember.md");
        add(
            "claude-code + grok",
            "/remember",
            &cmd,
            remove_remember(&cmd),
        )?;
    }
    for (agent, dir) in claude_profiles(&home) {
        let mcp = dir.join(".claude.json");
        add(&agent, "mcp server", &mcp, remove_server(&mcp))?;
        let hooks = dir.join("settings.json");
        add(&agent, "hooks", &hooks, remove_hooks(&hooks))?;
        let cmd = dir.join("commands").join("remember.md");
        add(&agent, "/remember", &cmd, remove_remember(&cmd))?;
    }
    for (agent, dir) in [("grok", &grok), ("codex", &codex)] {
        let config = dir.join("config.toml");
        let status = edit_text(&config, dry_run, |t| without_toml_table(t, MEMORY_SERVER));
        add(agent, "mcp server", &config, status)?;
    }
    let hooks = codex.join("hooks.json");
    add("codex", "hooks", &hooks, remove_hooks(&hooks))?;
    let prompt = codex.join("prompts").join("remember.md");
    add("codex", "/remember", &prompt, remove_remember(&prompt))?;
    // DeepSeek Harness: the hooks file is ours alone; the patch holds the one block install appended.
    let dsh_hooks = home.join(".dsh").join("footnote-memory-hooks.json");
    let status = edit_text(&dsh_hooks, dry_run, |_| Some(String::new()));
    add("deepseek-harness", "hooks", &dsh_hooks, status)?;
    let patch = home.join(".dsh/profiles/desktop/cordis.patch.yml");
    let status = edit_text(&patch, dry_run, |text| {
        let start = text.find("# Footnote agent memory (footnote install --memory)\n")?;
        let tail = "failOnStartupError: false\n";
        let end = start + text[start..].find(tail)? + tail.len();
        Some(format!("{}{}", &text[..start], &text[end..]))
    });
    add(
        "deepseek-harness",
        "hooks bridge + mcp server",
        &patch,
        status,
    )?;
    // Uninstall compatibility for one release after retiring Gemini CLI (#563).
    let gemini = home.join(".gemini/settings.json");
    add("gemini-cli", "mcp server", &gemini, remove_server(&gemini))?;
    let corpus_status = if gemini.exists() {
        merge_json(&gemini, dry_run, |root| {
            let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) else {
                return Ok(false);
            };
            let ours = servers.get(SERVER).is_some_and(|entry| {
                let executable = entry["command"]
                    .as_str()
                    .and_then(|command| command.rsplit(['/', '\\']).next());
                matches!(executable, Some("footnote" | "footnote.exe"))
                    && entry["args"].as_array().is_some_and(|args| {
                        args.len() == 3
                            && args[0] == "--db"
                            && args[1].is_string()
                            && args[2] == "mcp"
                    })
            });
            Ok(ours && servers.remove(SERVER).is_some())
        })?
    } else {
        "not present"
    };
    add(
        "gemini-cli",
        "corpus mcp server",
        &gemini,
        Ok(corpus_status),
    )?;
    add("gemini-cli", "hooks", &gemini, remove_hooks(&gemini))?;
    let mut agy_dirs = antigravity_config_dirs(&home);
    if agy_dirs.is_empty() {
        agy_dirs.push(("antigravity".into(), home.join(".gemini/config")));
    }
    for (agent, agy_cfg) in agy_dirs {
        let agy_mcp = agy_cfg.join("mcp_config.json");
        add(&agent, "mcp server", &agy_mcp, remove_server(&agy_mcp))?;
        let agy_hooks = agy_cfg.join("hooks.json");
        let agy_hooks_status = if !agy_hooks.exists() {
            Ok("not present")
        } else {
            merge_json(&agy_hooks, dry_run, |root| {
                Ok(root.remove(MEMORY_SERVER).is_some())
            })
        };
        add(&agent, "hooks", &agy_hooks, agy_hooks_status)?;
        let agy_skill = agy_cfg.join("skills/remember/SKILL.md");
        let agy_skill_status = edit_text(&agy_skill, dry_run, |text| {
            text.contains("Footnote memory: save what is worth remembering")
                .then(String::new)
        });
        add(&agent, "/remember", &agy_skill, agy_skill_status)?;
    }
    Ok(json!({
        "dry_run": dry_run,
        "targets": report,
        "kept": "your memories (memory.db) and settings (memory.json) in the Footnote state folder",
        "note": "restart each agent to unload the hooks; `footnote install --memory` puts everything back",
    }))
}

/// #573: Codex runs a hook only once the user has trusted it, and skips an untrusted one without a word. Footnote's hook
/// leaves `<state>/memory-hook/<session>.json` in every session it runs in, and a Codex session file is named
/// `rollout-<time>-<session>.jsonl`, so the newest Codex session of the last two weeks without that file means the hooks
/// did not run. A session younger than a minute is skipped: its hook may still be starting.
#[cfg(feature = "memory")]
fn codex_hooks_untrusted(sessions: &Path, state: &Path) -> bool {
    let newest = |dir: &Path| -> Option<PathBuf> {
        std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .max_by_key(|p| p.file_name().map(|n| n.to_os_string()))
    };
    // sessions/<year>/<month>/<day>/rollout-...jsonl; each level's names sort by date.
    let Some(day) = newest(sessions)
        .and_then(|y| newest(&y))
        .and_then(|m| newest(&m))
    else {
        return false;
    };
    let Some((path, age)) = std::fs::read_dir(&day)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let age = e.metadata().ok()?.modified().ok()?.elapsed().ok()?;
            Some((e.path(), age))
        })
        .filter(|(p, _)| p.extension().is_some_and(|x| x == "jsonl"))
        .min_by_key(|(_, age)| *age)
    else {
        return false;
    };
    if age < std::time::Duration::from_secs(60) || age > std::time::Duration::from_secs(14 * 86_400)
    {
        return false;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(session) = stem.get(stem.len().saturating_sub(36)..) else {
        return false;
    };
    !state
        .join("memory-hook")
        .join(format!("{session}.json"))
        .exists()
}

/// Where Footnote Memory is registered, read-only (`footnote status`).
#[cfg(feature = "memory")]
pub fn memory_registrations() -> Result<Value> {
    let home = home()?;
    let state = crate::state::state_dir().ok();
    memory_registrations_in(&home, state.as_deref())
}

#[cfg(feature = "memory")]
fn memory_registrations_in(home: &Path, state: Option<&Path>) -> Result<Value> {
    let json_file = |p: &Path| -> Value {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null)
    };
    let has_server = |p: &Path| json_file(p)["mcpServers"].get(MEMORY_SERVER).is_some();
    let has_hooks = |p: &Path| {
        json_file(p)["hooks"].as_object().is_some_and(|events| {
            events
                .values()
                .filter_map(Value::as_array)
                .flatten()
                .any(|g| {
                    g["hooks"].as_array().is_some_and(|h| {
                        h.iter()
                            .any(|h| h["command"].as_str().is_some_and(is_memory_hook))
                    })
                })
        })
    };
    let has_table = |p: &Path| {
        std::fs::read_to_string(p)
            .is_ok_and(|t| t.contains(&format!("[mcp_servers.{MEMORY_SERVER}]")))
    };
    let mut out = Vec::new();
    if home.join(".claude").exists() {
        out.push(
            json!({"agent": "claude-code", "mcp_server": has_server(&home.join(".claude.json")),
            "hooks": has_hooks(&home.join(".claude/settings.json"))}),
        );
    }
    for (agent, dir) in claude_profiles(home) {
        out.push(
            json!({"agent": agent, "mcp_server": has_server(&dir.join(".claude.json")),
            "hooks": has_hooks(&dir.join("settings.json"))}),
        );
    }
    if home.join(".codex").exists() {
        let hooks = has_hooks(&home.join(".codex/hooks.json"));
        // With Memory off the hook writes nothing, so its absence would prove nothing.
        let untrusted = hooks
            && state.is_some_and(|s| {
                footnote_core::config::product_settings(s, "memory")
                    .is_ok_and(|m| m["enabled"].as_bool() != Some(false))
                    && codex_hooks_untrusted(&home.join(".codex/sessions"), s)
            });
        out.push(
            json!({"agent": "codex", "mcp_server": has_table(&home.join(".codex/config.toml")),
            "hooks": hooks, "hooks_untrusted": untrusted}),
        );
    }
    if home.join(".grok").exists() {
        out.push(
            json!({"agent": "grok", "mcp_server": has_table(&home.join(".grok/config.toml")),
            "hooks": has_hooks(&home.join(".claude/settings.json"))}),
        );
    }
    if home.join(".dsh").exists() {
        out.push(json!({"agent": "deepseek-harness",
            "mcp_server": std::fs::read_to_string(home.join(".dsh/profiles/desktop/cordis.patch.yml"))
                .is_ok_and(|t| t.contains(&format!("id: {MEMORY_SERVER}-mcp"))),
            "hooks": has_hooks(&home.join(".dsh/footnote-memory-hooks.json"))}));
    }
    for (agent, cfg) in antigravity_config_dirs(home) {
        let agy_hooks = json_file(&cfg.join("hooks.json"));
        let hooks = agy_hooks.get(MEMORY_SERVER).is_some_and(|spec| {
            spec.get("enabled").and_then(Value::as_bool) != Some(false)
                && ["SessionStart", "PreInvocation", "Stop"].iter().any(|ev| {
                    spec[ev].as_array().is_some_and(|list| {
                        list.iter()
                            .any(|h| h["command"].as_str().is_some_and(is_memory_hook))
                    })
                })
        });
        out.push(json!({
            "agent": agent,
            "mcp_server": has_server(&cfg.join("mcp_config.json")),
            "hooks": hooks,
        }));
    }
    Ok(json!(out))
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use std::time::{Duration, SystemTime};

    #[test]
    fn codex_hooks_untrusted_reads_the_newest_session() {
        let t = tempfile::tempdir().unwrap();
        let (sessions, state) = (t.path().join("sessions"), t.path().join("state"));
        let day = sessions.join("2026/11/23");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir_all(state.join("memory-hook")).unwrap();
        let id = "01a2075e-7a4f-7c51-827d-3ce45c2879ab";
        let rollout = day.join(format!("rollout-2026-11-23T08-46-01-{id}.jsonl"));
        std::fs::write(&rollout, "{}").unwrap();
        // A session still starting proves nothing yet.
        assert!(!super::codex_hooks_untrusted(&sessions, &state));
        let old = SystemTime::now() - Duration::from_secs(600);
        std::fs::File::options()
            .write(true)
            .open(&rollout)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(
            super::codex_hooks_untrusted(&sessions, &state),
            "the hook left no trace"
        );
        std::fs::write(state.join("memory-hook").join(format!("{id}.json")), "{}").unwrap();
        assert!(
            !super::codex_hooks_untrusted(&sessions, &state),
            "the hook ran"
        );
        assert!(!super::codex_hooks_untrusted(
            &t.path().join("none"),
            &state
        ));
    }

    #[test]
    fn memory_tool_hooks_register_and_uninstall_cleanly() {
        let t = tempfile::tempdir().unwrap();
        let claude_hooks = t.path().join("settings.json");
        let status = super::add_memory_tool_hooks(
            &claude_hooks,
            "footnote hook",
            true,
            "Edit|MultiEdit|Write|edit_file|write_file|Bash|.*create_issue$",
            "Bash|run_command",
            false,
        )
        .unwrap();
        assert_eq!(status, "registered");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_hooks).unwrap()).unwrap();
        assert_eq!(parsed["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(
            parsed["hooks"]["PostToolUseFailure"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let removed =
            super::remove_matching_hooks(&claude_hooks, super::is_memory_hook, false).unwrap();
        assert_eq!(removed, "removed");
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_hooks).unwrap()).unwrap();
        assert!(after["hooks"].as_object().unwrap().is_empty());

        let agy_hooks = t.path().join("agy_hooks.json");
        assert_eq!(
            super::add_agy_hooks(&agy_hooks, "footnote hook", false).unwrap(),
            "registered"
        );
        let agy_parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&agy_hooks).unwrap()).unwrap();
        let spec = &agy_parsed[super::MEMORY_SERVER];
        assert!(spec["PreToolUse"].as_array().unwrap().len() == 1);
        assert!(spec["PostToolUse"].as_array().unwrap().len() == 1);
    }

    /// #200: install --memory resolves the configured encrypted personal store from memory.json,
    /// avoids creating a plaintext state/memory.db, and updates existing MCP entries when switching stores.
    #[test]
    fn memory_install_uses_configured_encrypted_store_and_skips_plaintext_db() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let state = t.path().join("state");
        let store = t.path().join("personal-vault");
        for dir in [
            ".claude",
            ".codex",
            ".grok",
            ".dsh/profiles/desktop",
            ".gemini/config",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::write(
            home.join(".dsh/profiles/desktop/cordis.patch.yml"),
            "- id: other\n",
        )
        .unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let store_db = store.join("memory.db");
        std::fs::write(&store_db, b"encrypted-db-placeholder").unwrap();
        std::fs::write(store.join("ready"), b"").unwrap();
        std::fs::write(store.join("key.id"), [7u8; 16]).unwrap();

        let store_db_str = super::portable(&store_db);
        footnote_core::config::set_value(&state, "memory", "db", serde_json::json!(store_db_str))
            .unwrap();

        let out = super::memory_in(&home, &state, false, None).unwrap();
        assert_eq!(out["memory_db"], store_db_str);
        assert!(
            !state.join("memory.db").exists(),
            "plaintext <state>/memory.db must not be created when encrypted store is configured"
        );

        let claude: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            claude["mcpServers"]["footnote-memory"]["args"][1],
            store_db_str
        );
        let agy: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            agy["mcpServers"]["footnote-memory"]["args"][1],
            store_db_str
        );
        let codex = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(codex.contains(&store_db_str), "{codex}");
        let grok = std::fs::read_to_string(home.join(".grok/config.toml")).unwrap();
        assert!(grok.contains(&store_db_str), "{grok}");
        let dsh =
            std::fs::read_to_string(home.join(".dsh/profiles/desktop/cordis.patch.yml")).unwrap();
        assert!(dsh.contains(&store_db_str), "{dsh}");

        // Second run with the same configured store is idempotent for settings, MCP configs, and Antigravity hooks.
        // (Claude/Codex/DSH hooks match `footnote(.exe) hook`, whereas cargo test runs as `footnote-<hash>.exe`.)
        let claude_before = std::fs::read_to_string(home.join(".claude.json")).unwrap();
        let codex_before = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        let again = super::memory_in(&home, &state, false, None).unwrap();
        assert!(
            again["targets"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["what"] != "hooks" || row["agent"] == "antigravity")
                .all(|row| row["status"] == "already registered"),
            "{again}"
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".claude.json")).unwrap(),
            claude_before
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
            codex_before
        );

        // Switching to a second store updates already-registered agent MCP entries in place.
        let store2 = t.path().join("personal-vault-2");
        std::fs::create_dir_all(&store2).unwrap();
        let store2_db = store2.join("memory.db");
        std::fs::write(&store2_db, b"encrypted-db-2").unwrap();
        std::fs::write(store2.join("ready"), b"").unwrap();
        std::fs::write(store2.join("key.id"), [9u8; 16]).unwrap();
        let store2_db_str = super::portable(&store2_db);
        footnote_core::config::set_value(&state, "memory", "db", serde_json::json!(store2_db_str))
            .unwrap();

        let switched = super::memory_in(&home, &state, false, None).unwrap();
        assert_eq!(switched["memory_db"], store2_db_str);
        assert!(!state.join("memory.db").exists());
        let claude2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            claude2["mcpServers"]["footnote-memory"]["args"][1],
            store2_db_str
        );
        let codex2 = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(
            codex2.contains(&store2_db_str) && !codex2.contains(&store_db_str),
            "{codex2}"
        );
        let dsh2 =
            std::fs::read_to_string(home.join(".dsh/profiles/desktop/cordis.patch.yml")).unwrap();
        assert!(
            dsh2.contains(&store2_db_str) && !dsh2.contains(&store_db_str),
            "{dsh2}"
        );
    }
}

/// #293: a path written into a hook command, a shell profile, TOML or YAML reads back as that path.
#[cfg(test)]
mod path_quoting_tests {
    use super::{PathLine, codex_block, posix_word, shell_word, windows_word};
    use std::path::Path;

    /// One path for each character the issue names: `"`, `$`, backtick, `;` and `'`. Off Windows also `\`, an ordinary
    /// file-name character there (on Windows it is the separator, written as `/`).
    fn nasty() -> Vec<&'static str> {
        let mut paths = vec![
            "/opt/a\"b/footnote",
            "/opt/a$(id)$HOME/footnote",
            "/opt/a`id`/footnote",
            "/opt/a;id;/footnote",
            "/opt/O'Brien/footnote",
        ];
        if cfg!(not(windows)) {
            paths.push("/opt/a\\b/footnote");
        }
        paths
    }

    /// Plain paths stay bare and paths with a space are double-quoted, on both rules: what install wrote before #293.
    /// Only Windows warns about Grok's PowerShell.
    #[test]
    fn hook_words_keep_plain_and_spaced_paths() {
        let mut warnings = Vec::new();
        for p in [
            "C:/Users/x/AppData/Local/Programs/footnote/footnote.exe",
            "/usr/local/bin/footnote",
            "C:/Users/JOHNSM~1/a+b@c/footnote.exe",
            "/home/zoé/.local/bin/footnote",
        ] {
            assert_eq!(posix_word(p), p);
            assert_eq!(windows_word(p.to_string(), &mut warnings), p);
        }
        assert!(warnings.is_empty(), "{warnings:?}");
        let spaced = "C:/Users/John Smith/AppData/Local/Programs/footnote/footnote.exe";
        assert_eq!(posix_word(spaced), format!("\"{spaced}\""));
        assert_eq!(
            windows_word(spaced.to_string(), &mut warnings),
            format!("\"{spaced}\"")
        );
        assert_eq!(
            warnings,
            [format!(
                "{spaced} contains a space: the hook command is quoted for bash; Grok runs hooks under PowerShell, so set GROK_SHELL=bash for it"
            )]
        );
    }

    /// sh reads separators literally inside double quotes, but still expands `$` and `` ` `` and reads `"` and `\`
    /// there: those paths get single quotes.
    #[test]
    fn posix_word_double_quotes_separators_and_single_quotes_live_characters() {
        for p in [
            "/opt/a;id;/footnote",
            "/opt/O'Brien/footnote",
            "/opt/a&id|b/footnote",
            "/opt/a (x86) #1/footnote",
        ] {
            assert_eq!(posix_word(p), format!("\"{p}\""));
        }
        for (p, word) in [
            ("/opt/a$(id)/footnote", "'/opt/a$(id)/footnote'"),
            ("/opt/a`id`/footnote", "'/opt/a`id`/footnote'"),
            ("/opt/a\"b/footnote", "'/opt/a\"b/footnote'"),
            ("/opt/a\\b/footnote", "'/opt/a\\b/footnote'"),
            ("/opt/O'Brien $x/footnote", "'/opt/O'\\''Brien $x/footnote'"),
        ] {
            assert_eq!(posix_word(p), word);
        }
    }

    /// sh reads the word back as the path itself: nothing expands, nothing splits.
    #[cfg(unix)]
    #[test]
    fn shell_word_on_posix_reads_back_as_one_literal_word() {
        let mut warnings = Vec::new();
        for p in nasty().into_iter().chain([
            "/opt/O'Brien $HOME `id` a\"b;c\\d/footnote",
            "/home/John Smith/footnote",
            "/usr/local/bin/footnote",
        ]) {
            let word = shell_word(Path::new(p), &mut warnings).unwrap();
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf '[%s]' {word} hook"))
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("[{p}][hook]"),
                "{word}"
            );
        }
    }

    #[test]
    fn codex_block_writes_toml_basic_strings() {
        let header = "[mcp_servers.footnote]";
        assert_eq!(
            codex_block(
                header,
                Path::new("C:/Users/x/footnote.exe"),
                Path::new("C:/Users/x/c.db")
            )
            .unwrap(),
            "\n[mcp_servers.footnote]\ncommand = \"C:/Users/x/footnote.exe\"\nargs = [\"--db\", \"C:/Users/x/c.db\", \"mcp\"]\n"
        );
        // The exact escapes: a TOML basic string has no JSON-only escape such as `\/`.
        let quote = codex_block(header, Path::new("/opt/a\"b/footnote"), Path::new("/d")).unwrap();
        assert!(
            quote.contains("\ncommand = \"/opt/a\\\"b/footnote\"\n"),
            "{quote}"
        );
        if cfg!(not(windows)) {
            let slash =
                codex_block(header, Path::new("/opt/a\\b/footnote"), Path::new("/d")).unwrap();
            assert!(
                slash.contains("\ncommand = \"/opt/a\\\\b/footnote\"\n"),
                "{slash}"
            );
        }
        for p in nasty() {
            let block = codex_block(header, Path::new(p), Path::new(p)).unwrap();
            // Read back the way audit_prefix reads Codex's TOML strings: JSON string syntax.
            let value = |key: &str| block.lines().find_map(|l| l.strip_prefix(key)).unwrap();
            assert_eq!(
                serde_json::from_str::<String>(value("command = "))
                    .ok()
                    .as_deref(),
                Some(p),
                "{block}"
            );
            assert_eq!(
                serde_json::from_str::<Vec<String>>(value("args = ")).ok(),
                Some(vec!["--db".to_string(), p.to_string(), "mcp".to_string()]),
                "{block}"
            );
        }
    }

    #[test]
    fn path_line_keeps_plain_folders_and_refuses_a_colon() {
        let path_line = PathLine::new(Path::new("/home/u/.local/bin")).unwrap();
        assert_eq!(path_line.entry, "/home/u/.local/bin");
        assert_eq!(
            path_line.line,
            "export PATH=\"/home/u/.local/bin:$PATH\" # footnote\n"
        );
        // `PATH` cannot escape its separator: the folder would become two entries.
        assert!(PathLine::new(Path::new("/home/u/a:b/bin")).is_err());
    }

    /// Sourcing the line puts the folder itself first on `PATH`, and `$PATH` still expands. The entry is the marker
    /// a re-run looks for, so it must be in the line.
    #[cfg(unix)]
    #[test]
    fn path_line_reads_back_in_sh() {
        for p in nasty() {
            let PathLine { entry, line, .. } = PathLine::new(Path::new(p)).unwrap();
            assert!(line.contains(&entry), "{line}");
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{line}printf '%s' \"$PATH\""))
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{p}:/usr/bin:/bin"),
                "{line}"
            );
        }
    }

    /// A line an install before #293 wrote unescaped (it runs `$(id)` at every shell start) is replaced by the escaped
    /// one, once. The user's own lines, and Footnote's line for another folder, stay as they are.
    #[test]
    fn path_line_replaces_an_earlier_unescaped_line_once() {
        let t = tempfile::tempdir().unwrap();
        let rc = t.path().join(".profile");
        let read = || std::fs::read_to_string(&rc).unwrap();
        let path_line = PathLine::new(Path::new("/opt/$(id)/bin")).unwrap();
        let old = "export PATH=\"/opt/$(id)/bin:$PATH\" # footnote\n";
        let user = "# mine\nexport PATH=\"/opt/$(id)/bin:$PATH\"\nexport PATH=\"/opt/other/bin:$PATH\" # footnote\n";
        let before = format!("{user}{old}alias ll='ls -l'\n");
        std::fs::write(&rc, &before).unwrap();
        assert_eq!(path_line.add_to(&rc, true).unwrap(), "updated");
        assert_eq!(read(), before, "a dry run writes nothing");
        assert_eq!(path_line.add_to(&rc, false).unwrap(), "updated");
        let migrated = format!("{user}{}alias ll='ls -l'\n", path_line.line);
        assert_eq!(read(), migrated);
        assert_eq!(path_line.add_to(&rc, false).unwrap(), "already registered");
        assert_eq!(read(), migrated, "a repeat install adds nothing");
        // An install before the fix and one after it both left a line: only the escaped one stays.
        std::fs::write(&rc, format!("{old}{}{old}", path_line.line)).unwrap();
        assert_eq!(path_line.add_to(&rc, false).unwrap(), "updated");
        assert_eq!(read(), path_line.line);
    }

    /// Off Windows `\` is an ordinary file-name character: it is kept and escaped, and the line an earlier install
    /// wrote with it turned into `/` (naming another folder) is replaced.
    #[cfg(unix)]
    #[test]
    fn path_line_keeps_a_backslash_and_replaces_the_slashed_line() {
        let path_line = PathLine::new(Path::new("/opt/a\\b/bin")).unwrap();
        assert_eq!(path_line.entry, "/opt/a\\\\b/bin");
        let t = tempfile::tempdir().unwrap();
        let rc = t.path().join(".profile");
        std::fs::write(&rc, "export PATH=\"/opt/a/b/bin:$PATH\" # footnote\n").unwrap();
        assert_eq!(path_line.add_to(&rc, false).unwrap(), "updated");
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), path_line.line);
    }

    /// The `/` form of a folder holding `\` is also a real folder: when a footnote is installed there, its line stays.
    #[cfg(unix)]
    #[test]
    fn path_line_keeps_the_line_of_a_footnote_in_the_slashed_folder() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("a/b/bin");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("footnote"), "").unwrap();
        let path_line = PathLine::new(&t.path().join("a\\b/bin")).unwrap();
        let theirs = format!("export PATH=\"{}:$PATH\" # footnote\n", real.display());
        let rc = t.path().join(".profile");
        std::fs::write(&rc, &theirs).unwrap();
        assert_eq!(path_line.add_to(&rc, false).unwrap(), "registered");
        assert_eq!(
            std::fs::read_to_string(&rc).unwrap(),
            format!("{theirs}{}", path_line.line)
        );
    }

    /// A profile kept as a symlink (stow, chezmoi, home-manager) stays a link: its target is migrated in place and keeps
    /// its mode. The starting point of the edit is backed up beside the link, next to the older one-time backup.
    #[cfg(unix)]
    #[test]
    fn path_line_migrates_a_symlinked_profile_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let (dotfiles, home) = (t.path().join("dotfiles"), t.path().join("home"));
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let target = dotfiles.join("bashrc");
        let old = "alias ll='ls -l'\nexport PATH=\"/opt/$(id)/bin:$PATH\" # footnote\n";
        std::fs::write(&target, old).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = home.join(".bashrc");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::fs::write(home.join(".bashrc.footnote-backup"), "first install\n").unwrap();

        let path_line = PathLine::new(Path::new("/opt/$(id)/bin")).unwrap();
        assert_eq!(path_line.add_to(&link, false).unwrap(), "updated");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("alias ll='ls -l'\n{}", path_line.line)
        );
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            std::fs::read_to_string(home.join(".bashrc.footnote-backup")).unwrap(),
            "first install\n"
        );
        let versioned: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".bashrc.footnote-backup-"))
            .collect();
        assert_eq!(versioned.len(), 1, "{versioned:?}");
        assert_eq!(
            std::fs::read_to_string(home.join(&versioned[0])).unwrap(),
            old
        );
        assert!(
            !dotfiles.join("bashrc.footnote-backup").exists(),
            "no backup in the dotfiles repository"
        );
    }

    /// Every writer refuses a control character, a line break or a Unicode noncharacter; Windows hook commands keep
    /// their earlier rule (a follow-up).
    #[test]
    fn every_writer_refuses_a_control_character() {
        let ok = Path::new("/opt/footnote");
        for bad in [
            "/opt/a\nb/footnote",
            "/opt/a\rb/footnote",
            "/opt/a\0b/footnote",
            "/opt/a\u{2028}b/footnote",
            "/opt/a\u{FFFE}b/footnote",
            "/opt/a\u{FFFF}b/footnote",
            "/opt/a\u{FDD0}b/footnote",
            "/opt/a\u{10FFFF}b/footnote",
        ] {
            let bad = Path::new(bad);
            assert!(
                cfg!(windows) || shell_word(bad, &mut Vec::new()).is_err(),
                "{bad:?}"
            );
            let header = "[mcp_servers.footnote]";
            assert!(codex_block(header, bad, ok).is_err(), "{bad:?}");
            assert!(codex_block(header, ok, bad).is_err(), "{bad:?}");
            assert!(PathLine::new(bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(feature = "memory")]
    #[test]
    fn dsh_block_writes_yaml_double_quoted_scalars() {
        let plain = super::dsh_block(
            Path::new("/home/u/.dsh/footnote-memory-hooks.json"),
            Path::new("/usr/bin/footnote"),
            Path::new("/home/u/memory.db"),
            Path::new("/home/u"),
        )
        .unwrap();
        for line in [
            "        configPath: \"/home/u/.dsh/footnote-memory-hooks.json\"\n",
            "        command: \"/usr/bin/footnote\"\n",
            "        args: [\"--db\", \"/home/u/memory.db\", \"mcp\"]\n",
            "        cwd: \"/home/u\"\n",
        ] {
            assert!(plain.contains(line), "{plain}");
        }
        // The exact escapes, valid in a YAML double-quoted scalar.
        let quote = Path::new("/opt/a\"b/footnote");
        let block = super::dsh_block(quote, quote, quote, quote).unwrap();
        assert!(
            block.contains("        command: \"/opt/a\\\"b/footnote\"\n"),
            "{block}"
        );
        if cfg!(not(windows)) {
            let slash = Path::new("/opt/a\\b/footnote");
            let block = super::dsh_block(slash, slash, slash, slash).unwrap();
            assert!(
                block.contains("        cwd: \"/opt/a\\\\b/footnote\"\n"),
                "{block}"
            );
        }
        for p in nasty() {
            let path = Path::new(p);
            let block = super::dsh_block(path, path, path, path).unwrap();
            // YAML reads a double-quoted scalar in JSON string syntax as JSON does.
            let value = |key: &str| {
                block
                    .lines()
                    .find_map(|l| l.trim_start().strip_prefix(key))
                    .unwrap()
            };
            for key in ["configPath: ", "command: ", "cwd: "] {
                assert_eq!(
                    serde_json::from_str::<String>(value(key)).ok().as_deref(),
                    Some(p),
                    "{block}"
                );
            }
            assert_eq!(
                serde_json::from_str::<Vec<String>>(value("args: ")).ok(),
                Some(vec!["--db".to_string(), p.to_string(), "mcp".to_string()]),
                "{block}"
            );
        }
        let (ok, bad) = (Path::new("/home/u"), Path::new("/home/u/a\nb"));
        assert!(super::dsh_block(bad, ok, ok, ok).is_err());
        assert!(super::dsh_block(ok, ok, bad, ok).is_err());
    }

    /// The configured memory database is checked before install writes anything.
    #[cfg(feature = "memory")]
    #[test]
    fn memory_install_refuses_a_control_character_before_writing() {
        let t = tempfile::tempdir().unwrap();
        let (home, state) = (t.path().join("home"), t.path().join("state"));
        for dir in [".claude", ".codex", ".grok"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::create_dir_all(&state).unwrap();
        let db = t.path().join("a\nb").join("memory.db");
        footnote_core::config::set_value(
            &state,
            "memory",
            "db",
            serde_json::json!(super::portable(&db)),
        )
        .unwrap();
        let refused = super::memory_in(&home, &state, false, None);
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.to_string().contains("control character")),
            "{refused:?}"
        );
        assert!(!home.join(".claude.json").exists());
        assert!(!home.join(".codex/config.toml").exists());
        assert!(!t.path().join("a\nb").exists());
    }

    /// Off Windows a `\` in the configured database stays in every registration (#293 review: it used to become `/`).
    #[cfg(all(unix, feature = "memory"))]
    #[test]
    fn memory_install_keeps_a_backslash_in_the_database_path() {
        let t = tempfile::tempdir().unwrap();
        let (home, state) = (t.path().join("home"), t.path().join("state"));
        for dir in [".claude", ".codex"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::create_dir_all(&state).unwrap();
        let folder = t.path().join("a\\b");
        std::fs::create_dir_all(&folder).unwrap();
        let db = folder.join("memory.db");
        let db_str = db.to_str().unwrap();
        footnote_core::config::set_value(&state, "memory", "db", serde_json::json!(db_str))
            .unwrap();
        let out = super::memory_in(&home, &state, false, None).unwrap();
        assert_eq!(out["memory_db"], db_str);
        assert!(db.exists(), "the database created is the configured one");
        let claude: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(claude["mcpServers"]["footnote-memory"]["args"][1], db_str);
        let toml = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        let args = toml
            .lines()
            .find_map(|l| l.strip_prefix("args = "))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(args).ok(),
            Some(vec![
                "--db".to_string(),
                db_str.to_string(),
                "mcp".to_string()
            ]),
            "{toml}"
        );
    }
}
