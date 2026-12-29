use super::*;

/// The `--max-bytes` of an Antigravity rewrite. It moves a tool output of about 10 KB, JSON-escaped, to a file the agent
/// then has to read back: 8,800 bytes (9,200 escaped) leaves room for what it adds around the output (#1003).
pub(super) const AGY_MAX_OUTPUT_BYTES: usize = 8_800;

/// Whether Lean's `PreToolUse` hook is enabled in `usage` product settings (default: `true`). Fails closed on policy or
/// user-settings errors.
#[cfg(any(feature = "memory", test))]
#[must_use]
pub fn lean_enabled_in(state: &Path) -> bool {
    footnote_core::config::policy_bool_switch(state, "usage.lean_enabled", true)
}

/// Like [`pre_tool_use_hook`], but respects `usage.lean_enabled` in `state`.
#[cfg(any(feature = "memory", test))]
#[must_use]
pub fn pre_tool_use_hook_in(state: &Path, event: &Value) -> Option<Value> {
    if !lean_enabled_in(state) {
        return None;
    }
    let (agent, tool) = hook_agent_tool(event);
    match hook_decision_in(Some(state), event, agent, tool).0 {
        HookDecision::Rewrite(output) => Some(output),
        HookDecision::Redirect(output) => {
            if footnote_core::config::policy_bool_switch(state, "usage.lean_log", true) {
                log_outline_redirect(state, agent);
            }
            Some(output)
        }
        _ => None,
    }
}

/// Handle a PreToolUse hook event from Claude Code, Codex or Antigravity:
/// rewrite eligible shell commands to `footnote run -- <cmd>` using each CLI's native wire format.
/// Returns `None` when the event is not a rewritable shell call (passthrough untouched).
#[cfg(any(feature = "memory", test))]
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub fn pre_tool_use_hook(event: &Value) -> Option<Value> {
    let (agent, tool) = hook_agent_tool(event);
    match hook_decision_in(None, event, agent, tool).0 {
        HookDecision::Rewrite(output) | HookDecision::Redirect(output) => Some(output),
        _ => None,
    }
}

pub(super) enum HookDecision {
    Rewrite(Value),
    /// Lean B outline-first: a deny on the wire (no harness has another way to hand the agent the outline instead of
    /// the file), but telemetry tags it apart from errors (#1070).
    #[cfg_attr(not(feature = "code"), allow(dead_code))]
    Redirect(Value),
    Pass(&'static str),
    Error(&'static str),
}

pub(super) fn hook_agent_tool(event: &Value) -> (&'static str, &str) {
    let agent = if crate::usage::is_agy_event(event) || event.get("hookEventName").is_some() {
        "antigravity"
    } else if event.get("turn_id").is_some() {
        "codex"
    } else {
        "claude-code"
    };
    (agent, hook_tool_name(event))
}

/// The tool name of a Claude Code, Codex or Antigravity hook event, or `""`.
pub(crate) fn hook_tool_name(event: &Value) -> &str {
    event["tool_name"]
        .as_str()
        .or_else(|| event["toolName"].as_str())
        .or_else(|| event["toolCall"]["name"].as_str())
        .unwrap_or("")
}

pub(super) fn hook_decision_in(
    state: Option<&Path>,
    event: &Value,
    agent: &str,
    tool: &str,
) -> (HookDecision, Option<&'static str>) {
    #[cfg(feature = "code")]
    use HookDecision::Redirect;
    use HookDecision::{Error, Pass, Rewrite};
    let ev_name = event["hook_event_name"]
        .as_str()
        .or_else(|| event["hookEventName"].as_str())
        .unwrap_or("");
    if !ev_name.is_empty() && ev_name != "PreToolUse" {
        return (Pass("wrong-event"), None);
    }
    #[cfg(feature = "code")]
    if tool == "Read" && agent != "antigravity" {
        let deny = |reason| {
            json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }})
        };
        let decision = match outline_instead_in(state, event, agent) {
            Some(reason) => Redirect(deny(reason)),
            None => crate::read_cap::cap_instead(event)
                .map_or(Pass("not-covered"), |reason| Rewrite(deny(reason))),
        };
        return (decision, None);
    }
    if agent == "antigravity" {
        if is_agy_read_tool(tool) {
            let Some(input) = tool_input_object(event) else {
                return (Pass("not-covered"), None);
            };
            #[cfg(feature = "code")]
            if let Some(reason) = outline_instead_in(state, event, agent) {
                return (
                    Redirect(json!({
                        "decision": "deny",
                        "reason": reason,
                    })),
                    None,
                );
            }
            #[cfg(feature = "code")]
            if let Some(reason) = crate::read_cap::cap_instead(event) {
                return (
                    Rewrite(json!({
                        "decision": "deny",
                        "reason": reason,
                    })),
                    None,
                );
            }
            let reread = match state {
                Some(s) => agy_reread_check_and_record_in(event, input, s),
                None => agy_reread_check_and_record(event, input),
            };
            if let Some(reason) = reread {
                return (
                    Rewrite(json!({
                        "decision": "deny",
                        "reason": reason,
                    })),
                    None,
                );
            }
            return (Pass("not-covered"), None);
        }
        if is_agy_edit_tool(tool) {
            if let Some(input) = tool_input_object(event) {
                agy_reread_invalidate_in(state, event, input);
            }
            return (Pass("not-covered"), None);
        }
        #[cfg(feature = "code")]
        if tool.eq_ignore_ascii_case("grep_search") {
            if let Some(reason) = agy_grep_guidance_in(state, event) {
                return (
                    Rewrite(json!({
                        "decision": "allow",
                        "reason": reason,
                    })),
                    None,
                );
            }
            return (Pass("not-covered"), None);
        }
    }
    if !crate::usage::is_rewrite_shell_tool(tool) {
        return (Pass("not-covered"), None);
    }
    // A Windows agent that reaches this Linux build through `wsl.exe` sends its Windows cwd; its command runs on
    // Windows, so a rewrite to `footnote run` would change what it means (#349).
    if cfg!(unix)
        && event_cwd(event)
            .and_then(Path::to_str)
            .is_some_and(is_windows_cwd)
    {
        return (Pass("windows-agent"), None);
    }
    if agent == "antigravity" {
        agy_reread_note_step_in(state, event);
    }
    let Some(input) = tool_input_object(event) else {
        return (Error("missing-input"), None);
    };
    let (cmd_key, cmd_str) = if let Some(s) = input.get("command").and_then(Value::as_str) {
        ("command", s)
    } else if let Some(s) = input.get("CommandLine").and_then(Value::as_str) {
        ("CommandLine", s)
    } else {
        return (Error("missing-command"), None);
    };
    let refusal = too_long_for_claude_windows_bash(cmd_str, agent, tool)
        .or_else(|| second_look_in(state, event, cmd_str, agent, tool));
    if let Some(reason) = refusal {
        return (
            Rewrite(json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }})),
            logged_program(cmd_str),
        );
    }
    let mut updated = input.clone();
    let timeout_dropped = agent == "claude-code"
        && tool.eq_ignore_ascii_case("bash")
        && drop_guessed_timeout(&mut updated);
    // Claude Code (#546): `updatedInput` with no `permissionDecision`, so the user's allow/ask/deny rules and prompts
    // still decide on the rewritten command. An `allow` here would skip the prompt for `git push --force`, `gh pr merge`.
    let claude_rewrite = |updated: &serde_json::Map<String, Value>| {
        Rewrite(json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": updated,
        }}))
    };
    let command_unchanged = |reason| {
        if timeout_dropped {
            claude_rewrite(&updated)
        } else {
            Pass(reason)
        }
    };
    // Codex (#573) sends `turn_id`. It names its tool `Bash` but runs PowerShell on Windows, and its shell's PATH can
    // lack `footnote` even when this hook's has it, so it always gets the full path.
    let shell = shell_for_agent(agent, tool);
    let points = match rewrite_points(cmd_str, shell) {
        Ok(points) => points,
        Err(reason) => return (command_unchanged(reason), logged_program(cmd_str)),
    };
    // #546 / #576: verified against codex-cli 0.174.0 (2026-12-09): Codex still rejects `PreToolUse` `updatedInput`
    // without `permissionDecision: "allow"` and rejects `permissionDecision: "ask"`, `PermissionRequest` fails closed on
    // `updatedInput`, and `PostToolUse` has no shell output replacement field. Emitting `allow` would bypass Codex's
    // approval prompts and execpolicy rules (for destructive and user-restricted commands alike), so Codex gets no rewrite.
    if agent == "codex" {
        return (
            Pass("codex-needs-allow"),
            logged_program(&cmd_str[points[0].0..]),
        );
    }
    let bin_cmd = match std::env::current_exe() {
        Ok(exe) if agent == "codex" || !footnote_on_path() => format_exe_for_shell(&exe, shell),
        _ => "footnote".to_string(),
    };
    let program = logged_program(&cmd_str[points[0].0..]);
    let rewritten = if agent == "antigravity" {
        // `render_rewrite` writes `<bin> run `: a NUL stands for the binary, so the cap lands right after each `run`.
        render_rewrite(cmd_str, "\0", points).replace(
            "\0 run ",
            &format!("{bin_cmd} run --max-bytes {AGY_MAX_OUTPUT_BYTES} "),
        )
    } else {
        render_rewrite(cmd_str, &bin_cmd, points)
    };
    if quoted_len(&rewritten) > REWRITE_MAX_LEN {
        return (command_unchanged("too-long"), logged_program(cmd_str));
    }
    if agent == "antigravity" {
        // Antigravity PreToolUse contract: shallow merge into `toolCall.args` via `overwrite`. It treats a missing
        // `decision` as a deny, so every passthrough already answers `allow` (#546): the rewrite grants nothing extra.
        let mut overwrite = serde_json::Map::new();
        overwrite.insert(cmd_key.to_string(), json!(rewritten));
        return (
            Rewrite(json!({
                "decision": "allow",
                "overwrite": overwrite,
            })),
            program,
        );
    }
    updated.insert(cmd_key.to_string(), json!(rewritten));
    (claude_rewrite(&updated), program)
}

