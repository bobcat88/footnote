use super::*;
use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
use crate::semantic::embed_cache_tests::{
    deterministic_vec, make_fake_encoder, make_synthetic_model, seed_doc_chunks,
};
use crate::semantic::quant::{dot_i8, quantize, quantize_query_values};
use crate::semantic::rebuild::{
    CacheTarget, EMBEDDING_STATE_SCHEMA, rebuild_batches_with_encoder, rebuild_fingerprint,
};
use crate::semantic::resident_tests::{cache_db, corpus, go, ids};
use crate::semantic::{DIM, MIGRATION, helper_hash, identity, signatures, unload};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

#[test]
fn the_vector_matrix_is_cached_and_follows_rebuilds() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let c = Connection::open(t.path().join("k.db")).unwrap();
    c.execute_batch(MIGRATION).unwrap();
    c.execute("INSERT INTO embedding_models VALUES('m','{}','h',384)", [])
        .unwrap();
    let unit: Vec<f64> = (0..DIM).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect();
    let add = |id: i64| {
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',?2)",
            params![id, quantize(&unit)],
        )
        .unwrap();
    };
    add(1);
    let first = matrix(&c, "m").unwrap();
    assert!(
        Arc::ptr_eq(&first, &matrix(&c, "m").unwrap()),
        "same fingerprint, same matrix"
    );
    assert_eq!(first.keys, vec![(0, 1)]);
    add(2);
    let second = matrix(&c, "m").unwrap();
    assert!(
        !Arc::ptr_eq(&first, &second),
        "a new vector must invalidate the cache"
    );
    assert_eq!(second.keys.len(), 2);
    c.execute("UPDATE embeddings SET vector=zeroblob(388) WHERE id=2", [])
        .unwrap();
    c.execute("DELETE FROM embeddings WHERE id=1", []).unwrap();
    assert!(
        matrix(&c, "m").is_err(),
        "a damaged vector is refused while loading"
    );
}

#[test]
fn a_scan_search_checks_signatures_once_per_corpus_state_not_per_search() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let (c, model) = corpus(t.path(), 12);
    let before = signatures();
    let first = go(&c, &model).unwrap();
    assert_eq!(first["strategy"], "exact_int8_scan");
    assert_eq!(first["with_vectors"], 12, "{first}");
    assert_eq!(ids(&first).len(), 12);
    assert_eq!(
        ids(&first)[0],
        1,
        "the chunk closest to the query ranks first"
    );
    let after_first = signatures();
    assert_eq!(
        after_first - before,
        12,
        "one signature per chunk to verify the vectors"
    );
    for _ in 0..5 {
        assert_eq!(ids(&go(&c, &model).unwrap()), ids(&first));
    }
    assert_eq!(
        signatures(),
        after_first,
        "later searches of the same corpus state hash nothing"
    );

    // A source retired (its revision moves): the chunk leaves the results and the check runs again.
    c.execute(
        "UPDATE sources SET status='deleted',revision=revision+1 WHERE id=1",
        [],
    )
    .unwrap();
    let second = go(&c, &model).unwrap();
    assert!(!ids(&second).contains(&1), "{second}");
    assert_eq!(ids(&second).len(), 11);
    assert!(signatures() > after_first);

    // A chunk whose text changed since its vector was made stays a keyword result but loses its dense score.
    c.execute("UPDATE chunks SET heading='changed' WHERE id=2", [])
        .unwrap();
    c.execute("UPDATE sources SET revision=revision+1 WHERE id=2", [])
        .unwrap();
    let third = go(&c, &model).unwrap();
    assert_eq!(third["with_vectors"], 10, "{third}");
    let hit = |id: i64| {
        third["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == id)
            .unwrap()
            .clone()
    };
    assert!(hit(2)["dense_cosine"].is_null(), "stale vector not scored");
    assert!(hit(3)["dense_cosine"].is_number());
}

#[test]
fn resident_matrices_use_shared_byte_budget_and_evict_lru() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let c = cache_db(t.path());
    let held = || -> HashSet<String> { MATRICES.keys().into_iter().map(|k| k.2).collect() };

    // Small entries fit well past the old 8-slot cap with no eviction under the default budget.
    for i in 0..24 {
        matrix(&c, &format!("small_{i}")).unwrap();
    }
    assert_eq!(held().len(), 24, "24 small entries must fit past 8 slots");

    // Now test byte-budget LRU eviction with an exact budget sized for 3 entries.
    unload();
    let first = matrix(&c, "m0").unwrap();
    let per_entry = total_budget_bytes();
    assert!(per_entry > 0);
    unload();
    let _budget = CacheBudgetGuard::set(per_entry * 3);
    for i in 0..3 {
        matrix(&c, &format!("m{i}")).unwrap();
    }
    assert_eq!(held().len(), 3);
    // Re-touch m0 so m1 becomes least recently used.
    let m0_hit = matrix(&c, "m0").unwrap();
    assert!(
        Arc::ptr_eq(&first, &m0_hit) || held().contains("m0"),
        "m0 must remain warm"
    );
    matrix(&c, "m3").unwrap();
    let after = held();
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(after.contains("m0") && after.contains("m3"));
    assert!(!after.contains("m1"), "the least recently used goes first");

    // Oversized entry: budget smaller than one entry still serves from SQLite without caching or wedging.
    unload();
    let _tiny = CacheBudgetGuard::set(1);
    let oversized = matrix(&c, "oversized").unwrap();
    assert_eq!(oversized.keys.len(), 0);
    assert_eq!(held().len(), 0, "oversized entry must not be cached");
    assert_eq!(total_budget_bytes(), 0);
    drop(_tiny);
    // After the budget grows again, the cache works normally.
    matrix(&c, "after_oversized").unwrap();
    assert_eq!(held().len(), 1);
}

#[test]
fn verified_from_clean_state_matches_full_verify_and_fails_closed() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let (id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));

    let mut c = seed_doc_chunks(
        &t.path().join("clean_verify.db"),
        &[
            ("H0", "First chunk body text."),
            ("H1", "Second chunk body text."),
        ],
    );
    let mut rebuild = |c: &mut Connection| {
        rebuild_batches_with_encoder(
            c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
    };
    rebuild(&mut c);

    let m = matrix(&c, &id).unwrap();
    let fast = verified_from_clean_state(&c, &id, &m)
        .unwrap()
        .expect("clean corpus must use fast verify");
    let full = verify(&c, &m).unwrap();
    assert_eq!(fast.current, full.current);
    assert_eq!(fast.chunks, full.chunks);
    assert_eq!(fast.records, full.records);

    // 1. Modifying a chunk invalidates fast verify.
    c.execute("UPDATE chunks SET text='mutated' WHERE id=1", [])
        .unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

    // 2. Modifying source revision invalidates fast verify.
    c.execute("UPDATE sources SET revision=revision+1", [])
        .unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

    // 3. Inserting a record invalidates fast verify.
    c.execute(
        "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('fp1','{}','sha','validated',1)",
        [],
    )
    .unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

    // 4. Dirtying embedding_state invalidates fast verify.
    c.execute("UPDATE embedding_state SET dirty=1 WHERE model=?1", [&id])
        .unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

    // 5. Adding a personal memory invalidates fast verify.
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','memory:99','s99',1,'indexed','memory')",
        [],
    )
    .unwrap();
    let src_id = c.last_insert_rowid();
    c.execute(
        "INSERT INTO chunks(source_id,heading,page,line,text) VALUES(?1,'',NULL,1,'secret')",
        [src_id],
    )
    .unwrap();
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact','personal','2026-01-01')",
        [src_id],
    )
    .unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());

    // 6. Legacy DB without embedding_state falls back to full verify.
    c.execute("DROP TABLE embedding_state", []).unwrap();
    assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
}

