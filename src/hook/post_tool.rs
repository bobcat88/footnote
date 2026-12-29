#[cfg(feature = "code")]
use super::pre_tool::input_str;
use super::pre_tool::is_edit_tool;
#[cfg(feature = "library")]
use super::untrusted::untrusted_source_in_event;
#[cfg(feature = "code")]
use super::workspace::product_enabled;
use super::{
    Event, Session, Settings, SpanStart,
    budget::{
        MemoryFitPolicy, MemoryLineStyle, TurnAllocator, TurnSection, branch_cue_score,
        extract_task_signals, passes_floors,
    },
    context,
    delivery::{
        SharedDeliverySync, TurnIntent, load_session, resolve_turn_state, safe_session_id,
        save_session_branch_if_unset, save_session_recording_branch, session_path,
    },
    git::{
        HeadState, Repo, RepoFacts, git_run_raw, is_valid_oid, project_of_repo, quick_git_timeout,
    },
    note_recall_outcome,
    pre_tool::{
        TOOL_MOMENT_LIMIT, hook_tool_input, hook_tool_name, is_non_personal_in_scope,
        is_shell_tool, shell_tokens_tagged,
    },
    timed,
};
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
#[cfg(feature = "code")]
use std::path::PathBuf;

pub(super) fn exit_code_of(v: &Value) -> Option<i64> {
    let keys = [
        "exit_code",
        "exitCode",
        "status",
        "returnCode",
        "returncode",
    ];
    for obj in [
        v,
        &v["tool_response"],
        &v["tool_result"],
        &v["toolOutput"],
        &v["tool_output"],
    ] {
        for k in keys {
            if let Some(n) = obj.get(k).and_then(Value::as_i64) {
                return Some(n);
            }
        }
    }
    None
}

