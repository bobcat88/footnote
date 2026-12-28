use super::*;

/// First 8 bytes of SHA-256 of `model\0key\0blob` (Python `hashlib`); stored rows depend on it.
#[test]
fn entry_checksum_golden_value() {
    let sum = entry_checksum("model-sha", "content-key", &[1, 2, 3, 4]);
    assert_eq!(footnote_core::hex_lower(&sum), "eace23e0620a5e2a");
}

fn unit_blob(dim: usize, seed: usize) -> Vec<u8> {
    let mut v: Vec<f64> = (0..dim)
        .map(|i| (((i * 31 + seed * 17) % 101) as f64 - 50.0) / 50.0)
        .collect();
    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-9);
    for x in &mut v {
        *x /= norm;
    }
    crate::semantic::quantize_vector(&v)
}

#[test]
fn round_trip_and_strict_model_sha256_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let cache = EmbedCache::open(&dir.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    let b1 = unit_blob(384, 1);
    let b2 = unit_blob(384, 2);

    let written = cache
        .put_batch(
            "model-a",
            "recipe-1",
            384,
            &[("key-1", &b1), ("key-2", &b2)],
        )
        .unwrap();
    assert_eq!(written, 2);

    // Exact model + recipe + dim hits cleanly.
    let hit = cache.get_batch("model-a", "recipe-1", 384, &["key-1", "key-2", "missing"]);
    assert_eq!(hit.corrupt, 0);
    assert_eq!(hit.hits.len(), 2);
    assert_eq!(hit.hits["key-1"], b1);
    assert_eq!(hit.hits["key-2"], b2);

    // Different model_sha256 shares nothing.
    let other_model = cache.get_batch("model-b", "recipe-1", 384, &["key-1", "key-2"]);
    assert!(other_model.hits.is_empty());
    assert_eq!(other_model.corrupt, 0);

    // Same content key stored under model-b stays isolated from model-a.
    let b1_other = unit_blob(384, 99);
    cache
        .put_batch("model-b", "recipe-1", 384, &[("key-1", &b1_other)])
        .unwrap();
    assert_eq!(
        cache.get_batch("model-a", "recipe-1", 384, &["key-1"]).hits["key-1"],
        b1
    );
    assert_eq!(
        cache.get_batch("model-b", "recipe-1", 384, &["key-1"]).hits["key-1"],
        b1_other
    );
}

#[test]
fn corrupt_entries_fail_open_are_purged_and_recover_on_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    let valid = unit_blob(384, 7);
    cache
        .put_batch(
            "model-a",
            "recipe-1",
            384,
            &[
                ("good", &valid),
                ("bitflip", &valid),
                ("badscale", &valid),
                ("wronglen", &valid),
                ("wrongrecipe", &valid),
            ],
        )
        .unwrap();

    // Corrupt entries directly in SQLite.
    let raw = Connection::open(&path).unwrap();
    // 1. Single bit flip in quantized vector (checksum mismatch).
    let mut flipped = valid.clone();
    flipped[10] ^= 0x01;
    raw.execute(
        "UPDATE embed_cache SET vector=?1 WHERE content_key='bitflip'",
        [&flipped],
    )
    .unwrap();
    // 2. NaN scale + matching checksum (still rejected by validate_vector_blob).
    let mut nan_blob = valid.clone();
    nan_blob[..4].copy_from_slice(&f32::NAN.to_le_bytes());
    let nan_cs = entry_checksum("model-a", "badscale", &nan_blob);
    raw.execute(
        "UPDATE embed_cache SET vector=?1, checksum=?2 WHERE content_key='badscale'",
        params![&nan_blob, nan_cs.as_slice()],
    )
    .unwrap();
    // 3. Truncated blob + matching checksum.
    let short_blob = valid[..100].to_vec();
    let short_cs = entry_checksum("model-a", "wronglen", &short_blob);
    raw.execute(
        "UPDATE embed_cache SET vector=?1, checksum=?2 WHERE content_key='wronglen'",
        params![&short_blob, short_cs.as_slice()],
    )
    .unwrap();
    // 4. Stale recipe (normal miss, not corruption).
    raw.execute(
        "UPDATE embed_cache SET recipe='old-recipe' WHERE content_key='wrongrecipe'",
        [],
    )
    .unwrap();
    drop(raw);

    let res = cache.get_batch(
        "model-a",
        "recipe-1",
        384,
        &["good", "bitflip", "badscale", "wronglen", "wrongrecipe"],
    );
    assert_eq!(res.hits.len(), 1);
    assert_eq!(res.hits["good"], valid);
    assert_eq!(res.corrupt, 3);
    // Only genuinely corrupt entries were purged; good and wrongrecipe survive.
    assert_eq!(cache.stats().unwrap().entries, 2);
    let old_recipe_hit = cache.get_batch("model-a", "old-recipe", 384, &["wrongrecipe"]);
    assert_eq!(old_recipe_hit.corrupt, 0);
    assert_eq!(old_recipe_hit.hits["wrongrecipe"], valid);

    // Rewriting a fresh valid vector for a formerly corrupt key recovers cleanly.
    let fresh = unit_blob(384, 42);
    assert_eq!(
        cache
            .put_batch("model-a", "recipe-1", 384, &[("bitflip", &fresh)])
            .unwrap(),
        1
    );
    let recovered = cache.get_batch("model-a", "recipe-1", 384, &["bitflip"]);
    assert_eq!(recovered.corrupt, 0);
    assert_eq!(recovered.hits["bitflip"], fresh);
}

