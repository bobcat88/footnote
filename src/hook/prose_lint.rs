//! Opt-in ambient `footnote prose-lint` check after Markdown documentation edits (#986).
//!
//! Runs strictly on edited `README.md`, `CHANGELOG.md`, and `docs/**/*.md` files (never source code
//! or `skills/`), emits zero bytes when clean or disabled, caps output at 5 `error`/`warn` findings
//! with exact `line:col` spans and revision verbs, and never blocks edits.

use super::{
    Event, Session, Settings, SpanStart,
    budget::{TurnAllocator, TurnSection},
    context,
    delivery::{
        SharedDeliverySync, TurnIntent, load_session, merge_impact_shown, resolve_turn_state,
        session_path,
    },
    git::{Repo, git_run_raw, git_timeout_from, project_of_repo},
    post_tool::is_failed_command,
    pre_tool::{EditChunk, edit_chunk, hook_tool_input, hook_tool_name, input_str, is_edit_tool},
    timed,
};
use anyhow::Result;
use footnote_prose_lint::{Check, Format};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    time::Duration,
};

/// Maximum findings surfaced per hook invocation (`--limit 5` equivalent).
pub(super) const MAX_FINDINGS: usize = 5;

/// Skip unusually large files so the hook stays inside its `< 10 ms` p95 latency budget.
const MAX_DOC_BYTES: u64 = 512 * 1024;

/// Default UTF-8 byte ceiling when `Settings::turn_budget_chars` is unset (0).
const DEFAULT_OUTPUT_BUDGET_BYTES: usize = 900;

/// Notice-level score for the prose-lint block inside the shared turn allocator.
const PROSE_LINT_SCORE: f64 = 0.55;

/// Tight timeout for the optional `git cat-file blob HEAD:<path>` fallback.
const GIT_HEAD_TIMEOUT_MS: u64 = 300;

/// Severity levels allowed in ambient hook output (`error` sorts ahead of `warn`).
/// `advise` / `info` severities stay silent in hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum HookSeverity {
    Error,
    Warn,
}

impl HookSeverity {
    const fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
        }
    }
}

