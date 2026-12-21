//! Lean (token-saving hooks) and RTK removal installer logic.
use anyhow::{Context, Result};
use footnote_core::portable;
use serde_json::{Value, json};
use std::path::Path;

use super::io::{edit_text, merge_json, remove_matching_hooks, remove_mcp_entry, try_edit_text};
use super::memory::MEMORY_SERVER;
#[cfg(feature = "memory")]
use super::memory::is_memory_hook;
use super::quoting::{shell_word, without_legacy_rtk_rule, without_toml_table};
use super::{antigravity_config_dirs, claude_profiles, home};

pub(super) fn agy_memory_covers_lean_tools(root: &serde_json::Map<String, Value>) -> bool {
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
pub(super) fn agy_lean_desired(command: &str, memory_covers_cmd_and_edit: bool) -> Value {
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
pub(super) fn agy_lean_command(root: &serde_json::Map<String, Value>) -> Option<String> {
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
pub(super) fn add_agy_hooks(path: &Path, command: &str, dry_run: bool) -> Result<&'static str> {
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
pub(super) const LEAN_SERVER: &str = "footnote-lean";

pub(super) fn is_lean_hook(command: &str) -> bool {
    command
        .trim()
        .strip_suffix(" hook lean")
        .is_some_and(|exe| {
            let exe = exe.trim_matches(['\'', '"']).replace('\\', "/");
            matches!(exe.rsplit('/').next(), Some("footnote" | "footnote.exe"))
        })
}

pub(super) fn is_rtk_hook(command: &str) -> bool {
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
pub(super) fn add_memory_tool_hooks(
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
pub(super) fn add_matcher_hook(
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

pub(super) fn remove_rtk_entries(home: &Path, dry_run: bool) -> Result<Vec<Value>> {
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
        try_edit_text(&codex_toml, dry_run, |t| without_toml_table(t, "rtk")),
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
