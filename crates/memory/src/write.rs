//! Writing memories: near-duplicate checks, remember, backfill, forget and restore.

use super::{
    ANCHORS, Connection, Context, HashMap, HashSet, KINDS, MAX_ANCHORS, MAX_BATCH, MAX_TEXT,
    MEMORY_SCOPE, MemoryTtl, PUBLIC_MEMORY, PathBuf, RECALL_SNIPPET_LIMIT, Result,
    SUPERSESSION_COSINE_THRESHOLD, Value, anchor_list, attach_possible_supersedes, bail, date,
    end_of_day, expired_sessions, extract_text_anchors, field, has_files, has_handoff_context,
    has_tags, json, lexical, live_memory_source, memory_source, mentions_project,
    metadata::has_table, normalize_scope, now_secs, params, parse_days, project_scope, reindex,
    retire, retire_status, semantic, sensitive_content_reason, source_status, tag_list,
    undo_merges,
};
use crate::store_ops::{
    MemoryRecord, RecurrenceState, agent_memory_source, ensure_write_tables, write_memory_tx,
};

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
        if need == 0 {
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

fn near_duplicate_existing(
    tx: &Connection,
    scope: &str,
    kind: &str,
    text: &str,
    cache: &mut HashMap<(String, String), Vec<DedupCandidate>>,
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
        let guard = if kind == "session" {
            crate::scope::recall_guard(has_tags(tx)?)
        } else {
            String::new()
        };
        if has_table(tx, "search_fts")? {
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
) -> Result<Vec<i64>> {
    let mut retired = Vec::new();
    if has_tags(tx)? {
        let ctx_sql = if has_handoff_context(tx)? {
            if handoff_context.is_some() {
                " AND EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id AND hc.context=?4)"
            } else {
                " AND NOT EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id)"
            }
        } else {
            ""
        };
        let mut stmt = tx.prepare(&format!(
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
pub fn remember_in_project(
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
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_write_tables(&tx)?;
    let mut batch = SaveBatch::new(&tx, origin, handoff_context);
    // Each item is checked against the rows the items before it wrote, as if they were saved one by one.
    for m in items {
        let item = parse_remember_item(&tx, m, origin, routing_project.as_deref())?;
        batch.save(&tx, item)?;
    }
    tx.commit()?;
    Ok(post_commit_enrich(c, batch, models))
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

/// One `remember` item, checked: what the caller sent, with the scope routed and the code anchors completed.
pub(crate) struct RememberItem<'a> {
    text: &'a str,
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
}

/// Check one `remember` item in `tx` and route its scope. `origin == "mcp"` limits `supersedes` to public memories of the
/// same scope, and a `binding` or `locked` target sends the change to review (#472).
pub(crate) fn parse_remember_item<'a>(
    tx: &Connection,
    m: &'a Value,
    origin: &str,
    routing_project: Option<&str>,
) -> Result<RememberItem<'a>> {
    let text = field(m, "text", MAX_TEXT)?
        .context("`text` is required")?
        .trim();
    let kind = field(m, "kind", 20)?.context("`kind` is required")?;
    if !KINDS.contains(&kind) {
        bail!("`kind` must be one of {KINDS:?}");
    }
    let mut scope = normalize_scope(
        field(m, "scope", 200)?
            .context("`scope` is required: a project name, \"user\" or \"personal\"")?,
    );
    let mut routed_from: Option<&'static str> = None;
    if scope == "global"
        && let Some(project) = routing_project
        && (kind == "session" || mentions_project(text, project))
    {
        scope = project.to_owned();
        routed_from = Some("user");
    }
    anyhow::ensure!(
        kind != "session" || scope != "global",
        "session memories require a project scope"
    );
    let observed = field(m, "observed_at", 10)?.context("`observed_at` is required")?;
    date(observed)?;
    let session = field(m, "session", 200)?;
    let tags = tag_list(&m["tags"])?;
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
    let mut anchors = anchor_list(&m["code"])?;
    for auto in extract_text_anchors(text) {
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
            let (source, private) = live_memory_source(tx, target_chunk, origin == "mcp")?;
            anyhow::ensure!(
                private == (scope == "personal"),
                "supersession crosses the personal scope boundary"
            );
            if origin == "mcp" {
                let target_scope: String = tx.query_row(
                    &format!("SELECT {MEMORY_SCOPE} FROM memories m WHERE m.source_id=?1"),
                    [source],
                    |r| r.get(0),
                )?;
                let target_scope = normalize_scope(&target_scope);
                anyhow::ensure!(
                    target_scope == scope,
                    "memory {target_chunk} is in scope `{target_scope}`; a memory in scope `{scope}` cannot supersede it. Save with scope `{target_scope}`, or save without `supersedes`"
                );
                anyhow::ensure!(
                    !has_tags(tx)? || !tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM memory_tags WHERE source_id=?1 AND tag='handoff')",
                        [source], |r| r.get::<_, bool>(0),
                    )?,
                    "handoffs are replaced automatically in their own context"
                );
                supersedes_guarded = has_tags(tx)?
                    && tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM memory_tags WHERE source_id=?1 AND tag IN ('binding','locked'))",
                        [source],
                        |r| r.get(0),
                    )?;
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
    })
}

