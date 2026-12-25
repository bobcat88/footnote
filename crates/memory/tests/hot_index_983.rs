//! #983: the memory hot columnar index must change no answer, only how fast it comes.
//!
//! Every read below runs twice: on a connection whose database has a resident hot index, and on an oracle connection
//! held inside a transaction, which is never eligible for the index and so always reads SQLite. The two must agree,
//! including right after another connection changed `memory_anchors`, `memory_handoff_context` or `memory_origin`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;

use footnote_memory::relations::{
    NewRelation, RelationKind, RelationMode, RelationRecallConfig, add_relation,
    recall_with_relations,
};
use footnote_memory::{
    ActivationConfig, PackMode, PprParams, Spread, anchored_in_scope,
    anchored_in_scope_with_anchor, candidate_pool, clear_candidate_cache, hot_index_hits,
    hot_index_resident, prompt_tags, recall, recall_with_config, remember, startup_pack,
    warm_hot_index,
};
use footnote_search::store;
use rusqlite::Connection;
use serde_json::{Value, json};

fn seed(path: &Path) -> Connection {
    let mut c = store::open(path, true).expect("open rw");
    let items = json!([
        {"kind":"fact","scope":"proj","observed_at":"2026-12-01","text":"The daemon in src/daemon.rs reuses one tokio runtime.","tags":["rust","daemon"],"session":"s1","code":["src/daemon.rs"]},
        {"kind":"fix","scope":"proj","observed_at":"2026-12-03","text":"Fix the lock timeout in src/store.rs by opening the daemon database read-only.","tags":["rust","locked"],"session":"s1","code":["src/store.rs","open_probe"]},
        {"kind":"preference","scope":"global","observed_at":"2026-11-20","text":"Prefer small commits for every daemon change.","tags":["binding","t3-code"]},
        {"kind":"fact","scope":"other","observed_at":"2026-12-02","text":"Other project uses Postgres in src/daemon.rs.","tags":["sql"],"code":["src/daemon.rs"]},
        {"kind":"fact","scope":"personal","observed_at":"2026-12-02","text":"Personal dentist note about the daemon.","tags":["health"]},
        {"kind":"session","scope":"proj","observed_at":"2026-12-04","text":"Handoff: continue the hot index work on the daemon.","tags":["handoff"],"session":"s2"},
        {"kind":"fix","scope":"global","observed_at":"2026-12-05","text":"Global fix for the cargo lock in src/store.rs when the daemon runs.","tags":["cargo"],"session":"s1","code":["src/store.rs"]},
        {"kind":"fact","scope":"proj","observed_at":"2026-12-06","text":"Untagged project fact about daemon caching."},
        {"kind":"fact","scope":"proj","observed_at":"2026-12-07","text":"Release builds of the daemon strip symbols.","tags":["daemon","cargo"],"session":"s3"},
        {"kind":"fact","scope":"proj","observed_at":"2026-12-08","text":"The daemon idle timer drops caches after thirty minutes.","tags":["rust","daemon"],"session":"s3"},
        {"kind":"fact","scope":"proj","observed_at":"2026-12-09","text":"A rust daemon test caches the lock timeout.","tags":["rust"],"session":"s3"}
    ]);
    remember(&mut c, &items, &[], "cli").expect("remember");
    c.execute_batch(
        "UPDATE memory_origin SET origin='mcp' WHERE source_id=(SELECT source_id FROM chunks WHERE text LIKE 'Release builds%');",
    )
    .expect("origin");
    c
}

fn source_of(c: &Connection, like: &str) -> i64 {
    c.query_row(
        "SELECT source_id FROM chunks WHERE text LIKE ?1",
        [format!("{like}%")],
        |r| r.get(0),
    )
    .expect("source")
}

fn add_edges(c: &Connection) {
    for (from, to, kind) in [
        (
            "Fix the lock timeout",
            "The daemon in src",
            RelationKind::Rationale,
        ),
        (
            "The daemon idle timer",
            "Release builds",
            RelationKind::Exception,
        ),
    ] {
        add_relation(
            c,
            &NewRelation {
                from_source_id: source_of(c, from),
                to_source_id: source_of(c, to),
                relation: kind,
                observed_at: "2026-12-10".into(),
                source_origin: "test".into(),
                evidence_note: Some("because".into()),
            },
        )
        .expect("relation");
    }
}

