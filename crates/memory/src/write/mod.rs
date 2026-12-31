//! Writing memories: near-duplicate checks, remember, backfill, forget and restore.

use super::{
    Connection, Context, HashMap, HashSet, KINDS, MAX_ANCHORS, MAX_BATCH, MAX_TEXT, MEMORY_SCOPE,
    MemoryTtl, PUBLIC_MEMORY, PathBuf, RECALL_SNIPPET_LIMIT, Result, SUPERSESSION_COSINE_THRESHOLD,
    Value, anchor_list, attach_possible_supersedes, bail, end_of_day, expired_sessions,
    extract_text_anchors, field, has_files, has_handoff_context, has_tags, json, lexical,
    live_memory_source, memory_source, mentions_project, metadata::has_table,
    normalize_observed_at, normalize_scope, now_secs, params, parse_days, project_scope, reindex,
    retire, retire_status, semantic, sensitive_content_reason, source_status, tag_is_clean,
    tag_list, undo_merges,
};
use crate::metadata::{EXTERNAL_ORIGIN, META_TAGS_SQL};
use crate::store_ops::{
    MemoryRecord, RecurrenceState, agent_memory_source, clear_incoming_supersedes,
    ensure_write_tables, write_memory_tx_with_chunk,
};
use rusqlite::OptionalExtension;
use std::borrow::Cow;

mod async_embed;
pub use async_embed::{
    ASYNC_EMBED_PRUNE_BATCH_LIMIT, ASYNC_EMBED_QUEUE_TABLE, ASYNC_EMBED_TERMINAL_RETENTION_SECS,
    AsyncEmbedConfig, AsyncEmbedDrainReport, AsyncEmbedEnqueueReport, AsyncEmbedMode,
    AsyncEmbedQueueCounts, async_embed_backoff_secs, async_embed_queue_counts, cancel_for_chunks,
    drain_async_embed_queue, drain_async_embed_queue_for_models,
    drain_async_embed_queue_with_models, drain_async_embed_queue_with_resolved_models,
    enqueue_async_embeds, ensure_async_embed_queue, has_failed_async_embeds,
    has_failed_async_embeds_for_models, has_pending_async_embeds,
    has_pending_async_embeds_for_models, next_async_embed_wake_at,
    next_async_embed_wake_at_for_models, pending_embedding_chunks, persisted_async_hints,
    prune_terminal_async_embed_jobs, reclaim_stale_inflight, reconcile_missing_async_embeds,
    requeue_failed_for_models, resolve_drain_models,
};
use async_embed::{
    cancel_for_chunks_in_tx, clear_terminal_for_chunks_in_tx, enqueue_async_embeds_in_tx,
    enqueue_error_to_json, enqueue_report_to_json, next_batch_id, resolve_model_identities,
};

#[cfg(test)]
mod tests;

/// What the trust check found about an agent session that saves memories (#988): it read external content from this
/// source, or its trust cannot be verified. Its standing rules and replacements wait for the user's review, and
/// everything it saves keeps the label in its origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalRead<'a> {
    Source(&'a str),
    Unverified,
}

/// Longest source name kept in a label: it is repeated wherever the memory reaches a session.
const MAX_LABEL_SOURCE: usize = 32;

/// Whether memory `source` is stored as a session note with no tag that guards it or makes it a rule. Such notes are
/// replaced all the time, so one may replace another after an external read. Anything unknown is not one.
fn is_plain_session_note(tx: &Connection, source: i64) -> Result<bool> {
    Ok(tx
        .prepare_cached(&format!(
            "SELECT m.kind='session' AND NOT EXISTS(SELECT 1 FROM memory_tags t
                 WHERE t.source_id=m.source_id AND t.tag IN ({META_TAGS_SQL}))
             FROM memories m WHERE m.source_id=?1"
        ))?
        .query_row([source], |r| r.get(0))
        .optional()?
        .unwrap_or(false))
}

/// `ExternalRead`, cleaned for storage and display.
struct External {
    source: Option<String>,
    origin: String,
}

impl External {
    fn new(read: ExternalRead<'_>) -> Self {
        // A tool name is outside text: keep the characters of one, so it cannot add lines or close the memory's header.
        let source = match read {
            ExternalRead::Unverified => None,
            ExternalRead::Source(raw) => {
                let kept: String = raw
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || " ,_-.:/".contains(*c))
                    .take(MAX_LABEL_SOURCE)
                    .collect();
                let kept = kept.trim();
                Some(if kept.is_empty() {
                    "external_tool".to_owned()
                } else {
                    kept.to_owned()
                })
            }
        };
        let origin = match &source {
            Some(source) => format!("{EXTERNAL_ORIGIN}after {source}"),
            None => format!("{EXTERNAL_ORIGIN}unverified"),
        };
        Self { source, origin }
    }

    /// The tool reply for `held` memories waiting because of this.
    fn note(&self, held: usize) -> String {
        let subject = if held == 1 {
            "This memory waits".to_owned()
        } else {
            format!("{held} memories wait")
        };
        let why = match &self.source {
            Some(source) => format!("the session read untrusted content ({source})"),
            None => "the session could not be verified and a recent session may have read external content".to_owned(),
        };
        format!(
            "{subject} for the user's review because {why}: tell the user in one line that `footnote memory-review` lists what waits."
        )
    }
}

fn is_combining_diacritic(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn norm_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                cur.push(lc);
            }
        } else if is_combining_diacritic(c) {
            continue;
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn is_stopword_for_dedup(w: &str) -> bool {
    matches!(
        w,
        "a" | "an"
            | "the"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "for"
            | "with"
            | "by"
            | "from"
            | "as"
            | "that"
            | "this"
            | "these"
            | "those"
            | "it"
            | "its"
    )
}

fn is_protected_diff_word(w: &str) -> bool {
    matches!(
        w,
        "first"
            | "second"
            | "third"
            | "fourth"
            | "fifth"
            | "one"
            | "two"
            | "three"
            | "four"
            | "five"
            | "six"
            | "seven"
            | "eight"
            | "nine"
            | "ten"
            | "old"
            | "new"
            | "true"
            | "false"
            | "yes"
            | "no"
            | "not"
            | "never"
            | "always"
            | "only"
            | "except"
            | "unless"
            | "without"
            | "before"
            | "after"
            | "enable"
            | "enabled"
            | "disable"
            | "disabled"
            | "allow"
            | "allowed"
            | "deny"
            | "denied"
            | "must"
            | "optional"
            | "required"
            | "read"
            | "write"
            | "fast"
            | "slow"
    )
}

fn shares_inflection_stem(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.chars().count() < 4 {
        return false;
    }
    if let Some(suffix) = long.strip_prefix(short) {
        return matches!(
            suffix,
            "s" | "es" | "d" | "ed" | "ing" | "ly" | "ting" | "er"
        );
    }
    // Strip trailing 'e' on silent-e verbs (e.g., store / storing)
    if let Some(base) = short.strip_suffix('e')
        && base.chars().count() >= 4
        && let Some(suffix) = long.strip_prefix(base)
    {
        return matches!(suffix, "ing" | "ed" | "es" | "s" | "er");
    }
    false
}

/// A live memory the saved item is checked against. Its tokens and anchors are computed only when needed (#476).
#[derive(Clone)]
struct DedupCandidate {
    source_id: i64,
    chunk_id: i64,
    text: String,
    tokens: Option<Vec<String>>,
    anchors: Option<Vec<String>>,
}

/// The saved item's side of the near-duplicate check, computed once per item rather than once per existing memory (#476).
struct DedupProbe<'t> {
    text: &'t str,
    tokens: &'t [String],
    nums: Vec<&'t str>,
    content: Vec<&'t str>,
    content_set: HashSet<&'t str>,
    anchors: Option<Vec<String>>,
}

