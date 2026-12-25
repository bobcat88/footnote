// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Reviewed local usefulness feedback and deterministic consolidation suggestions (#747).
//!
//! Design invariants:
//! - Lazy tables: created only when valid feedback is recorded, never in default `SCHEMA` or opens.
//! - Zero prompt text stored: only bounded structured identifiers, signal enums, hashes, and timestamps.
//! - Strict human-review gate: feedback never merges, retires, or mutates memories without explicit
//!   confirmation via [`confirm_suggestion`], and confirmed actions remain reversible via `restore`.
//! - Anti-amplification / loop guard: `(memory_id, recall_event_id)` is deduplicated, self-generated
//!   feedback (`origin == "suggestion_self"`) is rejected/ignored, and decided (rejected or confirmed)
//!   suggestions suppress re-proposal until genuinely new independent evidence arrives.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use super::{MergeFacts, has_table, lexical, merge_in_tx, now_secs, retire};
use crate::metadata::hydrate_chunked;
use crate::{MEMORY_SCOPE, PUBLIC_MEMORY, normalize_scope};

/// Lazy table storing auditable local usefulness signals without prompt text.
pub const USEFULNESS_FEEDBACK_TABLE: &str = "memory_usefulness_feedback";

/// Lazy table storing deterministic consolidation proposals and human decisions.
pub const CONSOLIDATION_SUGGESTIONS_TABLE: &str = "memory_consolidation_suggestions";

/// Reserved feedback origin for self-generated suggestion echoes (always ignored).
pub const SELF_FEEDBACK_ORIGIN: &str = "suggestion_self";

/// Minimum number of independent feedback events required before proposing a merge or retirement.
pub const MIN_ACTIONABLE_FEEDBACK: usize = 2;

/// Minimum number of genuinely new independent supporting events required after a human decision
/// (rejection or confirmation followed by restore) before the same action is proposed again.
pub const MIN_NEW_EVIDENCE_AFTER_DECISION: usize = 2;

const MAX_EVENT_ID_LEN: usize = 128;
const MAX_ORIGIN_LEN: usize = 48;
const MAX_TOKEN_LEN: usize = 64;
const MAX_REVIEWER_LEN: usize = 64;

const FEEDBACK_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS memory_usefulness_feedback(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id INTEGER NOT NULL,
    source_id INTEGER NOT NULL REFERENCES sources(id),
    recall_event_id TEXT NOT NULL,
    project_scope TEXT NOT NULL,
    signal TEXT NOT NULL CHECK(signal IN ('useful','not_useful','stale','duplicate')),
    origin TEXT NOT NULL,
    reviewer TEXT,
    reason_code TEXT,
    evidence_source_id INTEGER,
    evidence_sha256 TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE(memory_id, recall_event_id)
);
CREATE INDEX IF NOT EXISTS memory_usefulness_feedback_by_memory
    ON memory_usefulness_feedback(memory_id, project_scope);
CREATE INDEX IF NOT EXISTS memory_usefulness_feedback_by_scope
    ON memory_usefulness_feedback(project_scope, memory_id, id);";

const SUGGESTIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS memory_consolidation_suggestions(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id INTEGER NOT NULL,
    source_id INTEGER NOT NULL REFERENCES sources(id),
    project_scope TEXT NOT NULL,
    action TEXT NOT NULL CHECK(action IN ('keep','review_merge','review_retire')),
    status TEXT NOT NULL CHECK(status IN ('pending','confirmed','rejected','superseded')),
    partner_memory_id INTEGER,
    evidence_count INTEGER NOT NULL,
    useful_count INTEGER NOT NULL,
    not_useful_count INTEGER NOT NULL,
    stale_count INTEGER NOT NULL,
    duplicate_count INTEGER NOT NULL,
    evidence_watermark INTEGER NOT NULL,
    reason_code TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    decided_at INTEGER,
    decided_by TEXT,
    decision_code TEXT,
    applied_action TEXT,
    applied_memory_id INTEGER,
    prior_status TEXT
);
CREATE INDEX IF NOT EXISTS memory_consolidation_suggestions_by_memory
    ON memory_consolidation_suggestions(memory_id, project_scope, status);
CREATE INDEX IF NOT EXISTS memory_consolidation_suggestions_by_status
    ON memory_consolidation_suggestions(status, project_scope);
CREATE INDEX IF NOT EXISTS memory_consolidation_suggestions_by_scope
    ON memory_consolidation_suggestions(project_scope, id);
CREATE INDEX IF NOT EXISTS memory_consolidation_suggestions_by_scope_status
    ON memory_consolidation_suggestions(project_scope, status, id);";

/// Closed vocabulary of local usefulness feedback signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FeedbackSignal {
    Useful,
    NotUseful,
    Stale,
    Duplicate,
}

impl FeedbackSignal {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Useful => "useful",
            Self::NotUseful => "not_useful",
            Self::Stale => "stale",
            Self::Duplicate => "duplicate",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "useful" => Ok(Self::Useful),
            "not_useful" => Ok(Self::NotUseful),
            "stale" => Ok(Self::Stale),
            "duplicate" => Ok(Self::Duplicate),
            other => bail!("unknown feedback signal `{other}`"),
        }
    }
}

/// Deterministic consolidation recommendation. None of these mutate memory without explicit confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConsolidationAction {
    Keep,
    ReviewMerge,
    ReviewRetire,
}

impl ConsolidationAction {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::ReviewMerge => "review_merge",
            Self::ReviewRetire => "review_retire",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "keep" => Ok(Self::Keep),
            "review_merge" => Ok(Self::ReviewMerge),
            "review_retire" => Ok(Self::ReviewRetire),
            other => bail!("unknown consolidation action `{other}`"),
        }
    }
}

