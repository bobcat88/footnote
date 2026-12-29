//! Memory health check (#312): retire handoffs and session notes past their lifetime, without a new memory being saved.
//!
//! Lifetimes come from `memory.handoff_ttl_hours` and `memory.session_ttl_days` (`footnote_core::config::MemoryTtl`), the one
//! definition shared with `memory-clean`. Retired means the source status changes and the text leaves recall; the row stays as
//! history and `restore` brings it back. Global and personal memories are never retired here, and only `session` memories are
//! looked at.
//!
//! Time rule for handoffs: a handoff's age starts at the earlier of the moment it was saved (`memory_saved_at`, unix seconds,
//! written by `remember`) and the end of its `observed_at` day (UTC), except that a saved time more than a day past that end
//! (a backdated row) is ignored, since `observed_at` is the user's local date and a save west of UTC lands after the UTC
//! end of the day (#1115). `observed_at` itself is a date (YYYY-MM-DD), so a
//! handoff saved before this table existed counts as saved at the end of that day: it is never retired earlier than its
//! lifetime, at most one day later. A handoff is expired when its age is strictly more than the lifetime (48 h kept, 48 h and
//! a second retired). Session notes keep the day rule: expired when `observed_at` is older than the lifetime in days.
use super::{
    Connection, MEMORY_SCOPE, PUBLIC_MEMORY, Result, Value, end_of_day, has_table, has_tags, json,
    normalize_scope, parse_days, retire,
};
pub use footnote_core::config::MemoryTtl;

/// Created on first write, like `memory_tags`: older databases need no migration and fall back to the date rule.
pub(crate) const SAVED_AT: &str = "CREATE TABLE IF NOT EXISTS memory_saved_at(source_id INTEGER PRIMARY KEY REFERENCES sources(id),saved_at INTEGER NOT NULL)";

const DAY: i64 = 86_400;

/// Whether a handoff is past `ttl_hours` at `now`; see the module's time rule. An unreadable date is never expired.
#[must_use]
pub fn handoff_expired(observed_at: &str, saved_at: Option<i64>, ttl_hours: u64, now: i64) -> bool {
    let Some(eod) = end_of_day(observed_at) else {
        return false;
    };
    // `observed_at` is the user's local date, so a save west of UTC lands after the UTC end of that day: trust a saved time
    // up to a day past it. Anything later is a backdated row and falls back to the end of the day.
    let start = saved_at.map_or(eod, |s| if s <= eod.saturating_add(DAY) { s } else { eod });
    let ttl = i64::try_from(ttl_hours)
        .unwrap_or(i64::MAX / 3600)
        .saturating_mul(3600);
    now.saturating_sub(start) > ttl
}