impl<'t> DedupProbe<'t> {
    fn new(text: &'t str, tokens: &'t [String]) -> Self {
        let nums = tokens
            .iter()
            .map(String::as_str)
            .filter(|w| w.bytes().any(|b| b.is_ascii_digit()))
            .collect();
        let content: Vec<&str> = tokens
            .iter()
            .map(String::as_str)
            .filter(|w| !is_stopword_for_dedup(w))
            .collect();
        let content_set = content.iter().copied().collect();
        Self {
            text,
            tokens,
            nums,
            content,
            content_set,
            anchors: None,
        }
    }

    /// Cheap, allocation-free test that `existing` could be a near-duplicate, run before it is tokenized. Every match
    /// either has the same tokens or the same content words but at most one, so it repeats at least
    /// `min(2, content words)` of this item's content words. A word that cannot be lowercased cheaply (non-ASCII or very
    /// long) counts as a hit, so the test never rejects a real duplicate.
    fn may_match(&self, existing: &str) -> bool {
        let need = self.content.len().min(2);
        if need == 0 || (!existing.is_ascii() && existing.chars().any(is_combining_diacritic)) {
            return true;
        }
        let mut buf = [0u8; 64];
        let mut hits = 0;
        for w in existing
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            let hit = if w.is_ascii() && w.len() <= buf.len() {
                let lower = &mut buf[..w.len()];
                lower.copy_from_slice(w.as_bytes());
                lower.make_ascii_lowercase();
                std::str::from_utf8(lower).is_ok_and(|l| self.content_set.contains(l))
            } else {
                true
            };
            hits += usize::from(hit);
            if hits >= need {
                return true;
            }
        }
        false
    }
}

/// Whether `candidate` and `existing` are normalized or 1-inflection/stopword near-duplicates (#223),
/// while strictly preserving distinct numbers, code anchors, polarity words, and ordinals.
fn is_near_duplicate(candidate: &mut DedupProbe<'_>, existing: &mut DedupCandidate) -> bool {
    let tok_a = candidate.tokens;
    if tok_a.is_empty() || !candidate.may_match(&existing.text) {
        return false;
    }
    let tok_b: &[String] = existing
        .tokens
        .get_or_insert_with(|| norm_tokens(&existing.text));
    if tok_b.is_empty() {
        return false;
    }
    if tok_a == tok_b {
        return true;
    }
    let nums_a = &candidate.nums;
    let nums_b: Vec<&str> = tok_b
        .iter()
        .map(String::as_str)
        .filter(|w| w.bytes().any(|b| b.is_ascii_digit()))
        .collect();
    if *nums_a != nums_b {
        return false;
    }
    let content_a = &candidate.content;
    let content_b: Vec<&str> = tok_b
        .iter()
        .map(String::as_str)
        .filter(|w| !is_stopword_for_dedup(w))
        .collect();
    if content_a.len() < 3 || content_b.len() < 3 {
        return false;
    }
    let text = candidate.text;
    let anchors = candidate
        .anchors
        .get_or_insert_with(|| extract_text_anchors(text));
    let existing_anchors = existing
        .anchors
        .get_or_insert_with(|| extract_text_anchors(&existing.text));
    if *anchors != *existing_anchors {
        return false;
    }
    if *content_a == content_b {
        return true;
    }
    if content_a.len() == content_b.len() && content_a.len() >= 4 {
        let mut diffs = Vec::new();
        for (wa, wb) in content_a.iter().zip(&content_b) {
            if wa != wb {
                diffs.push((*wa, *wb));
            }
        }
        if diffs.len() == 1 {
            let (wa, wb) = diffs[0];
            if !is_protected_diff_word(wa)
                && !is_protected_diff_word(wb)
                && shares_inflection_stem(wa, wb)
            {
                return true;
            }
        }
    }
    false
}

/// Build an FTS5 `MATCH` expression that every near-duplicate of `probe` must satisfy (#692).
/// When `content.len() >= 3`, at most one content word can differ, so any two distinct content
/// words guarantee at least one hit; otherwise `tok_a == tok_b`, so any token suffices.
fn dedup_fts_query(probe: &DedupProbe<'_>) -> Option<String> {
    let words: &[&str] = if probe.content.len() >= 3 {
        &probe.content
    } else {
        return probe
            .tokens
            .iter()
            .max_by_key(|w| w.len())
            .map(|w| format!("\"{w}\""));
    };
    let mut best1: Option<&str> = None;
    let mut best2: Option<&str> = None;
    for &w in words {
        if best1.is_none_or(|b| w.len() > b.len()) {
            if best1 != Some(w) {
                best2 = best1;
            }
            best1 = Some(w);
        } else if Some(w) != best1 && best2.is_none_or(|b| w.len() > b.len()) {
            best2 = Some(w);
        }
    }
    match (best1, best2) {
        (Some(a), Some(b)) => Some(format!("\"{a}\" OR \"{b}\"")),
        (Some(a), None) => Some(format!("\"{a}\"")),
        _ => None,
    }
}

#[cfg(test)]
fn near_duplicate_existing(
    tx: &Connection,
    scope: &str,
    kind: &str,
    text: &str,
    cache: &mut HashMap<(String, String), Vec<DedupCandidate>>,
) -> Result<Option<i64>> {
    near_duplicate_existing_with_flags(tx, scope, kind, text, cache, None, None, None)
}