/// A copy of `c` as it is now, read through a transaction so no hot index can ever serve it.
fn oracle(c: &Connection, dir: &Path, n: usize) -> Connection {
    let path = dir.join(format!("oracle-{n}.db"));
    c.execute("VACUUM INTO ?1", [path.to_str().expect("utf8 path")])
        .expect("vacuum into");
    let o = store::open(&path, false).expect("open oracle");
    o.execute_batch("BEGIN").expect("begin");
    o
}

fn view(c: &Connection) -> Vec<Value> {
    let mut out = Vec::new();
    let rust = ["rust".to_owned()];
    let push = ActivationConfig {
        spread: Spread::ForwardPush(PprParams::DEFAULT),
        ..ActivationConfig::DEFAULT
    };
    for query in [
        "daemon runtime tokio",
        "lock timeout store",
        "daemon caching",
        "postgres",
        "cargo lock daemon",
        "daemon",
    ] {
        for tags in [&[][..], &rust[..]] {
            out.push(recall(c, query, Some("proj"), 6, &[], tags).expect("recall"));
        }
        out.push(recall(c, query, Some("other"), 6, &[], &[]).expect("recall other"));
        out.push(recall_with_config(c, query, Some("proj"), 6, &[], &[], push).expect("push"));
    }
    for tags in [
        &[][..],
        &rust[..],
        &["sql".to_owned(), "cargo".to_owned()][..],
    ] {
        for scope in [Some("proj"), Some("other"), None] {
            let pool = candidate_pool(c, scope, tags).expect("pool");
            let mut ids: Vec<i64> = pool.ids.into_iter().collect();
            ids.sort_unstable();
            out.push(json!({"ids": ids, "newest": pool.newest, "memories": pool.memories}));
        }
    }
    let many_words: String =
        (0..140).map(|i| format!("word{i} ")).collect::<String>() + "rust daemon sql";
    for prompt in [
        "the rust daemon and the sql cargo t3 code binding handoff",
        "nothing relevant here at all",
        many_words.as_str(),
    ] {
        for scope in [Some("proj"), Some("other"), None] {
            out.push(json!(prompt_tags(c, prompt, scope).expect("prompt tags")));
        }
    }
    let one = vec!["src/store.rs".to_owned()];
    let many = vec![
        "src/store.rs".to_owned(),
        "src/daemon.rs".to_owned(),
        "open_probe".to_owned(),
    ];
    for anchors in [&one, &many] {
        for scope in [Some("proj"), Some("other"), None] {
            for limit in [1usize, 10] {
                out.push(json!(
                    anchored_in_scope(c, anchors, scope, limit).expect("anchored")
                ));
                out.push(json!(
                    anchored_in_scope_with_anchor(c, anchors, scope, limit).expect("with anchor")
                ));
            }
        }
    }
    for mode in [PackMode::Compact, PackMode::Full, PackMode::Binding] {
        let (pack, handoff) =
            startup_pack(c, Some("proj"), 4000, 20, "2026-11-01", "2026-12-31", mode)
                .expect("pack");
        out.push(json!({"pack": pack, "handoff": handoff}));
    }
    let rel = recall_with_relations(
        c,
        "daemon lock timeout",
        Some("proj"),
        6,
        &[],
        &[],
        RelationMode::OneHopTyped,
        &RelationRecallConfig::DEFAULT,
    )
    .expect("relations");
    out.push(rel.to_json());
    out
}

fn assert_same(label: &str, got: &[Value], want: &[Value]) {
    assert_eq!(got.len(), want.len(), "{label}: number of reads");
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert_eq!(
            g, w,
            "{label}: read #{i} differs between the hot index and SQLite"
        );
    }
}

#[test]
fn reads_are_identical_with_and_without_the_hot_index() {
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let rw = seed(&dir.path().join("mem.db"));
    add_edges(&rw);
    let want = view(&oracle(&rw, dir.path(), 0));
    assert!(want.iter().any(|v| !v.is_null()));

    let reader = store::open(&dir.path().join("mem.db"), false).expect("open ro");
    assert!(
        !hot_index_resident(&reader),
        "nothing is resident before the first warm-up"
    );
    assert!(warm_hot_index(&reader));
    assert!(hot_index_resident(&reader));
    let hits = hot_index_hits();
    assert_same("warm", &view(&reader), &want);
    assert!(
        hot_index_hits() >= hits + 50,
        "the reads were served by the snapshot"
    );
    // The writer's own connection sees the same, whichever side of a repeated-recall warm-up it is on.
    assert_same("writer", &view(&rw), &want);
}