#[test]
fn corrupt_sqlite_file_recovers_cleanly_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    std::fs::write(&path, b"not a sqlite database at all!!!").unwrap();

    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    assert_eq!(cache.stats().unwrap().entries, 0);
    let blob = unit_blob(384, 3);
    assert_eq!(cache.put_batch("m", "r", 384, &[("k1", &blob)]).unwrap(), 1);
    assert_eq!(cache.get_batch("m", "r", 384, &["k1"]).hits["k1"], blob);
}

#[test]
fn batch_lookup_reports_sqlite_prepare_and_step_failures_as_misses() {
    let dir = tempfile::tempdir().unwrap();
    let cache = EmbedCache::open(&dir.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
    cache.conn.execute_batch("DROP TABLE embed_cache").unwrap();
    let lookup = cache.get_batch("m", "r", 8, &["k"]);
    assert!(lookup.hits.is_empty() && lookup.error.is_some());

    cache
        .conn
        .execute_batch(
            "CREATE VIEW embed_cache AS
        SELECT 'm' model_sha256, 'k' content_key, 'r' recipe, 8 dim,
        abs(-9223372036854775808) vector, X'00' checksum",
        )
        .unwrap();
    let lookup = cache.get_batch("m", "r", 8, &["k"]);
    assert!(lookup.hits.is_empty());
    assert!(lookup.error.unwrap().to_string().contains("overflow"));
}

#[test]
fn current_version_missing_tables_recreates_and_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let c = Connection::open(&path).unwrap();
    c.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
        .unwrap();
    drop(c);

    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    assert_eq!(cache.stats().unwrap().entries, 0);
    let blob = unit_blob(8, 1);
    assert_eq!(cache.put_batch("m", "r", 8, &[("k1", &blob)]).unwrap(), 1);
    assert_eq!(cache.get_batch("m", "r", 8, &["k1"]).hits["k1"], blob);
}

#[test]
fn current_version_missing_column_recreates_and_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(SCHEMA_SQL).unwrap();
    write_meta(&c, 0, 0, 0).unwrap();
    c.execute_batch("ALTER TABLE embed_cache DROP COLUMN recipe;")
        .unwrap();
    c.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
        .unwrap();
    drop(c);

    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    assert_eq!(cache.stats().unwrap().entries, 0);
    let blob = unit_blob(8, 1);
    assert_eq!(cache.put_batch("m", "r", 8, &[("k1", &blob)]).unwrap(), 1);
    assert_eq!(cache.get_batch("m", "r", 8, &["k1"]).hits["k1"], blob);
}

#[test]
fn busy_or_locked_cache_is_not_deleted_or_recreated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let blob = unit_blob(8, 2);
    {
        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        assert_eq!(cache.put_batch("m", "r", 8, &[("keep", &blob)]).unwrap(), 1);
    }

    let locker = Connection::open(&path).unwrap();
    locker.execute_batch("PRAGMA journal_mode=DELETE").unwrap();
    locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(
        EmbedCache::open(&path, CacheConfig::default()).is_err(),
        "opening an exclusively locked cache must fail"
    );
    drop(locker);

    assert!(path.exists(), "locked cache file must not be deleted");
    let reopened = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    assert_eq!(reopened.stats().unwrap().entries, 1);
    assert_eq!(
        reopened.get_batch("m", "r", 8, &["keep"]).hits["keep"],
        blob
    );
}

