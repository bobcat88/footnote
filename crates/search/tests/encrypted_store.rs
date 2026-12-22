#![cfg(feature = "encryption")]

use footnote_search::store;
use rusqlite::Connection;

#[test]
fn existing_encrypted_store_migrates_only_on_writable_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let key = [0x42; 32];
    assert!(store::open_encrypted_existing(&path, true, &key).is_err());
    assert!(!path.exists());
    let c = store::open_encrypted(&path, true, &key).unwrap();
    c.execute_batch("DROP TABLE memories; PRAGMA user_version=4;")
        .unwrap();
    drop(c);

    assert!(store::open_encrypted_existing(&path, false, &key).is_err());
    let c = store::open_encrypted_existing(&path, true, &key).unwrap();
    assert_eq!(
        c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        store::SCHEMA
    );
    c.execute_batch("DROP INDEX memory_scope_norm").unwrap();
    drop(c);
    let c = store::open_encrypted_existing(&path, true, &key).unwrap();
    c.prepare("SELECT scope FROM memories INDEXED BY memory_scope_norm")
        .unwrap();
}

#[test]
fn encrypted_database_reopens_only_with_the_right_key() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("memory.db");
    let key = [0x5a; 32];
    let c = store::open_encrypted(&path, true, &key).unwrap();
    assert_eq!(
        c.pragma_query_value(None, "temp_store", |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    let cipher: String = c
        .pragma_query_value(None, "cipher_version", |r| r.get(0))
        .unwrap();
    let mut version = cipher.split('.');
    assert_eq!(version.next(), Some("4"), "unreviewed SQLCipher: {cipher}");
    assert!(
        version.next().unwrap().parse::<u32>().unwrap() >= 20,
        "outdated SQLCipher: {cipher}"
    );
    c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:fixture','hash',1,'indexed','memory')", []).unwrap();
    drop(c);

    let original = std::fs::read(&path).unwrap();
    assert!(!original.starts_with(b"SQLite format 3\0"));
    assert!(
        !original
            .windows(b"memory:fixture".len())
            .any(|w| w == b"memory:fixture")
    );
    assert!(store::open_encrypted(&path, false, &[0x6b; 32]).is_err());
    assert!(store::open_encrypted(&path, true, &[0x6b; 32]).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(store::open(&path, false).is_err());
    assert!(
        Connection::open(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
            .is_err()
    );
    let c = store::open_encrypted(&path, false, &key).unwrap();
    assert_eq!(
        c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        store::SCHEMA
    );
    assert_eq!(
        c.pragma_query_value(None, "integrity_check", |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

#[test]
fn encrypted_opener_does_not_accept_existing_plaintext() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("plain.db");
    drop(store::open(&path, true).unwrap());
    assert!(store::open_encrypted(&path, true, &[7; 32]).is_err());
    assert!(store::open(&path, false).is_ok());
}

#[test]
fn encrypted_backup_and_restore_preserve_data_and_refuse_overwrites() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.db");
    let backup = temp.path().join("backup.db");
    let restored = temp.path().join("restored.db");
    let key = [0x41; 32];
    let c = store::open_encrypted(&source, true, &key).unwrap();
    c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:fixture','hash',1,'indexed','memory')", []).unwrap();
    c.pragma_update(None, "application_id", 12345).unwrap();
    c.pragma_update(None, "auto_vacuum", 1).unwrap();
    c.execute_batch("VACUUM").unwrap();
    drop(c);
    let source_before = std::fs::read(&source).unwrap();

    let missing = temp.path().join("missing.db");
    assert!(store::copy_encrypted(&missing, &backup, &key).is_err());
    assert!(!missing.exists() && !backup.exists());
    assert!(store::copy_encrypted(&source, &backup, &[0x42; 32]).is_err());
    assert!(!backup.exists());
    store::copy_encrypted(&source, &backup, &key).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), source_before);
    let backup_bytes = std::fs::read(&backup).unwrap();
    assert!(!backup_bytes.starts_with(b"SQLite format 3\0"));
    assert_ne!(
        &backup_bytes[..16],
        &source_before[..16],
        "encrypted backup must use a distinct SQLCipher salt"
    );
    assert_ne!(
        &backup_bytes[..100],
        &source_before[..100],
        "encrypted backup header ciphertext must differ from source"
    );
    assert!(store::open(&backup, false).is_err());
    assert!(store::open_encrypted(&backup, false, &[0x42; 32]).is_err());
    assert!(store::copy_encrypted(&source, &backup, &key).is_err());
    assert_eq!(std::fs::read(&backup).unwrap(), backup_bytes);

    store::copy_encrypted(&backup, &restored, &key).unwrap();
    let restored_bytes = std::fs::read(&restored).unwrap();
    assert_ne!(
        &restored_bytes[..16],
        &backup_bytes[..16],
        "restored copy must use a distinct SQLCipher salt from backup"
    );
    let c = store::open_encrypted(&restored, false, &key).unwrap();
    assert_eq!(
        c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        store::SCHEMA
    );
    assert_eq!(
        c.pragma_query_value(None, "application_id", |r| r.get::<_, i64>(0))
            .unwrap(),
        12345
    );
    assert_eq!(
        c.pragma_query_value(None, "auto_vacuum", |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 3);
}

#[test]
fn copy_encrypted_enables_cipher_memory_security_and_preserves_distinct_salt() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("memsec-src.db");
    let backup = temp.path().join("memsec-bak.db");
    let key = [0x61; 32];

    let c = store::open_encrypted(&source, true, &key).unwrap();
    c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:memsec','hash',1,'indexed','memory')", []).unwrap();
    c.pragma_update(None, "application_id", 777).unwrap();
    c.pragma_update(None, "auto_vacuum", 2).unwrap();
    c.execute_batch("VACUUM").unwrap();
    drop(c);

    let source_bytes = std::fs::read(&source).unwrap();
    assert!(store::copy_encrypted(&source, &backup, &[0x62; 32]).is_err());
    assert!(!backup.exists());

    store::copy_encrypted(&source, &backup, &key).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);

    let backup_bytes = std::fs::read(&backup).unwrap();
    assert!(!backup_bytes.starts_with(b"SQLite format 3\0"));
    assert_ne!(&backup_bytes[..16], &source_bytes[..16]);

    // Verify cipher_memory_security remains enabled and reports "1" after copy_encrypted.
    let probe = Connection::open_in_memory().unwrap();
    let mem_sec: String = probe
        .pragma_query_value(None, "cipher_memory_security", |r| r.get(0))
        .unwrap();
    assert_eq!(mem_sec, "1");

    let copied = store::open_encrypted(&backup, false, &key).unwrap();
    assert_eq!(
        copied
            .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        store::SCHEMA
    );
    assert_eq!(
        copied
            .pragma_query_value(None, "application_id", |r| r.get::<_, i64>(0))
            .unwrap(),
        777
    );
    assert_eq!(
        copied
            .pragma_query_value(None, "auto_vacuum", |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        copied
            .query_row(
                "SELECT count(*) FROM sources WHERE path='memory:memsec'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    assert!(store::open_encrypted(&backup, false, &[0x62; 32]).is_err());
}

#[test]
fn encrypted_backup_includes_committed_wal_data() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("wal.db");
    let backup = temp.path().join("backup.db");
    let key = [0x43; 32];
    let c = store::open_encrypted(&source, true, &key).unwrap();
    let mode: String = c
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    c.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:wal','hash',1,'indexed','memory')", []).unwrap();
    assert!(temp.path().join("wal.db-wal").exists());
    store::copy_encrypted(&source, &backup, &key).unwrap();
    let restored = store::open_encrypted(&backup, false, &key).unwrap();
    assert_eq!(
        restored
            .query_row(
                "SELECT count(*) FROM sources WHERE path='memory:wal'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

#[cfg(windows)]
#[test]
fn encrypted_backup_reads_readonly_source_with_special_characters_in_path() {
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("fixture # % é");
    std::fs::create_dir(&folder).unwrap();
    let source = folder.join("readonly # %.db");
    let backup = folder.join("backup # %.db");
    let key = [0x57; 32];
    let c = store::open_encrypted(&source, true, &key).unwrap();
    c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:readonly','hash',1,'indexed','memory')", []).unwrap();
    drop(c);
    let original = std::fs::read(&source).unwrap();
    let original_permissions = std::fs::metadata(&source).unwrap().permissions();
    let mut readonly = original_permissions.clone();
    readonly.set_readonly(true);
    std::fs::set_permissions(&source, readonly).unwrap();
    let write_denied = std::fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .is_err();
    let result = store::copy_encrypted(&source, &backup, &key);
    std::fs::set_permissions(&source, original_permissions).unwrap();
    assert!(write_denied);
    result.unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), original);
    let restored = store::open_encrypted(&backup, false, &key).unwrap();
    assert_eq!(
        restored
            .query_row(
                "SELECT count(*) FROM sources WHERE path='memory:readonly'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

#[test]
fn encrypted_backup_excludes_uncommitted_half_transactions() {
    use std::sync::mpsc;
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("concurrent.db");
    let key = [0x58; 32];
    let c = store::open_encrypted(&source, true, &key).unwrap();
    let mode: String = c
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    c.execute_batch("CREATE TABLE left_rows(id INTEGER PRIMARY KEY); CREATE TABLE right_rows(id INTEGER PRIMARY KEY);").unwrap();
    drop(c);
    let (started_tx, started_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let writer_path = source.clone();
    let writer = std::thread::spawn(move || {
        let mut c = store::open_encrypted(&writer_path, true, &key).unwrap();
        for id in 0..5 {
            let tx = c.transaction().unwrap();
            tx.execute("INSERT INTO left_rows VALUES (?1)", [id])
                .unwrap();
            started_tx.send(id).unwrap();
            resume_rx.recv().unwrap();
            tx.execute("INSERT INTO right_rows VALUES (?1)", [id])
                .unwrap();
            tx.commit().unwrap();
        }
    });
    for expected in 0..5 {
        assert_eq!(started_rx.recv().unwrap(), expected);
        let backup = temp.path().join(format!("snapshot-{expected}.db"));
        store::copy_encrypted(&source, &backup, &key).unwrap();
        let snapshot = store::open_encrypted(&backup, false, &key).unwrap();
        let left: i64 = snapshot
            .query_row("SELECT count(*) FROM left_rows", [], |r| r.get(0))
            .unwrap();
        let right: i64 = snapshot
            .query_row("SELECT count(*) FROM right_rows", [], |r| r.get(0))
            .unwrap();
        assert_eq!((left, right), (expected, expected));
        resume_tx.send(()).unwrap();
    }
    writer.join().unwrap();
}

// The embed cache is never keyed (private scope is excluded by callers), but it runs on the
// SQLCipher build under `--features encryption`: its mmap PRAGMA and the `json_each` batch
// lookup must work there, and a keyed connection must accept the same batch SQL.
#[test]
fn embed_cache_batch_path_works_on_the_sqlcipher_build() {
    use footnote_search::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
    use footnote_search::semantic::quantize_vector;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CACHE_FILENAME);
    // More keys than one lookup chunk (500), so the batch SQL runs several times.
    let blobs: Vec<(String, Vec<u8>)> = (0..1200)
        .map(|i| {
            let mut v: Vec<f64> = (0..8).map(|d| ((i + d) % 7) as f64 - 2.5).collect();
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            v.iter_mut().for_each(|x| *x /= norm);
            (format!("key-{i}"), quantize_vector(&v))
        })
        .collect();
    let entries: Vec<(&str, &[u8])> = blobs
        .iter()
        .map(|(k, b)| (k.as_str(), b.as_slice()))
        .collect();
    let keys: Vec<&str> = blobs.iter().map(|(k, _)| k.as_str()).collect();

    let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    assert_eq!(
        cache.put_batch("model", "recipe", 8, &entries).unwrap(),
        1200
    );
    let hit = cache.get_batch("model", "recipe", 8, &keys);
    assert_eq!((hit.hits.len(), hit.corrupt), (1200, 0));
    drop(cache);

    let reopened = EmbedCache::open(&path, CacheConfig::default()).unwrap();
    let hit = reopened.get_batch("model", "recipe", 8, &keys);
    assert_eq!((hit.hits.len(), hit.corrupt), (1200, 0));
    for (k, b) in &blobs {
        assert_eq!(&hit.hits[k], b);
    }

    // The same json_each batch SQL on a keyed (encrypted) connection.
    let enc = store::open_encrypted(&temp.path().join("keyed.db"), true, &[0x11; 32]).unwrap();
    let n: i64 = enc
        .query_row(
            "SELECT count(*) FROM json_each(?1)",
            [serde_json::to_string(&keys).unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1200);
}

#[test]
fn existing_encrypted_v5_store_migrates_to_v6_external_content_fts5() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5_enc.db");
    let key = [0x42; 32];
    {
        let c = store::open_encrypted(&path, true, &key).unwrap();
        c.execute_batch(
            "DROP TRIGGER IF EXISTS chunks_ai;
             DROP TRIGGER IF EXISTS chunks_ad;
             DROP TRIGGER IF EXISTS chunks_au;
             DROP TRIGGER IF EXISTS sources_status_au;
             DROP TABLE search_fts;
             DROP VIEW IF EXISTS search_fts_content;
             ALTER TABLE chunks DROP COLUMN title;
             CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
             DROP TRIGGER IF EXISTS records_ai;
             DROP TRIGGER IF EXISTS records_ad;
             DROP TRIGGER IF EXISTS records_au;
             DROP TABLE records_fts;
             CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
             INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
             INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H1',NULL,1,'encrypted legacy alpha');
             INSERT INTO search_fts(rowid,text,heading) VALUES(1,'encrypted legacy alpha','H1');
             INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','encrypted legacy gamma'),'sha1','validated',1);
             INSERT INTO records_fts(rowid,body) VALUES(1,'encrypted legacy gamma');
             PRAGMA user_version=5;",
        )
        .unwrap();
    }

    let c = store::open_encrypted_existing(&path, true, &key).unwrap();
    assert_eq!(
        c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        store::SCHEMA
    );
    c.execute_batch(
        "INSERT INTO search_fts(search_fts) VALUES('integrity-check');
         INSERT INTO records_fts(records_fts) VALUES('integrity-check');",
    )
    .unwrap();
    let chunk_hits: i64 = c
        .query_row(
            "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'alpha'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chunk_hits, 1);
    let rec_hits: i64 = c
        .query_row(
            "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'gamma'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rec_hits, 1);

    store::add_chunk(
        &c,
        1,
        "SubSection",
        None,
        2,
        "encrypted fresh beta",
        "UniqueEncPageTitle",
    )
    .unwrap();
    let title_hits: i64 = c
        .query_row(
            "SELECT count(*) FROM search_fts WHERE search_fts MATCH '\"UniqueEncPageTitle\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(title_hits, 1);
    c.execute("DELETE FROM chunks WHERE id=1", []).unwrap();
    c.execute("DELETE FROM records WHERE id=1", []).unwrap();
    c.execute_batch(
        "INSERT INTO search_fts(search_fts) VALUES('integrity-check');
         INSERT INTO records_fts(records_fts) VALUES('integrity-check');",
    )
    .unwrap();
}

#[test]
fn existing_encrypted_v5_store_opens_read_only_and_copies_before_migration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5_enc_ro.db");
    let backup = dir.path().join("v5_enc_ro_backup.db");
    let key = [0x43; 32];
    {
        let c = store::open_encrypted(&path, true, &key).unwrap();
        c.execute_batch(
            "DROP TRIGGER IF EXISTS chunks_ai;
             DROP TRIGGER IF EXISTS chunks_ad;
             DROP TRIGGER IF EXISTS chunks_au;
             DROP TRIGGER IF EXISTS sources_status_au;
             DROP TABLE search_fts;
             DROP VIEW IF EXISTS search_fts_content;
             ALTER TABLE chunks DROP COLUMN title;
             CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
             DROP TRIGGER IF EXISTS records_ai;
             DROP TRIGGER IF EXISTS records_ad;
             DROP TRIGGER IF EXISTS records_au;
             DROP TABLE records_fts;
             CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
             INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
             INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H1',NULL,1,'encrypted legacy alpha');
             INSERT INTO search_fts(rowid,text,heading) VALUES(1,'encrypted legacy alpha','H1');
             INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','encrypted legacy gamma'),'sha1','validated',1);
             INSERT INTO records_fts(rowid,body) VALUES(1,'encrypted legacy gamma');
             PRAGMA user_version=5;",
        )
        .unwrap();
    }
    let before = std::fs::read(&path).unwrap();

    let ro = store::open_encrypted_existing(&path, false, &key).unwrap();
    assert!(ro.is_readonly(rusqlite::MAIN_DB).unwrap());
    assert_eq!(
        ro.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        5
    );
    let chunk_hits: i64 = ro
        .query_row(
            "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'alpha'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chunk_hits, 1);
    let rec_hits: i64 = ro
        .query_row(
            "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'gamma'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rec_hits, 1);
    assert_eq!(store::stats(&ro).unwrap()["schema"], 5);
    drop(ro);
    assert_eq!(std::fs::read(&path).unwrap(), before);

    store::copy_encrypted(&path, &backup, &key).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let ro_backup = store::open_encrypted_existing(&backup, false, &key).unwrap();
    assert_eq!(
        ro_backup
            .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        5
    );
    drop(ro_backup);

    let rw = store::open_encrypted_existing(&path, true, &key).unwrap();
    assert_eq!(
        rw.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        store::SCHEMA
    );
}