/// Lifecycle state of a persisted consolidation suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionStatus {
    Pending,
    Confirmed,
    Rejected,
    Superseded,
}

impl SuggestionStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "confirmed" => Ok(Self::Confirmed),
            "rejected" => Ok(Self::Rejected),
            "superseded" => Ok(Self::Superseded),
            other => bail!("unknown suggestion status `{other}`"),
        }
    }
}

/// Result of attempting to record a usefulness feedback event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackRecordOutcome {
    Recorded { id: i64 },
    Duplicate { existing_id: i64 },
    IgnoredSelfGenerated,
}

/// Structured input for recording one local usefulness feedback event.
///
/// Only bounded metadata identifiers are accepted so prompt text cannot be persisted.
#[derive(Debug, Clone)]
pub struct FeedbackInput<'a> {
    pub memory_id: i64,
    pub recall_event_id: &'a str,
    pub project_scope: &'a str,
    pub signal: FeedbackSignal,
    pub origin: &'a str,
    pub reviewer: Option<&'a str>,
    pub reason_code: Option<&'a str>,
    /// Optional chunk id of a duplicate/merge partner or supporting memory (must differ from `memory_id`).
    pub evidence_memory_id: Option<i64>,
    /// Optional 64-char lowercase hex SHA-256 hash of approved local evidence.
    pub evidence_sha256: Option<&'a str>,
}

/// Aggregated independent feedback counts for a single memory within one project scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedbackCounts {
    pub useful: usize,
    pub not_useful: usize,
    pub stale: usize,
    pub duplicate: usize,
}

impl FeedbackCounts {
    #[must_use]
    pub fn total(self) -> usize {
        self.useful
            .saturating_add(self.not_useful)
            .saturating_add(self.stale)
            .saturating_add(self.duplicate)
    }

    #[must_use]
    pub fn negative_retire(self) -> usize {
        self.not_useful.saturating_add(self.stale)
    }

    #[must_use]
    pub fn negative_total(self) -> usize {
        self.not_useful
            .saturating_add(self.stale)
            .saturating_add(self.duplicate)
    }

    fn push(&mut self, signal: FeedbackSignal) {
        match signal {
            FeedbackSignal::Useful => self.useful = self.useful.saturating_add(1),
            FeedbackSignal::NotUseful => self.not_useful = self.not_useful.saturating_add(1),
            FeedbackSignal::Stale => self.stale = self.stale.saturating_add(1),
            FeedbackSignal::Duplicate => self.duplicate = self.duplicate.saturating_add(1),
        }
    }
}

/// Read-only summary of recorded feedback for one memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackSummary {
    pub memory_id: i64,
    pub source_id: i64,
    pub project_scope: String,
    pub counts: FeedbackCounts,
    pub partner_memory_id: Option<i64>,
    pub latest_feedback_id: i64,
    pub recommended_action: ConsolidationAction,
    pub reason_code: &'static str,
}

/// Persisted deterministic consolidation suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolidationSuggestion {
    pub id: i64,
    pub memory_id: i64,
    pub source_id: i64,
    pub project_scope: String,
    pub action: ConsolidationAction,
    pub status: SuggestionStatus,
    pub partner_memory_id: Option<i64>,
    pub counts: FeedbackCounts,
    pub evidence_watermark: i64,
    pub reason_code: String,
    pub created_at: i64,
    pub decided_at: Option<i64>,
    pub decided_by: Option<String>,
    pub decision_code: Option<String>,
    pub applied_action: Option<String>,
    pub applied_memory_id: Option<i64>,
    pub prior_status: Option<String>,
}

impl ConsolidationSuggestion {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "memory_id": self.memory_id,
            "source_id": self.source_id,
            "project_scope": self.project_scope,
            "action": self.action.as_str(),
            "status": self.status.as_str(),
            "partner_memory_id": self.partner_memory_id,
            "evidence_count": self.counts.total(),
            "useful_count": self.counts.useful,
            "not_useful_count": self.counts.not_useful,
            "stale_count": self.counts.stale,
            "duplicate_count": self.counts.duplicate,
            "evidence_watermark": self.evidence_watermark,
            "reason_code": self.reason_code,
            "created_at": self.created_at,
            "decided_at": self.decided_at,
            "decided_by": self.decided_by,
            "decision_code": self.decision_code,
            "applied_action": self.applied_action,
            "applied_memory_id": self.applied_memory_id,
            "prior_status": self.prior_status,
        })
    }
}

/// Memory assessed as `Keep` during proposal generation (never added to the mutable review queue).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepAssessment {
    pub memory_id: i64,
    pub source_id: i64,
    pub project_scope: String,
    pub counts: FeedbackCounts,
    pub reason_code: &'static str,
}

/// Candidate suggestion suppressed by a prior decision until enough new independent evidence arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuppressedProposal {
    pub memory_id: i64,
    pub source_id: i64,
    pub project_scope: String,
    pub action: ConsolidationAction,
    pub last_decision_status: SuggestionStatus,
    pub last_watermark: i64,
    pub new_supporting_events: usize,
    pub required_new_events: usize,
}

/// Full outcome of running [`propose_consolidation_suggestions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProposalReport {
    pub proposed: Vec<ConsolidationSuggestion>,
    pub kept: Vec<KeepAssessment>,
    pub suppressed: Vec<SuppressedProposal>,
    pub superseded_pending_ids: Vec<i64>,
}

