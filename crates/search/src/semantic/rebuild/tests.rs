use super::*;
use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
use crate::semantic::cache::{MAX_CLEAN_ENTRIES, db_application_id};
use crate::semantic::embed_cache_tests::{
    deterministic_vec, make_fake_encoder, make_synthetic_model, seed_doc_chunks,
};
use crate::semantic::pool::{ENCODERS, QUERY_VECTORS, loaded_sessions};
use crate::semantic::resident_tests::{cache_db, state_table_only};
use crate::semantic::search::search;
use crate::semantic::{
    BATCH, DIM, chunk_signature, chunk_text, chunk_vector_signature, embedding_recipe, helper_hash,
    identity, old_chunk_signature, read_snapshot, signatures, unload,
};
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Live heap bytes of the current thread, counted by a global allocator, so a test can read how much
/// text a rebuild holds at once (#1118). Thread-local, so parallel tests do not disturb each other.
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    fn grow(bytes: isize) {
        // `try_with`: the counters may already be gone while a thread shuts down.
        let _ = LIVE.try_with(|live| {
            let now = live.get() + bytes;
            live.set(now);
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
        });
    }

    struct Counting;

    // SAFETY: every call forwards its arguments unchanged to the system allocator; the counters only
    // touch thread-local cells and never allocate.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            grow(layout.size() as isize);
            // SAFETY: the caller upholds the `GlobalAlloc::alloc` contract that `System` relies on.
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            grow(layout.size() as isize);
            // SAFETY: the caller upholds the `GlobalAlloc::alloc_zeroed` contract.
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            grow(-(layout.size() as isize));
            // SAFETY: `ptr` came from this allocator, which passed it on from `System`.
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            grow(new_size as isize - layout.size() as isize);
            // SAFETY: `ptr` and `layout` come from this allocator, which passed them on from `System`.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    /// Run `f`; return its result and how far this thread's live heap grew while it ran (the peak).
    pub(super) fn peak_growth<R>(f: impl FnOnce() -> R) -> (R, isize) {
        let base = LIVE.with(Cell::get);
        PEAK.with(|peak| peak.set(base));
        let out = f();
        (out, PEAK.with(Cell::get) - base)
    }
}

fn copy_model_fixture(fixture: &Path, dst: &Path) {
    std::fs::create_dir(dst).unwrap();
    for name in ["manifest.json", "tokenizer.json"] {
        std::fs::copy(fixture.join(name), dst.join(name)).unwrap();
    }
    let src_onnx = fixture.join("model.onnx");
    let dst_onnx = dst.join("model.onnx");
    if std::fs::hard_link(&src_onnx, &dst_onnx).is_err() {
        std::fs::copy(&src_onnx, &dst_onnx).unwrap();
    }
}

#[test]
fn plan_refuses_unknown_kinds_instead_of_scheduling_chunk_deletion() {
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m", 8);
    let c = seed_doc_chunks(&t.path().join("k.db"), &[]);
    let (id, manifest) = identity(&model).unwrap();
    c.execute(
        "INSERT INTO embedding_models VALUES(?1,?2,'h',8)",
        params![id, manifest],
    )
    .unwrap();
    c.execute(
        "INSERT INTO embeddings VALUES(?1,'future',42,'sig',X'00')",
        [&id],
    )
    .unwrap();
    let err = plan_model(&c, &model, "h", false, &HashSet::new(), None)
        .err()
        .expect("unknown kinds must not alias chunk 42");
    assert!(err.to_string().contains("embedding kind"), "{err}");
}

fn pause_before_the_first_batch(c: &mut Connection, model: &Path) -> Result<Value> {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));
    let out = rebuild_batches_with_encoder(
        c,
        &[model.to_path_buf()],
        CacheTarget::Default,
        &mut |_, _| false,
        usize::MAX,
        &mut fake,
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "a pause encodes nothing");
    out
}

fn model_rows(c: &Connection) -> i64 {
    c.query_row("SELECT count(*) FROM embedding_models", [], |r| r.get(0))
        .unwrap()
}

/// #426: a pause before the first batch reports the model like any other pause, and checks the model files before it
/// commits a model reset, even when no vector came from the global cache.
#[test]
fn a_pause_before_the_first_batch_verifies_the_model_and_reports_it() {
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m", 8);
    let chunks = [("A", "alpha text"), ("B", "beta text")];

    let mut c = seed_doc_chunks(&t.path().join("ok.db"), &chunks);
    let out = pause_before_the_first_batch(&mut c, &model).unwrap();
    assert_eq!(out["paused"], true);
    assert_eq!(out["embedded"], 0);
    let models = out["models"].as_array().unwrap();
    assert_eq!(models.len(), 1, "{out}");
    assert_eq!(models[0]["embedded"], 0);
    assert_eq!(models[0]["removed"], 0);
    assert_eq!(model_rows(&c), 1, "the model header is committed");

    // The model weights no longer match the manifest: the reset must not land.
    std::fs::write(model.join("model.onnx"), b"tampered").unwrap();
    let mut c = seed_doc_chunks(&t.path().join("tampered.db"), &chunks);
    assert!(pause_before_the_first_batch(&mut c, &model).is_err());
    assert_eq!(model_rows(&c), 0, "no model header for unverified files");
}

/// #669 / #687:
/// 1. A cold bulk `rebuild` with pending chunks skips the `"verify"` `"query"` probe and allocates only the
///    `bulk` ONNX session `(false, true)`, never the `query` session (avoiding hashing/loading `model.onnx` twice
///    and avoiding a CPU GGUF load on GPU runs).
/// 2. When 0 chunks are pending (`pending.is_empty()`), `rebuild` verifies the model manifest and artifact hashes
///    without allocating any ONNX session (`None`), and still rejects tampered model files.
#[test]
fn bulk_rebuild_allocates_only_passage_session_and_zero_work_still_verifies() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models/minilm");
    if !fixture.join("manifest.json").is_file() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    // Other ONNX tests use the fixture path in the same process-wide encoder cache.
    let model = t.path().join("model");
    copy_model_fixture(&fixture, &model);
    let tampered_model = t.path().join("tampered_model");
    std::fs::create_dir(&tampered_model).unwrap();
    for name in ["manifest.json", "tokenizer.json"] {
        std::fs::copy(fixture.join(name), tampered_model.join(name)).unwrap();
    }
    std::fs::write(tampered_model.join("model.onnx"), b"tampered").unwrap();
    let db_path = t.path().join("r.db");
    let mut c = crate::store::open(&db_path, true).unwrap();
    let tx = c.transaction().unwrap();
    tx.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&tx, 1, "H1", None, 1, "First chunk for bulk session.", "").unwrap();
    tx.commit().unwrap();

    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Cold bulk rebuild with 1 pending chunk must allocate ONLY `bulk` (false, true), never `query`.
    let r1 = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    assert_eq!(r1["embedded"], 1);
    assert_eq!(r1["dimension"], 384);
    assert_eq!(
        loaded_sessions(&model),
        Some((false, true)),
        "cold rebuild must only allocate bulk session, not query"
    );

    // 2. Cold zero-work rebuild (0 pending chunks) verifies manifest & hashes without allocating any ONNX session (#687).
    let pool = ENCODERS.get().unwrap();
    pool.lock().unwrap().remove(&model);
    let r2 = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    assert_eq!(r2["embedded"], 0);
    assert_eq!(r2["models"][0]["reused"], 1);
    assert_eq!(
        loaded_sessions(&model),
        None,
        "cold zero-work rebuild must not allocate any ONNX session"
    );
    // Tampered model.onnx must still fail verification even on zero-work rebuild.
    assert!(rebuild(&mut c, std::slice::from_ref(&tampered_model)).is_err());
    pool.lock().unwrap().remove(&model);
}

#[test]
fn a_failed_dirty_mark_is_an_error_and_drops_the_clean_cache() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let c = cache_db(t.path());
    c.execute_batch(state_table_only()).unwrap();
    let db_path = c.path().unwrap().to_string();
    record_needs_rebuild_clean(&c, &db_path, "m");
    assert_eq!(NEEDS_REBUILD_CLEAN.len(), 1);
    // An open transaction makes `BEGIN IMMEDIATE` fail, as a busy database or an I/O error would.
    c.execute_batch("BEGIN").unwrap();
    assert!(mark_dirty_embedding_state(&c, &db_path, "m").is_err());
    c.execute_batch("ROLLBACK").unwrap();
    assert!(
        NEEDS_REBUILD_CLEAN.is_empty(),
        "a failed mark must not leave the clean fast path in place"
    );
}

#[test]
fn a_dirty_mark_bumps_the_counter() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let c = cache_db(t.path());
    c.execute_batch(state_table_only()).unwrap();
    c.execute(
        "INSERT INTO embedding_state VALUES('m','h',0,0,0,0,0,0,0,0,0,0,0,0,0)",
        [],
    )
    .unwrap();
    mark_dirty_embedding_state(&c, "x.db", "m").unwrap();
    let dirty: i64 = c
        .query_row("SELECT dirty FROM embedding_state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(dirty, 1);
}

#[test]
fn the_clean_state_cache_is_capped() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let c = cache_db(t.path());
    let db_path = c.path().unwrap().to_string();
    for i in 0..3 * MAX_CLEAN_ENTRIES {
        record_needs_rebuild_clean(&c, &db_path, &format!("m{i}"));
    }
    let map = NEEDS_REBUILD_CLEAN.keys();
    assert_eq!(map.len(), MAX_CLEAN_ENTRIES);
    let newest = format!("m{}", 3 * MAX_CLEAN_ENTRIES - 1);
    assert!(
        map.contains(&(db_path, db_application_id(&c).unwrap(), newest)),
        "the newest entry stays"
    );
}

#[test]
fn needs_rebuild_covers_clean_dirty_and_manifest_cases() {
    let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
        .map(PathBuf::from)
        .filter(|p| p.join("manifest.json").is_file())
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models/minilm")
        });
    if !fixture.join("manifest.json").is_file() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let model = t.path().join("model");
    copy_model_fixture(&fixture, &model);
    let db_path = t.path().join("nr.db");
    let mut c = crate::store::open(&db_path, true).unwrap();

    // Pre-create edge-case fixture directories outside CACHES.lock().
    let empty_model = t.path().join("empty_model");
    std::fs::create_dir(&empty_model).unwrap();
    std::fs::copy(
        fixture.join("manifest.json"),
        empty_model.join("manifest.json"),
    )
    .unwrap();
    std::fs::copy(
        fixture.join("tokenizer.json"),
        empty_model.join("tokenizer.json"),
    )
    .unwrap();
    std::fs::write(empty_model.join("model.onnx"), b"").unwrap();
    let gguf_model = if cfg!(not(feature = "llama")) {
        let dir = t.path().join("gguf_model");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"runtime":"llama.cpp","dimension":384,"pooling":"mean","query_prefix":"","passage_prefix":"","max_length":512,"files":{"model.gguf":{"sha256":"abc"}}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("model.gguf"), b"dummy").unwrap();
        Some(dir)
    } else {
        None
    };

    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());

    // Empty DB with no embedding_models row needs rebuild.
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    // Insert a chunk + a record and rebuild.
    let tx = c.transaction().unwrap();
    tx.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&tx, 1, "H1", None, 1, "Chunk one.", "").unwrap();
    tx.execute(
        "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1','{\"body\":\"hello\"}','rsha1','validated',1)",
        [],
    )
    .unwrap();
    tx.commit().unwrap();
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    // Mismatched helper_sha256 -> needs rebuild.
    c.execute("UPDATE embedding_models SET helper_sha256='stale'", [])
        .unwrap();
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
    c.execute(
        "UPDATE embedding_models SET helper_sha256=?1",
        [helper_hash().unwrap()],
    )
    .unwrap();
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    // Old chunk signature needing migration -> needs rebuild.
    let (id_str, _) = identity(&model).unwrap();
    let old_sig = old_chunk_signature("h1", 1, &chunk_text("H1", "Chunk one."));
    c.execute(
        "UPDATE embeddings SET signature=?1 WHERE model=?2 AND kind='chunk' AND id=1",
        params![old_sig, id_str],
    )
    .unwrap();
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
    rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    // Stale embedding needing removal -> needs rebuild.
    c.execute(
        "INSERT INTO embeddings VALUES(?1,'chunk',999,'sig',X'0000803f')",
        [&id_str],
    )
    .unwrap();
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
    rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    // Modified record revision -> needs rebuild.
    c.execute("UPDATE records SET revision=2 WHERE id=1", [])
        .unwrap();
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
    rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    // Empty model artifact file -> returns true without hashing.
    assert!(needs_rebuild(&c, &[empty_model]).unwrap());

    // llama.cpp manifest when built without --features llama -> returns true.
    if let Some(gguf_model) = gguf_model {
        assert!(needs_rebuild(&c, &[gguf_model]).unwrap());
    }
}