#[test]
fn recoverable_open_error_classification_rejects_non_schema_errors() {
    let missing_table = anyhow::Error::new(MissingSchemaError(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some("no such table: embed_cache".to_string()),
    )));
    assert!(is_recoverable_open_error(&missing_table));

    for (code, msg) in [
        (rusqlite::ffi::SQLITE_BUSY, "database is locked"),
        (rusqlite::ffi::SQLITE_LOCKED, "database table is locked"),
        (rusqlite::ffi::SQLITE_PERM, "access permission denied"),
        (rusqlite::ffi::SQLITE_IOERR, "disk I/O error"),
        (rusqlite::ffi::SQLITE_READONLY, "readonly database"),
        (rusqlite::ffi::SQLITE_BUSY, "no such table: embed_cache"),
        (rusqlite::ffi::SQLITE_ERROR, "syntax error"),
    ] {
        let err = anyhow::Error::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            Some(msg.to_string()),
        ));
        assert!(
            !is_recoverable_open_error(&err),
            "must not recreate on code={code} msg={msg}"
        );
    }
}

#[test]
fn current_version_with_corrupt_table_root_recovers_on_open() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    let root: u32 = cache
        .conn
        .query_row(
            "SELECT rootpage FROM sqlite_master WHERE name='embed_cache'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let page: u32 = cache
        .conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    drop(cache);
    let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.seek(SeekFrom::Start(u64::from(root - 1) * u64::from(page)))
        .unwrap();
    f.write_all(&[0xff]).unwrap();
    drop(f);
    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    assert_eq!(
        cache
            .put_batch("m", "r", 8, &[("k", &unit_blob(8, 1))])
            .unwrap(),
        1
    );
}

#[test]
fn current_schema_open_skips_wal_switch_and_migration_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("current.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(SCHEMA_SQL).unwrap();
    write_meta(&conn, 0, 0, 0).unwrap();
    conn.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
        .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER forbid_cache_meta_insert BEFORE INSERT ON cache_meta
         BEGIN SELECT RAISE(ABORT, 'unexpected open write'); END;
         CREATE TRIGGER forbid_cache_meta_update BEFORE UPDATE ON cache_meta
         BEGIN SELECT RAISE(ABORT, 'unexpected open write'); END;",
    )
    .unwrap();
    let journal_mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "delete");
    drop(conn);

    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    assert_eq!(cache.stats().unwrap().entries, 0);
    let journal_mode: String = cache
        .conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "delete");
}

#[test]
fn deterministic_lru_eviction_respects_entry_and_byte_caps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lru-entries.db");
    let cache = EmbedCache::open(
        &path,
        CacheConfig {
            max_entries: 3,
            max_bytes: u64::MAX,
        },
    )
    .unwrap();

    let b1 = unit_blob(384, 1);
    let b2 = unit_blob(384, 2);
    let b3 = unit_blob(384, 3);
    let b4 = unit_blob(384, 4);

    cache
        .put_batch("m", "r", 384, &[("k1", &b1), ("k2", &b2), ("k3", &b3)])
        .unwrap();
    assert_eq!(cache.stats().unwrap().entries, 3);

    // Touch k1 so k2 becomes the least-recently-used entry.
    let hit = cache.get_batch("m", "r", 384, &["k1"]);
    assert_eq!(hit.hits.len(), 1);

    // Insert k4: cap is 3, so k2 must be evicted while k1, k3, k4 survive.
    cache.put_batch("m", "r", 384, &[("k4", &b4)]).unwrap();
    assert_eq!(cache.stats().unwrap().entries, 3);
    let after = cache.get_batch("m", "r", 384, &["k1", "k2", "k3", "k4"]);
    assert!(after.hits.contains_key("k1"), "touched k1 must survive");
    assert!(!after.hits.contains_key("k2"), "oldest k2 must be evicted");
    assert!(after.hits.contains_key("k3"), "k3 must survive");
    assert!(after.hits.contains_key("k4"), "new k4 must survive");

    // Now verify byte cap eviction.
    let one_size = entry_size_bytes("m", "k1", "r", &b1);
    let byte_cache = EmbedCache::open(
        &dir.path().join("lru-bytes.db"),
        CacheConfig {
            max_entries: 100,
            max_bytes: one_size * 2,
        },
    )
    .unwrap();
    byte_cache
        .put_batch("m", "r", 384, &[("k1", &b1), ("k2", &b2), ("k3", &b3)])
        .unwrap();
    let st = byte_cache.stats().unwrap();
    assert_eq!(st.entries, 2);
    assert!(st.bytes <= one_size * 2);
    let kept = byte_cache.get_batch("m", "r", 384, &["k1", "k2", "k3"]);
    assert!(!kept.hits.contains_key("k1"));
    assert!(kept.hits.contains_key("k2"));
    assert!(kept.hits.contains_key("k3"));
}