#[test]
fn matrix_and_verified_invalidate_on_same_conn_other_conn_new_conn_and_in_memory() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("dv.db");
    let model = make_synthetic_model(t.path(), "m1", DIM);
    let (model_id, _) = identity(&model).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = make_fake_encoder(Arc::clone(&calls));
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

    let mut c1 = seed_doc_chunks(&db_path, &[("H1", "First chunk text.")]);
    rebuild_batches_with_encoder(
        &mut c1,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();
    unload();

    // Warm same-connection calls skip re-verifying chunk signatures.
    let m1 = matrix(&c1, &model_id).unwrap();
    let v1 = verified(&c1, &model_id, &m1).unwrap();
    let after_first = signatures();
    for _ in 0..4 {
        assert!(Arc::ptr_eq(&m1, &matrix(&c1, &model_id).unwrap()));
        assert!(Arc::ptr_eq(&v1, &verified(&c1, &model_id, &m1).unwrap()));
    }
    assert_eq!(signatures(), after_first);

    // Another connection writes while `c1` is open -> `c1` sees `data_version` change and invalidates.
    let mut c2 = crate::store::open(&db_path, true).unwrap();
    c2.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'docs','docs/p2.md','s2',1,'indexed','utf8-v3')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c2, 2, "H2", None, 1, "Second chunk text.", "H2").unwrap();
    rebuild_batches_with_encoder(
        &mut c2,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    let m2 = matrix(&c1, &model_id).unwrap();
    assert!(!Arc::ptr_eq(&m1, &m2));
    assert_eq!(m2.keys.len(), 2);
    let v2 = verified(&c1, &model_id, &m2).unwrap();
    assert!(!Arc::ptr_eq(&v1, &v2));
    assert_eq!(v2.chunks.len(), 2);

    // Same-connection write (`total_changes()`) invalidates too, and a brand-new connection sees the change.
    c1.execute("UPDATE chunks SET text='Mutated text' WHERE id=1", [])
        .unwrap();
    let v3 = verified(&c1, &model_id, &m2).unwrap();
    assert!(!v3.current[0]);
    drop(c1);
    drop(c2);

    let c3 = crate::store::open(&db_path, false).unwrap();
    let m3 = matrix(&c3, &model_id).unwrap();
    let v3_ro = verified(&c3, &model_id, &m3).unwrap();
    assert!(!v3_ro.current[0]);
    assert!(v3_ro.current[1]);

    // Two separate in-memory DBs must never share cached matrices/verified state.
    let mem_a = Connection::open_in_memory().unwrap();
    mem_a.execute_batch(MIGRATION).unwrap();
    mem_a
        .execute("INSERT INTO embedding_models VALUES('m','{}','h',384)", [])
        .unwrap();
    mem_a
        .execute(
            "INSERT INTO embeddings VALUES('m','chunk',1,'s',?1)",
            [quantize(&deterministic_vec("m", "a", DIM))],
        )
        .unwrap();
    let mem_b = Connection::open_in_memory().unwrap();
    mem_b.execute_batch(MIGRATION).unwrap();
    assert_eq!(matrix(&mem_a, "m").unwrap().keys.len(), 1);
    assert_eq!(matrix(&mem_b, "m").unwrap().keys.len(), 0);
}

/// One real row check in `dir`, to fill `VERIFIED` under many keys without creating a database for each.
fn one_row_check(dir: &Path) -> (Connection, VerifiedState, Arc<Verified>) {
    let identity = "test-verified-fill";
    let c = crate::store::open(&dir.join("fill.sqlite"), true).unwrap();
    let m = matrix(&c, identity).unwrap();
    let value = verified(&c, identity, &m).unwrap();
    let key = matrix_key(&c, identity).unwrap();
    let state = VERIFIED.read_state(&key, |s| Some(*s)).unwrap().unwrap();
    (c, state, value)
}

/// A recall over a whole library visits the corpora in one fixed order: the second pass must find every check (#1078).
#[test]
fn verified_cache_holds_a_library_fan_out() {
    const CORPORA: usize = 408;
    let _cache_guard = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let dir = tempfile::tempdir().unwrap();
    let (c, state, value) = one_row_check(dir.path());
    let mut builds = 0;
    for _pass in 0..2 {
        for i in 0..CORPORA {
            let key = (format!("corpus_{i}"), 0, "m".to_string());
            VERIFIED
                .get_or_build_budgeted(
                    &c,
                    key,
                    BudgetPool::Verified,
                    || Ok(state),
                    |_| {
                        builds += 1;
                        Ok(value.clone())
                    },
                    |v| estimate_verified_bytes(v),
                )
                .unwrap();
        }
    }
    unload();
    assert_eq!(builds, CORPORA);
}

#[test]
fn verified_cache_stays_bounded_by_lru() {
    let _cache_guard = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let dir = tempfile::tempdir().unwrap();
    let (c, state, value) = one_row_check(dir.path());
    unload();
    let key = |i: usize| (format!("db_{i}"), 0, "m".to_string());
    let est = |v: &Arc<Verified>| estimate_verified_bytes(v);
    let touch = |i: usize| {
        VERIFIED
            .get_or_build_budgeted(
                &c,
                key(i),
                BudgetPool::Verified,
                || Ok(state),
                |_| Ok(value.clone()),
                est,
            )
            .unwrap();
    };
    // Measure one entry's accounted byte size and cap the shared budget to 4 entries.
    touch(0);
    let per_entry = total_budget_bytes();
    assert!(per_entry > 0);
    unload();
    let _budget = CacheBudgetGuard::set(per_entry * 4);
    (0..4).for_each(touch);
    assert!(
        VERIFIED.keys().contains(&key(0)),
        "oldest key must still be present before re-touching"
    );
    // Re-touch the first key on hit so it becomes most-recently-used.
    touch(0);
    // Trigger one more insertion to evict the least-recently-used entry (key 1).
    touch(4);

    let guard = VERIFIED.keys();
    let used = total_budget_bytes();
    unload();
    assert!(
        used <= per_entry * 4,
        "shared budget bytes {used} exceeded {}",
        per_entry * 4
    );
    assert!(guard.contains(&key(0)), "re-touched key should remain");
    assert!(!guard.contains(&key(1)), "LRU key should be evicted");
}

#[test]
fn matrix_cache_reloads_on_rowid_reuse() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("rowid_reuse.sqlite");
    let c = crate::store::open(&db_path, true).unwrap();
    let identity = "test-rowid-reuse";
    c.execute(
        "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
        [identity],
    )
    .unwrap();
    let v1 = quantize(&[1.0, 0.0]);
    let v2 = quantize(&[0.0, 1.0]);
    let v3 = quantize(&[0.0, 1.0]);
    c.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sig1',?2)",
        rusqlite::params![identity, v1],
    )
    .unwrap();
    c.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',2,'sig2',?2)",
        rusqlite::params![identity, v2],
    )
    .unwrap();

    let m1 = matrix(&c, identity).unwrap();
    assert_eq!(m1.keys, vec![(0, 1), (0, 2)]);

    // Delete tail row (rowid=2) and insert chunk 3 (SQLite reuses rowid=2).
    c.execute(
        "DELETE FROM embeddings WHERE model=?1 AND kind='chunk' AND id=2",
        [identity],
    )
    .unwrap();
    c.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',3,'sig3',?2)",
        rusqlite::params![identity, v3],
    )
    .unwrap();

    let m2 = matrix(&c, identity).unwrap();
    assert_eq!(
        m2.keys,
        vec![(0, 1), (0, 3)],
        "matrix() must reload when rowid is reused for a new chunk id"
    );
}

#[test]
fn matrix_cache_invalidates_on_same_path_db_swap() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("swap.sqlite");
    let identity = "test-db-swap";
    let va = quantize(&[1.0, 0.0]);
    let vb = quantize(&[0.0, 1.0]);

    {
        let ca = crate::store::open(&db_path, true).unwrap();
        ca.execute_batch("PRAGMA application_id = 101;").unwrap();
        ca.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        ca.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sigA',?2)",
            rusqlite::params![identity, va],
        )
        .unwrap();
        let ma = matrix(&ca, identity).unwrap();
        assert_eq!(&ma.sigs[0], "sigA");
        verified(&ca, identity, &ma).unwrap();
    }

    // Overwrite the same path with a fresh DB having a different application_id
    // but identical (count, max_rowid, ids).
    let swap_tmp = t.path().join("swap_b.sqlite");
    {
        let cb = crate::store::open(&swap_tmp, true).unwrap();
        cb.execute_batch("PRAGMA application_id = 202;").unwrap();
        cb.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        cb.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sigB',?2)",
            rusqlite::params![identity, vb],
        )
        .unwrap();
    }
    std::fs::rename(&swap_tmp, &db_path).unwrap();

    let cb = crate::store::open(&db_path, true).unwrap();
    let mb = matrix(&cb, identity).unwrap();
    assert_eq!(
        &mb.sigs[0], "sigB",
        "matrix() must not serve DB A's cached vector after same-path DB swap"
    );
}

#[test]
fn matrix_cache_invalidates_on_inplace_embedding_update() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("inplace_update.sqlite");
    let c = crate::store::open(&db_path, true).unwrap();
    let identity = "test-inplace-update";
    let v1 = quantize(&[1.0, 0.0]);
    let v2 = quantize(&[0.0, 1.0]);
    c.execute(
        "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
        [identity],
    )
    .unwrap();
    c.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sig_old',?2)",
        rusqlite::params![identity, v1],
    )
    .unwrap();

    let m1 = matrix(&c, identity).unwrap();
    assert_eq!(&m1.sigs[0], "sig_old");

    c.execute(
        "UPDATE embeddings SET signature='sig_new', vector=?2 WHERE model=?1 AND kind='chunk' AND id=1",
        rusqlite::params![identity, v2],
    )
    .unwrap();

    let m2 = matrix(&c, identity).unwrap();
    assert_eq!(
        &m2.sigs[0], "sig_new",
        "matrix() must reload after in-place UPDATE of signature/vector"
    );
}

