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

/// `portable`, refusing a path that no config file, command line or scheduled task can carry safely: a line break or
/// NUL ends the line a profile, TOML or YAML file is read by (CWE-74/78, #201).
fn checked(path: &Path) -> Result<String> {
    let p = portable(path);
    if let Some(c) = p.chars().find(|c| matches!(c, '\n' | '\r' | '\0')) {
        let what = match c {
            '\n' => "a newline",
            '\r' => "a carriage return",
            _ => "a NUL character",
        };
        bail!(
            "refusing the path {p:?}: it contains {what}, which cannot be stored safely in a config file, hook command or scheduled task"
        );
    }
    Ok(p)
}

/// A TOML basic string and YAML double-quoted scalar for `s`, quotes included. Both accept `\"`, `\\`, `\n`, `\r`, `\t`
/// and `\uXXXX`; every control character (C0, DEL, C1), the Unicode line separators and the two non-characters are
/// escaped too, so a value can never end its line or string early. Ordinary text is written unchanged.
fn quoted(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{fffe}' | '\u{ffff}') =>
            {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A POSIX shell word for `s`: single-quoted, so nothing in it is special; an embedded `'` becomes `'\''`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A character that can stay unquoted in a shell word (a `~` only after the first character, where it is not a home folder;
/// no `,`, which PowerShell reads as an array).
fn is_bare_char(i: usize, c: char) -> bool {
    c.is_alphanumeric() || "/._-:+@=%".contains(c) || (c == '~' && i > 0)
}

/// The characters PowerShell reads as a single quote: each ends a single-quoted string, and two in a row write one back.
const PS_SINGLE_QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];

/// Whether `s` is literal inside double quotes in bash, PowerShell and cmd: none of `"`, `$`, backtick, `\` and `!` is in it,
/// nor a curly double quote, which PowerShell ends a double-quoted string at.
fn is_double_quote_safe(s: &str) -> bool {
    !s.contains(['"', '$', '`', '\\', '!', '\u{201c}', '\u{201d}', '\u{201e}'])
}

/// The `export PATH=...` line that prepends `dir` (still `$PATH`-expandable), and the marker that tells it is already in a profile.
/// A folder with nothing special in it keeps the long-standing `export PATH="dir:$PATH"` form; any other is single-quoted.
#[cfg(any(not(windows), test))]
fn posix_path_line(dir: &str) -> (String, String) {
    if is_double_quote_safe(dir) {
        (
            dir.to_string(),
            format!("export PATH=\"{dir}:$PATH\" # footnote\n"),
        )
    } else {
        let word = sh_quote(dir);
        let line = format!("export PATH={word}:\"$PATH\" # footnote\n");
        (word, line)
    }
}

/// Refuse a folder the shell would split into two `PATH` entries: `:` separates them, and no quoting inside `PATH=...` can
/// stop that, so the folder would never land on `PATH` (#322).
#[cfg(any(not(windows), test))]
fn posix_path_entry(dir: &str) -> Result<()> {
    if dir.contains(':') {
        bail!(
            "refusing the folder {dir:?} for PATH: it contains ':', which separates PATH entries, so the shell would split it in two; move Footnote to a folder without one"
        );
    }
    Ok(())
}

/// Refuse a folder the Windows user `PATH` would split into two entries: `;` separates them and cannot be escaped, so
/// the folder would never land on `PATH` (#323).
#[cfg(any(windows, test))]
fn windows_path_entry(dir: &str) -> Result<()> {
    if dir.contains(';') {
        bail!(
            "refusing the folder {dir:?} for PATH: it contains ';', which separates PATH entries, so Windows would split it in two; move Footnote to a folder without one"
        );
    }
    Ok(())
}

/// The Task Scheduler `/tr` command line: the daemon, quoted for the Windows command-line rules. A Windows path cannot
/// hold a `"`, so one is refused instead of escaped; no shell reads this line, so `$`, `;`, `&` and `|` are literal.
#[cfg(any(windows, test))]
fn windows_task_command(exe: &Path, db: &Path) -> Result<String> {
    let (exe, db) = (checked(exe)?, checked(db)?);
    for p in [&exe, &db] {
        if p.contains('"') {
            bail!(
                "refusing the path {p:?}: a double quote cannot be quoted in a Windows command line"
            );
        }
    }
    Ok(format!(
        "\"{exe}\" --db \"{db}\" serve --mcp --daemon --idle-seconds {}",
        crate::daemon::DEFAULT_IDLE_SECONDS
    ))
}

fn command(db: &Path) -> Result<Value> {
    let exe = std::env::current_exe().context("locate this executable")?;
    Ok(json!({
        "command": portable(&exe),
        "args": ["--db", portable(db), "mcp"],
    }))
}

/// Configs that can hold tokens or launch commands: written owner-only when we create them (#766).
fn is_private_config(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str());
    let in_codex = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(".codex"));
    name.is_some_and(|n| {
        n.eq_ignore_ascii_case(".claude.json")
            || n.eq_ignore_ascii_case(".mcp.json")
            || n.eq_ignore_ascii_case("hooks.json")
            || (in_codex && n.eq_ignore_ascii_case("config.toml"))
    })
}

/// Resolve symlinks so an atomic replace writes beside the real file and leaves any symlink intact (#558).
/// Falls back to manual `read_link` resolution when the final target does not exist yet (dangling symlink).
fn resolve_write_target(path: &Path) -> Result<PathBuf> {
    const MAX_SYMLINK_HOPS: usize = 32;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(path.to_path_buf()),
        Err(e) => return Err(e.into()),
    };
    if !meta.file_type().is_symlink() {
        return Ok(path.to_path_buf());
    }
    if let Ok(real) = std::fs::canonicalize(path) {
        return Ok(real);
    }
    let mut cur = path.to_path_buf();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..MAX_SYMLINK_HOPS {
        if !seen.insert(cur.clone()) {
            bail!("symlink loop resolving {}", path.display());
        }
        let meta = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cur),
            Err(e) => return Err(e.into()),
        };
        if !meta.file_type().is_symlink() {
            return Ok(cur);
        }
        let target =
            std::fs::read_link(&cur).with_context(|| format!("read symlink {}", cur.display()))?;
        cur = if target.is_absolute() {
            target
        } else {
            cur.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(target)
        };
    }
    bail!("too many symlink levels resolving {}", path.display());
}

fn backup(path: &Path) -> Result<()> {
    let mut src = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    #[cfg(unix)]
    let src_meta = src.metadata()?;
    let is_private = is_private_config(path)
        || resolve_write_target(path)
            .ok()
            .is_some_and(|t| is_private_config(&t));
    let mut backup_path = path.to_path_buf();
    let name = format!(
        "{}.{SERVER}-backup",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    );
    backup_path.set_file_name(name);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut dst = match opts.open(&backup_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // A crash can leave an empty, half-made backup that would block every later one. Keep a real backup, clear a stale one.
            let stale = std::fs::symlink_metadata(&backup_path)
                .is_ok_and(|m| m.file_type().is_file() && m.len() == 0)
                && src.metadata().is_ok_and(|m| m.len() > 0);
            if !stale {
                return Ok(());
            }
            std::fs::remove_file(&backup_path)?;
            match opts.open(&backup_path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) => return Err(e.into()),
    };
    // Lock down Windows ACL while the file is still empty, before writing any bytes (#558).
    #[cfg(windows)]
    if is_private && let Err(e) = footnote_core::state::make_file_private(&backup_path) {
        drop(dst);
        let _ = std::fs::remove_file(&backup_path);
        return Err(e);
    }
    if let Err(e) = std::io::copy(&mut src, &mut dst).and_then(|_| std::io::Write::flush(&mut dst))
    {
        drop(dst);
        let _ = std::fs::remove_file(&backup_path);
        return Err(e.into());
    }
    #[cfg(unix)]
    if !is_private && let Err(e) = dst.set_permissions(src_meta.permissions()) {
        drop(dst);
        let _ = std::fs::remove_file(&backup_path);
        return Err(e.into());
    }
    #[cfg(not(unix))]
    let _ = is_private;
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

/// Replace `path` through a temp file beside the real target and `persist_temp`, so a crash never leaves a
/// half-written agent config, symlinks stay intact (#558), file permissions (or `0600` for missing private configs)
/// are preserved, and Windows sharing denials are retried. Agents such as Claude Code rewrite their own file while
/// running: if it changed since we read it, stop instead of overwriting.
fn replace_atomically(
    path: &Path,
    read_stamp: &Option<(std::time::SystemTime, u64)>,
    text: String,
) -> Result<()> {
    use std::io::Write;
    #[cfg(test)]
    replace_hook("before-check", path)?;
    if &file_stamp(path) != read_stamp {
        bail!(
            "{} changed while it was being updated (the agent is probably running); close it and re-run install",
            path.display()
        );
    }
    let target = resolve_write_target(path)?;
    let is_private = is_private_config(path) || is_private_config(&target);
    let existing_perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let target_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "config".to_string());
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{target_name}.footnote-tmp-"))
        .tempfile_in(dir)
        .with_context(|| format!("create temp file in {}", dir.display()))?;
    // On Windows std::fs::Permissions omits DACLs, so restrict every `.claude.json` write before writing bytes (#558).
    #[cfg(windows)]
    if is_private {
        footnote_core::state::make_file_private(tmp.path())?;
    }
    tmp.write_all(text.as_bytes())
        .with_context(|| format!("write {}", tmp.path().display()))?;
    tmp.flush()
        .with_context(|| format!("flush {}", tmp.path().display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(perms) = existing_perms {
            tmp.as_file().set_permissions(perms)?;
        } else if is_private {
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (existing_perms, is_private);

    #[cfg(test)]
    replace_hook("temp-written", &target)?;
    // Re-verify just before the swap: a writer or a swapped link since the first check must not be overwritten.
    if &file_stamp(path) != read_stamp || resolve_write_target(path)? != target {
        bail!(
            "{} changed while it was being updated (the agent is probably running); close it and re-run install",
            path.display()
        );
    }
    crate::atomic::persist_temp(tmp, &target).map_err(|e| {
        match e.downcast::<tempfile::PersistError>() {
            Ok(failed) => {
                anyhow::Error::from(failed.error).context(format!("replace {}", target.display()))
            }
            Err(e) => e,
        }
    })
}

/// Test seam: runs at a named point inside `replace_atomically` (a concurrent writer, a failing write).
#[cfg(test)]
type ReplaceHook = Box<dyn FnMut(&str, &Path) -> Result<()>>;

#[cfg(test)]
thread_local! {
    static REPLACE_HOOK: std::cell::RefCell<Option<ReplaceHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn replace_hook(stage: &str, path: &Path) -> Result<()> {
    let hook = REPLACE_HOOK.with(|h| h.borrow_mut().take());
    let Some(mut hook) = hook else { return Ok(()) };
    let out = hook(stage, path);
    REPLACE_HOOK.with(|h| *h.borrow_mut() = Some(hook));
    out
}

fn write_codex_toml(path: &Path, db: &Path, dry_run: bool) -> Result<&'static str> {
    codex_server(path, SERVER, db, dry_run)
}

/// The `[mcp_servers.<name>]` table (Codex and Grok `config.toml`) that starts `exe --db <db> mcp`.
fn codex_block(name: &str, exe: &Path, db: &Path) -> Result<String> {
    Ok(format!(
        "\n[mcp_servers.{name}]\ncommand = {}\nargs = [\"--db\", {}, \"mcp\"]\n",
        quoted(&checked(exe)?),
        quoted(&checked(db)?)
    ))
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_single && !in_double {
            return &line[..i];
        }
    }
    line
}

fn toml_table_header(line: &str) -> Option<&str> {
    let t = strip_toml_comment(line).trim();
    if t.starts_with("[[") {
        return None;
    }
    t.strip_prefix('[')?.strip_suffix(']').map(str::trim)
}

fn has_toml_table(text: &str, name: &str) -> bool {
    let exact = format!("mcp_servers.{name}");
    let prefix = format!("mcp_servers.{name}.");
    text.lines()
        .any(|line| toml_table_header(line).is_some_and(|h| h == exact || h.starts_with(&prefix)))
}

fn codex_server(path: &Path, name: &str, db: &Path, dry_run: bool) -> Result<&'static str> {
    let exe = std::env::current_exe().context("locate this executable")?;
    let header = format!("[mcp_servers.{name}]");
    let block = codex_block(name, &exe, db)?;
    if !path.exists() {
        return append_once(path, &header, &block, dry_run);
    }
    let stamp = file_stamp(path);
    let existing =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if !has_toml_table(&existing, name) {
        return append_once_unchecked(path, &block, dry_run);
    }
    if existing.replace("\r\n", "\n").contains(block.trim()) {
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
            replace_atomically(path, &stamp, text)?;
        }
        return Ok("registered");
    }
    Ok("already registered")
}

fn append_once_unchecked(path: &Path, block: &str, dry_run: bool) -> Result<&'static str> {
    let stamp = file_stamp(path);
    let existing = if path.exists() {
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?
    } else {
        String::new()
    };
    if !dry_run {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        backup(path)?;
        let mut text = existing;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(block);
        replace_atomically(path, &stamp, text)?;
    }
    Ok("registered")
}