/// Explicit human confirmation parameters for [`confirm_suggestion`].
#[derive(Debug, Clone)]
pub struct ConfirmRequest<'a> {
    pub suggestion_id: i64,
    pub reviewer: &'a str,
    /// Required when confirming `ConsolidationAction::ReviewMerge`: no merged text is ever invented.
    pub merged_text: Option<&'a str>,
    pub decision_code: Option<&'a str>,
}

/// Audit record returned by [`confirm_suggestion`] or [`reject_suggestion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestionDecision {
    pub suggestion_id: i64,
    pub memory_id: i64,
    pub project_scope: String,
    pub action: ConsolidationAction,
    pub status: SuggestionStatus,
    pub applied_action: String,
    pub applied_memory_id: Option<i64>,
    pub decided_by: String,
    pub decided_at: i64,
    pub decision_code: Option<String>,
}

/// Creates the lazy tables and their indexes. One read when everything is there already; a database from an
/// older version lacks the scope indexes and gets them here.
fn ensure_feedback_tables(tx: &Connection) -> Result<()> {
    let indexes: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name IN
             ('memory_usefulness_feedback_by_scope',
              'memory_consolidation_suggestions_by_scope',
              'memory_consolidation_suggestions_by_scope_status')",
        )?
        .query_row([], |r| r.get(0))?;
    if indexes < 3 {
        tx.execute_batch(FEEDBACK_SCHEMA)?;
        tx.execute_batch(SUGGESTIONS_SCHEMA)?;
    }
    Ok(())
}

fn is_self_generated_origin(origin: &str) -> bool {
    origin == SELF_FEEDBACK_ORIGIN || origin.starts_with("suggestion_self:")
}

/// A bounded identifier: trimmed (and lowercased when asked), 1..=`max_len` bytes of ASCII
/// alphanumerics plus `punctuation`. `charset` names that set in the error.
fn validate_ascii_field(
    raw: &str,
    field: &str,
    max_len: usize,
    lowercase: bool,
    punctuation: &[u8],
    charset: &str,
) -> Result<String> {
    let mut value = raw.trim().to_string();
    if lowercase {
        value.make_ascii_lowercase();
    }
    ensure!(
        !value.is_empty() && value.len() <= max_len,
        "{field} must be 1..={max_len} characters"
    );
    ensure!(
        value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b)),
        "{field} must contain only ASCII {charset}"
    );
    Ok(value)
}

fn validate_event_id(raw: &str) -> Result<String> {
    validate_ascii_field(
        raw,
        "recall_event_id",
        MAX_EVENT_ID_LEN,
        false,
        b"_-.:/",
        "identifier characters (no prompt text)",
    )
}

fn validate_origin(raw: &str) -> Result<String> {
    validate_ascii_field(
        raw,
        "origin",
        MAX_ORIGIN_LEN,
        true,
        b"_-:",
        "token characters",
    )
}

fn validate_optional_token(raw: Option<&str>, field: &str) -> Result<Option<String>> {
    raw.map(|value| {
        validate_ascii_field(
            value,
            field,
            MAX_TOKEN_LEN,
            true,
            b"_-",
            "token characters (no prompt text)",
        )
    })
    .transpose()
}

fn validate_reviewer(raw: &str) -> Result<String> {
    validate_ascii_field(
        raw,
        "reviewer",
        MAX_REVIEWER_LEN,
        false,
        b"._@:-",
        "label characters",
    )
}

fn validate_optional_reviewer(raw: Option<&str>) -> Result<Option<String>> {
    raw.map(validate_reviewer).transpose()
}

fn validate_optional_sha256(raw: Option<&str>) -> Result<Option<String>> {
    match raw {
        None => Ok(None),
        Some(hash) => {
            let trimmed = hash.trim();
            ensure!(
                trimmed.len() == 64
                    && trimmed
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
                "evidence_sha256 must be 64 lowercase hex characters"
            );
            Ok(Some(trimmed.to_string()))
        }
    }
}