#[test]
fn verified_from_clean_state_rejects_stale_matrix_with_mismatched_max_chunk_id() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("clean_state_mismatch.sqlite");
    let c = crate::store::open(&db_path, true).unwrap();
    let identity = "test-clean-mismatch";
    c.execute_batch(EMBEDDING_STATE_SCHEMA).unwrap();
    c.execute(
        "INSERT INTO sources(root,path,extractor,sha256,revision,status) VALUES ('r','a.md','md','s',1,'indexed')",
        [],
    )
    .unwrap();
    let sid: i64 = c.last_insert_rowid();
    c.execute(
        "INSERT INTO chunks(id,source_id,heading,text,line) VALUES (1,?1,'h','one',1),(3,?1,'h','three',2)",
        [sid],
    )
    .unwrap();
    c.execute(
        "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
        [identity],
    )
    .unwrap();
    let v = quantize(&[1.0, 0.0]);
    c.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'s1',?2),(?1,'chunk',3,'s3',?2)",
        rusqlite::params![identity, v],
    )
    .unwrap();
    let fp = rebuild_fingerprint(&c, identity).unwrap();
    let helper = helper_hash().unwrap();
    c.execute(
        "INSERT INTO embedding_state(model,helper_sha256,live_chunks,max_chunk_id,chunk_seq,source_count,source_rev,record_count,max_record_id,record_rev,emb_chunks,max_emb_chunk_id,emb_records,max_emb_record_id,dirty) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0)",
        rusqlite::params![
            identity,
            helper,
            fp.live_chunks,
            fp.max_chunk_id,
            fp.chunk_seq,
            fp.source_count,
            fp.source_rev,
            fp.record_count,
            fp.max_record_id,
            fp.record_rev,
            fp.emb_chunks,
            fp.max_emb_chunk_id,
            fp.emb_records,
            fp.max_emb_record_id,
        ],
    )
    .unwrap();

    // Stale matrix has 2 keys (1, 2) instead of (1, 3).
    let stale = Matrix {
        dim: 2,
        keys: vec![(0, 1), (0, 2)],
        sigs: SigStore::with_capacity(2),
        scale: vec![1.0, 1.0],
        q: vec![0, 0, 0, 0],
    };
    let res = verified_from_clean_state(&c, identity, &stale).unwrap();
    assert!(
        res.is_none(),
        "verified_from_clean_state must return Ok(None) when matrix max_chunk_id mismatches"
    );
}

#[test]
fn verified_from_clean_state_supports_personal_memories_matching_verify() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let model = crate::semantic::embed_cache_tests::make_synthetic_model(
        t.path(),
        "personal-fast-verify",
        4,
    );
    let (identity, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = crate::semantic::embed_cache_tests::make_fake_encoder(Arc::clone(&calls));

    let mut c = crate::semantic::embed_cache_tests::seed_doc_chunks(
        &t.path().join("personal_verify.db"),
        &[
            ("Public", "public body text"),
            ("Personal", "personal body text"),
        ],
    );
    // Mark the second source/chunk as a personal memory.
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','personal','2026-01-01')",
        [],
    )
    .unwrap();

    rebuild_batches_with_encoder(
        &mut c,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    let m = matrix(&c, &identity).unwrap();
    let fast = verified_from_clean_state(&c, &identity, &m)
        .unwrap()
        .expect("verified_from_clean_state must return Some when personal memories exist");
    let full = verify(&c, &m).unwrap();
    assert_eq!(fast.current, full.current);
    assert_eq!(fast.chunks, full.chunks);
    assert_eq!(fast.records, full.records);
}

#[test]
fn rabitq_index_invalidates_when_sources_status_toggles() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let model = crate::semantic::embed_cache_tests::make_synthetic_model(
        t.path(),
        "rabitq-corpus-state",
        4,
    );
    let (identity, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut fake = crate::semantic::embed_cache_tests::make_fake_encoder(Arc::clone(&calls));

    let db_path = t.path().join("rabitq_status.db");
    let mut c1 = crate::semantic::embed_cache_tests::seed_doc_chunks(
        &db_path,
        &[("First", "first body text"), ("Second", "second body text")],
    );
    rebuild_batches_with_encoder(
        &mut c1,
        std::slice::from_ref(&model),
        CacheTarget::Explicit(&cache),
        &mut |_, _| true,
        usize::MAX,
        &mut fake,
    )
    .unwrap();

    assert_eq!(rabitq_index(&c1, &identity).unwrap().len(), 2);

    // Toggle source 1 to deleted on a second connection without changing embeddings.
    let c2 = crate::store::open(&db_path, true).unwrap();
    c2.execute("UPDATE sources SET status='deleted' WHERE id=1", [])
        .unwrap();
    assert_eq!(
        rabitq_index(&c2, &identity).unwrap().len(),
        1,
        "RABITQ_INDICES must invalidate when sources.status changes"
    );
}

// =========================================================================
// #733 Resident retrieval snapshot prototype tests & release benchmark
// =========================================================================

fn enabled_config(max_entries: usize, max_bytes: usize) -> SnapshotConfig {
    SnapshotConfig {
        enabled: true,
        max_entries,
        max_bytes,
    }
}

fn synthetic_unit_vec(seed: u64, dim: usize) -> Vec<f64> {
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15u64;
    let mut v = Vec::with_capacity(dim);
    for _ in 0..dim {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
        v.push(bits * 2.0 - 1.0);
    }
    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
    for x in &mut v {
        *x /= norm;
    }
    v
}

fn insert_model(c: &Connection, model_id: &str, dim: usize) {
    c.execute(
        "INSERT OR IGNORE INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES(?1,'{}',?2,?3)",
        params![model_id, helper_hash().unwrap(), dim as i64],
    )
    .unwrap();
}

fn insert_chunk_with_vec(
    c: &Connection,
    id: i64,
    root: &str,
    heading: &str,
    text: &str,
    model_id: &str,
    vec: &[f64],
) {
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,'sha',1,'indexed','utf8-v3')",
        params![id, root, format!("{root}/p{id}.md")],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(?1,?1,?2,NULL,1,?3)",
        params![id, heading, text],
    )
    .unwrap();
    let sig = crate::semantic::chunk_signature(&chunk_text(heading, text));
    c.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES(?1,'chunk',?2,?3,?4)",
        params![model_id, id, sig, quantize(vec)],
    )
    .unwrap();
}

fn insert_record_with_vec(c: &Connection, id: i64, sha: &str, model_id: &str, vec: &[f64]) {
    c.execute(
        "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(?1,?2,'{}',?3,'validated',1)",
        params![id, format!("fp-{id}"), sha],
    )
    .unwrap();
    let sig = record_signature(sha, 1);
    c.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES(?1,'record',?2,?3,?4)",
        params![model_id, id, sig, quantize(vec)],
    )
    .unwrap();
}

fn build_synthetic_corpus(
    db_path: &Path,
    model_id: &str,
    dim: usize,
    total_chunks: usize,
    personal_pct: usize,
    stale_pct: usize,
    record_count: usize,
) -> (Connection, HashSet<i64>, HashSet<i64>) {
    let mut c = crate::store::open(db_path, true).unwrap();
    c.execute_batch("PRAGMA application_id = 733;").unwrap();
    let tx = c.transaction().unwrap();
    insert_model(&tx, model_id, dim);
    let mut public_ids = HashSet::new();
    let mut personal_ids = HashSet::new();
    for i in 1..=total_chunks {
        let id = i as i64;
        let is_personal = personal_pct > 0 && i % (100 / personal_pct.max(1)).max(1) == 0;
        let is_stale = stale_pct > 0 && !is_personal && i % (100 / stale_pct.max(1)).max(1) == 1;
        let heading = format!("H{i}");
        let text = format!("synthetic retrieval document chunk body {i}");
        let root = if is_personal { "personal-ws" } else { "docs" };
        let v = synthetic_unit_vec(id as u64, dim);
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,'sha',1,'indexed','utf8-v3')",
            params![id, root, format!("{root}/p{id}.md")],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(?1,?1,?2,NULL,1,?3)",
            params![id, heading, text],
        )
        .unwrap();
        let sig = if is_stale {
            "stale-signature".to_string()
        } else {
            crate::semantic::chunk_signature(&chunk_text(&heading, &text))
        };
        tx.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES(?1,'chunk',?2,?3,?4)",
            params![model_id, id, sig, quantize(&v)],
        )
        .unwrap();
        if is_personal {
            tx.execute(
                "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact','personal','2026-01-01')",
                [id],
            )
            .unwrap();
            personal_ids.insert(id);
        } else {
            public_ids.insert(id);
        }
    }
    for r in 1..=record_count {
        let id = r as i64;
        let v = synthetic_unit_vec(1_000_000 + id as u64, dim);
        insert_record_with_vec(&tx, id, &format!("rsha-{id}"), model_id, &v);
    }
    tx.commit().unwrap();
    (c, public_ids, personal_ids)
}

