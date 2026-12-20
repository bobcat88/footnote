use assert_cmd::Command;
use serde_json::Value;
use std::{fs, path::Path};
fn cmd(db: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    c.arg("--db").arg(db).args(args);
    c
}
fn run(db: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&cmd(db, args).assert().success().get_output().stdout).unwrap()
}
fn tmp() -> tempfile::TempDir {
    crate::common::tmp()
}
#[test]
fn incremental_index_handles_stale_move_delete_dedup_and_read_only_search() {
    let t = tmp();
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    let r = root.to_str().unwrap();
    let db = t.path().join("k.db");
    let p = root.join("a.md");
    fs::write(&p, "# Identity\nuniqueword baseline\n").unwrap();
    fs::copy(&p, root.join("b.md")).unwrap();
    assert_eq!(
        run(&db, &["index", "--root", r, "--allow", r])["indexed"],
        2
    );
    let v = run(&db, &["search", "uniqueword"]);
    assert_eq!(v["results"].as_array().unwrap().len(), 1);
    assert_eq!(
        run(&db, &["index", "--root", r, "--allow", r])["unchanged"],
        2
    );
    fs::write(&p, "# Identity\nuniqueword revised\n").unwrap();
    let id = v["results"][0]["id"].as_i64().unwrap().to_string();
    assert_eq!(run(&db, &["get", &id])["freshness"], "stale");
    fs::rename(root.join("b.md"), root.join("moved.md")).unwrap();
    let v = run(&db, &["index", "--root", r, "--allow", r]);
    assert_eq!(v["indexed"], 2);
    assert_eq!(v["deleted"], 1);
    let before = fs::read(&db).unwrap();
    run(&db, &["search", "revised"]);
    run(&db, &["stats"]);
    assert_eq!(before, fs::read(&db).unwrap());
    fs::remove_file(&p).unwrap();
    run(&db, &["index", "--root", r, "--allow", r]);
    assert!(
        run(&db, &["search", "revised"])["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}
#[test]
fn long_unicode_lines_are_chunked_without_silently_losing_tail() {
    let t = tmp();
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    let r = root.to_str().unwrap();
    let db = t.path().join("k.db");
    fs::write(
        root.join("long.txt"),
        format!("{} tailmarker", "é".repeat(6000)),
    )
    .unwrap();
    run(&db, &["index", "--root", r, "--allow", r]);
    let v = run(&db, &["search", "tailmarker"]);
    let id = v["results"][0]["id"].as_i64().unwrap().to_string();
    assert!(
        run(&db, &["get", &id])["text"]
            .as_str()
            .unwrap()
            .contains("tailmarker")
    );
}
#[test]
fn safety_bounds_allowlist_exclusions_literal_fts_and_future_schema() {
    let t = tmp();
    let root = t.path().join("notes");
    let other = t.path().join("other");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&other).unwrap();
    let db = t.path().join("k.db");
    let r = root.to_str().unwrap();
    fs::write(
        root.join("ok.md"),
        "# Technical\nSELECT and OR are literal data",
    )
    .unwrap();
    fs::write(root.join("credentials.md"), "neverindexme").unwrap();
    fs::create_dir(root.join("private")).unwrap();
    fs::write(root.join("private/hide.md"), "neverindexme").unwrap();
    cmd(
        &db,
        &["index", "--root", r, "--allow", other.to_str().unwrap()],
    )
    .assert()
    .failure();
    assert_eq!(
        run(&db, &["index", "--root", r, "--allow", r])["indexed"],
        1
    );
    assert!(
        run(&db, &["search", "neverindexme"])["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    run(&db, &["search", "\" OR * NOT SELECT"]);
    cmd(&db, &["search", "x", "--limit", "21"])
        .assert()
        .failure();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.pragma_update(None, "user_version", 999).unwrap();
    drop(c);
    let before = fs::read(&db).unwrap();
    cmd(&db, &["stats"]).assert().failure();
    assert_eq!(before, fs::read(&db).unwrap());
}

fn create_v5_db(path: &Path, seed_sql: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
         CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
         CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
         CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
         CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
         CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
         CREATE INDEX source_hash ON sources(sha256,status);
         CREATE INDEX source_status ON sources(status);
         CREATE INDEX chunk_source ON chunks(source_id);",
    )
    .unwrap();
    conn.execute_batch(footnote_search::semantic::MIGRATION)
        .unwrap();
    conn.execute_batch(footnote_search::store::MEMORY_MIGRATION)
        .unwrap();
    conn.execute_batch(seed_sql).unwrap();
    conn.pragma_update(None, "user_version", 5).unwrap();
}

fn path_without_indexers() -> &'static std::ffi::OsString {
    crate::common::path_without_indexers()
}

