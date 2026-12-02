//! Memory health check (#312): retire handoffs and session notes past their lifetime, without a new memory being saved.
//!
//! Lifetimes come from `memory.handoff_ttl_hours` and `memory.session_ttl_days` (`footnote_core::config::MemoryTtl`), the one
//! definition shared with `memory-clean`. Retired means the source status changes and the text leaves recall; the row stays as
//! history and `restore` brings it back. Global and personal memories are never retired here, and only `session` memories are
//! looked at.
//!
//! Time rule for handoffs: a handoff's age starts at the earlier of the moment it was saved (`memory_saved_at`, unix seconds,
//! written by `remember`) and the end of its `observed_at` day (UTC). `observed_at` itself is a date (YYYY-MM-DD), so a
//! handoff saved before this table existed counts as saved at the end of that day: it is never retired earlier than its
//! lifetime, at most one day later. A handoff is expired when its age is strictly more than the lifetime (48 h kept, 48 h and
//! a second retired). Session notes keep the day rule: expired when `observed_at` is older than the lifetime in days.
use super::{
    Connection, MEMORY_SCOPE, PUBLIC_MEMORY, Result, Value, has_table, has_tags, json,
    normalize_scope, recall, retire,
};
pub use footnote_core::config::MemoryTtl;

/// Created on first write, like `memory_tags`: older databases need no migration and fall back to the date rule.
pub(crate) const SAVED_AT: &str = "CREATE TABLE IF NOT EXISTS memory_saved_at(source_id INTEGER PRIMARY KEY REFERENCES sources(id),saved_at INTEGER NOT NULL)";

const DAY: i64 = 86_400;

/// Seconds since the epoch, now.
#[must_use]
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn end_of_day(observed_at: &str) -> Option<i64> {
    recall::parse_days(observed_at).map(|d| d * DAY + DAY - 1)
}

/// Whether a handoff is past `ttl_hours` at `now`; see the module's time rule. An unreadable date is never expired.
#[must_use]
pub fn handoff_expired(observed_at: &str, saved_at: Option<i64>, ttl_hours: u64, now: i64) -> bool {
    let Some(eod) = end_of_day(observed_at) else {
        return false;
    };
    let start = saved_at.map_or(eod, |s| s.min(eod));
    let ttl = i64::try_from(ttl_hours)
        .unwrap_or(i64::MAX / 3600)
        .saturating_mul(3600);
    now.saturating_sub(start) > ttl
}

/// Whether a session note is past `ttl_days` at `now` (a day count: its date is older than the cutoff date).
#[must_use]
pub fn session_expired(observed_at: &str, ttl_days: u64, now: i64) -> bool {
    let Some(day) = recall::parse_days(observed_at) else {
        return false;
    };
    let ttl = i64::try_from(ttl_days).unwrap_or(i64::MAX / 2);
    day < now.div_euclid(DAY).saturating_sub(ttl)
}

#[derive(Debug, Clone)]
pub(crate) struct Expired {
    pub source_id: i64,
    pub chunk_id: i64,
    pub handoff: bool,
    pub scope: String,
    pub observed_at: String,
}

/// Live, public, non-global `session` memories past their lifetime at `now`; `scope` narrows to one scope.
pub(crate) fn expired_sessions(
    c: &Connection,
    scope: Option<&str>,
    ttl: &MemoryTtl,
    now: i64,
) -> Result<Vec<Expired>> {
    let handoff = if has_tags(c)? {
        "EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=s.id AND t.tag='handoff')"
    } else {
        "0"
    };
    let saved = if has_table(c, "memory_saved_at")? {
        "(SELECT q.saved_at FROM memory_saved_at q WHERE q.source_id=s.id)"
    } else {
        "NULL"
    };
    let scope_norm = scope.map(normalize_scope);
    let mut stmt = c.prepare(&format!(
        "SELECT s.id, ch.id, {MEMORY_SCOPE}, m.observed_at, {saved}, {handoff}
         FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks ch ON ch.source_id=s.id
         WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE}<>'global' AND m.kind='session'
           AND (?1 IS NULL OR {MEMORY_SCOPE}=?1)
         ORDER BY ch.id"
    ))?;
    let rows = stmt
        .query_map([scope_norm.as_deref()], |r| {
            Ok((
                Expired {
                    source_id: r.get(0)?,
                    chunk_id: r.get(1)?,
                    scope: r.get(2)?,
                    observed_at: r.get(3)?,
                    handoff: r.get(5)?,
                },
                r.get::<_, Option<i64>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(e, saved_at)| {
            session_expired(&e.observed_at, ttl.session_days, now)
                || (e.handoff && handoff_expired(&e.observed_at, *saved_at, ttl.handoff_hours, now))
        })
        .map(|(e, _)| e)
        .collect())
}

/// Status a retired source gets: the same two the save path has always used.
pub(crate) fn retire_status(e: &Expired) -> &'static str {
    if e.handoff { "recalled" } else { "deleted" }
}

/// Retire (or, with `dry_run`, only list) the handoffs and session notes past their lifetime at `now`.
///
/// Returns `{dry_run, handoff_ttl_hours, session_ttl_days, handoffs, sessions, retired | would_retire: [...]}`.
pub fn memory_health(
    c: &mut Connection,
    ttl: &MemoryTtl,
    now: i64,
    dry_run: bool,
) -> Result<Value> {
    let found = if dry_run {
        expired_sessions(c, None, ttl, now)?
    } else {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let found = expired_sessions(&tx, None, ttl, now)?;
        for e in &found {
            retire(&tx, e.source_id, retire_status(e))?;
        }
        tx.commit()?;
        found
    };
    let handoffs = found.iter().filter(|e| e.handoff).count();
    let list: Vec<Value> = found
        .iter()
        .map(|e| {
            json!({
                "id": e.chunk_id,
                "kind": if e.handoff { "handoff" } else { "session" },
                "scope": e.scope,
                "observed_at": e.observed_at,
            })
        })
        .collect();
    let mut report = json!({
        "dry_run": dry_run,
        "handoff_ttl_hours": ttl.handoff_hours,
        "session_ttl_days": ttl.session_days,
        "handoffs": handoffs,
        "sessions": found.len() - handoffs,
    });
    report[if dry_run { "would_retire" } else { "retired" }] = Value::Array(list);
    Ok(report)
}