fn score_current_dense(m: &Matrix, v: &Verified, query: &[f64]) -> Vec<((u8, i64), f32)> {
    let (qi, qs) = quantize_query_values(query);
    let dim = m.dim;
    let mut scores = Vec::new();
    for (row, &key) in m.keys.iter().enumerate() {
        if !v.current[row] {
            continue;
        }
        let start = row * dim;
        let dot = dot_i8(&qi, &m.q[start..start + dim]);
        let cos = (dot as f32) * qs * m.scale[row];
        scores.push((key, cos));
    }
    scores.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scores
}

fn percentile_stats(samples_ms: &[f64]) -> serde_json::Value {
    let mut s = samples_ms.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    let p50 = s[n / 2];
    let p95 = s[((n as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1)];
    let mean = s.iter().sum::<f64>() / n as f64;
    let round3 = |x: f64| (x * 1000.0).round() / 1000.0;
    let round4 = |x: f64| (x * 10000.0).round() / 10000.0;
    json!({
        "count": n,
        "min_ms": round4(s[0]),
        "p50_ms": round4(p50),
        "p95_ms": round4(p95),
        "max_ms": round4(s[n - 1]),
        "mean_ms": round3(mean),
    })
}

#[test]
fn snapshot_disabled_switch_returns_fallback_lexical() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("disabled.db");
    let c = crate::store::open(&db_path, true).unwrap();
    insert_model(&c, "m-disabled", 4);
    insert_chunk_with_vec(
        &c,
        1,
        "docs",
        "H1",
        "hello world",
        "m-disabled",
        &synthetic_unit_vec(1, 4),
    );

    let cache = SnapshotCache::default();
    assert!(!cache.is_enabled(), "default must be disabled");
    match cache.lookup_or_build(&c, "m-disabled", PrivacyScope::Public) {
        SnapshotLookup::FallbackLexical { reason } => {
            assert_eq!(reason, FallbackReason::Disabled);
        }
        SnapshotLookup::Hit(_) => panic!("disabled cache must never return Hit"),
    }
    assert_eq!(cache.stats().entries, 0);
    assert_eq!(cache.stats().fallbacks, 1);

    // Enable, populate, then roll back via set_config(enabled: false) -> clears immediately.
    cache.set_config(enabled_config(4, DEFAULT_SNAPSHOT_MAX_BYTES));
    assert!(
        cache
            .lookup_or_build(&c, "m-disabled", PrivacyScope::Public)
            .is_hit()
    );
    assert_eq!(cache.stats().entries, 1);

    cache.set_config(SnapshotConfig::default());
    assert_eq!(cache.stats().entries, 0);
    assert_eq!(cache.stats().total_bytes, 0);
    assert_eq!(
        cache
            .lookup_or_build(&c, "m-disabled", PrivacyScope::Public)
            .fallback_reason(),
        Some(&FallbackReason::Disabled)
    );
}

#[test]
fn snapshot_single_read_view_build_and_atomic_publish() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("single_view.db");
    let c = crate::store::open(&db_path, true).unwrap();
    c.execute_batch("PRAGMA application_id = 42;").unwrap();
    insert_model(&c, "m-view", 4);
    insert_chunk_with_vec(
        &c,
        1,
        "docs",
        "H1",
        "alpha",
        "m-view",
        &synthetic_unit_vec(10, 4),
    );
    insert_chunk_with_vec(
        &c,
        2,
        "docs",
        "H2",
        "beta",
        "m-view",
        &synthetic_unit_vec(20, 4),
    );
    insert_record_with_vec(&c, 1, "r1", "m-view", &synthetic_unit_vec(30, 4));

    let cache = SnapshotCache::new(enabled_config(4, DEFAULT_SNAPSHOT_MAX_BYTES));
    let s1 = match cache.lookup_or_build(&c, "m-view", PrivacyScope::Public) {
        SnapshotLookup::Hit(s) => s,
        SnapshotLookup::FallbackLexical { reason } => panic!("unexpected fallback: {reason}"),
    };
    assert!(c.is_autocommit(), "read transaction must be cleanly closed");
    assert_eq!(s1.snapshot_generation, 1);
    assert_eq!(s1.key.application_id, 42);
    assert_eq!(s1.key.model_identity, "m-view");
    assert_eq!(s1.key.privacy_scope, PrivacyScope::Public);
    assert_eq!(s1.eligible_chunk_ids, HashSet::from([1, 2]));
    assert_eq!(s1.matrix.keys, vec![(0, 1), (0, 2), (1, 1)]);
    assert_eq!(s1.verified.current, vec![true, true, true]);
    assert_eq!(s1.embedding_fp.total, 3);
    assert_eq!(s1.rebuild_fp.live_chunks, 2);
    assert_eq!(s1.rebuild_fp.record_count, 1);
    assert!(s1.estimated_bytes > 0);
    assert_eq!(s1.lexical_seq, 2);

    // Warm lookup returns the exact same Arc without rebuilding.
    let s2 = match cache.lookup_or_build(&c, "m-view", PrivacyScope::Public) {
        SnapshotLookup::Hit(s) => s,
        SnapshotLookup::FallbackLexical { reason } => panic!("unexpected fallback: {reason}"),
    };
    assert!(Arc::ptr_eq(&s1, &s2));
    let stats = cache.stats();
    assert_eq!(stats.builds, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.total_bytes, s1.estimated_bytes);
}

