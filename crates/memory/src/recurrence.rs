// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Durable recurrence tracking and guardrail state for `kind = 'fix'` memories (#326).

use anyhow::Result;
use footnote_search::store::{MEMORY_SCOPE, PUBLIC_MEMORY};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::collections::HashMap;

use crate::dates::now_secs;
use crate::metadata::{has_table, hydrate_chunked};
use crate::normalize_scope;

const RECURRENCES: &str = "
CREATE TABLE IF NOT EXISTS memory_recurrences(
    source_id INTEGER NOT NULL REFERENCES sources(id),
    session_id TEXT NOT NULL,
    signal TEXT NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY(source_id, session_id)
) WITHOUT ROWID;
DROP INDEX IF EXISTS memory_recurrences_by_source;
CREATE TABLE IF NOT EXISTS memory_guarded_at(
    source_id INTEGER PRIMARY KEY REFERENCES sources(id),
    sessions_at_guard INTEGER NOT NULL,
    guarded_at INTEGER NOT NULL
);";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardrailState {
    None,
    Suggest { sessions: usize },
    Broken { sessions: usize },
}

#[cfg(test)]
fn live_fix_source(c: &Connection, chunk_id: i64) -> Result<Option<i64>> {
    let row: Option<(i64, String, String)> = c
        .prepare_cached(
            "SELECT s.id, m.kind, s.status
             FROM chunks c
             JOIN memories m ON m.source_id=c.source_id
             JOIN sources s ON s.id=c.source_id
             WHERE c.id=?1",
        )?
        .query_row([chunk_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    Ok(match row {
        Some((source_id, kind, status)) if status == "indexed" && kind == "fix" => Some(source_id),
        _ => None,
    })
}

/// Record a recurrence of a live `kind = 'fix'` memory in `session_id` for `signal`.
/// Returns the distinct session count for that memory, or `0` if not a live fix or `session_id` is empty.
#[cfg(test)]
pub fn record_recurrence(
    c: &mut Connection,
    chunk_id: i64,
    session_id: &str,
    signal: &str,
) -> Result<usize> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Ok(0);
    }
    // A caller's open transaction already makes the steps one unit, and SQLite refuses to nest another.
    if !c.is_autocommit() {
        return record_recurrence_in(c, chunk_id, session_id, signal);
    }
    // Immediate: the lookup comes first, so a deferred transaction could fail to upgrade to a writer.
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let count = record_recurrence_in(&tx, chunk_id, session_id, signal)?;
    tx.commit()?;
    Ok(count)
}

#[cfg(test)]
fn record_recurrence_in(
    c: &Connection,
    chunk_id: i64,
    session_id: &str,
    signal: &str,
) -> Result<usize> {
    let Some(source_id) = live_fix_source(c, chunk_id)? else {
        return Ok(0);
    };
    if !has_table(c, "memory_recurrences")? {
        c.execute_batch(RECURRENCES)?;
    }
    insert_recurrence(c, source_id, session_id, signal, now_secs())?;
    let count: i64 = c
        .prepare_cached("SELECT count(*) FROM memory_recurrences WHERE source_id=?1")?
        .query_row([source_id], |r| r.get(0))?;
    Ok(count.max(0) as usize)
}

fn insert_recurrence(
    c: &Connection,
    source_id: i64,
    session_id: &str,
    signal: &str,
    seen_at: i64,
) -> Result<()> {
    c.prepare_cached(
        "INSERT OR IGNORE INTO memory_recurrences(source_id, session_id, signal, seen_at)
         VALUES(?1, ?2, ?3, ?4)",
    )?
    .execute(params![source_id, session_id, signal, seen_at])?;
    Ok(())
}

/// One recurrence to record: `chunk_id` surfaced in `session_id` for `signal`.
#[derive(Debug, Clone, Copy)]
pub struct RecurrenceHit<'a> {
    pub chunk_id: i64,
    pub session_id: &'a str,
    pub signal: &'a str,
}