fn run_in_state(state: &Path, args: &[&str], stdin: Option<&str>) -> Value {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    c.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", path_without_indexers())
        .args(args);
    if let Some(input) = stdin {
        c.write_stdin(input);
    }
    let out = c.assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn assert_no_sqlite_sidecars(db: &Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = Path::new(&format!("{}{suffix}", db.display())).to_path_buf();
        assert!(
            !sidecar.exists(),
            "unexpected sidecar: {}",
            sidecar.display()
        );
    }
}

#[test]
fn v5_databases_work_with_read_only_cli_commands_without_migrating() {
    let t = tmp();
    let corpus_db = t.path().join("corpus_v5.db");
    create_v5_db(
        &corpus_db,
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
         INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H1',NULL,1,'legacy corpus alpha');
         INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy corpus alpha','H1');
         INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
         INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');",
    );

    let state_dir = t.path().join("state");
    fs::create_dir(&state_dir).unwrap();
    let memory_db = state_dir.join("memory.db");
    create_v5_db(
        &memory_db,
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','memory:1','h2',1,'indexed','memory');
         INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'',NULL,1,'legacy memory bravo');
         INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy memory bravo','');
         INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(1,'fact','global','2026-12-17');",
    );

    let corpus_before = fs::read(&corpus_db).unwrap();
    let memory_before = fs::read(&memory_db).unwrap();
    let corpus_arg = corpus_db.to_str().unwrap();
    let memory_arg = memory_db.to_str().unwrap();

    let st = run_in_state(&state_dir, &["status"], None);
    #[cfg(feature = "memory")]
    {
        assert_eq!(st["products"]["memory"]["memories"], 1, "{st}");
        let st_mem = run_in_state(&state_dir, &["status", "--memory"], None);
        assert_eq!(st_mem["products"]["memory"]["memories"], 1, "{st_mem}");
    }
    #[cfg(not(feature = "memory"))]
    let _ = st;

    let corpus_stats = run_in_state(&state_dir, &["--db", corpus_arg, "stats"], None);
    assert_eq!(corpus_stats["schema"], 5, "{corpus_stats}");
    assert_eq!(corpus_stats["sources"], 1, "{corpus_stats}");
    assert_eq!(corpus_stats["chunks"], 1, "{corpus_stats}");

    let search_out = run_in_state(&state_dir, &["--db", corpus_arg, "search", "alpha"], None);
    let hits = search_out["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{search_out}");
    assert!(
        hits[0].to_string().contains("legacy corpus alpha"),
        "{search_out}"
    );

    #[cfg(feature = "memory")]
    {
        let recall_out = run_in_state(
            &state_dir,
            &["--db", memory_arg, "memory-recall", "bravo"],
            None,
        );
        let memories = recall_out["memories"].as_array().unwrap();
        assert_eq!(memories.len(), 1, "{recall_out}");
        assert!(
            memories[0].to_string().contains("legacy memory bravo"),
            "{recall_out}"
        );
    }

    assert_no_sqlite_sidecars(&corpus_db);
    assert_no_sqlite_sidecars(&memory_db);
    assert_eq!(corpus_before, fs::read(&corpus_db).unwrap());
    assert_eq!(memory_before, fs::read(&memory_db).unwrap());

    #[cfg(feature = "memory")]
    {
        run_in_state(
            &state_dir,
            &["--db", memory_arg, "remember"],
            Some(
                r#"[{"text":"new memory delta","kind":"fact","scope":"global","observed_at":"2026-12-17"}]"#,
            ),
        );
        let migrated_stats = run_in_state(&state_dir, &["--db", memory_arg, "stats"], None);
        assert_eq!(
            migrated_stats["schema"],
            footnote_search::store::SCHEMA,
            "{migrated_stats}"
        );
    }
    #[cfg(not(feature = "memory"))]
    let _ = memory_arg;
}