#[test]
fn snapshot_same_connection_write_invalidates() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("same_conn.db");
    let c = crate::store::open(&db_path, true).unwrap();
    insert_model(&c, "m-same", 4);
    insert_chunk_with_vec(
        &c,
        1,
        "docs",
        "H1",
        "initial text",
        "m-same",
        &synthetic_unit_vec(1, 4),
    );

    let cache = SnapshotCache::new(enabled_config(4, DEFAULT_SNAPSHOT_MAX_BYTES));
    let s1 = cache
        .lookup_or_build(&c, "m-same", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert_eq!(s1.eligible_chunk_ids, HashSet::from([1]));

    // Write on the same connection (`total_changes()` moves).
    insert_chunk_with_vec(
        &c,
        2,
        "docs",
        "H2",
        "second text",
        "m-same",
        &synthetic_unit_vec(2, 4),
    );
    let s2 = cache
        .lookup_or_build(&c, "m-same", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert!(!Arc::ptr_eq(&s1, &s2));
    assert!(s2.snapshot_generation > s1.snapshot_generation);
    assert_eq!(s2.eligible_chunk_ids, HashSet::from([1, 2]));
    assert_eq!(s2.matrix.keys.len(), 2);
    assert_eq!(s2.lexical_seq, 2);
    assert_eq!(
        s1.eligible_chunk_ids,
        HashSet::from([1]),
        "old Arc unchanged"
    );
    assert!(cache.stats().invalidations >= 1);

    // In-place chunk text edit WITHOUT bumping sources.revision must also invalidate.
    c.execute("UPDATE chunks SET text='edited in place' WHERE id=1", [])
        .unwrap();
    let s3 = cache
        .lookup_or_build(&c, "m-same", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert!(!Arc::ptr_eq(&s2, &s3));
    let row1 = s3.matrix.keys.binary_search(&(0, 1)).unwrap();
    assert!(
        !s3.verified.current[row1],
        "stale vector after in-place text edit must not stay current"
    );
}

#[test]
fn snapshot_separate_connection_write_invalidates() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("sep_conn.db");
    let c1 = crate::store::open(&db_path, true).unwrap();
    insert_model(&c1, "m-sep", 4);
    insert_chunk_with_vec(
        &c1,
        1,
        "docs",
        "H1",
        "first",
        "m-sep",
        &synthetic_unit_vec(1, 4),
    );

    let cache = SnapshotCache::new(enabled_config(4, DEFAULT_SNAPSHOT_MAX_BYTES));
    let s1 = cache
        .lookup_or_build(&c1, "m-sep", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert_eq!(s1.eligible_chunk_ids, HashSet::from([1]));

    // Separate writer connection commits a new chunk (`PRAGMA data_version` on c1 advances).
    let c2 = crate::store::open(&db_path, true).unwrap();
    insert_chunk_with_vec(
        &c2,
        2,
        "docs",
        "H2",
        "second from c2",
        "m-sep",
        &synthetic_unit_vec(2, 4),
    );

    let s2 = cache
        .lookup_or_build(&c1, "m-sep", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert!(!Arc::ptr_eq(&s1, &s2));
    assert!(s2.snapshot_generation > s1.snapshot_generation);
    assert_ne!(s2.data_version, s1.data_version);
    assert_eq!(s2.eligible_chunk_ids, HashSet::from([1, 2]));
    assert_eq!(s2.matrix.keys.len(), 2);
    assert_eq!(s2.lexical_seq, 2);
    assert_eq!(s1.matrix.keys.len(), 1, "previous Arc remains immutable");

    // In-place unversioned edit from c2 also invalidates c1 via data_version.
    c2.execute("UPDATE chunks SET text='mutated by c2' WHERE id=1", [])
        .unwrap();
    let s3 = cache
        .lookup_or_build(&c1, "m-sep", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    let row1 = s3.matrix.keys.binary_search(&(0, 1)).unwrap();
    assert!(!s3.verified.current[row1]);
}

#[test]
fn snapshot_concurrent_readers_and_writer_never_see_mixed_generations() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("concurrent.db");
    let writer = crate::store::open(&db_path, true).unwrap();
    writer
        .busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    insert_model(&writer, "m-conc", 8);
    insert_chunk_with_vec(
        &writer,
        1,
        "docs",
        "H1",
        "seed 1",
        "m-conc",
        &synthetic_unit_vec(1, 8),
    );

    let cache = Arc::new(SnapshotCache::new(enabled_config(
        4,
        DEFAULT_SNAPSHOT_MAX_BYTES,
    )));
    let done = Arc::new(AtomicBool::new(false));
    let observed_hits = Arc::new(AtomicUsize::new(0));
    let max_seen_chunks = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(std::sync::Barrier::new(5));

    let mut handles = Vec::new();
    for tid in 0..4 {
        let p = db_path.clone();
        let cache = Arc::clone(&cache);
        let done = Arc::clone(&done);
        let observed_hits = Arc::clone(&observed_hits);
        let max_seen_chunks = Arc::clone(&max_seen_chunks);
        let ready = Arc::clone(&ready);
        handles.push(std::thread::spawn(move || {
            let conn = crate::store::open(&p, false).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            ready.wait();
            let mut prev_len = 0usize;
            while !done.load(Ordering::Acquire) {
                match cache.lookup_or_build(&conn, "m-conc", PrivacyScope::Public) {
                    SnapshotLookup::Hit(snap) => {
                        let n_eligible = snap.eligible_chunk_ids.len();
                        let n_matrix = snap.matrix.keys.len();
                        let n_current = snap.verified.current.len();
                        let n_verified_chunks = snap.verified.chunks.len();
                        assert_eq!(
                            n_matrix, n_current,
                            "reader {tid}: matrix/verified mismatch"
                        );
                        assert_eq!(
                            n_eligible, n_verified_chunks,
                            "reader {tid}: eligible/verified chunks mismatch"
                        );
                        assert_eq!(
                            n_eligible, n_matrix,
                            "reader {tid}: torn generation eligible={n_eligible} matrix={n_matrix}"
                        );
                        assert_eq!(
                            snap.embedding_fp.total as usize, n_matrix,
                            "reader {tid}: embedding_fp out of sync with matrix"
                        );
                        assert_eq!(
                            snap.rebuild_fp.live_chunks as usize, n_eligible,
                            "reader {tid}: rebuild_fp out of sync with eligible"
                        );
                        assert_eq!(
                            snap.lexical_seq as usize, n_eligible,
                            "reader {tid}: lexical_seq out of sync with eligible"
                        );
                        assert!(
                            snap.verified.current.iter().all(|&b| b),
                            "reader {tid}: every chunk in generation must be verified"
                        );
                        assert!(
                            n_eligible >= prev_len,
                            "reader {tid}: saw regression {n_eligible} < {prev_len}"
                        );
                        prev_len = n_eligible;
                        max_seen_chunks.fetch_max(n_eligible, Ordering::Relaxed);
                        observed_hits.fetch_add(1, Ordering::Relaxed);
                    }
                    SnapshotLookup::FallbackLexical { reason } => {
                        assert!(
                            matches!(
                                reason,
                                FallbackReason::UncertainState(_) | FallbackReason::BusyOrError(_)
                            ),
                            "reader {tid}: unexpected fallback reason: {reason}"
                        );
                    }
                }
            }
        }));
    }

    ready.wait();

    // Writer commits sequential chunks while readers concurrently inspect snapshots.
    for id in 2..=30i64 {
        let tx = writer.unchecked_transaction().unwrap();
        let heading = format!("H{id}");
        let text = format!("concurrent body {id}");
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'docs',?2,'sha',1,'indexed','utf8-v3')",
            params![id, format!("docs/p{id}.md")],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(?1,?1,?2,NULL,1,?3)",
            params![id, heading, text],
        )
        .unwrap();
        let sig = crate::semantic::chunk_signature(&chunk_text(&heading, &text));
        tx.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES('m-conc','chunk',?1,?2,?3)",
            params![id, sig, quantize(&synthetic_unit_vec(id as u64, 8))],
        )
        .unwrap();
        tx.commit().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    done.store(true, Ordering::Release);
    for h in handles {
        h.join().unwrap();
    }

    assert!(observed_hits.load(Ordering::Relaxed) > 0);
    // Final lookup after writer completes must observe all 30 chunks.
    let final_snap = cache
        .lookup_or_build(&writer, "m-conc", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert_eq!(final_snap.eligible_chunk_ids.len(), 30);
    assert_eq!(final_snap.matrix.keys.len(), 30);
    assert_eq!(final_snap.lexical_seq, 30);
}

#[test]
fn snapshot_lru_cap_and_byte_budget_eviction_and_fallback() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("lru_budget.db");
    let c = crate::store::open(&db_path, true).unwrap();
    for m in ["m0", "m1", "m2", "m3"] {
        insert_model(&c, m, 32);
        for id_off in 1..=20i64 {
            let sid = match m {
                "m0" => id_off,
                "m1" => 100 + id_off,
                "m2" => 200 + id_off,
                _ => 300 + id_off,
            };
            if c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sources WHERE id=?1)",
                [sid],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
            {
                continue;
            }
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'docs',?2,'sha',1,'indexed','utf8-v3')",
                params![sid, format!("docs/p{sid}.md")],
            )
            .unwrap();
            c.execute(
                "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(?1,?1,'H',NULL,1,'body')",
                [sid],
            )
            .unwrap();
        }
        let sig = crate::semantic::chunk_signature(&chunk_text("H", "body"));
        for sid in 1..=20i64 {
            c.execute(
                "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES(?1,'chunk',?2,?3,?4)",
                params![m, sid, sig, quantize(&synthetic_unit_vec(sid as u64, 32))],
            )
            .unwrap();
        }
    }

    // 1. Entry-cap LRU: max_entries = 2.
    let lru_cache = SnapshotCache::new(enabled_config(2, DEFAULT_SNAPSHOT_MAX_BYTES));
    let s0 = lru_cache
        .lookup_or_build(&c, "m0", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    let s1 = lru_cache
        .lookup_or_build(&c, "m1", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert_eq!(lru_cache.stats().entries, 2);

    // Touch m0 so m1 becomes LRU.
    let s0_hit = lru_cache
        .lookup_or_build(&c, "m0", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert!(Arc::ptr_eq(&s0, &s0_hit));

    // Insert m2 -> evicts m1, keeps m0.
    let _s2 = lru_cache
        .lookup_or_build(&c, "m2", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert_eq!(lru_cache.stats().entries, 2);
    assert_eq!(lru_cache.stats().evictions, 1);
    assert!(Arc::ptr_eq(
        &s0,
        lru_cache
            .lookup_or_build(&c, "m0", PrivacyScope::Public)
            .snapshot()
            .unwrap()
    ));
    let s1_rebuilt = lru_cache
        .lookup_or_build(&c, "m1", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert!(!Arc::ptr_eq(&s1, &s1_rebuilt), "m1 must have been evicted");

    // 2. Byte budget eviction: fit exactly one snapshot (not two).
    let single_bytes = s0.estimated_bytes;
    let byte_cache = SnapshotCache::new(enabled_config(8, single_bytes + single_bytes / 2));
    assert!(
        byte_cache
            .lookup_or_build(&c, "m0", PrivacyScope::Public)
            .is_hit()
    );
    assert_eq!(byte_cache.stats().entries, 1);
    assert!(
        byte_cache
            .lookup_or_build(&c, "m1", PrivacyScope::Public)
            .is_hit()
    );
    assert_eq!(byte_cache.stats().entries, 1, "byte budget must evict m0");
    assert!(byte_cache.stats().total_bytes <= single_bytes + single_bytes / 2);

    // 3. Oversized snapshot exceeds max_bytes -> FallbackLexical without caching.
    let tiny_cache = SnapshotCache::new(enabled_config(8, single_bytes.saturating_sub(1)));
    assert_eq!(
        tiny_cache
            .lookup_or_build(&c, "m0", PrivacyScope::Public)
            .fallback_reason(),
        Some(&FallbackReason::BudgetExceeded)
    );
    assert_eq!(tiny_cache.stats().entries, 0);
    assert_eq!(tiny_cache.stats().total_bytes, 0);
}

#[test]
fn snapshot_privacy_and_workspace_scope_isolation() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("privacy.db");
    let c = crate::store::open(&db_path, true).unwrap();
    insert_model(&c, "m-priv", 4);

    // Chunk 1: public doc in workspace "ws-a".
    insert_chunk_with_vec(
        &c,
        1,
        "ws-a",
        "Public A",
        "public alpha",
        "m-priv",
        &synthetic_unit_vec(1, 4),
    );
    // Chunk 2: personal memory in workspace "ws-a".
    insert_chunk_with_vec(
        &c,
        2,
        "ws-a",
        "Secret A",
        "personal alpha secret",
        "m-priv",
        &synthetic_unit_vec(2, 4),
    );
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','personal','2026-01-01')",
        [],
    )
    .unwrap();
    // Chunk 3: personal memory in workspace "ws-b".
    insert_chunk_with_vec(
        &c,
        3,
        "ws-b",
        "Secret B",
        "personal beta secret",
        "m-priv",
        &synthetic_unit_vec(3, 4),
    );
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(3,'fact','personal','2026-01-01')",
        [],
    )
    .unwrap();

    let cache = SnapshotCache::new(enabled_config(8, DEFAULT_SNAPSHOT_MAX_BYTES));
    let pub_snap = cache
        .lookup_or_build(&c, "m-priv", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    let ws_a_snap = cache
        .lookup_or_build(
            &c,
            "m-priv",
            PrivacyScope::Personal {
                workspace: "ws-a".to_string(),
            },
        )
        .snapshot()
        .cloned()
        .unwrap();
    let ws_b_snap = cache
        .lookup_or_build(
            &c,
            "m-priv",
            PrivacyScope::Personal {
                workspace: "ws-b".to_string(),
            },
        )
        .snapshot()
        .cloned()
        .unwrap();
    let personal_only_snap = cache
        .lookup_or_build(
            &c,
            "m-priv",
            PrivacyScope::Personal {
                workspace: String::new(),
            },
        )
        .snapshot()
        .cloned()
        .unwrap();

    assert_eq!(cache.stats().entries, 4, "each scope gets its own entry");
    assert!(!Arc::ptr_eq(&pub_snap, &ws_a_snap));
    assert!(!Arc::ptr_eq(&ws_a_snap, &ws_b_snap));
    assert!(!Arc::ptr_eq(&pub_snap.matrix, &ws_a_snap.matrix));

    // Public snapshot MUST NOT contain or expose personal chunk IDs 2 or 3 anywhere.
    assert_eq!(pub_snap.eligible_chunk_ids, HashSet::from([1]));
    assert_eq!(pub_snap.matrix.keys, vec![(0, 1)]);
    assert_eq!(pub_snap.verified.chunks, HashSet::from([1]));

    // Workspace A contains only ws-a chunks (1 and 2), never ws-b (3).
    assert_eq!(ws_a_snap.eligible_chunk_ids, HashSet::from([1, 2]));
    assert_eq!(ws_a_snap.matrix.keys, vec![(0, 1), (0, 2)]);

    // Workspace B contains only ws-b chunk (3), never ws-a (1 or 2).
    assert_eq!(ws_b_snap.eligible_chunk_ids, HashSet::from([3]));
    assert_eq!(ws_b_snap.matrix.keys, vec![(0, 3)]);

    // Empty-workspace personal scope contains only personal-memory chunks (2 and 3), never public (1).
    assert_eq!(personal_only_snap.eligible_chunk_ids, HashSet::from([2, 3]));
    assert_eq!(personal_only_snap.matrix.keys, vec![(0, 2), (0, 3)]);

    // Mutating DB invalidates all scopes for that DB together.
    c.execute("UPDATE memories SET scope='project' WHERE source_id=2", [])
        .unwrap();
    let pub_after = cache
        .lookup_or_build(&c, "m-priv", PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();
    assert_eq!(pub_after.eligible_chunk_ids, HashSet::from([1, 2]));
    assert_eq!(cache.stats().entries, 1, "all prior scope entries dropped");
}

#[test]
fn snapshot_uncertain_and_in_memory_db_fallback_to_lexical() {
    let cache = SnapshotCache::new(enabled_config(4, DEFAULT_SNAPSHOT_MAX_BYTES));

    // 1. In-memory database falls back cleanly.
    let mem = Connection::open_in_memory().unwrap();
    mem.execute_batch(MIGRATION).unwrap();
    assert_eq!(
        cache
            .lookup_or_build(&mem, "m-mem", PrivacyScope::Public)
            .fallback_reason(),
        Some(&FallbackReason::InMemoryDb)
    );

    // 2. Active transaction falls back without publishing uncommitted data.
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("uncertain.db");
    let mut c = crate::store::open(&db_path, true).unwrap();
    insert_model(&c, "m-unc", 4);
    insert_chunk_with_vec(
        &c,
        1,
        "docs",
        "H1",
        "ok",
        "m-unc",
        &synthetic_unit_vec(1, 4),
    );
    {
        let tx = c.transaction().unwrap();
        assert_eq!(
            cache
                .lookup_or_build(&tx, "m-unc", PrivacyScope::Public)
                .fallback_reason(),
            Some(&FallbackReason::ActiveTransaction)
        );
    }

    // 3. Missing schema falls back cleanly.
    let bare_path = t.path().join("bare.db");
    let bare = Connection::open(&bare_path).unwrap();
    assert_eq!(
        cache
            .lookup_or_build(&bare, "m-unc", PrivacyScope::Public)
            .fallback_reason(),
        Some(&FallbackReason::SchemaUnavailable)
    );

    // 4. Corrupt vector causes fallback and clears any previously cached entry for that key.
    assert!(
        cache
            .lookup_or_build(&c, "m-unc", PrivacyScope::Public)
            .is_hit()
    );
    c.execute(
        "UPDATE embeddings SET vector=zeroblob(8) WHERE model='m-unc' AND id=1",
        [],
    )
    .unwrap();
    match cache.lookup_or_build(&c, "m-unc", PrivacyScope::Public) {
        SnapshotLookup::FallbackLexical {
            reason: FallbackReason::BusyOrError(_),
        } => {}
        other => panic!(
            "expected BusyOrError fallback, got {:?}",
            other.fallback_reason()
        ),
    }
    assert_eq!(cache.stats().entries, 0);
}

#[test]
fn snapshot_exact_eligible_ids_and_dense_ranking_parity_vs_baseline() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("parity.db");
    let model_id = "m-parity";
    let (c, public_ids, personal_ids) =
        build_synthetic_corpus(&db_path, model_id, DIM, 200, 10, 5, 15);
    assert!(!public_ids.is_empty());
    assert!(!personal_ids.is_empty());

    // Baseline path.
    let base_m = matrix(&c, model_id).unwrap();
    let base_v = verified(&c, model_id, &base_m).unwrap();

    // Snapshot path.
    let cache = SnapshotCache::new(enabled_config(4, DEFAULT_SNAPSHOT_MAX_BYTES));
    let snap = cache
        .lookup_or_build(&c, model_id, PrivacyScope::Public)
        .snapshot()
        .cloned()
        .unwrap();

    assert_eq!(snap.eligible_chunk_ids, public_ids);
    assert_eq!(snap.verified.chunks, base_v.chunks);
    assert_eq!(snap.verified.records, base_v.records);
    for pid in &personal_ids {
        assert!(!snap.eligible_chunk_ids.contains(pid));
        assert!(snap.matrix.keys.binary_search(&(0, *pid)).is_err());
    }

    // Held-out queries must produce bit-identical eligible-ID ordering and dense cosine scores.
    for q_seed in [900_001u64, 900_002, 900_003, 900_004, 900_005] {
        let q = synthetic_unit_vec(q_seed, DIM);
        let base_rank = score_current_dense(&base_m, &base_v, &q);
        let snap_rank = score_current_dense(&snap.matrix, &snap.verified, &q);
        assert_eq!(
            snap_rank, base_rank,
            "query seed {q_seed}: snapshot dense ranking must exactly match baseline"
        );
    }
}

/// Release-mode benchmark for #733: cold/warm snapshot latency, invalidation/rebuild cost,
/// baseline `matrix`+`verified` comparison, and estimated resident RAM across 1k and 10k vectors.
/// Run with:
/// `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search semantic::cache::tests::bench_ -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_resident_snapshot() {
    if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
        eprintln!("skipping bench_resident_snapshot (set FOOTNOTE_RUN_BENCHES=1 to run)");
        return;
    }
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let avx2_detected = {
        #[cfg(target_arch = "x86_64")]
        {
            std::arch::is_x86_feature_detected!("avx2")
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            false
        }
    };
    let avail_cpus = std::thread::available_parallelism().map_or(1, |p| p.get());
    let dim = DIM;
    let personal_pct = 5usize;
    let stale_pct = 2usize;

    let mut cells = Vec::new();
    for &(n_chunks, n_records, cold_rounds, warm_rounds, inv_rounds) in &[
        (1_000usize, 50usize, 15usize, 200usize, 10usize),
        (10_000usize, 200usize, 7usize, 200usize, 5usize),
    ] {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join(format!("bench_{n_chunks}.db"));
        let model_id = format!("bench-model-{n_chunks}");
        let (c1, public_ids, personal_ids) = build_synthetic_corpus(
            &db_path,
            &model_id,
            dim,
            n_chunks,
            personal_pct,
            stale_pct,
            n_records,
        );
        let c2 = crate::store::open(&db_path, true).unwrap();

        // Baseline cold/warm (`matrix` + `verified`).
        let mut base_cold_ms = Vec::with_capacity(cold_rounds);
        for _ in 0..cold_rounds {
            unload();
            let start = Instant::now();
            let m = matrix(&c1, &model_id).unwrap();
            let _v = verified(&c1, &model_id, &m).unwrap();
            base_cold_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let mut base_warm_ms = Vec::with_capacity(warm_rounds);
        for _ in 0..warm_rounds {
            let start = Instant::now();
            let m = matrix(&c1, &model_id).unwrap();
            let _v = verified(&c1, &model_id, &m).unwrap();
            base_warm_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        unload();

        // Snapshot cold build & warm lookup.
        let cache = SnapshotCache::new(enabled_config(8, 256 * 1024 * 1024));
        let mut snap_cold_ms = Vec::with_capacity(cold_rounds);
        let mut last_bytes = 0usize;
        let mut matrix_rows = 0usize;
        for _ in 0..cold_rounds {
            cache.clear();
            let start = Instant::now();
            let snap = cache
                .lookup_or_build(&c1, &model_id, PrivacyScope::Public)
                .snapshot()
                .cloned()
                .unwrap();
            snap_cold_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            last_bytes = snap.estimated_bytes;
            matrix_rows = snap.matrix.keys.len();
        }
        let mut snap_warm_ms = Vec::with_capacity(warm_rounds);
        for _ in 0..warm_rounds {
            let start = Instant::now();
            let _snap = cache
                .lookup_or_build(&c1, &model_id, PrivacyScope::Public)
                .snapshot()
                .cloned()
                .unwrap();
            snap_warm_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }

        // Invalidation + rebuild latency after same-connection write.
        let mut inv_same_ms = Vec::with_capacity(inv_rounds);
        for i in 0..inv_rounds {
            let id = (n_chunks + 1 + i) as i64;
            insert_chunk_with_vec(
                &c1,
                id,
                "docs",
                "Same",
                "same-conn write",
                &model_id,
                &synthetic_unit_vec(2_000_000 + id as u64, dim),
            );
            let start = Instant::now();
            let _snap = cache
                .lookup_or_build(&c1, &model_id, PrivacyScope::Public)
                .snapshot()
                .cloned()
                .unwrap();
            inv_same_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }

        // Invalidation + rebuild latency after separate-connection write.
        let mut inv_other_ms = Vec::with_capacity(inv_rounds);
        for i in 0..inv_rounds {
            let id = (n_chunks + 1 + inv_rounds + i) as i64;
            insert_chunk_with_vec(
                &c2,
                id,
                "docs",
                "Other",
                "other-conn write",
                &model_id,
                &synthetic_unit_vec(3_000_000 + id as u64, dim),
            );
            let start = Instant::now();
            let _snap = cache
                .lookup_or_build(&c1, &model_id, PrivacyScope::Public)
                .snapshot()
                .cloned()
                .unwrap();
            inv_other_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }

        // Dense score parity check on final cell corpus isn't skipped; also verify memory breakdown.
        let snap_final = cache
            .lookup_or_build(&c1, &model_id, PrivacyScope::Public)
            .snapshot()
            .cloned()
            .unwrap();
        let matrix_bytes = snap_final
            .matrix
            .keys
            .capacity()
            .saturating_mul(std::mem::size_of::<(u8, i64)>())
            .saturating_add(snap_final.matrix.sigs.text.capacity())
            .saturating_add(
                snap_final
                    .matrix
                    .sigs
                    .ends
                    .capacity()
                    .saturating_mul(std::mem::size_of::<usize>()),
            )
            .saturating_add(
                snap_final
                    .matrix
                    .scale
                    .capacity()
                    .saturating_mul(std::mem::size_of::<f32>()),
            )
            .saturating_add(snap_final.matrix.q.capacity());
        let eligible_bytes = snap_final
            .eligible_chunk_ids
            .capacity()
            .saturating_mul(std::mem::size_of::<i64>() + 1);
        let verified_bytes = snap_final
            .verified
            .current
            .capacity()
            .saturating_add(
                snap_final
                    .verified
                    .chunks
                    .capacity()
                    .saturating_mul(std::mem::size_of::<i64>() + 1),
            )
            .saturating_add(
                snap_final
                    .verified
                    .records
                    .capacity()
                    .saturating_mul(std::mem::size_of::<i64>() + 1),
            );

        cells.push(json!({
            "corpus": {
                "total_chunks": n_chunks,
                "public_chunks": public_ids.len(),
                "personal_chunks": personal_ids.len(),
                "stale_pct": stale_pct,
                "records": n_records,
                "dimension": dim,
                "matrix_rows_public": matrix_rows,
            },
            "baseline_matrix_verified": {
                "cold": percentile_stats(&base_cold_ms),
                "warm": percentile_stats(&base_warm_ms),
            },
            "resident_snapshot": {
                "cold_build": percentile_stats(&snap_cold_ms),
                "warm_lookup": percentile_stats(&snap_warm_ms),
                "invalidation_rebuild_same_conn": percentile_stats(&inv_same_ms),
                "invalidation_rebuild_separate_conn": percentile_stats(&inv_other_ms),
                "estimated_bytes": last_bytes,
                "estimated_mib": ((last_bytes as f64 / (1024.0 * 1024.0)) * 1000.0).round() / 1000.0,
                "breakdown_bytes": {
                    "matrix": matrix_bytes,
                    "eligible_chunk_ids": eligible_bytes,
                    "verified": verified_bytes,
                },
            }
        }));
    }

    let report = json!({
        "issue": 733,
        "build_profile": "release",
        "hardware": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "logical_cpus": avail_cpus,
            "avx2": avx2_detected,
        },
        "config": {
            "default_enabled": SnapshotConfig::default().enabled,
            "bench_max_entries": 8,
            "bench_max_bytes": 256 * 1024 * 1024,
            "personal_pct": personal_pct,
            "stale_pct": stale_pct,
            "dimension": dim,
        },
        "cells": cells,
    });
    println!("BENCH_JSON_BEGIN");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    println!("BENCH_JSON_END");
}

#[test]
fn warm_multi_corpus_over_eight_keeps_all_matrices_resident() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let corpora = 12usize;
    let model_id = "multi-corpus-model";
    let mut dbs = Vec::with_capacity(corpora);
    let mut first_arcs = Vec::with_capacity(corpora);

    for i in 0..corpora {
        let db_path = t.path().join(format!("corpus_{i}.db"));
        let c = seed_doc_chunks(
            &db_path,
            &[("H0", "Alpha content."), ("H1", "Beta content.")],
        );
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',4)",
            [model_id],
        )
        .unwrap();
        let v = quantize(&[1.0, 0.0, 0.0, 0.0]);
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'s1',?2)",
            rusqlite::params![model_id, v],
        )
        .unwrap();
        let m = matrix(&c, model_id).unwrap();
        assert_eq!(m.keys.len(), 1);
        first_arcs.push(m);
        dbs.push(c);
    }

    assert_eq!(
        MATRICES.len(),
        corpora,
        "all {corpora} corpora must stay warm"
    );
    // Second pass: zero reloads (exact same Arc pointer and warm_vector_count is Some).
    for (i, c) in dbs.iter().enumerate() {
        assert_eq!(warm_vector_count(c, model_id).unwrap(), Some(1));
        let again = matrix(c, model_id).unwrap();
        assert!(
            Arc::ptr_eq(&first_arcs[i], &again),
            "corpus {i} matrix reloaded while warm"
        );
    }
    unload();
}