#[test]
fn zero_work_rebuild_and_needs_rebuild_acquire_no_write_locks() {
    let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
        .map(PathBuf::from)
        .filter(|p| p.join("manifest.json").is_file())
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models/minilm")
        });
    if !fixture.join("manifest.json").is_file() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let model = t.path().join("model");
    copy_model_fixture(&fixture, &model);
    let db_path = t.path().join("zw.db");
    let mut c = crate::store::open(&db_path, true).unwrap();
    let tx = c.transaction().unwrap();
    tx.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&tx, 1, "H1", None, 1, "Clean chunk.", "").unwrap();
    tx.commit().unwrap();

    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    rebuild(&mut c, std::slice::from_ref(&model)).unwrap();

    // Hold an active BEGIN IMMEDIATE write lock on a second connection.
    let writer = crate::store::open(&db_path, false).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();

    // Both needs_rebuild and zero-work rebuild must succeed without blocking or failing on SQLITE_BUSY,
    // and also succeed under PRAGMA query_only = ON (proving zero write transactions).
    c.execute_batch("PRAGMA query_only = ON").unwrap();
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
    let r = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    assert_eq!(r["embedded"], 0);
    assert_eq!(r["models"][0]["reused"], 1);
    c.execute_batch("PRAGMA query_only = OFF").unwrap();
    writer.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn global_cache_cross_corpus_hit_runs_zero_inference_and_preserves_exact_rankings() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let (model_id, _) = identity(&model).unwrap();
    let state_dir = t.path().join("state");
    let cache = EmbedCache::open(&state_dir.join(CACHE_FILENAME), CacheConfig::default()).unwrap();

    let v1_chunks: Vec<(&str, &str)> = vec![
        (
            "Install",
            "Run cargo build to compile the Rust project cleanly.",
        ),
        (
            "Routing",
            "Configure HTTP routes with query parameters and middleware.",
        ),
        (
            "Caching",
            "Content addressed caches reuse vectors by SHA-256 digest.",
        ),
        (
            "Testing",
            "Write deterministic unit tests with isolated temp directories.",
        ),
        (
            "Storage",
            "SQLite WAL mode allows concurrent readers alongside one writer.",
        ),
        (
            "Hooks",
            "React useEffect synchronizes components with external systems.",
        ),
        (
            "State",
            "React useState returns a stateful value and an updater function.",
        ),
        (
            "Memo",
            "React useMemo caches expensive derived calculations between renders.",
        ),
        (
            "Refs",
            "React useRef persists mutable values without triggering rerenders.",
        ),
        (
            "Context",
            "React useContext reads values provided higher in the tree.",
        ),
    ];
    // Simulated v1 -> v2 upgrade: 7 unchanged chunks, 3 modified chunks.
    let v2_chunks: Vec<(&str, &str)> = vec![
        v1_chunks[0],
        v1_chunks[1],
        v1_chunks[2],
        v1_chunks[3],
        v1_chunks[4],
        v1_chunks[5],
        v1_chunks[6],
        (
            "Memo",
            "React 19 compiler automatically memoizes component calculations.",
        ),
        (
            "Actions",
            "React 19 Actions handle async form transitions and pending state.",
        ),
        (
            "Use",
            "React 19 use API reads promises and context conditionally in render.",
        ),
    ];

    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    // 1. Cold rebuild of v1 populates the global cache.
    let mut c1 = seed_doc_chunks(&t.path().join("v1.db"), &v1_chunks);
    let r1 = rebuild_batches_with_encoder(
        &mut c1,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r1["embedded"], 10);
    assert_eq!(r1["cache_hits"], 0);
    assert_eq!(r1["cache_misses"], 10);
    assert_eq!(calls.load(Ordering::SeqCst), 10);

    // 2. Warm rebuild of v2 reuses 7 unchanged chunks from cache and encodes only 3.
    calls.store(0, Ordering::SeqCst);
    let mut c2_warm = seed_doc_chunks(&t.path().join("v2_warm.db"), &v2_chunks);
    let r2 = rebuild_batches_with_encoder(
        &mut c2_warm,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r2["embedded"], 3);
    assert_eq!(r2["cache_hits"], 7);
    assert_eq!(r2["cache_misses"], 3);
    assert_eq!(r2["models"][0]["reused"], 7);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "encoder must run only on the 3 cache misses"
    );

    // 3. Second worktree / re-crawl with 100% overlap: production `rebuild_in_state`
    // completes with ZERO encoder sessions (dummy model.onnx would fail if ONNX loaded!).
    let mut c2_worktree = seed_doc_chunks(&t.path().join("v2_worktree.db"), &v2_chunks);
    let r3 = rebuild_in_state(&mut c2_worktree, std::slice::from_ref(&model), &state_dir).unwrap();
    assert_eq!(r3["embedded"], 0);
    assert_eq!(r3["cache_hits"], 10);
    assert_eq!(r3["cache_misses"], 0);
    assert_eq!(r3["models"][0]["reused"], 10);
    assert_eq!(
        loaded_sessions(&model),
        None,
        "100% cache hit must allocate zero encoder sessions"
    );

    // 4. Cold reference build of v2 (separate empty cache) produces byte-identical vectors
    // and identical hybrid search rankings & scores as warm cache reuse.
    let empty_cache =
        EmbedCache::open(&t.path().join("cold-cache.db"), CacheConfig::default()).unwrap();
    let mut c2_cold = seed_doc_chunks(&t.path().join("v2_cold.db"), &v2_chunks);
    rebuild_batches_with_encoder(
        &mut c2_cold,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&empty_cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    let blobs = |conn: &Connection| -> Vec<(i64, String, Vec<u8>)> {
        conn.prepare("SELECT id, signature, vector FROM embeddings ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(blobs(&c2_cold), blobs(&c2_warm));
    assert_eq!(blobs(&c2_cold), blobs(&c2_worktree));

    // Seed query vectors in QUERY_VECTORS so `search` uses the synthetic model without ONNX.
    for q in [
        "React 19 Actions",
        "SQLite WAL concurrent",
        "content addressed",
    ] {
        let qv = deterministic_vec(&model_id, q, DIM);
        QUERY_VECTORS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .push(((model_id.clone(), q.to_string()), Arc::from(qv)));
        let f = crate::records::Filters::default();
        let cold_res = search(&c2_cold, q, 10, &f, std::slice::from_ref(&model)).unwrap();
        let warm_res = search(&c2_warm, q, 10, &f, std::slice::from_ref(&model)).unwrap();
        let wt_res = search(&c2_worktree, q, 10, &f, std::slice::from_ref(&model)).unwrap();
        let cold_arr = cold_res["results"].as_array().unwrap();
        let warm_arr = warm_res["results"].as_array().unwrap();
        let wt_arr = wt_res["results"].as_array().unwrap();
        assert_eq!(cold_arr.len(), warm_arr.len(), "query={q}");
        assert_eq!(cold_arr.len(), wt_arr.len(), "query={q}");
        for (label, other) in [("warm", warm_arr), ("worktree", wt_arr)] {
            for (a, b) in cold_arr.iter().zip(other.iter()) {
                assert_eq!(a["id"], b["id"], "query={q} ({label}) rank mismatch");
                assert_eq!(
                    a["dense_cosine"], b["dense_cosine"],
                    "query={q} ({label}) dense_cosine must be bit-identical"
                );
                let fa = a["fusion_score"].as_f64().unwrap();
                let fb = b["fusion_score"].as_f64().unwrap();
                assert!(
                    (fa - fb).abs() < 1e-5,
                    "query={q} ({label}) fusion_score drift: {fa} vs {fb}"
                );
            }
        }
    }
    unload();
}

#[test]
fn global_cache_enforces_strict_model_sha256_isolation() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model_a = make_synthetic_model(t.path(), "model-a", DIM);
    let model_b = make_synthetic_model(t.path(), "model-b", DIM);
    let (id_a, _) = identity(&model_a).unwrap();
    let (id_b, _) = identity(&model_b).unwrap();
    assert_ne!(id_a, id_b);

    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let chunks = [("Intro", "Shared documentation paragraph across models.")];
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    let mut c1 = seed_doc_chunks(&t.path().join("c1.db"), &chunks);
    let r1 = rebuild_batches_with_encoder(
        &mut c1,
        std::slice::from_ref(&model_a),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r1["embedded"], 1);
    assert_eq!(r1["cache_hits"], 0);

    // Same text rebuilt with model_b must NOT hit model_a's cached vector.
    calls.store(0, Ordering::SeqCst);
    let mut c2 = seed_doc_chunks(&t.path().join("c2.db"), &chunks);
    let r2 = rebuild_batches_with_encoder(
        &mut c2,
        std::slice::from_ref(&model_b),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r2["embedded"], 1);
    assert_eq!(r2["cache_hits"], 0);
    assert_eq!(r2["cache_misses"], 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let va: Vec<u8> = c1
        .query_row("SELECT vector FROM embeddings WHERE id=1", [], |r| r.get(0))
        .unwrap();
    let vb: Vec<u8> = c2
        .query_row("SELECT vector FROM embeddings WHERE id=1", [], |r| r.get(0))
        .unwrap();
    assert_ne!(va, vb, "distinct models must store distinct vectors");
}

#[test]
fn global_cache_corrupt_entry_fails_open_and_recovers_and_tampered_model_fails() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let cache_path = t.path().join("state").join(CACHE_FILENAME);
    let cache = EmbedCache::open(&cache_path, CacheConfig::default()).unwrap();

    let chunks = [
        ("One", "First cached documentation chunk."),
        ("Two", "Second cached documentation chunk."),
        ("Three", "Third cached documentation chunk."),
    ];
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    let mut c1 = seed_doc_chunks(&t.path().join("c1.db"), &chunks);
    rebuild_batches_with_encoder(
        &mut c1,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    // Corrupt chunk Two in the cache DB.
    let bad_sig = chunk_vector_signature("Two", "Second cached documentation chunk.");
    let raw = Connection::open(&cache_path).unwrap();
    raw.execute(
        "UPDATE embed_cache SET vector=zeroblob(388) WHERE content_key=?1",
        [&bad_sig],
    )
    .unwrap();
    drop(raw);

    // Rebuild c2: One and Three hit cache; Two fails open, falls back to encoder, and recovers cache.
    calls.store(0, Ordering::SeqCst);
    let mut c2 = seed_doc_chunks(&t.path().join("c2.db"), &chunks);
    let r2 = rebuild_batches_with_encoder(
        &mut c2,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r2["cache_hits"], 2);
    assert_eq!(r2["cache_misses"], 1);
    assert_eq!(r2["embedded"], 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Rebuild c3: Two is now healed in the cache -> 100% cache hit, 0 inference.
    calls.store(0, Ordering::SeqCst);
    let mut c3 = seed_doc_chunks(&t.path().join("c3.db"), &chunks);
    let r3 = rebuild_batches_with_encoder(
        &mut c3,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r3["cache_hits"], 3);
    assert_eq!(r3["cache_misses"], 0);
    assert_eq!(r3["embedded"], 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Tampering with model.onnx must still fail even on a 100% cache hit.
    std::fs::write(model.join("model.onnx"), b"tampered-weights").unwrap();
    let mut c4 = seed_doc_chunks(&t.path().join("c4.db"), &chunks);
    let err = rebuild_in_state(
        &mut c4,
        std::slice::from_ref(&model),
        &t.path().join("state"),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("hash mismatch"), "unexpected error: {err}");
    let rows: i64 = c4
        .query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "failed verification must not write embeddings");
}

#[test]
fn global_cache_never_reads_or_writes_personal_scope_memories() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let (model_id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

    let db1 = t.path().join("mem1.db");
    let mut c1 = crate::store::open(&db1, true).unwrap();
    let add_mem = |c: &Connection, sid: i64, scope: &str, text: &str| {
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'memory:a',?2,'h',1,'indexed','memory-v1')",
            params![sid, format!("memory:{sid}")],
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories VALUES(?1,'fact',?2,'2026-11-25',NULL,NULL)",
            params![sid, scope],
        )
        .unwrap();
        crate::store::add_chunk(c, sid, "Memory", None, 1, text, "Memory").unwrap();
    };
    add_mem(&c1, 1, "personal", "Private passport number 000-111.");
    add_mem(&c1, 2, " Personal \t", "Private medical appointment note.");
    add_mem(&c1, 3, "footnote", "Public project architecture decision.");
    // Regular non-memory doc chunk.
    c1.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/a.md','h4',1,'indexed','utf8-v3')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(
        &c1,
        4,
        "Guide",
        None,
        1,
        "Public documentation text.",
        "Guide",
    )
    .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    let r1 = rebuild_batches_with_encoder(
        &mut c1,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r1["embedded"], 4);
    assert_eq!(r1["cache_hits"], 0);
    // Only the 2 non-personal chunks (sid 3 and sid 4) consulted the cache.
    assert_eq!(r1["cache_misses"], 2);
    assert_eq!(cache.stats().unwrap().entries, 2);

    let p1_sig = chunk_vector_signature("Memory", "Private passport number 000-111.");
    let p2_sig = chunk_vector_signature("Memory", "Private medical appointment note.");
    let pub_sig = chunk_vector_signature("Memory", "Public project architecture decision.");
    let doc_sig = chunk_vector_signature("Guide", "Public documentation text.");

    let check = cache.get_batch(
        &model_id,
        embedding_recipe(),
        DIM,
        &[&p1_sig, &p2_sig, &pub_sig, &doc_sig],
    );
    assert!(
        !check.hits.contains_key(&p1_sig),
        "personal chunk must never be cached"
    );
    assert!(
        !check.hits.contains_key(&p2_sig),
        "trimmed/cased personal chunk must never be cached"
    );
    assert!(check.hits.contains_key(&pub_sig));
    assert!(check.hits.contains_key(&doc_sig));

    // Even if an attacker or coincidental public corpus pre-seeded the cache with identical text,
    // a personal scope chunk must NEVER read from the global cache.
    let seeded_blob =
        crate::semantic::quant::quantize(&deterministic_vec(&model_id, "seeded", DIM));
    cache
        .put_batch(
            &model_id,
            embedding_recipe(),
            DIM,
            &[(&p1_sig, &seeded_blob)],
        )
        .unwrap();

    calls.store(0, Ordering::SeqCst);
    let db2 = t.path().join("mem2.db");
    let mut c2 = crate::store::open(&db2, true).unwrap();
    add_mem(&c2, 1, "personal", "Private passport number 000-111.");
    let r2 = rebuild_batches_with_encoder(
        &mut c2,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(
        r2["cache_hits"], 0,
        "personal chunk must never read from cache"
    );
    assert_eq!(
        r2["cache_misses"], 0,
        "personal chunk must bypass cache entirely"
    );
    assert_eq!(r2["embedded"], 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn global_cache_lru_eviction_behaves_deterministically_across_rebuilds() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let cache = EmbedCache::open(
        &t.path().join(CACHE_FILENAME),
        CacheConfig {
            max_entries: 3,
            max_bytes: u64::MAX,
        },
    )
    .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    // Fill cache with 3 entries: c0, c1, c2.
    let mut a = seed_doc_chunks(
        &t.path().join("a.db"),
        &[("H0", "chunk 0"), ("H1", "chunk 1"), ("H2", "chunk 2")],
    );
    rebuild_batches_with_encoder(
        &mut a,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    // Touch c0 via a cache hit so c1 becomes the oldest entry.
    let mut b = seed_doc_chunks(&t.path().join("b.db"), &[("H0", "chunk 0")]);
    let rb = rebuild_batches_with_encoder(
        &mut b,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(rb["cache_hits"], 1);

    // Insert c3 -> evicts c1, keeping c0, c2, c3.
    let mut c = seed_doc_chunks(&t.path().join("c.db"), &[("H3", "chunk 3")]);
    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(cache.stats().unwrap().entries, 3);

    // Verify c0, c2, c3 hit and c1 misses.
    calls.store(0, Ordering::SeqCst);
    let mut d = seed_doc_chunks(
        &t.path().join("d.db"),
        &[
            ("H0", "chunk 0"),
            ("H1", "chunk 1"),
            ("H2", "chunk 2"),
            ("H3", "chunk 3"),
        ],
    );
    let rd = rebuild_batches_with_encoder(
        &mut d,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(rd["cache_hits"], 3);
    assert_eq!(rd["cache_misses"], 1);
    assert_eq!(rd["embedded"], 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// Release-mode benchmark for #77: measures global cache lookup/write-back overhead and
/// simulated cross-version doc upgrade (44.2% reuse matching DOC-20 Sphinx overlap and 100%
/// worktree/re-crawl reuse) on an isolated fixture.
/// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_global_embed_cache_77 -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_global_embed_cache_77() {
    if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
        eprintln!("skipping bench_global_embed_cache_77 (set FOOTNOTE_RUN_BENCHES=1 to run)");
        return;
    }
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let n = 2_000usize;
    let overlap = 884usize; // 44.2% reuse (DOC-20 Sphinx cross-version median)

    for &dim in &[384usize, 768usize] {
        let model = make_synthetic_model(t.path(), &format!("bench-m-{dim}"), dim);
        let (model_id, _) = identity(&model).unwrap();
        let cache_path = t.path().join(format!("bench-cache-{dim}.db"));
        let cache = EmbedCache::open(&cache_path, CacheConfig::default()).unwrap();

        let v1_owned: Vec<(String, String)> = (0..n)
            .map(|i| {
                (
                    format!("Section {i}"),
                    format!(
                        "Documentation chunk {i} explaining API behavior, defaults, and edge cases."
                    ),
                )
            })
            .collect();
        let v2_owned: Vec<(String, String)> = (0..n)
            .map(|i| {
                if i < overlap {
                    v1_owned[i].clone()
                } else {
                    (
                        format!("Section {i}"),
                        format!(
                            "Updated v2 documentation chunk {i} with revised options and migration notes."
                        ),
                    )
                }
            })
            .collect();
        let v1_refs: Vec<(&str, &str)> = v1_owned
            .iter()
            .map(|(h, b)| (h.as_str(), b.as_str()))
            .collect();
        let v2_refs: Vec<(&str, &str)> = v2_owned
            .iter()
            .map(|(h, b)| (h.as_str(), b.as_str()))
            .collect();

        // Pre-compute quantized blobs to isolate pure cache overhead + rebuild plumbing.
        let v1_sigs: Vec<String> = v1_refs
            .iter()
            .map(|(h, b)| chunk_vector_signature(h, b))
            .collect();
        let v1_blobs: Vec<Vec<u8>> = v1_refs
            .iter()
            .map(|(h, b)| {
                crate::semantic::quant::quantize(&deterministic_vec(
                    &model_id,
                    &chunk_text(h, b),
                    dim,
                ))
            })
            .collect();
        let put_pairs: Vec<(&str, &[u8])> = v1_sigs
            .iter()
            .zip(&v1_blobs)
            .map(|(s, b)| (s.as_str(), b.as_slice()))
            .collect();

        let t_put = std::time::Instant::now();
        let written = cache
            .put_batch(&model_id, embedding_recipe(), dim, &put_pairs)
            .unwrap();
        let put_ms = t_put.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(written, n);

        let key_refs: Vec<&str> = v1_sigs.iter().map(String::as_str).collect();
        let t_get = std::time::Instant::now();
        let got = cache.get_batch(&model_id, embedding_recipe(), dim, &key_refs);
        let get_ms = t_get.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got.hits.len(), n);

        // 100% cache-hit worktree rebuild (zero inference, pure SQLite cache -> target DB).
        let mut c_wt = seed_doc_chunks(&t.path().join(format!("wt-{dim}.db")), &v1_refs);
        let t_wt = std::time::Instant::now();
        let r_wt = rebuild_batches_with_encoder(
            &mut c_wt,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut |_, _, _| bail!("encoder must not run on 100% cache hit"),
        )
        .unwrap();
        let wt_ms = t_wt.elapsed().as_secs_f64() * 1000.0;

        // 44.2% overlap doc upgrade rebuild (measures exact re-embed reduction).
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));
        let mut c_v2 = seed_doc_chunks(&t.path().join(format!("v2-{dim}.db")), &v2_refs);
        let r_v2 = rebuild_batches_with_encoder(
            &mut c_v2,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        let stats = cache.stats().unwrap();
        let db_bytes = std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
        println!(
            "BENCH_77 dim={dim} n={n}: put_{n}={put_ms:.2}ms get_{n}={get_ms:.2}ms worktree_100pct_hit={wt_ms:.2}ms ({:.0} chunks/s) upgrade_hits={} upgrade_embedded={} reduction={:.2}% cache_entries={} cache_logical_bytes={} cache_file_bytes={}",
            n as f64 / (wt_ms / 1000.0),
            r_v2["cache_hits"],
            r_v2["embedded"],
            100.0 * (r_v2["cache_hits"].as_u64().unwrap() as f64) / (n as f64),
            stats.entries,
            stats.bytes,
            db_bytes,
        );
        assert_eq!(r_wt["cache_hits"], n);
        assert_eq!(r_wt["embedded"], 0);
        assert_eq!(r_v2["cache_hits"], overlap);
        assert_eq!(r_v2["embedded"], n - overlap);
        assert_eq!(calls.load(Ordering::SeqCst), n - overlap);
    }
}

#[test]
fn rebuild_reuses_donor_vectors_without_loading_unrelated_blobs() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    let mut c = seed_doc_chunks(
        &t.path().join("donor.db"),
        &[
            ("H0", "Reusable chunk body text."),
            ("H1", "To be deleted chunk."),
            ("H2", "Unchanged third chunk."),
        ],
    );
    let r1 = rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r1["embedded"], 3);
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    // Add one duplicate-text chunk (reuses chunk 1's donor blob), one brand-new chunk, and delete chunk 2.
    calls.store(0, Ordering::SeqCst);
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/p4.md','s4',1,'indexed','utf8-v3')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c, 4, "H0", None, 1, "Reusable chunk body text.", "H0").unwrap();
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(5,'docs','docs/p5.md','s5',1,'indexed','utf8-v3')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c, 5, "H5", None, 1, "Brand new unique chunk text.", "H5").unwrap();
    c.execute(
        "UPDATE sources SET status='deleted',revision=2 WHERE id=2",
        [],
    )
    .unwrap();

    let r2 = rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r2["embedded"], 1, "only brand-new chunk should embed: {r2}");
    assert_eq!(r2["models"][0]["reused"], 3);
    assert_eq!(r2["models"][0]["removed"], 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    let v1: Vec<u8> = c
        .query_row(
            "SELECT vector FROM embeddings WHERE kind='chunk' AND id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let v4: Vec<u8> = c
        .query_row(
            "SELECT vector FROM embeddings WHERE kind='chunk' AND id=4",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v1, v4);
}

#[test]
fn needs_rebuild_fast_path_and_mutation_detection() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let model_alt = make_synthetic_model(t.path(), "m2", DIM);
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    let db_path = t.path().join("fast_nr.db");
    let mut c = seed_doc_chunks(
        &db_path,
        &[
            ("H1", "First chunk text."),
            ("H2", "Second chunk text."),
            ("H3", "Third chunk text."),
        ],
    );
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    // 1. Unchanged fast-path computes ZERO chunk SHA-256 hashes on both warm & fresh read-only connections.
    unload();
    let ro = crate::store::open(&db_path, false).unwrap();
    let sigs_before = signatures();
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
    assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
    ro.execute_batch("PRAGMA query_only = ON").unwrap();
    assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
    ro.execute_batch("PRAGMA query_only = OFF").unwrap();
    assert_eq!(
        signatures(),
        sigs_before,
        "unchanged fast-path must not SHA-256 hash chunk text"
    );

    // 2. Updated chunk text in place (direct SQL UPDATE without bumping counts/max_id) -> returns true.
    c.execute(
        "UPDATE chunks SET text='Updated first chunk' WHERE id=1",
        [],
    )
    .unwrap();
    unload();
    assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

    // 3. Updated chunk heading -> returns true.
    c.execute("UPDATE chunks SET heading='Changed heading' WHERE id=2", [])
        .unwrap();
    assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

    // 4. New chunk added -> returns true without hashing all existing chunks.
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/p4.md','s4',1,'indexed','utf8-v3')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c, 4, "H4", None, 1, "Fourth chunk.", "H4").unwrap();
    let before_new = signatures();
    assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
    assert_eq!(signatures(), before_new);
    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

    // 5. Deleted chunk / source retired -> returns true.
    c.execute(
        "UPDATE sources SET status='deleted',revision=2 WHERE id=3",
        [],
    )
    .unwrap();
    assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

    // 6. Direct DELETE FROM chunks -> returns true.
    c.execute("DELETE FROM chunks WHERE id=4", []).unwrap();
    assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

    // 7. Model change -> returns true.
    assert!(needs_rebuild(&ro, &[model, model_alt]).unwrap());
}

