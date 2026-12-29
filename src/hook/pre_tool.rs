#[cfg(feature = "library")]
use super::workspace::{product_enabled, sanitize_doc_site};
use super::{
    Event, Session, Settings,
    budget::{
        MemoryFitPolicy, MemoryLineStyle, TurnAllocator, TurnSection, build_recall_query,
        clean_path_candidate, extract_task_signals, passes_floors, recall_relevance_prob,
        strip_cwd_prefix,
    },
    context,
    daemon::recall,
    delivery::{
        SharedDeliverySync, TurnIntent, load_session, merge_impact_shown, resolve_turn_state,
        safe_session_id, session_path,
    },
    git::project_of,
    impact_memory::{DirectCallerRef, indirect_memories_for_edit_with_conn},
    note_recall_outcome,
    post_tool::has_memory_tag,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

pub(super) const TOOL_MOMENT_LIMIT: usize = 3;
pub(super) const TOOL_MOMENT_DEPENDENTS_LIMIT: usize = 6;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_MAX_FILE_BYTES: u64 = 256 * 1024;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_MAX_SITES: usize = 4;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_MAX_CHARS: usize = 240;
#[cfg(feature = "library")]
pub(super) const JIT_DOCS_SCORE: f64 = 0.80;

#[cfg(feature = "library")]
fn import_lang(ext: &str) -> Option<&'static str> {
    match ext {
        "rs" => Some("rust"),
        "py" | "pyi" => Some("python"),
        "go" => Some("go"),
        "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
        "ts" | "mts" | "cts" => Some("typescript"),
        "tsx" => Some("tsx"),
        _ => None,
    }
}

#[cfg(feature = "library")]
fn is_import_ext(ext: &str) -> bool {
    import_lang(ext).is_some()
}

#[cfg(all(feature = "library", feature = "code"))]
fn go_doc_name(path: &str) -> Option<String> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let host = segs.first()?;
    if !host.contains('.') {
        return None;
    }
    let candidate =
        if matches!(*host, "github.com" | "gitlab.com" | "bitbucket.org") && segs.len() >= 3 {
            segs[2]
        } else {
            segs.last().copied().unwrap_or("")
        };
    let clean = candidate
        .split('.')
        .next()
        .unwrap_or(candidate)
        .to_ascii_lowercase();
    (!clean.is_empty()).then_some(clean)
}

#[cfg(all(feature = "library", feature = "code"))]
pub(super) fn extract_file_imports_from_text(ext: &str, text: &str) -> Vec<(String, String)> {
    let Some(lang) = import_lang(ext) else {
        return Vec::new();
    };
    let text = &text[..text.floor_char_boundary(JIT_DOCS_MAX_FILE_BYTES as usize)];
    let mut out = std::collections::BTreeSet::new();
    for (src_lang, pkg) in footnote_code::imports_in_source(lang, text) {
        match src_lang {
            "rust" => {
                out.insert(("cargo".into(), pkg.to_ascii_lowercase()));
            }
            "python" => {
                out.insert(("pypi".into(), footnote_code::pypi_name(&pkg)));
            }
            "go" => {
                if let Some(name) = go_doc_name(&pkg) {
                    out.insert(("go".into(), name));
                }
            }
            _ => {
                out.insert(("npm".into(), pkg));
            }
        }
    }
    out.into_iter().take(64).collect()
}

#[cfg(all(feature = "library", not(feature = "code")))]
pub(super) fn extract_file_imports_from_text(_ext: &str, _text: &str) -> Vec<(String, String)> {
    Vec::new()
}

#[cfg(feature = "library")]
pub(super) fn extract_file_imports(path: &Path) -> Vec<(String, String)> {
    use std::io::Read;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !is_import_ext(&ext) {
        return Vec::new();
    }
    if footnote_core::no_links(path).is_err() {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file
        .take(JIT_DOCS_MAX_FILE_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Vec::new();
    }
    extract_file_imports_from_text(&ext, &String::from_utf8_lossy(&bytes))
}

/// Anchored memories for an edited file, in scope and not yet shown: the unfiltered count (for the skip reason) and the
/// rows to show. Opens `memory.db` read-only, so it can run on its own thread.
fn anchored_memories_for_edit(
    db: &Path,
    anchor: &str,
    project: &str,
    shown: &[i64],
) -> Result<(rusqlite::Connection, usize, Vec<Value>)> {
    let conn = crate::app::open(db, false)?;
    let (raw_count, list) =
        crate::mcp_shared::anchored_edit_memories(&conn, anchor, project, shown)?;
    Ok((conn, raw_count, list))
}

/// The edit anchor as a repo-relative path for JIT doc hints, rejecting files outside the project root.
#[cfg(feature = "library")]
fn doc_hint_anchor(anchor: &str) -> Option<String> {
    #[cfg(feature = "code")]
    {
        code_graph_anchor(anchor)
    }
    #[cfg(not(feature = "code"))]
    {
        use std::path::Component;
        let trimmed = anchor.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || trimmed.chars().any(char::is_control)
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
        {
            return None;
        }
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return None;
        }
        let normalized = trimmed.replace('\\', "/");
        let mut parts = Vec::new();
        for comp in Path::new(&normalized).components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_str()?;
                    if s.is_empty() || s.contains(':') {
                        return None;
                    }
                    parts.push(s);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        (!parts.is_empty()).then(|| parts.join("/"))
    }
}

#[cfg(feature = "library")]
pub(super) fn probe_jit_doc_hints_with_text(
    state: &Path,
    cwd: &Path,
    anchor: &str,
    already_shown: &[String],
    cached_text: Option<&str>,
) -> Vec<String> {
    let Some(rel_anchor) = doc_hint_anchor(anchor) else {
        return Vec::new();
    };
    if !product_enabled(state, "library") {
        return Vec::new();
    }
    let entries = crate::docs::entries(state);
    if entries.is_empty() {
        return Vec::new();
    }
    let target = cwd.join(rel_anchor);
    let imports = if let Some(text) = cached_text {
        let ext = target
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if is_import_ext(&ext) {
            extract_file_imports_from_text(&ext, text)
        } else {
            Vec::new()
        }
    } else {
        extract_file_imports(&target)
    };
    if imports.is_empty() {
        return Vec::new();
    }
    crate::docs::ready_direct_sites_from(state, &entries, &imports, already_shown)
        .into_iter()
        .take(JIT_DOCS_MAX_SITES)
        .collect()
}