#[allow(clippy::too_many_arguments)]
fn near_duplicate_existing_with_flags(
    tx: &Connection,
    scope: &str,
    kind: &str,
    text: &str,
    cache: &mut HashMap<(String, String), Vec<DedupCandidate>>,
    known_has_search_fts: Option<bool>,
    known_has_tags: Option<bool>,
    known_has_handoff_context: Option<bool>,
) -> Result<Option<i64>> {
    if scope == "personal" {
        return Ok(None);
    }
    let tokens = norm_tokens(text);
    if tokens.is_empty() {
        return Ok(None);
    }
    let mut probe = DedupProbe::new(text, &tokens);
    let key = (scope.to_owned(), kind.to_owned());
    if !cache.contains_key(&key) {
        let has_hc = match known_has_handoff_context {
            Some(v) => v,
            None => has_handoff_context(tx)?,
        };
        let guard = if kind == "session" {
            let tagged = match known_has_tags {
                Some(v) => v,
                None => has_tags(tx)?,
            };
            crate::scope::recall_guard_with_handoff(tagged, has_hc)
        } else if has_hc {
            " AND NOT EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id)"
                .to_string()
        } else {
            String::new()
        };
        let use_fts = match known_has_search_fts {
            Some(v) => v,
            None => has_table(tx, "search_fts")?,
        };
        if use_fts {
            let Some(fts_query) = dedup_fts_query(&probe) else {
                return Ok(None);
            };
            let sql = format!(
                "SELECT s.id, c.id, c.text
                 FROM memories m
                 CROSS JOIN sources s ON s.id=m.source_id
                 CROSS JOIN chunks c ON c.source_id=s.id
                 WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE}=?1 AND m.kind=?2{guard}
                   AND c.id IN (SELECT rowid FROM search_fts WHERE search_fts MATCH ?3)
                 ORDER BY c.id DESC"
            );
            let mut stmt = tx.prepare_cached(&sql)?;
            let mut rows = stmt.query(params![scope, kind, fts_query])?;
            while let Some(r) = rows.next()? {
                let mut candidate = DedupCandidate {
                    source_id: r.get(0)?,
                    chunk_id: r.get(1)?,
                    text: r.get(2)?,
                    tokens: None,
                    anchors: None,
                };
                if is_near_duplicate(&mut probe, &mut candidate) {
                    return Ok(Some(candidate.chunk_id));
                }
            }
            return Ok(None);
        }
        let sql = format!(
            "SELECT s.id, c.id, c.text FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id
             WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE}=?1 AND m.kind=?2{guard}
             ORDER BY c.id ASC"
        );
        let mut stmt = tx.prepare_cached(&sql)?;
        let candidates = stmt
            .query_map(params![scope, kind], |r| {
                Ok(DedupCandidate {
                    source_id: r.get(0)?,
                    chunk_id: r.get(1)?,
                    text: r.get(2)?,
                    tokens: None,
                    anchors: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        cache.insert(key.clone(), candidates);
    }
    for existing in cache.get_mut(&key).into_iter().flatten().rev() {
        if is_near_duplicate(&mut probe, existing) {
            return Ok(Some(existing.chunk_id));
        }
    }
    Ok(None)
}

fn remove_dedup_candidates(
    cache: &mut HashMap<(String, String), Vec<DedupCandidate>>,
    sources: &[i64],
) {
    if sources.is_empty() {
        return;
    }
    for candidates in cache.values_mut() {
        candidates.retain(|candidate| !sources.contains(&candidate.source_id));
    }
}

/// Retire same-scope (and same branch/worktree when scoped) handoffs observed no later than the new handoff.
fn retire_older_handoffs_in_tx(
    tx: &Connection,
    keep_source_id: i64,
    scope: &str,
    observed_at: &str,
    handoff_context: Option<&str>,
    tagged: bool,
    has_handoff_ctx: bool,
) -> Result<Vec<i64>> {
    let mut retired = Vec::new();
    if tagged {
        let ctx_sql = if has_handoff_ctx {
            if handoff_context.is_some() {
                " AND EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id AND hc.context=?4)"
            } else {
                " AND NOT EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id)"
            }
        } else {
            ""
        };
        let mut stmt = tx.prepare_cached(&format!(
            "SELECT m.source_id FROM memories m JOIN sources s ON s.id=m.source_id
             WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE}=?1 AND m.kind='session'
               AND m.source_id<>?2 AND m.observed_at<=?3
               AND s.id IN (SELECT source_id FROM memory_tags WHERE tag='handoff'){ctx_sql}"
        ))?;
        let ids: Vec<i64> = if let Some(ctx) = handoff_context.filter(|_| !ctx_sql.is_empty()) {
            stmt.query_map(params![scope, keep_source_id, observed_at, ctx], |r| {
                r.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?
        } else {
            stmt.query_map(params![scope, keep_source_id, observed_at], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for sid in ids {
            retire(tx, sid, "superseded")?;
            retired.push(sid);
        }
    }
    Ok(retired)
}

/// Cutoff timestamp for retiring stale sessions when saving a session observed on `observed` at `now_secs` (#691).
/// Returns `None` for dates more than one calendar day ahead of UTC (genuinely future-dated entries),
/// while allowing UTC+ post-midnight local dates (+1 day) and clamping the expiry clock to `now_secs`.
fn session_retirement_at(observed: &str, now_secs: i64) -> Option<i64> {
    let observed_day = parse_days(observed)?;
    let utc_today = now_secs.div_euclid(86_400);
    if observed_day > utc_today + 1 {
        return None;
    }
    Some(end_of_day(observed).map_or(now_secs, |eod| eod.min(now_secs)))
}

/// Retire handoffs and session notes past `ttl` at `now` in `tx` (#222, #312).
fn retire_stale_sessions_in_tx(
    tx: &Connection,
    scope: Option<&str>,
    ttl: &MemoryTtl,
    now: i64,
) -> Result<Vec<i64>> {
    let mut retired = Vec::new();
    for e in expired_sessions(tx, scope, ttl, now)? {
        retire(tx, e.source_id, retire_status(&e))?;
        retired.push(e.source_id);
    }
    Ok(retired)
}

/// The lifetimes that apply to `c`: the settings beside its file (the state folder), or the defaults for a database elsewhere.
fn ttl_for(c: &Connection) -> MemoryTtl {
    c.path()
        .and_then(|p| std::path::Path::new(p).parent())
        .map_or_else(MemoryTtl::default, footnote_core::config::memory_ttl)
}

/// Store a batch of memories. Each item: `text`, `kind`, `scope` (a project name, "user"/"global", or "personal"), `observed_at` (YYYY-MM-DD),
/// optional `session`, optional `supersedes` (id of the memory it replaces, which is kept as history but no longer returned).
/// Agent-proposed user/global preferences, binding preferences and personal memories wait for the user's review.
pub fn remember(
    c: &mut Connection,
    items: &Value,
    models: &[PathBuf],
    origin: &str,
) -> Result<Value> {
    remember_in_project(c, items, models, origin, None)
}

/// Like `remember`, with the caller's current project for save-time scope routing (#692):
/// a global session or a global memory naming `current_project` is stored in that project.
/// MCP handoffs require `remember_in_context` and a workspace key.
pub(crate) fn remember_in_project(
    c: &mut Connection,
    items: &Value,
    models: &[PathBuf],
    origin: &str,
    current_project: Option<&str>,
) -> Result<Value> {
    remember_in_context(c, items, models, origin, current_project, None)
}

/// Like `remember_in_project`, tagging any saved handoff with `handoff_context` (branch/worktree key, #666).
pub fn remember_in_context(
    c: &mut Connection,
    items: &Value,
    models: &[PathBuf],
    origin: &str,
    current_project: Option<&str>,
    handoff_context: Option<&str>,
) -> Result<Value> {
    remember_with_embed_mode(
        c,
        items,
        models,
        origin,
        current_project,
        handoff_context,
        AsyncEmbedMode::Sync,
    )
}

/// `remember` over MCP for a session whose trust check found `external`: a preference, a `binding` memory or a
/// replacement (other than one plain session note for another) waits for the user's review, and every saved memory keeps the label in its origin (#988).
/// With `external` = `None` it is [`remember_with_embed_mode`] with origin `mcp`.
pub fn remember_from_session(
    c: &mut Connection,
    items: &Value,
    models: &[PathBuf],
    current_project: Option<&str>,
    handoff_context: Option<&str>,
    mode: AsyncEmbedMode,
    external: Option<ExternalRead<'_>>,
) -> Result<Value> {
    remember_inner(
        c,
        items,
        models,
        "mcp",
        current_project,
        handoff_context,
        mode,
        external.map(External::new),
    )
}

/// Like `remember_in_context`, selecting synchronous (`AsyncEmbedMode::Sync`, the default) or
/// opt-in durable async embedding queue (`AsyncEmbedMode::OptInAsync`, #735).
///
/// In `AsyncEmbedMode::OptInAsync`, model identities are resolved before opening the write
/// transaction (no disk I/O under the SQLite write lock), and enqueue runs inside the save
/// transaction via a `SAVEPOINT` so healthy enqueues commit atomically with the memory row while
/// queue errors roll back only the savepoint and leave the committed save durable.
/// Lexical indexing is scheduled immediately after commit in both modes.
pub fn remember_with_embed_mode(
    c: &mut Connection,
    items: &Value,
    models: &[PathBuf],
    origin: &str,
    current_project: Option<&str>,
    handoff_context: Option<&str>,
    mode: AsyncEmbedMode,
) -> Result<Value> {
    remember_inner(
        c,
        items,
        models,
        origin,
        current_project,
        handoff_context,
        mode,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn remember_inner(
    c: &mut Connection,
    items: &Value,
    models: &[PathBuf],
    origin: &str,
    current_project: Option<&str>,
    handoff_context: Option<&str>,
    mode: AsyncEmbedMode,
    external: Option<External>,
) -> Result<Value> {
    let items = items
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= MAX_BATCH)
        .with_context(|| format!("expected a JSON array of 1 to {MAX_BATCH} memories"))?;
    ensure_memory_db(c)?;
    let routing_project = current_project.map(project_scope).filter(|p| {
        !p.is_empty()
            && !matches!(p.as_str(), "global" | "user" | "personal")
            && !p.starts_with("repo:")
    });
    let resolved_models = (mode == AsyncEmbedMode::OptInAsync && !models.is_empty())
        .then(|| resolve_model_identities(models));
    let mut tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_write_tables(&tx)?;
    let mut batch = SaveBatch::after_ensure_write_tables(&tx, origin, handoff_context)?;
    batch.external = external;
    // Each item is checked against the rows the items before it wrote, as if they were saved one by one.
    for m in items {
        let item = parse_remember_item_with_flags(
            &tx,
            m,
            origin,
            routing_project.as_deref(),
            Some(batch.has_tags),
        )?;
        batch.save(&tx, item)?;
    }
    let pre_enqueued = if mode == AsyncEmbedMode::OptInAsync
        && !models.is_empty()
        && !batch.active_saved.is_empty()
    {
        match resolved_models {
            Some(Ok(model_ids)) => {
                let chunk_ids: Vec<i64> =
                    batch.active_saved.iter().map(|(_, cid, _)| *cid).collect();
                let batch_id = next_batch_id(batch.saved_now);
                let sp = tx.savepoint()?;
                let res = enqueue_async_embeds_in_tx(
                    &sp,
                    &chunk_ids,
                    &model_ids,
                    &batch_id,
                    &batch.exclude_ids,
                    AsyncEmbedConfig::default(),
                    batch.saved_now,
                );
                match res {
                    Ok(enq) => {
                        sp.commit()?;
                        Some(Ok(enq))
                    }
                    Err(err) => {
                        drop(sp);
                        Some(Err(err))
                    }
                }
            }
            Some(Err(err)) => Some(Err(err)),
            None => None,
        }
    } else {
        None
    };
    tx.commit()?;
    Ok(post_commit_enrich_with_mode(
        c,
        batch,
        models,
        mode,
        pre_enqueued,
    ))
}

/// Refuse a corpus database: agent memory goes in its own database.
pub(crate) fn ensure_memory_db(c: &Connection) -> Result<()> {
    if has_files(c)? {
        bail!(
            "this is a corpus database; agent memory goes in its own database (agents never write to a corpus)"
        );
    }
    Ok(())
}

/// One `remember` item, checked: what the caller sent, with the scope routed, non-personal
/// credentials redacted (#1064), and the code anchors completed.
pub(crate) struct RememberItem<'a> {
    text: Cow<'a, str>,
    kind: &'a str,
    scope: String,
    /// The scope the caller gave, when routing moved the memory to the current project.
    routed_from: Option<&'static str>,
    observed: &'a str,
    session: Option<&'a str>,
    tags: Vec<&'a str>,
    anchors: Vec<String>,
    /// The live memory this one replaces: its source id and its chunk id.
    supersedes: Option<(i64, i64)>,
    /// The memory it replaces carries `binding` or `locked`, so an MCP caller's change waits for review (#472).
    supersedes_guarded: bool,
    /// Number of credential spans redacted from `text` before persistence.
    secrets_redacted: usize,
    /// Sensitive-content reason detected on the raw MCP input before credential redaction.
    raw_sensitive_reason: Option<&'static str>,
}

/// Placeholder scope tokens agents copy literally from tool descriptions instead of naming the project.
fn placeholder_scope(scope: &str) -> Option<&'static str> {
    match scope {
        "repo" => Some("repo"),
        "project" => Some("project"),
        "<project>" => Some("<project>"),
        "<repo>" => Some("<repo>"),
        _ => None,
    }
}

/// Check one `remember` item in `tx` and route its scope. `origin == "mcp"` limits `supersedes` to public memories of the
/// same scope, and a `binding` or `locked` target sends the change to review (#472).
#[cfg(test)]
pub(crate) fn parse_remember_item<'a>(
    tx: &Connection,
    m: &'a Value,
    origin: &str,
    routing_project: Option<&str>,
) -> Result<RememberItem<'a>> {
    parse_remember_item_inner(tx, m, origin, routing_project, false, None)
}

/// Like [`parse_remember_item`], preserving an already-stored row's scope verbatim (including legacy
/// placeholder scopes such as `<repo>` or `<project>`) so `supersede_memory` can replace existing
/// entries without refusing them.
pub(crate) fn parse_remember_item_preserving_scope<'a>(
    tx: &Connection,
    m: &'a Value,
    origin: &str,
) -> Result<RememberItem<'a>> {
    parse_remember_item_inner(tx, m, origin, None, true, None)
}