#[test]
fn two_model_rebuild_scans_chunks_once_and_stores_what_one_model_runs_store() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let models = [
        make_synthetic_model(t.path(), "m1", DIM),
        make_synthetic_model(t.path(), "m2", DIM),
    ];
    let texts: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("Heading {i}"),
                format!("Body of chunk {i}. ").repeat(5),
            )
        })
        .collect();
    let chunks: Vec<(&str, &str)> = texts
        .iter()
        .map(|(h, b)| (h.as_str(), b.as_str()))
        .collect();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));
    let rows = |c: &Connection| -> Vec<(String, i64, String, Vec<u8>)> {
        c.prepare("SELECT model, id, signature, vector FROM embeddings ORDER BY model, id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let cold = |name: &str, models: &[PathBuf]| {
        let mut c = seed_doc_chunks(&t.path().join(name), &chunks);
        let cache = EmbedCache::open(
            &t.path().join(format!("{name}.cache")),
            CacheConfig::default(),
        )
        .unwrap();
        let before = signatures();
        rebuild_batches_with_encoder(
            &mut c,
            models,
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut make_fake_encoder(Arc::new(AtomicUsize::new(0))),
        )
        .unwrap();
        (rows(&c), signatures() - before)
    };

    let (both, signed) = cold("both.db", &models);
    // One scan hashes each chunk once for both models; each model then checks the text it encodes against its signature (#1118).
    assert_eq!(
        signed,
        40 + 2 * 40,
        "scan once, then one check per encoded entry"
    );
    assert_eq!(both.len(), 80);
    let (first, _) = cold("first.db", &models[..1]);
    let (second, _) = cold("second.db", &models[1..]);
    let separate: Vec<_> = first.into_iter().chain(second).collect();
    let mut both_sorted = both;
    both_sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    let mut separate_sorted = separate;
    separate_sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    assert_eq!(both_sorted, separate_sorted);

    // A second run over the finished database reuses every vector and hashes zero chunks via the journal (#737).
    let mut c = seed_doc_chunks(&t.path().join("warm.db"), &chunks);
    let cache = EmbedCache::open(&t.path().join("warm.cache"), CacheConfig::default()).unwrap();
    rebuild_batches_with_encoder(
        &mut c,
        &models,
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    let before = signatures();
    let r = rebuild_batches_with_encoder(
        &mut c,
        &models,
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r["embedded"], 0);
    assert_eq!(
        signatures() - before,
        0,
        "journal fast path hashes no chunks on a clean warm corpus"
    );
}

#[test]
fn rebuild_fingerprint_keeps_the_corpus_snapshot_during_a_concurrent_write() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("snapshot.sqlite");
    let reader = crate::store::open(&db_path, true).unwrap();
    let writer = crate::store::open(&db_path, true).unwrap();
    let snapshot = read_snapshot(&reader).unwrap().unwrap();
    assert_eq!(
        corpus_rebuild_fingerprint(&snapshot).unwrap().source_count,
        0
    );

    writer.execute(
        "INSERT INTO sources(root,path,extractor,sha256,revision,status) VALUES ('r','a.md','md','s',1,'indexed')",
        [],
    ).unwrap();

    assert_eq!(
        rebuild_fingerprint(&snapshot, "model")
            .unwrap()
            .source_count,
        0
    );
    drop(snapshot);
    assert_eq!(
        rebuild_fingerprint(&reader, "model").unwrap().source_count,
        1
    );
}

