//! SQLite queries for live memories, deterministic dedup/TTL checks, and reply parsing.
use anyhow::Result;
use std::collections::{HashMap, HashSet};

use super::Memory;
use super::merge::parse_reply_json;

pub(super) fn live(c: &rusqlite::Connection) -> Result<Vec<Memory>> {
    let visible = footnote_search::store::PUBLIC_MEMORY;
    let scope = footnote_search::store::MEMORY_SCOPE;
    let (mut has_tags, mut has_saved_at, mut has_handoff_context) = (false, false, false);
    {
        let mut tables = c.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('memory_tags','memory_saved_at','memory_handoff_context')",
        )?;
        let rows = tables.query_map([], |r| r.get::<_, String>(0))?;
        for name in rows {
            match name?.as_str() {
                "memory_tags" => has_tags = true,
                "memory_saved_at" => has_saved_at = true,
                "memory_handoff_context" => has_handoff_context = true,
                _ => {}
            }
        }
    }
    let handoff_expr = match (has_tags, has_handoff_context) {
        (true, true) => {
            "(EXISTS(SELECT 1 FROM memory_tags mt WHERE mt.source_id=s.id AND mt.tag='handoff') \
             OR EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id))"
        }
        (true, false) => {
            "EXISTS(SELECT 1 FROM memory_tags mt WHERE mt.source_id=s.id AND mt.tag='handoff')"
        }
        (false, true) => "EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id)",
        (false, false) => "0",
    };
    let saved_expr = if has_saved_at {
        "(SELECT q.saved_at FROM memory_saved_at q WHERE q.source_id=s.id)"
    } else {
        "NULL"
    };
    let context_expr = if has_handoff_context {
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

fn dedup_key(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    for word in t.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if word.is_ascii() {
            let start = out.len();
            out.push_str(word);
            out[start..].make_ascii_lowercase();
        } else {
            out.push_str(&word.to_lowercase());
        }
    }
    let trimmed_len = out.trim_end_matches('.').trim_end().len();
    out.truncate(trimmed_len);
    out
}

/// Exact duplicates within a project scope and kind (the newest stays), superseded/expired handoffs (each workspace and
/// thread keeps its own newest one, even when two hold the same words), and project session notes past their lifetime (`memory.handoff_ttl_hours`, `memory.session_ttl_days`: the same rule as the health check).
pub(super) fn deterministic(
    live: &[Memory],
    ttl: &footnote_core::config::MemoryTtl,
    now: i64,
) -> Vec<(i64, String, &'static str)> {
    let candidates: Vec<(&Memory, String)> = live
        .iter()
        .filter(|m| super::is_project_scope(&m.scope))
        .map(|m| (m, dedup_key(&m.text)))
        .collect();
    let mut newest: HashMap<(&str, &str, Option<&str>, &str), i64> =
        HashMap::with_capacity(candidates.len());
    let mut newest_handoff: HashMap<(&str, Option<&str>), (&str, i64)> = HashMap::new();
    for (m, key) in &candidates {
        // ids grow with time
        newest.insert(
            (&m.scope, &m.kind, m.context.as_deref(), key.as_str()),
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
    candidates
        .iter()
        .filter_map(|(m, key)| {
            let context = m.context.as_deref();
            if newest[&(m.scope.as_str(), m.kind.as_str(), context, key.as_str())] != m.id {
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

#[cfg(test)]
mod tests {
    use super::dedup_key;

    fn reference_dedup_key(t: &str) -> String {
        let collapsed = t.split_whitespace().collect::<Vec<_>>().join(" ");
        collapsed
            .to_lowercase()
            .trim_end_matches('.')
            .trim_end()
            .to_string()
    }

    #[test]
    fn dedup_key_matches_reference_on_whitespace_dots_symbols_and_unicode() {
        for sample in [
            "",
            "   \t\n  ",
            "Pool size is 64...",
            "  Keep   C#\nfor the plugin layer. ",
            "foo .",
            "foo . .",
            "Use C++ != C# --force",
            "  ÉLÈVE\t\nΣ  ὈΔΥΣΣΕΎΣ... ",
        ] {
            assert_eq!(dedup_key(sample), reference_dedup_key(sample), "{sample:?}");
        }
    }

    #[test]
    fn deterministic_excludes_global_and_legacy_user_scopes() {
        let mk = |id, kind: &str, scope: &str, date: &str, text: &str| super::Memory {
            id,
            kind: kind.into(),
            scope: scope.into(),
            date: date.into(),
            text: text.into(),
            handoff: false,
            context: None,
            saved_at: None,
        };
        let ttl = footnote_core::config::MemoryTtl {
            handoff_hours: 48,
            session_days: 14,
        };
        let live = [
            mk(1, "fact", "global", "2020-01-01", "dup"),
            mk(2, "fact", "global", "2020-01-01", "dup"),
            mk(3, "fact", "user", "2020-01-01", "dup"),
            mk(4, "fact", "user", "2020-01-01", "dup"),
            mk(5, "fact", " User ", "2020-01-01", "dup"),
            mk(6, "fact", " User ", "2020-01-01", "dup"),
            mk(7, "session", "user", "2020-01-01", "old user session"),
            mk(
                8,
                "session",
                " User ",
                "2020-01-01",
                "old padded user session",
            ),
            mk(9, "session", "proj", "2020-01-01", "old proj session"),
        ];
        let ids: Vec<i64> = super::deterministic(&live, &ttl, footnote_memory::now_secs())
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(ids, [9]);
    }

    #[test]
    fn live_marks_keyed_handoff_without_tag_as_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let mut c = crate::app::open(&db, true).unwrap();
        let saved = footnote_memory::remember_in_context(
            &mut c,
            &serde_json::json!([{
                "kind": "session",
                "scope": "alpha",
                "text": "keyed handoff without tag",
                "observed_at": "2026-12-01",
                "tags": ["handoff"]
            }]),
            &[],
            "cli",
            Some("alpha"),
            Some("wt-keyed"),
        )
        .unwrap();
        let id = saved["stored"][0]["id"].as_i64().unwrap();
        let source_id: i64 = c
            .query_row("SELECT source_id FROM chunks WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        c.execute(
            "DELETE FROM memory_tags WHERE source_id=?1 AND tag='handoff'",
            [source_id],
        )
        .unwrap();

        let rows = super::live(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].handoff,
            "keyed handoff without tag must be marked handoff=true"
        );
        assert_eq!(rows[0].context.as_deref(), Some("wt-keyed"));

        c.execute("DROP TABLE memory_tags", []).unwrap();
        let rows = super::live(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].handoff,
            "keyed handoff without memory_tags table must be marked handoff=true"
        );
    }
}