#[cfg(feature = "library")]
pub(super) fn format_jit_doc_hint(anchor: &str, sites: &[String]) -> Option<(String, Vec<String>)> {
    let prefix = format!("Cached Library docs for {anchor} imports: ");
    let suffix = " (use footnote_recall(all=true))";
    let max_inner = JIT_DOCS_MAX_CHARS.saturating_sub(prefix.len() + suffix.len());
    let mut kept = Vec::new();
    let mut inner_len = 0usize;
    for raw in sites {
        let Some(clean) = sanitize_doc_site(raw) else {
            continue;
        };
        if kept.iter().any(|s: &String| s.eq_ignore_ascii_case(&clean)) {
            continue;
        }
        let sep = if kept.is_empty() { 0 } else { 2 };
        if inner_len + sep + clean.len() <= max_inner {
            inner_len += sep + clean.len();
            kept.push(clean);
        } else {
            break;
        }
    }
    if kept.is_empty() {
        return None;
    }
    let line = format!("{prefix}{}{suffix}", kept.join(", "));
    Some((line, kept))
}

pub(super) use crate::run::hook_tool_name;
pub(super) use crate::run::tool_input_object as hook_tool_input;
#[cfg(feature = "library")]
pub(super) use crate::run::tool_input_value as hook_tool_input_value;

pub(super) fn is_edit_tool(tool: &str) -> bool {
    crate::run::is_known_edit_tool(tool)
}

pub(super) use super::shell::is_shell_tool;

pub(super) fn is_create_issue_tool(tool: &str) -> bool {
    let low = tool.to_ascii_lowercase();
    low == "create_issue" || low.ends_with("__create_issue") || low.ends_with(".create_issue")
}

pub(super) use crate::mcp_shared::is_non_personal_in_scope;

pub(super) fn merge_tool_context(
    e: &Event,
    lean_out: Option<Value>,
    text: String,
) -> Option<Value> {
    if text.is_empty() {
        return lean_out;
    }
    let Some(mut v) = lean_out else {
        return context(e, text);
    };
    if e.agy {
        if e.name == "PreToolUse" {
            if let Some(obj) = v.as_object_mut() {
                obj.entry("decision").or_insert_with(|| json!("allow"));
                let merged = match obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    Some(existing) => format!("{existing}\n{text}"),
                    None => text,
                };
                obj.insert("reason".to_string(), json!(merged));
            }
        } else if !matches!(e.name.as_str(), "PostToolUse" | "PostToolUseFailure") {
            v["injectSteps"] = json!([{"systemMessage": {"systemMessage": text}}]);
        }
    } else if let Some(out) = v["hookSpecificOutput"].as_object_mut() {
        let merged = match out
            .get("additionalContext")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(existing) => format!("{existing}\n{text}"),
            None => text,
        };
        out.insert("additionalContext".to_string(), json!(merged));
    } else if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "hookSpecificOutput".to_string(),
            json!({"hookEventName": e.name, "additionalContext": text}),
        );
    } else {
        return context(e, text);
    }
    Some(v)
}

pub(super) fn extract_edit_path(
    input: &serde_json::Map<String, Value>,
    cwd: &str,
) -> Option<String> {
    let raw = [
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
    .filter(|s| !s.is_empty())?;
    edit_anchor(raw, cwd)
}

/// A tool's file path as a repo-relative anchor (`src/hook.rs`), from an absolute or relative path.
pub(super) fn edit_anchor(raw: &str, cwd: &str) -> Option<String> {
    edit_anchor_with(raw, cwd, footnote_core::path_map::map_host_path)
}

pub(super) fn edit_anchor_with(
    raw: &str,
    cwd: &str,
    map: impl Fn(&str) -> String,
) -> Option<String> {
    let mapped = map(raw.trim());
    let cwd_norm = cwd.trim().replace('\\', "/");
    let cwd_norm = cwd_norm.trim_end_matches('/');
    clean_path_candidate(&mapped, cwd_norm).or_else(|| {
        let norm = mapped.replace('\\', "/");
        let rel = strip_cwd_prefix(&norm, cwd_norm);
        footnote_memory::anchor(&rel).filter(|a| !a.ends_with('/'))
    })
}

pub(super) use crate::mcp_shared::{EditChange, EditChunk};

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "code", derive(serde::Serialize))]
pub(super) struct PlannedEdit {
    pub(super) anchor: String,
    pub(super) change: Option<EditChange>,
}

pub(super) fn input_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
}

pub(super) fn edit_chunk(obj: &serde_json::Map<String, Value>) -> Option<EditChunk> {
    let old = input_str(
        obj,
        &[
            "old_string",
            "oldString",
            "old_str",
            "Target",
            "TargetContent",
            "target_content",
        ],
    )?;
    let new = input_str(
        obj,
        &[
            "new_string",
            "newString",
            "new_str",
            "Replacement",
            "ReplacementContent",
            "replacement_content",
        ],
    );
    let all = ["replace_all", "replaceAll", "AllowMultiple"]
        .iter()
        .any(|k| obj.get(*k).and_then(Value::as_bool) == Some(true));
    Some((old.to_string(), new.map(str::to_string), all))
}

/// The files an edit tool call changes and how, from its input: Claude Code `Edit` / `MultiEdit` / `Write`, Antigravity
/// `edit_file` (`Path`, `Target`, `Replacement`) and `write_file` (`Path`, `Content`, `Overwrite` or `Append`) plus the
/// older `replace_file_content` / `multi_replace_file_content` / `write_to_file`, and Codex `apply_patch` (the patch
/// text in `command`). A path without readable old or new text keeps `change: None`.
pub(super) fn planned_edits(input: &serde_json::Map<String, Value>, cwd: &str) -> Vec<PlannedEdit> {
    if let Some(patch) = input_str(input, &["command", "input", "patch"])
        .filter(|p| p.trim_start().starts_with("*** Begin Patch"))
    {
        return parse_apply_patch(patch, cwd);
    }
    let Some(anchor) = extract_edit_path(input, cwd) else {
        return vec![];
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
    // Antigravity `write_file` sends `Append` as a bool or a string: appending changes no existing definition.
    let append = input
        .get("Append")
        .is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"));
    let change = if append {
        None
    } else if chunks.is_empty() {
        input_str(
            input,
            &["content", "Content", "CodeContent", "file_text", "contents"],
        )
        .map(|c| EditChange::Rewrite(c.to_string()))
    } else {
        Some(EditChange::Replace(chunks))
    };
    vec![PlannedEdit { anchor, change }]
}

/// The updated files of a Codex `apply_patch` envelope, each hunk as `(old, new)` text: context and `-` lines on the
/// old side, context and `+` lines on the new side. Added files have no old text and report nothing.
// shortcut: a deleted file (`*** Delete File:`) is skipped, not reported with all its definitions; add it if agents
// delete shared code through patches.
pub(super) fn parse_apply_patch(patch: &str, cwd: &str) -> Vec<PlannedEdit> {
    struct Hunks<'a> {
        anchor: String,
        chunks: Vec<EditChunk>,
        old: Vec<&'a str>,
        new: Vec<&'a str>,
    }
    impl Hunks<'_> {
        fn flush(&mut self) {
            if !self.old.is_empty() {
                self.chunks
                    .push((self.old.join("\n"), Some(self.new.join("\n")), false));
            }
            self.old.clear();
            self.new.clear();
        }
        fn finish(mut self) -> PlannedEdit {
            self.flush();
            let change = (!self.chunks.is_empty()).then_some(EditChange::Replace(self.chunks));
            PlannedEdit {
                anchor: self.anchor,
                change,
            }
        }
    }
    let mut out = Vec::new();
    let mut current: Option<Hunks<'_>> = None;
    for line in patch.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            out.extend(current.take().map(Hunks::finish));
            current = edit_anchor(path.trim(), cwd).map(|anchor| Hunks {
                anchor,
                chunks: Vec::new(),
                old: Vec::new(),
                new: Vec::new(),
            });
        } else if line.starts_with("*** Move to: ") || line.starts_with("*** End of File") {
            // The hunks still belong to the file being updated.
        } else if line.starts_with("*** ") {
            out.extend(current.take().map(Hunks::finish));
        } else if let Some(h) = current.as_mut() {
            if line.starts_with("@@") {
                h.flush();
            } else if let Some(rest) = line.strip_prefix('-') {
                h.old.push(rest);
            } else if let Some(rest) = line.strip_prefix('+') {
                h.new.push(rest);
            } else {
                let rest = line.strip_prefix(' ').unwrap_or(line);
                h.old.push(rest);
                h.new.push(rest);
            }
        }
    }
    out.extend(current.take().map(Hunks::finish));
    out
}