pub(super) fn parse_hook_severity(raw: &str) -> Option<HookSeverity> {
    if raw.eq_ignore_ascii_case("fail") || raw.eq_ignore_ascii_case("error") {
        Some(HookSeverity::Error)
    } else if raw.eq_ignore_ascii_case("warn") || raw.eq_ignore_ascii_case("warning") {
        Some(HookSeverity::Warn)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HookFinding {
    pub(super) severity: HookSeverity,
    pub(super) file: String,
    pub(super) line: usize,
    pub(super) col: usize,
    pub(super) id: String,
    pub(super) verb: String,
    pub(super) msg: String,
}

#[derive(Deserialize)]
struct RawFinding {
    id: String,
    severity: String,
    verb: String,
    line: usize,
    msg: String,
}

struct EditedTarget {
    raw_path: String,
    chunks: Vec<EditChunk>,
}

/// Entry point for `PostToolUse` edit tool calls. Returns `Ok(None)` (0 bytes / 0 tokens) when
/// disabled, on non-doc edits, on failed edits, or when the edited Markdown doc is clean.
pub(super) fn handle_post_tool_edit(
    state: &Path,
    s: &Settings,
    e: &Event,
    event: &Value,
) -> Result<Option<Value>> {
    // Fast path: 0 ms when opted out, on Antigravity PostToolUse, or on failed/non-edit calls.
    if !s.prose_lint || e.agy || e.name != "PostToolUse" {
        return Ok(None);
    }
    let tool = hook_tool_name(event);
    if !is_edit_tool(tool) || is_failed_command(event, &e.name) {
        return Ok(None);
    }
    let Some(input) = hook_tool_input(event) else {
        return Ok(None);
    };

    // Zero-I/O extension gate before reading `.git` or touching disk: source-code edits exit here.
    let targets: Vec<EditedTarget> = extract_edited_targets(input)
        .into_iter()
        .filter(|t| ends_with_md(&t.raw_path))
        .collect();
    if targets.is_empty() {
        return Ok(None);
    }

    let workspace_root = match e.repo() {
        Repo::Read(facts) if !facts.worktree_root.as_os_str().is_empty() => {
            facts.worktree_root.clone()
        }
        _ => PathBuf::from(&e.cwd),
    };
    let cwd_path = Path::new(&e.cwd);

    let mut eligible: Vec<(PathBuf, String, Vec<EditChunk>)> = Vec::new();
    let mut seen_rel: HashSet<String> = HashSet::new();
    for target in targets {
        let Some((full_path, rel_path)) =
            resolve_eligible_doc(&target.raw_path, cwd_path, &workspace_root)
        else {
            continue;
        };
        let key = if cfg!(windows) {
            rel_path.to_ascii_lowercase()
        } else {
            rel_path.clone()
        };
        if seen_rel.insert(key) {
            eligible.push((full_path, rel_path, target.chunks));
        }
    }
    if eligible.is_empty() {
        return Ok(None);
    }

    // Prose-lint findings are one notice-level block in the shared per-turn budget (#1140): they
    // share the turn ceiling with every other hook injection and never exceed it.
    let dir = state.join("memory-hook");
    let path = session_path(&dir, &e.session);
    let ceiling = s.host_turn_budget();
    let event_cap = if s.turn_budget_chars > 0 {
        s.turn_budget_chars
    } else {
        DEFAULT_OUTPUT_BUDGET_BYTES
    }
    .min(ceiling);
    let mut st = if e.has_session_id {
        load_session(&path)
    } else {
        Session::default()
    };
    let intent = TurnIntent::from_tool_event(e, &st);
    let budget = resolve_turn_state(Some(&st), &intent, ceiling, event_cap).effective_budget;
    if budget == 0 {
        return Ok(None);
    }

    let output = timed("hook.prose_lint", SpanStart::Skip, || {
        let mut all_findings: Vec<HookFinding> = Vec::new();
        for (full_path, rel_path, chunks) in &eligible {
            let findings = lint_eligible_file(
                full_path,
                rel_path,
                chunks,
                s.prose_lint_against,
                &e.cwd,
                e.repo(),
            );
            all_findings.extend(findings);
        }
        if all_findings.is_empty() {
            return Ok(None);
        }
        let single_file = (eligible.len() == 1).then(|| eligible[0].1.as_str());
        Ok(format_findings(
            &mut all_findings,
            single_file,
            MAX_FINDINGS,
            budget,
        ))
    })?;

    let Some(text) = output else {
        return Ok(None);
    };
    // Identical findings on a re-edit in the same turn are not repeated: the digest is scoped to
    // the host turn key, so the next turn reports a still-unfixed finding again.
    let key = footnote_core::hash(
        format!(
            "prose-lint\0{}\0{text}",
            e.turn_key.as_deref().unwrap_or_default()
        )
        .as_bytes(),
    )[..16]
        .to_string();
    if st.impact_shown.contains(&key) {
        return Ok(None);
    }
    let mut alloc = TurnAllocator::new(event_cap);
    alloc.push_keyed_block(
        TurnSection::ProseLint,
        PROSE_LINT_SCORE,
        0,
        Some(key.clone()),
        text.clone(),
    );
    let allocated = if e.has_session_id {
        crate::state::ensure_private_dir(&dir)?;
        let project = project_of_repo(&e.cwd, e.repo());
        let db = s.db(state);
        let sync = SharedDeliverySync::open(&dir, &mut st, e, &project, &db, false);
        sync.allocate_and_commit(
            &dir,
            &path,
            &mut st,
            &db,
            &intent,
            ceiling,
            event_cap,
            alloc,
            &[],
            false,
            |st, allocated| {
                if allocated.text.contains(text.as_str()) {
                    merge_impact_shown(&mut st.impact_shown, std::slice::from_ref(&key));
                }
            },
        )?
    } else {
        alloc.allocate_with_budget_excluding(budget, &[], false, false)
    };
    if allocated.text.is_empty() {
        return Ok(None);
    }
    Ok(context(e, allocated.text))
}

fn ends_with_md(raw: &str) -> bool {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    trimmed.len() >= 3
        && trimmed
            .get(trimmed.len() - 3..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".md"))
}

fn extract_edited_targets(input: &Map<String, Value>) -> Vec<EditedTarget> {
    if let Some(patch) = input_str(input, &["command", "input", "patch"])
        .filter(|p| p.trim_start().starts_with("*** Begin Patch"))
    {
        return extract_apply_patch_targets(patch);
    }
    let Some(raw) = [
        "file_path",
        "filePath",
        "path",
        "Path",
        "TargetFile",
        "target_file",
    ]
    .into_iter()
    .find_map(|k| input.get(k).and_then(Value::as_str))
    .map(str::trim)
    .filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let mut chunks: Vec<EditChunk> = edit_chunk(input).into_iter().collect();
    for key in ["edits", "ReplacementChunks", "replacement_chunks"] {
        for item in input
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(chunk) = item.as_object().and_then(edit_chunk) {
                chunks.push(chunk);
            }
        }
    }
    vec![EditedTarget {
        raw_path: raw.to_string(),
        chunks,
    }]
}

