//! Keyword index first, embeddings in the background: search works before vectors exist, the state is visible, a dead worker
//! leaves a usable corpus and re-running resumes. Local fixtures only (the model is the repo's tiny minilm).
use crate::support;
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
    let give_up = std::time::Instant::now() + Duration::from_secs(240);
    while row_state(&state) != "ready" {
        assert!(
            std::time::Instant::now() < give_up,
            "embedding never finished: {}",
            run(&state, &["jobs"])
        );
        std::thread::sleep(Duration::from_millis(100));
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
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let a = format!("http://127.0.0.1:{port}/a/");
    let b = format!("http://127.0.0.1:{port}/b/");
    let v = run(&state, &["docs", "ingest", &a, &b, "--no-embed"]);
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

    // 20 genuinely distinct technical pages in v1; v2 keeps 14 unchanged (70% overlap) and replaces 6.
    // Distinct topics avoid near-duplicate tiny cosine variance in `semantic::fuse` z-score normalization.
    let v1_pages: [(&str, &str); 20] = [
        (
            "p00.md",
            "# SQLite WAL Checkpointing\n\nWrite-ahead logging allows concurrent readers alongside a single writer, while passive and truncate checkpoints flush committed frames back into the main database file without blocking active queries.\n",
        ),
        (
            "p01.md",
            "# HTTP ETag Conditional Caching\n\nStrong and weak entity tags let browsers and API clients send If-None-Match headers so origin servers answer with compact 304 Not Modified responses instead of re-sending unchanged payloads.\n",
        ),
        (
            "p02.md",
            "# TLS 1.3 Cipher Handshake\n\nEliminating obsolete RSA key transport and renegotiation reduces the initial encrypted handshake to a single round trip with forward-secret AEAD suites like AES-GCM and ChaCha20-Poly1305.\n",
        ),
        (
            "p03.md",
            "# Rust Borrow Checker Lifetimes\n\nNon-lexical lifetimes track the last actual use of an exclusive mutable reference rather than its lexical scope, rejecting aliasing bugs and dangling pointers at compile time.\n",
        ),
        (
            "p04.md",
            "# B-Tree Index Compaction\n\nBalanced database pages maintain logarithmic lookup depth across millions of sorted keys, while background merge passes coalesce sparse leaf nodes left behind by heavy row deletions.\n",
        ),
        (
            "p05.md",
            "# LRU Cache Eviction Policy\n\nTracking a monotonic access sequence alongside byte-size accounting evicts cold entries first while protecting frequently reused working sets within strict storage caps.\n",
        ),
        (
            "p06.md",
            "# DNS over HTTPS Resolvers\n\nEncapsulating binary wire-format DNS queries inside TLS-encrypted HTTPS POST requests prevents on-path ISP eavesdropping and UDP spoofing across hostile public networks.\n",
        ),
        (
            "p07.md",
            "# Postgres MVCC Vacuuming\n\nMultiversion concurrency control preserves tuple snapshots for in-flight transactions until autovacuum workers reclaim dead heap space and freeze aging transaction IDs to avert wraparound.\n",
        ),
        (
            "p08.md",
            "# gRPC Bidirectional Flow Control\n\nHTTP/2 window updates throttle fast senders over multiplexed streams so slow protobuf consumers never exhaust server socket buffers under backpressure.\n",
        ),
        (
            "p09.md",
            "# WebAssembly Linear Memory\n\nSandboxed guest modules read and write inside a contiguous bounds-checked byte array that grows cleanly in 64-KiB pages isolated from host stack frames.\n",
        ),
        (
            "p10.md",
            "# OAuth2 PKCE Code Verifier\n\nProof Key for Code Exchange binds a high-entropy random verifier to a SHA-256 challenge so public native and SPA clients defeat authorization code interception attacks.\n",
        ),
        (
            "p11.md",
            "# Prometheus Histogram Buckets\n\nCumulative monotonic counters distributed across configurable latency boundaries allow time-series queries to compute accurate p95 and p99 quantiles across arbitrary worker instances.\n",
        ),
        (
            "p12.md",
            "# Linux Epoll Edge Triggers\n\nEdge-triggered readiness notifications wake an event loop only on state transitions, requiring non-blocking sockets to drain until EAGAIN arrives.\n",
        ),
        (
            "p13.md",
            "# Raft Consensus Leader Election\n\nRandomized election timeouts break split votes cleanly while strict term numbers and log-completeness checks guarantee state machine safety across quorum partitions.\n",
        ),
        (
            "p14.md",
            "# Legacy Offset Queries\n\nVersion one fetched rows using OFFSET and LIMIT clauses that scanned skipped tuples repeatedly under deep scroll positions.\n",
        ),
        (
            "p15.md",
            "# Detached Background Workers\n\nVersion one spawned unlinked threads whose futures outlived parent HTTP handlers during abrupt disconnects.\n",
        ),
        (
            "p16.md",
            "# Heap Buffer Allocation\n\nVersion one copied incoming socket payloads between intermediate heap-allocated byte vectors across framing stages.\n",
        ),
        (
            "p17.md",
            "# Static Unit Fixtures\n\nVersion one relied on hand-written boundary inputs for parser corner cases without automated mutation coverage.\n",
        ),
        (
            "p18.md",
            "# Per-Project Duplicated Archives\n\nVersion one stored redundant copies of shared vendor assets separately inside every workspace directory.\n",
        ),
        (
            "p19.md",
            "# Regex Token Scanners\n\nVersion one extracted function headings using multiline regular expressions that missed nested language constructs.\n",
        ),
    ];
    let v2_updates: [(&str, &str); 6] = [
        (
            "p14.md",
            "# Cursor-Based Streaming Pagination\n\nVersion two introduces keyset cursor tokens for cursor-based streaming pagination, delivering constant-time forward and backward page traversal.\n",
        ),
        (
            "p15.md",
            "# Structured Async Task Cancellation\n\nVersion two adopts structured async task cancellation tokens and nursery scopes so child futures drain cleanly before timeouts resolve.\n",
        ),
        (
            "p16.md",
            "# Zero-Copy Mmap Ring Buffers\n\nVersion two maps shared circular memory regions so producers and consumers exchange frames via zero-copy mmap ring buffers.\n",
        ),
        (
            "p17.md",
            "# Deterministic Fuzz Harness Seeds\n\nVersion two replays minimized corpus dictionaries and deterministic fuzz harness seeds across CI parser regression suites.\n",
        ),
        (
            "p18.md",
            "# Content-Addressed Blob Deduplication\n\nVersion two indexes immutable chunks by SHA-256 digest via content-addressed blob deduplication across workspaces.\n",
        ),
        (
            "p19.md",
            "# Incremental Tree-Sitter Syntax Parsing\n\nVersion two updates concrete syntax trees in sub-millisecond edits using incremental tree-sitter syntax parsing grammars.\n",
        ),
    ];
    for (i, (name, content)) in v1_pages.iter().enumerate() {
        fs::write(v1_dir.join(name), content).unwrap();
        if i < 14 {
            fs::write(v2_dir.join(name), content).unwrap();
        }
    }
    for (name, content) in v2_updates {
        fs::write(v2_dir.join(name), content).unwrap();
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
    let v1_embed = run(&warm_state, &["docs", "embed", &v1_db, "--model", model]);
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
        &["docs", "embed", &v2_warm_db, "--model", model],
    );
    assert_eq!(v2_embed["embedded"][0]["ok"], true, "{v2_embed}");
    assert_eq!(v2_embed["embedded"][0]["cache_hits"], 14, "{v2_embed}");
    assert_eq!(v2_embed["embedded"][0]["cache_misses"], 6, "{v2_embed}");
    assert_eq!(v2_embed["embedded"][0]["embedded"], 6, "{v2_embed}");

    // 2b. Second worktree / checkout of v2 in the SAME warm_state: 100% cache hit, zero inference.
    let v2_wt_add = run(
        &warm_state,
        &[
            "docs",
            "add",
            "--from",
            v2_dir.to_str().unwrap(),
            "--site",
            "framework-wt",
            "--version",
            "2.0",
            "--no-embed",
        ],
    );
    let v2_wt_db = v2_wt_add["db"].as_str().unwrap().to_string();
    let v2_wt_embed = run(&warm_state, &["docs", "embed", &v2_wt_db, "--model", model]);
    assert_eq!(v2_wt_embed["embedded"][0]["ok"], true, "{v2_wt_embed}");
    assert_eq!(
        v2_wt_embed["embedded"][0]["cache_hits"], 20,
        "{v2_wt_embed}"
    );
    assert_eq!(
        v2_wt_embed["embedded"][0]["cache_misses"], 0,
        "{v2_wt_embed}"
    );
    assert_eq!(v2_wt_embed["embedded"][0]["embedded"], 0, "{v2_wt_embed}");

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
        &["docs", "embed", &v2_cold_db, "--model", model],
    );
    assert_eq!(
        v2_cold_embed["embedded"][0]["embedded"], 20,
        "{v2_cold_embed}"
    );
    assert_eq!(
        v2_cold_embed["embedded"][0]["cache_hits"], 0,
        "{v2_cold_embed}"
    );

    // 4. Direct SQLite vector integrity checks across v1, v2_warm, v2_worktree, and v2_cold.
    let load_vecs = |db_path: &str| -> std::collections::HashMap<String, Vec<u8>> {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT signature, vector FROM embeddings WHERE kind='chunk'")
            .unwrap();
        stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let dequant_cosine = |a: &[u8], b: &[u8]| -> f64 {
        assert_eq!(a.len(), b.len());
        assert!(a.len() > 4);
        let sa = f32::from_le_bytes(a[..4].try_into().unwrap()) as f64;
        let sb = f32::from_le_bytes(b[..4].try_into().unwrap()) as f64;
        let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
        for (&xa, &xb) in a[4..].iter().zip(&b[4..]) {
            let va = (xa as i8) as f64 * sa;
            let vb = (xb as i8) as f64 * sb;
            dot += va * vb;
            na += va * va;
            nb += vb * vb;
        }
        dot / (na.sqrt() * nb.sqrt())
    };
    let v1_vecs = load_vecs(&v1_db);
    let v2_warm_vecs = load_vecs(&v2_warm_db);
    let v2_wt_vecs = load_vecs(&v2_wt_db);
    let v2_cold_vecs = load_vecs(&v2_cold_db);
    assert_eq!(v1_vecs.len(), 20);
    assert_eq!(v2_warm_vecs.len(), 20);
    assert_eq!(v2_wt_vecs.len(), 20);
    assert_eq!(v2_cold_vecs.len(), 20);

    let mut shared_v1_v2 = 0usize;
    for (sig, blob) in &v1_vecs {
        if let Some(warm_blob) = v2_warm_vecs.get(sig) {
            assert_eq!(
                warm_blob, blob,
                "14 unchanged chunks must have byte-identical vectors between v1 and v2_warm"
            );
            shared_v1_v2 += 1;
        }
    }
    assert_eq!(shared_v1_v2, 14);
    for (sig, warm_blob) in &v2_warm_vecs {
        assert_eq!(
            v2_wt_vecs.get(sig).expect("v2_worktree missing chunk"),
            warm_blob,
            "100% cache-hit worktree must store byte-identical vectors"
        );
        let cold_blob = v2_cold_vecs.get(sig).expect("v2_cold missing chunk");
        let cos = dequant_cosine(warm_blob, cold_blob);
        assert!(
            cos >= 0.985,
            "warm vs cold int8 batch cosine below parity threshold: {cos}"
        );
    }

    // 5. Verify hybrid search equivalence:
    //    - 100% cache hit (v2_warm vs v2_worktree): exact IDs, bit-identical dense_cosine, exact fusion_score.
    //    - 70% partial cache hit (v2_warm vs v2_cold): `encoder.rs` (`ONNX_BATCH = 8`) applies dynamic int8
    //      activation quantization per batch (20-chunk cold batches vs 6-chunk warm delta), so we assert exact
    //      top-1 document match and tight bounded cosine/fusion parity; exact partial reuse on batch-independent
    //      encoders is covered in `semantic::embed_cache_tests`.
    //    Keep 2 CLI `search --mode hybrid` smoke checks on the first query (cold vs warm), and run the rest
    //    in-process via `footnote_search::semantic::search` so ONNX loads once instead of 9 cold CLI spawns.
    let models = [model_dir.clone()];
    let search_in_process = |db_path: &str, query: &str| -> Value {
        let c = footnote_search::store::open(std::path::Path::new(db_path), false).unwrap();
        footnote_search::semantic::search(
            &c,
            query,
            10,
            &footnote_search::records::Filters::default(),
            &models,
        )
        .unwrap()
    };

    for (idx, (query, expected_file)) in [
        ("SQLite WAL write-ahead logging checkpoint", "p00.md"),
        ("OAuth2 PKCE code verifier", "p10.md"),
        ("cursor-based streaming pagination", "p14.md"),
    ]
    .iter()
    .enumerate()
    {
        let (cold_hit, warm_hit) = if idx == 0 {
            (
                run(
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
                ),
                run(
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
                ),
            )
        } else {
            (
                search_in_process(&v2_cold_db, query),
                search_in_process(&v2_warm_db, query),
            )
        };
        let wt_hit = search_in_process(&v2_wt_db, query);
        assert_eq!(cold_hit["mode"], "hybrid_cc");
        assert_eq!(warm_hit["mode"], "hybrid_cc");
        assert_eq!(wt_hit["mode"], "hybrid_cc");

        let cold_arr = cold_hit["results"].as_array().unwrap();
        let warm_arr = warm_hit["results"].as_array().unwrap();
        let wt_arr = wt_hit["results"].as_array().unwrap();
        assert!(!cold_arr.is_empty(), "query={query:?}");
        assert_eq!(warm_arr.len(), wt_arr.len(), "query={query:?}");

        for (a, b) in warm_arr.iter().zip(wt_arr.iter()) {
            assert_eq!(a["id"], b["id"], "query={query:?} worktree rank mismatch");
            assert_eq!(
                a["dense_cosine"], b["dense_cosine"],
                "query={query:?} worktree dense_cosine must be bit-identical"
            );
            let fa = a["fusion_score"].as_f64().unwrap();
            let fb = b["fusion_score"].as_f64().unwrap();
            assert!(
                (fa - fb).abs() < 1e-9,
                "query={query:?} worktree fusion_score drift: {fa} vs {fb}"
            );
        }

        let cold_top_path = cold_arr[0]["path"].as_str().unwrap();
        let warm_top_path = warm_arr[0]["path"].as_str().unwrap();
        assert!(
            cold_top_path.ends_with(expected_file),
            "query={query:?} cold top hit {cold_top_path} != {expected_file}"
        );
        assert!(
            warm_top_path.ends_with(expected_file),
            "query={query:?} warm top hit {warm_top_path} != {expected_file}"
        );
        let cos_cold = cold_arr[0]["dense_cosine"].as_f64().unwrap();
        let cos_warm = warm_arr[0]["dense_cosine"].as_f64().unwrap();
        assert!(
            (cos_cold - cos_warm).abs() < 0.03,
            "query={query:?} top-1 dense_cosine drift: {cos_cold} vs {cos_warm}"
        );
        let f_cold = cold_arr[0]["fusion_score"].as_f64().unwrap();
        let f_warm = warm_arr[0]["fusion_score"].as_f64().unwrap();
        assert!(
            (f_cold - f_warm).abs() < 0.10,
            "query={query:?} top-1 fusion_score drift: {f_cold} vs {f_warm}"
        );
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
