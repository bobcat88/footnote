//! Benchmarks and equivalence tests for anchored recall (#655).

use std::time::Instant;

use rusqlite::{Connection, params};
use serde_json::Value;

use crate::write::remember;
use crate::{
    MEMORY_SCOPE, Result, ScopeFilter, anchor, anchored, anchored_in_scope, json, live_where,
    normalize_scope,
};

fn build_synthetic_corpus(n: usize) -> Result<(tempfile::TempDir, Connection)> {
    let dir = tempfile::tempdir()?;
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
    // Seed one memory via `remember` so all optional memory tables (`memory_anchors`, `memory_tags`, etc.) exist.
    remember(
        &mut c,
        &json!([{"kind": "fact", "scope": "proj-alpha", "observed_at": "2026-12-01", "text": "seed `bench_anchor_0`"}]),
        &[],
        "cli",
    )?;

    let tx = c.transaction()?;
    {
        let mut ins_src = tx.prepare(
            "INSERT INTO sources(root, path, sha256, revision, status, extractor)
             VALUES ('memory', ?1, ?2, 1, 'indexed', 'memory')",
        )?;
        let mut ins_mem = tx.prepare(
            "INSERT INTO memories(source_id, kind, scope, observed_at) VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut ins_chk = tx
            .prepare("INSERT INTO chunks(source_id, heading, line, text) VALUES (?1, '', 1, ?2)")?;
        let mut ins_anc =
            tx.prepare("INSERT OR IGNORE INTO memory_anchors(source_id, anchor) VALUES (?1, ?2)")?;

        for i in 1..n {
            let scope = match i % 5 {
                0 | 1 => "proj-alpha",
                2 => "global",
                3 => "proj-beta",
                _ => "personal",
            };
            let kind = if i % 4 == 0 { "fix" } else { "fact" };
            let day = (i % 28) + 1;
            let month = (i % 12) + 1;
            let observed_at = format!("2026-{month:02}-{day:02}");
            let path = format!("memory://synthetic/{i}");
            let sha = format!("sha-{i:08x}");
            ins_src.execute(params![path, sha])?;
            let sid = tx.last_insert_rowid();
            ins_mem.execute(params![sid, kind, scope, observed_at])?;
            let text = format!("Synthetic memory {i} about src/mod_{}.rs", i % 200);
            ins_chk.execute(params![sid, text])?;

            let a1 = format!("src/mod_{}.rs", i % 200);
            let a2 = format!("sym_{}", i % 500);
            ins_anc.execute(params![sid, a1])?;
            ins_anc.execute(params![sid, a2])?;

            // Distribute 100 benchmark target anchors across ~20 rows per anchor (mixed scopes).
            if i % 5 == 0 || i < 2000 {
                let target = format!("bench_anchor_{}", i % 100);
                ins_anc.execute(params![sid, target])?;
            }
        }
    }
    tx.commit()?;
    Ok((dir, c))
}

fn explain_plan(c: &Connection, sql: &str, bind_count: usize) -> Result<Vec<String>> {
    let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let rows = match bind_count {
        2 => stmt
            .query_map(params!["[\"bench_anchor_0\"]", 20_i64], |r| {
                Ok(format!(
                    "id={} parent={} detail={}",
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(3)?
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        _ => stmt
            .query_map(params!["proj-alpha", "[\"bench_anchor_0\"]", 20_i64], |r| {
                Ok(format!(
                    "id={} parent={} detail={}",
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(3)?
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    Ok(rows)
}

fn percentile_us(sorted: &[u128], p: usize) -> u128 {
    let idx = ((sorted.len() - 1) * p) / 100;
    sorted[idx]
}

fn verify_scope_isolation(hits: &[Value], expected_project: &str) {
    for h in hits {
        let sc = h["scope"].as_str().expect("scope must be string");
        assert!(
            sc == expected_project || sc == "global",
            "scope leakage detected: got `{sc}` for project `{expected_project}`"
        );
    }
}

#[test]
#[ignore]
fn bench_anchored_lookup() -> Result<()> {
    if std::env::var("FOOTNOTE_RUN_BENCHES").ok().as_deref() != Some("1") {
        return Ok(());
    }

    let anchor_counts = [1usize, 5, 25, 100];
    let corpus_sizes = [1_000usize, 100_000];
    let warmups = 5usize;
    let runs = 40usize;

    for &corpus_size in &corpus_sizes {
        let t_build = Instant::now();
        let (_dir, c) = build_synthetic_corpus(corpus_size)?;
        eprintln!(
            "\n=== Corpus: {corpus_size} memories (built in {:.2}s) ===",
            t_build.elapsed().as_secs_f64()
        );

        let batch_sql = format!(
            "SELECT DISTINCT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
             FROM memory_anchors a
             JOIN sources s ON s.id=a.source_id
             JOIN memories m ON m.source_id=s.id
             JOIN chunks ch ON ch.source_id=s.id
             WHERE {}
               AND a.anchor IN (SELECT value FROM json_each(?2))
             ORDER BY CASE WHEN m.kind='fix' THEN 0 ELSE 1 END, m.observed_at DESC, ch.id DESC
             LIMIT ?3",
            live_where(ScopeFilter::GlobalOrOptional("?1"))
        );
        eprintln!("EXPLAIN QUERY PLAN (batch json_each + DISTINCT):");
        for line in explain_plan(&c, &batch_sql, 3)? {
            eprintln!("  {line}");
        }

        let single_sql = format!(
            "SELECT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
             FROM memory_anchors a
             JOIN sources s ON s.id=a.source_id
             JOIN memories m ON m.source_id=s.id
             JOIN chunks ch ON ch.source_id=s.id
             WHERE {}
               AND a.anchor = ?2
             ORDER BY CASE WHEN m.kind='fix' THEN 0 ELSE 1 END, m.observed_at DESC, ch.id DESC
             LIMIT ?3",
            live_where(ScopeFilter::GlobalOrOptional("?1"))
        );
        eprintln!("EXPLAIN QUERY PLAN (single-anchor = ?2 without DISTINCT):");
        for line in explain_plan(&c, &single_sql, 3)? {
            eprintln!("  {line}");
        }

        eprintln!(
            "{:<10} {:>10} {:>10} {:>10} {:>8}",
            "anchors", "p50_us", "p95_us", "max_us", "hits"
        );
        for &k in &anchor_counts {
            let anchors: Vec<String> = (0..k).map(|i| format!("bench_anchor_{i}")).collect();
            for _ in 0..warmups {
                let hits = anchored_in_scope(&c, &anchors, Some("proj-alpha"), 20)?;
                verify_scope_isolation(&hits, "proj-alpha");
            }
            let mut times = Vec::with_capacity(runs);
            let mut hit_count = 0usize;
            for _ in 0..runs {
                let t0 = Instant::now();
                let hits = anchored_in_scope(&c, &anchors, Some("proj-alpha"), 20)?;
                times.push(t0.elapsed().as_micros());
                hit_count = hits.len();
            }
            times.sort_unstable();
            let p50 = percentile_us(&times, 50);
            let p95 = percentile_us(&times, 95);
            let max = *times.last().unwrap();
            eprintln!("{k:<10} {p50:>10} {p95:>10} {max:>10} {hit_count:>8}");
        }

        // Also measure unscoped `anchored()` for 1 vs 25 anchors.
        eprintln!("unscoped `anchored()` (1 vs 25):");
        for &k in &[1usize, 25] {
            let anchors: Vec<String> = (0..k).map(|i| format!("bench_anchor_{i}")).collect();
            for _ in 0..warmups {
                let _ = anchored(&c, &anchors, 20)?;
            }
            let mut times = Vec::with_capacity(runs);
            let mut hit_count = 0usize;
            for _ in 0..runs {
                let t0 = Instant::now();
                let hits = anchored(&c, &anchors, 20)?;
                times.push(t0.elapsed().as_micros());
                hit_count = hits.len();
            }
            times.sort_unstable();
            eprintln!(
                "  k={k:<3} p50={}us p95={}us max={}us hits={hit_count}",
                percentile_us(&times, 50),
                percentile_us(&times, 95),
                times.last().unwrap()
            );
        }
    }

    Ok(())
}

fn reference_anchored_in_scope(
    c: &Connection,
    anchors: &[String],
    project: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>> {
    if anchors.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let mut normalized: Vec<String> = anchors.iter().filter_map(|a| anchor(a)).collect();
    normalized.sort_unstable();
    normalized.dedup();
    if normalized.is_empty() {
        return Ok(vec![]);
    }
    let mut s = c.prepare(&format!(
        "SELECT DISTINCT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
         FROM memory_anchors a
         JOIN sources s ON s.id=a.source_id
         JOIN memories m ON m.source_id=s.id
         JOIN chunks ch ON ch.source_id=s.id
         WHERE {}
           AND a.anchor IN (SELECT value FROM json_each(?2))
         ORDER BY CASE WHEN m.kind='fix' THEN 0 ELSE 1 END, m.observed_at DESC, ch.id DESC
         LIMIT ?3",
        live_where(ScopeFilter::GlobalOrOptional("?1"))
    ))?;
    let rows = s
        .query_map(
            params![
                project.map(normalize_scope),
                serde_json::to_string(&normalized)?,
                limit as i64
            ],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let row_ids: Vec<i64> = rows.iter().map(|(id, ..)| *id).collect();
    let hydrated = crate::Hydrated::load(c, &row_ids)?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, sc, date, text)| {
            let mut v = hydrated.entry(id, &kind, &sc, &date, json!(text));
            v["match"] = json!("anchor");
            v
        })
        .collect())
}

fn reference_anchored(c: &Connection, anchors: &[String], limit: usize) -> Result<Vec<Value>> {
    if anchors.is_empty() {
        return Ok(vec![]);
    }
    let mut s = c.prepare(&format!(
        "SELECT DISTINCT ch.id, ch.text, m.observed_at FROM memory_anchors a JOIN sources s ON s.id=a.source_id
         JOIN memories m ON m.source_id=s.id JOIN chunks ch ON ch.source_id=s.id
         WHERE {} AND a.anchor IN (SELECT value FROM json_each(?1))
         ORDER BY m.observed_at DESC, ch.id DESC LIMIT ?2",
        live_where(ScopeFilter::Any)
    ))?;
    let rows = s.query_map(
        params![serde_json::to_string(anchors)?, limit as i64],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "text": r.get::<_, String>(1)?,
                "observed_at": r.get::<_, String>(2)?,
            }))
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[test]
fn single_anchor_fast_path_matches_reference_and_isolates_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
    let saved = remember(
        &mut c,
        &json!([
            {"kind": "fact", "scope": "proj-alpha", "observed_at": "2026-12-10", "text": "Newer fact on `src/lib.rs`", "tags": ["arch"]},
            {"kind": "fix", "scope": "proj-alpha", "observed_at": "2026-12-01", "text": "Older fix on `src/lib.rs`", "tags": ["gotcha"]},
            {"kind": "fix", "scope": "global", "observed_at": "2026-12-05", "text": "Global fix on `src/lib.rs`"},
            {"kind": "fact", "scope": "proj-beta", "observed_at": "2026-12-12", "text": "Other project on `src/lib.rs`"},
            {"kind": "fact", "scope": "personal", "observed_at": "2026-12-12", "text": "Personal secret on `src/lib.rs`"},
            {"kind": "fact", "scope": "proj-alpha", "observed_at": "2026-12-11", "text": "Retired note on `src/lib.rs`"}
        ]),
        &[],
        "cli",
    )?;
    let retired_chunk_id = saved["stored"][5]["id"].as_i64().unwrap();
    crate::forget(&mut c, retired_chunk_id)?;

    let single = vec!["src/lib.rs".to_string()];
    let normalized_single = vec!["./src/lib.rs".to_string(), "src\\lib.rs".to_string()];
    let multi = vec!["src/lib.rs".to_string(), "other_sym".to_string()];

    for project in [Some("proj-alpha"), Some("PROj-ALPHA"), None] {
        for limit in [1usize, 2, 10] {
            for query in [&single, &normalized_single, &multi] {
                let got = anchored_in_scope(&c, query, project, limit)?;
                let expected = reference_anchored_in_scope(&c, query, project, limit)?;
                assert_eq!(
                    got, expected,
                    "mismatch for project={project:?} limit={limit} query={query:?}"
                );
                if let Some(p) = project {
                    verify_scope_isolation(&got, &normalize_scope(p));
                }
                for row in &got {
                    assert_ne!(row["scope"], "personal", "personal scope leaked");
                }
            }
        }
    }

    // Verify fix-first ordering on `proj-alpha` with limit=10: two fixes first, then newer fact.
    let alpha_hits = anchored_in_scope(&c, &single, Some("proj-alpha"), 10)?;
    assert_eq!(alpha_hits.len(), 3);
    assert_eq!(alpha_hits[0]["kind"], "fix");
    assert_eq!(alpha_hits[1]["kind"], "fix");
    assert_eq!(alpha_hits[2]["kind"], "fact");

    // Verify `anchored()` equivalence for 1 and >1 anchors.
    for limit in [0usize, 1, 2, 10] {
        for query in [&single, &multi] {
            assert_eq!(
                anchored(&c, query, limit)?,
                reference_anchored(&c, query, limit)?,
                "anchored() mismatch for limit={limit} query={query:?}"
            );
        }
    }

    // Invalid / empty anchors and limit=0 return empty.
    assert!(
        anchored_in_scope(&c, &["".into(), "bad\nline".into()], Some("proj-alpha"), 10)?.is_empty()
    );
    assert!(anchored_in_scope(&c, &single, Some("proj-alpha"), 0)?.is_empty());
    Ok(())
}