fn extract_apply_patch_targets(patch: &str) -> Vec<EditedTarget> {
    struct Current<'a> {
        raw_path: String,
        chunks: Vec<EditChunk>,
        old: Vec<&'a str>,
        new: Vec<&'a str>,
    }
    impl Current<'_> {
        fn flush(&mut self) {
            if !self.old.is_empty() || !self.new.is_empty() {
                self.chunks
                    .push((self.old.join("\n"), Some(self.new.join("\n")), false));
            }
            self.old.clear();
            self.new.clear();
        }
        fn finish(mut self) -> EditedTarget {
            self.flush();
            EditedTarget {
                raw_path: self.raw_path,
                chunks: self.chunks,
            }
        }
    }

    let mut out = Vec::new();
    let mut current: Option<Current<'_>> = None;
    for line in patch.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(path) = line
            .strip_prefix("*** Update File: ")
            .or_else(|| line.strip_prefix("*** Add File: "))
        {
            out.extend(current.take().map(Current::finish));
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                current = Some(Current {
                    raw_path: trimmed.to_string(),
                    chunks: Vec::new(),
                    old: Vec::new(),
                    new: Vec::new(),
                });
            }
        } else if let Some(moved) = line.strip_prefix("*** Move to: ") {
            if let Some(cur) = current.as_mut() {
                let trimmed = moved.trim();
                if !trimmed.is_empty() {
                    cur.raw_path = trimmed.to_string();
                }
            }
        } else if line.starts_with("*** End of File") {
            // Hunk terminator; keep current file open for finish.
        } else if line.starts_with("*** ") {
            out.extend(current.take().map(Current::finish));
        } else if let Some(cur) = current.as_mut() {
            if line.starts_with("@@") {
                cur.flush();
            } else if let Some(rest) = line.strip_prefix('-') {
                cur.old.push(rest);
            } else if let Some(rest) = line.strip_prefix('+') {
                cur.new.push(rest);
            } else {
                let rest = line.strip_prefix(' ').unwrap_or(line);
                cur.old.push(rest);
                cur.new.push(rest);
            }
        }
    }
    out.extend(current.take().map(Current::finish));
    out
}