fn parse_remember_item_with_flags<'a>(
    tx: &Connection,
    m: &'a Value,
    origin: &str,
    routing_project: Option<&str>,
    known_has_tags: Option<bool>,
) -> Result<RememberItem<'a>> {
    parse_remember_item_inner(tx, m, origin, routing_project, false, known_has_tags)
}

fn parse_remember_item_inner<'a>(
    tx: &Connection,
    m: &'a Value,
    origin: &str,
    routing_project: Option<&str>,
    allow_placeholder_scope: bool,
    known_has_tags: Option<bool>,
) -> Result<RememberItem<'a>> {
    let raw_text = field(m, "text", MAX_TEXT)?
        .context("`text` is required")?
        .trim();
    let kind = field(m, "kind", 20)?.context("`kind` is required")?;
    if !KINDS.contains(&kind) {
        bail!("`kind` must be one of {KINDS:?}");
    }
    let mut scope = normalize_scope(field(m, "scope", 200)?.context(
        "`scope` is required: a project name, \"global\" (or \"user\"), or \"personal\"",
    )?);
    let mut routed_from: Option<&'static str> = None;
    if !allow_placeholder_scope && let Some(placeholder) = placeholder_scope(&scope) {
        if let Some(project) = routing_project {
            if project != scope {
                scope = project.to_owned();
                routed_from = Some(placeholder);
            }
        } else if origin == "mcp" || matches!(placeholder, "<project>" | "<repo>") {
            bail!(
                "invalid `scope` `{placeholder}`: placeholder is not a project name; `scope` must be a project name, \"global\", or \"personal\" (to move memories already stored under `{placeholder}`, run `footnote memory-rescope --from {placeholder} --to <project>`)"
            );
        }
    }
    if scope == "global"
        && let Some(project) = routing_project
        && (kind == "session" || mentions_project(raw_text, project))
    {
        scope = project.to_owned();
        routed_from = Some("user");
    }
    anyhow::ensure!(
        kind != "session" || scope != "global",
        "session memories require a project scope"
    );
    let raw_observed = field(m, "observed_at", 64)
        .map_err(|_| {
            anyhow::anyhow!("`observed_at` must be a date YYYY-MM-DD (or RFC 3339 datetime)")
        })?
        .context("`observed_at` is required (YYYY-MM-DD)")?;
    let observed = normalize_observed_at(raw_observed)?;
    let session = field(m, "session", 200)?
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut tags = tag_list(&m["tags"])?;
    if tags.contains(&"handoff") {
        anyhow::ensure!(kind == "session", "handoff requires kind session");
        if origin == "mcp" {
            anyhow::ensure!(
                routing_project == Some(scope.as_str()),
                "handoff must belong to the current project"
            );
        }
    }
    if origin == "mcp" {
        for &t in &tags {
            let allowed =
                (t == "handoff" && kind == "session") || (t == "binding" && kind == "preference");
            anyhow::ensure!(
                !crate::metadata::is_meta_tag(t) || allowed,
                "set the {t} tag with footnote memory-tag"
            );
        }
    }
    // Check raw MCP content for quarantine before redacting credentials so review flags are preserved.
    let raw_sensitive_reason = if origin == "mcp" && scope != "personal" {
        sensitive_content_reason(raw_text)
    } else {
        None
    };
    let (text, mut secrets_redacted) = if scope != "personal" {
        footnote_core::redact::redact_secrets(raw_text)
    } else {
        (Cow::Borrowed(raw_text), 0)
    };
    let mut anchors = anchor_list(&m["code"])?;
    // Explicit anchors and tags are stored and shown like the text, so they get the same redaction.
    if scope != "personal" {
        for a in &mut anchors {
            let (redacted, n) = footnote_core::redact::redact_secrets(a);
            if n > 0 {
                secrets_redacted += n;
                *a = redacted.into_owned();
            }
        }
        anchors.sort_unstable();
        anchors.dedup();
        let before = tags.len();
        tags.retain(|t| tag_is_clean(t));
        secrets_redacted += before - tags.len();
    }
    for auto in extract_text_anchors(text.as_ref()) {
        if anchors.len() >= MAX_ANCHORS {
            break;
        }
        if !anchors.contains(&auto) {
            anchors.push(auto);
        }
    }
    let mut supersedes_guarded = false;
    let supersedes = match &m["supersedes"] {
        Value::Null => None,
        v => {
            let target_chunk = v.as_i64().context("`supersedes` must be a memory id")?;
            let target_scope = if origin == "mcp" {
                let (source, _) = memory_source(tx, target_chunk, true)?;
                let target_scope: String = tx
                    .prepare_cached(&format!(
                        "SELECT {MEMORY_SCOPE} FROM memories m WHERE m.source_id=?1"
                    ))?
                    .query_row([source], |r| r.get(0))?;
                let target_scope = normalize_scope(&target_scope);
                let allowed = target_scope == "global"
                    || routing_project.is_some_and(|p| normalize_scope(p) == target_scope);
                anyhow::ensure!(allowed, "no agent memory with id {target_chunk}");
                Some(target_scope)
            } else {
                None
            };
            let (source, private) = live_memory_source(tx, target_chunk, origin == "mcp")?;
            anyhow::ensure!(
                private == (scope == "personal"),
                "supersession crosses the personal scope boundary"
            );
            if let Some(target_scope) = target_scope {
                anyhow::ensure!(
                    target_scope == scope,
                    "memory {target_chunk} is in scope `{target_scope}`; a memory in scope `{scope}` cannot supersede it. Save with scope `{target_scope}`, or save without `supersedes`"
                );
                let tagged = match known_has_tags {
                    Some(v) => v,
                    None => has_tags(tx)?,
                };
                if tagged {
                    let is_handoff: bool = tx
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM memory_tags WHERE source_id=?1 AND tag='handoff')",
                        )?
                        .query_row([source], |r| r.get(0))?;
                    anyhow::ensure!(
                        !is_handoff,
                        "handoffs are replaced automatically in their own context"
                    );
                    supersedes_guarded = tx
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM memory_tags WHERE source_id=?1 AND tag IN ('binding','locked'))",
                        )?
                        .query_row([source], |r| r.get(0))?;
                }
            }
            Some((source, target_chunk))
        }
    };
    Ok(RememberItem {
        text,
        kind,
        scope,
        routed_from,
        observed,
        session,
        tags,
        anchors,
        supersedes,
        supersedes_guarded,
        secrets_redacted,
        raw_sensitive_reason,
    })
}