#[test]
fn another_connection_changing_a_mirrored_table_is_seen_at_once() {
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let writer = seed(&dir.path().join("mem.db"));
    add_edges(&writer);
    let reader = store::open(&dir.path().join("mem.db"), false).expect("open ro");
    assert!(warm_hot_index(&reader));
    let mut previous = view(&reader);

    let daemon_source = source_of(&writer, "The daemon in src");
    let cache_source = source_of(&writer, "A rust daemon test caches");
    let steps: [(&str, String); 7] = [
        (
            "memory_anchors insert",
            format!(
                "INSERT INTO memory_anchors(source_id,anchor) VALUES({cache_source},'src/store.rs')"
            ),
        ),
        (
            "memory_anchors delete",
            format!(
                "DELETE FROM memory_anchors WHERE source_id={cache_source} AND anchor='src/store.rs'"
            ),
        ),
        (
            "memory_origin update",
            format!("UPDATE memory_origin SET origin='mcp' WHERE source_id={daemon_source}"),
        ),
        (
            "memory_handoff_context insert",
            format!(
                "INSERT INTO memory_handoff_context(source_id,context) VALUES({cache_source},'wt-a')"
            ),
        ),
        (
            "memory_handoff_context delete",
            format!("DELETE FROM memory_handoff_context WHERE source_id={cache_source}"),
        ),
        (
            "memories session update",
            format!("UPDATE memories SET session='s1' WHERE source_id={cache_source}"),
        ),
        (
            "sources status update",
            format!("UPDATE sources SET status='pending' WHERE id={cache_source}"),
        ),
    ];
    let mut changed = 0;
    for (n, (what, sql)) in steps.iter().enumerate() {
        writer.execute_batch(sql).expect(what);
        let want = view(&oracle(&writer, dir.path(), n + 1));
        // The reader's very next read: the old snapshot is never served, whatever it still holds in RAM.
        let got = view(&reader);
        assert_same(what, &got, &want);
        assert!(warm_hot_index(&reader), "{what}: rebuilds after the change");
        let hits = hot_index_hits();
        assert_same(what, &view(&reader), &want);
        assert!(
            hot_index_hits() >= hits + 50,
            "{what}: the rebuilt snapshot serves"
        );
        if got != previous {
            changed += 1;
        }
        previous = got;
    }
    assert!(
        changed >= 4,
        "the mutations must be visible to reads, saw {changed} changes"
    );
}

#[test]
fn clearing_the_candidate_cache_drops_the_hot_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    let c = seed(&dir.path().join("mem.db"));
    assert!(warm_hot_index(&c));
    assert!(hot_index_resident(&c));
    clear_candidate_cache();
    assert!(!hot_index_resident(&c));
    // Still correct, and it can come back.
    let _ = recall(&c, "daemon", Some("proj"), 3, &[], &[]).expect("recall");
    assert!(warm_hot_index(&c));
    clear_candidate_cache();
}

#[cfg(feature = "encryption")]
#[test]
fn encrypted_personal_databases_never_hold_a_hot_index() {
    let key = [0x42u8; 32];
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("personal.db");
    let mut rw = store::open_encrypted(&path, true, &key).expect("open encrypted");
    let items = json!([
        {"kind":"fact","scope":"personal","observed_at":"2026-12-01","text":"My dentist is on Rue Cler in src/daemon.rs.","tags":["health"],"code":["src/daemon.rs"]},
        {"kind":"fact","scope":"proj","observed_at":"2026-12-02","text":"Encrypted project fact about the daemon.","tags":["daemon"]},
        {"kind":"preference","scope":"global","observed_at":"2026-12-03","text":"Encrypted global preference.","tags":["binding"]}
    ]);
    remember(&mut rw, &items, &[], "cli").expect("remember");
    let ro = store::open_encrypted_existing(&path, false, &key).expect("reopen encrypted");
    for c in [&rw, &ro] {
        assert!(!warm_hot_index(c), "an explicit warm-up refuses SQLCipher");
        for _ in 0..8 {
            let _ = recall(c, "daemon", Some("proj"), 3, &[], &[]).expect("recall");
            let _ = prompt_tags(c, "the daemon and health", Some("proj")).expect("prompt tags");
            let _ = candidate_pool(c, Some("proj"), &[]).expect("pool");
            let _ = anchored_in_scope(c, &["src/daemon.rs".to_owned()], Some("proj"), 3)
                .expect("anchored");
            let _ = startup_pack(
                c,
                Some("proj"),
                2000,
                10,
                "2026-11-01",
                "2026-12-31",
                PackMode::Full,
            )
            .expect("pack");
        }
        assert!(
            !hot_index_resident(c),
            "repeated recalls never build one for an encrypted database"
        );
    }
    clear_candidate_cache();
    assert!(!hot_index_resident(&rw) && !hot_index_resident(&ro));

    // A plain database right beside it is unaffected: the boundary is the connection, not the process.
    let plain = seed(&dir.path().join("plain.db"));
    assert!(warm_hot_index(&plain));
    assert!(!hot_index_resident(&rw));
    clear_candidate_cache();
}

