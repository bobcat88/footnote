//! Atomic config file I/O, backups, JSON/TOML merging, and hook entry edits.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use super::SERVER;
#[cfg(feature = "memory")]
use super::memory::is_memory_hook;
use super::quoting::{codex_block, has_toml_table, toml_table_matches, without_toml_table};

pub(super) fn is_private_config(path: &Path) -> bool {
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
pub(super) fn resolve_write_target(path: &Path) -> Result<PathBuf> {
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

fn open_backup_opts() -> std::fs::OpenOptions {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

fn backup_base_path(path: &Path) -> PathBuf {
    let mut backup_path = path.to_path_buf();
    let name = format!(
        "{}.{SERVER}-backup",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    );
    backup_path.set_file_name(name);
    backup_path
}

fn write_backup(
    src: &mut std::fs::File,
    backup_path: &Path,
    mut dst: std::fs::File,
    is_private: bool,
    #[cfg(unix)] src_meta: &std::fs::Metadata,
) -> Result<()> {
    // Lock down Windows ACL while the file is still empty, before writing any bytes (#558).
    #[cfg(windows)]
    if is_private && let Err(e) = footnote_core::state::make_file_private(backup_path) {
        drop(dst);
        let _ = std::fs::remove_file(backup_path);
        return Err(e);
    }
    if let Err(e) = std::io::copy(src, &mut dst).and_then(|_| std::io::Write::flush(&mut dst)) {
        drop(dst);
        let _ = std::fs::remove_file(backup_path);
        return Err(e.into());
    }
    #[cfg(unix)]
    if !is_private && let Err(e) = dst.set_permissions(src_meta.permissions()) {
        drop(dst);
        let _ = std::fs::remove_file(backup_path);
        return Err(e.into());
    }
    #[cfg(not(unix))]
    let _ = is_private;
    Ok(())
}

pub(super) fn backup(path: &Path) -> Result<()> {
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
    let backup_path = backup_base_path(path);
    let opts = open_backup_opts();
    let dst = match opts.open(&backup_path) {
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
    write_backup(
        &mut src,
        &backup_path,
        dst,
        is_private,
        #[cfg(unix)]
        &src_meta,
    )
}

/// Write a fresh unique backup of `path`'s current bytes without clobbering any existing backup or symlink.
#[cfg(feature = "memory")]
pub(super) fn backup_fresh(
    path: &Path,
    read_stamp: &Option<(std::time::SystemTime, u64)>,
) -> Result<()> {
    let mut src = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    if &file_stamp(path) != read_stamp {
        return Err(changed_while_updating(path));
    }
    #[cfg(unix)]
    let src_meta = src.metadata()?;
    let is_private = is_private_config(path)
        || resolve_write_target(path)
            .ok()
            .is_some_and(|t| is_private_config(&t));
    let base = backup_base_path(path);
    let base_name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let opts = open_backup_opts();
    let mut created = None;
    for suffix in 0..=10_000u64 {
        let candidate = if suffix == 0 {
            base.clone()
        } else {
            base.with_file_name(format!("{base_name}.{suffix}"))
        };
        match opts.open(&candidate) {
            Ok(f) => {
                created = Some((candidate, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", candidate.display())),
        }
    }
    let Some((backup_path, dst)) = created else {
        bail!("too many backups for {}", path.display());
    };
    write_backup(
        &mut src,
        &backup_path,
        dst,
        is_private,
        #[cfg(unix)]
        &src_meta,
    )?;
    if &file_stamp(path) != read_stamp {
        let _ = std::fs::remove_file(&backup_path);
        return Err(changed_while_updating(path));
    }
    Ok(())
}

pub(super) fn write_json(path: &Path, entry: &Value, dry_run: bool) -> Result<&'static str> {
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
pub(super) fn merge_json(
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
pub(super) fn file_stamp(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

pub(super) fn changed_while_updating(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{} changed while it was being updated (the agent is probably running); close it and re-run install",
        path.display()
    )
}

/// Replace `path` through a temp file beside the real target and `persist_temp`, so a crash never leaves a
/// half-written agent config, symlinks stay intact (#558), file permissions (or `0600` for missing private configs)
/// are preserved, and Windows sharing denials are retried. Agents such as Claude Code rewrite their own file while
/// running: if it changed since we read it, stop instead of overwriting.
pub(super) fn replace_atomically(
    path: &Path,
    read_stamp: &Option<(std::time::SystemTime, u64)>,
    text: String,
) -> Result<()> {
    use std::io::Write;
    #[cfg(test)]
    replace_hook("before-check", path)?;
    if &file_stamp(path) != read_stamp {
        return Err(changed_while_updating(path));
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
        return Err(changed_while_updating(path));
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
pub(super) type ReplaceHook = Box<dyn FnMut(&str, &Path) -> Result<()>>;

#[cfg(test)]
thread_local! {
    pub(super) static REPLACE_HOOK: std::cell::RefCell<Option<ReplaceHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn replace_hook(stage: &str, path: &Path) -> Result<()> {
    let hook = REPLACE_HOOK.with(|h| h.borrow_mut().take());
    let Some(mut hook) = hook else { return Ok(()) };
    let out = hook(stage, path);
    REPLACE_HOOK.with(|h| *h.borrow_mut() = Some(hook));
    out
}

pub(super) fn write_codex_toml(path: &Path, db: &Path, dry_run: bool) -> Result<&'static str> {
    codex_server(path, SERVER, db, dry_run)
}

pub(super) fn codex_server(
    path: &Path,
    name: &str,
    db: &Path,
    dry_run: bool,
) -> Result<&'static str> {
    let exe = std::env::current_exe().context("locate this executable")?;
    let header = format!("[mcp_servers.{name}]");
    let block = codex_block(name, &exe, db)?;
    if !path.exists() {
        return append_once(path, &header, &block, dry_run);
    }
    let stamp = file_stamp(path);
    let existing =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    #[cfg(test)]
    replace_hook("after-read", path)?;
    if !has_toml_table(&existing, name)? {
        return append_block(path, &stamp, existing, &block, dry_run);
    }
    if toml_table_matches(&existing, name, &block)? {
        return Ok("already registered");
    }
    if let Some(stripped) = without_toml_table(&existing, name)? {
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

/// Append `block` to the text the caller already read. `stamp` must be the one taken before that read: reading again
/// here would accept a concurrent edit that the caller's checks never saw, and could add a table or block twice.
pub(super) fn append_block(
    path: &Path,
    stamp: &Option<(std::time::SystemTime, u64)>,
    existing: String,
    block: &str,
    dry_run: bool,
) -> Result<&'static str> {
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
        replace_atomically(path, stamp, text)?;
    }
    Ok("registered")
}

/// Append `block` to a text file unless `marker` is already in it (creating the file and its folder if needed).
pub(super) fn append_once(
    path: &Path,
    marker: &str,
    block: &str,
    dry_run: bool,
) -> Result<&'static str> {
    let stamp = file_stamp(path);
    let existing = if path.exists() {
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?
    } else {
        String::new()
    };
    if existing.contains(marker) {
        return Ok("already registered");
    }
    append_block(path, &stamp, existing, block, dry_run)
}

/// Register a logon task that keeps one daemon per corpus running, then start it.
///
/// Task Scheduler owns the process, so the daemon inherits no agent handles —
#[cfg(feature = "memory")]
pub(super) fn add_server(
    path: &Path,
    name: &str,
    entry: &Value,
    dry_run: bool,
) -> Result<&'static str> {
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

pub(super) fn update_hook_command(hook: &mut Value, command: &str) -> bool {
    let mut changed = false;
    if hook["command"] != command {
        hook["command"] = json!(command);
        changed = true;
    }
    let windows = if command.starts_with(['\'', '"']) {
        format!("& {command}")
    } else {
        command.to_string()
    };
    for key in ["command_windows", "commandWindows"] {
        if hook.get(key).is_some() && hook[key] != windows {
            hook[key] = json!(&windows);
            changed = true;
        }
    }
    changed
}

#[cfg(feature = "memory")]
/// Add the memory hook command to every listed event of a Claude-format `hooks` object, once.
pub(super) fn add_hooks(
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
                        changed |= update_hook_command(hook, command);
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
pub(super) fn remove_matching_hooks(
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

pub(super) fn remove_mcp_entry(path: &Path, server: &str, dry_run: bool) -> Result<&'static str> {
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

pub(super) fn try_edit_text(
    path: &Path,
    dry_run: bool,
    change: impl FnOnce(&str) -> Result<Option<String>>,
) -> Result<&'static str> {
    if !path.exists() {
        return Ok("not present");
    }
    let stamp = file_stamp(path);
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let Some(new) = change(&text)? else {
        return Ok("not present");
    };
    if !dry_run {
        backup(path)?;
        // A symlinked dotfile is emptied through its target: unlinking `path` would drop the user's link.
        if new.trim().is_empty() && !std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            #[cfg(test)]
            replace_hook("before-check", path)?;
            if file_stamp(path) != stamp {
                return Err(changed_while_updating(path));
            }
            std::fs::remove_file(path)?;
        } else {
            replace_atomically(path, &stamp, new)?;
        }
    }
    Ok("removed")
}

pub(super) fn edit_text(
    path: &Path,
    dry_run: bool,
    change: impl FnOnce(&str) -> Option<String>,
) -> Result<&'static str> {
    try_edit_text(path, dry_run, |t| Ok(change(t)))
}