/// Strictly checks whether a repo-relative path is an eligible Markdown doc:
/// `README.md`, `CHANGELOG.md`, or `docs/**/*.md` (excluding `skills/`, `SKILL.md`, hidden dirs,
/// `node_modules/`, `target/`, and traversal segments).
pub(super) fn is_eligible_doc_path(rel_path: &str) -> bool {
    let norm = rel_path.trim().replace('\\', "/");
    let norm = norm.strip_prefix("./").unwrap_or(&norm);
    if norm.is_empty() || norm.starts_with('/') || norm.ends_with('/') {
        return false;
    }
    let segments: Vec<&str> = norm.split('/').collect();
    if segments.iter().any(|seg| {
        seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || seg.starts_with('.')
            || seg.eq_ignore_ascii_case("skills")
            || seg.eq_ignore_ascii_case("node_modules")
            || seg.eq_ignore_ascii_case("target")
    }) {
        return false;
    }
    let Some(&file_name) = segments.last() else {
        return false;
    };
    if !ends_with_md(file_name) || file_name.eq_ignore_ascii_case("skill.md") {
        return false;
    }
    if segments.len() == 1 {
        file_name.eq_ignore_ascii_case("readme.md")
            || file_name.eq_ignore_ascii_case("changelog.md")
    } else {
        segments[0].eq_ignore_ascii_case("docs")
    }
}

fn profile_for_doc(rel_path: &str) -> &'static str {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if file_name.eq_ignore_ascii_case("readme.md") {
        "readme"
    } else if file_name.eq_ignore_ascii_case("changelog.md") {
        "changelog"
    } else {
        "general"
    }
}

fn lexical_clean(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => out.push(comp),
        }
    }
    Some(out)
}

fn strip_root_prefix(path: &Path, root: &Path) -> Option<String> {
    let p = footnote_core::path_map::normalize_path_key(&path.to_string_lossy());
    let r = footnote_core::path_map::normalize_path_key(&root.to_string_lossy());
    let r = r.trim_end_matches('/');
    if r.is_empty() {
        return None;
    }
    let prefix = format!("{r}/");
    let matched = if cfg!(windows) {
        p.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    } else {
        p.starts_with(&prefix)
    };
    matched.then(|| p[prefix.len()..].to_string())
}

fn resolve_eligible_doc(raw: &str, cwd: &Path, workspace_root: &Path) -> Option<(PathBuf, String)> {
    let mapped = footnote_core::path_map::map_host_path(raw.trim());
    let raw_path = Path::new(&mapped);
    if raw_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let full = if raw_path.is_absolute() {
        lexical_clean(raw_path)?
    } else {
        lexical_clean(&cwd.join(raw_path))?
    };

    let rel = strip_root_prefix(&full, workspace_root).or_else(|| {
        let canon_full = fs::canonicalize(&full).ok()?;
        let canon_root = fs::canonicalize(workspace_root).ok()?;
        strip_root_prefix(&canon_full, &canon_root)
    })?;
    if !is_eligible_doc_path(&rel) {
        return None;
    }
    Some((full, rel))
}