/// Release benchmark: `cargo test --release -p footnote-memory --test memory_crate_suite hot_index_983:: -- --ignored --nocapture`.
#[test]
#[ignore = "manual release benchmark for #983"]
fn bench_warm_recall_983() {
    use std::time::Instant;

    let n: usize = std::env::var("HOT_INDEX_BENCH_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bench.db");
    let mut rw = store::open(&path, true).expect("open rw");
    let topics = [
        "daemon", "cache", "lock", "index", "recall", "search", "embed", "sync", "store", "watch",
    ];
    let t_seed = Instant::now();
    for batch in 0..(n / 50) {
        let items: Vec<Value> = (0..50)
            .map(|j| {
                let i = batch * 50 + j;
                let topic = topics[i % topics.len()];
                let kind = ["fact", "fix", "preference", "fact"][i % 4];
                let scope = ["alpha", "beta", "global", "alpha"][i % 4];
                json!({
                    "kind": kind,
                    "scope": scope,
                    "observed_at": format!("2026-{:02}-{:02}", 1 + (i % 12), 1 + (i % 27)),
                    "text": format!("Memory {i} about the {topic} subsystem: item{} timeout handling in module{}", i % 97, i % 211),
                    "tags": [topic, format!("area{}", i % 23)],
                    "session": format!("sess{}", i / 6),
                    "code": [format!("src/mod{}.rs", i % 150)],
                })
            })
            .collect();
        remember(&mut rw, &Value::Array(items), &[], "cli").expect("seed batch");
    }
    println!(
        "seeded {n} memories in {:.1}s",
        t_seed.elapsed().as_secs_f64()
    );
    drop(rw);
    let ro = store::open(&path, false).expect("open ro");

    let run = |label: &str| -> Vec<f64> {
        let queries: Vec<(String, Vec<String>)> = (0..40)
            .map(|q| {
                (
                    format!(
                        "{} timeout item{} module{}",
                        topics[q % topics.len()],
                        q % 97,
                        q % 211
                    ),
                    vec![
                        topics[q % topics.len()].to_owned(),
                        format!("area{}", q % 23),
                    ],
                )
            })
            .collect();
        for (q, tags) in &queries {
            let _ = recall(&ro, q, Some("alpha"), 8, &[], tags).expect("warmup");
            let _ = prompt_tags(&ro, q, Some("alpha")).expect("warmup tags");
        }
        let mut samples = Vec::new();
        for round in 0..10 {
            for (q, tags) in &queries {
                let t = Instant::now();
                let r = recall(&ro, q, Some("alpha"), 8, &[], tags).expect("recall");
                let _ = prompt_tags(&ro, q, Some("alpha")).expect("tags");
                let _ = anchored_in_scope(&ro, &[format!("src/mod{}.rs", round)], Some("alpha"), 5)
                    .expect("anchored");
                samples.push(t.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(r);
            }
        }
        samples.sort_by(f64::total_cmp);
        let pick = |p: f64| samples[((samples.len() - 1) as f64 * p).round() as usize];
        println!(
            "{label}: n={n} warm recall+prompt_tags+anchored p50={:.3}ms p95={:.3}ms mean={:.3}ms",
            pick(0.5),
            pick(0.95),
            samples.iter().sum::<f64>() / samples.len() as f64
        );
        samples
    };

    footnote_memory::set_hot_index_enabled(false);
    let before = run("before (SQLite only)");
    footnote_memory::set_hot_index_enabled(true);
    let t_build = Instant::now();
    assert!(warm_hot_index(&ro), "index builds at this scale");
    println!(
        "hot index build: {:.1}ms, resident ~{:.2} MiB",
        t_build.elapsed().as_secs_f64() * 1000.0,
        footnote_memory::hot_index_bytes() as f64 / (1024.0 * 1024.0)
    );
    let after = run("after  (hot index)");
    println!(
        "speedup p50 {:.2}x",
        before[before.len() / 2] / after[after.len() / 2]
    );
}