/// Most impact lines one edit adds (#417): the highest radius first.
#[cfg(feature = "code")]
pub(super) const TOOL_MOMENT_IMPACT_LIMIT: usize = 3;
/// Impact line hashes remembered per session.
pub(super) const IMPACT_SHOWN_CAP: usize = 64;

/// Collect changed ranges and optional cached anchor text across planned edits using guarded reads.
#[cfg(feature = "code")]
type OwnedEditSite = (String, String, Vec<footnote_code::LineRange>);

/// The edit anchor as a code-graph path relative to the project root, or `None` for a file outside it (an absolute
/// path such as a linked worktree, or `../`): such a file cannot be in this project's graph (#602).
#[cfg(feature = "code")]
fn code_graph_anchor(anchor: &str) -> Option<String> {
    footnote_code::normalize_rel_path(anchor).ok()
}

#[cfg(feature = "code")]
fn collect_edit_sites(
    cwd: &Path,
    primary_anchor: &str,
    plans: &[PlannedEdit],
) -> (Vec<OwnedEditSite>, Option<String>) {
    let mut owned = Vec::new();
    let mut primary_text: Option<String> = None;
    for plan in plans {
        let Some(change) = &plan.change else {
            continue;
        };
        // A file outside the project is not in its graph (#602).
        let Some(rel) = code_graph_anchor(&plan.anchor) else {
            continue;
        };
        // A new file has no callers yet; a FIFO, device, symlink, ignored or oversized file is not read.
        let Some(current) = footnote_code::radius::read_source(cwd, &rel) else {
            continue;
        };
        if primary_text.is_none() && rel == primary_anchor {
            primary_text = Some(current.clone());
        }
        let ranges = change.ranges(&current);
        if !ranges.is_empty() {
            owned.push((rel, current, ranges));
        }
    }
    (owned, primary_text)
}

/// Evaluate definition impact radius on pre-collected edit sites using an open code-graph reader.
#[cfg(feature = "code")]
fn edit_impact_from_owned(
    conn: &rusqlite::Connection,
    owned: &[OwnedEditSite],
    shown: &[String],
) -> (Vec<(String, String)>, Vec<String>, Vec<DirectCallerRef>) {
    use footnote_code::EditSite;
    if owned.is_empty() {
        return (vec![], vec![], vec![]);
    }
    let sites: Vec<EditSite<'_>> = owned
        .iter()
        .map(|(path, current, ranges)| EditSite {
            path,
            ranges,
            current: Some(current),
        })
        .collect();
    let Ok(impact) = footnote_code::edit_impact_in(conn, &sites) else {
        return (vec![], vec![], vec![]);
    };
    let mapped: Vec<String> = owned
        .iter()
        .map(|(path, _, _)| path.replace('\\', "/"))
        .filter(|p| !impact.unmapped.contains(p))
        .collect();
    let direct_callers = impact
        .direct_callers
        .into_iter()
        .map(|c| DirectCallerRef {
            path: c.path,
            name: c.name,
            is_test: c.is_test,
        })
        .collect();
    (
        unshown_impact_lines(&impact.symbols, shown),
        mapped,
        direct_callers,
    )
}

#[cfg(feature = "code")]
struct DaemonImpactReply {
    lines: Vec<(String, String)>,
    mapped: Vec<String>,
    deps: Vec<String>,
    direct_callers: Vec<DirectCallerRef>,
    memories: DaemonEditMemories,
}

#[cfg(feature = "code")]
#[derive(serde::Deserialize)]
struct DaemonEditMemories {
    raw_count: usize,
    direct: Vec<Value>,
    indirect: Vec<Value>,
}