/// Append `block` to a text file unless `marker` is already in it (creating the file and its folder if needed).
fn append_once(path: &Path, marker: &str, block: &str, dry_run: bool) -> Result<&'static str> {
    let stamp = file_stamp(path);
    let existing = if path.exists() {
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?
    } else {
        String::new()
    };
    if existing.contains(marker) {
        return Ok("already registered");
    }
    if !dry_run {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        backup(path)?;
        let mut text = existing;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(block);
        replace_atomically(path, &stamp, text)?;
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
        let command = match windows_task_command(&exe, db) {
            Ok(command) => command,
            Err(e) => return json!({"task": task, "status": format!("error: {e}")}),
        };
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
    if let Some(gh) = std::env::var_os("GEMINI_HOME").filter(|v| !v.is_empty())
        && let Some(gh) = crate::home::canonical_subdir_of_home(&gh, home)
        && gh.is_dir()
    {
        push_unique("antigravity (GEMINI_HOME)", gh.join("config"));
    }
    out
}

fn agy_mcp_entry(entry: &Value) -> Value {
    let mut out = entry.clone();
    if let Some(obj) = out.as_object_mut() {
        let mut tools = serde_json::Map::new();
        tools.insert("footnote_recall".to_string(), json!({"eager": true}));
        #[cfg(feature = "code")]
        tools.insert("footnote_code".to_string(), json!({"eager": true}));
        obj.insert("tools".to_string(), Value::Object(tools));
    }
    out
}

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
    fn is_exe(exe: &str, stem: &str) -> bool {
        exe_name(exe).is_some_and(|n| {
            n.eq_ignore_ascii_case(stem) || n.eq_ignore_ascii_case(&format!("{stem}.exe"))
        })
    }
    command.trim().strip_suffix(" hook").is_some_and(|exe| {
        // The Docker daemon's hook (scripts/docker-agents.*): `<docker> exec -i <container> footnote hook`. Counted as
        // ours so install replaces it instead of adding a second memory hook, and uninstall removes it.
        if let Some((docker, rest)) = exe.split_once(" exec -i ") {
            let mut it = rest.split_whitespace();
            if it.next().is_some() && it.next() == Some("footnote") && it.next().is_none() {
                return is_exe(docker, "docker");
            }
        }
        is_exe(exe, "footnote")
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

/// True when `footnote-memory` in Antigravity `hooks.json` already registers a `PreToolUse` matcher covering
/// both `run_command` and edit tools (so `footnote-lean` omits redundant overlapping matchers).
fn agy_memory_covers_lean_tools(root: &serde_json::Map<String, Value>) -> bool {
    let Some(pre) = root
        .get(MEMORY_SERVER)
        .and_then(|s| s.get("PreToolUse"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let mut covers_run = false;
    let mut covers_edit = false;
    for group in pre {
        if group.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if let Some(m) = group["matcher"].as_str() {
            for pat in m.split('|') {
                if pat == "run_command" {
                    covers_run = true;
                } else if pat == "edit_file" {
                    covers_edit = true;
                }
            }
        }
    }
    covers_run && covers_edit
}

/// The read and search matcher stays registered even though small reads pass through: the same hook run is the only
/// writer of the Antigravity duplicate-read cache and the large-file outline gate (#612). The spawn is cut by keeping a
/// memory-covered install to one read/search group, never by dropping the tools.
fn agy_lean_desired(command: &str, memory_covers_cmd_and_edit: bool) -> Value {
    if memory_covers_cmd_and_edit {
        let read_grep_matcher =
            crate::run::join_tool_matcher(&[&["read_file", "view_file"], &["grep_search"]]);
        json!({
            "PreToolUse": [
                {
                    "matcher": read_grep_matcher,
                    "hooks": [{"type": "command", "command": command, "timeout": 5}],
                },
            ],
        })
    } else {
        // Antigravity tool hooks (`PreToolUse`, `PostToolUse`) require grouped `{matcher, hooks}` entries.
        // Keep `run_command` as the first group and add a disjoint file/search matcher group (#65).
        let lean_file_matcher = crate::run::join_tool_matcher(&[
            &["read_file", "view_file"],
            crate::run::AGY_EDIT_TOOLS,
            &["grep_search"],
        ]);
        json!({
            "PreToolUse": [
                {
                    "matcher": "run_command",
                    "hooks": [{"type": "command", "command": command, "timeout": 5}],
                },
                {
                    "matcher": lean_file_matcher,
                    "hooks": [{"type": "command", "command": command, "timeout": 5}],
                },
            ],
        })
    }
}

#[cfg(feature = "memory")]
fn agy_lean_command(root: &serde_json::Map<String, Value>) -> Option<String> {
    let pre = root.get(LEAN_SERVER)?.get("PreToolUse")?.as_array()?;
    for group in pre {
        for hook in group["hooks"].as_array().into_iter().flatten() {
            if let Some(cmd) = hook["command"].as_str()
                && is_lean_hook(cmd)
            {
                return Some(cmd.to_string());
            }
        }
    }
    None
}

#[cfg(feature = "memory")]
/// Add or update the named `"footnote-memory"` hook entry in Antigravity's `~/.gemini/config/hooks.json`,
/// leaving all other named hooks untouched.
fn add_agy_hooks(path: &Path, command: &str, dry_run: bool) -> Result<&'static str> {
    let pre_matcher = crate::run::join_tool_matcher(&[
        crate::run::AGY_EDIT_TOOLS,
        &["run_command", "create_issue", ".*create_issue"],
    ]);
    let post_matcher =
        crate::run::join_tool_matcher(&[crate::run::AGY_EDIT_TOOLS, &["run_command"]]);
    let desired = json!({
        "SessionStart": [{"type": "command", "command": command, "timeout": 15}],
        "PreInvocation": [{"type": "command", "command": command, "timeout": 10}],
        "PreToolUse": [{
            "matcher": pre_matcher,
            "hooks": [{"type": "command", "command": command, "timeout": 5}],
        }],
        "PostToolUse": [{
            "matcher": post_matcher,
            "hooks": [{"type": "command", "command": command, "timeout": 5}],
        }],
        "Stop": [{"type": "command", "command": command, "timeout": 5}],
    });
    merge_json(path, dry_run, |root| {
        let mut changed = false;
        if root.get(MEMORY_SERVER) != Some(&desired) {
            root.insert(MEMORY_SERVER.to_string(), desired);
            changed = true;
        }
        // When both Memory and Lean are installed, drop redundant run_command/edit matchers from Lean (#592).
        if let Some(lean_cmd) = agy_lean_command(root) {
            let lean_desired = agy_lean_desired(&lean_cmd, true);
            if root.get(LEAN_SERVER) != Some(&lean_desired) {
                root.insert(LEAN_SERVER.to_string(), lean_desired);
                changed = true;
            }
        }
        Ok(changed)
    })
}

/// The hook command's executable word. One `settings.json` serves bash (Claude Code) and PowerShell (Grok), so the word is
/// quoted to read the same in both, and Grok puts the call operator in front of an opening quoted word itself:
/// - nothing special: unquoted;
/// - a space and nothing that expands in double quotes: `"..."` (#201);
/// - no quote character: `'...'`, where nothing expands in either shell;
/// - a quote character (`'`, or a curly one PowerShell also ends a string at) and nothing that expands: `"..."`.
///
/// A quote character together with a character that expands has no word both shells read alike: bash's `'\''` is not
/// PowerShell's `''`. That word is quoted for bash and the user is told to set `GROK_SHELL=bash` (#322).
fn shell_word(path: &Path, warnings: &mut Vec<String>) -> Result<String> {
    let p = checked(path)?;
    if p.chars().enumerate().all(|(i, c)| is_bare_char(i, c)) {
        return Ok(p);
    }
    let double_quotable = is_double_quote_safe(&p);
    if p.contains(' ') && double_quotable {
        return Ok(format!("\"{p}\""));
    }
    if !p.contains(PS_SINGLE_QUOTES) {
        return Ok(sh_quote(&p));
    }
    if double_quotable {
        return Ok(format!("\"{p}\""));
    }
    warnings.push(format!(
        "{p} contains a quote and a character that expands in double quotes: the hook command is quoted for bash, which PowerShell reads differently; Grok runs hooks under PowerShell, so set GROK_SHELL=bash for it"
    ));
    Ok(sh_quote(&p))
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
        let st = merge_json(&hooks, dry_run, |root| {
            let desired = agy_lean_desired(&command, agy_memory_covers_lean_tools(root));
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
    // The hooks above never run for an agent that is the Windows program (#353).
    warnings.extend(crate::wsl::warnings());

    Ok(json!({
        "dry_run": dry_run,
        "hook": command,
        "targets": report,
        "rtk_removed": rtk_removed,
        "warnings": warnings,
        "note": "restart each agent to reload hooks; `footnote uninstall --lean` removes only Lean hooks without touching Memory",
    }))
}

#[cfg(all(windows, test))]
fn norm_win_dir(s: &str) -> &str {
    let t = s.trim();
    if t.len() > 3 {
        t.trim_end_matches(['\\', '/'])
    } else {
        t
    }
}

#[cfg(all(windows, test))]
fn merge_windows_path_entries(existing: &str, dir: &str) -> Option<String> {
    let target = norm_win_dir(dir);
    let already = existing
        .split(';')
        .filter(|p| !p.trim().is_empty())
        .any(|p| norm_win_dir(p).eq_ignore_ascii_case(target));
    if already {
        return None;
    }
    let base = existing.trim_end_matches(';');
    if base.is_empty() {
        Some(dir.to_string())
    } else {
        Some(format!("{base};{dir}"))
    }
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
fn find_dsh_block(text: &str, marker: &str, tail: &str) -> Option<(usize, usize)> {
    let m = marker.trim_end_matches(['\r', '\n']);
    let t = tail.trim_end_matches(['\r', '\n']);
    let start = text.find(m)?;
    let rel_end = text[start..].find(t)?;
    let mut end = start + rel_end + t.len();
    if text[end..].starts_with("\r\n") {
        end += 2;
    } else if text[end..].starts_with('\n') {
        end += 1;
    }
    Some((start, end))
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
        return append_once(path, marker.trim_end_matches(['\r', '\n']), block, dry_run);
    }
    let stamp = file_stamp(path);
    let existing =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if let Some((start, end)) = find_dsh_block(&existing, marker, tail) {
        if existing[start..end].replace("\r\n", "\n") == block.replace("\r\n", "\n") {
            return Ok("already registered");
        }
        if !dry_run {
            backup(path)?;
            let updated = format!("{}{block}{}", &existing[..start], &existing[end..]);
            replace_atomically(path, &stamp, updated)?;
        }
        return Ok("registered");
    }
    let m = marker.trim_end_matches(['\r', '\n']);
    if existing.contains(m) {
        bail!(
            "{} has an incomplete Footnote block (missing `{}`); remove or repair it and re-run install",
            path.display(),
            tail.trim()
        );
    }
    append_once_unchecked(path, block, dry_run)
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

/// The DeepSeek Harness profile patch (`cordis.patch.yml`): the hooks bridge and the memory MCP client.
#[cfg(feature = "memory")]
fn dsh_block(hooks: &Path, exe: &Path, db: &Path, home: &Path) -> Result<String> {
    Ok(format!(
        "# Footnote agent memory (footnote install --memory)\n- insert:\n    - id: {MEMORY_SERVER}-hooks\n      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n      config:\n        configPath: {}\n    - id: {MEMORY_SERVER}-mcp\n      name: \"@deepseek-ai/dsh-mcp-client\"\n      config:\n        transport: stdio\n        serverName: {MEMORY_SERVER}\n        command: {}\n        args: [\"--db\", {}, \"mcp\"]\n        env: {{}}\n        cwd: {}\n        toolCallTimeoutMs: 60000\n        closeTimeoutMs: 5000\n        expandTemplates: false\n        failOnStartupError: false\n",
        quoted(&checked(hooks)?),
        quoted(&checked(exe)?),
        quoted(&checked(db)?),
        quoted(&checked(home)?)
    ))
}

/// Claude-format tool hooks for Claude Code and DeepSeek Harness's bridge: edits, shell and issue creation before the
/// call; edits, shell and Antigravity's `run_command` after it.
#[cfg(feature = "memory")]
static CLAUDE_PRE_MATCHER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    crate::run::join_tool_matcher(&[
        crate::run::CLAUDE_EDIT_TOOLS,
        crate::run::AGY_EDIT_TOOLS,
        &["Bash", ".*create_issue$"],
    ])
});
#[cfg(feature = "memory")]
static CLAUDE_POST_MATCHER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    crate::run::join_tool_matcher(&[
        crate::run::CLAUDE_EDIT_TOOLS,
        crate::run::AGY_EDIT_TOOLS,
        &["Bash", "run_command"],
    ])
});
/// Codex's tool hooks, the same before and after the call.
#[cfg(feature = "memory")]
static CODEX_MATCHER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    crate::run::join_tool_matcher(&[crate::run::CLAUDE_EDIT_TOOLS, &["Bash"]])
});

/// The same three events everywhere: pack at start, recall per prompt, and at Stop the request that makes the agent save
/// its memories (Codex and DeepSeek's bridge have no compaction or end-of-session event, and none is needed).
#[cfg(feature = "memory")]
const MEMORY_EVENTS: [(&str, u64); 3] =
    [("SessionStart", 15), ("UserPromptSubmit", 10), ("Stop", 5)];