#[test]
fn v5_to_v6_memory_and_corpus_cli_upgrade_query_supersede_delete_matrix() {
    let t = tmp();
    let state_dir = t.path().join("state");
    fs::create_dir(&state_dir).unwrap();

    // 1. Corpus v5 DB upgrades to v6 when opened rw (index) and retains searchable pre-existing rows.
    let corpus_db = t.path().join("corpus_upgrade.db");
    create_v5_db(
        &corpus_db,
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','old.md','h1',1,'indexed','md');
         INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'Old',NULL,1,'legacy corpus alpha');
         INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy corpus alpha','Old');
         INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
         INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');",
    );
    let root = t.path().join("docs");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("fresh.md"), "# Fresh\nfresh corpus omega\n").unwrap();
    let root_s = root.to_str().unwrap();
    let corpus_s = corpus_db.to_str().unwrap();
    run_in_state(
        &state_dir,
        &[
            "--db", corpus_s, "index", "--root", root_s, "--allow", root_s,
        ],
        None,
    );
    let st = run_in_state(&state_dir, &["--db", corpus_s, "stats"], None);
    assert_eq!(st["schema"], footnote_search::store::SCHEMA, "{st}");
    let old_search = run_in_state(&state_dir, &["--db", corpus_s, "search", "alpha"], None);
    assert!(
        old_search["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.to_string().contains("legacy corpus alpha")),
        "{old_search}"
    );
    let new_search = run_in_state(&state_dir, &["--db", corpus_s, "search", "omega"], None);
    assert!(
        new_search["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.to_string().contains("fresh corpus omega")),
        "{new_search}"
    );

    // 2. Memory v5 DB upgrades to v6, searches legacy + new rows, and exercises supersede + forget triggers.
    #[cfg(feature = "memory")]
    {
        let memory_db = state_dir.join("memory.db");
        create_v5_db(
            &memory_db,
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','memory:1','h2',1,'indexed','memory');
             INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'',NULL,1,'legacy memory bravo');
             INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy memory bravo','');
             INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(1,'fact','global','2026-12-17');",
        );
        let mem_s = memory_db.to_str().unwrap();
        let added = run_in_state(
            &state_dir,
            &["--db", mem_s, "remember"],
            Some(
                r#"[{"text":"new memory delta","kind":"fact","scope":"global","observed_at":"2026-12-17"}]"#,
            ),
        );
        let new_id = added["stored"][0]["id"].as_i64().unwrap().to_string();
        let mem_stats = run_in_state(&state_dir, &["--db", mem_s, "stats"], None);
        assert_eq!(
            mem_stats["schema"],
            footnote_search::store::SCHEMA,
            "{mem_stats}"
        );

        let recall_old = run_in_state(&state_dir, &["--db", mem_s, "memory-recall", "bravo"], None);
        assert_eq!(
            recall_old["memories"].as_array().unwrap().len(),
            1,
            "{recall_old}"
        );
        let recall_new = run_in_state(&state_dir, &["--db", mem_s, "memory-recall", "delta"], None);
        assert_eq!(
            recall_new["memories"].as_array().unwrap().len(),
            1,
            "{recall_new}"
        );

        // Supersede by forgetting the new row and verify it no longer recalls.
        run_in_state(&state_dir, &["--db", mem_s, "forget", &new_id], None);
        let recall_gone =
            run_in_state(&state_dir, &["--db", mem_s, "memory-recall", "delta"], None);
        assert_eq!(
            recall_gone["memories"].as_array().unwrap().len(),
            0,
            "{recall_gone}"
        );
        let conn = rusqlite::Connection::open(&memory_db).unwrap();
        conn.execute_batch("INSERT INTO search_fts(search_fts) VALUES('integrity-check');")
            .unwrap();
    }
}