#[cfg(feature = "code")]
fn daemon_edit_impact(
    state: &Path,
    mem_db: &Path,
    cwd: &str,
    anchor: &str,
    plans: &[PlannedEdit],
    shown: &[String],
    memories_shown: &[i64],
) -> Option<DaemonImpactReply> {
    // The daemon rejects paths outside the project. Preserve the local fallback in that case.
    let graph_anchor = code_graph_anchor(anchor)?;
    let plans: Vec<&PlannedEdit> = plans
        .iter()
        .filter(|plan| plan.change.is_some() && code_graph_anchor(&plan.anchor).is_some())
        .collect();
    if plans.len() > 32 {
        return None;
    }
    let args = json!({
        "root": cwd,
        "anchor": graph_anchor,
        "dependents_limit": TOOL_MOMENT_DEPENDENTS_LIMIT + 1,
        "plans": plans,
        "memory_anchor": anchor,
        "shown": memories_shown,
    });
    if serde_json::to_vec(&args).ok()?.len() > crate::mcp_shared::MAX_LINE / 4 {
        return None;
    }
    let reply = super::daemon::call_running_daemon(
        state,
        mem_db,
        "footnote_edit_impact",
        &args,
        std::time::Duration::from_millis(250),
    )?;
    let raw_lines = reply["impact_lines"].as_array()?;
    let raw_mapped = reply["mapped"].as_array()?;
    let raw_deps = reply["dependents"].as_array()?;
    let lines: Vec<(String, String)> = raw_lines
        .iter()
        .filter_map(|pair| {
            let arr = pair.as_array()?;
            let line = arr.first()?.as_str()?.to_string();
            let key = arr.get(1)?.as_str()?.to_string();
            (!shown.contains(&key)).then_some((line, key))
        })
        .take(TOOL_MOMENT_IMPACT_LIMIT)
        .collect();
    let mapped: Vec<String> = raw_mapped
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let deps: Vec<String> = raw_deps
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let direct_callers: Vec<DirectCallerRef> = reply["direct_callers"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    Some(DirectCallerRef {
                        path: c["path"].as_str()?.to_string(),
                        name: c["name"].as_str().unwrap_or_default().to_string(),
                        is_test: c["is_test"].as_bool().unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(DaemonImpactReply {
        lines,
        mapped,
        deps,
        direct_callers,
        memories: serde_json::from_value(reply["edit_memories"].clone()).ok()?,
    })
}

/// The first `TOOL_MOMENT_IMPACT_LIMIT` impact lines not yet shown, each with its 16-hex hash: lines already in the
/// context are skipped before the limit, so they never hide the next definitions (#417).
#[cfg(feature = "code")]
pub(super) fn unshown_impact_lines(
    symbols: &[footnote_code::SymbolImpact],
    shown: &[String],
) -> Vec<(String, String)> {
    symbols
        .iter()
        .filter(|s| s.capped || s.counts.has_external_caller)
        .map(|s| {
            let line = s.line();
            let key = footnote_core::hash(line.as_bytes())[..16].to_string();
            (line, key)
        })
        .filter(|(_, key)| !shown.contains(key))
        .take(TOOL_MOMENT_IMPACT_LIMIT)
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ShellToken {
    pub(super) text: String,
    pub(super) is_operator: bool,
}

pub(super) fn shell_tokens_tagged(cmd: &str) -> Vec<ShellToken> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\'
                && q == '"'
                && let Some(escaped) = chars.next()
            {
                cur.push(escaped);
            } else {
                cur.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(ShellToken {
                    text: std::mem::take(&mut cur),
                    is_operator: false,
                });
            }
        } else if c == '\\'
            && matches!(chars.peek(), Some(';' | '|' | '&' | '\\'))
            && let Some(escaped) = chars.next()
        {
            // Only unescape operator chars and '\\' outside quotes so Windows paths stay intact.
            cur.push(escaped);
        } else if c == ';' {
            if !cur.is_empty() {
                out.push(ShellToken {
                    text: std::mem::take(&mut cur),
                    is_operator: false,
                });
            }
            out.push(ShellToken {
                text: ";".to_string(),
                is_operator: true,
            });
        } else if c == '|' {
            if !cur.is_empty() {
                out.push(ShellToken {
                    text: std::mem::take(&mut cur),
                    is_operator: false,
                });
            }
            if chars.peek() == Some(&'|') {
                chars.next();
                out.push(ShellToken {
                    text: "||".to_string(),
                    is_operator: true,
                });
            } else {
                out.push(ShellToken {
                    text: "|".to_string(),
                    is_operator: true,
                });
            }
        } else if c == '&' && chars.peek() == Some(&'&') {
            if !cur.is_empty() {
                out.push(ShellToken {
                    text: std::mem::take(&mut cur),
                    is_operator: false,
                });
            }
            chars.next();
            out.push(ShellToken {
                text: "&&".to_string(),
                is_operator: true,
            });
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(ShellToken {
            text: cur,
            is_operator: false,
        });
    }
    out
}

#[cfg(test)]
pub(super) fn shell_tokens(cmd: &str) -> Vec<String> {
    shell_tokens_tagged(cmd)
        .into_iter()
        .map(|t| t.text)
        .collect()
}

pub(super) fn extract_gh_issue_create_query(cmd: &str) -> Option<String> {
    let tokens = shell_tokens_tagged(cmd);
    let pos = tokens.windows(3).position(|w| {
        if w.iter().any(|t| t.is_operator) {
            return false;
        }
        let bin = w[0]
            .text
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        (bin == "gh" || bin == "gh.exe") && w[1].text == "issue" && w[2].text == "create"
    })?;
    let rest = &tokens[pos + 3..];
    let mut parts = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let t = &rest[i];
        if t.is_operator {
            break;
        }
        if matches!(t.text.as_str(), "-t" | "--title" | "-b" | "--body") {
            if let Some(val) = rest.get(i + 1) {
                parts.push(val.text.clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = t
            .text
            .strip_prefix("--title=")
            .or_else(|| t.text.strip_prefix("--body="))
        {
            parts.push(val.to_string());
        } else if !t.text.starts_with('-') && parts.is_empty() {
            parts.push(t.text.clone());
        }
        i += 1;
    }
    let query = parts.join(" ").trim().to_string();
    (!query.is_empty()).then_some(query)
}

pub(super) fn extract_create_issue_query(input: &serde_json::Map<String, Value>) -> Option<String> {
    let title = input
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let body = input
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let combined = match (title.is_empty(), body.is_empty()) {
        (true, true) => return None,
        (false, true) => title.to_string(),
        (true, false) => body.to_string(),
        (false, false) => format!("{title} {body}"),
    };
    Some(combined)
}

fn canonical_cwd(cwd: &str) -> std::path::PathBuf {
    let p = Path::new(cwd);
    let Ok(canon) = fs::canonicalize(p) else {
        return p.to_path_buf();
    };
    #[cfg(windows)]
    if let Some(s) = canon.to_str() {
        return std::path::PathBuf::from(
            footnote_core::path_map::strip_windows_verbatim_str(s).into_owned(),
        );
    }
    canon
}

fn is_deny_decision(v: &Value) -> bool {
    v["decision"].as_str() == Some("deny")
        || v["hookSpecificOutput"]["permissionDecision"].as_str() == Some("deny")
}

pub(super) fn handle_pre_tool_use(
    state: &Path,
    s: &Settings,
    e: &Event,
    event: &Value,
) -> Result<Option<Value>> {
    let lean_out = crate::run::pre_tool_use_hook_in(state, event);
    if lean_out.as_ref().is_some_and(is_deny_decision) {
        return Ok(lean_out);
    }
    let tool = hook_tool_name(event);
    let Some(input) = hook_tool_input(event) else {
        return Ok(lean_out);
    };

    if is_edit_tool(tool) {
        return handle_pre_tool_edit(state, s, e, input, lean_out);
    }

    let issue_query = if is_shell_tool(tool) {
        input
            .get("command")
            .or_else(|| input.get("CommandLine"))
            .and_then(Value::as_str)
            .and_then(extract_gh_issue_create_query)
    } else if is_create_issue_tool(tool) {
        extract_create_issue_query(input)
    } else {
        None
    };

    if let Some(query) = issue_query {
        return handle_pre_tool_issue_create(state, s, e, &query, lean_out);
    }

    Ok(lean_out)
}

fn handle_pre_tool_edit(
    state: &Path,
    s: &Settings,
    e: &Event,
    input: &serde_json::Map<String, Value>,
    lean_out: Option<Value>,
) -> Result<Option<Value>> {
    let cwd_path = canonical_cwd(&e.cwd);
    let cwd_str = cwd_path.to_str().unwrap_or(&e.cwd);
    let project = project_of(cwd_str);
    if project.is_empty() || project == "personal" {
        return Ok(lean_out);
    }
    let dir = state.join("memory-hook");
    let session_id = safe_session_id(&e.session);
    let path = session_path(&dir, &e.session);
    let db = s.db(state);

    let plans = planned_edits(input, cwd_str);
    #[cfg(feature = "code")]
    let anchor = extract_edit_path(input, cwd_str).or_else(|| {
        plans
            .iter()
            .find(|p| code_graph_anchor(&p.anchor).is_some())
            .or_else(|| plans.first())
            .map(|p| p.anchor.clone())
    });
    #[cfg(not(feature = "code"))]
    let anchor =
        extract_edit_path(input, cwd_str).or_else(|| plans.first().map(|p| p.anchor.clone()));
    let Some(anchor) = anchor else {
        return Ok(lean_out);
    };
    let mut st = if e.has_session_id {
        load_session(&path)
    } else {
        Session::default()
    };
    let ceiling = s.host_turn_budget();
    let intent = TurnIntent::from_tool_event(e, &st);
    if resolve_turn_state(Some(&st), &intent, ceiling, ceiling).effective_budget == 0 {
        if s.activity {
            crate::state::ensure_private_dir(&dir)?;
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
        }
        return Ok(lean_out);
    }
    // The impact radius of the edited definitions replaces the file-level dependents line; a file with no
    // definition on the edited lines (or not in the graph, or changed since indexing) keeps that line (#417).
    // Prefer the warm daemon pool when a resident daemon is running, falling back to a single local reader (#592, #597).
    // A file outside the project (another repo, a linked worktree) skips the code graph entirely (#602).
    #[cfg(feature = "code")]
    let mut via_daemon = s
        .resident
        .then(|| {
            daemon_edit_impact(
                state,
                &db,
                cwd_str,
                &anchor,
                &plans,
                &st.impact_shown,
                &st.shown,
            )
        })
        .flatten();
    #[cfg(feature = "code")]
    let remote_memories = via_daemon.is_some();
    #[cfg(not(feature = "code"))]
    let remote_memories = false;
    // The anchored-memory read runs beside the daemon round trip and the doc-hint probe below instead of ahead of
    // them: each was a serial wait on the edit's critical path (#612). Same rows, same `shown` filter.
    let memory_job = (!remote_memories && db.is_file()).then(|| {
        let (db, anchor, project, shown) = (
            db.clone(),
            anchor.clone(),
            project.clone(),
            st.shown.clone(),
        );
        std::thread::spawn(move || anchored_memories_for_edit(&db, &anchor, &project, &shown))
    });
    #[cfg(feature = "code")]
    let graph_anchor = code_graph_anchor(&anchor);
    #[cfg(feature = "code")]
    let code_db = graph_anchor
        .as_ref()
        .filter(|_| !remote_memories)
        .and_then(|_| {
            crate::app::resolve_code_db_in(state, &cwd_path)
                .ok()
                .filter(|p| p.is_file())
                .or_else(|| {
                    crate::app::resolve_code_db_in(state, Path::new(&e.cwd))
                        .ok()
                        .filter(|p| p.is_file())
                })
        });
    #[cfg(feature = "code")]
    let (impact_lines, impact_mapped, dependents, direct_callers, cached_anchor_text) =
        if let Some(reply) = via_daemon.as_mut() {
            (
                std::mem::take(&mut reply.lines),
                std::mem::take(&mut reply.mapped),
                std::mem::take(&mut reply.deps),
                std::mem::take(&mut reply.direct_callers),
                None,
            )
        } else if let (Some(db_path), Some(rel_anchor)) = (code_db.as_ref(), graph_anchor.as_ref())
        {
            let (owned, cached_text) = collect_edit_sites(&cwd_path, rel_anchor, &plans);
            let conn = footnote_code::open_reader(db_path).ok();
            let (lines, mapped, direct_callers) = conn.as_ref().map_or_else(
                || (vec![], vec![], vec![]),
                |c| edit_impact_from_owned(c, &owned, &st.impact_shown),
            );
            let deps = conn
                .as_ref()
                .filter(|_| !mapped.contains(rel_anchor))
                .and_then(|c| {
                    footnote_code::file_dependents_in(
                        c,
                        rel_anchor,
                        TOOL_MOMENT_DEPENDENTS_LIMIT + 1,
                    )
                    .ok()
                })
                .unwrap_or_default();
            (lines, mapped, deps, direct_callers, cached_text)
        } else {
            (vec![], vec![], vec![], vec![], None)
        };
    #[cfg(not(feature = "code"))]
    let (impact_lines, impact_mapped, dependents, direct_callers, cached_anchor_text) = {
        let impact_lines: Vec<(String, String)> = vec![];
        let impact_mapped: Vec<String> = vec![];
        let dependents: Vec<String> = vec![];
        let direct_callers: Vec<DirectCallerRef> = vec![];
        let cached_anchor_text: Option<String> = None;
        (
            impact_lines,
            impact_mapped,
            dependents,
            direct_callers,
            cached_anchor_text,
        )
    };
    #[cfg(not(feature = "library"))]
    let _ = cached_anchor_text;
    let dependents_line = if !dependents.is_empty() {
        let shown_deps: Vec<&str> = dependents
            .iter()
            .take(TOOL_MOMENT_DEPENDENTS_LIMIT)
            .map(String::as_str)
            .collect();
        let more = if dependents.len() > TOOL_MOMENT_DEPENDENTS_LIMIT {
            ", …"
        } else {
            ""
        };
        let line = format!(
            "Code-graph dependents of {anchor}: {}{more}",
            shown_deps.join(", ")
        );
        let key = footnote_core::hash(line.as_bytes())[..16].to_string();
        (!st.impact_shown.contains(&key)).then_some((line, key))
    } else {
        None
    };
    #[cfg(feature = "library")]
    let mut doc_hints = probe_jit_doc_hints_with_text(
        state,
        Path::new(&e.cwd),
        &anchor,
        &st.docs_shown,
        cached_anchor_text.as_deref(),
    );
    #[cfg(not(feature = "library"))]
    let mut doc_hints: Vec<String> = vec![];

    #[allow(unused_mut)]
    let (mem_conn, mut raw_count, mut memories) = match memory_job {
        Some(job) => {
            let (conn, raw, list) = job
                .join()
                .map_err(|_| anyhow::anyhow!("anchored-memory read panicked"))??;
            (Some(conn), raw, list)
        }
        None => (None, 0, vec![]),
    };
    let mut indirect_memories = if let Some(conn) = mem_conn.as_ref()
        && (!direct_callers.is_empty() || !dependents.is_empty())
    {
        indirect_memories_for_edit_with_conn(
            conn,
            &project,
            &anchor,
            &direct_callers,
            &dependents,
            &st.shown,
            &memories,
        )
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    #[cfg(feature = "code")]
    if let Some(reply) = via_daemon {
        raw_count = reply.memories.raw_count;
        memories = reply.memories.direct;
        indirect_memories = reply.memories.indirect;
    }
    if memories.is_empty()
        && indirect_memories.is_empty()
        && dependents_line.is_none()
        && doc_hints.is_empty()
        && impact_lines.is_empty()
    {
        if s.activity {
            crate::state::ensure_private_dir(&dir)?;
            note_recall_outcome(
                s,
                &dir,
                "tool_moment_skip",
                &project,
                &session_id,
                &[],
                Some(
                    if raw_count > 0 || !impact_mapped.is_empty() || !dependents.is_empty() {
                        "already_shown"
                    } else {
                        "no_match"
                    },
                ),
                0,
            );
        }
        return Ok(lean_out);
    }

    // Open SharedDeliverySync only when there is at least one candidate to arbitrate (#592).
    if e.has_session_id || s.activity {
        crate::state::ensure_private_dir(&dir)?;
    }
    let sync = e
        .has_session_id
        .then(|| SharedDeliverySync::open(&dir, &mut st, e, &project, &db, false));
    memories.retain(|m| m["id"].as_i64().is_some_and(|id| !st.shown.contains(&id)));
    indirect_memories.retain(|m| m["id"].as_i64().is_some_and(|id| !st.shown.contains(&id)));
    doc_hints.retain(|site| !st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site)));
    if memories.is_empty()
        && indirect_memories.is_empty()
        && dependents_line.is_none()
        && doc_hints.is_empty()
        && impact_lines.is_empty()
    {
        note_recall_outcome(
            s,
            &dir,
            "tool_moment_skip",
            &project,
            &session_id,
            &[],
            Some("already_shown"),
            0,
        );
        return Ok(lean_out);
    }

    let mut alloc = TurnAllocator::new(ceiling);
    alloc.set_compact_join();
    alloc.set_title(
        TurnSection::ToolMemories,
        format!("Anchored memories for {anchor}"),
    );
    let direct_len = memories.len();
    for (idx, m) in memories.into_iter().enumerate() {
        let fit = if s.pointer_packing && idx >= s.recall_full_top_k.min(TOOL_MOMENT_LIMIT) {
            MemoryFitPolicy::PointerOnly
        } else {
            MemoryFitPolicy::FullOrPointer
        };
        alloc.push_memory(
            TurnSection::ToolMemories,
            0.92 - (idx as f64) * 0.03,
            idx,
            m,
            MemoryLineStyle::ShortRecall,
            fit,
        );
    }
    for (idx, m) in indirect_memories.into_iter().enumerate() {
        let fit = if s.pointer_packing {
            MemoryFitPolicy::PointerOnly
        } else {
            MemoryFitPolicy::FullOrPointer
        };
        alloc.push_memory(
            TurnSection::ToolMemories,
            0.82 - (idx as f64) * 0.02,
            direct_len + idx,
            m,
            MemoryLineStyle::ShortRecall,
            fit,
        );
    }
    if let Some((line, key)) = &dependents_line {
        alloc.push_keyed_block(
            TurnSection::CodeDependents,
            0.85,
            0,
            Some(key.clone()),
            line.clone(),
        );
    }
    for (rank, (line, key)) in impact_lines.iter().enumerate() {
        alloc.push_keyed_block(
            TurnSection::CodeDependents,
            0.85 - (rank as f64) * 0.01,
            rank,
            Some(key.clone()),
            line.clone(),
        );
    }
    #[cfg(feature = "library")]
    let doc_hint_sites =
        if let Some((line, emitted_sites)) = format_jit_doc_hint(&anchor, &doc_hints) {
            alloc.push_block(TurnSection::DocHints, JIT_DOCS_SCORE, 0, line);
            emitted_sites
        } else {
            Vec::new()
        };
    #[cfg(not(feature = "library"))]
    let doc_hint_sites: Vec<String> = Vec::new();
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
            &doc_hint_sites,
            false,
            |st, allocated| {
                let mut delivered: Vec<String> = impact_lines
                    .iter()
                    .filter(|(line, _)| allocated.text.contains(line.as_str()))
                    .map(|(_, key)| key.clone())
                    .collect();
                if let Some((line, key)) = &dependents_line
                    && allocated.text.contains(line.as_str())
                {
                    delivered.push(key.clone());
                }
                merge_impact_shown(&mut st.impact_shown, &delivered);
            },
        )?
    } else {
        alloc.allocate_with_budget_excluding(ceiling, &[], false, false)
    };
    if allocated.text.is_empty() {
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
        return Ok(lean_out);
    }
    let hit_ids: Vec<Value> = allocated
        .memories
        .iter()
        .map(|(_, m, _)| m["id"].clone())
        .collect();
    note_recall_outcome(
        s,
        &dir,
        "tool_moment",
        &project,
        &session_id,
        &hit_ids,
        Some("file_edit"),
        hit_ids.len(),
    );
    Ok(merge_tool_context(e, lean_out, allocated.text))
}

fn handle_pre_tool_issue_create(
    state: &Path,
    s: &Settings,
    e: &Event,
    query: &str,
    lean_out: Option<Value>,
) -> Result<Option<Value>> {
    let cwd_path = canonical_cwd(&e.cwd);
    let cwd_str = cwd_path.to_str().unwrap_or(&e.cwd);
    let project = project_of(cwd_str);
    if project.is_empty() || project == "personal" {
        return Ok(lean_out);
    }
    let db = s.db(state);
    if !db.exists() {
        return Ok(lean_out);
    }
    let dir = state.join("memory-hook");
    let session_id = safe_session_id(&e.session);
    let path = session_path(&dir, &e.session);
    if e.has_session_id || s.activity {
        crate::state::ensure_private_dir(&dir)?;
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
        return Ok(lean_out);
    }
    let sync = e
        .has_session_id
        .then(|| SharedDeliverySync::open(&dir, &mut st, e, &project, &db, false));
    let signals = extract_task_signals(query, &e.cwd);
    let recall_q = build_recall_query(query, &signals);
    let mut hits = recall(state, s, &db, &project, &recall_q, &signals.anchors, 12)?;
    let mut raw_count = 0usize;
    let mut picked = Vec::new();
    if let Some(list) = hits["memories"].as_array_mut() {
        list.retain(|m| {
            is_non_personal_in_scope(m, &project)
                && passes_floors(m, s.effective_cos_floor(), s.inject_floor)
        });
        raw_count = list.len();
        list.retain(|m| m["id"].as_i64().is_some_and(|id| !st.shown.contains(&id)));
        list.sort_by_key(|m| !has_memory_tag(m, "locked"));
        list.truncate(TOOL_MOMENT_LIMIT);
        picked = list.clone();
    }
    if picked.is_empty() {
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
        return Ok(lean_out);
    }
    let mut alloc = TurnAllocator::new(ceiling);
    alloc.set_title(
        TurnSection::ToolMemories,
        "Relevant decisions and memories for issue",
    );
    for (idx, m) in picked.into_iter().enumerate() {
        let score = if has_memory_tag(&m, "locked") {
            0.95 - (idx as f64) * 0.01
        } else {
            recall_relevance_prob(&m, idx)
        };
        let fit = if s.pointer_packing && idx >= s.recall_full_top_k.min(TOOL_MOMENT_LIMIT) {
            MemoryFitPolicy::PointerOnly
        } else {
            MemoryFitPolicy::FullOrPointer
        };
        alloc.push_memory(
            TurnSection::ToolMemories,
            score,
            idx,
            m,
            MemoryLineStyle::ShortRecall,
            fit,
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
        return Ok(lean_out);
    }
    let hit_ids: Vec<Value> = allocated
        .memories
        .iter()
        .map(|(_, m, _)| m["id"].clone())
        .collect();
    let anchor_hits = allocated
        .memories
        .iter()
        .filter(|(_, m, _)| m["match"] == "anchor")
        .count();
    note_recall_outcome(
        s,
        &dir,
        "tool_moment",
        &project,
        &session_id,
        &hit_ids,
        Some("issue_create"),
        anchor_hits,
    );
    Ok(merge_tool_context(e, lean_out, allocated.text))
}

#[cfg(all(test, feature = "code"))]
mod edit_impact_scope_tests {
    use super::*;

    #[test]
    fn code_graph_anchor_rejects_files_outside_the_project() {
        for raw in [
            r"C:\other\foo.rs",
            "C:/Users/me/worktrees/app/src/App.jsx",
            "/tmp/foo.rs",
            "../outside.rs",
            r"..\outside.rs",
            "src/../../outside.rs",
        ] {
            assert_eq!(code_graph_anchor(raw), None, "{raw}");
        }
    }

    #[test]
    fn code_graph_anchor_normalizes_in_repo_files() {
        assert_eq!(
            code_graph_anchor("src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            code_graph_anchor(r"./src\lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            code_graph_anchor(&edit_anchor(r".\src\hook\pre_tool.rs", "D:/repo").unwrap())
                .as_deref(),
            Some("src/hook/pre_tool.rs")
        );
    }

    #[test]
    fn edit_outside_cwd_never_reaches_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        // A pid file makes `call_running_daemon` dial; an out-of-project anchor must return before it does.
        std::fs::write(dir.path().join("daemon.pid"), "1").unwrap();
        let mem_db = dir.path().join("memory.db");
        let cwd = "D:/repo";
        for raw in [r"C:\other\foo.rs", "/tmp/foo.rs", "../outside.rs"] {
            let anchor = edit_anchor(raw, cwd).unwrap_or_else(|| raw.to_string());
            assert_eq!(code_graph_anchor(&anchor), None, "{raw}");
            assert!(daemon_edit_impact(dir.path(), &mem_db, cwd, &anchor, &[], &[], &[]).is_none());
        }
    }

    #[test]
    fn collect_edit_sites_skips_files_outside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        let change = Some(EditChange::Replace(vec![(
            "fn a() {}".into(),
            Some("fn a() { 1; }".into()),
            false,
        )]));
        let plans = vec![
            PlannedEdit {
                anchor: r"./src\lib.rs".into(),
                change: change.clone(),
            },
            PlannedEdit {
                anchor: r"C:\other\lib.rs".into(),
                change,
            },
        ];
        let (owned, text) = collect_edit_sites(dir.path(), "src/lib.rs", &plans);
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].0, "src/lib.rs");
        assert_eq!(text.as_deref(), Some("fn a() {}\nfn b() {}\n"));
    }

    #[test]
    fn apply_patch_with_out_of_repo_first_file_still_emits_in_repo_impact() {
        let t = tempfile::tempdir().unwrap();
        let (state, repo, _lib) = super::super::tests::impact_fixture(t.path());
        let db = state.join("memory.db");
        {
            let mut c = crate::app::open(&db, true).unwrap();
            crate::memory::remember(
                &mut c,
                &json!([
                    {
                        "text": "Keep outside.rs untouched.",
                        "kind": "fact",
                        "scope": super::super::project_of(&repo.to_string_lossy()),
                        "observed_at": "2026-11-25",
                        "code": ["C:/other/outside.rs"]
                    }
                ]),
                &[],
                "cli",
            )
            .unwrap();
        }
        let settings = Settings {
            resident: false,
            ..Default::default()
        };
        let patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: C:/other/outside.rs\n",
            "@@\n",
            "-old\n",
            "+new\n",
            "*** Update File: src/lib.rs\n",
            "@@\n",
            "-pub fn helper() -> u32 {\n",
            "+pub fn helper() -> u32 { // edited\n",
            "*** End Patch\n",
        );
        let ev = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "patch-out-then-in",
            "cwd": repo.to_string_lossy(),
            "tool_name": "apply_patch",
            "tool_input": {"command": patch}
        });
        let resp = super::super::handle(&state, &settings, &ev)
            .unwrap()
            .expect("in-repo impact should be emitted");
        let ctx = resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("helper"), "{ctx}");

        // When every patched file is out of repo, anchored memories still use plans.first().
        let only_out = concat!(
            "*** Begin Patch\n",
            "*** Update File: C:/other/outside.rs\n",
            "@@\n",
            "-old\n",
            "+new\n",
            "*** End Patch\n",
        );
        let ev_out = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "patch-only-out",
            "cwd": repo.to_string_lossy(),
            "tool_name": "apply_patch",
            "tool_input": {"command": only_out}
        });
        let resp_out = super::super::handle(&state, &settings, &ev_out)
            .unwrap()
            .expect("out-of-repo anchored memory should still be emitted");
        let ctx_out = resp_out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx_out.contains("Keep outside.rs untouched"), "{ctx_out}");
    }
}