#[test]
fn concurrent_helper_slots_never_exceed_process_cap() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cap = 3usize;
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    std::thread::scope(|s| {
        for _ in 0..12 {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            s.spawn(move || {
                for _ in 0..50 {
                    let lease = crate::semantic::HelperSlots::acquire_with_cap(4, cap);
                    let taken = lease.count();
                    if taken > 0 {
                        let now = active.fetch_add(taken, Ordering::SeqCst) + taken;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::yield_now();
                        active.fetch_sub(taken, Ordering::SeqCst);
                    }
                    drop(lease);
                }
            });
        }
    });

    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(
        crate::semantic::ACTIVE_SCAN_HELPERS.load(Ordering::SeqCst),
        0,
        "all helper slots must be released after threads exit"
    );
    assert!(
        peak.load(Ordering::SeqCst) <= cap,
        "peak concurrent helpers {} exceeded cap {cap}",
        peak.load(Ordering::SeqCst)
    );
}

#[test]
fn dense_and_rabitq_rankings_are_bit_identical_across_thread_counts() {
    use crate::semantic::fuse::Dense;
    use crate::semantic::rabitq::RabitqIndex;

    let n = 512usize;
    let dim = 64usize;
    let mut keys = Vec::with_capacity(n);
    let mut sigs = SigStore::with_capacity(n);
    let mut scale = Vec::with_capacity(n);
    let mut q = Vec::with_capacity(n * dim);
    let mut rabitq_rows = Vec::with_capacity(n);

    for i in 0..n {
        let v_f64 = synthetic_unit_vec(10_000 + i as u64, dim);
        let blob = quantize(&v_f64);
        let s = crate::semantic::quant::check_blob(&blob).unwrap();
        keys.push((0u8, i as i64 + 1));
        sigs.push(&format!("sig_{i}"));
        scale.push(s);
        let raw = crate::semantic::quant::blob_i8(&blob);
        q.extend_from_slice(raw);
        let v_f32: Vec<f32> = v_f64.into_iter().map(|x| x as f32).collect();
        rabitq_rows.push(((0u8, i as i64 + 1), v_f32));
    }

    let mat = Arc::new(Matrix {
        dim,
        keys,
        sigs,
        scale,
        q,
    });
    let qvec: Vec<f32> = synthetic_unit_vec(99_999, dim)
        .into_iter()
        .map(|x| x as f32)
        .collect();

    // Dense scan: 1 thread vs 2, 4, 8 threads must produce bit-identical cosines and z-scores.
    let dot = crate::semantic::quant::dot_kernel();
    let base =
        Dense::scan_with_options(&[Arc::clone(&mat)], &[&qvec], None, |_, _| true, dot, 1, 1);
    for threads in [2usize, 4, 8] {
        let par = Dense::scan_with_options(
            &[Arc::clone(&mat)],
            &[&qvec],
            None,
            |_, _| true,
            dot,
            1,
            threads,
        );
        assert_eq!(base.cos.len(), par.cos.len());
        for (a, b) in base.cos.iter().zip(&par.cos) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "cos mismatch at {threads} threads"
            );
        }
        for (a, b) in base.z.iter().zip(&par.z) {
            assert_eq!(a.to_bits(), b.to_bits(), "z mismatch at {threads} threads");
        }
    }

    // RaBitQ top-m: 1 thread vs 2, 4, 8 threads must return identical ordered keys.
    let idx = RabitqIndex::build_from_vectors(dim, &rabitq_rows).unwrap();
    let mask = vec![true; n];
    let base_top = idx.top_m_with_options_test(&qvec, 50, &mask, 1, 1).unwrap();
    for threads in [2usize, 4, 8] {
        let par_top = idx
            .top_m_with_options_test(&qvec, 50, &mask, 1, threads)
            .unwrap();
        assert_eq!(
            base_top, par_top,
            "rabitq top-m mismatch at {threads} threads"
        );
    }
}