fn lookup_live_public_memory(c: &Connection, chunk_id: i64) -> Result<(i64, String)> {
    c.query_row(
        &format!(
            "SELECT m.source_id, {MEMORY_SCOPE}
             FROM chunks c
             JOIN memories m ON m.source_id=c.source_id
             JOIN sources s ON s.id=m.source_id
             WHERE c.id=?1 AND s.status='indexed' AND {PUBLIC_MEMORY}"
        ),
        [chunk_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .with_context(|| format!("memory {chunk_id} is not a live public memory"))
}

fn resolve_evidence_source(
    c: &Connection,
    memory_id: i64,
    signal: FeedbackSignal,
    evidence_memory_id: Option<i64>,
) -> Result<Option<i64>> {
    let Some(peer_chunk) = evidence_memory_id else {
        return Ok(None);
    };
    if signal == FeedbackSignal::Duplicate {
        ensure!(
            peer_chunk != memory_id,
            "duplicate feedback cannot reference memory {memory_id} as its own partner"
        );
    }
    let (peer_source, _) = lookup_live_public_memory(c, peer_chunk)
        .with_context(|| format!("evidence memory {peer_chunk} is not a live public memory"))?;
    Ok(Some(peer_source))
}

/// Pure deterministic classifier turning aggregated feedback counts and merge-partner availability
/// into a consolidation recommendation and stable reason code.
#[must_use]
pub fn classify_feedback(
    counts: FeedbackCounts,
    has_mergeable_partner: bool,
) -> (ConsolidationAction, &'static str) {
    let total = counts.total();
    if total == 0 {
        return (ConsolidationAction::Keep, "no_feedback");
    }

    let duplicate = counts.duplicate;
    if duplicate >= MIN_ACTIONABLE_FEEDBACK && duplicate.saturating_mul(3) > total.saturating_mul(2)
    {
        if has_mergeable_partner {
            return (ConsolidationAction::ReviewMerge, "duplicate_supermajority");
        }
        return (ConsolidationAction::Keep, "missing_merge_partner");
    }

    let neg_retire = counts.negative_retire();
    if neg_retire >= MIN_ACTIONABLE_FEEDBACK
        && neg_retire.saturating_mul(3) > total.saturating_mul(2)
    {
        let reason = if counts.stale == 0 {
            "repeated_not_useful"
        } else if counts.not_useful == 0 {
            "repeated_stale"
        } else {
            "repeated_negative"
        };
        return (ConsolidationAction::ReviewRetire, reason);
    }

    if counts.useful > 0 && counts.negative_total() > 0 {
        return (ConsolidationAction::Keep, "conflicting_signals_keep");
    }
    if counts.useful > 0 {
        return (ConsolidationAction::Keep, "useful_signal");
    }
    (ConsolidationAction::Keep, "insufficient_evidence")
}

/// Record one auditable local usefulness feedback event without mutating any memory.
///
/// Anti-amplification behavior:
/// - Self-generated origins (`suggestion_self` or `suggestion_self:*`) return
///   [`FeedbackRecordOutcome::IgnoredSelfGenerated`] without creating tables or inserting rows.
/// - Duplicate `(memory_id, recall_event_id)` pairs return
///   [`FeedbackRecordOutcome::Duplicate`] without adding a second vote.
pub fn record_usefulness_feedback(
    c: &mut Connection,
    input: &FeedbackInput<'_>,
) -> Result<FeedbackRecordOutcome> {
    let origin = validate_origin(input.origin)?;
    if is_self_generated_origin(&origin) {
        return Ok(FeedbackRecordOutcome::IgnoredSelfGenerated);
    }
    let recall_event_id = validate_event_id(input.recall_event_id)?;
    let scope = normalize_scope(input.project_scope);
    ensure!(!scope.is_empty(), "project_scope must not be empty");
    let reviewer = validate_optional_reviewer(input.reviewer)?;
    let reason_code = validate_optional_token(input.reason_code, "reason_code")?;
    let evidence_sha256 = validate_optional_sha256(input.evidence_sha256)?;

    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (source_id, actual_scope) = lookup_live_public_memory(&tx, input.memory_id)?;
    ensure!(
        scope == actual_scope,
        "feedback scope `{scope}` does not match memory {} scope `{actual_scope}`",
        input.memory_id
    );
    let evidence_source_id =
        resolve_evidence_source(&tx, input.memory_id, input.signal, input.evidence_memory_id)?;

    ensure_feedback_tables(&tx)?;

    // `UNIQUE(memory_id, recall_event_id)` deduplicates; the existing row is read only when it did.
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO memory_usefulness_feedback
         (memory_id, source_id, recall_event_id, project_scope, signal, origin, reviewer, reason_code, evidence_source_id, evidence_sha256, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            input.memory_id,
            source_id,
            recall_event_id,
            scope,
            input.signal.as_str(),
            origin,
            reviewer,
            reason_code,
            evidence_source_id,
            evidence_sha256,
            now_secs()
        ],
    )?;
    if inserted == 0 {
        let existing_id = tx.query_row(
            "SELECT id FROM memory_usefulness_feedback WHERE memory_id=?1 AND recall_event_id=?2",
            params![input.memory_id, recall_event_id],
            |r| r.get(0),
        )?;
        return Ok(FeedbackRecordOutcome::Duplicate { existing_id });
    }
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(FeedbackRecordOutcome::Recorded { id })
}

struct FeedbackRow {
    memory_id: i64,
    id: i64,
    source_id: i64,
    signal: FeedbackSignal,
    origin: String,
    evidence_source_id: Option<i64>,
}

/// Feedback rows matching `filter`, self-generated ones left out, ordered by memory then id.
fn load_feedback_rows(
    c: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<FeedbackRow>> {
    let mut stmt = c.prepare_cached(&format!(
        "SELECT memory_id, id, source_id, signal, origin, evidence_source_id
         FROM memory_usefulness_feedback
         WHERE {filter}
         ORDER BY memory_id ASC, id ASC"
    ))?;
    let mut out = Vec::new();
    let mut rows = stmt.query(params)?;
    while let Some(r) = rows.next()? {
        let signal = FeedbackSignal::parse(&r.get::<_, String>(3)?)?;
        let origin: String = r.get(4)?;
        if !is_self_generated_origin(&origin) {
            out.push(FeedbackRow {
                memory_id: r.get(0)?,
                id: r.get(1)?,
                source_id: r.get(2)?,
                signal,
                origin,
                evidence_source_id: r.get(5)?,
            });
        }
    }
    Ok(out)
}

/// The chunk of every source that duplicate feedback in `rows` names as a partner.
fn load_partner_chunks(c: &Connection, rows: &[FeedbackRow]) -> Result<HashMap<i64, i64>> {
    let mut sources: Vec<i64> = rows
        .iter()
        .filter(|row| row.signal == FeedbackSignal::Duplicate)
        .filter_map(|row| row.evidence_source_id)
        .collect();
    sources.sort_unstable();
    sources.dedup();
    let mut out = HashMap::with_capacity(sources.len());
    hydrate_chunked(
        c,
        &[],
        &sources,
        |ph| {
            format!(
                "SELECT source_id, min(id) FROM chunks WHERE source_id IN ({ph}) GROUP BY source_id"
            )
        },
        |r| {
            out.insert(r.get(0)?, r.get(1)?);
            Ok(())
        },
    )?;
    Ok(out)
}

/// The mergeable partner with the most duplicate feedback, as `(chunk_id, source_id)`.
fn pick_merge_partner(
    facts: &MergeFacts,
    partner_chunks: &HashMap<i64, i64>,
    memory_id: i64,
    rows: &[FeedbackRow],
) -> Option<(i64, i64)> {
    let mut tally: BTreeMap<i64, usize> = BTreeMap::new();
    for row in rows {
        if row.signal == FeedbackSignal::Duplicate
            && let Some(peer_src) = row.evidence_source_id
        {
            *tally.entry(peer_src).or_insert(0) += 1;
        }
    }
    tally
        .into_iter()
        .filter_map(|(peer_src, count)| {
            let peer_chunk = *partner_chunks.get(&peer_src)?;
            (peer_chunk != memory_id && facts.plan(&[memory_id, peer_chunk]).is_ok())
                .then_some((count, peer_chunk, peer_src))
        })
        // Most events first, then the lowest chunk id.
        .min_by_key(|&(count, chunk, _)| (std::cmp::Reverse(count), chunk))
        .map(|(_, chunk, source)| (chunk, source))
}

fn summarize_rows(
    memory_id: i64,
    source_id: i64,
    scope: &str,
    rows: &[FeedbackRow],
    partner_memory_id: Option<i64>,
) -> FeedbackSummary {
    let mut counts = FeedbackCounts::default();
    let mut latest_feedback_id = 0;
    for row in rows {
        counts.push(row.signal);
        latest_feedback_id = latest_feedback_id.max(row.id);
    }
    let (recommended_action, reason_code) = classify_feedback(counts, partner_memory_id.is_some());
    FeedbackSummary {
        memory_id,
        source_id,
        project_scope: scope.to_string(),
        counts,
        partner_memory_id,
        latest_feedback_id,
        recommended_action,
        reason_code,
    }
}

/// Read-only feedback summary for one memory. Never creates lazy tables.
pub fn feedback_summary(
    c: &Connection,
    memory_id: i64,
    project_scope: &str,
) -> Result<Option<FeedbackSummary>> {
    if !has_table(c, USEFULNESS_FEEDBACK_TABLE)? {
        return Ok(None);
    }
    let scope = normalize_scope(project_scope);
    let rows = load_feedback_rows(
        c,
        "memory_id=?1 AND project_scope=?2",
        params![memory_id, scope],
    )?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let partner_chunks = load_partner_chunks(c, &rows)?;
    let mut ids: Vec<i64> = partner_chunks.values().copied().collect();
    ids.push(memory_id);
    let facts = MergeFacts::load(c, &ids)?;
    let partner = pick_merge_partner(&facts, &partner_chunks, memory_id, &rows);
    Ok(Some(summarize_rows(
        memory_id,
        first.source_id,
        &scope,
        &rows,
        partner.map(|(chunk, _)| chunk),
    )))
}

fn read_suggestion_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ConsolidationSuggestion> {
    let action_raw: String = r.get(4)?;
    let status_raw: String = r.get(5)?;
    let action = ConsolidationAction::parse(&action_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            err.into_boxed_dyn_error(),
        )
    })?;
    let status = SuggestionStatus::parse(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            err.into_boxed_dyn_error(),
        )
    })?;
    Ok(ConsolidationSuggestion {
        id: r.get(0)?,
        memory_id: r.get(1)?,
        source_id: r.get(2)?,
        project_scope: r.get(3)?,
        action,
        status,
        partner_memory_id: r.get(6)?,
        counts: FeedbackCounts {
            useful: usize::try_from(r.get::<_, i64>(8)?.max(0)).unwrap_or(0),
            not_useful: usize::try_from(r.get::<_, i64>(9)?.max(0)).unwrap_or(0),
            stale: usize::try_from(r.get::<_, i64>(10)?.max(0)).unwrap_or(0),
            duplicate: usize::try_from(r.get::<_, i64>(11)?.max(0)).unwrap_or(0),
        },
        evidence_watermark: r.get(12)?,
        reason_code: r.get(13)?,
        created_at: r.get(14)?,
        decided_at: r.get(15)?,
        decided_by: r.get(16)?,
        decision_code: r.get(17)?,
        applied_action: r.get(18)?,
        applied_memory_id: r.get(19)?,
        prior_status: r.get(20)?,
    })
}