/// The /remember text is the save request itself: the agent writes its memories with the footnote_remember tool.
/// Uninstall finds it by [`REMEMBER_PREFIX`], its first words.
#[cfg(feature = "memory")]
const REMEMBER: &str = "Footnote memory: save what is worth remembering from this conversation with the footnote_remember tool (MCP server footnote-memory). Each memory is one self-contained sentence with absolute dates. kind: preference (how the user likes to work), fact (a decision, convention or date), fix (a problem, its cause and the fix) or session (what was achieved, what is left). scope: this project's repository name in lower case by default (anything about this project, including project preferences; its name on its git remote, else its folder name); \"user\" only when it would still hold in an unrelated project; \"personal\" only for private-life data (owner-only, waits for review). observed_at: today's date. Skip what is already remembered or readable in the code. Then confirm in one short line.\n";
#[cfg(feature = "memory")]
const REMEMBER_PREFIX: &str = "Footnote memory: save what is worth remembering";

/// First and last line of the block `install --memory` puts in DeepSeek Harness's profile patch.
#[cfg(feature = "memory")]
const DSH_MARKER: &str = "# Footnote agent memory (footnote install --memory)\n";
#[cfg(feature = "memory")]
const DSH_TAIL: &str = "failOnStartupError: false\n";

/// The tool hooks a Claude-format hooks file gets, and whether the agent has a `PostToolUseFailure` event.
#[cfg(feature = "memory")]
struct ToolMatchers {
    pre: &'static str,
    post: &'static str,
    failure_event: bool,
}

#[cfg(feature = "memory")]
fn claude_matchers() -> ToolMatchers {
    ToolMatchers {
        pre: CLAUDE_PRE_MATCHER.as_str(),
        post: CLAUDE_POST_MATCHER.as_str(),
        failure_event: true,
    }
}

/// How an agent lists its MCP servers.
#[cfg(feature = "memory")]
enum McpFile {
    /// `mcpServers` in a JSON file.
    Json,
    /// `mcpServers` in Antigravity's `mcp_config.json`, with its eager tools.
    AntigravityJson,
    /// `[mcp_servers.<name>]` in a TOML file (Codex, Grok).
    Toml,
    /// The block in DeepSeek Harness's profile patch, which also points its hooks bridge at the hooks file.
    DeepSeekPatch,
}

/// How an agent runs the memory hook.
#[cfg(feature = "memory")]
enum HookFile {
    /// Claude-format `hooks` in a settings file other tools share.
    Claude(ToolMatchers),
    /// Claude-format `hooks` in a file Footnote owns alone (DeepSeek Harness's bridge); uninstall deletes it.
    Bridge(ToolMatchers),
    /// Antigravity's `hooks.json`.
    Antigravity,
    /// Another agent's hooks file, which this agent also reads (Grok reads Claude Code's); that agent writes it.
    Shared,
}

/// Where an agent finds the /remember text.
#[cfg(feature = "memory")]
enum RememberFile {
    /// A Markdown command or prompt file.
    Command,
    /// Antigravity's `skills/remember/SKILL.md`.
    AntigravitySkill,
}

/// One agent's Memory layout. Install, uninstall and `footnote status` all read [`memory_agents`], so an agent's files
/// are described in one place.
#[cfg(feature = "memory")]
struct MemoryAgent {
    name: String,
    /// The agent is on this machine; `footnote status` lists only these.
    detected: bool,
    /// `install --memory` writes this agent's files (DeepSeek Harness waits for its profile patch).
    installable: bool,
    mcp: (McpFile, PathBuf),
    hooks: (HookFile, PathBuf),
    remember: Option<(RememberFile, PathBuf)>,
    /// Codex sessions, read to tell when Codex skipped an untrusted hook (#573).
    trust_sessions: Option<PathBuf>,
}

/// Every agent Memory knows, in install order. Profiles and Antigravity folders are expanded from what is on disk.
#[cfg(feature = "memory")]
fn memory_agents(home: &Path) -> Vec<MemoryAgent> {
    let claude_like = |name: String, dir: &Path, mcp: PathBuf, detected: bool| MemoryAgent {
        name,
        detected,
        installable: detected,
        mcp: (McpFile::Json, mcp),
        hooks: (
            HookFile::Claude(claude_matchers()),
            dir.join("settings.json"),
        ),
        remember: Some((
            RememberFile::Command,
            dir.join("commands").join("remember.md"),
        )),
        trust_sessions: None,
    };
    let claude = home.join(".claude");
    let mut agents = vec![claude_like(
        "claude-code".into(),
        &claude,
        home.join(".claude.json"),
        claude.exists(),
    )];
    for (name, dir) in claude_profiles(home) {
        agents.push(claude_like(name, &dir, dir.join(".claude.json"), true));
    }
    // Grok lists only its own config.toml servers; same TOML keys as Codex. Its hooks come from ~/.claude/settings.json.
    let grok = home.join(".grok");
    agents.push(MemoryAgent {
        name: "grok".into(),
        detected: grok.exists(),
        installable: grok.exists(),
        mcp: (McpFile::Toml, grok.join("config.toml")),
        hooks: (HookFile::Shared, claude.join("settings.json")),
        remember: None,
        trust_sessions: None,
    });
    let codex = home.join(".codex");
    agents.push(MemoryAgent {
        name: "codex".into(),
        detected: codex.exists(),
        installable: codex.exists(),
        mcp: (McpFile::Toml, codex.join("config.toml")),
        hooks: (
            HookFile::Claude(ToolMatchers {
                pre: CODEX_MATCHER.as_str(),
                post: CODEX_MATCHER.as_str(),
                failure_event: false,
            }),
            codex.join("hooks.json"),
        ),
        remember: Some((
            RememberFile::Command,
            codex.join("prompts").join("remember.md"),
        )),
        trust_sessions: Some(codex.join("sessions")),
    });
    // DeepSeek Harness: its Claude Code hooks bridge runs a dedicated hooks file (not all of Claude's hooks), and an
    // mcp-client entry serves the memory database. The bridge package itself (@deepseek-ai/dsh-hooks-claude-code,
    // pinned to the app's version) is installed with DeepSeek's plugin manager.
    let patch = home.join(".dsh/profiles/desktop/cordis.patch.yml");
    agents.push(MemoryAgent {
        name: "deepseek-harness".into(),
        detected: home.join(".dsh").exists(),
        installable: patch.exists(),
        mcp: (McpFile::DeepSeekPatch, patch),
        hooks: (
            HookFile::Bridge(claude_matchers()),
            home.join(".dsh").join("footnote-memory-hooks.json"),
        ),
        remember: None,
        trust_sessions: None,
    });
    let mut agy_dirs: Vec<(String, PathBuf, bool)> = antigravity_config_dirs(home)
        .into_iter()
        .map(|(name, cfg)| (name, cfg, true))
        .collect();
    if agy_dirs.is_empty() {
        // Not detected, but listed so uninstall still cleans the standard folder.
        agy_dirs.push(("antigravity".into(), home.join(".gemini/config"), false));
    }
    for (name, cfg, detected) in agy_dirs {
        agents.push(MemoryAgent {
            name,
            detected,
            installable: detected,
            mcp: (McpFile::AntigravityJson, cfg.join("mcp_config.json")),
            hooks: (HookFile::Antigravity, cfg.join("hooks.json")),
            remember: Some((
                RememberFile::AntigravitySkill,
                cfg.join("skills/remember/SKILL.md"),
            )),
            trust_sessions: None,
        });
    }
    agents
}

/// The agent that reads `agent`'s hooks file as its own (Grok for Claude Code). Both are installed through `agent`.
#[cfg(feature = "memory")]
fn hooks_sharer<'a>(agents: &'a [MemoryAgent], agent: &MemoryAgent) -> Option<&'a MemoryAgent> {
    if matches!(agent.hooks.0, HookFile::Shared) {
        return None;
    }
    agents
        .iter()
        .find(|other| matches!(other.hooks.0, HookFile::Shared) && other.hooks.1 == agent.hooks.1)
}

/// Two writes to one file report as one row: "registered" when either changed it.
#[cfg(feature = "memory")]
fn either_registered(first: &'static str, second: &'static str) -> &'static str {
    if first == "registered" || second == "registered" {
        "registered"
    } else {
        first
    }
}

/// The memory hook on the three events plus the tool hooks, in one Claude-format hooks file.
#[cfg(feature = "memory")]
fn add_claude_memory_hooks(
    path: &Path,
    command: &str,
    matchers: &ToolMatchers,
    dry_run: bool,
) -> Result<&'static str> {
    let events = add_hooks(path, &MEMORY_EVENTS, command, dry_run)?;
    let tools = add_memory_tool_hooks(
        path,
        command,
        matchers.failure_event,
        matchers.pre,
        matchers.post,
        dry_run,
    )?;
    Ok(either_registered(events, tools))
}

/// What `install --memory` writes into every agent's files.
#[cfg(feature = "memory")]
struct MemoryInstall<'a> {
    home: &'a Path,
    exe: &'a Path,
    db: &'a Path,
    entry: &'a Value,
    command: &'a str,
    dry_run: bool,
}

#[cfg(feature = "memory")]
type ReportRow<'r> = dyn FnMut(&str, &str, &Path, Result<&'static str>) -> Result<()> + 'r;

/// Register Memory in one agent's files: MCP server, hooks, then /remember. `with_mcp` is false when only the agent
/// sharing these hooks was selected.
#[cfg(feature = "memory")]
fn install_memory_agent(
    ctx: &MemoryInstall,
    agent: &MemoryAgent,
    label: &str,
    with_mcp: bool,
    add: &mut ReportRow,
) -> Result<()> {
    let dry_run = ctx.dry_run;
    let (mcp_file, mcp) = (&agent.mcp.0, agent.mcp.1.as_path());
    if with_mcp {
        let mcp_status = match mcp_file {
            McpFile::Json => Some(add_server(mcp, MEMORY_SERVER, ctx.entry, dry_run)),
            McpFile::AntigravityJson => Some(add_server(
                mcp,
                MEMORY_SERVER,
                &agy_mcp_entry(ctx.entry),
                dry_run,
            )),
            McpFile::Toml => Some(codex_server(mcp, MEMORY_SERVER, ctx.db, dry_run)),
            McpFile::DeepSeekPatch => None, // after the hooks file it points at
        };
        if let Some(status) = mcp_status {
            add(label, "mcp server", mcp, status)?;
        }
    }
    let (hook_file, hooks) = (&agent.hooks.0, agent.hooks.1.as_path());
    match hook_file {
        HookFile::Claude(m) | HookFile::Bridge(m) => add(
            label,
            "hooks",
            hooks,
            add_claude_memory_hooks(hooks, ctx.command, m, dry_run),
        )?,
        HookFile::Antigravity => add(
            label,
            "hooks",
            hooks,
            add_agy_hooks(hooks, ctx.command, dry_run),
        )?,
        HookFile::Shared => {}
    }
    if with_mcp && matches!(mcp_file, McpFile::DeepSeekPatch) {
        let block = dsh_block(hooks, ctx.exe, ctx.db, ctx.home)?;
        add(
            label,
            "hooks bridge + mcp server",
            mcp,
            upsert_dsh_block(mcp, DSH_MARKER, DSH_TAIL, &block, dry_run),
        )?;
    }
    if let Some((file, path)) = &agent.remember {
        let text = match file {
            RememberFile::Command => REMEMBER.to_string(),
            RememberFile::AntigravitySkill => format!(
                "---\nname: remember\ndescription: >-\n  Save important preferences, project decisions, fixes and session summaries\n  from this conversation into Footnote Memory using footnote_remember.\n---\n\n{REMEMBER}"
            ),
        };
        add(
            label,
            "/remember",
            path,
            append_once(path, "Footnote", &text, dry_run),
        )?;
    }
    Ok(())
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
    for path in [&exe, &db] {
        checked(path)?; // before any agent file is touched
    }
    checked(home)?;
    let mut warnings = Vec::new();
    let command = format!("{} hook", shell_word(&exe, &mut warnings)?);
    let entry = json!({"command": portable(&exe), "args": ["--db", portable(&db), "mcp"]});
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
    footnote_core::no_links(&settings)?;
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

    let ctx = MemoryInstall {
        home,
        exe: &exe,
        db: &db,
        entry: &entry,
        command: &command,
        dry_run,
    };
    let agents = memory_agents(home);
    let mut errors: Vec<Value> = Vec::new();
    for agent in &agents {
        let name = agent.name.as_str();
        let (run, default_label, with_mcp) = match hooks_sharer(&agents, agent) {
            Some(other) => (
                (agent.detected && wants(name)) || (other.detected && wants(&other.name)),
                match (agent.detected, other.detected) {
                    (true, true) => format!("{name} + {}", other.name),
                    (true, false) => name.to_string(),
                    _ => format!("{} (through Claude Code files)", other.name),
                },
                selected != Some(other.name.as_str()),
            ),
            None => (
                wants(name) && (agent.installable || selected == Some(name)),
                name.to_string(),
                true,
            ),
        };
        if run {
            let label = selected.unwrap_or(&default_label);
            if let Err(e) = install_memory_agent(&ctx, agent, label, with_mcp, &mut add) {
                errors.push(json!({"agent": label, "error": format!("{e:#}")}));
            }
        }
    }
    let mut out = json!({
        "dry_run": dry_run,
        "memory_db": portable(&db),
        "hook": command,
        "targets": report,
        "warnings": warnings,
        "note": if selected.is_some() { "restart the selected agent to load the hooks" } else {
            "restart each agent to load the hooks; Grok asks once to trust a folder before it runs hooks. The agent writes memories through MCP; hooks and embeddings run in Rust without Python."
        },
    });
    if !errors.is_empty() {
        out["errors"] = json!(errors);
    }
    Ok(out)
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
    let table = format!("mcp_servers.{name}");
    let sub = format!("mcp_servers.{name}.");
    let mut out = String::new();
    let (mut skipping, mut found) = (false, false);
    for line in text.split_inclusive('\n') {
        if let Some(h) = toml_table_header(line) {
            skipping = h == table || h.starts_with(&sub);
            found |= skipping;
        } else if line.trim_start().starts_with("[[") {
            skipping = false;
        }
        if !skipping {
            out.push_str(line);
        }
    }
    found.then(|| out.trim_end().to_string() + "\n")
}

