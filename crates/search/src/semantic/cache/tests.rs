use super::*;
use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
use crate::semantic::embed_cache_tests::{
    deterministic_vec, make_fake_encoder, make_synthetic_model, seed_doc_chunks,
};
use crate::semantic::quant::quantize;
use crate::semantic::rebuild::{
    CacheTarget, EMBEDDING_STATE_SCHEMA, rebuild_batches_with_encoder, rebuild_fingerprint,
};
use crate::semantic::resident_tests::{cache_db, corpus, go, ids};
use crate::semantic::{DIM, MIGRATION, helper_hash, identity, signatures, unload};
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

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
    static TEST_SCAN_HELPERS: AtomicUsize = AtomicUsize::new(0);
    let cap = 3usize;
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    std::thread::scope(|s| {
        for _ in 0..12 {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            s.spawn(move || {
                for _ in 0..50 {
                    let lease =
                        crate::semantic::HelperSlots::acquire_with_cap(&TEST_SCAN_HELPERS, 4, cap);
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
        TEST_SCAN_HELPERS.load(Ordering::SeqCst),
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

#[test]
fn get_or_build_budgeted_skips_publish_after_concurrent_commit() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("concurrent_build.sqlite");
    let c1 = crate::store::open(&db_path, true).unwrap();
    let c2 = crate::store::open(&db_path, true).unwrap();
    let id = "test-concurrent-publish";
    c1.execute(
        "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
        [id],
    )
    .unwrap();
    let v1 = quantize(&[1.0, 0.0]);
    let v2 = quantize(&[0.0, 1.0]);
    c1.execute(
        "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sig1',?2)",
        params![id, v1],
    )
    .unwrap();

    let key = matrix_key(&c1, id).unwrap();
    let first_fp = embedding_fingerprint(&c1, id).unwrap();
    let (first, _) = MATRICES
        .get_or_build_budgeted(
            &c1,
            key.clone(),
            BudgetPool::Matrices,
            || Ok(first_fp),
            |fp| {
                // Commit from a second connection during the build, then read on c1 so its
                // data_version advances before `get_or_build_budgeted` decides whether to cache.
                c2.execute(
                    "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',2,'sig2',?2)",
                    params![id, v2],
                )
                .unwrap();
                let _: i64 = c1
                    .query_row("SELECT count(*) FROM embeddings WHERE model=?1", [id], |r| {
                        r.get(0)
                    })
                    .unwrap();
                load_matrix(&c1, id, fp)
            },
            |m| estimate_matrix_bytes(m),
        )
        .unwrap();
    assert_eq!(
        first.keys.len(),
        2,
        "build read saw the committed second vector"
    );
    assert!(
        !MATRICES.keys().contains(&key),
        "entry built across a concurrent commit must not be published into the cache"
    );

    // Next read on c1 must miss the cache and observe the updated fingerprint and vectors.
    let (second, second_fp) = matrix_with_fp(&c1, id).unwrap();
    assert_eq!(second_fp.total, 2);
    assert_eq!(second.keys, vec![(0, 1), (0, 2)]);
}

#[test]
fn swapping_memory_scopes_invalidates_verified_state() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let model = make_synthetic_model(t.path(), "scope-swap", 4);
    let (id, _) = identity(&model).unwrap();
    let cache = EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let mut fake = make_fake_encoder(Arc::new(AtomicUsize::new(0)));

    let mut c = seed_doc_chunks(
        &t.path().join("scope_swap.db"),
        &[("First", "first body text"), ("Second", "second body text")],
    );
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(1,'fact','alpha','2026-01-01'),(2,'fact','personal','2026-01-01')",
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

    let (m, fp) = matrix_with_fp(&c, &id).unwrap();
    let v1 = verified_with_fp(&c, &id, &m, Some(fp)).unwrap();
    let s1 = corpus_state(&c).unwrap();
    assert!(v1.chunks.contains(&1));
    assert!(!v1.chunks.contains(&2));

    // Swap scopes so private-memory count stays 1, while the private source_id set changes.
    c.execute_batch(
        "BEGIN IMMEDIATE;
         UPDATE memories SET scope='personal' WHERE source_id=1;
         UPDATE memories SET scope='alpha' WHERE source_id=2;
         COMMIT;",
    )
    .unwrap();

    let s2 = corpus_state(&c).unwrap();
    assert_ne!(
        s1, s2,
        "swapping scopes of two memories must change CorpusState"
    );
    let v2 = verified_with_fp(&c, &id, &m, Some(fp)).unwrap();
    assert!(!Arc::ptr_eq(&v1, &v2));
    assert!(!v2.chunks.contains(&1));
    assert!(v2.chunks.contains(&2));
}

#[test]
fn retire_unlisted_models_evicts_cached_entries() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("retire_cache.db");
    let c = seed_doc_chunks(
        &db_path,
        &[("First", "first body text"), ("Second", "second body text")],
    );
    let v = quantize(&[1.0, 0.0, 0.0, 0.0]);
    for model_id in ["keep-model", "retire-model"] {
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',4)",
            [model_id],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'s1',?2)",
            params![model_id, v],
        )
        .unwrap();
        let (m, fp) = matrix_with_fp(&c, model_id).unwrap();
        verified_with_fp(&c, model_id, &m, Some(fp)).unwrap();
        rabitq_index(&c, model_id).unwrap();
    }

    let keep_key = matrix_key(&c, "keep-model").unwrap();
    let retire_key = matrix_key(&c, "retire-model").unwrap();
    assert!(MATRICES.keys().contains(&retire_key));
    assert!(RABITQ_INDICES.keys().contains(&retire_key));
    assert!(VERIFIED.keys().contains(&retire_key));

    let report = crate::semantic::retire_unlisted_models(&c, &["keep-model"]).unwrap();
    assert_eq!(report.retired_models, 1);

    assert!(!MATRICES.keys().contains(&retire_key));
    assert!(!RABITQ_INDICES.keys().contains(&retire_key));
    assert!(!VERIFIED.keys().contains(&retire_key));
    assert!(MATRICES.keys().contains(&keep_key));
    assert!(RABITQ_INDICES.keys().contains(&keep_key));
    assert!(VERIFIED.keys().contains(&keep_key));
}
