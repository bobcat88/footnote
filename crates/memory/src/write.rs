//! Writing memories: near-duplicate checks, remember, backfill, forget and restore.

use super::{
    ANCHORS, Connection, Context, HashMap, HashSet, KINDS, MAX_ANCHORS, MAX_BATCH, MAX_TEXT,
    MEMORY_SCOPE, MemoryTtl, ORIGINS, PREFIX, PUBLIC_MEMORY, PathBuf, RECALL_SNIPPET_LIMIT, Result,
    SAVED_AT, SUPERSESSION_COSINE_THRESHOLD, TAGS, Value, anchor_list, attach_possible_supersedes,
    bail, current_utc_date, date, expired_sessions, extract_text_anchors, field, has_files,
    has_tags, hash, json, lexical, memory_source, mentions_project, normalize_scope, now_secs,
    params, project_scope, recall, retire, retire_status, semantic, sensitive_content_reason,
    tag_list, undo_merges,
};

fn norm_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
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

/// Whether `candidate` and `existing` are normalized or 1-inflection/stopword near-duplicates (#223),
/// while strictly preserving distinct numbers, code anchors, polarity words, and ordinals.
#[derive(Clone)]
struct DedupCandidate {
    source_id: i64,
    chunk_id: i64,
    text: String,
    tokens: Vec<String>,
    anchors: Option<Vec<String>>,
}

