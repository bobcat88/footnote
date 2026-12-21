//! SQLite queries for live memories, deterministic dedup/TTL checks, and reply parsing.
use anyhow::Result;
use std::collections::{HashMap, HashSet};

use super::Memory;
use super::merge::parse_reply_json;

pub(super) fn live(c: &rusqlite::Connection) -> Result<Vec<Memory>> {
    let visible = footnote_search::store::PUBLIC_MEMORY;
    let scope = footnote_search::store::MEMORY_SCOPE;
    let has_tags: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_tags')",
        [],
        |r| r.get(0),
    )?;
    let handoff_expr = if has_tags {
        "EXISTS(SELECT 1 FROM memory_tags mt WHERE mt.source_id=s.id AND mt.tag='handoff')"
    } else {
        "0"
    };
    let saved_expr = if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_saved_at')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        "(SELECT q.saved_at FROM memory_saved_at q WHERE q.source_id=s.id)"
    } else {
        "NULL"
    };
    let context_expr = if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_handoff_context')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        "(SELECT hc.context FROM memory_handoff_context hc WHERE hc.source_id=s.id)"
    } else {
        "NULL"
    };
    let mut s = c.prepare(&format!(
        "SELECT c.id,m.kind,{scope},m.observed_at,c.text,{handoff_expr},{saved_expr},{context_expr} FROM memories m JOIN sources s ON s.id=m.source_id
         JOIN chunks c ON c.source_id=s.id WHERE s.status='indexed' AND {visible} ORDER BY c.id",
    ))?;
    Ok(s.query_map([], |r| {
        Ok(Memory {
            id: r.get(0)?,
            kind: r.get(1)?,
            scope: r.get(2)?,
            date: r.get(3)?,
            text: r.get(4)?,
            handoff: r.get(5)?,
            saved_at: r.get(6)?,
            context: r.get(7)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}

/// Exact duplicates within a project scope and kind (the newest stays), superseded/expired handoffs (each workspace and
/// thread keeps its own newest one, even when two hold the same words), and project session notes past their lifetime (`memory.handoff_ttl_hours`, `memory.session_ttl_days`: the same rule as the health check).
pub(super) fn deterministic(
    live: &[Memory],
    ttl: &footnote_core::config::MemoryTtl,
    now: i64,
) -> Vec<(i64, String, &'static str)> {
    let dedup_key = |t: &str| {
        let collapsed = t.split_whitespace().collect::<Vec<_>>().join(" ");
        collapsed
            .to_lowercase()
            .trim_end_matches('.')
            .trim_end()
            .to_string()
    };
    let mut newest: HashMap<(&str, &str, Option<&str>, String), i64> = HashMap::new();
    let mut newest_handoff: HashMap<(&str, Option<&str>), (&str, i64)> = HashMap::new();
    for m in live.iter().filter(|m| m.scope != "global") {
        // ids grow with time
        newest.insert(
            (&m.scope, &m.kind, m.context.as_deref(), dedup_key(&m.text)),
            m.id,
        );
        if m.kind == "session" && m.handoff {
            let entry = newest_handoff
                .entry((m.scope.as_str(), m.context.as_deref()))
                .or_insert((m.date.as_str(), m.id));
            if (m.date.as_str(), m.id) > *entry {
                *entry = (m.date.as_str(), m.id);
            }
        }
    }
    live.iter()
        .filter(|m| m.scope != "global")
        .filter_map(|m| {
            let context = m.context.as_deref();
            let key = (
                m.scope.as_str(),
                m.kind.as_str(),
                context,
                dedup_key(&m.text),
            );
            if newest[&key] != m.id {
                Some((
                    m.id,
                    "exact duplicate of a newer memory".to_string(),
                    "rule",
                ))
            } else if m.kind == "session" && m.handoff {
                if newest_handoff.get(&(m.scope.as_str(), context))
                    != Some(&(m.date.as_str(), m.id))
                {
                    Some((
                        m.id,
                        "superseded by a newer handoff in this scope".to_string(),
                        "rule",
                    ))
                } else if footnote_memory::handoff_expired(
                    &m.date,
                    m.saved_at,
                    ttl.handoff_hours,
                    now,
                ) {
                    Some((
                        m.id,
                        format!("handoff note older than {} hours", ttl.handoff_hours),
                        "rule",
                    ))
                } else {
                    None
                }
            } else if m.kind == "session"
                && footnote_memory::session_expired(&m.date, ttl.session_days, now)
            {
                Some((
                    m.id,
                    format!("session note older than {} days", ttl.session_days),
                    "rule",
                ))
            } else {
                None
            }
        })
        .collect()
}

/// The ids the model asked to retire, each with its reason; ids outside `allowed` are dropped.
pub(super) fn parse_reply(reply: &str, allowed: &HashSet<i64>) -> Result<Vec<(i64, String)>> {
    let v = parse_reply_json(reply)?;
    let mut seen = HashSet::new();
    Ok(v["retire"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let id = r["id"].as_i64()?;
            (allowed.contains(&id) && seen.insert(id)).then(|| {
                let why: String = r["reason"]
                    .as_str()
                    .unwrap_or("stale")
                    .chars()
                    .take(200)
                    .collect();
                (id, why)
            })
        })
        .collect())
}