/// Whether a session note is past `ttl_days` at `now` (a day count: its date is older than the cutoff date).
#[must_use]
pub fn session_expired(observed_at: &str, ttl_days: u64, now: i64) -> bool {
    let Some(day) = parse_days(observed_at) else {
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

/// `CROSS JOIN` keeps `memories` outer, so SQLite reads the few session rows instead of every indexed source.
fn expired_sql(saved: &str, handoff: &str, scope_clause: &str) -> String {
    format!(
        "SELECT s.id, ch.id, {MEMORY_SCOPE}, m.observed_at, {saved}, {handoff}
         FROM memories m CROSS JOIN sources s ON s.id=m.source_id CROSS JOIN chunks ch ON ch.source_id=s.id
         WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE} NOT IN ('global','user') AND m.kind='session'
           {scope_clause}
         ORDER BY ch.id"
    )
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
    let scope_clause = match scope_norm.as_deref() {
        Some("global") => format!("AND ({MEMORY_SCOPE}=?1 OR {MEMORY_SCOPE}='user')"),
        Some(_) => format!("AND {MEMORY_SCOPE}=?1"),
        None => String::new(),
    };
    let mut stmt = c.prepare(&expired_sql(saved, handoff, &scope_clause))?;
    let map_row = |r: &rusqlite::Row<'_>| {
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
    };
    let rows = if let Some(ref s) = scope_norm {
        stmt.query_map([s.as_str()], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map([], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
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
/// The first read takes no lock: a run that finds nothing past its lifetime never waits for a writer or blocks one.
///
/// Returns `{dry_run, handoff_ttl_hours, session_ttl_days, handoffs, sessions, retired | would_retire: [...]}`.
pub fn memory_health(
    c: &mut Connection,
    ttl: &MemoryTtl,
    now: i64,
    dry_run: bool,
) -> Result<Value> {
    let found = expired_sessions(c, None, ttl, now)?;
    let found = if dry_run || found.is_empty() {
        found
    } else {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::metadata::ensure_candidate_generation(&tx)?;
        // Read again under the write lock: another process may have retired or restored some since.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn session_plan(c: &Connection) -> Result<Vec<String>> {
        Ok(c.prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            expired_sql("NULL", "0", "")
        ))?
        .query_map([], |r| r.get(3))?
        .collect::<rusqlite::Result<_>>()?)
    }

    #[test]
    fn expiry_check_reads_session_rows_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mem.db");
        let c = footnote_search::store::open(&path, true)?;
        for i in 0..2_000 {
            c.execute("INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('m',?1,?1,1,'indexed','memory-v1')", [format!("memory:{i}")])?;
            let kind = if i % 25 == 0 { "session" } else { "fact" };
            c.execute(
                "INSERT INTO memories VALUES(?1,?2,'proj','2020-01-01',NULL,NULL)",
                rusqlite::params![c.last_insert_rowid(), kind],
            )?;
        }
        for analyzed in [false, true] {
            if analyzed {
                c.execute_batch("ANALYZE")?;
            }
            let plan = session_plan(&c)?;
            eprintln!("analyzed={analyzed} {plan:#?}");
            assert!(plan[0].contains("memory_sessions_by_obs"), "{plan:?}");
        }
        // A file from before the index still answers read-only, and gains it on the next writable open.
        c.execute_batch(
            "DROP INDEX memory_sessions_by_obs; DROP INDEX memory_scope_norm_kind_obs",
        )?;
        drop(c);
        let ro = footnote_search::store::open(&path, false)?;
        assert!(expired_sessions(&ro, None, &MemoryTtl::default(), 1_800_000_000)?.is_empty());
        drop(ro);
        let rw = footnote_search::store::open(&path, true)?;
        assert!(session_plan(&rw)?[0].contains("memory_sessions_by_obs"));
        Ok(())
    }

    #[test]
    fn a_check_with_nothing_to_retire_takes_no_write_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mem.db");
        let mut c = footnote_search::store::open(&path, true)?;
        let writer = footnote_search::store::open(&path, true)?;
        let item = json!([{"kind": "session", "scope": "proj", "text": "a note", "observed_at": "2026-12-03"}]);
        crate::remember(&mut c, &item, &[], "cli")?;
        c.busy_timeout(std::time::Duration::ZERO)?;
        let saved = end_of_day("2026-12-03").unwrap();
        writer.execute_batch("BEGIN IMMEDIATE")?;
        let report = memory_health(&mut c, &MemoryTtl::default(), saved, false)?;
        assert_eq!(report["retired"], json!([]));
        assert_eq!(report["dry_run"], false);
        // With something to retire it needs the lock, and says so instead of skipping.
        let later = saved + 400 * DAY;
        assert!(memory_health(&mut c, &MemoryTtl::default(), later, false).is_err());
        writer.execute_batch("ROLLBACK")?;
        let report = memory_health(&mut c, &MemoryTtl::default(), later, false)?;
        assert_eq!(report["sessions"], 1, "{report}");
        Ok(())
    }

    #[test]
    fn legacy_user_scope_sessions_are_never_retired() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mem.db");
        let mut c = footnote_search::store::open(&path, true)?;
        let item = json!([
            {"kind": "session", "scope": "proj", "text": "project session", "observed_at": "2020-01-01"},
        ]);
        let stored = crate::remember(&mut c, &item, &[], "cli")?;
        let proj_id = stored["stored"].as_array().unwrap()[0]["id"]
            .as_i64()
            .unwrap();
        // Legacy rows could carry raw scope = 'global' or 'user' before current write guards.
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('m','memory:legacy-global','legacy-global',1,'indexed','memory-v1')",
            [],
        )?;
        let global_src = c.last_insert_rowid();
        c.execute(
            "INSERT INTO memories VALUES(?1,'session','global','2020-01-01',NULL,NULL)",
            [global_src],
        )?;
        c.execute(
            "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,'',NULL,1,'legacy global session','')",
            [global_src],
        )?;
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('m','memory:legacy-user','legacy-user',1,'indexed','memory-v1')",
            [],
        )?;
        let legacy_src = c.last_insert_rowid();
        c.execute(
            "INSERT INTO memories VALUES(?1,'session','user','2020-01-01',NULL,NULL)",
            [legacy_src],
        )?;
        c.execute(
            "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,'',NULL,1,'legacy user session','')",
            [legacy_src],
        )?;
        let later = end_of_day("2026-12-03").unwrap();
        assert!(expired_sessions(&c, Some("global"), &MemoryTtl::default(), later)?.is_empty());
        assert!(expired_sessions(&c, Some("user"), &MemoryTtl::default(), later)?.is_empty());
        let report = memory_health(&mut c, &MemoryTtl::default(), later, false)?;
        assert_eq!(report["sessions"], 1, "{report}");
        assert_eq!(report["retired"][0]["id"], proj_id);
        let legacy_status: String = c.query_row(
            "SELECT status FROM sources WHERE id=?1",
            [legacy_src],
            |r| r.get(0),
        )?;
        assert_eq!(legacy_status, "indexed");
        let global_status: String = c.query_row(
            "SELECT status FROM sources WHERE id=?1",
            [global_src],
            |r| r.get(0),
        )?;
        assert_eq!(global_status, "indexed");
        Ok(())
    }
}