#[cfg(test)]
mod pre_tool_regression_tests {
    use super::*;

    #[test]
    fn is_deny_decision_matches_both_hook_shapes() {
        assert!(is_deny_decision(&json!({"decision": "deny"})));
        assert!(is_deny_decision(&json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "blocked"
            }
        })));
        assert!(!is_deny_decision(&json!({"decision": "allow"})));
        assert!(!is_deny_decision(&json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow"
            }
        })));
    }

    #[test]
    fn merge_tool_context_appends_and_preserves_non_agy_fields() {
        let ev = Event::normalize(&json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s1",
            "cwd": "/repo",
            "tool_name": "Edit"
        }));
        let appended = merge_tool_context(
            &ev,
            Some(json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "additionalContext": "Existing"
                }
            })),
            "Added".to_string(),
        )
        .unwrap();
        assert_eq!(
            appended["hookSpecificOutput"]["additionalContext"],
            "Existing\nAdded"
        );

        let preserved = merge_tool_context(
            &ev,
            Some(json!({"systemMessage": "keep me"})),
            "Added".to_string(),
        )
        .unwrap();
        assert_eq!(preserved["systemMessage"], "keep me");
        assert_eq!(
            preserved["hookSpecificOutput"]["hookEventName"],
            "PreToolUse"
        );
        assert_eq!(
            preserved["hookSpecificOutput"]["additionalContext"],
            "Added"
        );
    }

    #[test]
    fn shell_tokens_splits_unspaced_operators_outside_quotes() {
        assert_eq!(
            shell_tokens("git checkout main&&echo hi||echo no;ls|head"),
            [
                "git", "checkout", "main", "&&", "echo", "hi", "||", "echo", "no", ";", "ls", "|",
                "head"
            ]
        );
        assert_eq!(
            shell_tokens(r#"gh issue create -t "a&&b;c|d||e" 2>&1"#),
            ["gh", "issue", "create", "-t", "a&&b;c|d||e", "2>&1"]
        );
        assert_eq!(
            extract_gh_issue_create_query("echo ok;gh issue create -t bug&&echo done").as_deref(),
            Some("bug")
        );
        assert!(super::super::post_tool::is_branch_switch_command(
            "echo ok&&git switch main"
        ));
        assert!(super::super::post_tool::is_branch_switch_command(
            "echo ok;git checkout main"
        ));
    }

    #[test]
    fn shell_tokens_preserves_escaped_operators_outside_quotes() {
        assert_eq!(shell_tokens(r"echo foo\;bar"), ["echo", "foo;bar"]);
        assert_eq!(shell_tokens(r"echo a\|b"), ["echo", "a|b"]);
        assert_eq!(shell_tokens(r"echo a\&&b"), ["echo", "a&&b"]);
        assert_eq!(shell_tokens(r"echo a\&\&b"), ["echo", "a&&b"]);
        assert_eq!(shell_tokens(r"echo a\|\|b"), ["echo", "a||b"]);
        assert_eq!(shell_tokens(r"echo a\||b"), ["echo", "a|", "|", "b"]);
        assert_eq!(
            shell_tokens(r"echo foo\\;bar"),
            ["echo", r"foo\", ";", "bar"]
        );
        assert_eq!(
            extract_gh_issue_create_query(r"C:\tools\gh.exe issue create -t bug").as_deref(),
            Some("bug")
        );
        // Standalone escaped separators remain literal text and do not truncate arguments.
        assert_eq!(
            extract_gh_issue_create_query(r"gh issue create -t bug \; -b details").as_deref(),
            Some("bug details")
        );
        assert_eq!(
            extract_gh_issue_create_query(r"gh issue create -t bug \| -b details").as_deref(),
            Some("bug details")
        );
        assert_eq!(
            extract_gh_issue_create_query(r"gh issue create -t bug \&& -b details").as_deref(),
            Some("bug details")
        );
        assert_eq!(
            extract_gh_issue_create_query(r"gh issue create -t bug \&\& -b details").as_deref(),
            Some("bug details")
        );
        assert_eq!(
            extract_gh_issue_create_query(r"gh issue create -t bug ; -b details").as_deref(),
            Some("bug")
        );
        assert_eq!(
            extract_gh_issue_create_query(r"gh issue create -t bug \\; -b details").as_deref(),
            Some("bug")
        );
        assert_eq!(
            shell_tokens_tagged(r"echo \; ;"),
            [
                ShellToken {
                    text: "echo".to_string(),
                    is_operator: false,
                },
                ShellToken {
                    text: ";".to_string(),
                    is_operator: false,
                },
                ShellToken {
                    text: ";".to_string(),
                    is_operator: true,
                },
            ]
        );
    }

    #[cfg(feature = "library")]
    #[test]
    fn probe_jit_doc_hints_skips_out_of_repo_anchor() {
        for raw in [
            r"C:\other\foo.rs",
            "C:/other/foo.rs",
            "/tmp/foo.rs",
            r"\tmp\foo.rs",
            "../outside.rs",
            r"..\outside.rs",
            "src/../../outside.rs",
        ] {
            assert_eq!(doc_hint_anchor(raw), None, "{raw}");
        }
        assert_eq!(
            doc_hint_anchor("src/main.rs").as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            doc_hint_anchor(r"./src\lib.rs").as_deref(),
            Some("src/lib.rs")
        );

        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let repo = t.path().join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let db = state.join("docs/serde/1.0.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            let c = crate::app::open(&db, true).unwrap();
            c.execute(
                "INSERT INTO sources(root, path, sha256, revision, status, extractor) VALUES ('r', 'p.md', 's', 1, 'indexed', 'md')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO chunks(source_id, heading, page, line, text) VALUES (1, 'H', NULL, 1, 'doc body')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension) VALUES ('m', '{}', 'h', 2)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings(model, kind, id, signature, vector) VALUES ('m', 'chunk', 1, 'sig', '[1.0,0.0]')",
                [],
            )
            .unwrap();
        }
        let outside = t.path().join("outside.rs");
        fs::write(&outside, "use serde::Serialize;\n").unwrap();
        assert!(
            probe_jit_doc_hints_with_text(
                &state,
                &repo,
                outside.to_str().unwrap(),
                &[],
                Some("use serde::Serialize;\n"),
            )
            .is_empty()
        );
        assert!(
            probe_jit_doc_hints_with_text(
                &state,
                &repo,
                "../outside.rs",
                &[],
                Some("use serde::Serialize;\n"),
            )
            .is_empty()
        );
        assert!(
            probe_jit_doc_hints_with_text(&state, &repo, "../outside.rs", &[], None).is_empty()
        );
        #[cfg(feature = "code")]
        assert_eq!(
            probe_jit_doc_hints_with_text(
                &state,
                &repo,
                "src/main.rs",
                &[],
                Some("use serde::Serialize;\n"),
            ),
            vec!["serde".to_string()]
        );
    }
}