/// What one `remember` call has saved so far in its transaction, and what the post-commit stage needs.
pub(crate) struct SaveBatch<'a> {
    origin: &'a str,
    handoff_context: Option<&'a str>,
    ttl: MemoryTtl,
    saved_now: i64,
    stored: Vec<Value>,
    duplicates: usize,
    routed: usize,
    quarantined: usize,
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
        Self {
            origin,
            handoff_context: handoff_context.map(str::trim).filter(|s| !s.is_empty()),
            ttl: ttl_for(tx),
            saved_now: now_secs(),
            stored: Vec::new(),
            duplicates: 0,
            routed: 0,
            quarantined: 0,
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
            && let Some(existing_id) =
                near_duplicate_existing(tx, &scope, kind, text, &mut self.dedup_candidates)?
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
        let Some(id) = write_memory_tx(
            tx,
            &MemoryRecord {
                scope: &scope,
                kind,
                observed,
                session,
                supersedes,
                text,
                tags: &tags,
                anchors: &anchors,
                origin,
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
        let sensitive_reason = if origin == "mcp" && scope != "personal" {
            sensitive_content_reason(text)
        } else {
            None
        };
        let pending = personal_proposal
            || sensitive_reason.is_some()
            || (origin == "mcp" && supersedes_guarded)
            || (origin == "mcp"
                && kind == "preference"
                && (scope == "global" || tags.contains(&"binding")));
        if pending {
            retire(tx, id, "pending")?; // what it supersedes stays live until the user approves it
        } else if let Some(old) = supersedes.filter(|&old| old != id) {
            retire(tx, old, "superseded")?;
            self.indexed_changed = true;
            remove_dedup_candidates(&mut self.dedup_candidates, &[old]);
            if let Some(old_chunk) = self.active_sources.remove(&old).or(superseded_chunk) {
                self.active_saved.retain(|(_, cid, _)| *cid != old_chunk);
                self.exclude_ids.insert(old_chunk);
            }
        }
        // A proposal cannot double as a lookup for a private ID or confirm an existing record.
        if personal_proposal {
            return Ok(());
        }
        let chunk: i64 = tx.query_row("SELECT id FROM chunks WHERE source_id=?1", [id], |r| {
            r.get(0)
        })?;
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
            row["routed_reason"] = if kind == "session" {
                json!("session memories belong to the current project")
            } else {
                json!(format!("text names current project `{scope}`"))
            };
        }
        if pending {
            row["pending_review"] = json!(true);
        }
        if let Some(reason) = sensitive_reason {
            self.quarantined += 1;
            row["quarantined"] = json!(true);
            row["quarantine_reason"] = json!(format!(
                "sensitive content detected ({reason}); quarantined for review — store private data with scope \"personal\""
            ));
        }
        if origin == "mcp" && text.chars().count() > RECALL_SNIPPET_LIMIT {
            row["length_warning"] = json!(format!(
                "exceeds {RECALL_SNIPPET_LIMIT}-char recall snippet limit; keep memories <= 450 chars so tails are not clipped"
            ));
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
                    text: text.to_owned(),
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
            retire_older_handoffs_in_tx(tx, id, scope, observed, self.handoff_context)?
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
    let SaveBatch {
        mut stored,
        duplicates,
        routed,
        quarantined,
        personal_proposals,
        deduplicated,
        active_saved,
        fix_sessions,
        exclude_ids,
        indexed_changed,
        ..
    } = batch;
    let lexical_index = if indexed_changed {
        match lexical::sync(c) {
            Ok(Some(_)) => "ready",
            Ok(None) => "not_applicable",
            Err(_) => "unavailable",
        }
    } else {
        "not_applicable"
    };
    let mut embeddings_report = None;
    if indexed_changed && !models.is_empty() {
        // Only new or changed memories are encoded; the rest are reused. The memories are already committed, so a model
        // that cannot load leaves them lexical-only and goes in the report, never fails the save (#357).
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
    if quarantined != 0 {
        report["note"] = json!(
            "Sensitive content was quarantined to pending review in `footnote memory-review`; private financial/PII or credential data belongs in `scope: \"personal\"`."
        );
    } else if personal_proposals != 0 || has_pending {
        report["note"] = json!(
            "Agent-proposed user/global preferences, binding preferences and personal memories wait for user review in `footnote memory-review`."
        );
    }
    report["lexical_index"] = json!(lexical_index);
    if let Some(emb) = embeddings_report {
        report["embeddings"] = emb;
    }
    report
}

/// A saved fix that looks like an older memory is a recurrence of it: one per hit, keyed by the fix's session (or the save).
fn record_fix_recurrences(
    c: &mut Connection,
    stored: &[Value],
    fix_sessions: &HashMap<i64, Option<&str>>,
) {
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
    let _ = crate::recurrence::record_recurrences(c, &hits);
}

/// Idempotently backfill `memory_anchors` from active (non-forgotten, non-superseded) memory texts (#512).
pub fn backfill_anchors(c: &mut Connection) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(ANCHORS)?;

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
    tx.commit()?;
    Ok(json!({"forgotten": id}))
}

/// `forget` for an agent session: only a live memory that is global or belongs to `project` (#534).
pub fn forget_for_agent(c: &mut Connection, id: i64, project: Option<&str>) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::metadata::ensure_candidate_generation(&tx)?;
    let source = agent_memory_source(&tx, id, project)?;
    retire(&tx, source, "deleted")?;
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
    {
        retire(&tx, old, "superseded")?;
    }
    reindex(&tx, source)?;
    let mut report = json!({"restored": id, "was": status});
    if status == "superseded" {
        let (undone, restored) = undo_merges(&tx, source, 0)?;
        if !undone.is_empty() {
            report["undid_merge"] = json!(undone);
            report["also_restored"] = json!(restored);
        }
    }
    tx.commit()?;
    let _ = lexical::sync(c); // a stale derived index catches up at the next query
    Ok(report)
}

#[cfg(test)]
mod near_duplicate_tests {
    use super::*;
    use crate::test_alloc::count_allocs;

    /// The check as it was before #476: every existing memory tokenized up front, candidate vectors rebuilt per memory.
    fn reference_is_near_duplicate(a: &str, b: &str) -> bool {
        let tok_a = norm_tokens(a);
        let tok_b = norm_tokens(b);
        if tok_a.is_empty() || tok_b.is_empty() {
            return false;
        }
        if tok_a == tok_b {
            return true;
        }
        let nums = |t: &[String]| -> Vec<String> {
            t.iter()
                .filter(|w| w.bytes().any(|b| b.is_ascii_digit()))
                .cloned()
                .collect()
        };
        let content = |t: &[String]| -> Vec<String> {
            t.iter()
                .filter(|w| !is_stopword_for_dedup(w))
                .cloned()
                .collect()
        };
        if nums(&tok_a) != nums(&tok_b) {
            return false;
        }
        let (content_a, content_b) = (content(&tok_a), content(&tok_b));
        if content_a.len() < 3 || content_b.len() < 3 {
            return false;
        }
        if extract_text_anchors(a) != extract_text_anchors(b) {
            return false;
        }
        if content_a == content_b {
            return true;
        }
        if content_a.len() == content_b.len() && content_a.len() >= 4 {
            let diffs: Vec<_> = content_a
                .iter()
                .zip(&content_b)
                .filter(|(x, y)| x != y)
                .collect();
            if let [(wa, wb)] = diffs[..] {
                return !is_protected_diff_word(wa)
                    && !is_protected_diff_word(wb)
                    && shares_inflection_stem(wa, wb);
            }
        }
        false
    }

    fn candidate(id: i64, text: &str) -> DedupCandidate {
        DedupCandidate {
            source_id: id,
            chunk_id: id,
            text: text.to_owned(),
            tokens: None,
            anchors: None,
        }
    }

    fn check(a: &str, b: &str) -> bool {
        let tokens = norm_tokens(a);
        let mut probe = DedupProbe::new(a, &tokens);
        is_near_duplicate(&mut probe, &mut candidate(1, b))
    }

    #[test]
    fn near_duplicate_prefilter_matches_reference() {
        let texts = [
            "Always run `cargo test --locked` before commit.",
            "always run cargo test --locked before commit!",
            "Always run `cargo test --locked` before committing.",
            "Always run cargo test before committing.",
            "Staging database port is 5433 for orchard.",
            "Staging database port is 5434 for orchard.",
            "The staging database port is 5433 for the orchard.",
            "ÉCOLE Straße naïve café stores data.",
            "école strasse naïve café storing data.",
            "École Straße naïve café storing data.",
            "Prompt recall skips duplicate IDs already delivered in the pack.",
            "Prompt recall skip duplicate IDs already delivered in the pack.",
            "Never enable the cache.",
            "Always enable the cache.",
            "the of a an",
            "The of a an",
            "",
            "!!!",
            "A",
            "word",
            "Word.",
        ];
        for a in texts {
            for b in texts {
                assert_eq!(
                    check(a, b),
                    reference_is_near_duplicate(a, b),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn near_duplicate_allocations_drop_for_unrelated_scope() {
        // 2,000 unrelated memories of about 60 lowercase words each, as a scope cache loaded from the database.
        let mut seed: u64 = 0x5eed;
        let mut word = || {
            let mut w = String::new();
            for _ in 0..7 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                w.push(char::from(b'a' + (seed >> 59) as u8 % 26));
            }
            w
        };
        let existing: Vec<DedupCandidate> = (0..2000)
            .map(|i| {
                let text = (0..60).map(|_| word()).collect::<Vec<_>>().join(" ");
                candidate(i, &text)
            })
            .collect();
        let saved = "Prompt recall skips duplicate identifiers already delivered in the pack.";

        let (old_hit, old_allocs) = count_allocs(|| {
            existing
                .iter()
                .any(|e| reference_is_near_duplicate(saved, &e.text))
        });
        let db = Connection::open_in_memory().unwrap();
        let mut cache = HashMap::new();
        cache.insert(("alpha".to_owned(), "fact".to_owned()), existing);
        let (new_hit, new_allocs) = count_allocs(|| {
            near_duplicate_existing(&db, "alpha", "fact", saved, &mut cache).unwrap()
        });
        assert!(!old_hit && new_hit.is_none());
        eprintln!(
            "#476 near-duplicate check, 2000 unrelated memories: before {old_allocs} allocations, after {new_allocs}"
        );
        assert!(
            old_allocs > 100_000,
            "reference must tokenize every memory: {old_allocs}"
        );
        assert!(
            new_allocs < 100,
            "the prefilter must skip tokenizing unrelated memories: {new_allocs}"
        );
        assert!(cache.values().flatten().all(|e| e.tokens.is_none()));
    }
}

#[cfg(test)]
mod meta_tag_guard_tests {
    use super::*;

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("memory.db"), true).unwrap();
        (dir, c)
    }

    #[test]
    fn mcp_remember_rejects_disallowed_meta_tags() {
        let (_dir, mut c) = test_db();
        for tag in ["locked", "project-context", "guarded", "binding", "handoff"] {
            let item = json!([{
                "kind": "fact",
                "scope": "proj",
                "text": format!("attempting meta tag {tag} on a fact"),
                "observed_at": "2026-01-01",
                "tags": [tag]
            }]);
            let res = remember_in_context(&mut c, &item, &[], "mcp", Some("proj"), None);
            assert!(
                res.is_err(),
                "origin=mcp must reject META_TAG `{tag}` on kind=fact, got {res:?}"
            );
        }
    }

    #[test]
    fn mcp_remember_preserves_session_handoff_and_pending_preference_binding() {
        let (_dir, mut c) = test_db();
        let handoff = json!([{
            "kind": "session",
            "scope": "proj",
            "text": "session handoff summary for next turn",
            "observed_at": "2026-01-01",
            "tags": ["handoff"]
        }]);
        let res =
            remember_in_context(&mut c, &handoff, &[], "mcp", Some("proj"), Some("wt")).unwrap();
        let handoff_id = res["stored"][0]["id"].as_i64().unwrap();
        let handoff_status: String = c
            .query_row(
                "SELECT s.status FROM chunks ch JOIN sources s ON s.id = ch.source_id WHERE ch.id = ?1",
                [handoff_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(handoff_status, "indexed");

        let pref = json!([{
            "kind": "preference",
            "scope": "proj",
            "text": "always run targeted tests before full gate",
            "observed_at": "2026-01-01",
            "tags": ["binding"]
        }]);
        let res = remember_in_context(&mut c, &pref, &[], "mcp", Some("proj"), None).unwrap();
        let pref_id = res["stored"][0]["id"].as_i64().unwrap();
        let pref_status: String = c
            .query_row(
                "SELECT s.status FROM chunks ch JOIN sources s ON s.id = ch.source_id WHERE ch.id = ?1",
                [pref_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pref_status, "pending");
    }

    #[test]
    fn nfd_diacritics_match_dedup_fts_query() {
        let (_dir, mut c) = test_db();
        let first = json!([{
            "kind": "fact",
            "scope": "alpha",
            "text": "Use Re\u{0301}sume\u{0301}Parser for UTF8 text data in core",
            "observed_at": "2026-12-01",
        }]);
        let r1 = remember(&mut c, &first, &[], "cli").unwrap();
        assert_eq!(r1["stored"].as_array().unwrap().len(), 1);

        let second = json!([{
            "kind": "fact",
            "scope": "alpha",
            "text": "Use Re\u{0301}sume\u{0301}Parser for UTF8 text data on core",
            "observed_at": "2026-12-01",
        }]);
        let r2 = remember(&mut c, &second, &[], "mcp").unwrap();
        assert_eq!(
            r2["duplicates"].as_u64().unwrap(),
            1,
            "NFD near-duplicate should match FTS5 unicode61: {r2:?}"
        );
    }

    #[test]
    fn same_batch_supersession_removes_old_from_active_sources() {
        let (_dir, mut c) = test_db();
        let saved = remember(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "old fact to supersede", "observed_at": "2026-12-01"}]),
            &[],
            "cli",
        )
        .unwrap();
        let old_chunk = saved["stored"][0]["id"].as_i64().unwrap();
        let old_src: i64 = c
            .query_row(
                "SELECT source_id FROM chunks WHERE id=?1",
                [old_chunk],
                |r| r.get(0),
            )
            .unwrap();

        let tx = c.transaction().unwrap();
        let mut state = SaveBatch::new(&tx, "cli", None);
        state.active_sources.insert(old_src, old_chunk);
        state.active_saved.push((0, old_chunk, "alpha".to_string()));
        state
            .save(
                &tx,
                RememberItem {
                    text: "new fact superseding old",
                    kind: "fact",
                    scope: "alpha".to_string(),
                    routed_from: None,
                    observed: "2026-12-02",
                    session: None,
                    tags: vec![],
                    anchors: vec![],
                    supersedes: Some((old_src, old_chunk)),
                    supersedes_guarded: false,
                },
            )
            .unwrap();
        assert!(
            !state.active_sources.contains_key(&old_src),
            "superseded source must be removed from active_sources"
        );
        assert!(
            state
                .active_saved
                .iter()
                .all(|(_, cid, _)| *cid != old_chunk),
            "superseded chunk must be removed from active_saved"
        );
    }
}