#[test]
fn concurrent_readers_and_writers_stay_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    // Initialize schema once.
    let _ = EmbedCache::open(
        &path,
        CacheConfig {
            max_entries: 128,
            max_bytes: 1024 * 1024,
        },
    )
    .unwrap();

    let workers: Vec<_> = (0..6)
        .map(|w| {
            let p = path.clone();
            std::thread::spawn(move || {
                let cache = EmbedCache::open(
                    &p,
                    CacheConfig {
                        max_entries: 128,
                        max_bytes: 1024 * 1024,
                    },
                )
                .unwrap();
                for i in 0..30 {
                    let key = format!("w{w}-k{i}");
                    let blob = unit_blob(64, w * 100 + i);
                    cache
                        .put_batch("m-conc", "r", 64, &[(&key, &blob)])
                        .unwrap();
                    let res = cache.get_batch("m-conc", "r", 64, &[&key]);
                    assert_eq!(res.corrupt, 0);
                    if let Some(got) = res.hits.get(&key) {
                        assert_eq!(got, &blob);
                    }
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    let stats = cache.stats().unwrap();
    assert!(
        stats.entries <= 128,
        "cap must hold under concurrency: {stats:?}"
    );
    assert!(stats.entries > 0);
}

fn last_used_of(path: &Path, key: &str) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT last_used FROM embed_cache WHERE content_key=?1",
            [key],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn hits_skip_recency_writes_below_threshold_but_touch_near_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("touch.db");
    let cache = EmbedCache::open(
        &path,
        CacheConfig {
            max_entries: 10,
            max_bytes: u64::MAX,
        },
    )
    .unwrap();
    let blobs: Vec<Vec<u8>> = (0..10).map(|i| unit_blob(64, i)).collect();
    let keys: Vec<String> = (0..10).map(|i| format!("k{i}")).collect();
    cache
        .put_batch("m", "r", 64, &[(&keys[0], &blobs[0])])
        .unwrap();
    let before = last_used_of(&path, "k0");

    // 1/10 entries is below 80%: the hit returns the vector and writes nothing.
    let hit = cache.get_batch("m", "r", 64, &["k0"]);
    assert_eq!(hit.hits["k0"], blobs[0]);
    assert_eq!(last_used_of(&path, "k0"), before, "no touch below 80%");

    // 8/10 entries reaches 80%: hits refresh recency again.
    for i in 1..8 {
        cache
            .put_batch("m", "r", 64, &[(&keys[i], &blobs[i])])
            .unwrap();
    }
    let before = last_used_of(&path, "k0");
    assert!(
        cache
            .get_batch("m", "r", 64, &["k0"])
            .hits
            .contains_key("k0")
    );
    assert!(last_used_of(&path, "k0") > before, "touch at >= 80%");

    // Corrupt rows are still purged even when occupancy is low.
    let raw = Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE embed_cache SET vector=x'00' WHERE content_key='k1'",
        [],
    )
    .unwrap();
    drop(raw);
    let res = cache.get_batch("m", "r", 64, &["k1"]);
    assert_eq!((res.hits.len(), res.corrupt), (0, 1));
    assert_eq!(cache.stats().unwrap().entries, 7);
}

#[test]
fn multi_chunk_lookup_returns_exactly_the_stored_vectors() {
    let dir = tempfile::tempdir().unwrap();
    let cache = EmbedCache::open(&dir.path().join("many.db"), CacheConfig::default()).unwrap();
    let n = LOOKUP_CHUNK * 2 + 37;
    let keys: Vec<String> = (0..n).map(|i| format!("key-{i}\"quoted")).collect();
    let blobs: Vec<Vec<u8>> = (0..n).map(|i| unit_blob(32, i)).collect();
    let entries: Vec<(&str, &[u8])> = keys
        .iter()
        .zip(&blobs)
        .map(|(k, b)| (k.as_str(), b.as_slice()))
        .collect();
    cache.put_batch("m", "r", 32, &entries).unwrap();

    // Duplicates and misses mixed in; hits must be byte-identical to what was stored.
    let mut query: Vec<&str> = keys.iter().map(String::as_str).collect();
    query.extend(["absent-1", "absent-2"]);
    query.extend(keys.iter().take(5).map(String::as_str));
    let res = cache.get_batch("m", "r", 32, &query);
    assert_eq!(res.corrupt, 0);
    assert_eq!(res.hits.len(), n);
    for (k, b) in keys.iter().zip(&blobs) {
        assert_eq!(&res.hits[k], b);
    }
}

#[test]
fn mmap_is_enabled_and_synchronous_stays_normal() {
    let dir = tempfile::tempdir().unwrap();
    let cache = EmbedCache::open(&dir.path().join("p.db"), CacheConfig::default()).unwrap();
    let mmap: i64 = cache
        .conn
        .pragma_query_value(None, "mmap_size", |r| r.get(0))
        .unwrap();
    assert!(
        mmap == crate::store::preferred_mmap_size(false) || mmap == 0,
        "mmap_size {mmap}"
    );
    let sync: i64 = cache
        .conn
        .pragma_query_value(None, "synchronous", |r| r.get(0))
        .unwrap();
    assert_eq!(sync, 1, "synchronous must stay NORMAL");
}

#[test]
fn shared_cargo_test_state_is_detected() {
    assert!(is_cargo_shared_test_state(Path::new("target/test-state")));
    assert!(is_cargo_shared_test_state(Path::new(
        "/repo/target/test-state"
    )));
    assert!(!is_cargo_shared_test_state(Path::new(
        "/tmp/isolated-state"
    )));
    assert!(!is_cargo_shared_test_state(Path::new("/tmp/test-state")));
}

#[test]
fn new_cache_sets_expected_page_size_and_preserves_existing() {
    let dir = tempfile::tempdir().unwrap();
    let fresh_path = dir.path().join("fresh_cache.db");
    let fresh = EmbedCache::open(&fresh_path, CacheConfig::default()).unwrap();
    let page_size: i64 = fresh
        .conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    let expected = crate::store::preferred_page_size(0, false).unwrap_or(4096);
    assert_eq!(page_size, expected);
    drop(fresh);

    // Pre-existing 4 KB cache with user_version == CACHE_SCHEMA_VERSION stays 4 KB.
    let existing_path = dir.path().join("existing_cache.db");
    {
        let seed = Connection::open(&existing_path).unwrap();
        seed.pragma_update(None, "page_size", 4096_i64).unwrap();
        seed.execute_batch(SCHEMA_SQL).unwrap();
        seed.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
            .unwrap();
    }
    let reopened = EmbedCache::open(&existing_path, CacheConfig::default()).unwrap();
    let existing_page_size: i64 = reopened
        .conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    assert_eq!(existing_page_size, 4096);
}

#[test]
fn try_get_batch_lru_update_uses_primary_key_lookup_and_preserves_order() {
    let dir = tempfile::tempdir().unwrap();
    let cache = EmbedCache::open(
        &dir.path().join("lru_pk.db"),
        CacheConfig {
            max_entries: 5,
            max_bytes: 1024 * 1024,
        },
    )
    .unwrap();
    let mut plan_stmt = cache
        .conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            EmbedCache::TOUCH_LAST_USED_SQL
        ))
        .unwrap();
    let plan: Vec<String> = plan_stmt
        .query_map(params![1i64, "m", "k"], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        !plan
            .iter()
            .any(|s| s.contains("CORRELATED") || s.contains("json_each")),
        "LRU touch SQL must use primary-key UPDATE loop without correlated json_each: {plan:?}"
    );

    let vec = unit_blob(12, 1);
    let entries: Vec<(&str, &[u8])> = vec![
        ("k1", &vec),
        ("k2", &vec),
        ("k3", &vec),
        ("k4", &vec),
        ("k5", &vec),
    ];
    cache.put_batch("m", "r", 12, &entries).unwrap();
    assert!(cache.needs_recency_touch());

    let hits = cache
        .try_get_batch("m", "r", 12, &["k3", "k1", "k4"])
        .unwrap();
    assert_eq!(hits.hits.len(), 3);
    let last_used = |k: &str| -> i64 {
        cache
            .conn
            .query_row(
                "SELECT last_used FROM embed_cache WHERE model_sha256='m' AND content_key=?1",
                [k],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert!(last_used("k3") < last_used("k1"));
    assert!(last_used("k1") < last_used("k4"));
}

thread_local! {
    static REPAIR: std::cell::RefCell<Option<Connection>> = const { std::cell::RefCell::new(None) };
}

/// Busy handler of the reader: the writer that holds the lock commits its repair, then the reader retries.
fn commit_repair(_: i32) -> bool {
    REPAIR.with(|slot| {
        slot.borrow_mut()
            .take()
            .is_some_and(|writer| writer.execute_batch("COMMIT").is_ok())
    })
}

/// #890: the reader sees a corrupt row, another connection repairs it before the reader's cleanup gets the write lock.
#[test]
fn an_entry_repaired_between_read_and_cleanup_survives() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let mut cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    let valid = unit_blob(8, 1);
    cache
        .put_batch("model", "recipe", 8, &[("key", &valid)])
        .unwrap();
    let writer = Connection::open(&path).unwrap();
    writer
        .execute("UPDATE embed_cache SET vector=x'00'", [])
        .unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    writer
        .execute("UPDATE embed_cache SET vector=?1", [&valid])
        .unwrap();
    REPAIR.with(|slot| *slot.borrow_mut() = Some(writer));
    cache.conn.busy_handler(Some(commit_repair)).unwrap();

    let stale = cache.get_batch("model", "recipe", 8, &["key"]);

    assert_eq!(stale.corrupt, 1, "the read saw the corrupt row");
    assert!(
        REPAIR.with(|slot| slot.borrow().is_none()),
        "cleanup met the writer's lock"
    );
    assert_eq!(cache.stats().unwrap().entries, 1);
    assert_eq!(
        cache.get_batch("model", "recipe", 8, &["key"]).hits["key"],
        valid
    );
}

/// #890: a column of the wrong type fails extraction; the row is still purged by its key.
#[test]
fn wrong_type_rows_are_purged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    let valid = unit_blob(8, 1);
    let keys = ["recipe", "dim", "vector", "checksum", "good"];
    let entries: Vec<(&str, &[u8])> = keys.iter().map(|k| (*k, valid.as_slice())).collect();
    cache.put_batch("model", "recipe", 8, &entries).unwrap();
    let raw = Connection::open(&path).unwrap();
    for sql in [
        "UPDATE embed_cache SET recipe=x'00' WHERE content_key='recipe'",
        "UPDATE embed_cache SET dim='eight' WHERE content_key='dim'",
        "UPDATE embed_cache SET vector=7 WHERE content_key='vector'",
        "UPDATE embed_cache SET checksum=7 WHERE content_key='checksum'",
    ] {
        raw.execute(sql, []).unwrap();
    }

    let found = cache.get_batch("model", "recipe", 8, &keys);

    assert_eq!((found.hits.len(), found.corrupt), (1, 4));
    assert_eq!(cache.stats().unwrap().entries, 1);
    assert_eq!(read_meta(&cache.conn).unwrap().1, 1);
}