fn is_near_duplicate(
    candidate: &str,
    tok_a: &[String],
    candidate_anchors: &mut Option<Vec<String>>,
    existing: &mut DedupCandidate,
) -> bool {
    let tok_b = &existing.tokens;
    if tok_a.is_empty() || tok_b.is_empty() {
        return false;
    }
    if tok_a == tok_b {
        return true;
    }
    let nums_a: Vec<&str> = tok_a
        .iter()
        .map(String::as_str)
        .filter(|w| w.bytes().any(|b| b.is_ascii_digit()))
        .collect();
    let nums_b: Vec<&str> = tok_b
        .iter()
        .map(String::as_str)
        .filter(|w| w.bytes().any(|b| b.is_ascii_digit()))
        .collect();
    if nums_a != nums_b {
        return false;
    }
    let content_a: Vec<&str> = tok_a
        .iter()
        .map(String::as_str)
        .filter(|w| !is_stopword_for_dedup(w))
        .collect();
    let content_b: Vec<&str> = tok_b
        .iter()
        .map(String::as_str)
        .filter(|w| !is_stopword_for_dedup(w))
        .collect();
    if content_a.len() < 3 || content_b.len() < 3 {
        return false;
    }
    let anchors = candidate_anchors.get_or_insert_with(|| extract_text_anchors(candidate));
    let existing_anchors = existing
        .anchors
        .get_or_insert_with(|| extract_text_anchors(&existing.text));
    if *anchors != *existing_anchors {
        return false;
    }
    if content_a == content_b {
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
    let key = (scope.to_owned(), kind.to_owned());
    if !cache.contains_key(&key) {
        let sql = format!(
            "SELECT s.id, c.id, c.text FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id
             WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE}=?1 AND m.kind=?2
             ORDER BY c.id DESC"
        );
        let mut stmt = tx.prepare_cached(&sql)?;
        let candidates = stmt
            .query_map(params![scope, kind], |r| {
                let text: String = r.get(2)?;
                Ok(DedupCandidate {
                    source_id: r.get(0)?,
                    chunk_id: r.get(1)?,
                    tokens: norm_tokens(&text),
                    text,
                    anchors: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        cache.insert(key.clone(), candidates);
    }
    let tokens = norm_tokens(text);
    let mut anchors = None;
    for existing in cache.get_mut(&key).into_iter().flatten() {
        if is_near_duplicate(text, &tokens, &mut anchors, existing) {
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

/// Retire same-scope handoffs observed no later than the new handoff.
fn retire_older_handoffs_in_tx(
    tx: &Connection,
    keep_source_id: i64,
    scope: &str,
    observed_at: &str,
) -> Result<Vec<i64>> {
    let mut retired = Vec::new();
    if has_tags(tx)? {
        let mut stmt = tx.prepare(&format!(
            "SELECT m.source_id FROM memories m JOIN sources s ON s.id=m.source_id
             WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE}=?1 AND m.kind='session'
               AND m.source_id<>?2 AND m.observed_at<=?3
               AND s.id IN (SELECT source_id FROM memory_tags WHERE tag='handoff')"
        ))?;
        let ids: Vec<i64> = stmt
            .query_map(params![scope, keep_source_id, observed_at], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for sid in ids {
            retire(tx, sid, "superseded")?;
            retired.push(sid);
        }
    }
    Ok(retired)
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
/// a memory saved as `user` (or `global`) whose text names `current_project` is stored in that project instead.
pub fn remember_in_project(
    c: &mut Connection,
    items: &Value,
    models: &[PathBuf],
    origin: &str,
    current_project: Option<&str>,
) -> Result<Value> {
    let items = items
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= MAX_BATCH)
        .with_context(|| format!("expected a JSON array of 1 to {MAX_BATCH} memories"))?;
    if has_files(c)? {
        bail!(
            "this is a corpus database; agent memory goes in its own database (agents never write to a corpus)"
        );
    }
    let routing_project = current_project.map(project_scope).filter(|p| {
        !p.is_empty()
            && !matches!(p.as_str(), "global" | "user" | "personal")
            && !p.starts_with("repo:")
    });
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(TAGS)?;
    tx.execute_batch(ANCHORS)?;
    tx.execute_batch(ORIGINS)?;
    tx.execute_batch(SAVED_AT)?;
    let ttl = ttl_for(&tx);
    let saved_now = now_secs();
    let (mut stored, mut duplicates, mut routed, mut quarantined) = (Vec::new(), 0, 0, 0);
    let mut deduplicated: Vec<Value> = Vec::new();
    let mut personal_proposals = 0;
    let mut active_saved: Vec<(usize, i64, String)> = Vec::new();
    // The `session` of each saved fix, by chunk id, so recurrence keys need no second read (#435).
    let mut fix_sessions: HashMap<i64, Option<&str>> = HashMap::new();
    let mut active_sources: HashMap<i64, i64> = HashMap::new();
    let mut exclude_ids: HashSet<i64> = HashSet::new();
    let mut dedup_candidates = HashMap::new();
    let mut expired_checks = HashSet::new();
    let mut indexed_changed = false;
    for m in items {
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
            && let Some(ref project) = routing_project
            && mentions_project(text, project)
        {
            scope = project.clone();
            routed_from = Some("user");
            routed += 1;
        }
        let personal_proposal = origin == "mcp" && scope == "personal";
        personal_proposals += usize::from(personal_proposal);
        let observed = field(m, "observed_at", 10)?.context("`observed_at` is required")?;
        date(observed)?;
        let session = field(m, "session", 200)?;
        let tags = tag_list(&m["tags"])?;
        let mut anchors = anchor_list(&m["code"])?;
        for auto in extract_text_anchors(text) {
            if anchors.len() >= MAX_ANCHORS {
                break;
            }
            if !anchors.contains(&auto) {
                anchors.push(auto);
            }
        }
        let mut superseded_chunk: Option<i64> = None;
        let supersedes = match &m["supersedes"] {
            Value::Null => None,
            v => {
                let target_chunk = v.as_i64().context("`supersedes` must be a memory id")?;
                let (source, private) = memory_source(&tx, target_chunk, origin == "mcp")?;
                let status = source_status(&tx, source)?;
                anyhow::ensure!(
                    status == "indexed",
                    "cannot supersede memory {target_chunk} with status `{status}`"
                );
                anyhow::ensure!(
                    private == (scope == "personal"),
                    "supersession crosses the personal scope boundary"
                );
                superseded_chunk = Some(target_chunk);
                Some(source)
            }
        };
        if !personal_proposal
            && origin == "mcp"
            && supersedes.is_none()
            && let Some(existing_id) =
                near_duplicate_existing(&tx, &scope, kind, text, &mut dedup_candidates)?
        {
            duplicates += 1;
            deduplicated.push(json!({
                "existing_id": existing_id,
                "kind": kind,
                "scope": scope,
                "reason": "near_duplicate",
            }));
            continue;
        }
        let path = format!(
            "{PREFIX}{}",
            &hash(format!("{scope}\n{kind}\n{text}").as_bytes())[..32]
        );
        // New, or revived after a forget; an identical live memory is a duplicate.
        let changed = tx.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,1,'indexed','memory-v1') ON CONFLICT(path) DO UPDATE SET status='indexed',revision=sources.revision+1 WHERE sources.status NOT IN ('indexed','pending') AND NOT ?4",
            params![format!("{PREFIX}{scope}"), path, hash(text.as_bytes()), personal_proposal],
        )?;
        if changed == 0 {
            duplicates += usize::from(!personal_proposal);
            continue;
        }
        let id: i64 = tx.query_row("SELECT id FROM sources WHERE path=?1", [&path], |r| {
            r.get(0)
        })?;
        tx.execute(
            "DELETE FROM search_fts WHERE rowid IN (SELECT id FROM chunks WHERE source_id=?1)",
            [id],
        )?;
        tx.execute("DELETE FROM chunks WHERE source_id=?1", [id])?;
        let link_supersedes = supersedes.filter(|&old| old != id);
        tx.execute(
            "INSERT OR REPLACE INTO memories VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, kind, scope, observed, session, link_supersedes],
        )?;
        tx.execute("DELETE FROM memory_tags WHERE source_id=?1", [id])?;
        let mut insert_tag = tx.prepare_cached("INSERT INTO memory_tags VALUES(?1,?2)")?;
        for t in &tags {
            insert_tag.execute(params![id, t])?;
        }
        drop(insert_tag);
        if tags.contains(&"guarded") {
            crate::recurrence::sync_guarded_marker(&tx, id, true)?;
        }
        tx.execute("DELETE FROM memory_anchors WHERE source_id=?1", [id])?;
        let mut insert_anchor = tx.prepare_cached("INSERT INTO memory_anchors VALUES(?1,?2)")?;
        for a in &anchors {
            insert_anchor.execute(params![id, a])?;
        }
        drop(insert_anchor);
        tx.execute(
            "INSERT OR REPLACE INTO memory_origin VALUES(?1,?2)",
            params![id, origin],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO memory_saved_at VALUES(?1,?2)",
            params![id, saved_now],
        )?;
        // The heading carries kind, scope and date: every hit shows them, and the model can tell an old fact from a new one.
        footnote_search::store::add_chunk(
            &tx,
            id,
            &format!("{kind} · {scope} · {observed}"),
            None,
            1,
            text,
            "",
        )?;
        let sensitive_reason = if origin == "mcp" && scope != "personal" {
            sensitive_content_reason(text)
        } else {
            None
        };
        let pending = personal_proposal
            || sensitive_reason.is_some()
            || (origin == "mcp"
                && kind == "preference"
                && (scope == "global" || tags.contains(&"binding")));
        if pending {
            retire(&tx, id, "pending")?; // what it supersedes stays live until the user approves it
        } else if let Some(old) = supersedes.filter(|&old| old != id) {
            retire(&tx, old, "superseded")?;
            indexed_changed = true;
            remove_dedup_candidates(&mut dedup_candidates, &[old]);
            if let Some(old_chunk) = superseded_chunk {
                exclude_ids.insert(old_chunk);
            }
        }
        // A proposal cannot double as a lookup for a private ID or confirm an existing record.
        if personal_proposal {
            continue;
        }
        let chunk: i64 = tx.query_row("SELECT id FROM chunks WHERE source_id=?1", [id], |r| {
            r.get(0)
        })?;
        exclude_ids.insert(chunk);
        if !pending
            && scope != "personal"
            && kind == "session"
            && observed <= current_utc_date().as_str()
        {
            let is_handoff = tags.contains(&"handoff");
            // Relative to the memory's own date: a backdated save retires what was already stale on that day.
            let at = if observed == current_utc_date().as_str() {
                saved_now
            } else {
                recall::parse_days(observed).map_or(saved_now, |d| d * 86_400 + 86_399)
            };
            let mut retired_sources = if is_handoff {
                retire_older_handoffs_in_tx(&tx, id, &scope, observed)?
            } else {
                Vec::new()
            };
            let check_key = (scope.clone(), at);
            if expired_checks.insert(check_key) {
                for source in retire_stale_sessions_in_tx(&tx, Some(&scope), &ttl, at)? {
                    if !retired_sources.contains(&source) {
                        retired_sources.push(source);
                    }
                }
            }
            indexed_changed |= !retired_sources.is_empty();
            remove_dedup_candidates(&mut dedup_candidates, &retired_sources);
            for rs in retired_sources {
                if let Some(rc) = active_sources.remove(&rs) {
                    active_saved.retain(|(_, cid, _)| *cid != rc);
                }
            }
        }
        let mut row = json!({"id": chunk, "kind": kind, "scope": scope, "tags": tags});
        if let Some(from) = routed_from {
            row["routed_from"] = json!(from);
            row["routed_reason"] = json!(format!("text names current project `{scope}`"));
        }
        if pending {
            row["pending_review"] = json!(true);
        }
        if let Some(reason) = sensitive_reason {
            quarantined += 1;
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
        let row_idx = stored.len();
        stored.push(row);
        if kind == "fix" {
            fix_sessions.insert(chunk, session);
        }
        if !pending && scope != "personal" {
            indexed_changed = true;
            active_sources.insert(id, chunk);
            let key = (scope.clone(), kind.to_string());
            if let Some(candidates) = dedup_candidates.get_mut(&key) {
                candidates.insert(
                    0,
                    DedupCandidate {
                        source_id: id,
                        chunk_id: chunk,
                        text: text.to_owned(),
                        tokens: norm_tokens(text),
                        anchors: None,
                    },
                );
            }
            active_saved.push((row_idx, chunk, scope));
        }
    }
    tx.commit()?;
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
            let mut keys: Vec<(i64, String)> = Vec::new();
            for item in &stored {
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
    Ok(report)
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
    forget_with_visibility(c, id, false)
}

pub fn forget_with_visibility(c: &mut Connection, id: i64, agent: bool) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (source, _) = memory_source(&tx, id, agent)?;
    retire(&tx, source, "deleted")?;
    tx.commit()?;
    Ok(json!({"forgotten": id}))
}

/// Undo `forget` (or a supersession): the memory is searchable again, at a new revision. Nothing was ever deleted.
/// Restoring a memory that `memory-clean --merge` replaced undoes that whole merge (#694): every source it replaced comes
/// back and the merged memory is retired, so the live set is what it was before the merge.
pub fn restore(c: &mut Connection, id: i64) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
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

pub(crate) fn source_status(c: &Connection, source: i64) -> Result<String> {
    Ok(
        c.query_row("SELECT status FROM sources WHERE id=?1", [source], |r| {
            r.get(0)
        })?,
    )
}

pub(crate) fn chunk_of(c: &Connection, source: i64) -> Result<i64> {
    Ok(c.query_row(
        "SELECT min(id) FROM chunks WHERE source_id=?1",
        [source],
        |r| r.get(0),
    )?)
}

/// Make a retired memory searchable again, at a new revision.
pub(crate) fn reindex(tx: &Connection, source: i64) -> Result<()> {
    tx.execute(
        "UPDATE sources SET status='indexed',revision=revision+1 WHERE id=?1",
        [source],
    )?;
    tx.execute("INSERT INTO search_fts(rowid,text,heading) SELECT id,text,heading FROM chunks WHERE source_id=?1", [source])?;
    Ok(())
}