fn without_legacy_rtk_rule(text: &str) -> Option<String> {
    static LEGACY_RTK_RULE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(
        || {
            regex::Regex::new(concat!(
                r"(?m)^(?:# RTK is mandatory for [^\r\n]+\. It is installed under\r?\n",
                r"# [^\r\n]+ and already present in Codex's\r?\n",
                r"# inherited PATH, but the elevated Windows sandbox cannot execute it directly\.\r?\n)?",
                r"prefix_rule\([ \t]*\r?\n",
                r#"[ \t]+pattern[ \t]*=[ \t]*\["rtk"\],[ \t]*\r?\n"#,
                r#"[ \t]+decision[ \t]*=[ \t]*"allow",[ \t]*\r?\n"#,
                r#"[ \t]+justification[ \t]*=[ \t]*"RTK is the required command wrapper for local development tasks",[ \t]*\r?\n"#,
                r"(?:[ \t]+[^\r\n]*\r?\n)*\)[ \t]*(?:\r?\n|\z)",
            ))
            .ok()
        },
    );
    let matched = LEGACY_RTK_RULE.as_ref()?.find(text)?;
    Some(format!(
        "{}{}",
        &text[..matched.start()],
        &text[matched.end()..]
    ))
}

#[cfg(feature = "memory")]
fn remove_memory_server(path: &Path, dry_run: bool) -> Result<&'static str> {
    if !path.exists() {
        return Ok("not present");
    }
    merge_json(path, dry_run, |root| {
        Ok(root
            .get_mut("mcpServers")
            .and_then(Value::as_object_mut)
            .is_some_and(|s| s.remove(MEMORY_SERVER).is_some()))
    })
}

#[cfg(feature = "memory")]
fn remove_memory_hooks(path: &Path, dry_run: bool) -> Result<&'static str> {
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
}

/// Remove what `install_memory_agent` wrote to one agent's files, in the same order.
#[cfg(feature = "memory")]
fn uninstall_memory_agent(
    agent: &MemoryAgent,
    label: &str,
    dry_run: bool,
    add: &mut ReportRow,
) -> Result<()> {
    let (mcp_file, mcp) = (&agent.mcp.0, agent.mcp.1.as_path());
    match mcp_file {
        McpFile::Json | McpFile::AntigravityJson => {
            add(label, "mcp server", mcp, remove_memory_server(mcp, dry_run))?
        }
        McpFile::Toml => {
            let status = edit_text(mcp, dry_run, |t| without_toml_table(t, MEMORY_SERVER));
            add(label, "mcp server", mcp, status)?;
        }
        McpFile::DeepSeekPatch => {}
    }
    let (hook_file, hooks) = (&agent.hooks.0, agent.hooks.1.as_path());
    match hook_file {
        HookFile::Claude(_) => add(label, "hooks", hooks, remove_memory_hooks(hooks, dry_run))?,
        // The bridge's hooks file is ours alone.
        HookFile::Bridge(_) => {
            let status = edit_text(hooks, dry_run, |_| Some(String::new()));
            add(label, "hooks", hooks, status)?;
        }
        HookFile::Antigravity => {
            let status = if !hooks.exists() {
                Ok("not present")
            } else {
                merge_json(hooks, dry_run, |root| {
                    let mut changed = root.remove(MEMORY_SERVER).is_some();
                    if changed && let Some(lean_cmd) = agy_lean_command(root) {
                        let full = agy_lean_desired(&lean_cmd, false);
                        if root.get(LEAN_SERVER) != Some(&full) {
                            root.insert(LEAN_SERVER.to_string(), full);
                            changed = true;
                        }
                    }
                    Ok(changed)
                })
            };
            add(label, "hooks", hooks, status)?;
        }
        HookFile::Shared => {}
    }
    if matches!(mcp_file, McpFile::DeepSeekPatch) {
        // The patch holds the one block install appended.
        let status = edit_text(mcp, dry_run, |text| {
            let (start, end) = find_dsh_block(text, DSH_MARKER, DSH_TAIL)?;
            Some(format!("{}{}", &text[..start], &text[end..]))
        });
        add(label, "hooks bridge + mcp server", mcp, status)?;
    }
    if let Some((file, path)) = &agent.remember {
        let status = match file {
            // The /remember command is one paragraph appended by install, starting with REMEMBER_PREFIX.
            RememberFile::Command => edit_text(path, dry_run, |text| {
                let kept: String = text
                    .split_inclusive('\n')
                    .filter(|l| !l.starts_with(REMEMBER_PREFIX))
                    .collect();
                (kept.len() != text.len()).then_some(kept)
            }),
            RememberFile::AntigravitySkill => match std::fs::read_to_string(path) {
                Ok(text) if text.contains(REMEMBER_PREFIX) => {
                    if !dry_run {
                        let _ = std::fs::remove_file(path);
                    }
                    Ok(if dry_run { "would remove" } else { "removed" })
                }
                Ok(_) => Ok("not found"),
                Err(_) => Ok("not present"),
            },
        };
        add(label, "/remember", path, status)?;
    }
    Ok(())
}

/// `footnote uninstall --memory`: remove what `install --memory` added to every agent. Memories and settings stay.
#[cfg(feature = "memory")]
pub fn uninstall_memory(dry_run: bool) -> Result<Value> {
    uninstall_memory_in(&home()?, dry_run)
}

#[cfg(feature = "memory")]
fn uninstall_memory_in(home: &Path, dry_run: bool) -> Result<Value> {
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

    let agents = memory_agents(home);
    // Antigravity's rows come after the retired Gemini CLI's, as they always have.
    let (antigravity, others): (Vec<&MemoryAgent>, Vec<&MemoryAgent>) = agents
        .iter()
        .partition(|agent| matches!(agent.hooks.0, HookFile::Antigravity));
    for agent in others {
        let label = match hooks_sharer(&agents, agent) {
            Some(other) if agent.detected || other.detected => {
                format!("{} + {}", agent.name, other.name)
            }
            Some(_) => continue,
            None => agent.name.clone(),
        };
        uninstall_memory_agent(agent, &label, dry_run, &mut add)?;
    }
    // Uninstall compatibility for one release after retiring Gemini CLI (#563).
    let gemini = home.join(".gemini/settings.json");
    add(
        "gemini-cli",
        "mcp server",
        &gemini,
        remove_memory_server(&gemini, dry_run),
    )?;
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
    add(
        "gemini-cli",
        "hooks",
        &gemini,
        remove_memory_hooks(&gemini, dry_run),
    )?;
    for agent in antigravity {
        uninstall_memory_agent(agent, &agent.name, dry_run, &mut add)?;
    }
    Ok(json!({
        "dry_run": dry_run,
        "targets": report,
        "kept": "your memories (memory.db) and settings (memory.json) in the Footnote state folder",
        "note": "restart each agent to unload the hooks; `footnote install --memory` puts everything back",
    }))
}

#[cfg(feature = "memory")]
fn mtime_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