#[test]
fn multi_model_rebuild_refreshes_corpus_between_models() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let m1 = make_synthetic_model(t.path(), "mm-refresh-a", 4);
    let m2 = make_synthetic_model(t.path(), "mm-refresh-b", 4);
    let models = [m1.clone(), m2.clone()];
    let (id1, _) = identity(&m1).unwrap();
    let (id2, _) = identity(&m2).unwrap();
    let db_path = t.path().join("mm_refresh.db");
    let mut c = seed_doc_chunks(&db_path, &[("One", "initial chunk")]);
    let cache = EmbedCache::open(&t.path().join("mm.cache"), CacheConfig::default()).unwrap();

    let writer = crate::store::open(&db_path, true).unwrap();
    let mut inserted = false;
    let mut inner = make_fake_encoder(Arc::new(AtomicUsize::new(0)));
    let mut encoder = |model: &Path, texts: &[String], role: &str| {
        let out = inner(model, texts, role)?;
        if !inserted {
            inserted = true;
            writer
                .execute(
                    "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r','b.md','hb',1,'indexed','md')",
                    [],
                )
                .unwrap();
            let sid = writer.last_insert_rowid();
            crate::store::add_chunk(&writer, sid, "Two", None, 1, "concurrent chunk", "").unwrap();
        }
        Ok(out)
    };

    rebuild_batches_with_encoder(
        &mut c,
        &models,
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut encoder,
    )
    .unwrap();

    let m1_count: i64 = c
        .query_row(
            "SELECT count(*) FROM embeddings WHERE model=?1",
            [&id1],
            |r| r.get(0),
        )
        .unwrap();
    let m2_count: i64 = c
        .query_row(
            "SELECT count(*) FROM embeddings WHERE model=?1",
            [&id2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(m1_count, 1);
    assert_eq!(
        m2_count, 2,
        "second model must see the chunk added concurrently during model 1"
    );
}

#[test]
fn multi_model_full_scan_holds_one_batch_of_text_not_the_corpus() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let models = [
        make_synthetic_model(t.path(), "held-a", DIM),
        make_synthetic_model(t.path(), "held-b", DIM),
    ];
    // Returns (peak heap growth, bytes of chunk text) for a cold two-model rebuild of `count` chunks of ~4 KB.
    let measure = |name: &str, count: usize| -> (isize, usize) {
        let texts: Vec<(String, String)> = (0..count)
            .map(|i| (format!("Heading {i}"), format!("Section {i}. ").repeat(300)))
            .collect();
        let text_bytes: usize = texts.iter().map(|(h, b)| h.len() + b.len()).sum();
        let chunks: Vec<(&str, &str)> = texts
            .iter()
            .map(|(h, b)| (h.as_str(), b.as_str()))
            .collect();
        let mut c = seed_doc_chunks(&t.path().join(format!("{name}.db")), &chunks);
        let cache = EmbedCache::open(
            &t.path().join(format!("{name}.cache")),
            CacheConfig::default(),
        )
        .unwrap();
        let (report, grown) = heap::peak_growth(|| {
            rebuild_batches_with_encoder(
                &mut c,
                &models,
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut make_fake_encoder(Arc::new(AtomicUsize::new(0))),
            )
            .unwrap()
        });
        assert_eq!(report["embedded"], json!(2 * count));
        eprintln!("{name}: {count} chunks, {text_bytes} B text, peak heap growth {grown} B");
        (grown, text_bytes)
    };
    let (small, small_text) = measure("small", 600);
    let (large, large_text) = measure("large", 2400);
    assert!(
        large < large_text as isize / 4,
        "peak {large} B holds too much of the {large_text} B of chunk text"
    );
    assert!(
        large - small < (large_text - small_text) as isize / 4,
        "peak grew {} B with {} B more text: the rebuild holds the corpus",
        large - small,
        large_text - small_text
    );
}

#[test]
fn a_chunk_edited_after_planning_pauses_and_the_next_run_stores_its_new_text() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let models = [
        make_synthetic_model(t.path(), "edit-a", 4),
        make_synthetic_model(t.path(), "edit-b", 4),
    ];
    // More chunks than one encode batch, so the edited chunk is read again only after the first batch was encoded.
    let texts: Vec<(String, String)> = (0..BATCH + 6)
        .map(|i| (format!("Heading {i}"), format!("Body {i} of the corpus.")))
        .collect();
    let chunks: Vec<(&str, &str)> = texts
        .iter()
        .map(|(h, b)| (h.as_str(), b.as_str()))
        .collect();
    let db_path = t.path().join("edit.db");
    let mut c = seed_doc_chunks(&db_path, &chunks);
    let cache = EmbedCache::open(&t.path().join("edit.cache"), CacheConfig::default()).unwrap();
    let writer = crate::store::open(&db_path, true).unwrap();
    let mut edited = false;
    let mut inner = make_fake_encoder(Arc::new(AtomicUsize::new(0)));
    let mut encoder = |model: &Path, texts: &[String], role: &str| {
        let out = inner(model, texts, role)?;
        if !edited {
            edited = true;
            writer
                .execute(
                    "UPDATE chunks SET text='Edited after planning.' WHERE id=(SELECT max(id) FROM chunks)",
                    [],
                )
                .unwrap();
        }
        Ok(out)
    };
    let paused = rebuild_batches_with_encoder(
        &mut c,
        &models,
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut encoder,
    )
    .unwrap();
    assert_eq!(paused["paused"], json!(true));

    let finished = rebuild_batches_with_encoder(
        &mut c,
        &models,
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut make_fake_encoder(Arc::new(AtomicUsize::new(0))),
    )
    .unwrap();
    assert!(finished.get("paused").is_none(), "{finished}");
    let last_id: i64 = c
        .query_row("SELECT max(id) FROM chunks", [], |r| r.get(0))
        .unwrap();
    let stored: String = c
        .query_row(
            "SELECT signature FROM embeddings WHERE model=?1 AND kind='chunk' AND id=?2",
            params![identity(&models[0]).unwrap().0, last_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stored,
        chunk_signature(&chunk_text(
            &format!("Heading {}", BATCH + 5),
            "Edited after planning."
        )),
        "the edited chunk is stored under the signature of its current text"
    );
}

#[test]
fn prepare_shortlist_uses_json_each_plan() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(crate::semantic::MIGRATION).unwrap();
    let stmt = crate::semantic::fuse::prepare_shortlist(&c).unwrap();
    let sql = stmt.expanded_sql().unwrap_or_default();
    assert!(
        sql.contains("json_each"),
        "prepare_shortlist must use json_each to avoid statement cache churn: {sql}"
    );
}

