// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Durable recurrence tracking and guardrail state for `kind = 'fix'` memories (#326).

use anyhow::Result;
use footnote_search::store::{MEMORY_SCOPE, PUBLIC_MEMORY};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::metadata::has_table;
use crate::normalize_scope;

const RECURRENCES: &str = "
CREATE TABLE IF NOT EXISTS memory_recurrences(
    source_id INTEGER NOT NULL REFERENCES sources(id),
    session_id TEXT NOT NULL,
    signal TEXT NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY(source_id, session_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS memory_recurrences_by_source ON memory_recurrences(source_id);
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

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn live_fix_source(c: &Connection, chunk_id: i64) -> Result<Option<i64>> {
    let row: Option<(i64, String, String)> = c
        .query_row(
            "SELECT s.id, m.kind, s.status
             FROM chunks c
             JOIN memories m ON m.source_id=c.source_id
             JOIN sources s ON s.id=c.source_id
             WHERE c.id=?1",
            [chunk_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((source_id, kind, status)) if status == "indexed" && kind == "fix" => Some(source_id),
        _ => None,
    })
}

/// Record a recurrence of a live `kind = 'fix'` memory in `session_id` for `signal`.
/// Returns the distinct session count for that memory, or `0` if not a live fix or `session_id` is empty.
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
    let Some(source_id) = live_fix_source(c, chunk_id)? else {
        return Ok(0);
    };
    c.execute_batch(RECURRENCES)?;
    c.execute(
        "INSERT OR IGNORE INTO memory_recurrences(source_id, session_id, signal, seen_at)
         VALUES(?1, ?2, ?3, ?4)",
        params![source_id, session_id, signal, now_unix()],
    )?;
    let count: i64 = c.query_row(
        "SELECT count(*) FROM memory_recurrences WHERE source_id=?1",
        [source_id],
        |r| r.get(0),
    )?;
    Ok(count.max(0) as usize)
}

pub(crate) fn sync_guarded_marker(
    tx: &Transaction<'_>,
    source_id: i64,
    guarded_present: bool,
) -> Result<()> {
    if guarded_present {
        tx.execute_batch(RECURRENCES)?;
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM memory_recurrences WHERE source_id=?1",
            [source_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO memory_guarded_at(source_id, sessions_at_guard, guarded_at)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(source_id) DO UPDATE SET
               sessions_at_guard=excluded.sessions_at_guard,
               guarded_at=excluded.guarded_at",
            params![source_id, count, now_unix()],
        )?;
    } else if has_table(tx, "memory_guarded_at")? {
        tx.execute(
            "DELETE FROM memory_guarded_at WHERE source_id=?1",
            [source_id],
        )?;
    }
    Ok(())
}

/// Read-only guardrail state for a `kind = 'fix'` memory if surfaced in `session_id`.
pub fn guardrail_state_for_session(
    c: &Connection,
    chunk_id: i64,
    session_id: &str,
) -> Result<GuardrailState> {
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
        let seen = if session_id.is_empty() {
            false
        } else {
            c.query_row(
                "SELECT 1 FROM memory_recurrences WHERE source_id=?1 AND session_id=?2",
                params![source_id, session_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        };
        (count.max(0) as usize, seen)
    } else {
        (0, false)
    };
    let projected = if !session_id.is_empty() {
        current_count + usize::from(!already_seen)
    } else {
        current_count
    };
    let guarded = if has_table(c, "memory_tags")? {
        c.query_row(
            "SELECT 1 FROM memory_tags WHERE source_id=?1 AND tag='guarded'",
            [source_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    } else {
        false
    };
    if !guarded {
        return Ok(if projected >= 2 {
            GuardrailState::Suggest {
                sessions: projected,
            }
        } else {
            GuardrailState::None
        });
    }
    let sessions_at_guard = if has_table(c, "memory_guarded_at")? {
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
    Ok(if projected > sessions_at_guard {
        GuardrailState::Broken {
            sessions: projected,
        }
    } else {
        GuardrailState::None
    })
}

/// Read-only JSON report listing live public `kind = 'fix'` memories with >= 1 recurrence.
pub fn recurrences(c: &Connection, project: Option<&str>, limit: usize) -> Result<Value> {
    if !has_table(c, "memory_recurrences")? {
        return Ok(json!({"recurrences": [], "total": 0}));
    }
    let has_tags = has_table(c, "memory_tags")?;
    let has_guarded_at = has_table(c, "memory_guarded_at")?;
    let guarded_expr = if has_tags {
        "EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=s.id AND t.tag='guarded')"
    } else {
        "0"
    };
    let at_guard_expr = if has_guarded_at {
        "COALESCE((SELECT g.sessions_at_guard FROM memory_guarded_at g WHERE g.source_id=s.id), 0)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT c.id, {MEMORY_SCOPE} AS scope, m.observed_at, c.text,
                COUNT(DISTINCT r.session_id) AS sessions,
                GROUP_CONCAT(DISTINCT r.signal) AS signals,
                {guarded_expr} AS guarded,
                {at_guard_expr} AS sessions_at_guard,
                MAX(r.seen_at) AS last_seen_at
         FROM memory_recurrences r
         JOIN sources s ON s.id=r.source_id
         JOIN memories m ON m.source_id=s.id
         JOIN chunks c ON c.source_id=s.id
         WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND m.kind='fix'
           AND (?1 IS NULL OR {MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}=?1)
         GROUP BY s.id
         HAVING sessions >= 1
         ORDER BY sessions DESC, last_seen_at DESC, c.id DESC
         LIMIT ?2"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt
        .query_map(params![project.map(normalize_scope), limit as i64], |r| {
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
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let total = rows.len();
    Ok(json!({
        "recurrences": rows,
        "total": total,
    }))
}