#[cfg(feature = "memory")]
fn cached_config_check(path: &Path, kind: u8, check: impl FnOnce(&str) -> bool) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    type ConfigCheckCache = HashMap<(PathBuf, u8), (u64, u128, bool)>;
    static CACHE: OnceLock<Mutex<ConfigCheckCache>> = OnceLock::new();

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let len = meta.len();
    let mtime_ns = mtime_nanos(&meta);
    let key = (path.to_path_buf(), kind);
    if mtime_ns != 0
        && let Ok(guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
        && let Some(&(c_len, c_mtime, cached)) = guard.get(&key)
        && c_len == len
        && c_mtime == mtime_ns
    {
        return cached;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let result = check(&text);
    if mtime_ns != 0
        && let Ok(mut guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
    {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(key, (len, mtime_ns, result));
    }
    result
}

/// #573: Codex runs a hook only once the user has trusted it, and skips an untrusted one without a word. Footnote's hook
/// leaves `<state>/memory-hook/<session>.json` in every session it runs in, and a Codex session file is named
/// `rollout-<time>-<session>.jsonl`, so the newest Codex session of the last two weeks without that file means the hooks
/// did not run. A session younger than a minute is skipped: its hook may still be starting.
#[cfg(feature = "memory")]
fn codex_hooks_untrusted(sessions: &Path, state: &Path) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    type CodexDayCache = HashMap<PathBuf, (u128, Option<PathBuf>)>;
    static DAY_CACHE: OnceLock<Mutex<CodexDayCache>> = OnceLock::new();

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
    let day_mtime_ns = std::fs::metadata(&day)
        .map(|m| mtime_nanos(&m))
        .unwrap_or(0);
    let cached_path = if day_mtime_ns != 0
        && let Ok(guard) = DAY_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
        && let Some((c_mtime, path)) = guard.get(&day)
        && *c_mtime == day_mtime_ns
    {
        Some(path.clone())
    } else {
        None
    };
    let newest_path = match cached_path {
        Some(p) => p,
        None => {
            let p = std::fs::read_dir(&day)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let modified = e.metadata().ok()?.modified().ok()?;
                    Some((e.path(), modified))
                })
                .filter(|(p, _)| p.extension().is_some_and(|x| x == "jsonl"))
                .max_by_key(|(_, modified)| *modified)
                .map(|(p, _)| p);
            if day_mtime_ns != 0
                && let Ok(mut guard) = DAY_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
            {
                if guard.len() > 64 {
                    guard.clear();
                }
                guard.insert(day, (day_mtime_ns, p.clone()));
            }
            p
        }
    };
    let Some(path) = newest_path else {
        return false;
    };
    let Some(age) = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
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
    let has_server = |p: &Path| {
        cached_config_check(p, 0, |text| {
            text.contains(MEMORY_SERVER)
                && serde_json::from_str::<Value>(text)
                    .ok()
                    .is_some_and(|v| v["mcpServers"].get(MEMORY_SERVER).is_some())
        })
    };
    let has_hooks = |p: &Path| {
        cached_config_check(p, 1, |text| {
            (text.contains(" hook") || text.contains("memory_hook.py"))
                && serde_json::from_str::<Value>(text).ok().is_some_and(|v| {
                    v["hooks"].as_object().is_some_and(|events| {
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
                })
        })
    };
    let has_agy_hooks = |p: &Path| {
        cached_config_check(p, 2, |text| {
            text.contains(MEMORY_SERVER)
                && serde_json::from_str::<Value>(text).ok().is_some_and(|v| {
                    v.get(MEMORY_SERVER).is_some_and(|spec| {
                        spec.get("enabled").and_then(Value::as_bool) != Some(false)
                            && ["SessionStart", "PreInvocation", "Stop"].iter().any(|ev| {
                                spec[ev].as_array().is_some_and(|list| {
                                    list.iter()
                                        .any(|h| h["command"].as_str().is_some_and(is_memory_hook))
                                })
                            })
                    })
                })
        })
    };
    let agents = memory_agents(home);
    let mut rows: Vec<&MemoryAgent> = agents.iter().filter(|agent| agent.detected).collect();
    // `footnote status` has always listed Codex before Grok, the reverse of install's order.
    let position = |rows: &[&MemoryAgent], name: &str| rows.iter().position(|a| a.name == name);
    if let (Some(grok), Some(codex)) = (position(&rows, "grok"), position(&rows, "codex")) {
        rows.swap(grok, codex);
    }
    let mut out = Vec::new();
    for agent in rows {
        let (mcp_file, mcp) = (&agent.mcp.0, agent.mcp.1.as_path());
        let mcp_server = match mcp_file {
            McpFile::Json | McpFile::AntigravityJson => has_server(mcp),
            McpFile::Toml => cached_config_check(mcp, 3, |t| {
                t.contains(&format!("[mcp_servers.{MEMORY_SERVER}]"))
            }),
            McpFile::DeepSeekPatch => {
                cached_config_check(mcp, 4, |t| t.contains(&format!("id: {MEMORY_SERVER}-mcp")))
            }
        };
        let (hook_file, hooks_path) = (&agent.hooks.0, agent.hooks.1.as_path());
        let hooks = match hook_file {
            HookFile::Antigravity => has_agy_hooks(hooks_path),
            _ => has_hooks(hooks_path),
        };
        let mut row = json!({"agent": agent.name, "mcp_server": mcp_server, "hooks": hooks});
        if let Some(sessions) = &agent.trust_sessions {
            // With Memory off the hook writes nothing, so its absence would prove nothing.
            let untrusted = hooks
                && state.is_some_and(|s| {
                    footnote_core::config::product_settings(s, "memory")
                        .is_ok_and(|m| m["enabled"].as_bool() != Some(false))
                        && codex_hooks_untrusted(sessions, s)
                });
            row["hooks_untrusted"] = json!(untrusted);
        }
        out.push(row);
    }
    Ok(json!(out))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    #[cfg(feature = "memory")]
    use std::time::{Duration, SystemTime};

    #[cfg(feature = "memory")]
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

    /// #553: install, status and uninstall walk every agent in a fixed order with fixed labels and paths.
    #[cfg(feature = "memory")]
    #[test]
    fn memory_reports_list_every_agent_in_order() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let state = t.path().join("state");
        for dir in [
            ".claude",
            ".claude-2/projects",
            ".codex",
            ".grok",
            ".dsh/profiles/desktop",
            ".gemini/config",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::write(home.join(".claude-2/.claude.json"), "{}").unwrap();
        std::fs::write(
            home.join(".dsh/profiles/desktop/cordis.patch.yml"),
            "- id: other\n",
        )
        .unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let prefix = format!("{}/", super::portable(&home));
        let rows = |out: &serde_json::Value| -> Vec<String> {
            out["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    let path = r["path"].as_str().unwrap();
                    let path = path.strip_prefix(&prefix).unwrap_or("<state>");
                    format!("{}|{}|{path}|{}", r["agent"], r["what"], r["status"])
                })
                .collect()
        };
        let installed = rows(&super::memory_in(&home, &state, false, None).unwrap());
        let status = super::memory_registrations_in(&home, Some(&state)).unwrap();
        let uninstalled = rows(&super::uninstall_memory_in(&home, false).unwrap());
        let actual = format!(
            "{}\n--\n{status}\n--\n{}",
            installed.join("\n"),
            uninstalled.join("\n")
        );
        // Captured from main before #553. Claude-format hooks read "not present" on uninstall because a test binary is
        // `footnote-<hash>`, which `is_memory_hook` does not count as ours.
        let expected = r#""all"|"settings"|<state>|"registered"
"claude-code + grok"|"mcp server"|.claude.json|"registered"
"claude-code + grok"|"hooks"|.claude/settings.json|"registered"
"claude-code + grok"|"/remember"|.claude/commands/remember.md|"registered"
"claude-code (.claude-2)"|"mcp server"|.claude-2/.claude.json|"registered"
"claude-code (.claude-2)"|"hooks"|.claude-2/settings.json|"registered"
"claude-code (.claude-2)"|"/remember"|.claude-2/commands/remember.md|"registered"
"grok"|"mcp server"|.grok/config.toml|"registered"
"codex"|"mcp server"|.codex/config.toml|"registered"
"codex"|"hooks"|.codex/hooks.json|"registered"
"codex"|"/remember"|.codex/prompts/remember.md|"registered"
"deepseek-harness"|"hooks"|.dsh/footnote-memory-hooks.json|"registered"
"deepseek-harness"|"hooks bridge + mcp server"|.dsh/profiles/desktop/cordis.patch.yml|"registered"
"antigravity"|"mcp server"|.gemini/config/mcp_config.json|"registered"
"antigravity"|"hooks"|.gemini/config/hooks.json|"registered"
"antigravity"|"/remember"|.gemini/config/skills/remember/SKILL.md|"registered"
--
[{"agent":"claude-code","hooks":false,"mcp_server":true},{"agent":"claude-code (.claude-2)","hooks":false,"mcp_server":true},{"agent":"codex","hooks":false,"hooks_untrusted":false,"mcp_server":true},{"agent":"grok","hooks":false,"mcp_server":true},{"agent":"deepseek-harness","hooks":false,"mcp_server":true},{"agent":"antigravity","hooks":false,"mcp_server":true}]
--
"claude-code + grok"|"mcp server"|.claude.json|"removed"
"claude-code + grok"|"hooks"|.claude/settings.json|"not present"
"claude-code + grok"|"/remember"|.claude/commands/remember.md|"removed"
"claude-code (.claude-2)"|"mcp server"|.claude-2/.claude.json|"removed"
"claude-code (.claude-2)"|"hooks"|.claude-2/settings.json|"not present"
"claude-code (.claude-2)"|"/remember"|.claude-2/commands/remember.md|"removed"
"grok"|"mcp server"|.grok/config.toml|"removed"
"codex"|"mcp server"|.codex/config.toml|"removed"
"codex"|"hooks"|.codex/hooks.json|"not present"
"codex"|"/remember"|.codex/prompts/remember.md|"removed"
"deepseek-harness"|"hooks"|.dsh/footnote-memory-hooks.json|"removed"
"deepseek-harness"|"hooks bridge + mcp server"|.dsh/profiles/desktop/cordis.patch.yml|"removed"
"gemini-cli"|"mcp server"|.gemini/settings.json|"not present"
"gemini-cli"|"corpus mcp server"|.gemini/settings.json|"not present"
"gemini-cli"|"hooks"|.gemini/settings.json|"not present"
"antigravity"|"mcp server"|.gemini/config/mcp_config.json|"removed"
"antigravity"|"hooks"|.gemini/config/hooks.json|"removed"
"antigravity"|"/remember"|.gemini/config/skills/remember/SKILL.md|"removed""#;
        assert_eq!(actual, expected);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn grok_only_memory_install_does_not_create_claude_json() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let state = t.path().join("state");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".grok")).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let out = super::memory_in(&home, &state, false, Some("grok")).unwrap();
        assert!(
            !home.join(".claude.json").exists(),
            "selecting grok alone must not write .claude.json"
        );
        let targets = out["targets"].as_array().unwrap();
        assert!(!targets.is_empty());
        assert!(targets.iter().all(|row| row["agent"] == "grok"), "{out}");
        assert!(
            targets
                .iter()
                .all(|row| !row["path"].as_str().unwrap().ends_with(".claude.json")),
            "{out}"
        );
        assert!(
            targets.iter().any(|row| row["what"] == "mcp server"
                && row["path"].as_str().unwrap().ends_with(".grok/config.toml")),
            "{out}"
        );
    }

    #[cfg(feature = "memory")]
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
        let pre_m = spec["PreToolUse"][0]["matcher"].as_str().unwrap();
        let post_m = spec["PostToolUse"][0]["matcher"].as_str().unwrap();
        for req in [
            "edit_file",
            "write_file",
            "write_to_file",
            "sed_file",
            "multi_edit",
            "replace_file_content",
            "multi_replace_file_content",
            "run_command",
        ] {
            assert!(
                pre_m.split('|').any(|t| t == req),
                "PreToolUse matcher missing {req}: {pre_m}"
            );
            assert!(
                post_m.split('|').any(|t| t == req),
                "PostToolUse matcher missing {req}: {post_m}"
            );
        }
        assert!(!pre_m.contains(".*edit.*"), "{pre_m}");
        assert!(!post_m.contains(".*edit.*"), "{post_m}");
    }

    #[cfg(feature = "memory")]
    #[test]
    fn memory_and_agy_hook_matchers_cover_canonical_edit_tools() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let state = t.path().join("state");
        let store = t.path().join("personal-vault");
        for dir in [".claude", ".dsh/profiles/desktop", ".gemini/config"] {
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
        footnote_core::config::set_value(
            &state,
            "memory",
            "db",
            serde_json::json!(super::portable(&store_db)),
        )
        .unwrap();

        super::memory_in(&home, &state, false, None).unwrap();

        let expected = [
            "edit_file",
            "write_file",
            "write_to_file",
            "sed_file",
            "multi_edit",
            "replace_file_content",
            "multi_replace_file_content",
        ];
        for path in [
            home.join(".claude/settings.json"),
            home.join(".dsh/footnote-memory-hooks.json"),
        ] {
            let parsed: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for event in ["PreToolUse", "PostToolUse"] {
                let matchers: Vec<&str> = parsed["hooks"][event]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|e| e["matcher"].as_str())
                    .collect();
                let joined = matchers.join("|");
                for req in expected {
                    assert!(
                        joined.split('|').any(|t| t == req),
                        "{} {event} matcher missing {req}: {joined}",
                        path.display()
                    );
                }
                assert!(
                    !joined.contains(".*edit.*"),
                    "{} {event} matcher contains .*edit.* wildcard: {joined}",
                    path.display()
                );
            }
        }
    }

    /// #200: install --memory resolves the configured encrypted personal store from memory.json,
    /// avoids creating a plaintext state/memory.db, and updates existing MCP entries when switching stores.
    #[cfg(feature = "memory")]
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

    fn create_file_symlink(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
            true
        }
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => true,
            // Standard non-elevated Windows accounts without Developer Mode cannot create file symlinks (1314).
            Err(e) if e.raw_os_error() == Some(1314) => {
                eprintln!("skipping OS symlink creation: {e}");
                false
            }
            Err(e) => panic!("symlink_file failed unexpectedly: {e}"),
        }
    }

    #[test]
    fn merge_json_preserves_symlink_and_updates_real_target() {
        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        let links = dir.path().join("links");
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::create_dir_all(&links).unwrap();
        let real = dotfiles.join("settings.json");
        let link = links.join("settings.json");
        std::fs::write(&real, "{\"existing\": true}\n").unwrap();

        if create_file_symlink(&real, &link) {
            let status = super::merge_json(&link, false, |root| {
                root.insert("added".to_string(), serde_json::json!(42));
                Ok(true)
            })
            .unwrap();
            assert_eq!(status, "registered");
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink was replaced with a regular file"
            );
            assert_eq!(
                std::fs::canonicalize(&link).unwrap(),
                std::fs::canonicalize(&real).unwrap()
            );
            let updated: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
            assert_eq!(updated["existing"], true);
            assert_eq!(updated["added"], 42);

            // Dangling relative symlink creates target in its own parent dir and stays a symlink.
            let dangling = links.join("dangling.json");
            let rel_target = Path::new("..").join("dotfiles").join("future.json");
            if create_file_symlink(&rel_target, &dangling) {
                super::merge_json(&dangling, false, |root| {
                    root.insert("created".to_string(), serde_json::json!(true));
                    Ok(true)
                })
                .unwrap();
                assert!(
                    std::fs::symlink_metadata(&dangling)
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
                let created: serde_json::Value = serde_json::from_str(
                    &std::fs::read_to_string(dotfiles.join("future.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(created["created"], true);
            }

            // Symlink loop returns an explicit error instead of looping forever.
            let loop_a = dir.path().join("loop-a");
            let loop_b = dir.path().join("loop-b");
            if create_file_symlink(&loop_b, &loop_a) && create_file_symlink(&loop_a, &loop_b) {
                let err = super::resolve_write_target(&loop_a).unwrap_err();
                assert!(err.to_string().contains("symlink loop"), "{err:#}");
            }

            // More than 32 chained hops returns an explicit depth error.
            let chain_dir = dir.path().join("chain");
            std::fs::create_dir_all(&chain_dir).unwrap();
            let mut prev = chain_dir.join("h35.json");
            for i in (0..=34).rev() {
                let cur = chain_dir.join(format!("h{i}.json"));
                let _ = create_file_symlink(&prev, &cur);
                prev = cur;
            }
            let err = super::resolve_write_target(&prev).unwrap_err();
            assert!(
                err.to_string().contains("too many symlink levels"),
                "{err:#}"
            );

            for folder in [&dotfiles, &links] {
                let leftovers: Vec<_> = std::fs::read_dir(folder)
                    .unwrap()
                    .filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.contains("footnote-tmp"))
                    .collect();
                assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
            }
        } else {
            assert_eq!(super::resolve_write_target(&real).unwrap(), real);
        }
    }

    #[test]
    fn backup_never_clobbers_existing_backup_or_follows_backup_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("settings.json");
        let bak = dir.path().join("settings.json.footnote-backup");
        std::fs::write(&cfg, "{\"live\": true}\n").unwrap();
        std::fs::write(&bak, "{\"preserved\": true}\n").unwrap();
        super::backup(&cfg).unwrap();
        assert_eq!(
            std::fs::read_to_string(&bak).unwrap(),
            "{\"preserved\": true}\n"
        );

        let sym_cfg = dir.path().join("other.json");
        let sym_bak = dir.path().join("other.json.footnote-backup");
        let canary = dir.path().join("canary.txt");
        std::fs::write(&sym_cfg, "{\"live\": true}\n").unwrap();
        std::fs::write(&canary, "UNTOUCHED").unwrap();
        if create_file_symlink(&canary, &sym_bak) {
            super::backup(&sym_cfg).unwrap();
            assert_eq!(std::fs::read_to_string(&canary).unwrap(), "UNTOUCHED");
        }
    }

    #[cfg(windows)]
    #[test]
    fn merge_json_secures_private_claude_json_acl_on_create_and_update() {
        let dir = tempfile::tempdir().unwrap();
        let loose = dir.path().join("loose-home");
        std::fs::create_dir_all(&loose).unwrap();
        let grant = std::process::Command::new("icacls")
            .arg(&loose)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");

        let claude = loose.join(".claude.json");
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        let assert_private_acl = |p: &Path| {
            let o = std::process::Command::new("icacls")
                .arg(p)
                .output()
                .unwrap();
            let a = String::from_utf8_lossy(&o.stdout).to_lowercase();
            assert!(
                !a.contains("(i)"),
                "inherited ACE survived on {}: {a}",
                p.display()
            );
            assert!(
                !a.contains("everyone"),
                "Everyone survived on {}: {a}",
                p.display()
            );
            assert!(
                a.contains(&format!("\\{user}:")),
                "user missing on {}: {a}",
                p.display()
            );
            assert!(
                a.contains("system:"),
                "SYSTEM missing on {}: {a}",
                p.display()
            );
        };

        // 1) Initial creation of `.claude.json` strips inherited ACEs from `loose-home`.
        super::merge_json(&claude, false, |root| {
            root.insert("first".to_string(), serde_json::json!(1));
            Ok(true)
        })
        .unwrap();
        assert_private_acl(&claude);

        // 2) Subsequent update preserves restricted ACL on `.claude.json` AND restricts `.footnote-backup`.
        super::merge_json(&claude, false, |root| {
            root.insert("second".to_string(), serde_json::json!(2));
            Ok(true)
        })
        .unwrap();
        let bak = loose.join(".claude.json.footnote-backup");
        assert!(bak.is_file());
        assert_private_acl(&claude);
        assert_private_acl(&bak);
    }

    #[cfg(unix)]
    #[test]
    fn merge_json_preserves_file_mode_and_creates_private_claude_json_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();

        // 1) Existing 0600 file preserves 0600 after merge (and backup stays 0600).
        let private = dir.path().join("private.json");
        std::fs::write(&private, "{}\n").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
        super::merge_json(&private, false, |root| {
            root.insert("ok".to_string(), serde_json::json!(1));
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let bak = dir.path().join("private.json.footnote-backup");
        assert_eq!(
            std::fs::metadata(&bak).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 2) Existing 0644 file stays 0644 after merge.
        let public_cfg = dir.path().join("settings.json");
        std::fs::write(&public_cfg, "{}\n").unwrap();
        std::fs::set_permissions(&public_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::merge_json(&public_cfg, false, |root| {
            root.insert("ok".to_string(), serde_json::json!(2));
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            std::fs::metadata(&public_cfg).unwrap().permissions().mode() & 0o777,
            0o644
        );

        // 3) Missing known-private `.claude.json` is created with mode 0600.
        let claude = dir.path().join(".claude.json");
        super::merge_json(&claude, false, |root| {
            root.insert("ok".to_string(), serde_json::json!(3));
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            std::fs::metadata(&claude).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 4) Symlink to a 0600 real file stays a symlink and keeps 0600 on the target.
        let real_priv = dir.path().join("dotfiles-priv.json");
        let sym_priv = dir.path().join("sym-priv.json");
        std::fs::write(&real_priv, "{}\n").unwrap();
        std::fs::set_permissions(&real_priv, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real_priv, &sym_priv).unwrap();
        super::merge_json(&sym_priv, false, |root| {
            root.insert("sym".to_string(), serde_json::json!(true));
            Ok(true)
        })
        .unwrap();
        assert!(
            std::fs::symlink_metadata(&sym_priv)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::metadata(&real_priv).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(windows)]
    #[test]
    fn merge_json_retries_windows_sharing_violation_on_rename() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("settings.json");
        std::fs::write(&dest, "{\"before\": true}\n").unwrap();

        // Hold dest open without FILE_SHARE_DELETE for 200 ms so rename triggers sharing violation and retries.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&dest)
            .unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(held);
        });
        held_rx.recv().unwrap();

        let status = super::merge_json(&dest, false, |root| {
            root.insert("retried".to_string(), serde_json::json!(true));
            Ok(true)
        })
        .unwrap();
        holder.join().unwrap();

        assert_eq!(status, "registered");
        let updated: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(updated["before"], true);
        assert_eq!(updated["retried"], true);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("footnote-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }
}

/// Paths with every character that breaks out of a TOML/YAML string, a shell word or a command line (#201).
#[cfg(test)]
mod escaping_tests {
    use anyhow::Result;
    use std::path::Path;

    const HOSTILE: &[&str] = &[
        "/h/a\"b/db",
        "/h/a$HOME/db",
        "/h/a$(touch pwned)/db",
        "/h/a`id`/db",
        "/h/a;rm -rf x/db",
        "/h/a&b|c/db",
        "/h/it's here/db",
        "/h/a b\"c d/db",
        "/h/a'; echo pwned; echo '/db",
        "/h/a(b)<c>*?[d]{e}!#~f/db",
        "/h/tab\there/db",
        "/h/del\u{7f}c1\u{85}ls\u{2028}ps\u{2029}/db",
        "/h/caf\u{e9} \u{1f980}/db",
    ];

    /// Paths nothing may carry: a line break or NUL ends the line a config or profile is read by.
    const REFUSED: &[&str] = &[
        "/h/a\nb/db",
        "/h/a\rb/db",
        "/h/a\0b/db",
        "/h/a\n[mcp_servers.x]/db",
    ];

    /// Decode one TOML basic string / YAML double-quoted scalar at the start of `text`; returns it and the rest.
    /// Written from the two specs' escape tables, independent of the encoder (no TOML or YAML crate is in the tree).
    fn decode(text: &str) -> (String, &str) {
        let mut chars = text.char_indices();
        assert_eq!(
            chars.next().map(|(_, c)| c),
            Some('"'),
            "not quoted: {text}"
        );
        let mut out = String::new();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return (out, &text[i + 1..]),
                '\n' | '\r' | '\0' => {
                    panic!("raw line break or NUL inside a quoted string: {text:?}")
                }
                c if c.is_control() && c != '\t' => panic!("raw control char {c:?} in: {text:?}"),
                '\\' => {
                    let (_, e) = chars.next().expect("dangling backslash");
                    match e {
                        'b' => out.push('\u{8}'),
                        't' => out.push('\t'),
                        'n' => out.push('\n'),
                        'f' => out.push('\u{c}'),
                        'r' => out.push('\r'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'u' | 'U' => {
                            let len = if e == 'u' { 4 } else { 8 };
                            let hex: String = chars.by_ref().take(len).map(|(_, c)| c).collect();
                            out.push(
                                char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap(),
                            );
                        }
                        other => panic!("escape \\{other} is not in the TOML/YAML tables"),
                    }
                }
                c => out.push(c),
            }
        }
        panic!("unterminated string: {text}");
    }

    /// Split one POSIX shell word the way sh does, or None when it is more than one word or expands anything.
    /// With `path_var`, `$PATH` inside double quotes is allowed and becomes `<PATH>`.
    fn sh_word(word: &str, path_var: bool) -> Option<String> {
        let mut out = String::new();
        let mut it = word.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '\'' => loop {
                    match it.next()? {
                        '\'' => break,
                        c => out.push(c),
                    }
                },
                '"' => loop {
                    match it.next()? {
                        '"' => break,
                        '\\' => match it.next()? {
                            c @ ('"' | '$' | '`' | '\\') => out.push(c),
                            c => {
                                out.push('\\');
                                out.push(c);
                            }
                        },
                        '`' => return None,
                        '$' => {
                            let rest: String = it.clone().take(4).collect();
                            if path_var && rest == "PATH" {
                                it.nth(3);
                                out.push_str("<PATH>");
                            } else {
                                return None;
                            }
                        }
                        c => out.push(c),
                    }
                },
                '\\' => match it.next()? {
                    '\n' => return None, // a line continuation, not a character
                    c => out.push(c),
                },
                c if c.is_alphanumeric() || "/._-:+@,=%".contains(c) || c == '~' => out.push(c),
                _ => return None, // space, ; & | < > ( ) $ ` newline, glob and history characters
            }
        }
        Some(out)
    }

    #[test]
    fn quoted_round_trips_every_hostile_value() {
        for s in HOSTILE
            .iter()
            .copied()
            .chain(["back\\slash", "a\u{8}b\u{c}c", "\u{fffe}x"])
        {
            let q = super::quoted(s);
            let (back, rest) = decode(&q);
            assert_eq!((back.as_str(), rest), (s, ""), "{q}");
        }
    }

    #[test]
    fn checked_refuses_line_breaks_and_nul_with_a_readable_error() {
        for p in REFUSED {
            let err = super::checked(Path::new(p)).unwrap_err().to_string();
            assert!(!err.contains(['\n', '\r', '\0']), "{err:?}");
            assert!(err.contains("cannot be stored safely"), "{err}");
        }
        assert_eq!(
            super::checked(Path::new("/h/ok dir/db")).unwrap(),
            "/h/ok dir/db"
        );
    }

    #[test]
    fn codex_toml_round_trips_hostile_exe_and_db_paths() {
        for p in HOSTILE {
            for (exe, db) in [(*p, "/h/db"), ("/h/footnote", *p)] {
                let block = super::codex_block("footnote", Path::new(exe), Path::new(db)).unwrap();
                let lines: Vec<&str> = block.lines().collect();
                assert_eq!(lines.len(), 4, "an extra line broke out: {block:?}");
                assert_eq!(lines[1], "[mcp_servers.footnote]");
                let (command, rest) = decode(lines[2].strip_prefix("command = ").unwrap());
                assert_eq!((command.as_str(), rest), (exe, ""), "{block}");
                let args = lines[3].strip_prefix("args = [\"--db\", ").unwrap();
                let (got_db, rest) = decode(args);
                assert_eq!((got_db.as_str(), rest), (db, ", \"mcp\"]"), "{block}");
            }
        }
    }

    #[test]
    fn codex_server_refuses_line_breaks_and_writes_nothing() {
        let t = tempfile::tempdir().unwrap();
        for p in REFUSED {
            let config = t.path().join("config.toml");
            let err = super::codex_server(&config, "footnote", Path::new(p), false).unwrap_err();
            assert!(err.to_string().contains("cannot be stored safely"), "{err}");
            assert!(!config.exists(), "{p:?} reached the config");
        }
    }

    #[test]
    fn codex_server_writes_a_table_that_reads_back_the_db() {
        let t = tempfile::tempdir().unwrap();
        let config = t.path().join("config.toml");
        let db = Path::new("/h/a\"b$c`d;e/db");
        assert_eq!(
            super::codex_server(&config, "footnote", db, false).unwrap(),
            "registered"
        );
        let text = std::fs::read_to_string(&config).unwrap();
        let args = text
            .lines()
            .find_map(|l| l.strip_prefix("args = [\"--db\", "))
            .unwrap();
        assert_eq!(decode(args).0, "/h/a\"b$c`d;e/db");
        assert_eq!(
            super::codex_server(&config, "footnote", db, false).unwrap(),
            "already registered"
        );
    }

    /// The three text writers on a file that already holds user content, each with a way to trigger it.
    type TextWriter = (
        &'static str,
        &'static str,
        Box<dyn Fn(&Path) -> Result<&'static str>>,
    );

    fn text_writers() -> Vec<TextWriter> {
        #[cfg_attr(not(feature = "memory"), allow(unused_mut))]
        let mut v: Vec<TextWriter> = vec![
            (
                "codex_server",
                "[mcp_servers.footnote]
command = \"old\"
",
                Box::new(|p| super::codex_server(p, "footnote", Path::new("/h/db"), false)),
            ),
            (
                "append_once",
                "user = 1
",
                Box::new(|p| {
                    super::append_once(
                        p,
                        "# marker",
                        "# marker
x = 1
",
                        false,
                    )
                }),
            ),
        ];
        #[cfg(feature = "memory")]
        v.push((
            "upsert_dsh_block",
            "a
# start
old
# end
b
",
            Box::new(|p| {
                super::upsert_dsh_block(
                    p,
                    "# start",
                    "# end
",
                    "# start
new
# end
",
                    false,
                )
            }),
        ));
        v
    }

    fn temp_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("footnote-tmp"))
            .collect()
    }

    #[test]
    fn text_writers_replace_through_a_temp_file() {
        for (name, initial, run) in text_writers() {
            let t = tempfile::tempdir().unwrap();
            let config = t.path().join("config.toml");
            std::fs::write(&config, initial).unwrap();
            let seen = std::rc::Rc::new(std::cell::Cell::new(false));
            let seen_in = seen.clone();
            let dir = t.path().to_path_buf();
            let expected = initial.to_string();
            super::REPLACE_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |stage, target| {
                    if stage == "temp-written" {
                        // The new text sits in a temp file; the real file is still whole.
                        assert_eq!(std::fs::read_to_string(target).unwrap(), expected);
                        assert_eq!(temp_leftovers(&dir).len(), 1);
                        seen_in.set(true);
                    }
                    Ok(())
                }));
            });
            assert_eq!(run(&config).unwrap(), "registered", "{name}");
            super::REPLACE_HOOK.with(|h| *h.borrow_mut() = None);
            assert!(seen.get(), "{name} did not write through a temp file");
            assert_ne!(std::fs::read_to_string(&config).unwrap(), initial, "{name}");
            assert!(temp_leftovers(t.path()).is_empty(), "{name}");
        }
    }

    #[test]
    fn text_writers_stop_when_the_file_changes_after_it_was_read() {
        for (name, initial, run) in text_writers() {
            let t = tempfile::tempdir().unwrap();
            let config = t.path().join("config.toml");
            std::fs::write(&config, initial).unwrap();
            let other = format!(
                "{initial}[projects.\"/x\"]
trust = true
"
            );
            let other_in = other.clone();
            super::REPLACE_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |stage, target| {
                    if stage == "before-check" {
                        std::fs::write(target, &other_in).unwrap();
                    }
                    Ok(())
                }));
            });
            let err = run(&config).unwrap_err();
            super::REPLACE_HOOK.with(|h| *h.borrow_mut() = None);
            assert!(
                err.to_string()
                    .contains("changed while it was being updated"),
                "{name}: {err}"
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), other, "{name}");
            assert!(temp_leftovers(t.path()).is_empty(), "{name}");
        }
    }

    #[test]
    fn text_writers_keep_the_original_when_the_write_fails() {
        for (name, initial, run) in text_writers() {
            let t = tempfile::tempdir().unwrap();
            let config = t.path().join("config.toml");
            std::fs::write(&config, initial).unwrap();
            super::REPLACE_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|stage, _| {
                    if stage == "temp-written" {
                        anyhow::bail!("disk full");
                    }
                    Ok(())
                }));
            });
            let err = run(&config).unwrap_err();
            super::REPLACE_HOOK.with(|h| *h.borrow_mut() = None);
            assert!(err.to_string().contains("disk full"), "{name}: {err}");
            assert_eq!(std::fs::read_to_string(&config).unwrap(), initial, "{name}");
            assert!(temp_leftovers(t.path()).is_empty(), "{name}");
        }
    }

    #[cfg(feature = "memory")]
    #[test]
    fn deepseek_yaml_round_trips_hostile_paths() {
        for p in HOSTILE {
            let (hooks, exe, db, home) = (
                Path::new(p),
                Path::new("/h/footnote"),
                Path::new(p),
                Path::new(p),
            );
            let block = super::dsh_block(hooks, exe, db, home).unwrap();
            let value = |key: &str| {
                let line = block
                    .lines()
                    .find(|l| l.trim_start().starts_with(key))
                    .unwrap();
                decode(line.trim_start().strip_prefix(key).unwrap()).0
            };
            assert_eq!(value("configPath: "), *p, "{block}");
            assert_eq!(value("command: "), "/h/footnote", "{block}");
            assert_eq!(value("cwd: "), *p, "{block}");
            let args = block.lines().find(|l| l.contains("args: [")).unwrap();
            let (got, rest) = decode(args.split("args: [\"--db\", ").nth(1).unwrap());
            assert_eq!((got.as_str(), rest), (*p, ", \"mcp\"]"), "{block}");
            assert_eq!(
                block.lines().count(),
                19,
                "an extra line broke out: {block:?}"
            );
        }
        for p in REFUSED {
            let err = super::dsh_block(
                Path::new(p),
                Path::new("/h/f"),
                Path::new("/h/db"),
                Path::new("/h"),
            );
            assert!(err.is_err(), "{p:?}");
            let err = super::dsh_block(
                Path::new("/h/h"),
                Path::new("/h/f"),
                Path::new("/h/db"),
                Path::new(p),
            );
            assert!(err.is_err(), "{p:?}");
        }
    }

    #[test]
    fn shell_word_never_lets_a_path_expand_or_split() {
        for p in HOSTILE {
            let mut warnings = Vec::new();
            let word = super::shell_word(Path::new(p), &mut warnings).unwrap();
            assert_eq!(sh_word(&word, false).as_deref(), Some(*p), "{word}");
        }
        for p in REFUSED {
            assert!(
                super::shell_word(Path::new(p), &mut Vec::new()).is_err(),
                "{p:?}"
            );
        }
    }

    /// Paths whose word cannot read the same in bash and PowerShell: a quote character (`'`, or a curly one PowerShell also
    /// ends a single-quoted string at) together with a character that expands inside double quotes (#322).
    const SHELL_CONFLICTS: &[&str] = &[
        "/h/it's $HOME/db",
        "C:/Users/O'Brien/$Recycle/footnote.exe",
        "/h/a`b'c/db",
        "/h/Jo\u{2019}s $x/db",
        "/h/a'b!c/db",
        "C:/Users/a'b\u{201c}c/footnote.exe", // `\u{201c}` is a PowerShell double quote, `'` a single quote
    ];

    /// Paths with a quote and no expansion: one word that bash and PowerShell both read as the path.
    const SHELL_QUOTES: &[&str] = &[
        "C:/Users/O'Brien/AppData/footnote.exe",
        "C:/Users/O'Brien (work)/footnote.exe",
        "C:/Users/Jo\u{2019}s/footnote.exe",
        "C:/Users/\u{2018}x\u{201a}y\u{201b}z/footnote.exe",
        "C:/Users/a\u{201c}b\u{201d}c\u{201e}d/footnote.exe", // PowerShell double quotes: single-quoted
        "/opt/a,b/footnote",
    ];

    /// Read one PowerShell word the way its parser does: bare, `'...'` (a quote character doubled stands for itself; PowerShell
    /// treats the curly single quotes as single quotes too) or `"..."` (same with the curly double quotes, and `$` or a
    /// backtick expands). `None` when the text is more than one word or anything in it would expand.
    fn ps_word(word: &str) -> Option<String> {
        const SINGLE: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];
        const DOUBLE: [char; 4] = ['"', '\u{201c}', '\u{201d}', '\u{201e}'];
        let mut it = word.chars().peekable();
        let first = *it.peek()?;
        let close: &[char] = if SINGLE.contains(&first) {
            &SINGLE
        } else if DOUBLE.contains(&first) {
            &DOUBLE
        } else {
            // A bare word: no quote, space, operator or expansion character; `,` makes an array.
            return (word
                .chars()
                .all(|c| c.is_alphanumeric() || "/._-:+@=%~".contains(c)))
            .then(|| word.to_string());
        };
        it.next();
        let mut out = String::new();
        loop {
            let c = it.next()?;
            if close.contains(&c) {
                if it.peek().is_some_and(|n| close.contains(n)) {
                    out.push(it.next()?); // doubled: one literal quote character
                    continue;
                }
                return it.next().is_none().then_some(out); // closed: nothing may follow
            }
            if std::ptr::eq(close, &DOUBLE) && matches!(c, '$' | '`') {
                return None;
            }
            out.push(c);
        }
    }

    #[test]
    fn ps_word_reads_powershell_quoting() {
        assert_eq!(ps_word("'a''b'").as_deref(), Some("a'b"));
        assert_eq!(ps_word("'a$b `c'").as_deref(), Some("a$b `c"));
        assert_eq!(ps_word("\"a b\"").as_deref(), Some("a b"));
        assert_eq!(
            ps_word("'a\u{2019}b'"),
            None,
            "a curly quote ends the string"
        );
        assert_eq!(ps_word("\"a\u{201d}b\""), None);
        assert_eq!(
            ps_word("'a'\\''b'"),
            None,
            "bash's quote escape is not PowerShell's"
        );
        assert_eq!(ps_word("\"a$b\""), None);
        assert_eq!(ps_word("a,b"), None);
        assert_eq!(ps_word("a b"), None);
    }

    #[test]
    fn shell_word_reads_the_same_in_bash_and_powershell() {
        for p in HOSTILE.iter().chain(SHELL_QUOTES) {
            let mut warnings = Vec::new();
            let word = super::shell_word(Path::new(p), &mut warnings).unwrap();
            assert_eq!(sh_word(&word, false).as_deref(), Some(*p), "bash: {word}");
            assert_eq!(ps_word(&word).as_deref(), Some(*p), "PowerShell: {word}");
            assert!(warnings.is_empty(), "{p}: {warnings:?}");
        }
    }

    #[test]
    fn shell_word_keeps_bash_form_and_warns_when_no_word_reads_the_same_in_both() {
        for p in SHELL_CONFLICTS {
            let mut warnings = Vec::new();
            let word = super::shell_word(Path::new(p), &mut warnings).unwrap();
            assert_eq!(sh_word(&word, false).as_deref(), Some(*p), "bash: {word}");
            assert_eq!(warnings.len(), 1, "{p}");
            assert!(warnings[0].contains("GROK_SHELL=bash"), "{}", warnings[0]);
        }
    }

    #[test]
    fn posix_path_refuses_a_folder_the_shell_would_split() {
        for p in ["/opt/a:b/bin", "/opt/a:/bin", ":/bin", "/h/it's:x/bin"] {
            let err = super::posix_path_entry(p).unwrap_err().to_string();
            assert!(
                err.contains("':'") && err.contains(&format!("{p:?}")),
                "{err}"
            );
        }
        for p in HOSTILE
            .iter()
            .chain(&["/usr/local/bin", "/home/jo/My Apps/bin"])
        {
            assert!(super::posix_path_entry(p).is_ok(), "{p}");
        }
    }

    #[test]
    fn windows_path_refuses_a_folder_the_user_path_would_split() {
        for p in [r"C:\a;b\bin", r"C:\a;\bin", r";C:\bin", "C:\\a;"] {
            let err = super::windows_path_entry(p).unwrap_err().to_string();
            assert!(
                err.contains("';'") && err.contains(&format!("{p:?}")),
                "{err}"
            );
        }
        for p in [
            r"C:\Program Files\Footnote",
            r"D:\My Apps\it's&(x)\bin",
            r"\\server\share\bin",
        ] {
            assert!(super::windows_path_entry(p).is_ok(), "{p}");
        }
    }

    /// Run the quoted word in the real PowerShells on this machine, the way Grok does (`&` before an opening quoted word).
    #[cfg(windows)]
    #[test]
    fn real_powershell_runs_the_quoted_executable() {
        let host = footnote_core::windows_system_executable("whoami.exe").unwrap();
        let mut shells = vec![
            footnote_core::windows_system_executable("WindowsPowerShell/v1.0/powershell.exe")
                .unwrap(),
        ];
        if let Some(pwsh) = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join("pwsh.exe"))
                .find(|p| p.is_file())
        }) {
            shells.push(pwsh);
        }
        let t = tempfile::tempdir().unwrap();
        // Windows folder names cannot hold `"`, `*`, `?`, `<`, `>`, `|` or `:`.
        for (i, name) in [
            "plain",
            "with space",
            "O'Brien",
            "Jo\u{2019}s",
            "$HOME",
            "a$b",
            "`id`",
            "a;b&c (d) [e] {f} #g @h =i %j ~k ^l",
            "a,b",
            "it's $x",
        ]
        .into_iter()
        .enumerate()
        {
            let dir = t.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let exe = dir.join("footnote.exe");
            std::fs::copy(&host, &exe).unwrap();
            let mut warnings = Vec::new();
            let word = super::shell_word(&exe, &mut warnings).unwrap();
            let call = if word.starts_with(['\'', '"']) {
                format!("& {word}")
            } else {
                word.clone()
            };
            if name == "it's $x" {
                assert!(!warnings.is_empty(), "case {i}: no shared form exists");
                continue;
            }
            assert!(warnings.is_empty(), "{name}: {warnings:?}");
            for shell in &shells {
                let out = std::process::Command::new(shell)
                    .args(["-NoProfile", "-NonInteractive", "-Command"])
                    .arg(call.as_str())
                    .output()
                    .unwrap();
                assert!(
                    out.status.success() && !out.stdout.is_empty(),
                    "{shell:?} could not run {call}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    #[test]
    fn sh_quote_escapes_embedded_single_quotes() {
        assert_eq!(super::sh_quote("a'b"), r"'a'\''b'");
        assert_eq!(super::sh_quote("plain"), "'plain'");
    }

    #[test]
    fn posix_path_export_keeps_path_expandable_and_the_dir_literal() {
        for p in HOSTILE {
            let (marker, line) = super::posix_path_line(p);
            assert!(line.ends_with(" # footnote\n"), "{line:?}");
            assert_eq!(line.matches('\n').count(), 1, "{line:?}");
            assert!(line.contains(&marker), "marker must find the line again");
            let word = line
                .strip_prefix("export PATH=")
                .unwrap()
                .strip_suffix(" # footnote\n")
                .unwrap();
            assert_eq!(sh_word(word, true), Some(format!("{p}:<PATH>")), "{line}");
        }
    }

    #[test]
    fn windows_task_command_rejects_what_it_cannot_quote() {
        let ok = Path::new("C:/Program Files/Footnote/footnote.exe");
        for bad in [
            "C:/a\"b/db",
            "C:/a\nb/db",
            "C:/a\rb/db",
            "C:/a\0b/db",
            "C:/a\" & calc & \"/db",
        ] {
            let err = super::windows_task_command(ok, Path::new(bad))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("cannot be stored safely") || err.contains("quote"),
                "{err}"
            );
            assert!(
                super::windows_task_command(Path::new(bad), Path::new("C:/db")).is_err(),
                "{bad:?}"
            );
        }
        // `$`, backtick, `;`, `&` and `|` are literal in a CreateProcess command line, which no shell reads.
        let cmd = super::windows_task_command(ok, Path::new("C:/a$b`c;d&e|f/db")).unwrap();
        assert_eq!(
            cmd,
            "\"C:/Program Files/Footnote/footnote.exe\" --db \"C:/a$b`c;d&e|f/db\" serve --mcp --daemon --idle-seconds 1800"
        );
    }

    #[cfg(windows)]
    #[test]
    fn register_daemon_refuses_a_db_it_cannot_quote_before_running_schtasks() {
        for bad in ["C:/a\"b/db", "C:/a\nb/db"] {
            let out = super::register_daemon(Path::new(bad), true);
            assert!(
                out["status"].as_str().unwrap().starts_with("error:"),
                "{out}"
            );
            assert!(out.get("command").is_none(), "{out}");
        }
    }

    /// Existing installs must not churn: ordinary paths are written exactly as before.
    #[test]
    fn ordinary_paths_are_written_byte_for_byte_as_before() {
        let exe = Path::new("C:/Program Files/Footnote/footnote.exe");
        let db = Path::new("D:/Projets/Foot note/corpus-1.sqlite");
        let (exe_s, db_s) = (
            "C:/Program Files/Footnote/footnote.exe",
            "D:/Projets/Foot note/corpus-1.sqlite",
        );
        assert_eq!(
            super::codex_block("footnote", exe, db).unwrap(),
            format!(
                "\n[mcp_servers.footnote]\ncommand = \"{exe_s}\"\nargs = [\"--db\", \"{db_s}\", \"mcp\"]\n"
            )
        );
        assert_eq!(
            super::windows_task_command(exe, db).unwrap(),
            format!("\"{exe_s}\" --db \"{db_s}\" serve --mcp --daemon --idle-seconds 1800")
        );
        for dir in [
            "/usr/local/bin",
            "/home/jo/My Apps/bin",
            "/opt/foot(note)/bin",
            "C:/Users/o'brien/bin",
        ] {
            assert_eq!(
                super::posix_path_line(dir),
                (
                    dir.to_string(),
                    format!("export PATH=\"{dir}:$PATH\" # footnote\n")
                ),
                "{dir}"
            );
        }
        let mut warnings = Vec::new();
        assert_eq!(
            super::shell_word(Path::new("/usr/bin/footnote"), &mut warnings).unwrap(),
            "/usr/bin/footnote"
        );
        assert_eq!(
            super::shell_word(Path::new("C:/Users/JO~1/footnote.exe"), &mut warnings).unwrap(),
            "C:/Users/JO~1/footnote.exe"
        );
        assert!(warnings.is_empty());
        assert_eq!(
            super::shell_word(exe, &mut warnings).unwrap(),
            format!("\"{exe_s}\"")
        );
        assert!(
            warnings.is_empty(),
            "Grok reads this word as is: {warnings:?}"
        );
        assert_eq!(
            super::shell_word(Path::new("/h/a$b/footnote"), &mut warnings).unwrap(),
            "'/h/a$b/footnote'"
        );
        assert_eq!(
            super::shell_word(
                Path::new("C:/Users/o'brien/my apps/footnote.exe"),
                &mut warnings
            )
            .unwrap(),
            "\"C:/Users/o'brien/my apps/footnote.exe\""
        );
        assert!(warnings.is_empty());
    }

    #[cfg(feature = "memory")]
    #[test]
    fn ordinary_deepseek_block_is_byte_for_byte_as_before() {
        let block = super::dsh_block(
            Path::new("C:/Users/jo/.dsh/footnote-memory-hooks.json"),
            Path::new("C:/Program Files/Footnote/footnote.exe"),
            Path::new("D:/state/memory.db"),
            Path::new("C:/Users/jo"),
        )
        .unwrap();
        let expected = "# Footnote agent memory (footnote install --memory)\n- insert:\n    - id: footnote-memory-hooks\n      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n      config:\n        configPath: \"C:/Users/jo/.dsh/footnote-memory-hooks.json\"\n    - id: footnote-memory-mcp\n      name: \"@deepseek-ai/dsh-mcp-client\"\n      config:\n        transport: stdio\n        serverName: footnote-memory\n        command: \"C:/Program Files/Footnote/footnote.exe\"\n        args: [\"--db\", \"D:/state/memory.db\", \"mcp\"]\n        env: {}\n        cwd: \"C:/Users/jo\"\n        toolCallTimeoutMs: 60000\n        closeTimeoutMs: 5000\n        expandTemplates: false\n        failOnStartupError: false\n";
        assert_eq!(block, expected);
    }

    #[test]
    fn agy_lean_read_and_search_hooks_stay_registered_in_one_group_each() {
        for covered in [true, false] {
            let desired = super::agy_lean_desired("footnote hook lean", covered);
            let pre = desired["PreToolUse"].as_array().unwrap();
            let read_groups: Vec<&str> = pre
                .iter()
                .filter_map(|g| g["matcher"].as_str())
                .filter(|m| m.split('|').any(|t| t == "read_file"))
                .collect();
            assert_eq!(read_groups.len(), 1, "{desired}");
            for tool in ["read_file", "view_file", "grep_search"] {
                assert!(read_groups[0].split('|').any(|t| t == tool), "{tool}");
            }
        }
    }

    #[cfg(feature = "memory")]
    #[test]
    fn agy_lean_matchers_dedup_against_memory_and_restore_on_memory_uninstall() {
        let t = tempfile::tempdir().unwrap();
        let hooks = t.path().join("hooks.json");

        // Order A: memory first -> agy_lean_desired shrinks Lean to read_file|view_file|grep_search.
        assert_eq!(
            super::add_agy_hooks(&hooks, "footnote hook", false).unwrap(),
            "registered"
        );
        super::merge_json(&hooks, false, |root| {
            let desired = super::agy_lean_desired(
                "footnote hook lean",
                super::agy_memory_covers_lean_tools(root),
            );
            root.insert(super::LEAN_SERVER.to_string(), desired);
            Ok(true)
        })
        .unwrap();
        let after_a: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks).unwrap()).unwrap();
        let pre_a = after_a[super::LEAN_SERVER]["PreToolUse"]
            .as_array()
            .unwrap();
        assert_eq!(pre_a.len(), 1, "{after_a}");
        assert_eq!(pre_a[0]["matcher"], "read_file|view_file|grep_search");

        // Order B: standalone Lean first (full 2-group), then add_agy_hooks shrinks it cleanly.
        let hooks_b = t.path().join("hooks_b.json");
        super::merge_json(&hooks_b, false, |root| {
            let desired = super::agy_lean_desired(
                "footnote hook lean",
                super::agy_memory_covers_lean_tools(root),
            );
            root.insert(super::LEAN_SERVER.to_string(), desired);
            Ok(true)
        })
        .unwrap();
        let standalone: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_b).unwrap()).unwrap();
        assert_eq!(
            standalone[super::LEAN_SERVER]["PreToolUse"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        super::add_agy_hooks(&hooks_b, "footnote hook", false).unwrap();
        let after_b: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_b).unwrap()).unwrap();
        let pre_b = after_b[super::LEAN_SERVER]["PreToolUse"]
            .as_array()
            .unwrap();
        assert_eq!(pre_b.len(), 1, "{after_b}");
        assert_eq!(pre_b[0]["matcher"], "read_file|view_file|grep_search");

        // Removing MEMORY_SERVER restores standalone full matchers on LEAN_SERVER.
        super::merge_json(&hooks_b, false, |root| {
            let changed = root.remove(super::MEMORY_SERVER).is_some();
            if changed && let Some(lean_cmd) = super::agy_lean_command(root) {
                root.insert(
                    super::LEAN_SERVER.to_string(),
                    super::agy_lean_desired(&lean_cmd, false),
                );
            }
            Ok(changed)
        })
        .unwrap();
        let restored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_b).unwrap()).unwrap();
        assert_eq!(
            restored[super::LEAN_SERVER]["PreToolUse"]
                .as_array()
                .unwrap()
                .len(),
            2,
            "{restored}"
        );
    }

    #[test]
    fn remove_rtk_entries_cleans_only_legacy_codex_rule_and_honors_dry_run() {
        use std::fs;
        let home = tempfile::tempdir().unwrap();
        let rules = home.path().join(".codex/rules/default.rules");
        fs::create_dir_all(rules.parent().unwrap()).unwrap();
        let before = concat!(
            "# Keep this comment\r\n",
            "prefix_rule(pattern=[\"cargo\", \"test\"], decision=\"allow\")\r\n",
        );
        let legacy = concat!(
            "# RTK is mandatory for these local repositories. It is installed under\r\n",
            "# C:\\example\\rtk and already present in Codex's\r\n",
            "# inherited PATH, but the elevated Windows sandbox cannot execute it directly.\r\n",
            "prefix_rule(\r\n",
            "    pattern = [\"rtk\"],\r\n",
            "    decision = \"allow\",\r\n",
            "    justification = \"RTK is the required command wrapper for local development tasks\",\r\n",
            "    match = [\r\n",
            "        \"rtk --version\",\r\n",
            "    ],\r\n",
            ")\r\n",
        );
        let after = "# A rule the user added\r\nprefix_rule(pattern=[\"rtk\", \"git\"], decision=\"prompt\")";
        let original = format!("{before}{legacy}{after}");
        let expected = format!("{before}{after}");
        fs::write(&rules, &original).unwrap();

        let dry = super::remove_rtk_entries(home.path(), true).unwrap();
        assert!(
            dry.iter()
                .any(|e| e["what"] == "rtk prefix rule" && e["status"] == "removed")
        );
        assert_eq!(fs::read_to_string(&rules).unwrap(), original);
        assert!(!rules.with_extension("rules.footnote-backup").exists());

        let applied = super::remove_rtk_entries(home.path(), false).unwrap();
        assert!(
            applied
                .iter()
                .any(|e| e["what"] == "rtk prefix rule" && e["status"] == "removed")
        );
        assert_eq!(fs::read_to_string(&rules).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(rules.with_extension("rules.footnote-backup")).unwrap(),
            original
        );

        let second = super::remove_rtk_entries(home.path(), false).unwrap();
        assert!(
            second
                .iter()
                .any(|e| e["what"] == "rtk prefix rule" && e["status"] == "not present")
        );
        assert_eq!(fs::read_to_string(&rules).unwrap(), expected);
    }

    #[test]
    fn codex_server_ignores_commented_table() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("config.toml");
        let db = dir.path().join("memory.db");
        std::fs::write(&toml, "# [mcp_servers.footnote-memory]\r\n").unwrap();
        let status = super::codex_server(&toml, super::MEMORY_SERVER, &db, false).unwrap();
        assert_eq!(status, "registered");
        let written = std::fs::read_to_string(&toml).unwrap();
        assert!(written.contains("\n[mcp_servers.footnote-memory]\n"));
    }

    #[test]
    fn append_once_handles_bare_filename() {
        let dir = tempfile::tempdir().unwrap();
        let orig = std::env::current_dir().unwrap();
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let _restore = Restore(orig);
        std::env::set_current_dir(dir.path()).unwrap();
        let status =
            super::append_once(Path::new("bare.txt"), "MARKER", "MARKER\n", false).unwrap();
        assert_eq!(status, "registered");
        assert!(dir.path().join("bare.txt").is_file());
    }

    #[cfg(feature = "memory")]
    #[test]
    fn is_memory_hook_matches_case_insensitive_exe() {
        assert!(super::is_memory_hook(r#""C:\Bin\Footnote.EXE" hook"#));
        assert!(super::is_memory_hook("DOCKER.EXE exec -i c footnote hook"));
    }

    #[test]
    fn agy_memory_covers_lean_tools_ignores_disabled_group() {
        let root: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({
                "footnote-memory": {
                    "PreToolUse": [
                        { "matcher": "run_command|edit_file", "enabled": false, "hooks": [] }
                    ]
                }
            }))
            .unwrap();
        assert!(!super::agy_memory_covers_lean_tools(&root));
    }

    #[cfg(feature = "memory")]
    #[test]
    fn upsert_dsh_block_handles_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let patch = dir.path().join("cordis.patch.yml");
        let old = "# Footnote agent memory (footnote install --memory)\r\n- insert:\r\n    - id: old\r\n      failOnStartupError: false\r\n";
        std::fs::write(&patch, old).unwrap();
        let new_block = "# Footnote agent memory (footnote install --memory)\n- insert:\n    - id: new\n      failOnStartupError: false\n";
        let status =
            super::upsert_dsh_block(&patch, super::DSH_MARKER, super::DSH_TAIL, new_block, false)
                .unwrap();
        assert_eq!(status, "registered");
        let content = std::fs::read_to_string(&patch).unwrap();
        assert!(
            !content.contains("id: old"),
            "old CRLF block must be replaced: {content}"
        );
        assert!(content.contains("id: new"));
    }

    #[test]
    fn merge_windows_path_entries_normalizes_trailing_slash_and_avoids_double_semicolon() {
        assert_eq!(
            super::merge_windows_path_entries(
                r"%USERPROFILE%\.local\bin\;",
                r"C:\Users\x\.local\bin\"
            ),
            Some(r"%USERPROFILE%\.local\bin\;C:\Users\x\.local\bin\".to_string())
        );
        assert_eq!(
            super::merge_windows_path_entries(r"C:\Bin\", r"c:\bin"),
            None
        );
    }
}