fn live_fix_sources(c: &Connection, chunk_ids: &[i64]) -> Result<HashMap<i64, i64>> {
    let mut out = HashMap::new();
    super::hydrate_chunked(
        c,
        &[],
        chunk_ids,
        |ph| {
            format!(
                "SELECT c.id, s.id, m.kind, s.status
                 FROM chunks c
                 CROSS JOIN memories m ON m.source_id=c.source_id
                 CROSS JOIN sources s ON s.id=c.source_id
                 WHERE c.id IN ({ph})"
            )
        },
        |r| {
            let chunk_id: i64 = r.get(0)?;
            let source_id: i64 = r.get(1)?;
            let kind: String = r.get(2)?;
            let status: String = r.get(3)?;
            if status == "indexed" && kind == "fix" {
                out.insert(chunk_id, source_id);
            }
            Ok(())
        },
    )?;
    Ok(out)
}

/// Record many recurrences in one write transaction (one commit instead of one per hit, DDL at most once).
/// Hits with an empty session, or that are not a
/// live fix, are skipped. A hit that fails does not discard the others: the rest are committed and the
/// first error is returned, which is what a caller recording one hit at a time and ignoring errors would leave.
pub fn record_recurrences(c: &mut Connection, hits: &[RecurrenceHit<'_>]) -> Result<()> {
    let mut chunk_ids: Vec<i64> = hits
        .iter()
        .filter(|h| !h.session_id.trim().is_empty())
        .map(|h| h.chunk_id)
        .collect();
    if chunk_ids.is_empty() {
        return Ok(());
    }
    chunk_ids.sort_unstable();
    chunk_ids.dedup();
    // Immediate: the lookups come first, so a deferred transaction could fail to upgrade to a writer.
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let live_sources = live_fix_sources(&tx, &chunk_ids)?;
    if live_sources.is_empty() {
        return Ok(());
    }
    if !has_table(&tx, "memory_recurrences")? {
        tx.execute_batch(RECURRENCES)?;
    }
    let now = now_secs();
    let mut first_err = None;
    for h in hits {
        let session_id = h.session_id.trim();
        if session_id.is_empty() {
            continue;
        }
        let Some(&source_id) = live_sources.get(&h.chunk_id) else {
            continue;
        };
        if let Err(e) = insert_recurrence(&tx, source_id, session_id, h.signal, now) {
            first_err.get_or_insert(e);
        }
    }
    tx.commit()?;
    first_err.map_or(Ok(()), Err)
}

pub(crate) fn sync_guarded_marker(
    tx: &Transaction<'_>,
    source_id: i64,
    guarded_present: bool,
) -> Result<()> {
    let tables = GuardTables::read(tx)?;
    if guarded_present {
        if !tables.recurrences || !tables.guarded_at {
            tx.execute_batch(RECURRENCES)?;
        }
        let count: i64 = tx
            .prepare_cached("SELECT count(*) FROM memory_recurrences WHERE source_id=?1")?
            .query_row([source_id], |r| r.get(0))?;
        tx.prepare_cached(
            "INSERT INTO memory_guarded_at(source_id, sessions_at_guard, guarded_at)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(source_id) DO UPDATE SET
               sessions_at_guard=excluded.sessions_at_guard,
               guarded_at=excluded.guarded_at",
        )?
        .execute(params![source_id, count, now_secs()])?;
    } else if tables.guarded_at {
        tx.prepare_cached("DELETE FROM memory_guarded_at WHERE source_id=?1")?
            .execute([source_id])?;
    }
    Ok(())
}

/// Read-only guardrail state for a `kind = 'fix'` memory if surfaced in `session_id`.
pub fn guardrail_state_for_session(
    c: &Connection,
    chunk_id: i64,
    session_id: &str,
) -> Result<GuardrailState> {
    let tables = GuardTables::read(c)?;
    guardrail_state(c, tables, chunk_id, session_id.trim())
}

/// Guardrail states for several memories in one session: the same answer as calling
/// [`guardrail_state_for_session`] on each, with the table check and query batched (#692).
pub fn guardrail_states_for_session(
    c: &Connection,
    chunk_ids: &[i64],
    session_id: &str,
) -> Result<HashMap<i64, GuardrailState>> {
    let mut out = HashMap::with_capacity(chunk_ids.len());
    if chunk_ids.is_empty() {
        return Ok(out);
    }
    let tables = GuardTables::read(c)?;
    let session_id = session_id.trim();
    let (sessions, guarded, at_guard) = tables.sql_exprs("?1");
    let sql = |ph: &str| {
        format!(
            "SELECT c.id, m.kind, s.status, {sessions}, {guarded}, {at_guard}
             FROM chunks c
             JOIN memories m ON m.source_id=c.source_id
             JOIN sources s ON s.id=c.source_id
             WHERE c.id IN ({ph})"
        )
    };
    let lead: [&dyn rusqlite::ToSql; 1] = [&session_id];
    let lead_slice: &[&dyn rusqlite::ToSql] = if tables.recurrences { &lead } else { &[] };
    hydrate_chunked(c, lead_slice, chunk_ids, sql, |r| {
        let id: i64 = r.get(0)?;
        let kind: String = r.get(1)?;
        let status: String = r.get(2)?;
        let sessions: i64 = r.get(3)?;
        let guarded: i64 = r.get(4)?;
        let at_guard: i64 = r.get(5)?;
        out.insert(
            id,
            compute_guardrail_state(&kind, &status, sessions, guarded, at_guard, session_id),
        );
        Ok(())
    })?;
    for &id in chunk_ids {
        out.entry(id).or_insert(GuardrailState::None);
    }
    Ok(out)
}

/// Which of the optional tables exist (older databases lack them), read with one query.
#[derive(Clone, Copy)]
struct GuardTables {
    recurrences: bool,
    tags: bool,
    guarded_at: bool,
}

impl GuardTables {
    fn read(c: &Connection) -> Result<Self> {
        let mut t = Self {
            recurrences: false,
            tags: false,
            guarded_at: false,
        };
        let mut s = c.prepare_cached(
            "SELECT name FROM sqlite_master WHERE type='table'
               AND name IN ('memory_recurrences','memory_tags','memory_guarded_at')",
        )?;
        let names = s.query_map([], |r| r.get::<_, String>(0))?;
        for name in names {
            match name?.as_str() {
                "memory_recurrences" => t.recurrences = true,
                "memory_tags" => t.tags = true,
                _ => t.guarded_at = true,
            }
        }
        Ok(t)
    }

    /// `(sessions, guarded, at_guard)` for the source `s.id`; `sessions` packs `(count << 1) | seen`
    /// so one pass over the source's recurrences answers both.
    fn sql_exprs(self, seen_param: &str) -> (String, &'static str, &'static str) {
        let sessions = if self.recurrences {
            format!(
                "(SELECT (count(*) << 1) | COALESCE(max(r.session_id={seen_param}), 0)
                  FROM memory_recurrences r WHERE r.source_id=s.id)"
            )
        } else {
            "0".to_string()
        };
        let guarded = if self.tags {
            "EXISTS(SELECT 1 FROM memory_tags g WHERE g.source_id=s.id AND g.tag='guarded')"
        } else {
            "0"
        };
        let at_guard = if self.guarded_at {
            "COALESCE((SELECT a.sessions_at_guard FROM memory_guarded_at a WHERE a.source_id=s.id), 0)"
        } else {
            "0"
        };
        (sessions, guarded, at_guard)
    }
}

