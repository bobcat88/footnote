//! One place for the SQL that limits memory queries by scope and privacy (#438).
//!
//! Every filter works on the normalized scope expression (`MEMORY_SCOPE`), and every live read goes through
//! [`live_where`], which always carries the `PUBLIC_MEMORY` guard so a personal memory never reaches a public query.

use super::{MEMORY_SCOPE, PUBLIC_MEMORY};

/// Which scopes a query accepts. Each variant names the SQL parameter (`"?1"`, `"?2"`, ...) that holds the scope.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ScopeFilter<'p> {
    /// Every scope.
    Any,
    /// Global memories plus the scope in the parameter; every scope when the parameter is NULL.
    GlobalOrOptional(&'p str),
    /// Global memories plus the scope in the parameter.
    GlobalOr(&'p str),
    /// Global memories plus the scope in the parameter when it is not empty (the startup pack).
    GlobalOrNonEmpty(&'p str),
    /// Exactly the scope in the parameter.
    Exact(&'p str),
    /// Exactly the scope in the parameter; when it is `global`, legacy `user` rows match too.
    ExactWithLegacyUser(&'p str),
}

impl ScopeFilter<'_> {
    /// The filter as a parenthesized SQL condition over `m.scope`.
    pub(crate) fn sql(self) -> String {
        let s = MEMORY_SCOPE;
        match self {
            Self::Any => "1".to_string(),
            Self::GlobalOrOptional(p) => format!("({p} IS NULL OR {s}='global' OR {s}={p})"),
            Self::GlobalOr(p) => format!("({s}='global' OR {s}={p})"),
            Self::GlobalOrNonEmpty(p) => format!("({s}='global' OR ({p}<>'' AND {s}={p}))"),
            Self::Exact(p) => format!("({s}={p})"),
            Self::ExactWithLegacyUser(p) => format!("({s}={p} OR ({p}='global' AND {s}='user'))"),
        }
    }
}

/// `WHERE` body for live public memories of `scope`: indexed, not personal, in scope. Needs `memories m` and `sources s`.
pub(crate) fn live_where(scope: ScopeFilter<'_>) -> String {
    format!("s.status='indexed' AND {PUBLIC_MEMORY} AND {}", scope.sql())
}

/// Automatic recall never ranks a handoff, even by explicit tag, anchor or association.
/// Older stores without the optional tag table can still contain global session notes.
pub(crate) fn recall_where_with_handoff(
    scope: ScopeFilter<'_>,
    tagged: bool,
    has_handoff_context: bool,
) -> String {
    format!(
        "{}{}",
        live_where(scope),
        recall_guard_with_handoff(tagged, has_handoff_context)
    )
}

#[cfg(test)]
pub(crate) fn recall_guard(tagged: bool) -> String {
    recall_guard_with_handoff(tagged, false)
}

/// Like [`recall_guard`], also excluding any row present in `memory_handoff_context` when that table exists (#856).
/// Callers pass `has_handoff_context(c)?` so pre-#666 databases without the lazily-created table continue working read-only.
pub(crate) fn recall_guard_with_handoff(tagged: bool, has_handoff_context: bool) -> String {
    let mut sql = format!(" AND (m.kind!='session' OR {MEMORY_SCOPE}!='global')");
    if tagged {
        sql.push_str(" AND NOT EXISTS(SELECT 1 FROM memory_tags ht WHERE ht.source_id=s.id AND ht.tag='handoff')");
    }
    if has_handoff_context {
        sql.push_str(
            " AND NOT EXISTS(SELECT 1 FROM memory_handoff_context hc WHERE hc.source_id=s.id)",
        );
    }
    sql
}

/// Memory rows matching `cond`, projected as `id, kind, scope, observed_at, text` (the shape `pack::row` reads) with the
/// normalized scope. Pass [`live_where`] for live public rows; any other condition carries its own privacy guard.
pub(crate) fn rows_where(cond: &str) -> String {
    format!(
        "SELECT c.id,m.kind,{MEMORY_SCOPE},m.observed_at,c.text FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id WHERE {cond}"
    )
}

#[cfg(test)]
mod tests {
    //! The unified filters must select the same rows as the hand-written SQL they replaced.

    use super::*;
    use crate::{Connection, Result, Value, json, remember};
    use rusqlite::types::Value as Sql;

    fn db() -> Result<(tempfile::TempDir, Connection)> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let rows = [
            ("global", "Tabs beat spaces in every Makefile."),
            ("proj", "The daemon listens on port 4100."),
            ("proj", "Release builds strip debug symbols on Windows."),
            ("other", "Kubernetes manifests live under deploy."),
            ("user", "Coffee breaks happen at ten."),
            (" Proj ", "Legacy rows kept their padded spelling."),
            ("personal", "My dentist appointment is on Friday."),
        ];
        let items: Vec<_> = rows
            .iter()
            .map(|(_, t)| json!({"kind": "fact", "scope": "proj", "observed_at": "2026-12-05", "text": t}))
            .collect();
        let saved = remember(&mut c, &json!(items), &[], "cli")?;
        assert_eq!(saved["stored"].as_array().map(Vec::len), Some(rows.len()));
        // Raw scope spellings older databases may hold, and one memory waiting for review.
        for (scope, text) in rows {
            c.execute(
                "UPDATE memories SET scope=?2 WHERE source_id=(SELECT source_id FROM chunks WHERE text=?1)",
                [text, scope],
            )?;
        }
        c.execute(
            "UPDATE sources SET status='pending' WHERE id=(SELECT source_id FROM chunks WHERE text=?1)",
            ["Release builds strip debug symbols on Windows."],
        )?;
        Ok((dir, c))
    }

    fn ids(c: &Connection, cond: &str, param: &Sql) -> Result<Vec<i64>> {
        let sql = format!(
            "SELECT c.id FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id WHERE {cond} ORDER BY c.id"
        );
        let mut s = c.prepare(&sql)?;
        let n = s.parameter_count();
        let params: Vec<&Sql> = std::iter::repeat_n(param, n).collect();
        Ok(
            s.query_map(rusqlite::params_from_iter(params), |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
        )
    }

    #[test]
    fn unified_filters_match_the_old_sql_for_every_scope() -> Result<()> {
        let (_dir, c) = db()?;
        let s = MEMORY_SCOPE;
        let p = PUBLIC_MEMORY;
        let old_live = format!("s.status='indexed' AND {p}");
        let cases: Vec<(ScopeFilter<'_>, String)> = vec![
            (ScopeFilter::Any, old_live.clone()),
            (
                ScopeFilter::GlobalOrOptional("?1"),
                format!("{old_live} AND (?1 IS NULL OR {s}='global' OR {s}=?1)"),
            ),
            (
                ScopeFilter::GlobalOr("?1"),
                format!("{old_live} AND ({s}='global' OR {s}=?1)"),
            ),
            (
                ScopeFilter::GlobalOrNonEmpty("?1"),
                format!("{old_live} AND ({s}='global' OR (?1<>'' AND {s}=?1))"),
            ),
            (ScopeFilter::Exact("?1"), format!("{old_live} AND {s}=?1")),
        ];
        let scopes = [
            Sql::Null,
            Sql::Text(String::new()),
            Sql::Text("global".into()),
            Sql::Text("proj".into()),
            Sql::Text("other".into()),
            Sql::Text("personal".into()),
            Sql::Text("user".into()),
        ];
        for (filter, old) in &cases {
            for scope in &scopes {
                let new = ids(&c, &live_where(*filter), scope)?;
                assert_eq!(new, ids(&c, old, scope)?, "{filter:?} with {scope:?}");
            }
        }
        // Personal memories never pass a live filter, whatever the scope asked for.
        let personal = ids(&c, &format!("NOT ({p})"), &Sql::Null)?;
        assert_eq!(personal.len(), 1);
        for (filter, _) in &cases {
            for scope in &scopes {
                let new = ids(&c, &live_where(*filter), scope)?;
                assert!(!new.contains(&personal[0]), "{filter:?} with {scope:?}");
            }
        }
        // `supersedes` checked legacy `user` beside `global` with no parameter, and the exact scope otherwise.
        for scope in ["global", "proj", "other", "user"] {
            let old = if scope == "global" {
                format!("{old_live} AND ({s}='global' OR {s}='user')")
            } else {
                format!("{old_live} AND {s}=?1")
            };
            let param = Sql::Text(scope.into());
            assert_eq!(
                ids(
                    &c,
                    &live_where(ScopeFilter::ExactWithLegacyUser("?1")),
                    &param
                )?,
                ids(&c, &old, &param)?,
                "supersedes {scope}"
            );
        }
        // `rescope` matched every status with the same condition.
        for scope in ["global", "proj", "user"] {
            let param = Sql::Text(scope.into());
            assert_eq!(
                ids(&c, &ScopeFilter::ExactWithLegacyUser("?1").sql(), &param)?,
                ids(
                    &c,
                    &format!("{s}=?1 OR (?1='global' AND {s}='user')"),
                    &param
                )?,
                "rescope {scope}"
            );
        }
        // The old `LIVE` row query, with its status swapped by string replace, picks the same rows; so does the live
        // public query `startup_pack` built from it.
        let old_live_rows = "SELECT c.id,m.kind,m.scope,m.observed_at,c.text FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id WHERE s.status='indexed'";
        for status in ["indexed", "pending"] {
            let old = old_live_rows.replace("s.status='indexed'", &format!("s.status='{status}'"));
            let pick = |sql: &str| -> Result<Vec<i64>> {
                Ok(c.prepare(&format!("{sql} ORDER BY c.id"))?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            };
            assert_eq!(
                pick(&rows_where(&format!("s.status='{status}'")))?,
                pick(&old)?,
                "{status}"
            );
        }
        let old_pack = format!(
            "{old_live_rows} AND {p} AND ({s}='global' OR (?1<>'' AND {s}=?1)) ORDER BY c.id"
        );
        let new_pack = format!(
            "{} ORDER BY c.id",
            rows_where(&live_where(ScopeFilter::GlobalOrNonEmpty("?1")))
        );
        for scope in ["", "proj", "global"] {
            let pick = |sql: &str| -> Result<Vec<i64>> {
                Ok(c.prepare(sql)?
                    .query_map([scope], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            };
            assert_eq!(pick(&new_pack)?, pick(&old_pack)?, "pack {scope:?}");
        }
        // Rows now carry the normalized scope, so a padded legacy spelling reads as the project it filters as.
        let padded: String = c.query_row(
            &format!("{} AND c.text LIKE 'Legacy rows%'", rows_where("1")),
            [],
            |r| r.get(2),
        )?;
        assert_eq!(padded, "proj");
        Ok(())
    }

    /// The plan lines (`detail` column) SQLite reports for `sql`, every parameter bound to NULL.
    fn plan(c: &Connection, sql: &str) -> Result<String> {
        let mut s = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let nulls = std::iter::repeat_n(Sql::Null, s.parameter_count());
        Ok(
            s.query_map(rusqlite::params_from_iter(nulls), |r| r.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .join(" | "),
        )
    }

    /// The SQL text of every statement `f` runs on `c` (parameters unexpanded), in order.
    fn statements(c: &mut Connection, f: impl FnOnce(&mut Connection)) -> Vec<String> {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        c.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |e: TraceEvent<'_>| {
                if let TraceEvent::Stmt(_, sql) = e {
                    sink.lock().unwrap().push(sql.to_string());
                }
            }),
        )
        .unwrap();
        f(c);
        c.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
        seen.lock().unwrap().clone()
    }

    /// The one statement in `run` that contains `marker`.
    fn only<'a>(run: &'a [String], marker: &str) -> &'a str {
        let hits: Vec<&String> = run.iter().filter(|s| s.contains(marker)).collect();
        assert_eq!(hits.len(), 1, "{marker:?} in {run:#?}");
        hits[0]
    }

    /// `sql` searches `memory_scope_norm`, and without that index it falls back to a scan (#475).
    fn assert_uses_scope_index(c: &Connection, what: &str, sql: &str) -> Result<()> {
        let with = plan(c, sql)?;
        c.execute_batch("SAVEPOINT eqp; DROP INDEX memory_scope_norm;")?;
        let without = plan(c, sql);
        c.execute_batch("ROLLBACK TO eqp; RELEASE eqp;")?;
        let without = without?;
        eprintln!(
            "#475 {what}\n  without memory_scope_norm: {without}\n  with memory_scope_norm:    {with}"
        );
        assert!(
            with.contains("SEARCH m USING INDEX memory_scope_norm")
                || with.contains("SEARCH m USING COVERING INDEX memory_scope_norm"),
            "{what}: {with}"
        );
        assert!(!with.contains("SCAN m"), "{what}: {with}");
        assert!(!without.contains("memory_scope_norm"), "{what}: {without}");
        Ok(())
    }

    #[test]
    fn scope_candidates_search_the_normalized_scope_index() -> Result<()> {
        let (_dir, mut c) = db()?;
        let run = statements(&mut c, |c| {
            crate::candidates(c, Some(" Proj "), &[]).unwrap();
        });
        let sql = only(&run, "LEFT JOIN chunks c ON c.source_id=s.id");
        assert_uses_scope_index(&c, "candidates", sql)?;
        // A call without a scope still lists every scope.
        let all = crate::candidates(&c, None, &[])?;
        let any = ids(&c, &live_where(ScopeFilter::Any), &Sql::Null)?;
        assert_eq!(all, any.into_iter().collect());
        Ok(())
    }

    #[test]
    fn scope_near_duplicate_lookup_searches_the_normalized_scope_index() -> Result<()> {
        let (_dir, mut c) = db()?;
        let run = statements(&mut c, |c| {
            let item = json!([{"kind": "fact", "scope": "proj", "observed_at": "2026-12-06",
                "text": "The daemon listens on port 4100."}]);
            let report = remember(c, &item, &[], "mcp").unwrap();
            assert_eq!(
                report["deduplicated"][0]["reason"], "near_duplicate",
                "{report}"
            );
        });
        assert_uses_scope_index(&c, "near-duplicate lookup", only(&run, "m.kind=?2"))?;
        Ok(())
    }

    #[test]
    fn recall_scope_queries_search_the_normalized_scope_index() -> Result<()> {
        let (_dir, mut c) = db()?;
        let run = statements(&mut c, |c| {
            crate::recall(c, "daemon port", Some("proj"), 5, &[], &[]).unwrap();
        });
        // One statement over the in-scope memories gives the ids, the newest date and the count (#477).
        let candidates = only(&run, "LEFT JOIN chunks c ON c.source_id=s.id");
        assert_uses_scope_index(&c, "recall candidates", candidates)?;
        assert!(
            run.iter().all(|s| !s.contains("max(m.observed_at)")),
            "{run:#?}"
        );
        Ok(())
    }

    /// Candidate ids and recall output for several scope spellings, so two copies of a file compare exactly.
    fn outcomes(c: &Connection) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for project in ["proj", " PROJ\u{3000}", "other", "global"] {
            let ids: std::collections::BTreeSet<i64> = crate::candidates(c, Some(project), &[])?
                .into_iter()
                .collect();
            out.push(json!(ids));
            let query = "legacy padded spelling daemon port";
            out.push(crate::recall(c, query, Some(project), 10, &[], &[])?);
        }
        Ok(out)
    }

    fn scope_index_count(c: &Connection) -> Result<i64> {
        Ok(c.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='memory_scope_norm'",
            [],
            |r| r.get(0),
        )?)
    }

    #[test]
    fn scope_legacy_file_reads_without_the_index_and_gains_it_once_on_write() -> Result<()> {
        let (dir, c) = db()?;
        // Older spellings (mixed case, ideographic space, tab), then no index, as in a file from before #475.
        c.execute(
            "UPDATE memories SET scope=?2 WHERE source_id=(SELECT source_id FROM chunks WHERE text=?1)",
            ["The daemon listens on port 4100.", "\u{3000}PrOj\t"],
        )?;
        c.execute_batch("DROP INDEX memory_scope_norm;")?;
        drop(c);
        let legacy = dir.path().join("mem.db");
        let copy = dir.path().join("copy.db");
        std::fs::copy(&legacy, &copy)?;

        // Read-only: opens, leaves the file as it is, and answers by scanning.
        let ro = footnote_search::store::open(&legacy, false)?;
        assert_eq!(scope_index_count(&ro)?, 0);
        let before = outcomes(&ro)?;
        drop(ro);
        // global, padded Proj and the re-spelled daemon row; not other, user, personal or the pending row.
        assert_eq!(before[0].as_array().map(Vec::len), Some(3), "{}", before[0]);

        // Read-write: builds the index once, and every answer stays the same.
        let rw = footnote_search::store::open(&legacy, true)?;
        assert_eq!(scope_index_count(&rw)?, 1);
        assert_eq!(outcomes(&rw)?, before);
        drop(rw);
        let rw = footnote_search::store::open(&legacy, true)?;
        assert_eq!(scope_index_count(&rw)?, 1);
        drop(rw);

        // Near-duplicate checks agree with and without the index on the same legacy rows.
        let item = json!([
            {"kind": "fact", "scope": "proj", "observed_at": "2026-12-06", "text": "The daemon listens on port 4100."},
            {"kind": "fact", "scope": "proj", "observed_at": "2026-12-06", "text": "Legacy rows kept their padded spelling."},
            {"kind": "fact", "scope": "other", "observed_at": "2026-12-06", "text": "The daemon listens on port 4100."}
        ]);
        let mut raw = Connection::open(&copy)?;
        assert_eq!(scope_index_count(&raw)?, 0);
        let without = remember(&mut raw, &item, &[], "mcp")?;
        let mut indexed = footnote_search::store::open(&legacy, true)?;
        let with = remember(&mut indexed, &item, &[], "mcp")?;
        assert_eq!(with["deduplicated"], without["deduplicated"]);
        assert_eq!(with["duplicates"], without["duplicates"]);
        assert_eq!(with["stored"], without["stored"]);
        let dedup = with["deduplicated"].as_array().map(Vec::len);
        assert_eq!(dedup, Some(2), "{with}");
        Ok(())
    }

    #[test]
    fn keyed_handoff_row_stays_excluded_even_without_handoff_tag() -> Result<()> {
        let (_dir, mut c) = db()?;
        let saved = crate::write::remember_in_context(
            &mut c,
            &json!([{
                "kind": "session",
                "scope": "proj",
                "observed_at": "2026-12-21",
                "text": "Private thread handoff mentions unicornword.",
                "tags": ["handoff", "unicornword"]
            }]),
            &[],
            "cli",
            Some("proj"),
            Some("wt-secret"),
        )?;
        let keyed_id = saved["stored"][0]["id"].as_i64().unwrap();
        // Simulate a corrupted/bypassed row where the `handoff` tag disappeared but `memory_handoff_context` remains.
        c.execute(
            "DELETE FROM memory_tags WHERE source_id=(SELECT source_id FROM chunks WHERE id=?1) AND tag='handoff'",
            [keyed_id],
        )?;

        assert!(
            !crate::candidates(&c, Some("proj"), &[])?.contains(&keyed_id),
            "candidates must exclude rows present in memory_handoff_context"
        );
        assert!(
            crate::active_public_memories(&c, &[keyed_id])?.is_empty(),
            "active_public_memories must exclude rows present in memory_handoff_context"
        );
        assert!(
            !crate::prompt_tags(&c, "unicornword", Some("proj"))?
                .contains(&"unicornword".to_string()),
            "prompt_tags must exclude tags from rows present in memory_handoff_context"
        );
        // Legacy DBs with memory_tags but without memory_handoff_context must keep working.
        c.execute_batch("DROP TABLE memory_handoff_context;")?;
        assert!(!crate::has_handoff_context(&c)?);
        let _ = crate::candidates(&c, Some("proj"), &[])?;
        let _ = crate::active_public_memories(&c, &[keyed_id])?;
        assert!(recall_guard_with_handoff(true, true).contains("memory_handoff_context"));
        assert!(!recall_guard(true).contains("memory_handoff_context"));
        Ok(())
    }

    #[test]
    fn keyed_handoff_context_isolates_remaining_callers_even_when_kind_or_tag_changes() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("handoff932.db"), true)?;
        let saved = crate::remember_in_context(
            &mut c,
            &json!([{
                "kind": "session",
                "scope": "proj",
                "observed_at": "2026-12-22",
                "text": "Secret branch handoff touching src/secret.rs alpha beta gamma delta.",
                "tags": ["handoff"],
                "code": ["src/secret.rs"],
            }]),
            &[],
            "cli",
            Some("proj"),
            Some("wt-secret"),
        )?;
        let keyed_id = saved["stored"][0]["id"].as_i64().unwrap();
        let src_id: i64 = c.query_row(
            "SELECT source_id FROM chunks WHERE id=?1",
            [keyed_id],
            |r| r.get(0),
        )?;
        // Strip the `handoff` tag AND mutate `kind` to `fact` while keeping `memory_handoff_context`.
        c.execute(
            "DELETE FROM memory_tags WHERE source_id=?1 AND tag='handoff'",
            [src_id],
        )?;
        c.execute(
            "UPDATE memories SET kind='fact' WHERE source_id=?1",
            [src_id],
        )?;

        let anchors = vec!["src/secret.rs".to_string()];
        assert!(crate::anchored(&c, &anchors, 10)?.is_empty());
        assert!(crate::anchored_in_scope(&c, &anchors, Some("proj"), 10)?.is_empty());
        let (under_n, under_rows) = crate::anchored_under(&c, "src", Some("proj"), 10)?;
        assert_eq!(under_n, 0);
        assert!(under_rows.is_empty());
        assert!(crate::store_ops::agent_memory_source(&c, keyed_id, Some("proj")).is_err());
        assert!(!crate::agent_can_read_in_context(
            &c,
            keyed_id,
            Some("proj"),
            None
        )?);
        assert!(crate::agent_can_read_in_context(
            &c,
            keyed_id,
            Some("proj"),
            Some("wt-secret")
        )?);
        let (pack, _) = crate::context_pack(
            &c,
            Some("proj"),
            4000,
            10,
            "2026-12-01",
            "2026-12-22",
            crate::PackMode::Full,
        )?;
        let pack_ids: Vec<i64> = pack["memories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_i64())
            .collect();
        assert!(!pack_ids.contains(&keyed_id));

        // Near-duplicate check in `remember` (origin=mcp) must NOT deduplicate against keyed row.
        let dup_probe = crate::remember_in_context(
            &mut c,
            &json!([{
                "kind": "fact",
                "scope": "proj",
                "observed_at": "2026-12-22",
                "text": "Secret branch handoff touching src/secret.rs alpha beta gamma delta.",
            }]),
            &[],
            "mcp",
            Some("proj"),
            None,
        )?;
        assert_eq!(dup_probe["duplicates"].as_u64().unwrap(), 0);
        assert_eq!(dup_probe["stored"].as_array().unwrap().len(), 1);

        // Rescope must keep the keyed row's `memory_handoff_context` in its path even with kind='fact'.
        crate::rescope(&mut c, "proj", "proj2")?;
        let new_path: String =
            c.query_row("SELECT path FROM sources WHERE id=?1", [src_id], |r| {
                r.get(0)
            })?;
        let expected_path = crate::store_ops::scoped_path(
            "proj2",
            "fact",
            "Secret branch handoff touching src/secret.rs alpha beta gamma delta.",
            Some("wt-secret"),
        );
        assert_eq!(new_path, expected_path);

        // Legacy DB without `memory_handoff_context` must keep working across all callers.
        c.execute_batch("DROP TABLE memory_handoff_context;")?;
        assert!(!crate::has_handoff_context(&c)?);
        let _ = crate::anchored(&c, &anchors, 10)?;
        let _ = crate::anchored_in_scope(&c, &anchors, Some("proj2"), 10)?;
        let _ = crate::anchored_under(&c, "src", Some("proj2"), 10)?;
        let _ = crate::store_ops::agent_memory_source(&c, keyed_id, Some("proj2"))?;
        let _ = crate::agent_can_read_in_context(&c, keyed_id, Some("proj2"), None)?;
        let _ = crate::context_pack(
            &c,
            Some("proj2"),
            4000,
            10,
            "2026-12-01",
            "2026-12-22",
            crate::PackMode::Full,
        )?;
        Ok(())
    }
}