/// What one `remember` call has saved so far in its transaction, and what the post-commit stage needs.
pub(crate) struct SaveBatch<'a> {
    origin: &'a str,
    handoff_context: Option<&'a str>,
    /// Set only for an MCP caller whose trust check found something.
    external: Option<External>,
    /// Saved memories waiting for review because of `external`.
    held_external: usize,
    ttl: MemoryTtl,
    saved_now: i64,
    has_search_fts: bool,
    has_tags: bool,
    has_handoff_context: bool,
    stored: Vec<Value>,
    duplicates: usize,
    routed: usize,
    quarantined: usize,
    secrets_redacted: usize,
    personal_proposals: usize,
    deduplicated: Vec<Value>,
    /// Saved live public memories: (index in `stored`, chunk id, scope), for the `possible_supersedes` hints.
    active_saved: Vec<(usize, i64, String)>,
    /// The `session` of each saved fix, by chunk id, so recurrence keys need no second read (#435).
    fix_sessions: HashMap<i64, Option<&'a str>>,
    active_sources: HashMap<i64, i64>,
    exclude_ids: HashSet<i64>,
    dedup_candidates: HashMap<(String, String), Vec<DedupCandidate>>,
    expired_checks: HashSet<(String, i64)>,
    indexed_changed: bool,
}