fn compute_guardrail_state(
    kind: &str,
    status: &str,
    sessions: i64,
    guarded: i64,
    at_guard: i64,
    session_id: &str,
) -> GuardrailState {
    if status != "indexed" || kind != "fix" {
        return GuardrailState::None;
    }
    let current_count = (sessions >> 1).max(0) as usize;
    let projected = if session_id.is_empty() {
        current_count
    } else {
        current_count + usize::from(sessions & 1 == 0)
    };
    if guarded == 0 {
        return if projected >= 2 {
            GuardrailState::Suggest {
                sessions: projected,
            }
        } else {
            GuardrailState::None
        };
    }
    if projected > at_guard.max(0) as usize {
        GuardrailState::Broken {
            sessions: projected,
        }
    } else {
        GuardrailState::None
    }
}

/// One cached query per memory: liveness, session count, whether `session_id` is already counted, the
/// `guarded` tag and the count at guard time. `session_id` is already trimmed.
fn guardrail_state(
    c: &Connection,
    t: GuardTables,
    chunk_id: i64,
    session_id: &str,
) -> Result<GuardrailState> {
    let (sessions, guarded, at_guard) = t.sql_exprs("?2");
    let sql = format!(
        "SELECT m.kind, s.status, {sessions}, {guarded}, {at_guard}
         FROM chunks c
         JOIN memories m ON m.source_id=c.source_id
         JOIN sources s ON s.id=c.source_id
         WHERE c.id=?1"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let map = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
        ))
    };
    let row = if t.recurrences {
        stmt.query_row(params![chunk_id, session_id], map)
    } else {
        stmt.query_row([chunk_id], map)
    }
    .optional()?;
    let Some((kind, status, sessions, guarded, at_guard)) = row else {
        return Ok(GuardrailState::None);
    };
    Ok(compute_guardrail_state(
        &kind, &status, sessions, guarded, at_guard, session_id,
    ))
}