#[test]
fn recipe_mismatch_is_a_miss_without_corruption_or_purge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CACHE_FILENAME);
    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    let vec1 = unit_blob(384, 11);
    let vec2 = unit_blob(384, 22);

    cache
        .put_batch("model-a", "recipe-1", 384, &[("keep", &vec1)])
        .unwrap();

    // Querying under a different recipe is a normal miss and leaves the row intact.
    let miss = cache.get_batch("model-a", "recipe-2", 384, &["keep"]);
    assert!(miss.hits.is_empty());
    assert_eq!(miss.corrupt, 0);
    assert_eq!(cache.stats().unwrap().entries, 1);

    // Querying again under the original recipe still hits the preserved vector.
    let hit = cache.get_batch("model-a", "recipe-1", 384, &["keep"]);
    assert_eq!(hit.corrupt, 0);
    assert_eq!(hit.hits.len(), 1);
    assert_eq!(hit.hits["keep"], vec1);

    // Genuine corrupt bytes under the matching recipe still increment corrupt and get purged.
    cache
        .put_batch("model-a", "recipe-1", 384, &[("corrupt", &vec2)])
        .unwrap();
    let raw = Connection::open(&path).unwrap();
    let mut flipped = vec2.clone();
    flipped[10] ^= 0x01;
    raw.execute(
        "UPDATE embed_cache SET vector=?1 WHERE content_key='corrupt'",
        [&flipped],
    )
    .unwrap();
    drop(raw);

    let after = cache.get_batch("model-a", "recipe-1", 384, &["keep", "corrupt"]);
    assert_eq!(after.corrupt, 1);
    assert_eq!(after.hits.len(), 1);
    assert_eq!(after.hits["keep"], vec1);
    assert_eq!(cache.stats().unwrap().entries, 1);
}