impl<'a> SaveBatch<'a> {
    pub(crate) fn new(tx: &Connection, origin: &'a str, handoff_context: Option<&'a str>) -> Self {
        Self::with_table_flags(
            tx,
            origin,
            handoff_context,
            has_table(tx, "search_fts").unwrap_or(false),
            has_tags(tx).unwrap_or(false),
            has_handoff_context(tx).unwrap_or(false),
        )
    }

    /// Construct a batch right after [`ensure_write_tables`] has guaranteed `memory_tags` and
    /// `memory_handoff_context` exist, probing only `search_fts` once for the entire batch.
    fn after_ensure_write_tables(
        tx: &Connection,
        origin: &'a str,
        handoff_context: Option<&'a str>,
    ) -> Result<Self> {
        Ok(Self::with_table_flags(
            tx,
            origin,
            handoff_context,
            has_table(tx, "search_fts")?,
            true,
            true,
        ))
    }

    fn with_table_flags(
        tx: &Connection,
        origin: &'a str,
        handoff_context: Option<&'a str>,
        has_search_fts: bool,
        has_tags: bool,
        has_handoff_context: bool,
    ) -> Self {
        Self {
            origin,
            handoff_context: handoff_context.map(str::trim).filter(|s| !s.is_empty()),
            external: None,
            held_external: 0,
            ttl: ttl_for(tx),
            saved_now: now_secs(),
            has_search_fts,
            has_tags,
            has_handoff_context,
            stored: Vec::new(),
            duplicates: 0,
            routed: 0,
            quarantined: 0,
            secrets_redacted: 0,
            personal_proposals: 0,
            deduplicated: Vec::new(),
            active_saved: Vec::new(),
            fix_sessions: HashMap::new(),
            active_sources: HashMap::new(),
            exclude_ids: HashSet::new(),
            dedup_candidates: HashMap::new(),
            expired_checks: HashSet::new(),
            indexed_changed: false,
        }
    }

    /// Save one checked item in `tx`: skip a near or exact duplicate, write the row, send it to review when it must wait,
    /// apply its supersession and retire the session notes it makes stale.
    pub(crate) fn save(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        item: RememberItem<'a>,
    ) -> Result<()> {
        let origin = self.origin;
        let RememberItem {
            text,
            kind,
            scope,
            routed_from,
            observed,
            session,
            tags,
            anchors,
            supersedes,
            supersedes_guarded,
            secrets_redacted,
            raw_sensitive_reason,
        } = item;
        self.routed += usize::from(routed_from.is_some());
        anyhow::ensure!(
            origin != "mcp" || !tags.contains(&"handoff") || self.handoff_context.is_some(),
            "a handoff requires a known workspace"
        );
        let personal_proposal = origin == "mcp" && scope == "personal";
        self.personal_proposals += usize::from(personal_proposal);
        let superseded_chunk = supersedes.map(|(_, chunk)| chunk);
        let supersedes = supersedes.map(|(source, _)| source);
        if !personal_proposal
            && origin == "mcp"
            && !tags.contains(&"handoff")
            && supersedes.is_none()
            && let Some(existing_id) = near_duplicate_existing_with_flags(
                tx,
                &scope,
                kind,
                text.as_ref(),
                &mut self.dedup_candidates,
                Some(self.has_search_fts),
                Some(self.has_tags),
                Some(self.has_handoff_context),
            )?
        {
            self.duplicates += 1;
            self.deduplicated.push(json!({
                "existing_id": existing_id,
                "kind": kind,
                "scope": scope,
                "reason": "near_duplicate",
            }));
            return Ok(());
        }
        // New, or revived after a forget; an identical live memory is a duplicate.
        let Some((id, chunk, is_revival)) = write_memory_tx_with_chunk(
            tx,
            &MemoryRecord {
                scope: &scope,
                kind,
                observed,
                session,
                supersedes,
                text: text.as_ref(),
                tags: &tags,
                anchors: &anchors,
                origin: self.external.as_ref().map_or(origin, |e| &e.origin),
                saved_at: self.saved_now,
                revive: !personal_proposal,
                recurrence: RecurrenceState::Keep,
                handoff_context: self.handoff_context,
            },
        )?
        else {
            self.duplicates += usize::from(!personal_proposal);
            return Ok(());
        };
        let sensitive_reason = raw_sensitive_reason;
        // A standing rule, or a replacement of a memory in use, from a session that read external content.
        let held_external = self.external.is_some()
            && (kind == "preference"
                || tags.contains(&"binding")
                || match supersedes {
                    Some(old) => !(kind == "session" && is_plain_session_note(tx, old)?),
                    None => false,
                });
        // A clean session cannot grant later sessions an irreversible action by itself (#1252).
        let held_permission = origin == "mcp"
            && scope != "personal"
            && crate::injection::grants_standing_permission(text.as_ref(), kind);
        let pending = held_external
            || held_permission
            || personal_proposal
            || sensitive_reason.is_some()
            || (origin == "mcp" && supersedes_guarded)
            || (origin == "mcp"
                && kind == "preference"
                && (scope == "global" || tags.contains(&"binding")));
        if pending {
            retire(tx, id, "pending")?; // what it supersedes stays live until the user approves it
        } else {
            if is_revival {
                clear_incoming_supersedes(tx, id)?;
            }
            if let Some(old) = supersedes.filter(|&old| old != id) {
                retire(tx, old, "superseded")?;
                self.indexed_changed = true;
                remove_dedup_candidates(&mut self.dedup_candidates, &[old]);
                if let Some(old_chunk) = self.active_sources.remove(&old).or(superseded_chunk) {
                    self.active_saved.retain(|(_, cid, _)| *cid != old_chunk);
                    self.exclude_ids.insert(old_chunk);
                    let _ = cancel_for_chunks_in_tx(tx, &[old_chunk], self.saved_now);
                }
            }
        }
        // A proposal cannot double as a lookup for a private ID or confirm an existing record.
        if personal_proposal {
            return Ok(());
        }
        self.exclude_ids.insert(chunk);
        if !pending
            && scope != "personal"
            && kind == "session"
            && let Some(at) = session_retirement_at(observed, self.saved_now)
        {
            self.retire_stale_sessions(tx, id, &scope, observed, at, tags.contains(&"handoff"))?;
        }
        let mut row = json!({"id": chunk, "kind": kind, "scope": scope, "tags": tags});
        if let Some(from) = routed_from {
            row["routed_from"] = json!(from);
            row["routed_reason"] = if from != "user" {
                json!(format!(
                    "placeholder scope `{from}` mapped to current project `{scope}`"
                ))
            } else if kind == "session" {
                json!("session memories belong to the current project")
            } else {
                json!(format!("text names current project `{scope}`"))
            };
        }
        if pending {
            row["pending_review"] = json!(true);
        }
        if held_external && let Some(external) = &self.external {
            self.held_external += 1;
            row["review_reason"] = json!(match external.source {
                Some(_) => "untrusted_content",
                None => "unverified_session",
            });
        } else if held_permission {
            row["review_reason"] = json!(crate::injection::STANDING_PERMISSION);
        }
        if let Some(reason) = sensitive_reason {
            self.quarantined += 1;
            row["quarantined"] = json!(true);
            row["quarantine_reason"] = json!(format!(
                "sensitive content detected ({reason}); quarantined for review — store private data with scope \"personal\""
            ));
        }
        if secrets_redacted > 0 {
            self.secrets_redacted += secrets_redacted;
            row["secrets_redacted"] = json!(secrets_redacted);
        }
        if origin == "mcp" && text.chars().count() > RECALL_SNIPPET_LIMIT {
            row["length_warning"] = json!(format!(
                "exceeds {RECALL_SNIPPET_LIMIT}-char recall snippet limit; keep memories <= 450 chars so tails are not clipped"
            ));
        }
        if origin == "mcp" && kind == "session" && tags.contains(&"handoff") {
            row["recall_warning"] =
                json!("Handoffs are excluded from recall. Save durable conclusions as facts.");
        }
        if !anchors.is_empty() {
            row["code"] = json!(anchors);
        }
        let row_idx = self.stored.len();
        self.stored.push(row);
        if kind == "fix" {
            self.fix_sessions.insert(chunk, session);
        }
        if !pending && scope != "personal" {
            self.indexed_changed = true;
            self.active_sources.insert(id, chunk);
            let key = (scope.clone(), kind.to_string());
            if !tags.contains(&"handoff")
                && let Some(candidates) = self.dedup_candidates.get_mut(&key)
            {
                candidates.push(DedupCandidate {
                    source_id: id,
                    chunk_id: chunk,
                    text: text.into_owned(),
                    tokens: None,
                    anchors: None,
                });
            }
            self.active_saved.push((row_idx, chunk, scope));
        }
        Ok(())
    }