/// Read-only JSON report listing live public `kind = 'fix'` memories with >= 1 recurrence.
pub fn recurrences(c: &Connection, project: Option<&str>, limit: usize) -> Result<Value> {
    let tables = GuardTables::read(c)?;
    if !tables.recurrences {
        return Ok(json!({"recurrences": [], "total": 0}));
    }
    let guarded_expr = if tables.tags {
        "EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=s.id AND t.tag='guarded')"
    } else {
        "0"
    };
    let at_guard_expr = if tables.guarded_at {
        "COALESCE((SELECT g.sessions_at_guard FROM memory_guarded_at g WHERE g.source_id=s.id), 0)"
    } else {
        "0"
    };
    let scope_norm = project.map(normalize_scope);
    let scope_clause = if scope_norm.is_some() {
        format!("AND ({MEMORY_SCOPE} IN ('global','user') OR {MEMORY_SCOPE}=?1)")
    } else {
        String::new()
    };
    let limit_param = if scope_norm.is_some() { "?2" } else { "?1" };
    let sql = format!(
        "SELECT c.id, {MEMORY_SCOPE} AS scope, m.observed_at, c.text,
                r.sessions, r.signals,
                {guarded_expr} AS guarded,
                {at_guard_expr} AS sessions_at_guard,
                r.last_seen_at
         FROM (SELECT source_id, COUNT(*) AS sessions, GROUP_CONCAT(DISTINCT signal) AS signals,
                      MAX(seen_at) AS last_seen_at
               FROM memory_recurrences GROUP BY source_id) r
         CROSS JOIN sources s ON s.id=r.source_id
         CROSS JOIN memories m ON m.source_id=s.id
         CROSS JOIN chunks c ON c.source_id=s.id
         WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND m.kind='fix'
           {scope_clause}
         ORDER BY r.sessions DESC, r.last_seen_at DESC, c.id DESC
         LIMIT {limit_param}"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let map_row = |r: &rusqlite::Row<'_>| {
        let id: i64 = r.get(0)?;
        let scope: String = r.get(1)?;
        let observed_at: String = r.get(2)?;
        let text: String = r.get(3)?;
        let sessions: i64 = r.get(4)?;
        let signals_raw: Option<String> = r.get(5)?;
        let guarded: bool = r.get::<_, i64>(6)? != 0;
        let sessions_at_guard: i64 = r.get(7)?;
        let last_seen_at: i64 = r.get(8)?;
        let mut signals: Vec<String> = signals_raw
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        signals.sort();
        let guard_broken = guarded && sessions > sessions_at_guard;
        Ok(json!({
            "id": id,
            "scope": scope,
            "observed_at": observed_at,
            "text": text,
            "sessions": sessions,
            "signals": signals,
            "guarded": guarded,
            "guard_broken": guard_broken,
            "last_seen_at": last_seen_at,
        }))
    };
    let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = if let Some(ref s) = scope_norm {
        stmt.query_map(params![s, limit_sql], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map(params![limit_sql], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let total = rows.len();
    Ok(json!({
        "recurrences": rows,
        "total": total,
    }))
}

#[cfg(test)]
mod tests {
    /// The dropped `memory_recurrences_by_source` only repeated the primary key's first column.
    #[test]
    fn recurrence_lookups_by_source_plan_the_same_without_the_old_index() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY);
             CREATE TABLE memories(source_id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        c.execute_batch(super::RECURRENCES).unwrap();
        let queries = [
            "SELECT count(*) FROM memory_recurrences WHERE source_id=1",
            "DELETE FROM memory_recurrences WHERE source_id=1",
            "SELECT (SELECT count(*) FROM memory_recurrences r WHERE r.source_id=s.id) FROM sources s",
            "SELECT EXISTS(SELECT 1 FROM memory_recurrences r WHERE r.source_id=s.id AND r.session_id='a') FROM sources s",
            "SELECT r.source_id FROM memory_recurrences r JOIN sources s ON s.id=r.source_id JOIN memories m ON m.source_id=s.id",
            "SELECT source_id, session_id, signal FROM memory_recurrences ORDER BY source_id, session_id",
        ];
        let plans = || -> Vec<Vec<String>> {
            queries
                .iter()
                .map(|sql| {
                    c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                        .unwrap()
                        .query_map([], |r| r.get(3))
                        .unwrap()
                        .collect::<rusqlite::Result<_>>()
                        .unwrap()
                })
                .collect()
        };
        let without = plans();
        assert!(
            without[0][0].contains("USING PRIMARY KEY (source_id=?)"),
            "{without:?}"
        );
        c.execute_batch(
            "CREATE INDEX memory_recurrences_by_source ON memory_recurrences(source_id)",
        )
        .unwrap();
        let with: Vec<Vec<String>> = plans()
            .into_iter()
            .map(|plan| {
                plan.into_iter()
                    .map(|d| {
                        d.replace("COVERING INDEX memory_recurrences_by_source", "PRIMARY KEY")
                            .replace("INDEX memory_recurrences_by_source", "PRIMARY KEY")
                            // A `WITHOUT ROWID` table scan is its primary key.
                            .replace("SCAN r USING PRIMARY KEY", "SCAN r")
                    })
                    .collect()
            })
            .collect();
        assert_eq!(with, without);
    }

    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn open_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("memory.db"), true).unwrap();
        (dir, c)
    }

    /// Four live fixes, one fact and one forgotten fix; the ids come back in that order.
    fn seeded() -> (tempfile::TempDir, Connection, Vec<i64>) {
        let (dir, mut c) = open_db();
        let item = |text: &str, kind: &str| json!({"text": text, "kind": kind, "scope": "alpha", "observed_at": "2026-12-02"});
        let items = json!([
            item("Fix: pin the toolchain before building.", "fix"),
            item("Fix: clear the stale lockfile.", "fix"),
            item("Fix: raise the busy timeout.", "fix"),
            item("Fix: quote paths with spaces.", "fix"),
            item("Fact: the build uses cargo.", "fact"),
            item("Fix: this one is forgotten.", "fix"),
        ]);
        let report = crate::remember(&mut c, &items, &[], "cli").unwrap();
        let ids: Vec<i64> = report["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        crate::forget(&mut c, ids[5]).unwrap();
        (dir, c, ids)
    }

    /// The per-memory implementation this module had before #435, one query at a time.
    fn reference_state(c: &Connection, chunk_id: i64, session_id: &str) -> Result<GuardrailState> {
        let Some(source_id) = live_fix_source(c, chunk_id)? else {
            return Ok(GuardrailState::None);
        };
        let session_id = session_id.trim();
        let (current_count, already_seen) = if has_table(c, "memory_recurrences")? {
            let count: i64 = c.query_row(
                "SELECT count(*) FROM memory_recurrences WHERE source_id=?1",
                [source_id],
                |r| r.get(0),
            )?;
            let seen = !session_id.is_empty()
                && c.query_row(
                    "SELECT 1 FROM memory_recurrences WHERE source_id=?1 AND session_id=?2",
                    params![source_id, session_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            (count.max(0) as usize, seen)
        } else {
            (0, false)
        };
        let projected = if session_id.is_empty() {
            current_count
        } else {
            current_count + usize::from(!already_seen)
        };
        let guarded = has_table(c, "memory_tags")?
            && c.query_row(
                "SELECT 1 FROM memory_tags WHERE source_id=?1 AND tag='guarded'",
                [source_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !guarded {
            return Ok(if projected >= 2 {
                GuardrailState::Suggest {
                    sessions: projected,
                }
            } else {
                GuardrailState::None
            });
        }
        let at_guard = if has_table(c, "memory_guarded_at")? {
            c.query_row(
                "SELECT sessions_at_guard FROM memory_guarded_at WHERE source_id=?1",
                [source_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            .max(0) as usize
        } else {
            0
        };
        Ok(if projected > at_guard {
            GuardrailState::Broken {
                sessions: projected,
            }
        } else {
            GuardrailState::None
        })
    }

    fn assert_states_match_reference(c: &Connection, ids: &[i64], step: &str) {
        let mut probe = ids.to_vec();
        probe.extend([ids[0], 987_654]); // a repeated id and a chunk that does not exist
        for session in ["", "  ", "s1", " s1 ", "s2", "s9"] {
            let batch = guardrail_states_for_session(c, &probe, session).unwrap();
            for &id in &probe {
                let want = reference_state(c, id, session).unwrap();
                assert_eq!(
                    batch[&id], want,
                    "{step}: batch, chunk {id}, session {session:?}"
                );
                assert_eq!(
                    guardrail_state_for_session(c, id, session).unwrap(),
                    want,
                    "{step}: single, chunk {id}, session {session:?}"
                );
            }
        }
    }

    #[test]
    fn batched_guardrail_states_equal_the_per_memory_path() {
        let (_dir, mut c, ids) = seeded();
        assert!(!has_table(&c, "memory_recurrences").unwrap());
        assert!(
            guardrail_states_for_session(&c, &[], "s1")
                .unwrap()
                .is_empty()
        );
        assert_states_match_reference(&c, &ids, "legacy database");

        record_recurrence(&mut c, ids[0], "s1", "failed_command").unwrap();
        record_recurrence(&mut c, ids[1], "s1", "failed_command").unwrap();
        record_recurrence(&mut c, ids[1], "s2", "failed_command").unwrap();
        record_recurrence(&mut c, ids[4], "s1", "failed_command").unwrap(); // a fact: ignored
        assert_states_match_reference(&c, &ids, "recurrences");

        // Guarded at 2 sessions: silent until a third one arrives.
        crate::retag(&mut c, ids[1], &["guarded".into()], &[], false).unwrap();
        crate::retag(&mut c, ids[0], &["guarded".into()], &[], false).unwrap();
        assert_states_match_reference(&c, &ids, "guarded");
        let broken = guardrail_states_for_session(&c, &ids, "s9").unwrap();
        assert_eq!(broken[&ids[1]], GuardrailState::Broken { sessions: 3 });
        assert_eq!(broken[&ids[2]], GuardrailState::None);
        assert_eq!(broken[&ids[5]], GuardrailState::None);
    }

    fn rows(c: &Connection) -> Vec<(i64, String, String)> {
        if !has_table(c, "memory_recurrences").unwrap() {
            return Vec::new();
        }
        let mut s = c
            .prepare(
                "SELECT source_id, session_id, signal FROM memory_recurrences
                 ORDER BY source_id, session_id",
            )
            .unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// (chunk index into the seeded ids, session, signal); the last two chunks are the fact and the forgotten fix.
    const HITS: &[(usize, &str, &str)] = &[
        (0, "s1", "failed_command"),
        (1, "s1", "possible_supersedes"),
        (0, "s1", "possible_supersedes"), // same pair again: the first row wins
        (0, " s2 ", "failed_command"),    // trimmed
        (2, "", "failed_command"),        // empty session: skipped
        (2, "   ", "failed_command"),
        (4, "s1", "failed_command"), // a fact
        (5, "s1", "failed_command"), // forgotten
        (3, "s3", "possible_supersedes"),
    ];

    fn hits_for<'a>(ids: &[i64]) -> Vec<RecurrenceHit<'a>> {
        HITS.iter()
            .map(|&(i, session_id, signal)| RecurrenceHit {
                chunk_id: ids[i],
                session_id,
                signal,
            })
            .collect()
    }

    #[test]
    fn batched_recurrence_writes_give_the_same_rows_as_the_per_row_path() {
        let (_da, mut per_row, ids_a) = seeded();
        let (_db, mut batched, ids_b) = seeded();
        assert_eq!(ids_a, ids_b);
        for h in hits_for(&ids_a) {
            record_recurrence(&mut per_row, h.chunk_id, h.session_id, h.signal).unwrap();
        }
        record_recurrences(&mut batched, &hits_for(&ids_b)).unwrap();
        let want = rows(&per_row);
        assert_eq!(want.len(), 4);
        assert_eq!(rows(&batched), want);
        assert_states_match_reference(&batched, &ids_b, "after batch");

        // Nothing live to record: no table is created, exactly as before.
        let (_dc, mut none, ids) = seeded();
        record_recurrences(&mut none, &[]).unwrap();
        let skipped = [
            RecurrenceHit {
                chunk_id: ids[0],
                session_id: " ",
                signal: "failed_command",
            },
            RecurrenceHit {
                chunk_id: ids[4],
                session_id: "s1",
                signal: "failed_command",
            },
        ];
        record_recurrences(&mut none, &skipped).unwrap();
        assert!(!has_table(&none, "memory_recurrences").unwrap());
    }

    #[test]
    fn a_failing_hit_does_not_lose_the_others() {
        let (_dir, mut c, ids) = seeded();
        record_recurrence(&mut c, ids[0], "s0", "failed_command").unwrap(); // creates the tables
        c.execute_batch(
            "CREATE TRIGGER refuse_boom BEFORE INSERT ON memory_recurrences
             WHEN NEW.signal='boom' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
        let hits = [
            RecurrenceHit {
                chunk_id: ids[0],
                session_id: "s1",
                signal: "failed_command",
            },
            RecurrenceHit {
                chunk_id: ids[1],
                session_id: "s1",
                signal: "boom",
            },
            RecurrenceHit {
                chunk_id: ids[2],
                session_id: "s1",
                signal: "failed_command",
            },
        ];
        let err = record_recurrences(&mut c, &hits).unwrap_err();
        assert!(format!("{err:#}").contains("boom"), "{err:#}");
        let kept: Vec<(i64, String)> = rows(&c).into_iter().map(|r| (r.0, r.1)).collect();
        assert_eq!(kept.len(), 3, "{kept:?}"); // the earlier s0 row plus the two good hits
        assert!(c.is_autocommit(), "the transaction was closed");
    }

    /// Run `f` on a connection that counts the SQL statements it executes.
    fn count_statements(c: &mut Connection, f: impl FnOnce(&mut Connection)) -> usize {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};
        let n = Arc::new(AtomicUsize::new(0));
        let seen = n.clone();
        c.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |e: TraceEvent<'_>| {
                if matches!(e, TraceEvent::Stmt(..)) {
                    seen.fetch_add(1, Ordering::Relaxed);
                }
            }),
        )
        .unwrap();
        f(c);
        c.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
        n.load(Ordering::Relaxed)
    }

    /// 24 recalled fixes in a failed-command moment, as a hook sees them.
    fn many_fixes() -> (tempfile::TempDir, Connection, Vec<i64>) {
        let (dir, mut c) = open_db();
        let items: Vec<_> = (0..24)
            .map(|i| {
                json!({"text": format!("Fix: remedy number {i}."), "kind": "fix", "scope": "alpha",
                       "observed_at": "2026-12-02"})
            })
            .collect();
        let report = crate::remember(&mut c, &json!(items), &[], "cli").unwrap();
        let ids = report["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        (dir, c, ids)
    }

    /// Measures #435: SQL statements and wall time for 24 surfaced fixes (`cargo test -p footnote-memory
    /// recurrence_batching_cost -- --nocapture`). Statement counts are exact; times vary by machine.
    #[test]
    fn recurrence_batching_cost() {
        let (_da, mut old, ids) = many_fixes();
        let (_db, mut new, _) = many_fixes();
        // Old path: a guardrail lookup per fix on a database that already has recurrences, then one write per fix.
        for c in [&mut old, &mut new] {
            record_recurrence(c, ids[0], "s0", "failed_command").unwrap();
        }
        let t = std::time::Instant::now();
        let old_reads = count_statements(&mut old, |c| {
            for &id in &ids {
                reference_state(c, id, "s1").unwrap();
            }
        });
        let old_read_time = t.elapsed();
        let t = std::time::Instant::now();
        let new_reads = count_statements(&mut new, |c| {
            guardrail_states_for_session(c, &ids, "s1").unwrap();
        });
        let new_read_time = t.elapsed();
        let t = std::time::Instant::now();
        let old_writes = count_statements(&mut old, |c| {
            for &id in &ids {
                record_recurrence(c, id, "s1", "failed_command").unwrap();
            }
        });
        let old_write_time = t.elapsed();
        let hits: Vec<_> = ids
            .iter()
            .map(|&chunk_id| RecurrenceHit {
                chunk_id,
                session_id: "s1",
                signal: "failed_command",
            })
            .collect();
        let t = std::time::Instant::now();
        let new_writes = count_statements(&mut new, |c| record_recurrences(c, &hits).unwrap());
        let new_write_time = t.elapsed();
        assert_eq!(rows(&old), rows(&new));
        eprintln!(
            "24 fixes: guardrail reads {old_reads} -> {new_reads} statements ({old_read_time:?} -> {new_read_time:?}); \
             recurrence writes {old_writes} -> {new_writes} statements ({old_write_time:?} -> {new_write_time:?})"
        );
        assert!(new_reads * 3 <= old_reads, "{new_reads} vs {old_reads}");
        assert!(new_writes < old_writes, "{new_writes} vs {old_writes}");
    }

    thread_local! {
        static OTHER: std::cell::RefCell<Option<Connection>> = const { std::cell::RefCell::new(None) };
    }

    /// Busy handler of the recorder: the writer that holds the lock commits, then the recorder retries.
    fn commit_other(_: i32) -> bool {
        OTHER.with(|slot| {
            slot.borrow_mut()
                .take()
                .is_some_and(|writer| writer.execute_batch("COMMIT").is_ok())
        })
    }

    /// #910: the live-fix lookup runs under the write lock, so a fix retired by the writer ahead gets no row.
    #[test]
    fn a_fix_retired_while_waiting_for_the_lock_is_not_recorded() {
        let (dir, mut c, ids) = seeded();
        record_recurrence(&mut c, ids[0], "s0", "failed_command").unwrap(); // creates the tables
        let writer = footnote_search::store::open(&dir.path().join("memory.db"), true).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "UPDATE sources SET status='superseded' WHERE id=(SELECT source_id FROM chunks WHERE id=?1)",
                [ids[1]],
            )
            .unwrap();
        OTHER.with(|slot| *slot.borrow_mut() = Some(writer));
        c.busy_handler(Some(commit_other)).unwrap();

        let count = record_recurrence(&mut c, ids[1], "s1", "failed_command").unwrap();

        assert!(OTHER.with(|slot| slot.borrow().is_none()), "met the lock");
        assert_eq!(count, 0);
        assert_eq!(rows(&c).len(), 1);
        assert!(c.is_autocommit());
    }

    /// #910: a caller that already holds a transaction keeps it, and its rollback takes the row and the tables.
    #[test]
    fn record_recurrence_joins_a_callers_transaction() {
        let (_dir, mut c, ids) = seeded();
        c.execute_batch("BEGIN").unwrap();
        assert_eq!(
            record_recurrence(&mut c, ids[0], "s1", "failed_command").unwrap(),
            1
        );
        assert!(!c.is_autocommit(), "the caller's transaction stays open");
        c.execute_batch("ROLLBACK").unwrap();
        assert!(!has_table(&c, "memory_recurrences").unwrap());
    }
}