#[test]
fn append_only_clean_state_skips_full_verify_and_matches_exact() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m-append", DIM);
    let (id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let mut fake = make_fake_encoder(Arc::new(AtomicUsize::new(0)));

    let mut c = seed_doc_chunks(
        &t.path().join("append_verify.db"),
        &[
            ("H0", "First chunk body text."),
            ("H1", "Second chunk body text."),
        ],
    );
    let mut rebuild = |c: &mut Connection| {
        rebuild_batches_with_encoder(
            c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
    };
    rebuild(&mut c);

    // Warm the verified cache once on the clean state.
    let (m, fp) = matrix_with_fp(&c, &id).unwrap();
    let _ = verified_with_fp(&c, &id, &m, Some(fp)).unwrap();

    // Append one new public source + chunk (simulates a single `footnote_remember` before async embed).
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','memory:10','s10',1,'indexed','memory')",
        [],
    )
    .unwrap();
    let pub_src = c.last_insert_rowid();
    c.execute(
        "INSERT INTO chunks(source_id,heading,page,line,text) VALUES(?1,'H2',NULL,1,'new public memory')",
        [pub_src],
    )
    .unwrap();
    let pub_chunk = c.last_insert_rowid();

    assert!(
        verified_from_clean_state(&c, &id, &m).unwrap().is_none(),
        "exact clean-state contract must still return None after append"
    );
    let before = FULL_VERIFY_CALLS.with(std::cell::Cell::get);
    let v = verified_with_fp(&c, &id, &m, Some(fp)).unwrap();
    let after = FULL_VERIFY_CALLS.with(std::cell::Cell::get);
    assert_eq!(
        after - before,
        0,
        "append-only clean write must not trigger full-text verify()"
    );
    let full = verify(&c, &m).unwrap();
    assert_eq!(v.current, full.current);
    assert_eq!(v.chunks, full.chunks);
    assert_eq!(v.records, full.records);
    assert!(v.chunks.contains(&pub_chunk));

    // Append a personal memory and flip an existing chunk's memory to personal: both stay excluded.
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','memory:11','s11',1,'indexed','memory')",
        [],
    )
    .unwrap();
    let priv_src = c.last_insert_rowid();
    c.execute(
        "INSERT INTO chunks(source_id,heading,page,line,text) VALUES(?1,'',NULL,1,'private note')",
        [priv_src],
    )
    .unwrap();
    let priv_chunk = c.last_insert_rowid();
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact','personal','2026-12-27')",
        [priv_src],
    )
    .unwrap();
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(1,'fact','personal','2026-12-27')",
        [],
    )
    .unwrap();

    let before = FULL_VERIFY_CALLS.with(std::cell::Cell::get);
    let v = verified_with_fp(&c, &id, &m, Some(fp)).unwrap();
    let after = FULL_VERIFY_CALLS.with(std::cell::Cell::get);
    assert_eq!(after - before, 0);
    let full = verify(&c, &m).unwrap();
    assert_eq!(v.current, full.current);
    assert_eq!(v.chunks, full.chunks);
    assert_eq!(v.records, full.records);
    assert!(!v.chunks.contains(&priv_chunk));
    assert!(!v.chunks.contains(&1));
    assert!(!v.current[0]);
}