/// Reconstructs the pre-edit text in memory when `Edit`/`MultiEdit`/`apply_patch` chunks are
/// uniquely reversible against `after`. Returns `None` for full rewrites or ambiguous chunks.
pub(super) fn reconstruct_pre_edit(after: &str, chunks: &[EditChunk]) -> Option<String> {
    if chunks.is_empty() {
        return None;
    }
    let mut text = after.to_string();
    let mut changed = false;
    for (old, new_opt, replace_all) in chunks.iter().rev() {
        if *replace_all {
            return None;
        }
        let new = new_opt.as_deref()?;
        if old == new {
            continue;
        }
        if new.is_empty() {
            return None;
        }
        let mut matches = text.match_indices(new);
        let (pos, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        text.replace_range(pos..pos + new.len(), old);
        changed = true;
    }
    changed.then_some(text)
}

fn git_head_timeout() -> Duration {
    let default_ms = if cfg!(test) {
        5_000
    } else {
        GIT_HEAD_TIMEOUT_MS
    };
    let raised = if cfg!(debug_assertions) {
        std::env::var("FOOTNOTE_HOOK_GIT_TIMEOUT_MS").ok()
    } else {
        None
    };
    git_timeout_from(raised.as_deref(), default_ms)
}

/// Reads `HEAD:<rel_path>` via `git cat-file blob`, refusing repositories with untrusted filters
/// or unborn `HEAD`.
fn read_git_head_blob(cwd: &str, repo: &Repo, rel_path: &str) -> Option<String> {
    let Repo::Read(facts) = repo else {
        return None;
    };
    if facts.has_repo_filter || facts.head_oid.is_none() {
        return None;
    }
    if rel_path.starts_with('-') || rel_path.chars().any(char::is_control) {
        return None;
    }
    let spec = format!("HEAD:{rel_path}");
    let (code, blob) = git_run_raw(cwd, &["cat-file", "blob", &spec], git_head_timeout())?;
    if code != Some(0) || blob.len() as u64 > MAX_DOC_BYTES {
        return None;
    }
    Some(blob)
}

fn lint_eligible_file(
    full_path: &Path,
    rel_path: &str,
    chunks: &[EditChunk],
    with_against: bool,
    cwd: &str,
    repo: &Repo,
) -> Vec<HookFinding> {
    if footnote_core::no_links(full_path).is_err() {
        return Vec::new();
    }
    let Ok(meta) = fs::metadata(full_path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_DOC_BYTES {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(full_path) else {
        return Vec::new();
    };
    let source = String::from_utf8_lossy(&bytes);

    let before_source = if with_against {
        reconstruct_pre_edit(&source, chunks)
            .or_else(|| read_git_head_blob(cwd, repo, rel_path))
            .filter(|prev| prev.as_str() != source.as_ref() && prev.len() as u64 <= MAX_DOC_BYTES)
    } else {
        None
    };

    let mut temp_before = None;
    let against_path = if let Some(prev) = before_source.as_deref() {
        match tempfile::Builder::new()
            .prefix("footnote-prose-before-")
            .suffix(".md")
            .tempfile()
        {
            Ok(mut tmp) => {
                if tmp.write_all(prev.as_bytes()).is_ok() && tmp.flush().is_ok() {
                    let path = tmp.path().to_path_buf();
                    temp_before = Some(tmp);
                    Some(path)
                } else {
                    None
                }
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let profile = profile_for_doc(rel_path);
    let report = match footnote_prose_lint::check(&Check {
        paths: vec![full_path.to_path_buf()],
        profile: Some(profile.to_string()),
        packs: Vec::new(),
        against: against_path,
        max_words: None,
        format: Format::Json,
        config: false,
    }) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    drop(temp_before);

    let Ok(raw_findings) = serde_json::from_str::<Vec<RawFinding>>(&report.stdout) else {
        return Vec::new();
    };
    if raw_findings.is_empty() {
        return Vec::new();
    }

    let after_lines: Vec<&str> = source.lines().collect();
    let before_lines: Vec<&str> = before_source
        .as_deref()
        .map(|s| s.lines().collect())
        .unwrap_or_default();

    let mut out = Vec::new();
    for raw in raw_findings {
        let Some(severity) = parse_hook_severity(&raw.severity) else {
            continue;
        };
        let is_diff_rule = matches!(
            raw.id.as_str(),
            "D1-number" | "D2-code" | "D3-url" | "D4-identifier" | "D5-negation"
        );
        let line_text = if is_diff_rule {
            before_lines
                .get(raw.line.saturating_sub(1))
                .copied()
                .unwrap_or_default()
        } else {
            after_lines
                .get(raw.line.saturating_sub(1))
                .copied()
                .unwrap_or_default()
        };
        let col = compute_column(&raw.id, &raw.msg, line_text);
        out.push(HookFinding {
            severity,
            file: rel_path.to_string(),
            line: raw.line.max(1),
            col,
            id: sanitize_inline(&raw.id, 32),
            verb: sanitize_inline(&raw.verb, 24),
            msg: sanitize_inline(&raw.msg, 96),
        });
    }
    out
}

fn sanitize_inline(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if !out.is_empty() && !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(mapped);
            last_space = false;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim_end().to_string()
}

/// Formats and caps findings into compact advisory context (`None` when empty or budget too small).
pub(super) fn format_findings(
    findings: &mut [HookFinding],
    single_file: Option<&str>,
    limit: usize,
    budget_bytes: usize,
) -> Option<String> {
    if findings.is_empty() || limit == 0 || budget_bytes == 0 {
        return None;
    }
    findings.sort_by(|a, b| {
        (a.severity, &a.file, a.line, a.col, &a.id)
            .cmp(&(b.severity, &b.file, b.line, b.col, &b.id))
    });
    let total = findings.len();
    let cap = limit.min(total);
    let mut lines: Vec<String> = Vec::with_capacity(cap);
    for f in findings.iter().take(cap) {
        lines.push(format!(
            "- {} {}:{}:{} {} [{}]: {}",
            f.severity.label(),
            f.file,
            f.line,
            f.col,
            f.id,
            f.verb,
            f.msg
        ));
    }

    let target_hint = single_file.unwrap_or("<files>");
    let build = |count: usize| -> String {
        let header = match single_file {
            Some(path) if count == total => {
                let noun = if total == 1 { "finding" } else { "findings" };
                format!("Footnote prose-lint ({path}: {total} {noun}, advisory only):")
            }
            Some(path) => {
                format!(
                    "Footnote prose-lint ({path}: showing {count} of {total} findings, advisory only):"
                )
            }
            None if count == total => {
                let noun = if total == 1 { "finding" } else { "findings" };
                format!("Footnote prose-lint ({total} {noun} across edited docs, advisory only):")
            }
            None => {
                format!(
                    "Footnote prose-lint (showing {count} of {total} findings across edited docs, advisory only):"
                )
            }
        };
        let mut text = header;
        for line in &lines[..count] {
            text.push('\n');
            text.push_str(line);
        }
        if total > count {
            text.push_str(&format!(
                "\n(+{} more; run `footnote prose-lint check {target_hint}`)",
                total - count
            ));
        }
        text
    };

    for count in (1..=lines.len()).rev() {
        let candidate = build(count);
        if candidate.len() <= budget_bytes {
            return Some(candidate);
        }
    }
    None
}

/// Computes an accurate 1-based character column on `line` for a finding.
pub(super) fn compute_column(rule_id: &str, msg: &str, line: &str) -> usize {
    if line.is_empty() {
        return 1;
    }
    let byte_to_col = |byte_idx: usize| -> usize {
        line.get(..byte_idx)
            .map_or(1, |prefix| prefix.chars().count() + 1)
    };
    let masked = mask_inline_code_and_urls(line);

    let found_byte = match rule_id {
        "P6-dash" | "P6-dash-density" => masked
            .find('\u{2014}')
            .or_else(|| masked.find(" \u{2013} ").map(|i| i + 1)),
        "P8-quotes" => masked.find(['\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}']),
        "P14-emoji" => {
            masked.find(|c: char| matches!(c, '\u{1f300}'..='\u{1faff}' | '\u{2600}'..='\u{27bf}'))
        }
        "P7-label" | "P15-bold-bullets" => line.find("**"),
        "D1-number" | "D2-code" | "D3-url" | "D4-identifier" => {
            extract_backtick_fact(msg).and_then(|fact| find_fact_in_line(line, rule_id, fact))
        }
        "P1-chatbot" => find_any_phrase(&masked, P1_PHRASES),
        "P2-ai-word" => find_any_phrase(&masked, P2_PHRASES),
        "P3-filler" => find_any_phrase(&masked, P3_PHRASES),
        "P4-framing" => find_any_phrase(&masked, P4_PHRASES),
        "P5-hedge" => find_any_phrase(&masked, P5_PHRASES),
        "P11-ing-tail" => find_any_phrase(&masked, P11_PHRASES),
        "P12-vague-attr" => find_any_phrase(&masked, P12_PHRASES),
        "P13-cutoff" => find_any_phrase(&masked, P13_PHRASES),
        _ => None,
    };

    if let Some(idx) = found_byte {
        return byte_to_col(idx);
    }
    // Fallback: first non-whitespace character on the line (1-based).
    line.char_indices()
        .find(|&(_, c)| !c.is_whitespace())
        .map_or(1, |(i, _)| byte_to_col(i))
}

fn mask_inline_code_and_urls(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        if rest.starts_with('`') {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            let (marker, body) = rest.split_at(ticks);
            let span_len = body.find(marker).map_or(ticks, |e| e + 2 * ticks);
            let (span, after) = rest.split_at_checked(span_len).unwrap_or((rest, ""));
            out.extend(std::iter::repeat_n(' ', span.len()));
            rest = after;
            continue;
        }
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest
                .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | '>' | '"' | ']'))
                .unwrap_or(rest.len());
            let (span, after) = rest.split_at_checked(end).unwrap_or((rest, ""));
            out.extend(std::iter::repeat_n(' ', span.len()));
            rest = after;
            continue;
        }
        let len = c.len_utf8();
        out.push(c);
        rest = &rest[len..];
    }
    out
}

fn extract_backtick_fact(msg: &str) -> Option<&str> {
    let (_, after) = msg.split_once('`')?;
    let (fact, _) = after.split_once('`')?;
    (!fact.is_empty()).then_some(fact)
}

fn find_fact_in_line(line: &str, rule_id: &str, fact: &str) -> Option<usize> {
    if let Some(pos) = line.find(fact) {
        return Some(pos);
    }
    if rule_id == "D1-number" {
        // `facts.rs` normalizes `8 ms` into `8ms` and strips commas from digits.
        let digit_len = fact
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(fact.len());
        let (digits, unit) = fact.split_at(digit_len);
        if !digits.is_empty() {
            if !unit.is_empty() {
                let spaced = format!("{digits} {unit}");
                if let Some(pos) = find_ascii_ci(line, &spaced) {
                    return Some(pos);
                }
            }
            if let Some(pos) = line.find(digits) {
                return Some(pos);
            }
        }
    }
    find_ascii_ci(line, fact)
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let low_h = haystack.to_ascii_lowercase();
    let low_n = needle.to_ascii_lowercase();
    let pos = low_h.find(&low_n)?;
    haystack.is_char_boundary(pos).then_some(pos)
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'\''
}

fn find_any_phrase(masked: &str, phrases: &[&str]) -> Option<usize> {
    let lower = masked.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best: Option<usize> = None;
    for phrase in phrases {
        let mut search_from = 0;
        while let Some(rel) = lower.get(search_from..)?.find(phrase) {
            let pos = search_from + rel;
            let end = pos + phrase.len();
            let left_ok = !phrase.as_bytes().first().is_some_and(|b| is_word_byte(*b))
                || pos == 0
                || !is_word_byte(bytes[pos - 1]);
            let right_ok = !phrase.as_bytes().last().is_some_and(|b| is_word_byte(*b))
                || end >= bytes.len()
                || !is_word_byte(bytes[end]);
            if left_ok && right_ok && masked.is_char_boundary(pos) {
                best = Some(best.map_or(pos, |cur| cur.min(pos)));
                break;
            }
            search_from = pos + 1;
        }
    }
    best
}

const P1_PHRASES: &[&str] = &[
    "i hope this helps",
    "great question",
    "you're absolutely right",
    "certainly!",
    "certainly !",
    "of course!",
    "of course !",
    "as an ai",
    "let me know if you",
    "happy to help",
];

const P2_PHRASES: &[&str] = &[
    "delve",
    "delves",
    "delved",
    "pivotal",
    "tapestry",
    "testament",
    "underscore",
    "underscores",
    "showcase",
    "showcases",
    "showcasing",
    "fostering",
    "garner",
    "interplay",
    "intricate",
    "vibrant",
    "seamless",
    "seamlessly",
    "leverage",
    "leverages",
    "leveraging",
    "utilize",
    "utilizes",
    "utilizing",
    "facilitate",
    "facilitates",
    "facilitating",
    "elevate",
    "empower",
    "empowers",
    "empowering",
    "unlock",
    "unlocks",
    "unlocking",
    "game-changer",
    "gamechanger",
    "cutting-edge",
    "groundbreaking",
    "realm",
    "embark",
    "holistic",
    "synergy",
    "paradigm",
    "boasts",
    "additionally",
    "bolster",
    "bolsters",
    "bolstered",
    "bolstering",
    "deep dive",
    "enduring",
    "enhance",
    "enhances",
    "enhancing",
    "exemplify",
    "exemplifies",
    "exemplifying",
    "meticulous",
    "meticulously",
    "nestled",
    "renowned",
    "breathtaking",
    "must-visit",
    "stunning",
    "profound",
    "profoundly",
    "quietly",
    "indelible",
];

const P3_PHRASES: &[&str] = &[
    "in order to",
    "due to the fact that",
    "it is important to note that",
    "it is worth noting that",
    "it's worth noting",
    "serves as",
    "stands as",
    "at the end of the day",
    "in today's",
    "functions as",
    "operates as",
    "setting the stage for",
    "evolving landscape",
    "indelible mark",
    "continues to thrive",
    "the future looks bright",
    "exciting times ahead",
    "step in the right direction",
    "in the heart of",
    "diverse array",
    "here's the thing",
    "the hard part is",
];

const P4_PHRASES: &[&str] = &[
    "not just",
    "not only",
    "not merely",
    "play a",
    "plays a",
    "played a",
    "playing a",
    "play an",
    "plays an",
    "played an",
    "playing an",
    "it is not",
    "this is not",
    "that is not",
    "it's not",
    "that's not",
    "it isn't",
    "this isn't",
    "that isn't",
];

const P5_PHRASES: &[&str] = &[
    "could potentially",
    "might potentially",
    "may potentially",
    "could possibly",
    "might possibly",
    "may possibly",
    "potentially could",
];

const P11_PHRASES: &[&str] = &[
    ", highlighting",
    ", underscoring",
    ", emphasizing",
    ", ensuring",
    ", reflecting",
    ", symbolizing",
    ", cultivating",
    ", fostering",
    ", encompassing",
    ", showcasing",
    ", contributing to",
];

const P12_PHRASES: &[&str] = &[
    "experts argue",
    "experts believe",
    "experts cite",
    "experts suggest",
    "experts note",
    "experts say",
    "observers argue",
    "observers believe",
    "observers suggest",
    "observers note",
    "observers say",
    "critics argue",
    "critics believe",
    "critics cite",
    "critics suggest",
    "critics note",
    "critics say",
    "researchers argue",
    "researchers believe",
    "researchers cite",
    "researchers suggest",
    "researchers note",
    "researchers say",
    "analysts argue",
    "analysts believe",
    "analysts cite",
    "analysts suggest",
    "analysts note",
    "analysts say",
    "industry reports suggest",
    "industry reports show",
    "industry reports indicate",
    "several publications",
];

const P13_PHRASES: &[&str] = &[
    "while specific details are limited",
    "as of my cutoff",
    "as of my knowledge cutoff",
    "as of my last cutoff",
    "as of my last knowledge cutoff",
    "up to my last training",
    "based on available information",
];
