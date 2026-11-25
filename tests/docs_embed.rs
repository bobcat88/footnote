//! Keyword index first, embeddings in the background: search works before vectors exist, the state is visible, a dead worker
//! leaves a usable corpus and re-running resumes. Local fixtures only (the model is the repo's tiny minilm).
mod support;
use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

const MODEL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/artifacts/models/minilm");

fn run(state: &Path, args: &[&str]) -> Value {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn row_state(state: &Path) -> String {
    run(state, &["docs", "list"])["docs"][0]["state"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn keyword_search_first_then_background_embedding_resumes_after_a_dead_worker() {
    if !support::model("minilm") {
        return;
    }
    // Outside the system temp folder: docs registers explicitly, but keep the same layout as docs_cache.
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let notes = t.path().join("notes");
    fs::create_dir(&notes).unwrap();
    fs::write(
        notes.join("wal.md"),
        "# SQLite WAL\nReaders and writers can run concurrently using write-ahead logging.",
    )
    .unwrap();
    fs::write(
        notes.join("http.md"),
        "# HTTP\nETag conditional requests avoid downloading unchanged resources.",
    )
    .unwrap();
    let from = notes.to_str().unwrap();

    // 1. Keyword index only: returns at once, searchable, state keyword-only.
    let first = run(
        &state,
        &[
            "docs",
            "add",
            "--from",
            from,
            "--site",
            "lib",
            "--version",
            "1",
            "--no-embed",
        ],
    );
    assert_eq!(first["state"], "keyword-only", "{first}");
    let db = first["db"].as_str().unwrap().to_string();
    let hit = run(
        &state,
        &["--db", &db, "search", "write-ahead logging", "--limit", "1"],
    );
    assert!(
        hit["results"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("wal.md"),
        "{hit}"
    );
    assert_eq!(row_state(&state), "keyword-only");

    // 2. A live worker's job shows as `embedding n/m`, and a second `add` does not start another one.
    let jobs = state.join("jobs");
    fs::create_dir_all(&jobs).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let job = |pid: u32| {
        json!({"id": "x", "kind": "docs.embed", "label": db, "unit": "chunks", "pid": pid, "state": "running",
            "done": 3, "total": 10, "started": now, "updated": now})
        .to_string()
    };
    fs::write(jobs.join("x.json"), job(std::process::id())).unwrap();
    assert_eq!(row_state(&state), "embedding 3/10");
    let again = run(
        &state,
        &[
            "docs",
            "add",
            "--from",
            from,
            "--site",
            "lib",
            "--version",
            "1",
            "--model",
            MODEL,
        ],
    );
    assert_eq!(again["embedding"], "nothing to embed", "{again}");
    // While the live worker embeds another library, a library in the machine-wide queue reads `queued` (#628).
    let other = |pid: u32| job(pid).replace(&db.replace('\\', "\\\\"), "other.db");
    fs::write(jobs.join("x.json"), other(std::process::id())).unwrap();
    fs::write(state.join("docs/embed-queue"), format!("0\t{db}\n")).unwrap();
    assert_eq!(row_state(&state), "queued");

    // 3. The worker died: the job reads interrupted, the corpus is keyword-only and still answers.
    fs::write(jobs.join("x.json"), job(4_000_000)).unwrap();
    let listed = run(&state, &["jobs"]);
    assert_eq!(listed["jobs"][0]["state"], "interrupted", "{listed}");
    assert_eq!(row_state(&state), "keyword-only");
    assert!(
        run(&state, &["--db", &db, "search", "ETag", "--limit", "1"])["results"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("http.md")
    );

    // 3b. Pausing stops background embedding and remembers the queue; resuming wakes the worker and finishes (#632).
    let paused = run(&state, &["docs", "pause"]);
    assert_eq!(paused["paused"], true, "{paused}");
    let queued_while_paused = run(
        &state,
        &[
            "docs",
            "add",
            "--from",
            from,
            "--site",
            "lib",
            "--version",
            "1",
            "--model",
            MODEL,
        ],
    );
    assert_eq!(
        queued_while_paused["embedding"]["paused"], true,
        "{queued_while_paused}"
    );
    assert_eq!(
        run(&state, &["docs", "list"])["paused"],
        true,
        "docs list reports paused state"
    );

    // 4. Resuming continues where it stopped: the corpus is reused, not re-crawled, and a worker embeds it until `ready`.
    let resumed = run(&state, &["docs", "resume", "--model", MODEL]);
    assert_eq!(resumed["paused"], false, "{resumed}");
    assert_eq!(resumed["embedding"]["started"], 1, "{resumed}");
    let mut waited = 0;
    while row_state(&state) != "ready" {
        assert!(
            waited < 240,
            "embedding never finished: {}",
            run(&state, &["jobs"])
        );
        std::thread::sleep(Duration::from_secs(1));
        waited += 1;
    }
    // Search upgrades to hybrid by itself once the vectors are in (hybrid by name needs the model folder).
    let hybrid = run(
        &state,
        &[
            "--db",
            &db,
            "search",
            "write-ahead logging",
            "--mode",
            "hybrid",
            "--model",
            MODEL,
            "--limit",
            "1",
        ],
    );
    assert_eq!(hybrid["mode"], "hybrid_cc", "{hybrid}");
    assert!(
        hybrid["results"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("wal.md")
    );
    let done = run(&state, &["jobs"]);
    assert!(
        done["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["kind"] == "docs.embed" && j["state"] == "done"),
        "{done}"
    );
}

#[test]
fn a_library_that_cannot_be_crawled_does_not_stop_the_others() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let v = run(
        &state,
        &[
            "docs",
            "ingest",
            "http://127.0.0.1:1/a/",
            "http://127.0.0.1:1/b/",
            "--no-embed",
        ],
    );
    let libs = v["libraries"].as_array().unwrap();
    assert_eq!(libs.len(), 2, "{v}");
    assert!(libs.iter().all(|l| l["error"].is_string()), "{v}");
}

#[test]
fn a_killed_embedding_keeps_its_batches_and_resumes_without_recomputing() {
    if !support::model("minilm") {
        return;
    }
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let notes = t.path().join("notes");
    fs::create_dir(&notes).unwrap();
    for i in 0..150 {
        fs::write(
            notes.join(format!("p{i}.md")),
            format!(
                "# Page {i}
Unique text about topic number {i} and its details."
            ),
        )
        .unwrap();
    }
    let added = run(
        &state,
        &[
            "docs",
            "add",
            "--from",
            notes.to_str().unwrap(),
            "--site",
            "lib",
            "--version",
            "1",
            "--no-embed",
        ],
    );
    let db = added["db"].as_str().unwrap().to_string();
    let mut c = rusqlite::Connection::open(&db).unwrap();
    let count =
        |c: &rusqlite::Connection, sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let chunks = count(&c, "SELECT count(*) FROM chunks");
    assert!(chunks > 128, "{chunks}");
    let models = [std::path::PathBuf::from(MODEL)];

    // Killed after two batches of 64: those vectors are durable, the rest is missing.
    let stopped = footnote_search::semantic::rebuild_stopping(&mut c, &models, &mut |_, _| {}, 2);
    assert!(stopped.is_err());
    assert_eq!(count(&c, "SELECT count(*) FROM embeddings"), 128);
    assert_eq!(row_state(&state), format!("keyword-only 128/{chunks}"));

    // The rerun reports its real start, embeds only the missing chunks and ends ready.
    let mut first = None;
    let r = footnote_search::semantic::rebuild_with(&mut c, &models, &mut |d, _| {
        first.get_or_insert(d);
    })
    .unwrap();
    assert_eq!(first, Some(128));
    assert_eq!(r["models"][0]["embedded"], chunks - 128, "{r}");
    assert_eq!(r["models"][0]["reused"], 128, "{r}");
    assert_eq!(count(&c, "SELECT count(*) FROM embeddings"), chunks);
    assert_eq!(row_state(&state), "ready");
}

#[test]
fn global_embed_cache_reuses_unchanged_chunks_across_doc_versions_with_identical_rankings() {
    let model_dir = std::env::var_os("FOOTNOTE_TEST_MODEL")
        .map(std::path::PathBuf::from)
        .filter(|p| p.join("manifest.json").is_file())
        .or_else(|| support::model("minilm").then(|| std::path::PathBuf::from(MODEL)));
    let Some(model_dir) = model_dir else {
        return;
    };
    let model = model_dir.to_str().unwrap();

    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let warm_state = t.path().join("warm-state");
    let cold_state = t.path().join("cold-state");
    let v1_dir = t.path().join("docs-v1");
    let v2_dir = t.path().join("docs-v2");
    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();

    // 20 pages in v1; v2 keeps 14 unchanged (70% overlap) and modifies 6.
    for i in 0..20 {
        let content = format!(
            "# Guide {i}\n\nDetailed documentation for module {i} covering configuration, retries, and SQLite WAL safety.\n"
        );
        fs::write(v1_dir.join(format!("p{i:02}.md")), &content).unwrap();
        if i < 14 {
            fs::write(v2_dir.join(format!("p{i:02}.md")), &content).unwrap();
        } else {
            fs::write(
                v2_dir.join(format!("p{i:02}.md")),
                format!(
                    "# Guide {i} v2\n\nUpdated version 2 API for module {i} with streaming pagination and async cancellation.\n"
                ),
            )
            .unwrap();
        }
    }

    // 1. Add and embed v1 in warm_state (populates global embed cache).
    let v1_add = run(
        &warm_state,
        &[
            "docs",
            "add",
            "--from",
            v1_dir.to_str().unwrap(),
            "--site",
            "framework",
            "--version",
            "1.0",
            "--no-embed",
        ],
    );
    let v1_db = v1_add["db"].as_str().unwrap().to_string();
    let v1_embed = run(
        &warm_state,
        &["docs", "embed", "--db", &v1_db, "--model", model],
    );
    assert_eq!(v1_embed["embedded"][0]["ok"], true, "{v1_embed}");
    assert_eq!(v1_embed["embedded"][0]["embedded"], 20, "{v1_embed}");
    assert_eq!(v1_embed["embedded"][0]["cache_hits"], 0, "{v1_embed}");

    // 2. Add and embed v2 in the SAME warm_state: 14 unchanged chunks hit global cache, only 6 encoded.
    let v2_add = run(
        &warm_state,
        &[
            "docs",
            "add",
            "--from",
            v2_dir.to_str().unwrap(),
            "--site",
            "framework",
            "--version",
            "2.0",
            "--no-embed",
        ],
    );
    let v2_warm_db = v2_add["db"].as_str().unwrap().to_string();
    let v2_embed = run(
        &warm_state,
        &["docs", "embed", "--db", &v2_warm_db, "--model", model],
    );
    assert_eq!(v2_embed["embedded"][0]["ok"], true, "{v2_embed}");
    assert_eq!(v2_embed["embedded"][0]["cache_hits"], 14, "{v2_embed}");
    assert_eq!(v2_embed["embedded"][0]["cache_misses"], 6, "{v2_embed}");
    assert_eq!(v2_embed["embedded"][0]["embedded"], 6, "{v2_embed}");

    // 3. Build a cold reference of v2 in an isolated state dir with zero prior cache.
    let v2_cold_add = run(
        &cold_state,
        &[
            "docs",
            "add",
            "--from",
            v2_dir.to_str().unwrap(),
            "--site",
            "framework",
            "--version",
            "2.0",
            "--no-embed",
        ],
    );
    let v2_cold_db = v2_cold_add["db"].as_str().unwrap().to_string();
    let v2_cold_embed = run(
        &cold_state,
        &["docs", "embed", "--db", &v2_cold_db, "--model", model],
    );
    assert_eq!(
        v2_cold_embed["embedded"][0]["embedded"], 20,
        "{v2_cold_embed}"
    );
    assert_eq!(
        v2_cold_embed["embedded"][0]["cache_hits"], 0,
        "{v2_cold_embed}"
    );

    // 4. Verify identical hybrid search rankings & scores between cold compute and warm global cache.
    for query in [
        "SQLite WAL safety configuration",
        "streaming pagination async cancellation",
        "module 05 retries",
    ] {
        let cold_hit = run(
            &cold_state,
            &[
                "--db",
                &v2_cold_db,
                "search",
                query,
                "--mode",
                "hybrid",
                "--model",
                model,
                "--limit",
                "10",
            ],
        );
        let warm_hit = run(
            &warm_state,
            &[
                "--db",
                &v2_warm_db,
                "search",
                query,
                "--mode",
                "hybrid",
                "--model",
                model,
                "--limit",
                "10",
            ],
        );
        assert_eq!(cold_hit["mode"], "hybrid_cc");
        assert_eq!(warm_hit["mode"], "hybrid_cc");
        let cold_arr = cold_hit["results"].as_array().unwrap();
        let warm_arr = warm_hit["results"].as_array().unwrap();
        assert_eq!(cold_arr.len(), warm_arr.len(), "query={query:?}");
        for (a, b) in cold_arr.iter().zip(warm_arr.iter()) {
            assert_eq!(a["id"], b["id"], "query={query:?} rank mismatch");
            assert_eq!(
                a["dense_cosine"], b["dense_cosine"],
                "query={query:?} dense_cosine must be bit-identical"
            );
            let fa = a["fusion_score"].as_f64().unwrap();
            let fb = b["fusion_score"].as_f64().unwrap();
            assert!(
                (fa - fb).abs() < 1e-5,
                "query={query:?} fusion_score drift: {fa} vs {fb}"
            );
        }
    }
}

#[test]
fn global_embed_cache_reuses_seeded_vectors_across_docs_add_without_external_model() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let v1_dir = t.path().join("docs-v1");
    let v2_dir = t.path().join("docs-v2");
    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();
    for i in 0..8 {
        let body = format!("# Topic {i}\n\nShared documentation body for topic {i}.\n");
        fs::write(v1_dir.join(format!("t{i}.md")), &body).unwrap();
        fs::write(v2_dir.join(format!("t{i}.md")), &body).unwrap();
    }

    let v1 = run(
        &state,
        &[
            "docs",
            "add",
            "--from",
            v1_dir.to_str().unwrap(),
            "--site",
            "sample",
            "--version",
            "1",
            "--no-embed",
        ],
    );
    let v2 = run(
        &state,
        &[
            "docs",
            "add",
            "--from",
            v2_dir.to_str().unwrap(),
            "--site",
            "sample",
            "--version",
            "2",
            "--no-embed",
        ],
    );

    // Synthetic model with valid file hashes (dummy weights: any ONNX load would fail).
    let model = t.path().join("synthetic-model");
    fs::create_dir_all(&model).unwrap();
    let onnx = b"not-real-onnx-bytes";
    let tok = b"not-real-tokenizer-bytes";
    fs::write(model.join("model.onnx"), onnx).unwrap();
    fs::write(model.join("tokenizer.json"), tok).unwrap();
    let manifest = json!({
        "runtime": "onnx",
        "dimension": 384,
        "pooling": "mean",
        "query_prefix": "",
        "passage_prefix": "",
        "max_length": 512,
        "files": {
            "model.onnx": {"sha256": footnote_core::hash(onnx)},
            "tokenizer.json": {"sha256": footnote_core::hash(tok)},
        }
    });
    fs::write(model.join("manifest.json"), manifest.to_string()).unwrap();
    let (model_id, _) = footnote_search::semantic::identity(&model).unwrap();

    // Seed global cache in `state` from v1's indexed chunks.
    let c1 = rusqlite::Connection::open(v1["db"].as_str().unwrap()).unwrap();
    let cache = footnote_search::embed_cache::EmbedCache::open_in_state(&state).unwrap();
    let mut rows_stmt = c1
        .prepare("SELECT heading, text FROM chunks ORDER BY id")
        .unwrap();
    let chunks: Vec<(String, String)> = rows_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(chunks.len(), 8);

    let mut sigs = Vec::new();
    let mut blobs = Vec::new();
    for (idx, (h, body)) in chunks.iter().enumerate() {
        let mut vec = vec![0.0f64; 384];
        vec[idx % 384] = 1.0;
        sigs.push(footnote_search::semantic::chunk_vector_signature(h, body));
        blobs.push(footnote_search::semantic::quantize_vector(&vec));
    }
    let pairs: Vec<(&str, &[u8])> = sigs
        .iter()
        .zip(&blobs)
        .map(|(s, b)| (s.as_str(), b.as_slice()))
        .collect();
    cache
        .put_batch(
            &model_id,
            footnote_search::semantic::embedding_recipe(),
            384,
            &pairs,
        )
        .unwrap();

    // Rebuilding v2 in `state` reuses all 8 vectors from the global cache with zero inference.
    let mut c2 = rusqlite::Connection::open(v2["db"].as_str().unwrap()).unwrap();
    let report =
        footnote_search::semantic::rebuild_in_state(&mut c2, std::slice::from_ref(&model), &state)
            .unwrap();
    assert_eq!(report["embedded"], 0, "{report}");
    assert_eq!(report["cache_hits"], 8, "{report}");
    assert_eq!(report["cache_misses"], 0, "{report}");
    assert_eq!(report["models"][0]["reused"], 8, "{report}");
    assert_eq!(
        footnote_search::semantic::loaded_sessions(&model),
        None,
        "100% global cache hit must not allocate any encoder session"
    );
    let stored: i64 = c2
        .query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stored, 8);
}