pub(super) const SHELL_TOOLS: &[&str] = crate::usage::REWRITE_SHELL_TOOLS;

/// Canonical Antigravity edit tools intercepted across hook installers, cache invalidation, and telemetry.
pub(crate) const AGY_EDIT_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "write_to_file",
    "sed_file",
    "multi_edit",
    "replace_file_content",
    "multi_replace_file_content",
];

/// Canonical non-Antigravity edit tools normalized in lowercase for telemetry and hook guards.
pub(super) const OTHER_EDIT_TOOLS: &[&str] = &["edit", "multiedit", "write", "apply_patch"];

/// Canonical Claude-compatible edit tools intercepted by memory hooks.
#[cfg(feature = "memory")]
pub(crate) const CLAUDE_EDIT_TOOLS: &[&str] = &["Edit", "MultiEdit", "Write"];

/// Join disjoint tool name groups into a single regex alternation matcher (`a|b|c`).
pub(crate) fn join_tool_matcher(groups: &[&[&str]]) -> String {
    let mut parts = Vec::new();
    for group in groups {
        parts.extend_from_slice(group);
    }
    parts.join("|")
}

/// Whether `tool` edits a workspace file in any supported agent harness.
#[cfg(feature = "memory")]
pub(crate) fn is_known_edit_tool(tool: &str) -> bool {
    is_agy_edit_tool(tool)
        || OTHER_EDIT_TOOLS
            .iter()
            .any(|known| tool.eq_ignore_ascii_case(known))
}

pub(super) fn logged_program(command: &str) -> Option<&'static str> {
    const PROGRAMS: &[&str] = &[
        "git",
        "cargo",
        "rg",
        "grep",
        "ls",
        "find",
        "cat",
        "sort",
        "curl",
        "python",
        "python3",
        "py",
        "npm",
        "pnpm",
        "yarn",
        "bun",
        "docker",
        "kubectl",
        "gh",
        "uv",
        "pip",
        "go",
        "pytest",
        "ruff",
        "tsc",
        "eslint",
        "jest",
        "vitest",
        "footnote",
        "rtk",
        "get-childitem",
    ];
    let token = command
        .split_ascii_whitespace()
        .next()?
        .trim_matches(['"', '\'']);
    let name = token.rsplit(['/', '\\']).next()?;
    let stem = Path::new(name).file_stem()?.to_str()?;
    PROGRAMS
        .iter()
        .copied()
        .find(|name| stem.eq_ignore_ascii_case(name))
}

/// Lines and minimum size past which a whole-file Read of an indexed file returns its outline (#240, #405).
#[cfg(feature = "code")]
pub(super) const OUTLINE_LINES: usize = 200;
/// Minimum byte size required before outlining files between 200 and 499 lines (#405).
#[cfg(feature = "code")]
pub(super) const OUTLINE_MIN_BYTES: u64 = 6 * 1024;
/// Unconditional line threshold preserving existing >=500-line outline tests (#240).
#[cfg(feature = "code")]
pub(super) const OUTLINE_UNCONDITIONAL_LINES: usize = 500;
/// Most outline entries listed; past it the agent still has offset and limit.
#[cfg(feature = "code")]
pub(super) const OUTLINE_MAX: usize = 150;
/// Active step window for the Antigravity unchanged whole-file re-read guard (#569).
pub(super) const AGY_REREAD_WINDOW_STEPS: u64 = 20;
/// Files larger than this are skipped by the re-read hash cache so the hook stays sub-millisecond.
pub(super) const AGY_REREAD_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum cached file fingerprints retained per conversation.
pub(super) const AGY_REREAD_MAX_ENTRIES: usize = 128;
/// Maximum conversation cache files retained under `<state>/lean-read-cache/`.
pub(super) const AGY_REREAD_MAX_CONVS: usize = 64;
/// Expire idle conversation read caches after 24 hours.
pub(super) const AGY_REREAD_TTL_SECS: u64 = 24 * 3600;
/// A cached hash is reused without reading the file only when the file's mtime was at least this much older than the
/// moment of hashing: an edit after that moment then moves the mtime past it even on a 2 s (FAT) clock (#731).
/// On a network drive the mtime comes from the server: one whose clock runs more than this behind can still hide an edit.
const AGY_REREAD_RACY_NS: u64 = 2_000_000_000;

/// Extensions handled natively as binary/media by `Read` / `read_file` (never outline-blocked or re-read-blocked).
pub(super) const EXEMPT_READ_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg", "pdf", "ipynb", "mp4", "webm", "mov",
    "mp3", "wav", "ogg", "flac", "zip", "gz", "tar", "wasm", "exe", "dll", "so", "dylib", "db",
    "sqlite", "sqlite3", "bin",
];

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct AgyReadCache {
    last_step: u64,
    entries: BTreeMap<String, AgyReadEntry>,
}