    /// After a live session memory `id` is saved: retire the older handoffs it replaces and the session notes stale at `at`,
    /// and drop them from this batch's hints and dedup candidates.
    fn retire_stale_sessions(
        &mut self,
        tx: &Connection,
        id: i64,
        scope: &str,
        observed: &str,
        at: i64,
        is_handoff: bool,
    ) -> Result<()> {
        let mut retired_sources = if is_handoff {
            retire_older_handoffs_in_tx(
                tx,
                id,
                scope,
                observed,
                self.handoff_context,
                self.has_tags,
                self.has_handoff_context,
            )?
        } else {
            Vec::new()
        };
        if self.expired_checks.insert((scope.to_owned(), at)) {
            for source in retire_stale_sessions_in_tx(tx, Some(scope), &self.ttl, at)? {
                if !retired_sources.contains(&source) {
                    retired_sources.push(source);
                }
            }
        }
        self.indexed_changed |= !retired_sources.is_empty();
        remove_dedup_candidates(&mut self.dedup_candidates, &retired_sources);
        for rs in retired_sources {
            if let Some(rc) = self.active_sources.remove(&rs) {
                self.active_saved.retain(|(_, cid, _)| *cid != rc);
            }
        }
        Ok(())
    }
}

/// After the commit: bring the lexical index and the embeddings up to date, attach `possible_supersedes` hints, count fix
/// recurrences, and build the report. The memories are already saved, so nothing here fails the call.
pub(crate) fn post_commit_enrich(
    c: &mut Connection,
    batch: SaveBatch<'_>,
    models: &[PathBuf],
) -> Value {
    post_commit_enrich_with_mode(c, batch, models, AsyncEmbedMode::Sync, None)
}

/// Like [`post_commit_enrich`], choosing synchronous embedding (`AsyncEmbedMode::Sync`, default)
/// or reporting an opt-in async queue result computed atomically inside the save transaction (#735, #820).
pub(crate) fn post_commit_enrich_with_mode(
    c: &mut Connection,
    batch: SaveBatch<'_>,
    models: &[PathBuf],
    mode: AsyncEmbedMode,
    pre_enqueued: Option<Result<AsyncEmbedEnqueueReport>>,
) -> Value {
    let SaveBatch {
        mut stored,
        duplicates,
        routed,
        quarantined,
        secrets_redacted,
        personal_proposals,
        deduplicated,
        active_saved,
        fix_sessions,
        exclude_ids,
        indexed_changed,
        external,
        held_external,
        ..
    } = batch;
    let lexical_index = if indexed_changed {
        match lexical::maybe_sync(c) {
            Ok(Some(_)) => "ready",
            Ok(None) => "not_applicable",
            Err(_) => "unavailable",
        }
    } else {
        "not_applicable"
    };
    let mut embeddings_report = None;
    if indexed_changed && !models.is_empty() {
        match mode {
            AsyncEmbedMode::Sync => {
                // Only new or changed memories are encoded; the rest are reused. The memories are already committed, so a model
                // that cannot load leaves them lexical-only and goes in the report, never fails the save (#357).
                semantic::prewarm_passage_encoders(models);
                let emb = match semantic::rebuild(c, models) {
                    Ok(emb) => emb,
                    Err(e) => json!({"error": format!("{e:#}")}),
                };
                let model_ids: Vec<String> = emb["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m["model_sha256"].as_str().map(str::to_string))
                    .collect();
                if !active_saved.is_empty() && !model_ids.is_empty() {
                    let _ = attach_possible_supersedes(
                        c,
                        &mut stored,
                        &active_saved,
                        &exclude_ids,
                        &model_ids,
                        SUPERSESSION_COSINE_THRESHOLD,
                    );
                    record_fix_recurrences(c, &stored, &fix_sessions);
                }
                embeddings_report = Some(emb);
            }
            AsyncEmbedMode::OptInAsync => {
                if let Some(enq_res) = pre_enqueued {
                    let emb = enq_res
                        .map(|enq| enqueue_report_to_json(&enq))
                        .unwrap_or_else(|e| enqueue_error_to_json(&e));
                    embeddings_report = Some(emb);
                }
            }
        }
    }
    let has_pending = stored.iter().any(|r| r["pending_review"] == true);
    let mut report = json!({"stored": stored, "duplicates": duplicates});
    if !deduplicated.is_empty() {
        report["deduplicated"] = json!(deduplicated);
    }
    if routed != 0 {
        report["routed"] = json!(routed);
    }
    if personal_proposals != 0 {
        report["personal_proposals"] = json!(personal_proposals);
    }
    if quarantined != 0 {
        report["quarantined"] = json!(quarantined);
    }
    if secrets_redacted != 0 {
        report["secrets_redacted"] = json!(secrets_redacted);
    }
    if quarantined != 0 {
        report["note"] = json!(
            "Sensitive content was quarantined to pending review in `footnote memory-review`; private financial/PII or credential data belongs in `scope: \"personal\"`."
        );
    } else if personal_proposals != 0 || has_pending {
        report["note"] = json!(
            "Agent-proposed user/global preferences, binding preferences and personal memories wait for user review in `footnote memory-review`."
        );
    }
    if let Some(external) = external.filter(|_| held_external > 0) {
        let mut note = external.note(held_external);
        if quarantined != 0
            && let Some(other) = report["note"].as_str()
        {
            note = format!("{note} {other}");
        }
        report["note"] = json!(note);
    }
    if report["stored"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|r| r["review_reason"] == crate::injection::STANDING_PERMISSION)
    {
        let note = "A memory granting an irreversible or check-skipping action waits for the user's review: tell the user in one line that `footnote memory-review` lists what waits.";
        report["note"] = json!(match report["note"].as_str() {
            Some(other) => format!("{note} {other}"),
            None => note.to_owned(),
        });
    }
    report["lexical_index"] = json!(lexical_index);
    if let Some(emb) = embeddings_report {
        report["embeddings"] = emb;
    }
    report
}

/// A saved fix that looks like an older memory is a recurrence of it: one per hit, keyed by the fix's session (or the save).
pub(super) fn record_fix_recurrences(
    c: &mut Connection,
    stored: &[Value],
    fix_sessions: &HashMap<i64, Option<&str>>,
) {
    let _ = record_fix_recurrences_checked(c, stored, fix_sessions);
}

/// Like [`record_fix_recurrences`], propagating write errors so async drain retries instead of dropping recurrences.
pub(super) fn record_fix_recurrences_checked(
    c: &mut Connection,
    stored: &[Value],
    fix_sessions: &HashMap<i64, Option<&str>>,
) -> Result<()> {
    let mut keys: Vec<(i64, String)> = Vec::new();
    for item in stored {
        if item["kind"] != "fix" {
            continue;
        }
        let Some(hits) = item["possible_supersedes"].as_array() else {
            continue;
        };
        if hits.is_empty() {
            continue;
        }
        let Some(saved_id) = item["id"].as_i64() else {
            continue;
        };
        let session_key = fix_sessions
            .get(&saved_id)
            .copied()
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("save:{saved_id}"), str::to_string);
        keys.extend(
            hits.iter()
                .filter_map(|hit| hit["id"].as_i64())
                .map(|hit_id| (hit_id, session_key.clone())),
        );
    }
    let hits: Vec<crate::recurrence::RecurrenceHit<'_>> = keys
        .iter()
        .map(|(chunk_id, session_id)| crate::recurrence::RecurrenceHit {
            chunk_id: *chunk_id,
            session_id,
            signal: "possible_supersedes",
        })
        .collect();
    crate::recurrence::record_recurrences(c, &hits)
}