#[test]
fn append_only_clean_state_fails_closed() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "m-append-closed", DIM);
    let (id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let mut fake = make_fake_encoder(Arc::new(AtomicUsize::new(0)));

    let mut c = seed_doc_chunks(
        &t.path().join("append_closed.db"),
        &[("H0", "First body."), ("H1", "Second body.")],
    );
    let mut rebuild = |c: &mut Connection| {
        rebuild_batches_with_encoder(
            c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
    };
    let append_chunk = |c: &Connection, text: &str| {
        c.execute(
            "INSERT INTO chunks(source_id,heading,page,line,text) VALUES(1,'H',NULL,1,?1)",
            [text],
        )
        .unwrap();
    };

    // 1. Update invalidates append-only fast path (dirty > 0).
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    append_chunk(&c, "appended");
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_some()
    );
    c.execute("UPDATE chunks SET text='mutated' WHERE id=1", [])
        .unwrap();
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_none()
    );

    // 2. Inserting a record invalidates append-only fast path.
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    append_chunk(&c, "appended2");
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_some()
    );
    c.execute(
        "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('fp1','{}','sha','validated',1)",
        [],
    )
    .unwrap();
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_none()
    );

    // 3. Dropped dirty trigger invalidates append-only fast path.
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    append_chunk(&c, "appended3");
    let trig_sql: String = c
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='embedding_state_dirty_chunks_u'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    c.execute_batch("DROP TRIGGER embedding_state_dirty_chunks_u")
        .unwrap();
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_none()
    );
    c.execute_batch(&trig_sql).unwrap();
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_some()
    );

    // 4. Manual insert at or below stored max_chunk_id (gap-fill) invalidates append-only fast path.
    c.execute("DELETE FROM chunks WHERE id=1", []).unwrap();
    rebuild(&mut c);
    let m = matrix(&c, &id).unwrap();
    append_chunk(&c, "tail");
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_some()
    );
    c.execute(
        "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H',NULL,1,'gap-fill')",
        [],
    )
    .unwrap();
    assert!(
        verified_from_append_only_clean_state(&c, &id, &m)
            .unwrap()
            .is_none()
    );
}