pub(super) fn is_failed_command(event: &Value, event_name: &str) -> bool {
    if event_name == "PostToolUseFailure" {
        return true;
    }
    if event["is_error"] == true
        || event["isError"] == true
        || event["tool_response"]["is_error"] == true
        || event["tool_response"]["isError"] == true
        || event["tool_result"]["is_error"] == true
        || event["tool_result"]["isError"] == true
    {
        return true;
    }
    if exit_code_of(event).is_some_and(|code| code != 0) {
        return true;
    }
    event["error"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
        || event["error"].is_object()
        || event["tool_response"]["error"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
}

pub(super) fn value_text(v: &Value, out: &mut String) {
    match v {
        Value::String(s) if !s.trim().is_empty() => {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(s.trim());
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    value_text(&Value::String(t.to_string()), out);
                } else {
                    value_text(item, out);
                }
            }
        }
        Value::Object(map) => {
            for k in ["error", "stderr", "stdout", "output", "message", "content"] {
                if let Some(val) = map.get(k) {
                    value_text(val, out);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn extract_failed_command_line(event: &Value) -> &str {
    hook_tool_input(event)
        .and_then(|input| {
            input
                .get("command")
                .or_else(|| input.get("CommandLine"))
                .or_else(|| input.get("cmd"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .unwrap_or("")
}

pub(super) fn extract_failed_command_output(event: &Value) -> String {
    let mut text = String::new();
    for key in [
        "error",
        "stderr",
        "stdout",
        "output",
        "tool_response",
        "tool_result",
        "tool_output",
        "toolOutput",
    ] {
        if let Some(val) = event.get(key) {
            value_text(val, &mut text);
        }
    }
    text
}

pub(super) fn extract_failed_command_text(event: &Value) -> String {
    let mut text = String::new();
    let cmd = extract_failed_command_line(event);
    if !cmd.is_empty() {
        text.push_str(cmd);
    }
    let out = extract_failed_command_output(event);
    if !out.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&out);
    }
    text
}

pub(super) const BRANCH_CUE_LIMIT: usize = 4;
pub(super) const BRANCH_CUE_MAX_CHARS: usize = 900;
pub(super) const BRANCH_CUE_MAX_ANCHORS: usize = 64;

pub(super) fn has_memory_tag(m: &Value, tag: &str) -> bool {
    m["tags"]
        .as_array()
        .is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some(tag)))
}

/// Extract `#NNN` issue anchors (2-6 digits) from a branch name (e.g. `feat/branch-cue-88` -> `#88`),
/// skipping `YYYY-MM-DD` date triplets so release/date branches inject zero false positives (#88).
pub(super) fn branch_issue_anchors(head: &HeadState) -> Vec<String> {
    let HeadState::Branch(branch) = head else {
        return vec![];
    };
    let parts: Vec<&str> = branch
        .split(['/', '-', '_'])
        .filter(|s| !s.is_empty())
        .collect();
    let is_num = |s: &str, lo: u32, hi: u32| -> bool {
        s.bytes().all(|b| b.is_ascii_digit())
            && s.parse::<u32>().is_ok_and(|n| (lo..=hi).contains(&n))
    };
    let mut skip = vec![false; parts.len()];
    for i in 0..parts.len().saturating_sub(2) {
        if parts[i].len() == 4
            && parts[i + 1].len() == 2
            && parts[i + 2].len() == 2
            && is_num(parts[i], 1900, 2100)
            && is_num(parts[i + 1], 1, 12)
            && is_num(parts[i + 2], 1, 31)
        {
            skip[i] = true;
            skip[i + 1] = true;
            skip[i + 2] = true;
        }
    }
    let mut out = std::collections::BTreeSet::new();
    for (idx, part) in parts.iter().enumerate() {
        if skip[idx] {
            continue;
        }
        let digits = part.strip_prefix('#').unwrap_or(part);
        if (2..=6).contains(&digits.len())
            && digits.bytes().all(|b| b.is_ascii_digit())
            && digits.bytes().any(|b| b != b'0')
            && let Some(a) = footnote_memory::anchor(&format!("#{digits}"))
        {
            out.insert(a);
            if out.len() >= 8 {
                break;
            }
        }
    }
    out.into_iter().collect()
}

/// Parse `git status --porcelain=v1 -z` NUL-delimited records into repo-relative file paths.
pub(super) fn parse_porcelain_z(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = raw.split('\0');
    while let Some(entry) = iter.next() {
        let bytes = entry.as_bytes();
        if bytes.len() <= 3 || bytes[2] != b' ' {
            continue;
        }
        let (x, y) = (bytes[0], bytes[1]);
        let path = &entry[3..];
        if !path.is_empty() && !path.ends_with('/') {
            out.push(path.to_string());
        }
        if (matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C'))
            && let Some(orig) = iter.next()
            && !orig.is_empty()
            && !orig.ends_with('/')
        {
            out.push(orig.to_string());
        }
    }
    out
}

/// Collect normalized file paths changed on the current branch relative to its base (plus working-tree diff)
/// and any `#NNN` issue anchors in the branch name (#88).
pub(super) fn branch_changed_anchors(repo: &RepoFacts) -> Vec<String> {
    let mut anchors = std::collections::BTreeSet::new();
    for issue in branch_issue_anchors(&repo.head) {
        anchors.insert(issue);
    }
    let worktree = repo.worktree_root.to_string_lossy();
    // 1. Committed branch diff vs merge-base with detected base branch (skipped when HEAD == base).
    if let (Some(base), Some(head)) = (repo.base_oid.as_deref(), repo.head_oid.as_deref())
        && base != head
        && is_valid_oid(base)
        && is_valid_oid(head)
    {
        let range = format!("{base}...{head}");
        if let Some((Some(0), out)) = git_run_raw(
            &worktree,
            &[
                "-c",
                "diff.relative=false",
                "diff",
                "--name-only",
                "-z",
                "--no-ext-diff",
                "--no-textconv",
                &range,
            ],
            quick_git_timeout(800),
        ) {
            for raw in out.split('\0') {
                if !raw.is_empty()
                    && !raw.ends_with('/')
                    && let Some(a) = footnote_memory::anchor(raw)
                {
                    anchors.insert(a);
                }
            }
        }
    }
    // 2. Working-tree diff (staged + unstaged + untracked). Fail closed for working-tree status when
    // the repository defines its own `[filter ...]` driver (#392), falling back to staged tree diff only.
    if !repo.has_repo_filter {
        if let Some((Some(0), out)) = git_run_raw(
            &worktree,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--ignore-submodules=all",
                "--untracked-files=normal",
            ],
            quick_git_timeout(500),
        ) {
            for raw in parse_porcelain_z(&out) {
                if let Some(a) = footnote_memory::anchor(&raw) {
                    anchors.insert(a);
                }
            }
        }
    } else if repo.head_oid.is_some()
        && let Some((Some(0), out)) = git_run_raw(
            &worktree,
            &[
                "-c",
                "diff.relative=false",
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD",
            ],
            quick_git_timeout(500),
        )
    {
        for raw in out.split('\0') {
            if !raw.is_empty()
                && !raw.ends_with('/')
                && let Some(a) = footnote_memory::anchor(raw)
            {
                anchors.insert(a);
            }
        }
    }
    anchors.into_iter().take(BRANCH_CUE_MAX_ANCHORS).collect()
}

pub(super) fn branch_cue_rank(m: &Value) -> u8 {
    if has_memory_tag(m, "locked") {
        0
    } else if has_memory_tag(m, "decision") {
        1
    } else if m["kind"].as_str() == Some("fix") {
        2
    } else {
        3
    }
}

/// Collect ranked, scoped, deduplicated branch context cue candidates (`(title, hits)`)
/// without rendering them, so they compete directly in the unified `TurnAllocator` (#60, #88).
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_branch_cue_candidates(
    dir: &Path,
    s: &Settings,
    db: &Path,
    existing_conn: Option<&rusqlite::Connection>,
    project: &str,
    session_id: &str,
    repo: &RepoFacts,
    shown: &[i64],
) -> Result<Option<(String, Vec<Value>)>> {
    if project.is_empty() || project == "personal" || !db.exists() {
        return Ok(None);
    }
    let anchors = branch_changed_anchors(repo);
    if anchors.is_empty() {
        return Ok(None);
    }
    let mut hits = timed("hook.branch_cue", SpanStart::Skip, || {
        if let Some(conn) = existing_conn {
            crate::memory::anchored_in_scope(conn, &anchors, Some(project), 64)
        } else {
            let conn = crate::app::open(db, false)?;
            crate::memory::anchored_in_scope(&conn, &anchors, Some(project), 64)
        }
    })?;
    // Defense in depth: strict project + global scope, zero personal leaks, exclude plain session summaries.
    hits.retain(|m| {
        is_non_personal_in_scope(m, project)
            && (m["kind"].as_str() != Some("session")
                || has_memory_tag(m, "locked")
                || has_memory_tag(m, "decision"))
    });
    let raw_count = hits.len();
    hits.retain(|m| m["id"].as_i64().is_some_and(|id| !shown.contains(&id)));
    if hits.is_empty() {
        note_recall_outcome(
            s,
            dir,
            "branch_cue_skip",
            project,
            session_id,
            &[],
            Some(if raw_count > 0 {
                "already_shown"
            } else {
                "no_match"
            }),
            0,
        );
        return Ok(None);
    }
    hits.sort_by(|a, b| {
        branch_cue_rank(a)
            .cmp(&branch_cue_rank(b))
            .then_with(|| {
                b["observed_at"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(a["observed_at"].as_str().unwrap_or_default())
            })
            .then_with(|| {
                b["id"]
                    .as_i64()
                    .unwrap_or(0)
                    .cmp(&a["id"].as_i64().unwrap_or(0))
            })
    });
    hits.truncate(BRANCH_CUE_LIMIT);
    let title = match repo.head.prompt_branch() {
        Some(branch) => format!("Branch context memories ({branch})"),
        None => "Branch context memories".to_string(),
    };
    Ok(Some((title, hits)))
}

fn split_unquoted_lines(cmd: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut chars = cmd.char_indices().peekable();
    while let Some((idx, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                let _ = chars.next();
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c == '\\'
            && let Some(&(_, next)) = chars.peek()
        {
            if next == '\r' {
                chars.next();
                if matches!(chars.peek(), Some((_, '\n'))) {
                    chars.next();
                }
            } else if matches!(next, '\n' | '"' | '\'' | '\\') {
                chars.next();
            }
        } else if matches!(c, '\n' | '\r') {
            lines.push(&cmd[start..idx]);
            start = idx + c.len_utf8();
        }
    }
    lines.push(&cmd[start..]);
    lines
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn is_branch_switch_command(cmd: &str) -> bool {
    for line in split_unquoted_lines(cmd) {
        let tokens = shell_tokens_tagged(line);
        let mut at_cmd_start = true;
        let mut i = 0;
        while i < tokens.len() {
            if tokens[i].is_operator {
                at_cmd_start = true;
                i += 1;
                continue;
            }
            if at_cmd_start {
                if is_env_assignment(&tokens[i].text) {
                    i += 1;
                    continue;
                }
                let bin = tokens[i]
                    .text
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(bin.as_str(), "env" | "env.exe") {
                    i += 1;
                    while i < tokens.len() && !tokens[i].is_operator {
                        let t = tokens[i].text.as_str();
                        if t == "--" {
                            i += 1;
                            break;
                        }
                        if matches!(
                            t,
                            "-u" | "-C" | "-S" | "--unset" | "--chdir" | "--split-string"
                        ) {
                            i += if tokens.get(i + 1).is_some_and(|next| !next.is_operator) {
                                2
                            } else {
                                1
                            };
                            continue;
                        }
                        if t.starts_with('-') || is_env_assignment(t) {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    continue;
                }
                if bin == "command" {
                    i += 1;
                    while i < tokens.len() && !tokens[i].is_operator {
                        let t = tokens[i].text.as_str();
                        if matches!(t, "-v" | "-V") {
                            at_cmd_start = false;
                            break;
                        }
                        if t == "--" {
                            i += 1;
                            break;
                        }
                        if t.starts_with('-') {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    continue;
                }
                if bin == "sudo" {
                    i += 1;
                    while i < tokens.len() && !tokens[i].is_operator {
                        let t = tokens[i].text.as_str();
                        if t == "--" {
                            i += 1;
                            break;
                        }
                        if matches!(
                            t,
                            "-u" | "-g"
                                | "-C"
                                | "-D"
                                | "-h"
                                | "-p"
                                | "-r"
                                | "-t"
                                | "-T"
                                | "-U"
                                | "--user"
                                | "--group"
                                | "--chdir"
                                | "--host"
                                | "--prompt"
                                | "--role"
                                | "--type"
                                | "--command-timeout"
                                | "--other-user"
                        ) {
                            i += if tokens.get(i + 1).is_some_and(|next| !next.is_operator) {
                                2
                            } else {
                                1
                            };
                            continue;
                        }
                        if t.starts_with('-') || is_env_assignment(t) {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    continue;
                }
                at_cmd_start = false;
                if bin == "git" || bin == "git.exe" {
                    let mut j = i + 1;
                    while j < tokens.len() {
                        if tokens[j].is_operator {
                            at_cmd_start = true;
                            i = j;
                            break;
                        }
                        let t = tokens[j].text.as_str();
                        if matches!(t, "-C" | "-c" | "--git-dir" | "--work-tree") {
                            j += if tokens.get(j + 1).is_some_and(|next| !next.is_operator) {
                                2
                            } else {
                                1
                            };
                            continue;
                        }
                        if t.starts_with('-') {
                            j += 1;
                            continue;
                        }
                        if matches!(t, "checkout" | "switch") {
                            return true;
                        }
                        break;
                    }
                }
            }
            i += 1;
        }
    }
    false
}

pub(super) fn handle_post_tool_branch_switch(
    state: &Path,
    s: &Settings,
    e: &Event,
    event: &Value,
) -> Result<Option<Value>> {
    if !e.has_session_id || e.name != "PostToolUse" || e.agy {
        return Ok(None);
    }
    let cmd = extract_failed_command_line(event);
    if !is_branch_switch_command(cmd) {
        return Ok(None);
    }
    let db = s.db(state);
    if !db.exists() {
        return Ok(None);
    }
    let repo = e.repo();
    let Repo::Read(facts) = repo else {
        return Ok(None);
    };
    let project = project_of_repo(&e.cwd, repo);
    if project.is_empty() || project == "personal" {
        return Ok(None);
    }
    let dir = state.join("memory-hook");
    crate::state::ensure_private_dir(&dir)?;
    let session_id = safe_session_id(&e.session);
    let path = session_path(&dir, &e.session);
    let mut st = load_session(&path);
    let current_hash = facts.branch_context_hash();
    let switched = st
        .branch_hash
        .as_deref()
        .is_some_and(|prev| prev != current_hash);
    if !switched {
        if st.branch_hash.is_none() {
            save_session_branch_if_unset(&dir, &path, &mut st, current_hash)?;
        }
        return Ok(None);
    }
    let ceiling = s.host_turn_budget();
    let cue_budget = if s.turn_budget_chars > 0 {
        s.turn_budget_chars
    } else if s.pointer_packing && s.recall_max_chars > 0 {
        s.recall_max_chars.min(BRANCH_CUE_MAX_CHARS)
    } else {
        BRANCH_CUE_MAX_CHARS
    }
    .min(ceiling);
    let intent = TurnIntent::from_tool_event(e, &st);
    if resolve_turn_state(Some(&st), &intent, ceiling, cue_budget).effective_budget == 0 {
        save_session_recording_branch(&dir, &path, &mut st, current_hash)?;
        note_recall_outcome(
            s,
            &dir,
            "branch_cue_skip",
            &project,
            &session_id,
            &[],
            Some("budget_full"),
            0,
        );
        return Ok(None);
    }
    let sync = SharedDeliverySync::open(&dir, &mut st, e, &project, &db, false);
    let Some((title, hits)) =
        collect_branch_cue_candidates(&dir, s, &db, None, &project, &session_id, facts, &st.shown)?
    else {
        save_session_recording_branch(&dir, &path, &mut st, current_hash)?;
        return Ok(None);
    };
    let mut alloc = TurnAllocator::new(cue_budget);
    alloc.set_title(TurnSection::BranchCue, title);
    let full_top_k = if s.pointer_packing {
        s.recall_full_top_k.min(2)
    } else {
        BRANCH_CUE_LIMIT
    };
    for (idx, m) in hits.into_iter().enumerate() {
        let fit = if idx >= full_top_k {
            MemoryFitPolicy::PointerOnly
        } else {
            MemoryFitPolicy::FullOrPointer
        };
        alloc.push_memory(
            TurnSection::BranchCue,
            branch_cue_score(&m, idx),
            idx,
            m,
            MemoryLineStyle::ShortRecall,
            fit,
        );
    }
    let allocated = sync.allocate_and_commit(
        &dir,
        &path,
        &mut st,
        &db,
        &intent,
        ceiling,
        cue_budget,
        alloc,
        &[],
        true,
        |st, _| {
            st.branch_hash = Some(current_hash);
        },
    )?;
    if allocated.memories.is_empty() {
        note_recall_outcome(
            s,
            &dir,
            "branch_cue_skip",
            &project,
            &session_id,
            &[],
            Some("budget_full"),
            0,
        );
        return Ok(None);
    }
    let hit_vals: Vec<Value> = allocated
        .memories
        .iter()
        .map(|(_, m, _)| m["id"].clone())
        .collect();
    note_recall_outcome(
        s,
        &dir,
        "branch_cue",
        &project,
        &session_id,
        &hit_vals,
        Some("branch_switch"),
        hit_vals.len(),
    );
    Ok(context(e, allocated.text))
}

/// After a tool that may have changed files (a tracked-file edit, or a potentially mutating shell command),
/// bring the project's code graph up to date (#416, #535). Strictly read-only shell commands skip `forget_check`
/// and spawning altogether; bursts of mutating shell commands clear `.fresh` so queries re-check disk, while
/// debouncing redundant detached `footnote code-sync --queued` spawns inside `SHELL_SYNC_DEBOUNCE_MS`.
#[cfg(feature = "code")]
pub(super) const SHELL_SYNC_DEBOUNCE_MS: i64 = 3_000;
/// Parallel or rapid-fire tracked-file edits clear `.fresh` immediately while coalescing detached `code-sync`
/// spawns inside `EDIT_SYNC_DEBOUNCE_MS` (#592).
#[cfg(feature = "code")]
pub(super) const EDIT_SYNC_DEBOUNCE_MS: i64 = 1_500;

#[cfg(feature = "code")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CodeSyncOutcome {
    NotApplicable,
    SkippedReadOnly,
    Debounced,
    Spawned,
}

#[cfg(feature = "code")]
fn should_spawn_sync(db: &Path, ext: &str, now_ms: i64, window_ms: i64) -> bool {
    let path = db.with_extension(ext);
    if let Ok(raw) = std::fs::read_to_string(&path)
        && let Ok(last_ms) = raw.trim().parse::<i64>()
        && now_ms
            .checked_sub(last_ms)
            .is_some_and(|elapsed| (0..window_ms).contains(&elapsed))
    {
        return false;
    }
    let _ = crate::atomic::write_bytes_atomic(&path, now_ms.to_string().as_bytes());
    true
}

#[cfg(all(test, feature = "code"))]
pub(super) fn code_sync_after_tool(state: &Path, e: &Event, event: &Value) {
    code_sync_after_tool_with_settings(state, &Settings::default(), e, event);
}

#[cfg(feature = "code")]
pub(super) fn code_sync_after_tool_with_settings(
    state: &Path,
    s: &Settings,
    e: &Event,
    event: &Value,
) {
    let now_ms = i64::try_from(super::now_unix_ms()).unwrap_or(i64::MAX);
    let mem_db = s.db(state);
    let use_daemon = s.resident;
    let _ = code_sync_after_tool_with(state, e, event, now_ms, |root| {
        if use_daemon
            && let Some(reply) = super::daemon::call_running_daemon(
                state,
                &mem_db,
                "footnote_code_sync_queue",
                &serde_json::json!({ "root": root.to_string_lossy() }),
                std::time::Duration::from_millis(250),
            )
            && reply.get("queued").and_then(Value::as_bool) == Some(true)
        {
            return;
        }
        let _ = crate::app::spawn_code_sync(root);
    });
}

#[cfg(feature = "code")]
fn apply_patch_paths(patch: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for line in patch.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let path = line
            .strip_prefix("*** Add File: ")
            .or_else(|| line.strip_prefix("*** Update File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "))
            .or_else(|| line.strip_prefix("*** Move to: "));
        if let Some(trimmed) = path.map(str::trim).filter(|p| !p.is_empty()) {
            out.push(trimmed);
        }
    }
    out
}

#[cfg(feature = "code")]
fn strip_verbatim_if_windows(p: PathBuf) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(footnote_core::path_map::normalize_path_key(
            &p.to_string_lossy(),
        ))
    } else {
        p
    }
}

#[cfg(feature = "code")]
fn canonical_or_ancestor(p: &Path) -> PathBuf {
    let cleaned = if cfg!(windows) {
        let key = footnote_core::path_map::normalize_path_key(&p.to_string_lossy());
        crate::app::normalize_lexical(Path::new(&key))
    } else {
        crate::app::normalize_lexical(p)
    };
    if let Ok(c) = std::fs::canonicalize(&cleaned) {
        return c;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = cleaned.as_path();
    while !cur.as_os_str().is_empty() {
        if let Ok(c) = std::fs::canonicalize(cur) {
            let mut out = c;
            for seg in missing.into_iter().rev() {
                out.push(seg);
            }
            return out;
        }
        let Some(name) = cur.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    cleaned
}

#[cfg(feature = "code")]
fn norm_path_for_root(p: &Path) -> String {
    let p = canonical_or_ancestor(p);
    let s = footnote_core::path_map::normalize_path_key(&p.to_string_lossy());
    let s = s.trim_end_matches('/');
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s.to_string()
    }
}

#[cfg(feature = "code")]
fn norm_within_norm(p: &str, r: &str) -> bool {
    if r.is_empty() {
        return false;
    }
    p == r || p.strip_prefix(r).is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(all(test, feature = "code"))]
pub(super) fn path_within_root(path: &Path, root: &Path) -> bool {
    let p = norm_path_for_root(path);
    let r = norm_path_for_root(root);
    norm_within_norm(&p, &r)
}

#[cfg(feature = "code")]
pub(super) fn code_sync_after_tool_with(
    state: &Path,
    e: &Event,
    event: &Value,
    now_ms: i64,
    mut spawn_fn: impl FnMut(&Path),
) -> CodeSyncOutcome {
    let tool = hook_tool_name(event);
    let (edited, is_apply_patch, is_shell): (Vec<PathBuf>, bool, bool) =
        if is_edit_tool(tool) && e.name == "PostToolUse" {
            let Some(input) = hook_tool_input(event) else {
                return CodeSyncOutcome::NotApplicable;
            };
            let (raw_paths, is_patch): (Vec<&str>, bool) = if let Some(patch) =
                input_str(input, &["command", "input", "patch"])
                    .filter(|p| p.trim_start().starts_with("*** Begin Patch"))
            {
                (apply_patch_paths(patch), true)
            } else if let Some(raw) = [
                "file_path",
                "filePath",
                "path",
                "Path",
                "TargetFile",
                "target_file",
            ]
            .into_iter()
            .find_map(|k| input.get(k).and_then(Value::as_str))
            {
                (vec![raw], false)
            } else {
                return CodeSyncOutcome::NotApplicable;
            };
            let base = if e.cwd.is_empty() {
                PathBuf::new()
            } else {
                strip_verbatim_if_windows(
                    std::fs::canonicalize(&e.cwd).unwrap_or_else(|_| PathBuf::from(&e.cwd)),
                )
            };
            let paths: Vec<PathBuf> = raw_paths
                .into_iter()
                .filter(|raw| footnote_code::sync::is_tracked_path(raw))
                .map(|raw| {
                    let mapped = footnote_core::path_map::map_host_path(raw.trim());
                    let p = Path::new(&mapped);
                    let joined = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        base.join(p)
                    };
                    strip_verbatim_if_windows(canonical_or_ancestor(&joined))
                })
                .collect();
            if paths.is_empty() {
                return CodeSyncOutcome::NotApplicable;
            }
            (paths, is_patch, false)
        } else if is_shell_tool(tool) {
            let cmd = extract_failed_command_line(event);
            if crate::run::is_read_only_shell_command(cmd) {
                return CodeSyncOutcome::SkippedReadOnly;
            }
            (Vec::new(), false, true)
        } else {
            return CodeSyncOutcome::NotApplicable;
        };
    if e.cwd.is_empty()
        || !state.join("code").is_dir()
        || !footnote_code::sync::autosync_enabled()
        || !product_enabled(state, "code")
    {
        return CodeSyncOutcome::NotApplicable;
    }
    let mut roots: Vec<PathBuf> = Vec::with_capacity(3);
    let push_root = |roots: &mut Vec<PathBuf>, r: PathBuf| {
        if !r.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &r) {
            roots.push(r);
        }
    };
    if let Repo::Read(facts) = e.repo() {
        push_root(&mut roots, facts.worktree_root.clone());
        push_root(&mut roots, facts.main_root.clone());
    }
    let cwd_canon = strip_verbatim_if_windows(
        std::fs::canonicalize(&e.cwd).unwrap_or_else(|_| PathBuf::from(&e.cwd)),
    );
    push_root(&mut roots, cwd_canon);
    push_root(&mut roots, PathBuf::from(&e.cwd));
    let edited_norm: Vec<String> = edited.iter().map(|p| norm_path_for_root(p)).collect();
    if is_apply_patch {
        let initial_norms: Vec<String> = roots.iter().map(|r| norm_path_for_root(r)).collect();
        for (path, path_norm) in edited.iter().zip(edited_norm.iter()) {
            if initial_norms.iter().any(|r| norm_within_norm(path_norm, r)) {
                continue;
            }
            if let Some(dir) = path.ancestors().skip(1).find(|a| a.is_dir())
                && let Repo::Read(facts) = super::git::read_repo(&dir.to_string_lossy())
            {
                push_root(&mut roots, facts.worktree_root);
                push_root(&mut roots, facts.main_root);
            }
        }
    }
    let mut seen_norm_roots: Vec<String> = Vec::with_capacity(roots.len());
    let mut claimed: Vec<bool> = vec![false; edited_norm.len()];
    let mut outcome = CodeSyncOutcome::NotApplicable;
    for root in roots {
        let root_norm = norm_path_for_root(&root);
        if seen_norm_roots.contains(&root_norm) {
            continue;
        }
        seen_norm_roots.push(root_norm.clone());
        if !edited_norm.is_empty()
            && !edited_norm
                .iter()
                .zip(claimed.iter())
                .any(|(p, &done)| !done && norm_within_norm(p, &root_norm))
        {
            continue;
        }
        let Ok(db) = crate::app::code_db_in(state, &root) else {
            continue;
        };
        if db.is_file() {
            for (p, done) in edited_norm.iter().zip(claimed.iter_mut()) {
                if norm_within_norm(p, &root_norm) {
                    *done = true;
                }
            }
            footnote_code::sync::forget_check(&db);
            if footnote_code::sync::updating(&db) {
                if !is_apply_patch {
                    return CodeSyncOutcome::Debounced;
                }
                if outcome == CodeSyncOutcome::NotApplicable {
                    outcome = CodeSyncOutcome::Debounced;
                }
                continue;
            }
            let (ext, window_ms) = if is_shell {
                ("sync-debounce", SHELL_SYNC_DEBOUNCE_MS)
            } else {
                ("sync-edit-debounce", EDIT_SYNC_DEBOUNCE_MS)
            };
            if !should_spawn_sync(&db, ext, now_ms, window_ms) {
                if !is_apply_patch {
                    return CodeSyncOutcome::Debounced;
                }
                if outcome == CodeSyncOutcome::NotApplicable {
                    outcome = CodeSyncOutcome::Debounced;
                }
                continue;
            }
            spawn_fn(&root);
            if !is_apply_patch {
                return CodeSyncOutcome::Spawned;
            }
            outcome = CodeSyncOutcome::Spawned;
        }
    }
    outcome
}

pub(super) fn handle_post_tool_failure(
    state: &Path,
    s: &Settings,
    e: &Event,
    event: &Value,
) -> Result<Option<Value>> {
    #[cfg(feature = "library")]
    if e.has_session_id
        && let Some(src) = untrusted_source_in_event(event)
    {
        let project = project_of_repo(&e.cwd, e.repo());
        let _ = crate::agent_skills::mark_session_untrusted(state, &e.session, &project, &src);
    }
    if e.agy {
        return Ok(None);
    }
    let tool = hook_tool_name(event);
    if is_edit_tool(tool) {
        return super::prose_lint::handle_post_tool_edit(state, s, e, event);
    }
    if !is_shell_tool(tool) {
        return Ok(None);
    }
    if !is_failed_command(event, &e.name) {
        return handle_post_tool_branch_switch(state, s, e, event);
    }
    let project = project_of_repo(&e.cwd, e.repo());
    if project.is_empty() || project == "personal" {
        return Ok(None);
    }
    let db = s.db(state);
    if !db.exists() {
        return Ok(None);
    }
    let command = extract_failed_command_line(event);
    let output = extract_failed_command_output(event);
    let combined = extract_failed_command_text(event);
    if combined.trim().is_empty() {
        return Ok(None);
    }
    let exit_code = exit_code_of(event);
    let signatures = crate::memory::extract_command_failure_signatures(command, &output, exit_code);
    let dir = state.join("memory-hook");
    if e.has_session_id || s.activity {
        crate::state::ensure_private_dir(&dir)?;
    }
    let session_id = safe_session_id(&e.session);
    let path = session_path(&dir, &e.session);
    if signatures.is_empty() {
        note_recall_outcome(
            s,
            &dir,
            "tool_moment_skip",
            &project,
            &session_id,
            &[],
            Some("no_signature"),
            0,
        );
        return Ok(None);
    }
    let mut st = if e.has_session_id {
        load_session(&path)
    } else {
        Session::default()
    };
    let ceiling = s.host_turn_budget();
    let intent = TurnIntent::from_tool_event(e, &st);
    if resolve_turn_state(Some(&st), &intent, ceiling, ceiling).effective_budget == 0 {
        note_recall_outcome(
            s,
            &dir,
            "tool_moment_skip",
            &project,
            &session_id,
            &[],
            Some("budget_full"),
            0,
        );
        return Ok(None);
    }
    let sync = e
        .has_session_id
        .then(|| SharedDeliverySync::open(&dir, &mut st, e, &project, &db, false));
    let signals = extract_task_signals(&combined, &e.cwd);
    let (conn, mut list) = timed("hook.failed_command", SpanStart::Skip, || -> Result<_> {
        let conn = crate::app::open(&db, false)?;
        let list = crate::memory::match_error_signatures(
            &conn,
            &signatures,
            &signals.anchors,
            Some(&project),
            TOOL_MOMENT_LIMIT * 4,
        )?;
        Ok((conn, list))
    })?;
    list.retain(|m| {
        is_non_personal_in_scope(m, &project)
            && passes_floors(m, s.effective_cos_floor(), s.inject_floor)
    });
    let raw_count = list.len();
    list.retain(|m| m["id"].as_i64().is_some_and(|id| !st.shown.contains(&id)));
    list.truncate(TOOL_MOMENT_LIMIT);
    let fixes = list;
    if fixes.is_empty() {
        note_recall_outcome(
            s,
            &dir,
            "tool_moment_skip",
            &project,
            &session_id,
            &[],
            Some(if raw_count > 0 {
                "already_shown"
            } else {
                "no_match"
            }),
            0,
        );
        return Ok(None);
    }
    let mut alloc = TurnAllocator::new(ceiling);
    alloc.set_title(
        TurnSection::ToolMemories,
        "Matching fixes for failed command",
    );
    let full_top_k = if s.pointer_packing {
        s.recall_full_top_k.min(TOOL_MOMENT_LIMIT)
    } else {
        TOOL_MOMENT_LIMIT
    };
    let mut guardrail_cues: std::collections::HashMap<i64, String> =
        std::collections::HashMap::new();
    if st.guardrail_shown.is_empty() {
        let fix_ids: Vec<i64> = fixes
            .iter()
            .filter(|m| m["kind"].as_str() == Some("fix"))
            .filter_map(|m| m["id"].as_i64())
            .collect();
        let guardrail_session_id = if e.has_session_id {
            session_id.as_str()
        } else {
            ""
        };
        if let Ok(states) =
            crate::memory::guardrail_states_for_session(&conn, &fix_ids, guardrail_session_id)
        {
            for (id, state) in states {
                let cue = match state {
                    crate::memory::GuardrailState::None => None,
                    crate::memory::GuardrailState::Suggest { sessions } => Some(format!(
                        "Guardrail: fix #{id} recurred across {sessions} sessions — add a lint rule, test, or gate check, then run `footnote memory-tag {id} --add guarded`."
                    )),
                    crate::memory::GuardrailState::Broken { sessions } => Some(format!(
                        "Guardrail notice: fix #{id} is tagged `guarded` but recurred again ({sessions} sessions) — the guard did not hold; tighten the check."
                    )),
                };
                if let Some(cue) = cue {
                    guardrail_cues.insert(id, cue);
                }
            }
        }
    }
    drop(conn);
    for (idx, m) in fixes.into_iter().enumerate() {
        let score = if m["kind"].as_str() == Some("fix") {
            0.94 - (idx as f64) * 0.03
        } else {
            0.80 - (idx as f64) * 0.03
        };
        let fit = if idx >= full_top_k {
            MemoryFitPolicy::PointerOnly
        } else {
            MemoryFitPolicy::FullOrPointer
        };
        let cue = m["id"].as_i64().and_then(|id| guardrail_cues.remove(&id));
        alloc.push_memory_with_guardrail(
            TurnSection::ToolMemories,
            score,
            idx,
            m,
            MemoryLineStyle::ShortRecall,
            fit,
            cue,
        );
    }
    let allocated = if let Some(sync) = sync {
        sync.allocate_and_commit(
            &dir,
            &path,
            &mut st,
            &db,
            &intent,
            ceiling,
            ceiling,
            alloc,
            &[],
            false,
            |_, _| {},
        )?
    } else {
        alloc.allocate_with_budget_excluding(ceiling, &[], false, false)
    };
    if allocated.memories.is_empty() {
        note_recall_outcome(
            s,
            &dir,
            "tool_moment_skip",
            &project,
            &session_id,
            &[],
            Some("budget_full"),
            0,
        );
        return Ok(None);
    }
    let surfaced_fix_ids: Vec<i64> = allocated
        .memories
        .iter()
        .filter(|(_, m, _)| m["kind"].as_str() == Some("fix"))
        .filter_map(|(_, m, _)| m["id"].as_i64())
        .collect();
    if e.has_session_id && !surfaced_fix_ids.is_empty() {
        let hits: Vec<crate::memory::RecurrenceHit<'_>> = surfaced_fix_ids
            .iter()
            .map(|&chunk_id| crate::memory::RecurrenceHit {
                chunk_id,
                session_id: &session_id,
                signal: "failed_command",
            })
            .collect();
        let _ = crate::app::open(&db, true)
            .and_then(|mut write_conn| crate::memory::record_recurrences(&mut write_conn, &hits));
    }
    let hit_ids: Vec<Value> = allocated
        .memories
        .iter()
        .map(|(_, m, _)| m["id"].clone())
        .collect();
    let anchor_hits = allocated
        .memories
        .iter()
        .filter(|(_, m, _)| matches!(m["match"].as_str(), Some("anchor" | "error_signature")))
        .count();
    note_recall_outcome(
        s,
        &dir,
        "tool_moment",
        &project,
        &session_id,
        &hit_ids,
        Some("failed_command"),
        anchor_hits,
    );
    Ok(context(e, allocated.text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_switch_requires_command_start_and_unescaped_operator() {
        assert!(!is_branch_switch_command("echo git checkout main"));
        assert!(!is_branch_switch_command("echo \"git switch main\""));
        assert!(!is_branch_switch_command("echo \"line1\ngit switch main\""));
        assert!(!is_branch_switch_command("echo 'line1\ngit checkout main'"));
        assert!(!is_branch_switch_command(r"echo \; git switch main"));
        assert!(!is_branch_switch_command("echo FOO=bar git switch topic"));
        assert!(!is_branch_switch_command("command -v git switch topic"));
        assert!(is_branch_switch_command("cmd && git switch feat"));
        assert!(is_branch_switch_command("echo ok\ngit switch topic"));
        assert!(is_branch_switch_command("echo \"ok\"\ngit checkout topic"));
        assert!(is_branch_switch_command("FOO=bar git switch topic"));
        assert!(is_branch_switch_command(
            "FOO=bar BAZ=1 git -C repo checkout topic"
        ));
        assert!(is_branch_switch_command("env git switch topic"));
        assert!(is_branch_switch_command("env -i FOO=bar git switch topic"));
        assert!(is_branch_switch_command("env -u FOO -- git switch topic"));
        assert!(is_branch_switch_command("command -p git switch topic"));
        assert!(is_branch_switch_command("sudo -u root git switch topic"));
        assert!(is_branch_switch_command(
            "sudo -p \"pw: \" git switch topic"
        ));
    }
}