const AGY_READ_ENTRY_VERSION: u8 = 2;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct AgyReadSlice {
    step: u64,
    start_line: u64,
    end_line: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct AgyReadEntry {
    step: u64,
    size: u64,
    mtime_ns: u64,
    content_hash: String,
    /// Wall clock when `content_hash` was computed (Unix ns); 0 in caches written before #731, which are never trusted.
    #[serde(default)]
    hashed_ns: u64,
    /// Coverage schema version; entries written before truncation-aware default reads (< 2) are discarded on read.
    #[serde(default)]
    coverage_version: u8,
    #[serde(default)]
    whole_read: bool,
    #[serde(default)]
    slices: Vec<AgyReadSlice>,
}

/// The raw tool input of a hook event (`Null` when absent).
pub(crate) fn tool_input_value(event: &Value) -> &Value {
    event
        .get("tool_input")
        .or_else(|| event.get("toolInput"))
        .or_else(|| event.get("toolCall").and_then(|tc| tc.get("args")))
        .unwrap_or(&Value::Null)
}

pub(crate) fn tool_input_object(event: &Value) -> Option<&serde_json::Map<String, Value>> {
    tool_input_value(event).as_object()
}

/// A cwd written the Windows way: `C:\`, `C:/`, a UNC path, or `//wsl.localhost/` and `//wsl$/` (#349).
pub(super) fn is_windows_cwd(cwd: &str) -> bool {
    let b = cwd.as_bytes();
    let drive = b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b.get(2).is_none_or(|c| matches!(c, b'\\' | b'/'));
    drive
        || cwd.starts_with(r"\\")
        || ["//wsl.localhost/", "//wsl$/"]
            .iter()
            .any(|p| cwd.len() >= p.len() && cwd[..p.len()].eq_ignore_ascii_case(p))
}

/// The working directory of a hook event: `cwd`, `workspaceRoot`, then the first of `workspacePaths`.
pub(crate) fn event_cwd_str(event: &Value) -> Option<&str> {
    ["cwd", "workspaceRoot"]
        .into_iter()
        .filter_map(|k| event[k].as_str())
        .find(|s| !s.is_empty())
        .or_else(|| {
            event["workspacePaths"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

pub(crate) fn event_cwd(event: &Value) -> Option<&Path> {
    event_cwd_str(event).map(Path::new)
}

pub(super) fn is_agy_read_tool(tool: &str) -> bool {
    tool.eq_ignore_ascii_case("read_file") || tool.eq_ignore_ascii_case("view_file")
}

pub(super) fn is_agy_edit_tool(tool: &str) -> bool {
    AGY_EDIT_TOOLS
        .iter()
        .any(|known| tool.eq_ignore_ascii_case(known))
}

#[cfg(feature = "code")]
pub(crate) fn has_slice_args(input: &serde_json::Map<String, Value>) -> bool {
    [
        "offset",
        "limit",
        "StartLine",
        "EndLine",
        "ByteOffset",
        "start_line",
        "end_line",
    ]
    .iter()
    .any(|k| input.get(*k).is_some_and(|v| !v.is_null()))
}

pub(crate) fn extract_path_arg(
    event: &Value,
    input: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<(String, PathBuf)> {
    let raw = keys
        .iter()
        .filter_map(|k| input.get(*k).and_then(Value::as_str))
        .find(|s| !s.is_empty())?;
    let p = Path::new(raw);
    let resolved = if p.is_relative()
        && let Some(cwd) = event_cwd(event)
    {
        cwd.join(p)
    } else {
        p.to_path_buf()
    };
    Some((raw.to_string(), resolved))
}

pub(super) fn is_exempt_read_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    EXEMPT_READ_EXTENSIONS.contains(&ext.as_str())
}

pub(super) fn conversation_key(event: &Value) -> Option<&str> {
    ["conversationId", "sessionId", "session_id"]
        .iter()
        .filter_map(|k| event[*k].as_str())
        .find(|s| !s.is_empty())
}

pub(super) fn canonical_path_hash(path: &Path) -> Option<String> {
    let canon = fs::canonicalize(path).ok().or_else(|| {
        let parent = fs::canonicalize(path.parent()?).ok()?;
        Some(parent.join(path.file_name()?))
    })?;
    let normalized = canon.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    let normalized = normalized.to_ascii_lowercase();
    Some(footnote_core::hash(normalized.as_bytes()))
}

pub(super) fn reread_cache_file(state: &Path, conv_id: &str) -> PathBuf {
    let conv_hash = footnote_core::hash(conv_id.as_bytes());
    state
        .join("lean-read-cache")
        .join(format!("{}.json", &conv_hash[..16]))
}

pub(super) fn lock_reread_cache(dir: &Path, path: &Path) -> Option<RunFileLock> {
    crate::state::ensure_private_dir(dir).ok()?;
    lock_run_file_exclusive(&path.with_extension("lock"))
}

pub(super) fn save_reread_cache(dir: &Path, path: &Path, cache: &mut AgyReadCache) {
    if cache.entries.len() > AGY_REREAD_MAX_ENTRIES {
        let mut by_step: Vec<(u64, String)> = cache
            .entries
            .iter()
            .map(|(k, v)| (v.step, k.clone()))
            .collect();
        by_step.sort_by_key(|(step, _)| *step);
        let drop_n = cache.entries.len().saturating_sub(AGY_REREAD_MAX_ENTRIES);
        for (_, key) in by_step.into_iter().take(drop_n) {
            cache.entries.remove(&key);
        }
    }
    let Ok(body) = serde_json::to_string(cache) else {
        return;
    };
    if crate::atomic::write_bytes_atomic(path, body.as_bytes()).is_ok() {
        prune_reread_cache_dir(dir);
    }
}

pub(super) fn prune_reread_cache_dir(dir: &Path) {
    prune_dir_ttl_and_count(
        dir,
        &["json"],
        "json",
        AGY_REREAD_TTL_SECS,
        AGY_REREAD_MAX_CONVS,
    );
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = ttl_cutoff(AGY_REREAD_TTL_SECS);
    for entry in entries.flatten() {
        let lock_path = entry.path();
        if lock_path.extension().and_then(|e| e.to_str()) != Some("lock")
            || entry_mtime(&entry) >= cutoff
            || lock_path.with_extension("json").exists()
        {
            continue;
        }
        if let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            && file.try_lock().is_ok()
        {
            let _ = fs::remove_file(&lock_path);
            drop(file);
        }
    }
}

/// Extract `(start_line, end_line)` for slice reads, `Ok(None)` for whole-file reads,
/// or `Err(())` for unsupported slice modes (e.g. `ByteOffset` or invalid bounds) that should fail open.
pub(super) fn extract_slice_range(
    input: &serde_json::Map<String, Value>,
) -> std::result::Result<Option<(u64, u64)>, ()> {
    if input.get("ByteOffset").is_some_and(|v| !v.is_null()) {
        return Err(());
    }
    let start_val = input
        .get("StartLine")
        .or_else(|| input.get("start_line"))
        .filter(|v| !v.is_null());
    let end_val = input
        .get("EndLine")
        .or_else(|| input.get("end_line"))
        .filter(|v| !v.is_null());
    if start_val.is_some() || end_val.is_some() {
        let start = match start_val {
            Some(v) => v.as_u64().ok_or(())?,
            None => 1,
        };
        let end = match end_val {
            Some(v) => v.as_u64().ok_or(())?,
            None => u64::MAX,
        };
        if start == 0 || end < start {
            return Err(());
        }
        return Ok(Some((start, end)));
    }
    let offset_val = input.get("offset").filter(|v| !v.is_null());
    let limit_val = input.get("limit").filter(|v| !v.is_null());
    if offset_val.is_some() || limit_val.is_some() {
        let start = match offset_val {
            Some(v) => v.as_u64().ok_or(())?,
            None => 1,
        };
        let end = match limit_val {
            Some(v) => {
                let lim = v.as_u64().ok_or(())?;
                if lim == 0 {
                    return Err(());
                }
                start.saturating_add(lim.saturating_sub(1))
            }
            None => u64::MAX,
        };
        if start == 0 || end < start {
            return Err(());
        }
        return Ok(Some((start, end)));
    }
    Ok(None)
}

/// Unchanged whole-file and slice re-read guard for Antigravity (#569, #669).
///
/// Denies an identical repeat read (whole-file, identical slice, or sub-slice of an already-read
/// unchanged range) within `AGY_REREAD_WINDOW_STEPS` when `(canonical_path, size, mtime, sha256)`
/// matches. Always fails open on `ByteOffset`, images/binaries, edits, file changes, expired step
/// windows, missing metadata, or I/O errors.
pub(super) fn agy_reread_check_and_record(
    event: &Value,
    input: &serde_json::Map<String, Value>,
) -> Option<String> {
    let state = crate::state::state_dir().ok()?;
    agy_reread_check_and_record_in(event, input, &state)
}

pub(super) fn agy_reread_check_and_record_in(
    event: &Value,
    input: &serde_json::Map<String, Value>,
    state: &Path,
) -> Option<String> {
    let Ok(slice_range) = extract_slice_range(input) else {
        return None;
    };
    let conv_id = conversation_key(event)?;
    let (display_path, file) =
        extract_path_arg(event, input, &["Path", "path", "file_path", "AbsolutePath"])?;
    if is_exempt_read_extension(&file) {
        return None;
    }
    let meta = fs::metadata(&file).ok().filter(fs::Metadata::is_file)?;
    let size = meta.len();
    if size > AGY_REREAD_MAX_BYTES {
        return None;
    }
    // Antigravity's default `read_file` window truncates at 46,080 bytes or 800 lines.
    // Skip caching byte-truncated default reads so unseen ranges are never blocked.
    const AGY_DEFAULT_READ_MAX_LINES: usize = 800;
    const AGY_DEFAULT_READ_MAX_BYTES: u64 = 46_080;
    if slice_range.is_none() && size > AGY_DEFAULT_READ_MAX_BYTES {
        return None;
    }
    let mtime_ns = u64::try_from(
        meta.modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
    .ok()?;
    let path_key = canonical_path_hash(&file)?;
    let cache_path = reread_cache_file(state, conv_id);
    let cache_dir = cache_path.parent()?;
    let _lock = lock_reread_cache(cache_dir, &cache_path)?;
    let mut cache: AgyReadCache = load_json_or_default(&cache_path);
    // Drop entries persisted under older coverage schemas so pre-upgrade `whole_read: true`
    // flags (including truncated default reads) are never trusted.
    cache
        .entries
        .retain(|_, entry| entry.coverage_version >= AGY_READ_ENTRY_VERSION);
    // Reuse the stored hash only when the stamp matches and the mtime was already old when it was hashed (the racy-git
    // rule): a same-size edit inside the mtime's clock tick would otherwise be called unchanged (#731).
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .unwrap_or(0);
    let trusted = cache.entries.get(&path_key).filter(|prev| {
        prev.size == size
            && prev.mtime_ns == mtime_ns
            && mtime_ns.saturating_add(AGY_REREAD_RACY_NS) < prev.hashed_ns
            && (slice_range.is_some() || prev.whole_read)
    });
    let (content_hash, hashed_ns, effective_slice) = match trusted {
        Some(prev) => (prev.content_hash.clone(), prev.hashed_ns, slice_range),
        None => {
            let bytes = fs::read(&file).ok()?;
            if bytes[..bytes.len().min(8192)].contains(&0) {
                return None;
            }
            let effective_slice = if slice_range.is_none() {
                let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
                let truncated = newlines > AGY_DEFAULT_READ_MAX_LINES
                    || (newlines == AGY_DEFAULT_READ_MAX_LINES && !bytes.ends_with(b"\n"));
                truncated.then_some((1, AGY_DEFAULT_READ_MAX_LINES as u64))
            } else {
                slice_range
            };
            (footnote_core::hash(&bytes), now_ns, effective_slice)
        }
    };
    let current_step = event["stepIdx"]
        .as_u64()
        .unwrap_or_else(|| cache.last_step.saturating_add(1));

    if let Some(prev) = cache.entries.get_mut(&path_key)
        && prev.size == size
        && prev.mtime_ns == mtime_ns
        && prev.content_hash == content_hash
    {
        prev.hashed_ns = hashed_ns;
        match effective_slice {
            None => {
                if prev.whole_read
                    && current_step >= prev.step
                    && current_step - prev.step <= AGY_REREAD_WINDOW_STEPS
                {
                    let prev_step = prev.step;
                    cache.last_step = cache.last_step.max(current_step);
                    save_reread_cache(cache_dir, &cache_path, &mut cache);
                    return Some(format!(
                        "{display_path} is unchanged since step {prev_step} (same size and content hash). \
                         Reuse the earlier read from context, or pass StartLine and EndLine for a specific range."
                    ));
                }
                prev.whole_read = true;
                prev.step = current_step;
            }
            Some((req_start, req_end)) => {
                if prev.whole_read
                    && current_step >= prev.step
                    && current_step - prev.step <= AGY_REREAD_WINDOW_STEPS
                {
                    let prev_step = prev.step;
                    cache.last_step = cache.last_step.max(current_step);
                    save_reread_cache(cache_dir, &cache_path, &mut cache);
                    return Some(format!(
                        "{display_path} (lines {req_start}-{req_end}) is unchanged since whole-file read at step {prev_step} \
                         (same size and content hash). Reuse the earlier read from context."
                    ));
                }
                if let Some(cov) = prev.slices.iter().find(|s| {
                    s.start_line <= req_start
                        && req_end <= s.end_line
                        && current_step >= s.step
                        && current_step - s.step <= AGY_REREAD_WINDOW_STEPS
                }) {
                    let cov_step = cov.step;
                    let cov_start = cov.start_line;
                    let cov_end = cov.end_line;
                    cache.last_step = cache.last_step.max(current_step);
                    save_reread_cache(cache_dir, &cache_path, &mut cache);
                    return Some(format!(
                        "{display_path} (lines {req_start}-{req_end}) is unchanged since step {cov_step} \
                         (covered by lines {cov_start}-{cov_end}). Reuse the earlier read from context."
                    ));
                }
                prev.slices.retain(|s| {
                    current_step >= s.step && current_step - s.step <= AGY_REREAD_WINDOW_STEPS
                });
                if prev.slices.len() >= 16 {
                    prev.slices.remove(0);
                }
                prev.slices.push(AgyReadSlice {
                    step: current_step,
                    start_line: req_start,
                    end_line: req_end,
                });
            }
        }
        cache.last_step = cache.last_step.max(current_step);
        save_reread_cache(cache_dir, &cache_path, &mut cache);
        return None;
    }

    cache.last_step = cache.last_step.max(current_step);
    cache.entries.insert(
        path_key,
        AgyReadEntry {
            step: current_step,
            size,
            mtime_ns,
            content_hash,
            hashed_ns,
            coverage_version: AGY_READ_ENTRY_VERSION,
            whole_read: effective_slice.is_none(),
            slices: effective_slice
                .map(|(start_line, end_line)| {
                    vec![AgyReadSlice {
                        step: current_step,
                        start_line,
                        end_line,
                    }]
                })
                .unwrap_or_default(),
        },
    );
    save_reread_cache(cache_dir, &cache_path, &mut cache);
    None
}

/// Immediately invalidate a file's cached read fingerprint when Antigravity edits or writes it (#569).
pub(super) fn agy_reread_invalidate_in(
    state: Option<&Path>,
    event: &Value,
    input: &serde_json::Map<String, Value>,
) {
    let Some(conv_id) = conversation_key(event) else {
        return;
    };
    let Some((_, file)) = extract_path_arg(
        event,
        input,
        &["Path", "path", "TargetFile", "file_path", "AbsolutePath"],
    ) else {
        return;
    };
    let Some(path_key) = canonical_path_hash(&file) else {
        return;
    };
    let owned_state;
    let state = match state {
        Some(s) => s,
        None => {
            let Ok(s) = crate::state::state_dir() else {
                return;
            };
            owned_state = s;
            &owned_state
        }
    };
    let cache_path = reread_cache_file(state, conv_id);
    let Some(cache_dir) = cache_path.parent() else {
        return;
    };
    let Some(_lock) = lock_reread_cache(cache_dir, &cache_path) else {
        return;
    };
    if !cache_path.exists() {
        return;
    }
    let mut cache: AgyReadCache = load_json_or_default(&cache_path);
    // Drop entries persisted under older coverage schemas so pre-upgrade `whole_read: true`
    // flags (including truncated default reads) are never trusted.
    cache
        .entries
        .retain(|_, entry| entry.coverage_version >= AGY_READ_ENTRY_VERSION);
    let removed = cache.entries.remove(&path_key).is_some();
    if let Some(step) = event["stepIdx"].as_u64() {
        cache.last_step = cache.last_step.max(step);
    }
    if removed {
        save_reread_cache(cache_dir, &cache_path, &mut cache);
    }
}

/// Advance the fallback step counter on intervening Antigravity tool calls when `stepIdx` is omitted.
pub(super) fn agy_reread_note_step_in(state: Option<&Path>, event: &Value) {
    if event["stepIdx"].as_u64().is_some() {
        return;
    }
    let Some(conv_id) = conversation_key(event) else {
        return;
    };
    let owned_state;
    let state = match state {
        Some(s) => s,
        None => {
            let Ok(s) = crate::state::state_dir() else {
                return;
            };
            owned_state = s;
            &owned_state
        }
    };
    let cache_path = reread_cache_file(state, conv_id);
    let Some(cache_dir) = cache_path.parent() else {
        return;
    };
    let Some(_lock) = lock_reread_cache(cache_dir, &cache_path) else {
        return;
    };
    if !cache_path.exists() {
        return;
    }
    let mut cache: AgyReadCache = load_json_or_default(&cache_path);
    // Drop entries persisted under older coverage schemas so pre-upgrade `whole_read: true`
    // flags (including truncated default reads) are never trusted.
    cache
        .entries
        .retain(|_, entry| entry.coverage_version >= AGY_READ_ENTRY_VERSION);
    cache.last_step = cache.last_step.saturating_add(1);
    save_reread_cache(cache_dir, &cache_path, &mut cache);
}

#[cfg(feature = "code")]
pub(super) fn candidate_workspace_roots(event: &Value) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |p: &Path| {
        if !roots.iter().any(|existing| existing == p) {
            roots.push(p.to_path_buf());
        }
    };
    for key in ["cwd", "workspaceRoot"] {
        if let Some(s) = event[key].as_str().filter(|s| !s.is_empty()) {
            push(Path::new(s));
        }
    }
    if let Some(arr) = event["workspacePaths"].as_array() {
        for item in arr {
            if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                push(Path::new(s));
            }
        }
    }
    roots
}

#[cfg(feature = "code")]
fn resolve_code_db_maybe_in(state: Option<&Path>, root: &Path) -> Result<PathBuf> {
    match state {
        Some(s) => crate::app::resolve_code_db_in(s, root),
        None => crate::app::resolve_code_db(root),
    }
}

#[cfg(feature = "code")]
pub(super) fn find_indexed_root_for_file_in(
    state: Option<&Path>,
    event: &Value,
    file: &Path,
) -> Option<(PathBuf, PathBuf, String)> {
    let canon_file = fs::canonicalize(file).ok()?;
    for root in candidate_workspace_roots(event) {
        if let Ok(canon_root) = fs::canonicalize(&root)
            && let Ok(rel) = canon_file.strip_prefix(&canon_root)
            && let Ok(db) = resolve_code_db_maybe_in(state, &root)
            && db.exists()
        {
            return Some((db, canon_root, rel.to_string_lossy().replace('\\', "/")));
        }
    }
    let mut cur = canon_file.parent();
    for _ in 0..8 {
        let Some(dir) = cur else { break };
        if let Ok(db) = resolve_code_db_maybe_in(state, dir)
            && db.exists()
            && let Ok(rel) = canon_file.strip_prefix(dir)
        {
            return Some((
                db,
                dir.to_path_buf(),
                rel.to_string_lossy().replace('\\', "/"),
            ));
        }
        cur = dir.parent();
    }
    None
}

#[cfg(feature = "code")]
pub(super) fn agy_grep_guidance_in(state: Option<&Path>, event: &Value) -> Option<String> {
    let has_index = candidate_workspace_roots(event)
        .into_iter()
        .any(|root| resolve_code_db_maybe_in(state, &root).is_ok_and(|db| db.exists()));
    has_index.then(|| {
        "Footnote Code index is available for this workspace; prefer `footnote_code` (op: \"symbol\" / \"read\") \
         or `footnote grep` for symbol-aware matches."
            .to_string()
    })
}

/// Graph-first reads (#240, #65): a whole-file Claude Code `Read` or Antigravity `read_file`/`view_file` of a large file
/// the code graph indexed gets the file's outline instead, so the agent reads only the part it needs. Anything else
/// (a slice, a small or unindexed file) passes through.
#[cfg(feature = "code")]
pub(super) fn format_outline_symbols(symbols: &[Value]) -> Option<String> {
    const OUTLINE_DENY_MAX_BYTES: usize = 1_400;
    let filtered: Vec<&Value> = symbols
        .iter()
        .filter(|s| {
            let name = s["name"].as_str().unwrap_or_default().trim();
            let kind = s["kind"].as_str().unwrap_or_default();
            !name.is_empty() && kind != "other"
        })
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let footer_len = |kept_count: usize| -> usize {
        if filtered.len() > kept_count {
            format!("\n... {} more symbols", filtered.len() - kept_count).len()
        } else {
            0
        }
    };
    let mut list: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    for s in filtered.iter().take(OUTLINE_MAX) {
        let mut entry = format!(
            "{}-{} {} {}",
            s["lines"][0],
            s["lines"][1],
            s["kind"].as_str().unwrap_or_default(),
            s["name"].as_str().unwrap_or_default()
        );
        if list.is_empty() {
            let max_first = OUTLINE_DENY_MAX_BYTES.saturating_sub(footer_len(1));
            if entry.len() > max_first {
                let keep = entry.floor_char_boundary(max_first.saturating_sub(3));
                entry = format!("{}...", &entry[..keep]);
                if entry.len() > max_first {
                    entry.truncate(entry.floor_char_boundary(max_first));
                }
            }
            used_bytes = entry.len();
            list.push(entry);
            continue;
        }
        let next_count = list.len() + 1;
        let need = 1 + entry.len();
        if used_bytes + need + footer_len(next_count) > OUTLINE_DENY_MAX_BYTES {
            break;
        }
        used_bytes += need;
        list.push(entry);
    }
    if filtered.len() > list.len() {
        list.push(format!("... {} more symbols", filtered.len() - list.len()));
    }
    Some(list.join("\n"))
}

#[cfg(all(feature = "code", test))]
pub(super) fn outline_instead(event: &Value, agent: &str) -> Option<String> {
    outline_instead_in(None, event, agent)
}

#[cfg(feature = "code")]
pub(super) fn outline_instead_in(
    state: Option<&Path>,
    event: &Value,
    agent: &str,
) -> Option<String> {
    let input = tool_input_object(event)?;
    if has_slice_args(input) {
        return None;
    }
    let (_, file) = extract_path_arg(event, input, &["file_path", "Path", "path", "AbsolutePath"])?;
    if is_exempt_read_extension(&file) {
        return None;
    }
    let meta = fs::metadata(&file).ok().filter(fs::Metadata::is_file)?;
    // Every eligible shape needs at least `OUTLINE_LINES` newlines, so a file with fewer bytes than that cannot qualify:
    // skip the whole-file read on small files (#612).
    if meta.len() > AGY_REREAD_MAX_BYTES || meta.len() < OUTLINE_LINES as u64 {
        return None;
    }
    // Check whether the file belongs to an indexed root before reading the whole file.
    let (db, repo_root, rel) = find_indexed_root_for_file_in(state, event, &file)?;
    let lines = fs::read(&file)
        .ok()?
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let is_md = file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"));
    // Antigravity locally allowlists `read_file` (~7ms, zero cloud safety review), so only block
    // >=500L code files or >=300L Markdown docs there; keep >=200L/6KB outline-first for other agents.
    let eligible = if agent == "antigravity" {
        lines >= OUTLINE_UNCONDITIONAL_LINES
            || (is_md && lines >= 300 && meta.len() >= OUTLINE_MIN_BYTES)
    } else {
        lines >= OUTLINE_UNCONDITIONAL_LINES
            || (lines >= OUTLINE_LINES && meta.len() >= OUTLINE_MIN_BYTES)
    };
    if !eligible {
        return None;
    }
    let formatted = if let Ok(v) = footnote_code::outline(&db, &rel)
        && let Some(symbols) = v["symbols"].as_array().filter(|s| !s.is_empty())
    {
        format_outline_symbols(symbols)?
    } else if is_md
        && lines >= 300
        && meta.len() >= OUTLINE_MIN_BYTES
        && let Some(headings) = footnote_code::markdown_outline_lines(&repo_root, &rel, OUTLINE_MAX)
    {
        let md_syms: Vec<Value> = headings
            .into_iter()
            .map(|(s, e, name)| json!({"lines": [s, e], "kind": "heading", "name": name}))
            .collect();
        format_outline_symbols(&md_syms)?
    } else {
        return None;
    };
    let hint = if agent == "antigravity" {
        "Read it again with StartLine and EndLine for the part you need (e.g. StartLine: 1, EndLine: 200)."
    } else {
        "Read it again with offset and limit for the part you need (limit 2000 reads it whole)."
    };
    Some(format!(
        "{rel} has {lines} lines, so Footnote gives its outline first (lines, kind, name):\n{formatted}\n{hint} Or batch slices via footnote_code(op=\"read\", target=[\"path:a-b\",...])."
    ))
}

pub(super) fn looks_like_agy_raw(raw: &str) -> bool {
    crate::usage::looks_like_agy_raw(raw)
}

/// Standalone `footnote hook lean` entrypoint: fast, SQLite-free PreToolUse command rewriter.
/// Never fails closed against the user's shell; any parse or I/O error passes through silently
/// (or emits `{"decision":"allow"}` for Antigravity, which treats empty stdout as denial).
pub fn run_lean_hook() {
    const MAX_HOOK_EVENT: u64 = 2 * 1024 * 1024;
    let state = crate::state::state_dir().ok();
    let allowed = |key: &str| {
        let full = format!("usage.{key}");
        match state.as_deref() {
            Some(state) => footnote_core::config::policy_bool_switch(state, &full, true),
            None => footnote_core::config::policy_arc().is_ok_and(|p| {
                p.get(&full)
                    .is_none_or(|locked| locked["value"].as_bool().unwrap_or(false))
            }),
        }
    };
    let log = |agent, tool, program, decision: &HookDecision| {
        if allowed("lean_log")
            && let Some(state) = &state
        {
            log_hook_decision(state, agent, tool, program, decision);
        }
    };

    let mut raw = String::new();
    if std::io::stdin()
        .take(MAX_HOOK_EVENT + 1)
        .read_to_string(&mut raw)
        .is_err()
    {
        log("unknown", "", None, &HookDecision::Error("read-error"));
        if looks_like_agy_raw(&raw) {
            println!("{{\"decision\":\"allow\"}}");
        }
        return;
    }
    if raw.len() as u64 > MAX_HOOK_EVENT {
        log("unknown", "", None, &HookDecision::Error("too-large"));
        if looks_like_agy_raw(&raw) {
            println!("{{\"decision\":\"allow\"}}");
        }
        return;
    }
    let event = match serde_json::from_str::<Value>(&raw) {
        Ok(event) if event.is_object() => event,
        _ => {
            log("unknown", "", None, &HookDecision::Error("invalid-event"));
            if looks_like_agy_raw(&raw) {
                println!("{{\"decision\":\"allow\"}}");
            }
            return;
        }
    };
    let (agent, tool) = hook_agent_tool(&event);
    let (decision, program) = if allowed("lean_enabled") {
        hook_decision_in(state.as_deref(), &event, agent, tool)
    } else {
        (HookDecision::Pass("disabled"), None)
    };
    log(agent, tool, program, &decision);

    if let HookDecision::Rewrite(out) | HookDecision::Redirect(out) = decision {
        println!("{out}");
    } else if agent == "antigravity" {
        // Antigravity PreToolUse requires an explicit `decision`; `{}` denies the tool call.
        println!("{{\"decision\":\"allow\"}}");
    }
}

/// Advisory lock guard for `src/run` state and log files.
pub(super) use crate::atomic::FileLock as RunFileLock;

/// [`crate::atomic::lock_file_exclusive`], or `None` when the lock cannot be taken.
pub(super) fn lock_run_file_exclusive(lock_path: &Path) -> Option<RunFileLock> {
    crate::atomic::lock_file_exclusive(lock_path).ok()
}

/// Ensures `path`'s parent directory exists privately and exclusively locks `path` with a `.lock` extension.
pub(super) fn lock_run_state_file(path: &Path) -> Option<RunFileLock> {
    if let Some(parent) = path.parent() {
        crate::state::ensure_private_dir(parent).ok()?;
    }
    lock_run_file_exclusive(&path.with_extension("lock"))
}

pub(crate) const LEAN_HOOK_LOG: &str = "lean-hooks.jsonl";

const OUTLINE_REDIRECT: &str = "outline_redirect";

/// Record one outline redirect in `usage/lean.jsonl`; the caller checks `usage.lean_log`. The time is `at_ms`, not `t`:
/// `lean_ledger` counts every dated row that is not a shell run as a trimmed search call. Best effort.
fn log_outline_redirect(state: &Path, agent: &str) {
    let row = json!({
        "at_ms": footnote_core::audit::now_ms(),
        "tool": "hook",
        "agent": agent,
        "outcome": OUTLINE_REDIRECT,
    });
    // lint-ignore: let-underscore-write - best-effort telemetry row; hooks never fail or emit stderr for logging
    let _ = footnote_core::state::append_line_capped(
        &state.join("usage").join("lean.jsonl"),
        &row.to_string(),
        footnote_core::state::LOG_CAP,
    );
}

pub(super) fn log_hook_decision(
    state: &Path,
    agent: &str,
    tool: &str,
    program: Option<&str>,
    decision: &HookDecision,
) {
    // Tool names can come from plugins. Persist only the fixed vocabulary.
    let tool = SHELL_TOOLS
        .iter()
        .copied()
        .chain(["read", "read_file", "view_file", "grep_search"])
        .chain(AGY_EDIT_TOOLS.iter().copied())
        .chain(OTHER_EDIT_TOOLS.iter().copied())
        .find(|known| tool.eq_ignore_ascii_case(known))
        .unwrap_or("other");
    let (decision, reason) = match decision {
        HookDecision::Rewrite(_) => ("rewrite", None),
        // Still a `rewrite`, so `footnote gain` counts the call as before; the reason tells it apart.
        HookDecision::Redirect(_) => {
            log_outline_redirect(state, agent);
            ("rewrite", Some(OUTLINE_REDIRECT))
        }
        HookDecision::Pass(reason) => ("pass", Some(*reason)),
        HookDecision::Error(reason) => ("error", Some(*reason)),
    };
    let row = json!({
        "t": footnote_core::audit::now_ms(),
        "agent": agent, "tool": tool, "program": program,
        "decision": decision, "reason": reason,
    });
    // lint-ignore: let-underscore-write - best-effort telemetry row; hooks never fail or emit stderr for logging
    let _ = footnote_core::state::append_line_capped(
        &state.join("usage").join(LEAN_HOOK_LOG),
        &row.to_string(),
        footnote_core::state::LOG_CAP,
    );
}

#[cfg(test)]
#[allow(clippy::duplicate_mod)]
#[path = "../../tests/support/skip.rs"]
mod test_skip;

#[cfg(test)]
mod w4a_hook_tests {
    use super::*;

    #[test]
    fn log_hook_decision_caps_file_even_when_rename_is_blocked() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let usage_dir = state.join("usage");
        fs::create_dir_all(&usage_dir).unwrap();
        let log_path = usage_dir.join(LEAN_HOOK_LOG);
        let initial = vec![b'x'; footnote_core::state::LOG_CAP as usize + 64];
        fs::write(&log_path, &initial).unwrap();

        // Create a directory at `.jsonl.old` so `fs::rename` fails cleanly across platforms.
        fs::create_dir_all(log_path.with_extension("jsonl.old")).unwrap();
        log_hook_decision(
            state,
            "claude-code",
            "Bash",
            Some("cargo"),
            &HookDecision::Pass("not-covered"),
        );

        let len = fs::metadata(&log_path).unwrap().len();
        assert_eq!(
            len,
            initial.len() as u64,
            "lean-hooks.jsonl should stop appending when rotation fails, got {len}"
        );
    }

    #[test]
    fn log_hook_decision_refuses_links() {
        let decision = HookDecision::Pass("not-covered");

        // Linked `usage` directory: target directory must remain empty.
        let t = tempfile::tempdir().unwrap();
        let target_dir = t.path().join("target_dir");
        fs::create_dir(&target_dir).unwrap();
        let state_dir = t.path().join("state_dir");
        fs::create_dir(&state_dir).unwrap();
        let usage_link = state_dir.join("usage");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target_dir, &usage_link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&usage_link)
                .arg(&target_dir)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed: {status}");
        }
        log_hook_decision(&state_dir, "claude-code", "Bash", Some("cargo"), &decision);
        assert!(!target_dir.join(LEAN_HOOK_LOG).exists());

        // Linked `lean-hooks.jsonl` and linked `lean-hooks.jsonl.old`: target files must stay unchanged.
        let link_file = |src: &Path, dst: &Path| -> bool {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(src, dst).unwrap();
                true
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(src, dst).is_ok()
            }
        };

        let t2 = tempfile::tempdir().unwrap();
        let usage = t2.path().join("usage");
        fs::create_dir(&usage).unwrap();
        let target_file = t2.path().join("target.jsonl");
        fs::write(&target_file, "keep\n").unwrap();
        if link_file(&target_file, &usage.join(LEAN_HOOK_LOG)) {
            log_hook_decision(t2.path(), "claude-code", "Bash", Some("cargo"), &decision);
            assert_eq!(fs::read_to_string(&target_file).unwrap(), "keep\n");
        } else {
            test_skip::skip("OS did not grant file symlink permission");
        }

        let t3 = tempfile::tempdir().unwrap();
        let usage3 = t3.path().join("usage");
        fs::create_dir(&usage3).unwrap();
        let target_old = t3.path().join("target_old.jsonl");
        fs::write(&target_old, "keep-old\n").unwrap();
        let log3 = usage3.join(LEAN_HOOK_LOG);
        let initial = vec![b'x'; footnote_core::state::LOG_CAP as usize + 64];
        fs::write(&log3, &initial).unwrap();
        if link_file(&target_old, &log3.with_extension("jsonl.old")) {
            log_hook_decision(t3.path(), "claude-code", "Bash", Some("cargo"), &decision);
            assert_eq!(fs::read_to_string(&target_old).unwrap(), "keep-old\n");
            assert_eq!(fs::metadata(&log3).unwrap().len(), initial.len() as u64);
        } else {
            test_skip::skip("OS did not grant file symlink permission");
        }
    }

    /// #1070: an outline redirect is a deny on the wire, but Footnote's own telemetry tags it apart from errors.
    #[cfg(feature = "code")]
    #[test]
    fn outline_redirect_is_tagged_apart_from_errors() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let repo = t.path().join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let file = repo.join("big.rs");
        let body: String = (0..600).map(|i| format!("pub fn f{i}() {{}}\n")).collect();
        fs::write(&file, body).unwrap();
        footnote_code::index_fast(
            &repo,
            &resolve_code_db_maybe_in(Some(&state), &repo).unwrap(),
        )
        .unwrap();
        let event = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": {"file_path": file.to_string_lossy()}
        });
        let rows = |name: &str| -> Vec<Value> {
            fs::read_to_string(state.join("usage").join(name))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };

        // The memory hook's path: enforcement is unchanged, and the redirect is recorded.
        let out = pre_tool_use_hook_in(&state, &event).expect("outline-first still denies");
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        let lean = rows("lean.jsonl");
        assert_eq!(lean.len(), 1, "{lean:?}");
        assert_eq!(lean[0]["outcome"], "outline_redirect");
        assert_eq!(lean[0]["agent"], "claude-code");
        // `t` would make `lean_ledger` count the row as a trimmed search call.
        assert!(lean[0]["at_ms"].is_i64() && lean[0].get("t").is_none());

        // The `hook lean` path logs its decision.
        let (decision, program) = hook_decision_in(Some(&state), &event, "claude-code", "Read");
        log_hook_decision(&state, "claude-code", "Read", program, &decision);
        let hooks = rows(LEAN_HOOK_LOG);
        assert_eq!(hooks[0]["decision"], "rewrite", "{hooks:?}");
        assert_eq!(hooks[0]["reason"], "outline_redirect", "{hooks:?}");
        assert_eq!(rows("lean.jsonl").len(), 2);

        let agy = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "c",
            "workspacePaths": [repo.to_string_lossy()],
            "toolCall": {"name": "read_file", "args": {"Path": file.to_string_lossy()}}
        });
        let out = pre_tool_use_hook_in(&state, &agy).expect("Antigravity still denies");
        assert_eq!(out["decision"], "deny");
        let lean = rows("lean.jsonl");
        assert_eq!(lean[2]["agent"], "antigravity", "{lean:?}");
        assert_eq!(lean[2]["outcome"], "outline_redirect", "{lean:?}");

        fs::write(state.join("usage.json"), r#"{"lean_log":false}"#).unwrap();
        assert!(pre_tool_use_hook_in(&state, &event).is_some());
        assert_eq!(rows("lean.jsonl").len(), 3, "usage.lean_log=false");
    }

    #[test]
    fn prune_reread_cache_dir_removes_stale_lock_sidecars() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let stale_lock = dir.join("deadbeef00000001.lock");
        let f = fs::File::create(&stale_lock).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(1000))
            .unwrap();
        drop(f);

        let live_json = dir.join("livebeef00000002.json");
        fs::write(&live_json, b"{}").unwrap();
        let _live_guard = lock_reread_cache(dir, &live_json).unwrap();
        let live_lock = live_json.with_extension("lock");

        prune_reread_cache_dir(dir);
        assert!(!stale_lock.exists(), "stale .lock sidecar should be pruned");
        assert!(
            live_lock.exists(),
            "live held .lock sidecar must not be unlinked"
        );
    }

    #[test]
    fn pre_tool_use_hook_in_threads_state_into_agy_reread() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let sample = t.path().join("sample.rs");
        fs::write(&sample, "fn main() {}\n").unwrap();

        let event = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-w4a-06",
            "stepIdx": 1,
            "toolCall": {
                "name": "view_file",
                "args": {
                    "AbsolutePath": sample.to_string_lossy(),
                }
            }
        });
        assert!(pre_tool_use_hook_in(&state, &event).is_none());
        let cache_dir = state.join("lean-read-cache");
        assert!(
            cache_dir.exists() && fs::read_dir(&cache_dir).unwrap().next().is_some(),
            "pre_tool_use_hook_in must store agy reread cache inside the passed state dir"
        );
    }

    fn agy_view(path: &Path, step: u64) -> Value {
        json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-731-racy",
            "stepIdx": step,
            "toolCall": {"name": "view_file", "args": {"AbsolutePath": path.to_string_lossy()}}
        })
    }

    fn reread_check(state: &Path, path: &Path, step: u64) -> Option<String> {
        let event = agy_view(path, step);
        let input = tool_input_object(&event).unwrap().clone();
        agy_reread_check_and_record_in(&event, &input, state)
    }

    /// A same-size edit that keeps the recorded mtime (a coarse-clock filesystem, or an edit within one tick) is still
    /// seen: a fingerprint recorded while the mtime was that recent is hashed again, never trusted (#731).
    #[test]
    fn agy_reread_rehashes_a_same_size_same_mtime_edit_made_in_the_recorded_tick() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let file = t.path().join("racy.rs");
        fs::write(&file, "fn a() {}\n").unwrap();
        // An mtime ahead of the clock always counts as recent, however slowly this test runs.
        let mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let stamp = || {
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        };
        stamp();
        assert!(
            reread_check(&state, &file, 1).is_none(),
            "first read passes"
        );

        fs::write(&file, "fn b() {}\n").unwrap();
        stamp();
        assert!(
            reread_check(&state, &file, 2).is_none(),
            "a changed file must never be called unchanged"
        );
        assert!(
            reread_check(&state, &file, 3).is_some(),
            "a real repeat of the new content is still caught"
        );
    }

    /// An old file whose fingerprint is trusted is not read again: a same-size edit that also restores the old mtime goes
    /// unseen, which shows the cache hit skips the read and the hash (#731).
    #[test]
    fn agy_reread_cache_hit_on_an_old_file_skips_the_read() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let file = t.path().join("old.rs");
        fs::write(&file, "fn a() {}\n").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        let set_old = || {
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        set_old();
        assert!(reread_check(&state, &file, 1).is_none());

        fs::write(&file, "fn b() {}\n").unwrap();
        set_old();
        assert!(
            reread_check(&state, &file, 2).is_some(),
            "the trusted fingerprint is reused without reading the file"
        );
    }

    #[test]
    fn lean_enabled_in_fails_closed_on_policy_and_user_errors() {
        const CHILD: &str = "FOOTNOTE_RUN_HOOK_POLICY_FAIL_CLOSED_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().join("state");
            std::fs::create_dir_all(&state).unwrap();
            let policy = t.path().join("policy.json");
            // SAFETY: isolated child process with no concurrent env readers.
            unsafe { std::env::set_var("FOOTNOTE_POLICY_FILE", &policy) };

            std::fs::write(&policy, "{}").unwrap();
            assert!(lean_enabled_in(&state));

            std::fs::write(
                &policy,
                r#"{"options":{"usage.lean_enabled":{"value":false}}}"#,
            )
            .unwrap();
            std::fs::write(state.join("usage.json"), "{broken").unwrap();
            assert!(!lean_enabled_in(&state));

            std::fs::remove_file(state.join("usage.json")).unwrap();
            std::fs::write(&policy, "{bad").unwrap();
            assert!(!lean_enabled_in(&state));

            std::fs::write(&policy, "{}").unwrap();
            std::fs::write(state.join("usage.json"), "{broken").unwrap();
            assert!(!lean_enabled_in(&state));
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "run::hook::w4a_hook_tests::lean_enabled_in_fails_closed_on_policy_and_user_errors",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    fn agy_reread_does_not_mark_truncated_default_read_as_whole_file() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        fs::create_dir_all(&state).unwrap();

        // >800 lines, <= 46,080 bytes: default read covers lines 1..800 only.
        let long_file = t.path().join("long.rs");
        let content: String = (1..=900).map(|i| format!("let x{i} = {i};\n")).collect();
        assert!(content.len() <= 46_080);
        fs::write(&long_file, content).unwrap();

        let call = |step: u64, start: Option<u64>, end: Option<u64>| {
            let mut args = serde_json::Map::new();
            args.insert("Path".into(), json!(long_file.to_string_lossy()));
            if let Some(s) = start {
                args.insert("StartLine".into(), json!(s));
            }
            if let Some(e) = end {
                args.insert("EndLine".into(), json!(e));
            }
            let event = json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-truncated-default",
                "stepIdx": step,
                "toolCall": {"name": "read_file", "args": args}
            });
            let input = tool_input_object(&event).unwrap().clone();
            agy_reread_check_and_record_in(&event, &input, &state)
        };

        assert!(
            call(1, None, None).is_none(),
            "initial default read allowed"
        );
        assert!(
            call(2, Some(801), Some(900)).is_none(),
            "unseen range past line 800 must stay allowed"
        );
        assert!(
            call(3, Some(1), Some(800)).is_some(),
            "already-read initial slice 1..800 still deduplicates"
        );
        assert!(
            call(4, None, None).is_some(),
            "repeating truncated default read still deduplicates"
        );

        // >46,080 bytes, <= 800 lines: default read is byte-truncated so caching is skipped.
        let wide_file = t.path().join("wide.txt");
        let wide_line = "a".repeat(200);
        let wide_content: String = (0..250).map(|_| format!("{wide_line}\n")).collect();
        assert!(wide_content.len() > 46_080);
        fs::write(&wide_file, wide_content).unwrap();
        let wide_ev = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-truncated-default",
            "stepIdx": 5,
            "toolCall": {"name": "read_file", "args": {"Path": wide_file.to_string_lossy()}}
        });
        let wide_input = tool_input_object(&wide_ev).unwrap().clone();
        assert!(agy_reread_check_and_record_in(&wide_ev, &wide_input, &state).is_none());
        let wide_slice = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-truncated-default",
            "stepIdx": 6,
            "toolCall": {"name": "read_file", "args": {"Path": wide_file.to_string_lossy(), "StartLine": 200, "EndLine": 250}}
        });
        let wide_slice_input = tool_input_object(&wide_slice).unwrap().clone();
        assert!(agy_reread_check_and_record_in(&wide_slice, &wide_slice_input, &state).is_none());
    }

    #[test]
    fn agy_reread_discards_legacy_persisted_whole_read_entries() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        fs::create_dir_all(&state).unwrap();

        let long_file = t.path().join("long.rs");
        let content: String = (1..=900).map(|i| format!("let x{i} = {i};\n")).collect();
        fs::write(&long_file, &content).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&long_file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let meta = fs::metadata(&long_file).unwrap();
        let mtime_ns = u64::try_from(
            meta.modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let path_key = canonical_path_hash(&long_file).unwrap();
        let conv_id = "conv-legacy-whole-read";
        let cache_path = reread_cache_file(&state, conv_id);
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        // Legacy persisted schema (no `coverage_version`) claiming `whole_read: true`.
        let legacy = json!({
            "last_step": 1,
            "entries": {
                path_key: {
                    "step": 1,
                    "size": meta.len(),
                    "mtime_ns": mtime_ns,
                    "content_hash": footnote_core::hash(content.as_bytes()),
                    "hashed_ns": now_ns,
                    "whole_read": true,
                    "slices": []
                }
            }
        });
        fs::write(&cache_path, legacy.to_string()).unwrap();

        let call = |step: u64, start: u64, end: u64| {
            let event = json!({
                "hookEventName": "PreToolUse",
                "conversationId": conv_id,
                "stepIdx": step,
                "toolCall": {
                    "name": "read_file",
                    "args": {
                        "Path": long_file.to_string_lossy(),
                        "StartLine": start,
                        "EndLine": end,
                    }
                }
            });
            let input = tool_input_object(&event).unwrap().clone();
            agy_reread_check_and_record_in(&event, &input, &state)
        };

        assert!(
            call(2, 801, 900).is_none(),
            "legacy whole_read: true entry must not block unseen range 801..900"
        );
        assert!(
            call(3, 801, 900).is_some(),
            "new versioned slice entry still deduplicates repeats"
        );
    }
}