#[test]
fn take_unmatched_moves_last_hit_and_preserves_duplicates_and_order() {
    let dir = tempfile::tempdir().unwrap();
    let cache = crate::embed_cache::EmbedCache::open(
        &dir.path().join("cache.sqlite"),
        crate::embed_cache::CacheConfig::default(),
    )
    .unwrap();
    let identity = "model-parity".to_owned();
    let helper = "helper-v1";
    let dim = 4;
    let to_blob = |xs: &[f32]| -> Vec<u8> {
        let max = xs.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        let scale = max / 127.0;
        let mut b = Vec::with_capacity(4 + xs.len());
        b.extend_from_slice(&scale.to_le_bytes());
        let qs: Vec<i8> = xs
            .iter()
            .map(|&x| (x / scale).round().clamp(-127.0, 127.0) as i8)
            .collect();
        let norm = qs
            .iter()
            .map(|&x| (x as f32) * (x as f32))
            .sum::<f32>()
            .sqrt();
        let unit_scale = 1.0 / norm;
        b[..4].copy_from_slice(&unit_scale.to_le_bytes());
        b.extend(qs.into_iter().map(|q| q as u8));
        b
    };
    let vec_a = to_blob(&[1.0, 2.0, 3.0, 4.0]);
    let vec_b = to_blob(&[5.0, 6.0, 7.0, 8.0]);
    let written = cache
        .put_batch(
            &identity,
            helper,
            dim,
            &[("sig-a", vec_a.as_slice()), ("sig-b", vec_b.as_slice())],
        )
        .unwrap();
    assert_eq!(written, 2);

    let unmatched = vec![
        (1, "sig-a".to_owned(), true),
        (2, "sig-miss".to_owned(), true),
        (3, "sig-b".to_owned(), true),
        (4, "sig-a".to_owned(), true),
        (5, "sig-uncache".to_owned(), false),
        (6, "sig-a".to_owned(), true),
    ];
    let mut plan = ModelSyncPlan {
        identity,
        manifest: String::new(),
        dim,
        need_model_reset: false,
        sig_updates: Vec::new(),
        reused_copies: Vec::new(),
        removals: Vec::new(),
        pending: Vec::new(),
        total: unmatched.len(),
        reused: 0,
        cache_hits: 0,
        cache_misses: 0,
    };
    plan.take_unmatched(unmatched, Some(&cache), helper, None);

    assert_eq!(plan.reused, 4);
    assert_eq!(plan.cache_hits, 4);
    assert_eq!(plan.cache_misses, 1);
    assert_eq!(
        plan.reused_copies,
        vec![
            (1, "sig-a".to_owned(), vec_a.clone()),
            (3, "sig-b".to_owned(), vec_b),
            (4, "sig-a".to_owned(), vec_a.clone()),
            (6, "sig-a".to_owned(), vec_a),
        ]
    );
    let pending_ids: Vec<(i64, &str, bool)> = plan
        .pending
        .iter()
        .map(|p| (p.id, p.signature.as_str(), p.cacheable))
        .collect();
    assert_eq!(
        pending_ids,
        vec![(2, "sig-miss", true), (5, "sig-uncache", false)]
    );
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn bench_take_unmatched_warm_cache() {
    let dir = tempfile::tempdir().unwrap();
    let cache = crate::embed_cache::EmbedCache::open(
        &dir.path().join("bench-cache.sqlite"),
        crate::embed_cache::CacheConfig::default(),
    )
    .unwrap();
    let identity = "model-bench".to_owned();
    let helper = "helper-v1";
    let dim = 768usize;
    let vec_bytes = 4 + dim;
    let n = 4000usize;
    let iters = 5usize;

    let make_unmatched = |unique: bool| -> Vec<UnmatchedChunk> {
        (0..n)
            .map(|i| {
                let k = if unique { i } else { i % (n / 2) };
                (i as i64, format!("sig-{k:06}"), true)
            })
            .collect()
    };

    let entries: Vec<(String, Vec<u8>)> = (0..n)
        .map(|i| {
            let mut blob = Vec::with_capacity(vec_bytes);
            blob.extend_from_slice(&(1.0f32 / 100.0).to_le_bytes());
            blob.resize(vec_bytes, 0);
            blob[4 + (i % dim)] = 100;
            (format!("sig-{i:06}"), blob)
        })
        .collect();
    let entry_refs: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    cache
        .put_batch(&identity, helper, dim, &entry_refs)
        .unwrap();

    for (label, unique) in [("unique", true), ("repeated-50pct", false)] {
        let mut total_ms = 0.0f64;
        let mut copies_bytes = 0usize;
        for _ in 0..iters {
            let unmatched = make_unmatched(unique);
            let unique_sigs = if unique { n } else { n / 2 };
            copies_bytes = (n - unique_sigs) * vec_bytes;
            let mut plan = ModelSyncPlan {
                identity: identity.clone(),
                manifest: String::new(),
                dim,
                need_model_reset: false,
                sig_updates: Vec::new(),
                reused_copies: Vec::with_capacity(n),
                removals: Vec::new(),
                pending: Vec::new(),
                total: n,
                reused: 0,
                cache_hits: 0,
                cache_misses: 0,
            };
            let t0 = std::time::Instant::now();
            plan.take_unmatched(unmatched, Some(&cache), helper, None);
            total_ms += t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(plan.cache_hits, n);
        }
        let clone_all_bytes = n * vec_bytes;
        println!(
            "bench_take_unmatched_warm_cache[{label}]: avg={:.2}ms (n={n}, dim={dim}), copied={}B vs clone_all={}B",
            total_ms / iters as f64,
            copies_bytes,
            clone_all_bytes,
        );
    }
}

#[test]
fn in_placeholders_lists_one_marker_per_id() {
    assert_eq!(in_placeholders(0), "");
    assert_eq!(in_placeholders(1), "?");
    assert_eq!(in_placeholders(3), "?,?,?");
}

#[test]
fn pending_duplicate_chunks_encode_once_and_populate_all_rows() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m-dup", DIM);
    let (model_id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

    let n = 5usize;
    let chunks: Vec<(&str, &str)> = vec![("Boilerplate", "Identical chunk body across files."); n];
    let mut c = seed_doc_chunks(&t.path().join("dup.db"), &chunks);

    let invocations = Arc::new(AtomicUsize::new(0));
    let texts_encoded = Arc::new(AtomicUsize::new(0));
    let mut inner = make_fake_encoder(Arc::clone(&texts_encoded));
    let inv = Arc::clone(&invocations);
    let mut fake = move |path: &Path, texts: &[String], kind: &str| {
        inv.fetch_add(1, Ordering::SeqCst);
        inner(path, texts, kind)
    };

    let report = rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    assert_eq!(
        invocations.load(Ordering::SeqCst),
        1,
        "identical chunks must invoke encode_fn once"
    );
    assert_eq!(
        texts_encoded.load(Ordering::SeqCst),
        1,
        "identical chunks must encode a single unique text"
    );
    assert_eq!(report["embedded"], n);
    assert_eq!(report["models"][0]["reused"], 0);
    assert_eq!(report["cache_hits"], 0);
    assert_eq!(report["cache_misses"], n);
    assert_eq!(
        cache.stats().unwrap().entries,
        1,
        "coalesced signature must be written once to embed-cache.db"
    );
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    let vectors: Vec<Vec<u8>> = c
        .prepare("SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' ORDER BY id")
        .unwrap()
        .query_map([&model_id], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(vectors.len(), n);
    assert!(!vectors[0].is_empty());
    for (i, vec_bytes) in vectors.iter().enumerate().skip(1) {
        assert_eq!(
            vec_bytes, &vectors[0],
            "row {i} must be byte-identical to row 0"
        );
    }
}

#[test]
fn mixed_cacheable_and_non_cacheable_duplicates_encode_once_without_cache_leak() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m-priv", DIM);
    let (model_id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

    let add_public = |c: &Connection, sid: i64, heading: &str, text: &str| {
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'docs',?2,'h',1,'indexed','utf8-v3')",
            params![sid, format!("docs/pub-{sid}.md")],
        )
        .unwrap();
        crate::store::add_chunk(c, sid, heading, None, 1, text, heading).unwrap();
    };
    let add_personal = |c: &Connection, sid: i64, heading: &str, text: &str| {
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'memory:a',?2,'h',1,'indexed','memory-v1')",
            params![sid, format!("memory:{sid}")],
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories VALUES(?1,'fact','personal','2026-12-25',NULL,NULL)",
            params![sid],
        )
        .unwrap();
        crate::store::add_chunk(c, sid, heading, None, 1, text, heading).unwrap();
    };

    // Case 1: cacheable=true first, cacheable=false second; neither must leak into embed-cache.db.
    let shared_a = "Shared text with private duplicate alpha.";
    let sig_a = chunk_vector_signature("Memory", shared_a);
    let mut c1 = crate::store::open(&t.path().join("mix1.db"), true).unwrap();
    add_public(&c1, 1, "Memory", shared_a);
    add_personal(&c1, 2, "Memory", shared_a);

    let invocations = Arc::new(AtomicUsize::new(0));
    let texts_encoded = Arc::new(AtomicUsize::new(0));
    let mut inner = make_fake_encoder(Arc::clone(&texts_encoded));
    let inv = Arc::clone(&invocations);
    let mut fake = move |path: &Path, texts: &[String], kind: &str| {
        inv.fetch_add(1, Ordering::SeqCst);
        inner(path, texts, kind)
    };

    let r1 = rebuild_batches_with_encoder(
        &mut c1,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert_eq!(texts_encoded.load(Ordering::SeqCst), 1);
    assert_eq!(r1["embedded"], 2);
    assert_eq!(r1["cache_hits"], 0);
    assert_eq!(r1["cache_misses"], 1);
    assert_eq!(
        cache.stats().unwrap().entries,
        0,
        "mixed group containing cacheable=false must never write to embed-cache.db"
    );
    let v1: Vec<u8> = c1
        .query_row(
            "SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND id=1",
            [&model_id],
            |r| r.get(0),
        )
        .unwrap();
    let v2: Vec<u8> = c1
        .query_row(
            "SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND id=2",
            [&model_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v1, v2);

    // Case 2: reversed order (cacheable=false first, cacheable=true second).
    let shared_b = "Shared text with private duplicate beta.";
    let sig_b = chunk_vector_signature("Memory", shared_b);
    let mut c2 = crate::store::open(&t.path().join("mix2.db"), true).unwrap();
    add_personal(&c2, 1, "Memory", shared_b);
    add_public(&c2, 2, "Memory", shared_b);

    invocations.store(0, Ordering::SeqCst);
    texts_encoded.store(0, Ordering::SeqCst);
    let r2 = rebuild_batches_with_encoder(
        &mut c2,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert_eq!(texts_encoded.load(Ordering::SeqCst), 1);
    assert_eq!(r2["embedded"], 2);
    assert_eq!(cache.stats().unwrap().entries, 0);
    assert!(
        cache
            .get_batch(&model_id, embedding_recipe(), DIM, &[&sig_a, &sig_b])
            .hits
            .is_empty()
    );

    // Case 3: pre-seeded embed-cache.db must serve ONLY the cacheable chunk, never the personal one.
    let seeded_blob =
        crate::semantic::quant::quantize(&deterministic_vec(&model_id, "sentinel-seeded", DIM));
    cache
        .put_batch(
            &model_id,
            embedding_recipe(),
            DIM,
            &[(&sig_a, seeded_blob.as_slice())],
        )
        .unwrap();
    let mut c3 = crate::store::open(&t.path().join("mix3.db"), true).unwrap();
    add_public(&c3, 1, "Memory", shared_a);
    add_personal(&c3, 2, "Memory", shared_a);

    invocations.store(0, Ordering::SeqCst);
    texts_encoded.store(0, Ordering::SeqCst);
    let r3 = rebuild_batches_with_encoder(
        &mut c3,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(r3["cache_hits"], 1);
    assert_eq!(r3["cache_misses"], 0);
    assert_eq!(r3["models"][0]["reused"], 1);
    assert_eq!(r3["embedded"], 1);
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert_eq!(texts_encoded.load(Ordering::SeqCst), 1);

    let pub_vec: Vec<u8> = c3
        .query_row(
            "SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND id=1",
            [&model_id],
            |r| r.get(0),
        )
        .unwrap();
    let priv_vec: Vec<u8> = c3
        .query_row(
            "SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND id=2",
            [&model_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        pub_vec, seeded_blob,
        "cacheable chunk should reuse cached vector"
    );
    assert_ne!(
        priv_vec, seeded_blob,
        "non-cacheable chunk must never read from embed-cache.db"
    );
    assert_eq!(
        priv_vec, v1,
        "non-cacheable chunk must be freshly encoded in memory"
    );
    let after = cache.get_batch(&model_id, embedding_recipe(), DIM, &[&sig_a]);
    assert_eq!(
        after.hits.get(&sig_a),
        Some(&seeded_blob),
        "non-cacheable chunk must never overwrite embed-cache.db"
    );
}

#[test]
fn mid_batch_pause_and_resume_with_duplicate_chunks_completes_cleanly() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m-pause", DIM);
    let (model_id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

    // Build 70 unique signatures (BATCH=64 in batch 0, 6 in batch 1) plus duplicates:
    // - group 0 has 3 targets: first chunk, middle chunk, and very last chunk (cross-batch boundary)
    // - tail group 65 has 3 targets all in batch 1
    let unique_count = crate::semantic::BATCH + 6;
    let build_wave = |prefix: &str| -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::with_capacity(unique_count + 4);
        let head_dup = format!("{prefix}-dup-head");
        let tail_dup = format!("{prefix}-dup-tail");
        out.push(("H".into(), head_dup.clone()));
        for i in 1..crate::semantic::BATCH {
            if i == 10 {
                out.push(("H".into(), head_dup.clone()));
            }
            out.push(("H".into(), format!("{prefix}-u-{i}")));
        }
        for i in crate::semantic::BATCH..unique_count {
            if i == crate::semantic::BATCH + 1 {
                out.push(("H".into(), tail_dup.clone()));
                out.push(("H".into(), tail_dup.clone()));
                out.push(("H".into(), tail_dup.clone()));
            } else {
                out.push(("H".into(), format!("{prefix}-u-{i}")));
            }
        }
        // Final chunk duplicates group 0 across the batch boundary.
        out.push(("H".into(), head_dup));
        out
    };

    let wave1 = build_wave("w1");
    let wave1_refs: Vec<(&str, &str)> = wave1
        .iter()
        .map(|(h, body)| (h.as_str(), body.as_str()))
        .collect();
    let mut c = seed_doc_chunks(&t.path().join("pause.db"), &wave1_refs);
    let wave1_total = wave1.len();

    let texts_encoded = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&texts_encoded));

    // Phase 1: full-scan pause after 1 batch (max_batches = 1).
    let paused = rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        1,
        &mut fake,
    );
    assert!(paused.is_err(), "max_batches=1 must stop before batch 2");
    assert_eq!(texts_encoded.load(Ordering::SeqCst), crate::semantic::BATCH);
    assert!(
        needs_rebuild(&c, std::slice::from_ref(&model)).unwrap(),
        "paused rebuild must not mark state clean"
    );

    // All 3 copies of w1-dup-head were committed atomically in batch 0.
    let sig_w1_head = chunk_vector_signature("H", "w1-dup-head");
    let head_vecs: Vec<Vec<u8>> = c
        .prepare("SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND signature=?2")
        .unwrap()
        .query_map(params![&model_id, &sig_w1_head], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(head_vecs.len(), 3);
    assert_eq!(head_vecs[0], head_vecs[1]);
    assert_eq!(head_vecs[0], head_vecs[2]);

    let mid_count: i64 = c
        .query_row(
            "SELECT count(*) FROM embeddings WHERE model=?1 AND kind='chunk'",
            [&model_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mid_count as usize, crate::semantic::BATCH + 2);

    // Resume full-scan rebuild to completion.
    texts_encoded.store(0, Ordering::SeqCst);
    let resumed = rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(texts_encoded.load(Ordering::SeqCst), 6);
    assert_eq!(resumed["embedded"], 8);
    assert_eq!(resumed["models"][0]["reused"], crate::semantic::BATCH + 2);
    assert!(
        !needs_rebuild(&c, std::slice::from_ref(&model)).unwrap(),
        "state must be marked clean only after full completion"
    );

    let full_count: i64 = c
        .query_row(
            "SELECT count(*) FROM embeddings WHERE model=?1 AND kind='chunk'",
            [&model_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(full_count as usize, wave1_total);
    let sig_w1_tail = chunk_vector_signature("H", "w1-dup-tail");
    let tail_vecs: Vec<Vec<u8>> = c
        .prepare("SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND signature=?2")
        .unwrap()
        .query_map(params![&model_id, &sig_w1_tail], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(tail_vecs.len(), 3);
    assert_eq!(tail_vecs[0], tail_vecs[1]);
    assert_eq!(tail_vecs[0], tail_vecs[2]);

    // Phase 2: incremental journal-mode pause (max_batches = 1) and resume with duplicates.
    let wave2 = build_wave("w2");
    {
        let tx = c.transaction().unwrap();
        for (i, (heading, body)) in wave2.iter().enumerate() {
            let sid = 1_000 + i as i64;
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'docs',?2,'h',1,'indexed','utf8-v3')",
                params![sid, format!("docs/w2-{i}.md")],
            )
            .unwrap();
            crate::store::add_chunk(&tx, sid, heading, None, 1, body, heading).unwrap();
        }
        tx.commit().unwrap();
    }
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    texts_encoded.store(0, Ordering::SeqCst);
    let j_paused = rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        1,
        &mut fake,
    );
    assert!(j_paused.is_err());
    assert_eq!(texts_encoded.load(Ordering::SeqCst), crate::semantic::BATCH);
    assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    let sig_w2_head = chunk_vector_signature("H", "w2-dup-head");
    let w2_head_vecs: Vec<Vec<u8>> = c
        .prepare("SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND signature=?2")
        .unwrap()
        .query_map(params![&model_id, &sig_w2_head], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(w2_head_vecs.len(), 3);
    assert_eq!(w2_head_vecs[0], w2_head_vecs[1]);
    assert_eq!(w2_head_vecs[0], w2_head_vecs[2]);

    texts_encoded.store(0, Ordering::SeqCst);
    let j_resumed = rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    assert_eq!(texts_encoded.load(Ordering::SeqCst), 6);
    assert_eq!(j_resumed["embedded"], 8);
    assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

    let total_count: i64 = c
        .query_row(
            "SELECT count(*) FROM embeddings WHERE model=?1 AND kind='chunk'",
            [&model_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(total_count as usize, wave1_total + wave2.len());
    let sig_w2_tail = chunk_vector_signature("H", "w2-dup-tail");
    let w2_tail_vecs: Vec<Vec<u8>> = c
        .prepare("SELECT vector FROM embeddings WHERE model=?1 AND kind='chunk' AND signature=?2")
        .unwrap()
        .query_map(params![&model_id, &sig_w2_tail], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(w2_tail_vecs.len(), 3);
    assert_eq!(w2_tail_vecs[0], w2_tail_vecs[1]);
    assert_eq!(w2_tail_vecs[0], w2_tail_vecs[2]);
}

mod shadow_tests {
    use super::super::shadow::{
        ActivationFault, CleanupScope, HeldOutQuery, MismatchPolicy, ShadowBatchRequest,
        ShadowFingerprint, ShadowState, ShadowVectorInput, ShadowVerifyConfig,
        activate_shadow_space, activate_shadow_space_with_fault, cleanup_shadow_space,
        compute_corpus_generation, inspect_shadow_space, missing_shadow_entries,
        rollback_shadow_space, shadow_tables_present, stage_shadow_batch,
        stage_shadow_batch_stopping, verify_shadow_space,
    };
    use crate::semantic::embed_cache_tests::{deterministic_vec, seed_doc_chunks};
    use crate::semantic::{chunk_vector_signature, quantize_vector, record_signature};
    use rusqlite::{Connection, params};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    pub(super) fn seed_corpus_with_records(
        db_path: &Path,
        n_chunks: usize,
        n_records: usize,
    ) -> Connection {
        let owned: Vec<(String, String)> = (0..n_chunks)
            .map(|i| {
                (
                    format!("Section {i}"),
                    format!("Shadow corpus chunk {i} about retrieval indexing and verification."),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(h, t)| (h.as_str(), t.as_str()))
            .collect();
        let c = seed_doc_chunks(db_path, &refs);
        let tx = c.unchecked_transaction().unwrap();
        for i in 0..n_records {
            let id = i as i64 + 1;
            tx.execute(
                "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision)
                 VALUES(?1,?2,?3,?4,'validated',1)",
                params![
                    id,
                    format!("fp-{id}"),
                    format!(
                        "{{\"technology\":\"footnote\",\"symptom\":\"s{id}\",\"root_cause\":\"rc{id}\",\"remediation\":\"fix{id}\"}}"
                    ),
                    format!("rsha-{id}"),
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        c
    }

    fn unit_basis_vec(dim: usize, hot: usize, bias: f64) -> Vec<f64> {
        let mut v = vec![0.0f64; dim];
        v[hot % dim] = 1.0;
        v[(hot + 1) % dim] = bias;
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        v.iter_mut().for_each(|x| *x /= norm);
        v
    }

    pub(super) fn build_inputs_for_corpus(
        c: &Connection,
        seed: &str,
        dim: usize,
        orthogonal_basis: bool,
    ) -> (Vec<ShadowVectorInput>, usize, usize) {
        let mut out = Vec::new();
        let mut n_chunks = 0usize;
        {
            let mut s = c
                .prepare(
                    "SELECT c.id, c.heading, c.text
                     FROM chunks c JOIN sources s ON s.id=c.source_id
                     WHERE s.status='indexed' ORDER BY c.id",
                )
                .unwrap();
            let mut rows = s.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                let id: i64 = r.get(0).unwrap();
                let h: String = r.get(1).unwrap();
                let t: String = r.get(2).unwrap();
                let vector = if orthogonal_basis {
                    unit_basis_vec(dim, (id - 1) as usize, 0.15)
                } else {
                    deterministic_vec(seed, &format!("{h}\n{t}"), dim)
                        .into_iter()
                        .map(f64::from)
                        .collect()
                };
                out.push(ShadowVectorInput {
                    kind: "chunk".to_owned(),
                    id,
                    signature: chunk_vector_signature(&h, &t),
                    vector: crate::semantic::quant::quantize(&vector),
                });
                n_chunks += 1;
            }
        }
        let mut n_records = 0usize;
        {
            let mut s = c
                .prepare("SELECT id, payload_sha256, revision FROM records ORDER BY id")
                .unwrap();
            let mut rows = s.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                let id: i64 = r.get(0).unwrap();
                let sha: String = r.get(1).unwrap();
                let rev: i64 = r.get(2).unwrap();
                let vector = deterministic_vec(seed, &format!("{sha}:{rev}"), dim);
                out.push(ShadowVectorInput {
                    kind: "record".to_owned(),
                    id,
                    signature: record_signature(&sha, rev),
                    vector: crate::semantic::quant::quantize(&vector),
                });
                n_records += 1;
            }
        }
        (out, n_chunks, n_records)
    }

    pub(super) fn install_active_model(
        c: &Connection,
        model_id: &str,
        manifest: &str,
        helper: &str,
        dim: usize,
        entries: &[ShadowVectorInput],
    ) {
        c.execute(
            "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension)
             VALUES(?1,?2,?3,?4)",
            params![model_id, manifest, helper, dim as i64],
        )
        .unwrap();
        let mut stmt = c
            .prepare(
                "INSERT INTO embeddings(model, kind, id, signature, vector) VALUES(?1,?2,?3,?4,?5)",
            )
            .unwrap();
        for e in entries {
            stmt.execute(params![model_id, e.kind, e.id, e.signature, e.vector])
                .unwrap();
        }
    }

    fn snapshot_active_model(
        c: &Connection,
        model_id: &str,
    ) -> Vec<(String, i64, String, Vec<u8>)> {
        let mut s = c
            .prepare(
                "SELECT kind, id, signature, vector FROM embeddings
                 WHERE model=?1 ORDER BY kind, id",
            )
            .unwrap();
        s.query_map([model_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    pub(super) fn fp(
        model_id: &str,
        sha: &str,
        helper: &str,
        schema: i64,
        corpus_gen: i64,
    ) -> ShadowFingerprint {
        ShadowFingerprint {
            model_id: model_id.to_owned(),
            model_sha256: sha.to_owned(),
            helper_hash: helper.to_owned(),
            schema_version: schema,
            corpus_generation: corpus_gen,
        }
    }

    pub(super) fn held_out_basis_queries(dim: usize, count: usize) -> Vec<HeldOutQuery> {
        (0..count)
            .map(|i| HeldOutQuery {
                query_id: format!("q-{i}"),
                query_vector: unit_basis_vec(dim, i, 0.15),
                baseline_query_vector: None,
                expected_chunk_ids: vec![i as i64 + 1],
                top_k: 3,
            })
            .collect()
    }

    #[test]
    fn lazy_tables_absent_on_default_db_opens_and_read_calls() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("default.db");
        let c = seed_corpus_with_records(&db_path, 4, 1);

        let schema_ver: i64 = c
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(schema_ver, crate::store::SCHEMA);
        assert!(!shadow_tables_present(&c).unwrap());
        assert!(inspect_shadow_space(&c, "model-b").unwrap().is_none());
        let cleaned = cleanup_shadow_space(&c, "model-b", CleanupScope::All).unwrap();
        assert_eq!(cleaned.shadow_vectors_deleted, 0);
        assert_eq!(cleaned.shadow_spaces_deleted, 0);
        assert_eq!(cleaned.rollback_rows_deleted, 0);

        let missing = missing_shadow_entries(&c, "model-b").unwrap();
        assert_eq!(missing.len(), 5);
        assert!(
            activate_shadow_space(&c, &fp("model-b", "sha", "h", 6, 1), None).is_err(),
            "activation without shadow tables must fail"
        );
        assert!(
            !shadow_tables_present(&c).unwrap(),
            "read/cleanup/failed-activate must never lazily create shadow tables"
        );
        for table in [
            "embedding_shadow_spaces",
            "shadow_embeddings",
            "embedding_rollback_spaces",
        ] {
            assert!(!crate::store::table_exists(&c, table).unwrap());
        }
    }

    #[test]
    fn batch_crash_resumes_idempotently_at_first_missing_chunk() {
        let t = tempfile::tempdir().unwrap();
        let c = seed_corpus_with_records(&t.path().join("resume.db"), 20, 5);
        let dim = 16usize;
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let f = fp(
            "model-b",
            "sha-b",
            "helper-v1",
            crate::store::SCHEMA,
            corpus_gen,
        );
        let (entries, n_chunks, n_records) = build_inputs_for_corpus(&c, "b", dim, false);
        assert_eq!(entries.len(), 25);

        let req = ShadowBatchRequest {
            fingerprint: &f,
            manifest: r#"{"runtime":"onnx","id":"b"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };

        // Crash after 2 committed batches (8 vectors persisted).
        let err = stage_shadow_batch_stopping(&c, &req, &entries, 2)
            .expect_err("must stop after max_batches=2");
        assert!(err.to_string().contains("interrupted after 2 batches"));

        let staged_after_crash: i64 = c
            .query_row(
                "SELECT count(*) FROM shadow_embeddings WHERE model_id='model-b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(staged_after_crash, 8);

        let missing = missing_shadow_entries(&c, "model-b").unwrap();
        assert_eq!(missing.len(), 17);
        assert_eq!(missing[0].kind, "chunk");
        assert_eq!(missing[0].id, 9, "must resume at the first missing chunk");

        // Replaying all 25 entries skips the 8 durable entries and commits only the 17 missing ones.
        let report = stage_shadow_batch(&c, &req, &entries).unwrap();
        assert!(!report.restarted);
        assert_eq!(report.skipped_existing, 8);
        assert_eq!(report.staged_now, 17);
        assert_eq!(report.total_staged, 25);
        assert_eq!(report.total_expected, 25);
        assert_eq!(report.state, ShadowState::Staging);
        assert!(missing_shadow_entries(&c, "model-b").unwrap().is_empty());

        // Re-running again is a pure idempotent no-op.
        let replay = stage_shadow_batch(&c, &req, &entries).unwrap();
        assert_eq!(replay.batches_committed, 0);
        assert_eq!(replay.staged_now, 0);
        assert_eq!(replay.skipped_existing, 25);

        // Conflicting vector for an existing entry fails closed.
        let mut bad = entries[0].clone();
        bad.vector = quantize_vector(&unit_basis_vec(dim, 7, 0.5));
        assert!(stage_shadow_batch(&c, &req, &[bad]).is_err());
    }

    #[test]
    fn fingerprint_mismatch_refuses_and_restarts_only_isolated_model() {
        let t = tempfile::tempdir().unwrap();
        let c = seed_corpus_with_records(&t.path().join("fp.db"), 6, 2);
        let dim = 16usize;
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let (a_entries, n_chunks, n_records) = build_inputs_for_corpus(&c, "a", dim, false);
        let (b_v1_entries, _, _) = build_inputs_for_corpus(&c, "b-v1", dim, false);
        let (b_v2_entries, _, _) = build_inputs_for_corpus(&c, "b-v2", dim, false);
        let (x_entries, _, _) = build_inputs_for_corpus(&c, "x", dim, false);

        install_active_model(&c, "model-a", r#"{"id":"a"}"#, "helper-v1", dim, &a_entries);
        let active_before = snapshot_active_model(&c, "model-a");

        // Stage unrelated shadow space `model-x` and initial `model-b` (v1).
        let fp_x = fp("model-x", "sha-x", "helper-v1", 6, corpus_gen);
        let req_x = ShadowBatchRequest {
            fingerprint: &fp_x,
            manifest: r#"{"id":"x"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };
        stage_shadow_batch(&c, &req_x, &x_entries).unwrap();

        let fp_b_v1 = fp("model-b", "sha-b1", "helper-v1", 6, corpus_gen);
        let req_b_v1 = ShadowBatchRequest {
            fingerprint: &fp_b_v1,
            manifest: r#"{"id":"b1"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };
        stage_shadow_batch(&c, &req_b_v1, &b_v1_entries[..4]).unwrap();

        // Each immutable fingerprint field mismatch must fail closed under MismatchPolicy::Refuse.
        let mismatched = [
            (
                "model_sha256",
                fp("model-b", "sha-b2", "helper-v1", 6, corpus_gen),
            ),
            (
                "helper_hash",
                fp("model-b", "sha-b1", "helper-v2", 6, corpus_gen),
            ),
            (
                "schema_version",
                fp("model-b", "sha-b1", "helper-v1", 7, corpus_gen),
            ),
            (
                "corpus_generation",
                fp("model-b", "sha-b1", "helper-v1", 6, corpus_gen + 1),
            ),
        ];
        for (field, bad_fp) in &mismatched {
            let req = ShadowBatchRequest {
                fingerprint: bad_fp,
                manifest: r#"{"id":"b1"}"#,
                dimension: dim,
                expected_chunks: n_chunks,
                expected_records: n_records,
                mismatch_policy: MismatchPolicy::Refuse,
                batch_size: 4,
            };
            let err = stage_shadow_batch(&c, &req, &b_v2_entries[..2])
                .expect_err("mismatch must refuse unsafe resume");
            assert!(
                err.to_string().contains(field),
                "expected '{field}' in error: {err}"
            );
        }

        // Isolated restart replaces ONLY `model-b`'s shadow rows; active `model-a` and shadow `model-x` stay untouched.
        let fp_b_v2 = fp("model-b", "sha-b2", "helper-v2", 6, corpus_gen);
        let req_b_v2 = ShadowBatchRequest {
            fingerprint: &fp_b_v2,
            manifest: r#"{"id":"b2"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::RestartIsolated,
            batch_size: 4,
        };
        let restarted = stage_shadow_batch(&c, &req_b_v2, &b_v2_entries).unwrap();
        assert!(restarted.restarted);
        assert_eq!(restarted.skipped_existing, 0);
        assert_eq!(restarted.staged_now, n_chunks + n_records);

        assert_eq!(snapshot_active_model(&c, "model-a"), active_before);
        let x_count: i64 = c
            .query_row(
                "SELECT count(*) FROM shadow_embeddings WHERE model_id='model-x'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(x_count as usize, n_chunks + n_records);
        let b_info = inspect_shadow_space(&c, "model-b").unwrap().unwrap();
        assert_eq!(b_info.fingerprint, fp_b_v2);
    }

    #[test]
    fn verification_gate_and_activation_fault_boundaries() {
        let t = tempfile::tempdir().unwrap();
        let c = seed_corpus_with_records(&t.path().join("verify.db"), 8, 2);
        let dim = 16usize;
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let (a_entries, n_chunks, n_records) = build_inputs_for_corpus(&c, "a", dim, true);
        let (b_entries, _, _) = build_inputs_for_corpus(&c, "b", dim, true);
        install_active_model(&c, "model-a", r#"{"id":"a"}"#, "h1", dim, &a_entries);
        let active_a = snapshot_active_model(&c, "model-a");

        let f = fp("model-b", "sha-b", "h2", 6, corpus_gen);
        let req = ShadowBatchRequest {
            fingerprint: &f,
            manifest: r#"{"id":"b"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };
        // Incomplete staging cannot verify or activate.
        stage_shadow_batch(&c, &req, &b_entries[..5]).unwrap();
        assert!(activate_shadow_space(&c, &f, Some("model-a")).is_err());

        let queries = held_out_basis_queries(dim, 4);
        let verify_cfg = ShadowVerifyConfig {
            fingerprint: &f,
            held_out: &queries,
            min_recall_at_k: 1.0,
            min_mrr: 0.9,
            max_rank_regression: Some(0.05),
        };
        let incomplete = verify_shadow_space(&c, &verify_cfg, Some("model-a")).unwrap();
        assert!(!incomplete.passed);
        assert!(!incomplete.complete);
        assert!(activate_shadow_space(&c, &f, Some("model-a")).is_err());

        // Complete staging, then verify poor quality threshold fails.
        stage_shadow_batch(&c, &req, &b_entries).unwrap();
        let bad_queries = vec![HeldOutQuery {
            query_id: "bad".to_owned(),
            query_vector: unit_basis_vec(dim, 7, 0.15),
            baseline_query_vector: None,
            expected_chunk_ids: vec![1],
            top_k: 1,
        }];
        let bad_quality_cfg = ShadowVerifyConfig {
            fingerprint: &f,
            held_out: &bad_queries,
            min_recall_at_k: 1.0,
            min_mrr: 1.0,
            max_rank_regression: None,
        };
        let bad_q = verify_shadow_space(&c, &bad_quality_cfg, Some("model-a")).unwrap();
        assert!(!bad_q.passed);
        assert!(!bad_q.quality_ok);

        // Corrupt one vector blob -> integrity fails.
        let saved_blob: Vec<u8> = c
            .query_row(
                "SELECT vector FROM shadow_embeddings WHERE model_id='model-b' AND kind='chunk' AND id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        c.execute(
            "UPDATE shadow_embeddings SET vector=X'00000000' WHERE model_id='model-b' AND kind='chunk' AND id=1",
            [],
        )
        .unwrap();
        let corrupt = verify_shadow_space(&c, &verify_cfg, Some("model-a")).unwrap();
        assert!(!corrupt.passed);
        assert!(!corrupt.integrity_ok);
        c.execute(
            "UPDATE shadow_embeddings SET vector=?1 WHERE model_id='model-b' AND kind='chunk' AND id=1",
            [saved_blob],
        )
        .unwrap();

        // Now full verification passes.
        let ok = verify_shadow_space(&c, &verify_cfg, Some("model-a")).unwrap();
        assert!(ok.passed, "failures: {:?}", ok.failures);
        assert!(ok.complete && ok.integrity_ok && ok.quality_ok);
        assert_eq!(ok.quality.recall_at_k, 1.0);
        assert_eq!(ok.quality.mrr, 1.0);
        assert_eq!(ok.quality.baseline_recall_at_k, Some(1.0));
        assert_eq!(
            inspect_shadow_space(&c, "model-b").unwrap().unwrap().state,
            ShadowState::Verified
        );

        // Faults at every activation boundary roll back cleanly with zero partial state.
        for fault in [
            ActivationFault::BeforeBackup,
            ActivationFault::AfterBackupBeforeSwap,
            ActivationFault::AfterSwapBeforeCommit,
        ] {
            assert!(activate_shadow_space_with_fault(&c, &f, Some("model-a"), fault).is_err());
            assert_eq!(snapshot_active_model(&c, "model-a"), active_a);
            assert!(snapshot_active_model(&c, "model-b").is_empty());
            let rb_rows: i64 = c
                .query_row("SELECT count(*) FROM embedding_rollback_spaces", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(rb_rows, 0);
            assert_eq!(
                inspect_shadow_space(&c, "model-b").unwrap().unwrap().state,
                ShadowState::Verified
            );
        }

        // Clean activation succeeds atomically.
        let act = activate_shadow_space(&c, &f, Some("model-a")).unwrap();
        assert_eq!(act.activated_model_id, "model-b");
        assert_eq!(act.replaced_model_id.as_deref(), Some("model-a"));
        assert_eq!(act.activated_vectors, n_chunks + n_records);
        assert_eq!(act.rollback_vectors_saved, n_chunks + n_records);
        assert!(snapshot_active_model(&c, "model-a").is_empty());
        assert_eq!(
            snapshot_active_model(&c, "model-b").len(),
            n_chunks + n_records
        );
    }

    #[test]
    fn activation_rejects_in_place_corpus_mutation_after_verify() {
        let t = tempfile::tempdir().unwrap();
        let c = seed_corpus_with_records(&t.path().join("drift.db"), 6, 2);
        let dim = 16usize;
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let (a_entries, n_chunks, n_records) = build_inputs_for_corpus(&c, "a", dim, true);
        let (b_entries, _, _) = build_inputs_for_corpus(&c, "b", dim, true);
        install_active_model(&c, "model-a", r#"{"id":"a"}"#, "h1", dim, &a_entries);
        let active_a = snapshot_active_model(&c, "model-a");

        let f = fp("model-b", "sha-b", "h2", 6, corpus_gen);
        let req = ShadowBatchRequest {
            fingerprint: &f,
            manifest: r#"{"id":"b"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };
        stage_shadow_batch(&c, &req, &b_entries).unwrap();
        let queries = held_out_basis_queries(dim, 4);
        let verify_cfg = ShadowVerifyConfig {
            fingerprint: &f,
            held_out: &queries,
            min_recall_at_k: 1.0,
            min_mrr: 0.9,
            max_rank_regression: None,
        };
        let ok = verify_shadow_space(&c, &verify_cfg, None).unwrap();
        assert!(ok.passed, "failures: {:?}", ok.failures);

        // Re-index chunk 1 in place: same chunk and staged counts, new content and revision.
        c.execute(
            "UPDATE chunks SET text='Rewritten after verification.' WHERE id=1",
            [],
        )
        .unwrap();
        c.execute("UPDATE sources SET revision=revision+1 WHERE id=1", [])
            .unwrap();
        let live_chunks: i64 = c
            .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(live_chunks as usize, n_chunks);
        assert_ne!(compute_corpus_generation(&c).unwrap(), corpus_gen);

        let err = activate_shadow_space(&c, &f, Some("model-a")).unwrap_err();
        assert!(
            err.to_string().contains("corpus generation drift"),
            "unexpected error: {err:#}"
        );
        assert_eq!(snapshot_active_model(&c, "model-a"), active_a);
        assert!(snapshot_active_model(&c, "model-b").is_empty());
        let rb_rows: i64 = c
            .query_row("SELECT count(*) FROM embedding_rollback_spaces", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rb_rows, 0);
        assert_eq!(
            inspect_shadow_space(&c, "model-b").unwrap().unwrap().state,
            ShadowState::Verified
        );
    }

    #[test]
    fn verify_baseline_excludes_vectors_of_deleted_or_non_indexed_sources() {
        let t = tempfile::tempdir().unwrap();
        let c = seed_corpus_with_records(&t.path().join("baseline.db"), 6, 0);
        let dim = 16usize;
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let (a_entries, n_chunks, n_records) = build_inputs_for_corpus(&c, "a", dim, true);
        let (b_entries, _, _) = build_inputs_for_corpus(&c, "b", dim, true);
        install_active_model(&c, "model-a", r#"{"id":"a"}"#, "h1", dim, &a_entries);

        // Stale baseline vectors: a chunk of a deleted source, and a chunk row that no longer
        // exists. Both sit exactly on the query direction, so they outrank the real chunk 1.
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor)
             VALUES(100,'docs','docs/gone.md','gone',1,'deleted','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 100, "Gone", None, 1, "Deleted source chunk.", "Gone").unwrap();
        let gone_chunk_id: i64 = c
            .query_row("SELECT max(id) FROM chunks", [], |r| r.get(0))
            .unwrap();
        let query_vec = unit_basis_vec(dim, 0, 0.5);
        let decoy = crate::semantic::quant::quantize(&query_vec);
        for id in [gone_chunk_id, 9_999] {
            c.execute(
                "INSERT INTO embeddings(model, kind, id, signature, vector)
                 VALUES('model-a','chunk',?1,'stale',?2)",
                params![id, decoy],
            )
            .unwrap();
        }

        let f = fp("model-b", "sha-b", "h2", 6, corpus_gen);
        let req = ShadowBatchRequest {
            fingerprint: &f,
            manifest: r#"{"id":"b"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };
        stage_shadow_batch(&c, &req, &b_entries).unwrap();
        let queries = vec![HeldOutQuery {
            query_id: "q-0".to_owned(),
            query_vector: query_vec,
            baseline_query_vector: None,
            expected_chunk_ids: vec![1],
            top_k: 1,
        }];
        let cfg = ShadowVerifyConfig {
            fingerprint: &f,
            held_out: &queries,
            min_recall_at_k: 1.0,
            min_mrr: 1.0,
            max_rank_regression: Some(0.0),
        };
        let report = verify_shadow_space(&c, &cfg, Some("model-a")).unwrap();
        assert_eq!(report.quality.baseline_recall_at_k, Some(1.0));
        assert_eq!(report.quality.baseline_mrr, Some(1.0));
        assert!(report.passed, "failures: {:?}", report.failures);
    }

    #[test]
    fn rollback_and_explicit_cleanup_never_auto_delete_previous_space() {
        let t = tempfile::tempdir().unwrap();
        let c = seed_corpus_with_records(&t.path().join("rb.db"), 6, 2);
        let dim = 16usize;
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let (a_entries, n_chunks, n_records) = build_inputs_for_corpus(&c, "a", dim, true);
        let (b_entries, _, _) = build_inputs_for_corpus(&c, "b", dim, true);
        install_active_model(&c, "model-a", r#"{"id":"a"}"#, "h1", dim, &a_entries);
        let active_a = snapshot_active_model(&c, "model-a");

        let f_b = fp("model-b", "sha-b", "h2", 6, corpus_gen);
        let req_b = ShadowBatchRequest {
            fingerprint: &f_b,
            manifest: r#"{"id":"b"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };
        stage_shadow_batch(&c, &req_b, &b_entries).unwrap();
        let queries = held_out_basis_queries(dim, 3);
        let vcfg = ShadowVerifyConfig {
            fingerprint: &f_b,
            held_out: &queries,
            min_recall_at_k: 1.0,
            min_mrr: 1.0,
            max_rank_regression: None,
        };
        assert!(verify_shadow_space(&c, &vcfg, None).unwrap().passed);
        activate_shadow_space(&c, &f_b, Some("model-a")).unwrap();

        // Previous space is preserved in embedding_rollback_spaces (never auto-deleted).
        let rb_count: i64 = c
            .query_row("SELECT count(*) FROM embedding_rollback_spaces", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rb_count as usize, n_chunks + n_records + 1); // +1 for __meta__ row
        let active_b = snapshot_active_model(&c, "model-b");
        assert_eq!(active_b.len(), n_chunks + n_records);

        // One-step rollback restores model-a byte-for-byte.
        let rb = rollback_shadow_space(&c, "model-b").unwrap();
        assert_eq!(rb.rolled_back_model_id, "model-b");
        assert_eq!(rb.restored_model_id, "model-a");
        assert_eq!(rb.restored_vectors, n_chunks + n_records);
        assert_eq!(snapshot_active_model(&c, "model-a"), active_a);
        assert!(snapshot_active_model(&c, "model-b").is_empty());

        // Rollback rows remain until explicit cleanup.
        let rb_after: i64 = c
            .query_row("SELECT count(*) FROM embedding_rollback_spaces", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rb_after as usize, n_chunks + n_records + 1);

        // ShadowOnly leaves rollback rows intact.
        let c1 = cleanup_shadow_space(&c, "model-b", CleanupScope::ShadowOnly).unwrap();
        assert_eq!(c1.shadow_vectors_deleted, n_chunks + n_records);
        assert_eq!(c1.shadow_spaces_deleted, 1);
        assert_eq!(c1.rollback_rows_deleted, 0);
        assert_eq!(snapshot_active_model(&c, "model-a"), active_a);

        // RollbackOnly deletes retained rollback rows while active model-a stays untouched.
        let c2 = cleanup_shadow_space(&c, "model-b", CleanupScope::RollbackOnly).unwrap();
        assert_eq!(c2.rollback_rows_deleted, n_chunks + n_records + 1);
        assert_eq!(snapshot_active_model(&c, "model-a"), active_a);

        // Same-model_id replacement (A v1 -> A v2 -> rollback to A v1).
        let (a_v2_entries, _, _) = build_inputs_for_corpus(&c, "a-v2", dim, true);
        let f_a2 = fp("model-a", "sha-a2", "h2", 6, corpus_gen);
        let req_a2 = ShadowBatchRequest {
            fingerprint: &f_a2,
            manifest: r#"{"id":"a-v2"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 4,
        };
        stage_shadow_batch(&c, &req_a2, &a_v2_entries).unwrap();
        let vcfg_a2 = ShadowVerifyConfig {
            fingerprint: &f_a2,
            held_out: &queries,
            min_recall_at_k: 1.0,
            min_mrr: 1.0,
            max_rank_regression: None,
        };
        assert!(verify_shadow_space(&c, &vcfg_a2, None).unwrap().passed);
        activate_shadow_space(&c, &f_a2, None).unwrap();
        let h_after: String = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity='model-a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(h_after, "h2");
        rollback_shadow_space(&c, "model-a").unwrap();
        let h_restored: String = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity='model-a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(h_restored, "h1");
        assert_eq!(snapshot_active_model(&c, "model-a"), active_a);

        let c3 = cleanup_shadow_space(&c, "model-a", CleanupScope::All).unwrap();
        assert_eq!(c3.shadow_vectors_deleted, n_chunks + n_records);
        assert_eq!(c3.rollback_rows_deleted, n_chunks + n_records + 1);
        assert_eq!(snapshot_active_model(&c, "model-a"), active_a);
    }

    #[test]
    fn concurrent_readers_see_only_complete_old_or_complete_new_space() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("concurrent.db");
        let c = seed_corpus_with_records(&db_path, 48, 0);
        let dim = 64usize;
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let expected = 48usize;

        let (a_entries, n_chunks, n_records) = build_inputs_for_corpus(&c, "old", dim, true);
        let mut b_entries = a_entries.clone();
        // Distinct direction & byte tag for every B vector so mixed reads are impossible to miss.
        for e in &mut b_entries {
            let v = unit_basis_vec(dim, (e.id as usize + 17) % dim, 0.25);
            e.vector = quantize_vector(&v);
        }
        let a_vec_map: std::collections::HashMap<i64, Vec<u8>> =
            a_entries.iter().map(|e| (e.id, e.vector.clone())).collect();
        let b_vec_map: std::collections::HashMap<i64, Vec<u8>> =
            b_entries.iter().map(|e| (e.id, e.vector.clone())).collect();

        install_active_model(&c, "model-a", r#"{"id":"a"}"#, "h-old", dim, &a_entries);
        let f_b = fp("model-b", "sha-b", "h-new", 6, corpus_gen);
        let req_b = ShadowBatchRequest {
            fingerprint: &f_b,
            manifest: r#"{"id":"b"}"#,
            dimension: dim,
            expected_chunks: n_chunks,
            expected_records: n_records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 8,
        };
        stage_shadow_batch(&c, &req_b, &b_entries).unwrap();
        let queries: Vec<HeldOutQuery> = (0..4)
            .map(|i| HeldOutQuery {
                query_id: format!("q-{i}"),
                query_vector: unit_basis_vec(dim, ((i + 1) + 17) % dim, 0.25),
                baseline_query_vector: None,
                expected_chunk_ids: vec![i as i64 + 1],
                top_k: 3,
            })
            .collect();
        let vcfg = ShadowVerifyConfig {
            fingerprint: &f_b,
            held_out: &queries,
            min_recall_at_k: 1.0,
            min_mrr: 1.0,
            max_rank_regression: None,
        };
        assert!(verify_shadow_space(&c, &vcfg, None).unwrap().passed);

        let done = Arc::new(AtomicBool::new(false));
        let seen_a = Arc::new(AtomicUsize::new(0));
        let seen_b = Arc::new(AtomicUsize::new(0));
        let violations = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let path = db_path.clone();
            let done_r = Arc::clone(&done);
            let seen_a_r = Arc::clone(&seen_a);
            let seen_b_r = Arc::clone(&seen_b);
            let viol_r = Arc::clone(&violations);
            let a_map = a_vec_map.clone();
            let b_map = b_vec_map.clone();
            handles.push(std::thread::spawn(move || {
                let rc = crate::store::open(&path, false).unwrap();
                while !done_r.load(Ordering::Relaxed) {
                    let tx = rc.unchecked_transaction().unwrap();
                    let models: Vec<String> = tx
                        .prepare("SELECT identity FROM embedding_models")
                        .unwrap()
                        .query_map([], |r| r.get(0))
                        .unwrap()
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .unwrap();
                    let rows: Vec<(String, i64, Vec<u8>)> = tx
                        .prepare("SELECT model, id, vector FROM embeddings ORDER BY id")
                        .unwrap()
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                        .unwrap()
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .unwrap();
                    let _ = tx.finish();

                    if models.len() != 1 || rows.len() != expected {
                        viol_r.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    match models[0].as_str() {
                        "model-a" => {
                            let ok = rows
                                .iter()
                                .all(|(m, id, v)| m == "model-a" && a_map.get(id) == Some(v));
                            if ok {
                                seen_a_r.fetch_add(1, Ordering::Relaxed);
                            } else {
                                viol_r.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        "model-b" => {
                            let ok = rows
                                .iter()
                                .all(|(m, id, v)| m == "model-b" && b_map.get(id) == Some(v));
                            if ok {
                                seen_b_r.fetch_add(1, Ordering::Relaxed);
                            } else {
                                viol_r.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        _ => {
                            viol_r.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            }));
        }

        // On a loaded machine the flips can end before a reader starts: hold each space until a reader has seen it once.
        let wait_seen = |seen: &AtomicUsize| {
            let start = std::time::Instant::now();
            while seen.load(Ordering::Relaxed) == 0 && start.elapsed().as_secs() < 30 {
                std::thread::yield_now();
            }
        };
        wait_seen(&seen_a);
        // Flip active space back and forth repeatedly under concurrent readers.
        for _ in 0..25 {
            activate_shadow_space(&c, &f_b, Some("model-a")).unwrap();
            wait_seen(&seen_b);
            rollback_shadow_space(&c, "model-b").unwrap();
            std::thread::yield_now();
        }
        done.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            violations.load(Ordering::SeqCst),
            0,
            "concurrent readers must never observe partial or mixed spaces"
        );
        assert!(seen_a.load(Ordering::Relaxed) > 0);
        assert!(seen_b.load(Ordering::Relaxed) > 0);
    }
}

/// Release-mode benchmark for #742: measures shadow staging, verification, activation,
/// rollback, and disk/RAM overhead on synthetic corpora, writing
/// `docs/benchmarks/search-742-shadow-spaces.json`.
/// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search semantic::rebuild::tests::bench_shadow -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_shadow_spaces() {
    use self::shadow::{
        MismatchPolicy, ShadowBatchRequest, ShadowVerifyConfig, activate_shadow_space,
        compute_corpus_generation, rollback_shadow_space, stage_shadow_batch, verify_shadow_space,
    };
    use self::shadow_tests::{
        build_inputs_for_corpus, fp, held_out_basis_queries, install_active_model,
        seed_corpus_with_records,
    };
    use serde_json::json;

    if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
        eprintln!("skipping bench_shadow_spaces (set FOOTNOTE_RUN_BENCHES=1 to run)");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let n_chunks = 2_000usize;
    let mut cases = Vec::new();

    for &dim in &[384usize, 768usize] {
        let db_path = t.path().join(format!("bench-shadow-{dim}.db"));
        let c = seed_corpus_with_records(&db_path, n_chunks, 0);
        let corpus_gen = compute_corpus_generation(&c).unwrap();
        let (a_entries, chunks, records) = build_inputs_for_corpus(&c, "active", dim, true);
        let (b_entries, _, _) = build_inputs_for_corpus(&c, "shadow", dim, true);
        install_active_model(&c, "model-a", r#"{"id":"a"}"#, "h1", dim, &a_entries);
        let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let file_bytes_before = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        let f_b = fp("model-b", "sha-b", "h2", crate::store::SCHEMA, corpus_gen);
        let req = ShadowBatchRequest {
            fingerprint: &f_b,
            manifest: r#"{"runtime":"onnx","id":"b"}"#,
            dimension: dim,
            expected_chunks: chunks,
            expected_records: records,
            mismatch_policy: MismatchPolicy::Refuse,
            batch_size: 64,
        };

        let t_stage = std::time::Instant::now();
        let stage_rep = stage_shadow_batch(&c, &req, &b_entries).unwrap();
        let stage_ms = t_stage.elapsed().as_secs_f64() * 1000.0;
        let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let file_bytes_after_stage = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        let queries = held_out_basis_queries(dim, 8);
        let vcfg = ShadowVerifyConfig {
            fingerprint: &f_b,
            held_out: &queries,
            min_recall_at_k: 1.0,
            min_mrr: 1.0,
            max_rank_regression: Some(0.0),
        };
        let t_verify = std::time::Instant::now();
        let vrep = verify_shadow_space(&c, &vcfg, Some("model-a")).unwrap();
        let verify_ms = t_verify.elapsed().as_secs_f64() * 1000.0;
        assert!(vrep.passed, "bench verify failed: {:?}", vrep.failures);

        let t_act = std::time::Instant::now();
        let act_rep = activate_shadow_space(&c, &f_b, Some("model-a")).unwrap();
        let activate_ms = t_act.elapsed().as_secs_f64() * 1000.0;
        let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let file_bytes_after_activate = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        let t_rb = std::time::Instant::now();
        let rb_rep = rollback_shadow_space(&c, "model-b").unwrap();
        let rollback_ms = t_rb.elapsed().as_secs_f64() * 1000.0;
        let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let file_bytes_after_rollback = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

        let logical_vector_bytes = (n_chunks * (4 + dim)) as u64;
        let estimated_batch_ram_bytes = (req.batch_size * (4 + dim)) as u64;

        cases.push(json!({
            "dimension": dim,
            "chunks": n_chunks,
            "batch_size": req.batch_size,
            "batches_committed": stage_rep.batches_committed,
            "build_stage_ms": stage_ms,
            "verify_ms": verify_ms,
            "activate_ms": activate_ms,
            "activate_us": act_rep.activation_us,
            "rollback_ms": rollback_ms,
            "rollback_us": rb_rep.rollback_us,
            "logical_vector_bytes": logical_vector_bytes,
            "estimated_batch_ram_bytes": estimated_batch_ram_bytes,
            "db_bytes_before_stage": file_bytes_before,
            "db_bytes_after_stage": file_bytes_after_stage,
            "stage_disk_overhead_bytes": file_bytes_after_stage.saturating_sub(file_bytes_before),
            "db_bytes_after_activate": file_bytes_after_activate,
            "activate_disk_overhead_bytes": file_bytes_after_activate.saturating_sub(file_bytes_after_stage),
            "db_bytes_after_rollback": file_bytes_after_rollback,
            "recall_at_k": vrep.quality.recall_at_k,
            "mrr": vrep.quality.mrr,
        }));
    }

    let payload = json!({
        "issue": 742,
        "benchmark": "bench_shadow_spaces",
        "profile": "release",
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "corpus_chunks": n_chunks,
        "scope_note": "Single-host synthetic measurement only. Active and shadow vectors use precomputed int8 blobs to isolate SQLite staging, verification, activation, rollback, and storage overhead.",
        "cases": cases,
    });
    let out_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/benchmarks/search-742-shadow-spaces.json");
    std::fs::write(
        &out_path,
        serde_json::to_string_pretty(&payload).unwrap() + "\n",
    )
    .unwrap();
    println!("wrote {}", out_path.display());
}