/// Idempotently backfill `memory_anchors` from active (non-forgotten, non-superseded) memory texts (#512).
#[cfg(test)]
pub fn backfill_anchors(c: &mut Connection) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(crate::ANCHORS)?;

    let mut already_anchored: HashSet<i64> = {
        let mut s = tx.prepare("SELECT DISTINCT source_id FROM memory_anchors")?;
        let rows = s.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let active: Vec<(i64, String)> = {
        let mut s = tx.prepare(
            "SELECT m.source_id, ch.text
             FROM memories m
             JOIN sources s ON s.id=m.source_id
             JOIN chunks ch ON ch.source_id=s.id
             WHERE s.status='indexed'
             ORDER BY m.source_id, ch.id",
        )?;
        let rows = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let mut scanned_sources = HashSet::new();
    let mut memories_newly_anchored: usize = 0;
    let mut anchors_added: usize = 0;
    let mut insert_anchor =
        tx.prepare_cached("INSERT OR IGNORE INTO memory_anchors(source_id, anchor) VALUES(?1,?2)")?;

    for (source_id, text) in &active {
        scanned_sources.insert(*source_id);
        for a in extract_text_anchors(text) {
            let changed = insert_anchor.execute(params![source_id, a])?;
            if changed > 0 {
                anchors_added += 1;
                if already_anchored.insert(*source_id) {
                    memories_newly_anchored += 1;
                }
            }
        }
    }
    drop(insert_anchor);

    let total_anchored_memories: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT a.source_id)
         FROM memory_anchors a
         JOIN sources s ON s.id=a.source_id
         WHERE s.status='indexed'",
        [],
        |r| r.get(0),
    )?;
    let total_anchors: i64 = tx.query_row(
        "SELECT COUNT(*)
         FROM memory_anchors a
         JOIN sources s ON s.id=a.source_id
         WHERE s.status='indexed'",
        [],
        |r| r.get(0),
    )?;

    tx.commit()?;
    Ok(json!({
        "scanned": scanned_sources.len(),
        "memories_newly_anchored": memories_newly_anchored,
        "anchors_added": anchors_added,
        "total_anchored_memories": total_anchored_memories,
        "total_anchors": total_anchors,
    }))
}

/// Remove a memory from recall; its row stays as history.
pub fn forget(c: &mut Connection, id: i64) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::metadata::ensure_candidate_generation(&tx)?;
    let (source, _) = memory_source(&tx, id, false)?;
    retire(&tx, source, "deleted")?;
    let _ = cancel_for_chunks_in_tx(&tx, &[id], now_secs());
    tx.commit()?;
    Ok(json!({"forgotten": id}))
}

/// `forget` for an agent session: only a live memory that is global or belongs to `project` (#534).
pub fn forget_for_agent(c: &mut Connection, id: i64, project: Option<&str>) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::metadata::ensure_candidate_generation(&tx)?;
    let source = agent_memory_source(&tx, id, project)?;
    retire(&tx, source, "deleted")?;
    let _ = cancel_for_chunks_in_tx(&tx, &[id], now_secs());
    tx.commit()?;
    Ok(json!({"forgotten": id}))
}

/// Undo `forget` (or a supersession): the memory is searchable again, at a new revision. Nothing was ever deleted.
/// Restoring a memory that `memory-clean --merge` replaced undoes that whole merge (#694): every source it replaced comes
/// back and the merged memory is retired, so the live set is what it was before the merge.
pub fn restore(c: &mut Connection, id: i64) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::metadata::ensure_candidate_generation(&tx)?;
    let (source, _) = memory_source(&tx, id, false)?;
    let status = source_status(&tx, source)?;
    anyhow::ensure!(status != "indexed", "memory {id} is not retired");
    // Approving a pending memory applies the supersession it was saved with.
    if status == "pending"
        && let Some(old) = tx.query_row(
            "SELECT supersedes FROM memories WHERE source_id=?1",
            [source],
            |r| r.get::<_, Option<i64>>(0),
        )?
        && source_status(&tx, old)? == "indexed"
    {
        retire(&tx, old, "superseded")?;
    }
    reindex(&tx, source)?;
    let mut restored_chunks = vec![id];
    let mut report = json!({"restored": id, "was": status});
    if status == "superseded" {
        let (undone, restored) = undo_merges(&tx, source, 0)?;
        if !undone.is_empty() {
            report["undid_merge"] = json!(undone);
            report["also_restored"] = json!(restored);
        }
        restored_chunks.extend(restored);
    }
    clear_terminal_for_chunks_in_tx(&tx, &restored_chunks)?;
    tx.commit()?;
    let _ = lexical::sync(c); // a stale derived index catches up at the next query
    Ok(report)
}
