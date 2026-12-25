#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Instant;

use footnote_memory::candidate_pool;
use footnote_search::store;
use rusqlite::params;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn seed_scope_db(path: &std::path::Path, count: usize) -> rusqlite::Connection {
    let mut conn = store::open(path, true).expect("open rw");
    // Ensure the candidate generation table and triggers exist before bulk insert so
    // lexical::sync indexes only this single anchor row instead of the full bulk corpus.
    let anchor = serde_json::json!([{
        "kind": "fact",
        "scope": "alpha",
        "observed_at": "2026-12-01",
        "text": "bench anchor memory"
    }]);
    footnote_memory::remember(&mut conn, &anchor, &[], "cli").expect("remember anchor");
    let tx = conn.unchecked_transaction().expect("begin tx");
    {
        let mut ins_src = tx
            .prepare_cached(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory:alpha',?1,?2,1,'indexed','memory-v1')",
            )
            .expect("prep src");
        let mut ins_chunk = tx
            .prepare_cached(
                "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,'',NULL,1,?2,'')",
            )
            .expect("prep chunk");
        let mut ins_mem = tx
            .prepare_cached(
                "INSERT INTO memories(source_id,kind,scope,observed_at,session,supersedes) VALUES(?1,'fact','alpha','2026-12-01','s0',NULL)",
            )
            .expect("prep mem");
        for i in 0..count {
            let path = format!("memory:bench:{i}");
            let sha = format!("h{i}");
            let text = format!("bench memory item {i} alpha scope");
            ins_src.execute(params![path, sha]).expect("insert src");
            let source_id = tx.last_insert_rowid();
            ins_chunk
                .execute(params![source_id, text])
                .expect("insert chunk");
            ins_mem.execute(params![source_id]).expect("insert mem");
        }
    }
    tx.commit().expect("commit");
    conn
}

#[test]
#[ignore = "manual release benchmark for #781"]
fn bench_candidate_pool_clone_781() {
    let _cache = crate::cache_lock();
    let dir = tempfile::tempdir().expect("tempdir");
    let cases = [(10_000usize, 500usize), (50_000, 200), (100_000, 100)];

    println!(
        "scale,iters,warm_pool_p50_ms,warm_pool_p95_ms,warm_pool_p99_ms,direct_clone_p50_us,direct_clone_p95_us,arc_clone_p50_us,pool_len,pool_cap,est_bytes"
    );
    for (scale, iters) in cases {
        let db_path = dir.path().join(format!("pool_{scale}.db"));
        let rw = seed_scope_db(&db_path, scale);
        drop(rw);
        let ro = store::open(&db_path, false).expect("open ro");

        // Warm up cache.
        let warmed = candidate_pool(&ro, Some("alpha"), &[]).expect("warmup");
        let pool_len = warmed.ids.len();
        let pool_cap = warmed.ids.capacity();
        assert!(pool_len >= scale);

        let mut samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let p = candidate_pool(&ro, Some("alpha"), &[]).expect("warm call");
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(p.ids.len());
            samples.push(dt);
        }
        samples.sort_by(f64::total_cmp);

        // Direct HashSet<i64> clone cost (isolated from SQLite/mutex overhead).
        let mut clone_samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let p = warmed.clone();
            let dt = t0.elapsed().as_secs_f64() * 1_000_000.0;
            std::hint::black_box(p.ids.len());
            clone_samples.push(dt);
        }
        clone_samples.sort_by(f64::total_cmp);

        // Baseline comparison: cloning Arc<CandidatePool>.
        let shared = Arc::new(warmed);
        let mut arc_samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let p = Arc::clone(&shared);
            let dt = t0.elapsed().as_secs_f64() * 1_000_000.0;
            std::hint::black_box(p.ids.len());
            arc_samples.push(dt);
        }
        arc_samples.sort_by(f64::total_cmp);

        // Hashbrown bucket layout: 8 bytes/i64 + 1 control byte/slot.
        let est_bytes = pool_cap * 9;

        println!(
            "{scale},{iters},{:.4},{:.4},{:.4},{:.2},{:.2},{:.4},{pool_len},{pool_cap},{est_bytes}",
            percentile(&samples, 0.50),
            percentile(&samples, 0.95),
            percentile(&samples, 0.99),
            percentile(&clone_samples, 0.50),
            percentile(&clone_samples, 0.95),
            percentile(&arc_samples, 0.50),
        );
    }
}