const SUGGESTION_SELECT: &str = "SELECT
    id, memory_id, source_id, project_scope, action, status, partner_memory_id,
    evidence_count, useful_count, not_useful_count, stale_count, duplicate_count,
    evidence_watermark, reason_code, created_at, decided_at, decided_by,
    decision_code, applied_action, applied_memory_id, prior_status
    FROM memory_consolidation_suggestions";

fn load_suggestion_by_id(c: &Connection, id: i64) -> Result<ConsolidationSuggestion> {
    c.query_row(
        &format!("{SUGGESTION_SELECT} WHERE id=?1"),
        [id],
        read_suggestion_row,
    )
    .optional()?
    .with_context(|| format!("consolidation suggestion {id} not found"))
}

/// List persisted consolidation suggestions for a project scope. Never creates lazy tables.
pub fn list_suggestions(
    c: &Connection,
    project_scope: &str,
    status_filter: Option<SuggestionStatus>,
) -> Result<Vec<ConsolidationSuggestion>> {
    if !has_table(c, CONSOLIDATION_SUGGESTIONS_TABLE)? {
        return Ok(vec![]);
    }
    let scope = normalize_scope(project_scope);
    let mut out = Vec::new();
    match status_filter {
        Some(status) => {
            let mut stmt = c.prepare_cached(&format!(
                "{SUGGESTION_SELECT} WHERE project_scope=?1 AND status=?2 ORDER BY id ASC"
            ))?;
            for row in stmt.query_map(params![scope, status.as_str()], read_suggestion_row)? {
                out.push(row?);
            }
        }
        None => {
            let mut stmt = c.prepare_cached(&format!(
                "{SUGGESTION_SELECT} WHERE project_scope=?1 ORDER BY id ASC"
            ))?;
            for row in stmt.query_map([scope], read_suggestion_row)? {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

fn count_new_supporting_events(
    rows: &[FeedbackRow],
    action: ConsolidationAction,
    after_watermark: i64,
    partner_source_id: Option<i64>,
) -> usize {
    rows.iter()
        .filter(|row| row.id > after_watermark && !is_self_generated_origin(&row.origin))
        .filter(|row| match action {
            ConsolidationAction::ReviewRetire => {
                matches!(
                    row.signal,
                    FeedbackSignal::NotUseful | FeedbackSignal::Stale
                )
            }
            ConsolidationAction::ReviewMerge => {
                row.signal == FeedbackSignal::Duplicate
                    && partner_source_id.is_some_and(|peer| row.evidence_source_id == Some(peer))
            }
            ConsolidationAction::Keep => false,
        })
        .count()
}

/// Deterministically evaluate local feedback for `project_scope` and persist actionable
/// `ReviewMerge` / `ReviewRetire` suggestions without mutating any memory content or status.
///
/// Anti-amplification / loop guard:
/// - Never mutates `sources`, `memories`, or `chunks`.
/// - Returns empty report without creating tables when no feedback exists yet.
/// - Supersedes stale `pending` suggestions if new evidence shifts the recommendation.
/// - Suppresses re-proposing any action previously `rejected` (or `confirmed` then restored)
///   until at least [`MIN_NEW_EVIDENCE_AFTER_DECISION`] genuinely new independent supporting
///   events arrive beyond the prior decision's watermark.
pub fn propose_consolidation_suggestions(
    c: &mut Connection,
    project_scope: &str,
) -> Result<ProposalReport> {
    if !has_table(c, USEFULNESS_FEEDBACK_TABLE)? {
        return Ok(ProposalReport::default());
    }
    let scope = normalize_scope(project_scope);
    ensure!(!scope.is_empty(), "project_scope must not be empty");

    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_feedback_tables(&tx)?;

    // Everything is read up front, in a fixed number of queries however many memories have feedback (#978).
    let all_rows = load_feedback_rows(&tx, "project_scope=?1", [&scope])?;
    let partner_chunks = load_partner_chunks(&tx, &all_rows)?;
    let mut ids: Vec<i64> = all_rows.iter().map(|r| r.memory_id).collect();
    ids.dedup();
    ids.extend(partner_chunks.values());
    let facts = MergeFacts::load(&tx, &ids)?;
    let mut prior = load_prior_suggestions(&tx, &scope)?;

    let now = now_secs();
    let mut report = ProposalReport::default();

    for rows in all_rows.chunk_by(|a, b| a.memory_id == b.memory_id) {
        let memory_id = rows[0].memory_id;
        // Only evaluate currently live, public memories.
        let Some(live) = facts.memories.get(&memory_id) else {
            continue;
        };
        if live.scope != scope {
            continue;
        }
        let source_id = live.source;
        let partner = pick_merge_partner(&facts, &partner_chunks, memory_id, rows);
        let summary = summarize_rows(
            memory_id,
            source_id,
            &scope,
            rows,
            partner.map(|(chunk, _)| chunk),
        );
        let earlier = prior.remove(&memory_id).unwrap_or_default();
        let pending = earlier
            .iter()
            .filter(|p| p.status == SuggestionStatus::Pending);

        if summary.recommended_action == ConsolidationAction::Keep {
            for p in pending {
                supersede_pending(&tx, p.id, now, "evidence_shifted_to_keep")?;
                report.superseded_pending_ids.push(p.id);
            }
            report.kept.push(KeepAssessment {
                memory_id,
                source_id,
                project_scope: summary.project_scope,
                counts: summary.counts,
                reason_code: summary.reason_code,
            });
            continue;
        }

        // If an identical pending suggestion already exists, keep it idempotently.
        let mut already_pending = false;
        for p in pending {
            if p.action == summary.recommended_action
                && p.partner_memory_id == summary.partner_memory_id
            {
                already_pending = true;
            } else {
                supersede_pending(&tx, p.id, now, "evidence_shifted")?;
                report.superseded_pending_ids.push(p.id);
            }
        }
        if already_pending {
            continue;
        }

        // Check suppression from the most recent decision (rejected or confirmed) for this action.
        let last_decision = earlier.iter().rev().find(|p| {
            p.action == summary.recommended_action && p.status != SuggestionStatus::Pending
        });
        if let Some(decision) = last_decision {
            let new_support = count_new_supporting_events(
                rows,
                summary.recommended_action,
                decision.evidence_watermark,
                partner.map(|(_, source)| source),
            );
            if new_support < MIN_NEW_EVIDENCE_AFTER_DECISION {
                report.suppressed.push(SuppressedProposal {
                    memory_id,
                    source_id,
                    project_scope: summary.project_scope,
                    action: summary.recommended_action,
                    last_decision_status: decision.status,
                    last_watermark: decision.evidence_watermark,
                    new_supporting_events: new_support,
                    required_new_events: MIN_NEW_EVIDENCE_AFTER_DECISION,
                });
                continue;
            }
        }

        tx.prepare_cached(
            "INSERT INTO memory_consolidation_suggestions
             (memory_id, source_id, project_scope, action, status, partner_memory_id,
              evidence_count, useful_count, not_useful_count, stale_count, duplicate_count,
              evidence_watermark, reason_code, created_at)
             VALUES(?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?
        .execute(params![
            memory_id,
            source_id,
            &scope,
            summary.recommended_action.as_str(),
            summary.partner_memory_id,
            summary.counts.total() as i64,
            summary.counts.useful as i64,
            summary.counts.not_useful as i64,
            summary.counts.stale as i64,
            summary.counts.duplicate as i64,
            summary.latest_feedback_id,
            summary.reason_code,
            now,
        ])?;
        report.proposed.push(ConsolidationSuggestion {
            id: tx.last_insert_rowid(),
            memory_id,
            source_id,
            project_scope: summary.project_scope,
            action: summary.recommended_action,
            status: SuggestionStatus::Pending,
            partner_memory_id: summary.partner_memory_id,
            counts: summary.counts,
            evidence_watermark: summary.latest_feedback_id,
            reason_code: summary.reason_code.to_string(),
            created_at: now,
            decided_at: None,
            decided_by: None,
            decision_code: None,
            applied_action: None,
            applied_memory_id: None,
            prior_status: None,
        });
    }

    tx.commit()?;
    Ok(report)
}

/// The parts of an earlier suggestion that decide whether to propose again.
struct PriorSuggestion {
    id: i64,
    action: ConsolidationAction,
    status: SuggestionStatus,
    partner_memory_id: Option<i64>,
    evidence_watermark: i64,
}

/// The pending and decided suggestions of `scope`, by memory, oldest first.
fn load_prior_suggestions(
    c: &Connection,
    scope: &str,
) -> Result<HashMap<i64, Vec<PriorSuggestion>>> {
    let mut stmt = c.prepare_cached(
        "SELECT memory_id, id, action, status, partner_memory_id, evidence_watermark
         FROM memory_consolidation_suggestions
         WHERE project_scope=?1 AND status!='superseded'
         ORDER BY id ASC",
    )?;
    let mut out: HashMap<i64, Vec<PriorSuggestion>> = HashMap::new();
    let mut rows = stmt.query([scope])?;
    while let Some(r) = rows.next()? {
        out.entry(r.get(0)?).or_default().push(PriorSuggestion {
            id: r.get(1)?,
            action: ConsolidationAction::parse(&r.get::<_, String>(2)?)?,
            status: SuggestionStatus::parse(&r.get::<_, String>(3)?)?,
            partner_memory_id: r.get(4)?,
            evidence_watermark: r.get(5)?,
        });
    }
    Ok(out)
}

fn supersede_pending(c: &Connection, id: i64, now: i64, code: &str) -> Result<()> {
    c.prepare_cached(
        "UPDATE memory_consolidation_suggestions
         SET status='superseded', decided_at=?2, decision_code=?3
         WHERE id=?1",
    )?
    .execute(params![id, now, code])?;
    Ok(())
}

/// Explicitly confirm a `pending` consolidation suggestion.
///
/// - `Keep`: records the confirmation without touching the memory.
/// - `ReviewRetire`: retires the memory as `deleted` (reversible via `restore(c, memory_id)`).
/// - `ReviewMerge`: requires caller-supplied `merged_text` (no text is ever invented) and executes
///   `merge_in_tx` atomically (reversible via `restore`).
pub fn confirm_suggestion(
    c: &mut Connection,
    request: &ConfirmRequest<'_>,
) -> Result<SuggestionDecision> {
    let reviewer = validate_reviewer(request.reviewer)?;
    let decision_code = validate_optional_token(request.decision_code, "decision_code")?;
    ensure!(
        has_table(c, CONSOLIDATION_SUGGESTIONS_TABLE)?,
        "consolidation suggestion {} not found",
        request.suggestion_id
    );

    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let suggestion = load_suggestion_by_id(&tx, request.suggestion_id)?;
    ensure!(
        suggestion.status == SuggestionStatus::Pending,
        "consolidation suggestion {} is not pending (status: {})",
        suggestion.id,
        suggestion.status.as_str()
    );
    let (live_source_id, actual_scope) = lookup_live_public_memory(&tx, suggestion.memory_id)?;
    ensure!(
        live_source_id == suggestion.source_id && actual_scope == suggestion.project_scope,
        "target memory {} changed since suggestion {} was created",
        suggestion.memory_id,
        suggestion.id
    );

    let now = now_secs();
    let (applied_action, applied_memory_id, prior_status) = match suggestion.action {
        ConsolidationAction::Keep => ("keep", None, Some("indexed")),
        ConsolidationAction::ReviewRetire => {
            crate::metadata::ensure_candidate_generation(&tx)?;
            retire(&tx, suggestion.source_id, "deleted")?;
            ("retired", Some(suggestion.memory_id), Some("indexed"))
        }
        ConsolidationAction::ReviewMerge => {
            let partner_id = suggestion.partner_memory_id.with_context(|| {
                format!(
                    "merge suggestion {} is missing partner_memory_id",
                    suggestion.id
                )
            })?;
            let merged_text = request.merged_text.with_context(|| {
                format!(
                    "confirming merge suggestion {} requires explicit merged_text",
                    suggestion.id
                )
            })?;
            let merge_report = merge_in_tx(&tx, &[suggestion.memory_id, partner_id], merged_text)?;
            let merged_chunk = merge_report["merged"].as_i64().with_context(|| {
                format!(
                    "merge for suggestion {} did not return a merged chunk id",
                    suggestion.id
                )
            })?;
            ("merged", Some(merged_chunk), Some("indexed"))
        }
    };

    tx.execute(
        "UPDATE memory_consolidation_suggestions
         SET status='confirmed', decided_at=?2, decided_by=?3, decision_code=?4,
             applied_action=?5, applied_memory_id=?6, prior_status=?7
         WHERE id=?1 AND status='pending'",
        params![
            suggestion.id,
            now,
            reviewer,
            decision_code,
            applied_action,
            applied_memory_id,
            prior_status
        ],
    )?;
    let needs_sync = matches!(
        suggestion.action,
        ConsolidationAction::ReviewRetire | ConsolidationAction::ReviewMerge
    );
    tx.commit()?;
    if needs_sync {
        let _ = lexical::sync(c);
    }

    Ok(SuggestionDecision {
        suggestion_id: suggestion.id,
        memory_id: suggestion.memory_id,
        project_scope: suggestion.project_scope,
        action: suggestion.action,
        status: SuggestionStatus::Confirmed,
        applied_action: applied_action.to_string(),
        applied_memory_id,
        decided_by: reviewer,
        decided_at: now,
        decision_code,
    })
}

/// Explicitly reject a `pending` consolidation suggestion without mutating any memory.
///
/// The suggestion's `evidence_watermark` remains recorded so the same action is suppressed until
/// at least [`MIN_NEW_EVIDENCE_AFTER_DECISION`] genuinely new independent supporting events arrive.
pub fn reject_suggestion(
    c: &mut Connection,
    suggestion_id: i64,
    reviewer: &str,
    decision_code: Option<&str>,
) -> Result<SuggestionDecision> {
    let reviewer = validate_reviewer(reviewer)?;
    let decision_code = validate_optional_token(decision_code, "decision_code")?;
    ensure!(
        has_table(c, CONSOLIDATION_SUGGESTIONS_TABLE)?,
        "consolidation suggestion {suggestion_id} not found"
    );

    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let suggestion = load_suggestion_by_id(&tx, suggestion_id)?;
    ensure!(
        suggestion.status == SuggestionStatus::Pending,
        "consolidation suggestion {} is not pending (status: {})",
        suggestion.id,
        suggestion.status.as_str()
    );
    let now = now_secs();
    tx.execute(
        "UPDATE memory_consolidation_suggestions
         SET status='rejected', decided_at=?2, decided_by=?3, decision_code=?4,
             applied_action='none', applied_memory_id=NULL
         WHERE id=?1 AND status='pending'",
        params![suggestion.id, now, reviewer, decision_code],
    )?;
    tx.commit()?;

    Ok(SuggestionDecision {
        suggestion_id: suggestion.id,
        memory_id: suggestion.memory_id,
        project_scope: suggestion.project_scope,
        action: suggestion.action,
        status: SuggestionStatus::Rejected,
        applied_action: "none".to_string(),
        applied_memory_id: None,
        decided_by: reviewer,
        decided_at: now,
        decision_code,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod guard_tests {
    use super::*;
    use crate::write::remember;

    #[test]
    fn propose_consolidation_suggestions_allocation_ceiling() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let saved = remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-01", "text": "Outdated deployment step to retire."},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-02", "text": "Duplicate WAL note copy A."},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "Duplicate WAL note copy B."},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-04", "text": "Confirmed useful architecture invariant."},
            ]),
            &[],
            "cli",
        )?;
        let ids: Vec<i64> = saved["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();

        // Two NotUseful signals on ids[0] -> ReviewRetire.
        for ev in ["ev-ret-1", "ev-ret-2"] {
            record_usefulness_feedback(
                &mut c,
                &FeedbackInput {
                    memory_id: ids[0],
                    recall_event_id: ev,
                    project_scope: "proj",
                    signal: FeedbackSignal::NotUseful,
                    origin: "cli",
                    reviewer: Some("tester"),
                    reason_code: Some("stale_info"),
                    evidence_memory_id: None,
                    evidence_sha256: None,
                },
            )?;
        }
        // Two Duplicate signals on ids[1] pointing to ids[2] -> ReviewMerge.
        for ev in ["ev-dup-1", "ev-dup-2"] {
            record_usefulness_feedback(
                &mut c,
                &FeedbackInput {
                    memory_id: ids[1],
                    recall_event_id: ev,
                    project_scope: "proj",
                    signal: FeedbackSignal::Duplicate,
                    origin: "cli",
                    reviewer: Some("tester"),
                    reason_code: Some("exact_dup"),
                    evidence_memory_id: Some(ids[2]),
                    evidence_sha256: None,
                },
            )?;
        }
        // Two Useful signals on ids[3] -> Keep.
        for ev in ["ev-keep-1", "ev-keep-2"] {
            record_usefulness_feedback(
                &mut c,
                &FeedbackInput {
                    memory_id: ids[3],
                    recall_event_id: ev,
                    project_scope: "proj",
                    signal: FeedbackSignal::Useful,
                    origin: "cli",
                    reviewer: Some("tester"),
                    reason_code: Some("helpful"),
                    evidence_memory_id: None,
                    evidence_sha256: None,
                },
            )?;
        }

        let (report, allocs) = crate::test_alloc::count_allocs(|| {
            propose_consolidation_suggestions(&mut c, "proj").unwrap()
        });
        assert_eq!(report.proposed.len(), 2);
        assert_eq!(report.kept.len(), 1);
        assert!(report.suppressed.is_empty());
        // Calibrated on 043edd09: propose_consolidation_suggestions = 78 allocs.
        assert!(
            allocs <= 110,
            "propose_consolidation_suggestions allocs={allocs} exceeded ceiling 110"
        );
        Ok(())
    }
}
