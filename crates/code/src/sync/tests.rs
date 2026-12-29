use super::*;
use rusqlite::OpenFlags;

#[test]
fn graph_reader_waits_for_a_short_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph.db");
    let (ready, locked) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let c = Connection::open(&db).unwrap();
            // Exclusive locking mode keeps the rollback-journal writer's commit lock until close.
            c.execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE;
                 BEGIN IMMEDIATE;
                 CREATE TABLE stamps (mtime INTEGER NOT NULL);
                 INSERT INTO stamps VALUES (42);
                 COMMIT;
                 BEGIN IMMEDIATE;",
            )
            .unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(40));
        });
        locked.recv().unwrap();
        let reader = crate::open_reader(&db).unwrap();
        let timeout: u32 = reader
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(Duration::from_millis(timeout.into()), INLINE_BUSY);
        let stamp: i64 = reader
            .query_row("SELECT mtime FROM stamps", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stamp, 42);
    });
}

#[test]
fn replace_db_restores_sidecars_when_rename_fails() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph.db");
    let missing_build = dir.path().join("missing.building");
    std::fs::write(&db, b"old graph").unwrap();
    let sidecars = ["graph.db-journal", "graph.db-wal", "graph.db-shm"];
    for name in sidecars {
        std::fs::write(dir.path().join(name), name.as_bytes()).unwrap();
    }

    assert!(crate::replace_db(&missing_build, &db).is_err());
    assert_eq!(std::fs::read(&db).unwrap(), b"old graph");
    for name in sidecars {
        assert_eq!(
            std::fs::read(dir.path().join(name)).unwrap(),
            name.as_bytes()
        );
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
}

#[test]
fn iso_utc_formats_known_instants() {
    assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
    assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(iso_utc(1_795_860_245), "2026-11-28T10:04:05Z");
}

/// #286: files the parser never reads do not count as "without facts", so they cannot push every edit to the background.
#[test]
fn files_the_parser_never_reads_are_not_waited_for() {
    let t = tempfile::tempdir().unwrap();
    let big = vec![b'#'; usize::try_from(ts::MAX_FILE).unwrap() + 1];
    let mut docs = Vec::new();
    let mut add = |name: String, bytes: &[u8]| {
        std::fs::write(t.path().join(&name), bytes).unwrap();
        docs.push((name, DocKind::Compiler, "sha".to_string(), String::new()));
    };
    for i in 0..3 {
        add(format!("big{i}.py"), &big);
        add(format!("other{i}.kt"), b"fun a() {}");
    }
    add(
        "small.py".into(),
        b"x = 1
",
    );
    assert_eq!(
        unparsed(
            t.path(),
            &docs,
            &HashMap::new(),
            ts::MAX_FILES,
            ts::MAX_TOTAL_BYTES,
            |_, _| false
        ),
        1
    );
    assert_eq!(
        unparsed(
            t.path(),
            &docs,
            &HashMap::new(),
            ts::MAX_FILES,
            ts::MAX_TOTAL_BYTES,
            |p, _| p == "small.py"
        ),
        0
    );
}

/// #315: the parser reads only the first `MAX_FILES` files in path order; the ones past the cap never get facts.
#[test]
fn files_past_the_parser_cap_are_not_waited_for() {
    let t = tempfile::tempdir().unwrap();
    let mut docs = Vec::new();
    for name in ["d.py", "a.py", "c.py", "b.py", "e.py"] {
        std::fs::write(
            t.path().join(name),
            "x = 1
",
        )
        .unwrap();
        docs.push((
            name.to_string(),
            DocKind::Compiler,
            "sha".to_string(),
            String::new(),
        ));
    }
    std::fs::write(t.path().join("a.kt"), "fun a() {}").unwrap();
    docs.push((
        "a.kt".into(),
        DocKind::Compiler,
        "sha".into(),
        String::new(),
    ));
    // Cap 3 keeps a.py, b.py, c.py.
    assert_eq!(
        unparsed(
            t.path(),
            &docs,
            &HashMap::new(),
            3,
            ts::MAX_TOTAL_BYTES,
            |_, _| false
        ),
        3
    );
    assert_eq!(
        unparsed(
            t.path(),
            &docs,
            &HashMap::new(),
            3,
            ts::MAX_TOTAL_BYTES,
            |p, _| p == "a.py"
        ),
        2
    );
    // d.py and e.py are past the cap: their missing facts do not count.
    assert_eq!(
        unparsed(
            t.path(),
            &docs,
            &HashMap::new(),
            3,
            ts::MAX_TOTAL_BYTES,
            |p, _| p < "d"
        ),
        0
    );
    assert_eq!(
        unparsed(
            t.path(),
            &docs,
            &HashMap::new(),
            5,
            ts::MAX_TOTAL_BYTES,
            |p, _| p < "d"
        ),
        2
    );
}

/// #585: files past the parser's byte budget cut never get facts, so they do not count as waiting.
#[test]
fn files_past_the_byte_budget_are_not_waited_for() {
    let t = tempfile::tempdir().unwrap();
    let mut docs = Vec::new();
    for name in ["d.py", "a.py", "c.py", "b.py"] {
        std::fs::write(t.path().join(name), "x = 1\n").unwrap();
        docs.push((
            name.to_string(),
            DocKind::Compiler,
            "sha".to_string(),
            String::new(),
        ));
    }
    let each = 6; // "x = 1\n"
    // Room for two files: a.py and b.py are read, c.py and d.py are past the cut.
    assert_eq!(
        unparsed(t.path(), &docs, &HashMap::new(), 10, each * 2, |_, _| false),
        2
    );
    assert_eq!(
        unparsed(t.path(), &docs, &HashMap::new(), 10, each * 2, |p, _| p
            < "c"),
        0
    );
    // Room for every file: all four wait.
    assert_eq!(
        unparsed(t.path(), &docs, &HashMap::new(), 10, each * 4, |_, _| false),
        4
    );
}

/// #585 review: a size a check has just confirmed is used without a stat, so a large repository keeps its fast path,
/// and a file the check found grown is read from disk.
#[test]
fn verified_sizes_stand_in_for_a_stat() {
    let t = tempfile::tempdir().unwrap();
    let mut docs = Vec::new();
    for name in ["a.py", "b.py"] {
        std::fs::write(t.path().join(name), "x = 1\n").unwrap();
        docs.push((
            name.to_string(),
            DocKind::Compiler,
            "sha".to_string(),
            String::new(),
        ));
    }
    // The stamped size of a.py fills the budget: b.py is past the cut without reading a.py's size from disk.
    let verified = HashMap::from([("a.py".to_string(), 100)]);
    assert_eq!(
        unparsed(t.path(), &docs, &verified, 10, 100, |_, _| false),
        1
    );
    // Not verified (the check found it moved): its size on disk leaves room for both.
    assert_eq!(
        unparsed(t.path(), &docs, &HashMap::new(), 10, 100, |_, _| false),
        2
    );
}

/// #585: the `graph` block of an answer (the MCP status) says when the parser stopped at a cap, with the build's wording.
#[test]
fn the_graph_block_shows_a_truncated_build() {
    let mut f = Freshness {
        tracked: true,
        origin: "resolved".into(),
        ..Freshness::default()
    };
    assert!(f.to_json().get("truncated").is_none());
    f.truncated = Some("source byte budget".into());
    assert_eq!(
        f.to_json()["truncated"],
        "the parser stopped at its source byte budget: later files in path order have no documents"
    );
}

#[test]
fn folders_include_every_parent() {
    assert_eq!(
        folders(["a/b/c.rs", "a/d.rs", "e.py"].into_iter()),
        vec!["", "a", "a/b"]
    );
}

#[test]
fn inputs_are_manifests_configs_and_ignore_files() {
    assert!(is_input("crates/x/Cargo.toml"));
    assert!(is_input("tsconfig.base.json"));
    assert!(is_input(".footnoteignore"));
    assert!(is_input("src/.gitignore"));
    assert!(!is_input("package.json"));
}

/// Review of #419, finding 2: a new release re-reads parser facts but keeps the precise pass's documents; a new shape of
/// those documents drops them.
#[test]
fn a_new_facts_version_keeps_compiler_documents() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("g.db");
    let doc = scip::Document {
        path: "src/a.rs".into(),
        ..scip::Document::default()
    };
    {
        let mut st = Store::open(&db, false).unwrap();
        st.put_compiler(&[("src/a.rs".into(), "abc".into(), &doc)])
            .unwrap();
        st.c.execute("UPDATE meta SET value = 'older' WHERE key = 'version'", [])
            .unwrap();
    }
    let st = Store::open(&db, false).unwrap();
    assert!(
        st.compiler("src/a.rs", "abc").is_some(),
        "kept across a facts version"
    );
    st.c.execute(
        "UPDATE meta SET value = 'older' WHERE key = 'compiler_version'",
        [],
    )
    .unwrap();
    drop(st);
    let st = Store::open(&db, false).unwrap();
    assert!(
        st.compiler("src/a.rs", "abc").is_none(),
        "dropped on a new shape"
    );
}

#[test]
fn lang_cache_key_separates_ts_tsx_and_skips_cobol() {
    assert_eq!(ts::lang_cache_key("src/a.ts"), Some("ts"));
    assert_eq!(ts::lang_cache_key("src/a.tsx"), Some("tsx"));
    assert_eq!(ts::lang_cache_key("src/a.rs"), Some("rs"));
    assert_eq!(ts::lang_cache_key("src/a.cbl"), None);
    assert_eq!(ts::lang_cache_key("src/a.cob"), None);
    assert_eq!(ts::lang_cache_key("README.md"), None);
    assert!(global_facts_path(Path::new("rel.db")).is_none());
}

#[test]
fn shared_facts_cache_reuses_across_dbs_and_promotes_to_l1() {
    let dir = tempfile::tempdir().unwrap();
    let root1 = dir.path().join("wt1");
    let root2 = dir.path().join("wt2");
    let macro_src =
        "macro_rules! call_it {\n    ($f:ident, |$x:ident| $b:expr) => { $f(|$x| $b) };\n}\n";
    let lib_src = "pub fn alpha() -> i32 { 1 }\n";
    for root in [&root1, &root2] {
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(root.join("src/macros.rs"), macro_src).unwrap();
        std::fs::write(root.join("src/lib.rs"), lib_src).unwrap();
    }
    let files = vec!["src/macros.rs".to_string(), "src/lib.rs".to_string()];
    let db1 = dir.path().join("wt1.db");
    let db2 = dir.path().join("wt2.db");
    let global = global_facts_path(&db1).unwrap();

    let lib_sha = {
        let mut s1 = Store::open(&db1, true).unwrap();
        let p1 = ts::index_with(&root1, "demo", files.clone(), &mut s1).unwrap();
        assert_eq!(s1.global_hits(), 0);
        let lib_sha = p1
            .seen
            .iter()
            .find(|s| s.path == "src/lib.rs")
            .unwrap()
            .sha
            .clone();
        s1.commit(&p1.seen).unwrap();
        lib_sha
    };
    assert!(global.is_file(), "shared.facts-cache should be populated");

    // Fresh build of a second graph (`db2`, as in a new worktree) hits L2 (macros + 2 files) and promotes into `wt2.facts`.
    {
        let mut s2 = Store::open(&db2, true).unwrap();
        let p2 = ts::index_with(&root2, "demo", files.clone(), &mut s2).unwrap();
        assert_eq!(s2.global_hits(), 3);
        s2.commit(&p2.seen).unwrap();
    }

    // Remove L2 completely: `db2` now serves both macros and FileFacts purely from L1 (`wt2.facts`).
    remove_sqlite_files(&global);
    let mut s2_inc = Store::open(&db2, false).unwrap();
    assert!(s2_inc.has_facts("src/lib.rs", &lib_sha));
    assert_eq!(
        s2_inc
            .any_facts("src/lib.rs", &lib_sha)
            .unwrap()
            .def_names()
            .collect::<Vec<_>>(),
        vec!["alpha".to_string()]
    );
    let _ = ts::index_with(&root2, "demo", files, &mut s2_inc).unwrap();
    assert_eq!(s2_inc.global_hits(), 0);
}

#[test]
fn shared_facts_cache_resets_on_older_version_or_corruption_and_prunes_oldest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();
    let files = vec!["src/a.py".to_string()];
    let db1 = dir.path().join("g1.db");
    let db2 = dir.path().join("g2.db");
    let global = global_facts_path(&db1).unwrap();
    {
        let mut s1 = Store::open(&db1, true).unwrap();
        let p1 = ts::index_with(&root, "demo", files.clone(), &mut s1).unwrap();
        s1.commit(&p1.seen).unwrap();
    }

    // Older meta version drops stale L2 rows instead of reusing them.
    {
        let c = Connection::open(&global).unwrap();
        c.execute("UPDATE meta SET value = 'older' WHERE key = 'version'", [])
            .unwrap();
    }
    {
        let mut s2 = Store::open(&db2, true).unwrap();
        let p2 = ts::index_with(&root, "demo", files.clone(), &mut s2).unwrap();
        assert_eq!(s2.global_hits(), 0);
        s2.commit(&p2.seen).unwrap();
    }

    // Corrupt bytes in shared.facts-cache recover cleanly on open.
    drop(std::fs::write(&global, b"not a sqlite db"));
    let mut s3 = Store::open(&db2, true).unwrap();
    let p3 = ts::index_with(&root, "demo", files, &mut s3).unwrap();
    assert_eq!(s3.global_hits(), 0);
    s3.commit(&p3.seen).unwrap();
    assert!(s3.global.is_some());

    // Pruning drops the oldest `last_used` rows down to `max_rows`.
    let c = &mut s3.global.as_mut().unwrap().c;
    {
        let tx = c.transaction().unwrap();
        tx.execute("DELETE FROM facts", []).unwrap();
        for i in 0..5 {
            tx.execute(
                    "INSERT INTO facts(lang, sha, fp, body, last_used) VALUES('py', ?1, 'fp0', X'7B7D', ?2)",
                    params![format!("s{i}"), i + 1],
                )
                .unwrap();
        }
        GlobalCache::prune_table(&tx, "facts", 3, 4).unwrap();
        tx.commit().unwrap();
    }
    let shas: Vec<String> = {
        let mut q = c
            .prepare("SELECT sha FROM facts ORDER BY last_used ASC")
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(shas, vec!["s2", "s3", "s4"]);
}

#[test]
fn cpp_grammar_change_invalidates_unchanged_sources() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.cpp"), "void hello() {}").unwrap();
    let db = dir.path().join("g.db");
    crate::index_parser(&root, &db).unwrap();
    let c = Connection::open(&db).unwrap();
    let enabled = ts::cpp_plugin::language().is_some();
    c.execute(
        "INSERT OR REPLACE INTO meta VALUES('lang_cpp', ?1)",
        [(!enabled).to_string()],
    )
    .unwrap();
    drop(c);
    assert!(read_old(&db).unwrap().is_none());
    let (summary, _) = crate::index_fast(&root, &db).unwrap();
    assert_eq!(summary["files"], usize::from(enabled));
    let c = Connection::open(&db).unwrap();
    assert_eq!(meta(&c, "lang_cpp"), Some(enabled.to_string()));
}

/// #420 item 3: a sync opens the old graph once, however many files ask for their old symbols.
#[test]
fn the_old_graph_is_opened_once_per_sync() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
    for f in ["a.py", "b.py", "c.py"] {
        std::fs::write(
            root.join(f),
            format!("def f_{}():\n    return 1\n", &f[..1]),
        )
        .unwrap();
    }
    let db = dir.path().join("g.db");
    crate::index_parser(&root, &db).unwrap();
    let before = GRAPH_OPENS.with(std::cell::Cell::get);
    let old = read_old(&db).unwrap().unwrap();
    for f in ["a.py", "b.py", "c.py", "a.py"] {
        assert!(!old.symbols_in(f).is_empty(), "{f}");
    }
    assert_eq!(GRAPH_OPENS.with(std::cell::Cell::get) - before, 1);
    old.close();
    assert!(
        old.symbols_in("a.py").is_empty(),
        "closed before the graph is replaced"
    );
}

fn small_py_graph() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
    std::fs::write(root.join("a.py"), "def alpha():\n    return 1\n").unwrap();
    std::fs::write(
        root.join("b.py"),
        "from a import alpha\n\ndef beta():\n    return alpha()\n",
    )
    .unwrap();
    let db = dir.path().join("g.db");
    crate::index_parser(&root, &db).unwrap();
    (dir, root, db)
}

fn phases_since(mark: usize) -> Vec<(&'static str, Duration)> {
    PHASES.with(|p| p.borrow()[mark..].to_vec())
}

fn phase_mark() -> usize {
    PHASES.with(|p| p.borrow().len())
}

/// #510: a dirty query checks the disk once across `reconcile` and `try_sync`.
#[test]
fn a_dirty_query_checks_the_disk_once() {
    let (_dir, root, db) = small_py_graph();
    std::fs::write(root.join("a.py"), "def alpha():\n    return 2\n").unwrap();
    forget_check(&db);
    let mark = phase_mark();
    let r = reconcile(&root, &db, 32, Duration::from_secs(2)).unwrap();
    assert!(matches!(r, Reconciled::Synced(_)), "{r:?}");
    let ps = phases_since(mark);
    let checks = ps.iter().filter(|(n, _)| *n == "check").count();
    let facts = ps.iter().filter(|(n, _)| *n == "facts").count();
    assert_eq!(checks, 1, "expected 1 check, got phases: {ps:?}");
    assert_eq!(facts, 1, "expected 1 facts phase, got phases: {ps:?}");
}

/// #510: if another writer replaces the graph before `GraphLock` is acquired, the pre-lock check is discarded.
#[test]
fn a_graph_replaced_after_the_check_is_checked_again() {
    let (_dir, root, db) = small_py_graph();
    std::fs::write(root.join("a.py"), "def alpha():\n    return 2\n").unwrap();
    forget_check(&db);
    let pre = checked(&db).unwrap();
    assert_eq!(pre.freshness.changed(), 1);
    sync(&root, &db).unwrap();
    let mark = phase_mark();
    let v = try_sync_with_freshness(&root, &db, Some(pre))
        .unwrap()
        .unwrap();
    assert_eq!(v["sync"], "nothing changed", "{v}");
    let names: Vec<&str> = phases_since(mark).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, vec!["check"]);
}

#[derive(Debug, PartialEq, Eq)]
struct GraphSnapshot {
    files: Vec<(String, String)>,
    symbols: Vec<(String, String, i64)>,
    docs: Vec<(String, String, String, String)>,
}

fn graph_snapshot(db: &Path) -> GraphSnapshot {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let files = {
        let mut q = c
            .prepare("SELECT path, sha256 FROM files ORDER BY path")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let symbols = {
        let mut q = c
                .prepare(
                    "SELECT f.path, s.scip, s.line FROM symbols s JOIN files f ON f.id = s.file_id ORDER BY f.path, s.scip, s.line",
                )
                .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let docs = {
        let mut q = c
            .prepare("SELECT path, kind, sha256, digest FROM docs ORDER BY path")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    GraphSnapshot {
        files,
        symbols,
        docs,
    }
}

#[test]
fn incremental_sync_matches_clean_rebuild_across_edits_renames_and_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
    std::fs::write(root.join("a.py"), "def alpha():\n    return 1\n").unwrap();
    std::fs::write(
        root.join("b.py"),
        "from a import alpha\n\ndef beta():\n    return alpha()\n",
    )
    .unwrap();
    std::fs::write(root.join("c.py"), "def gamma():\n    return 3\n").unwrap();
    let db_inc = dir.path().join("inc.db");
    crate::index_parser(&root, &db_inc).unwrap();

    // Edit a.py, rename b.py -> b_moved.py, delete c.py, add d.py.
    std::fs::write(root.join("a.py"), "def alpha():\n    return 42\n").unwrap();
    std::fs::rename(root.join("b.py"), root.join("b_moved.py")).unwrap();
    std::fs::remove_file(root.join("c.py")).unwrap();
    std::fs::write(
        root.join("d.py"),
        "from b_moved import beta\n\ndef delta():\n    return beta()\n",
    )
    .unwrap();

    let v = sync(&root, &db_inc).unwrap();
    assert_eq!(v["sync"], "incremental", "{v}");

    let db_clean = dir.path().join("clean.db");
    crate::index_parser(&root, &db_clean).unwrap();
    assert_eq!(graph_snapshot(&db_inc), graph_snapshot(&db_clean));
}

#[test]
fn rust_sync_preserves_symbol_ids_after_insertion_and_never_reuses_deleted_ids() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::create_dir(&root).unwrap();
    let source = root.join("lib.rs");
    let db = dir.path().join("graph.db");
    let rows = |db: &Path| {
        let c = crate::open_reader(db).unwrap();
        let mut q = c
            .prepare("SELECT name, id FROM symbols WHERE kind = 'function'")
            .unwrap();
        q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<HashMap<_, _>>>()
            .unwrap()
    };
    let before = "fn callee() {}\nfn caller() { callee(); }\n";
    std::fs::write(&source, before).unwrap();
    crate::index_parser(&root, &db).unwrap();
    let initial = rows(&db);
    // Older graph files have the same tables and no high-water mark.
    Connection::open(&db)
        .unwrap()
        .execute(
            "DELETE FROM meta WHERE key = ?1",
            [crate::symbol_ids::HIGH_WATER_KEY],
        )
        .unwrap();

    std::fs::write(&source, format!("fn inserted() {{}}\n{before}")).unwrap();
    assert_eq!(sync(&root, &db).unwrap()["sync"], "incremental");
    let inserted = rows(&db);
    for (name, id) in &initial {
        assert_eq!(inserted[name], *id, "{name}");
    }
    assert!(inserted["inserted"] > *initial.values().max().unwrap());

    let clean = dir.path().join("clean.db");
    crate::index_parser(&root, &clean).unwrap();
    assert_eq!(graph_snapshot(&db), graph_snapshot(&clean));
    let edges = |db: &Path| {
        let c = crate::open_reader(db).unwrap();
        let mut q = c
            .prepare(
                "SELECT caller.name, target.name, r.line, r.origin FROM refs r
             JOIN symbols caller ON caller.id = r.caller_id
             JOIN symbols target ON target.id = r.symbol_id ORDER BY 1, 2, 3, 4",
            )
            .unwrap();
        q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };
    assert_eq!(edges(&db), edges(&clean));
    assert!(
        edges(&db)
            .iter()
            .any(|(caller, target, ..)| caller == "caller" && target == "callee")
    );

    std::fs::write(&source, before).unwrap();
    sync(&root, &db).unwrap();
    assert_eq!(rows(&db), initial);
    std::fs::write(&source, format!("fn replacement() {{}}\n{before}")).unwrap();
    crate::index_parser(&root, &db).unwrap();
    let replaced = rows(&db);
    assert!(replaced["replacement"] > inserted["inserted"]);
    for (name, id) in initial {
        assert_eq!(replaced[&name], id, "{name}");
    }
}

#[test]
fn rust_sync_handles_duplicate_parser_names_safely() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::create_dir(&root).unwrap();
    let edited = root.join("edited.rs");
    let untouched = root.join("untouched.rs");
    let db = dir.path().join("graph.db");
    let fn_rows = |db: &Path| {
        let c = crate::open_reader(db).unwrap();
        let mut q = c
            .prepare(
                "SELECT f.path, s.name, s.line, s.id FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 WHERE s.kind = 'function'
                 ORDER BY 1, 3, 2",
            )
            .unwrap();
        q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };

    let edited_src = "mod a { fn dup() {} }\nmod b { fn dup() {} }\nfn unique_keep() {}\n";
    let untouched_src = "mod x { fn dup() {} }\nmod y { fn dup() {} }\n";
    std::fs::write(&edited, edited_src).unwrap();
    std::fs::write(&untouched, untouched_src).unwrap();
    crate::index_parser(&root, &db).unwrap();
    let initial = fn_rows(&db);
    let old_max = initial.iter().map(|r| r.3).max().unwrap();

    // Unchanged sync preserves every ID, including duplicate names in both files.
    sync(&root, &db).unwrap();
    assert_eq!(fn_rows(&db), initial);

    let old_unique = initial
        .iter()
        .find(|(p, n, ..)| p == "edited.rs" && n == "unique_keep")
        .unwrap()
        .3;
    let old_untouched: Vec<(String, i64, i64)> = initial
        .iter()
        .filter(|(p, ..)| p == "untouched.rs")
        .map(|(_, n, l, id)| (n.clone(), *l, *id))
        .collect();
    assert_eq!(old_untouched.len(), 2);

    // Shifting line numbers in edited.rs preserves unique_keep, retires ambiguous dup IDs,
    // and keeps untouched.rs duplicate IDs intact.
    std::fs::write(&edited, format!("// shifted\n{edited_src}")).unwrap();
    assert_eq!(sync(&root, &db).unwrap()["sync"], "incremental");
    let after = fn_rows(&db);
    let new_unique = after
        .iter()
        .find(|(p, n, ..)| p == "edited.rs" && n == "unique_keep")
        .unwrap()
        .3;
    assert_eq!(new_unique, old_unique);

    let new_edited_dups: Vec<i64> = after
        .iter()
        .filter(|(p, n, ..)| p == "edited.rs" && n == "dup")
        .map(|r| r.3)
        .collect();
    assert_eq!(new_edited_dups.len(), 2);
    assert_ne!(new_edited_dups[0], new_edited_dups[1]);
    for id in new_edited_dups {
        assert!(
            id > old_max,
            "ambiguous duplicate reused old id {id} <= {old_max}"
        );
    }

    let new_untouched: Vec<(String, i64, i64)> = after
        .iter()
        .filter(|(p, ..)| p == "untouched.rs")
        .map(|(_, n, l, id)| (n.clone(), *l, *id))
        .collect();
    assert_eq!(new_untouched, old_untouched);

    let clean = dir.path().join("clean.db");
    crate::index_parser(&root, &clean).unwrap();
    assert_eq!(graph_snapshot(&db), graph_snapshot(&clean));
}

#[test]
fn incremental_sync_recovers_from_corrupt_facts_caches() {
    let (_dir, root, db) = small_py_graph();
    std::fs::write(facts_path(&db), b"corrupt sqlite bytes").unwrap();
    if let Some(g) = global_facts_path(&db) {
        std::fs::write(g, b"corrupt global bytes").unwrap();
    }
    std::fs::write(root.join("a.py"), "def alpha():\n    return 99\n").unwrap();
    let v = sync(&root, &db).unwrap();
    assert_eq!(v["sync"], "incremental", "{v}");
    let db_clean = root.parent().unwrap().join("clean.db");
    crate::index_parser(&root, &db_clean).unwrap();
    assert_eq!(graph_snapshot(&db), graph_snapshot(&db_clean));
}

#[test]
fn try_sync_respects_lock_contention_and_resumes_after_unlock() {
    let (_dir, root, db) = small_py_graph();
    std::fs::write(root.join("a.py"), "def alpha():\n    return 7\n").unwrap();
    forget_check(&db);
    let held = lock(&db).unwrap();
    assert!(
        try_sync(&root, &db).unwrap().is_none(),
        "try_sync must skip while GraphLock is held"
    );
    drop(held);
    let v = try_sync(&root, &db).unwrap().unwrap();
    assert_eq!(v["sync"], "incremental", "{v}");
}

#[test]
fn schema_version_invalidation_forces_full_then_rebuilds_cleanly() {
    let (_dir, root, db) = small_py_graph();
    {
        let c = Connection::open(facts_path(&db)).unwrap();
        c.execute(
            "UPDATE meta SET value = 'stale-v0' WHERE key = 'version'",
            [],
        )
        .unwrap();
    }
    std::fs::write(root.join("a.py"), "def alpha():\n    return 11\n").unwrap();
    forget_check(&db);
    assert!(!Store::facts_current(&db));
    let inline = try_sync(&root, &db).unwrap().unwrap();
    assert_eq!(inline["sync"], NEEDS_FULL, "{inline}");

    let bg = sync(&root, &db).unwrap();
    assert_eq!(bg["sync"], "incremental", "{bg}");
    assert!(Store::facts_current(&db));
    let db_clean = root.parent().unwrap().join("clean.db");
    crate::index_parser(&root, &db_clean).unwrap();
    assert_eq!(graph_snapshot(&db), graph_snapshot(&db_clean));
}

/// #510: an in-place restamp in the same filesystem clock tick still invalidates the carried check via `stamped_at`.
#[test]
fn a_graph_restamped_in_the_same_tick_is_checked_again() {
    let (_dir, root, db) = small_py_graph();
    std::fs::write(root.join("a.py"), "def alpha():\n    return 2\n").unwrap();
    forget_check(&db);
    let pre = checked(&db).unwrap();
    let prev_mtime = pre.graph.mtime.unwrap();
    let prev_stamped = pre.graph.stamped_at.as_deref().unwrap().to_string();
    let next_stamped = prev_stamped
        .parse::<i64>()
        .unwrap()
        .saturating_add(1)
        .to_string();
    {
        let c = Connection::open(&db).unwrap();
        c.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'stamped_at'",
            [&next_stamped],
        )
        .unwrap();
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&db)
        .unwrap()
        .set_modified(prev_mtime)
        .unwrap();
    assert_eq!(db_mtime(&db), pre.graph.mtime);
    let mark = phase_mark();
    let v = try_sync_with_freshness(&root, &db, Some(pre))
        .unwrap()
        .unwrap();
    assert_eq!(v["sync"], "incremental", "{v}");
    let checks = phases_since(mark)
        .iter()
        .filter(|(n, _)| *n == "check")
        .count();
    assert_eq!(checks, 1);
}

/// #510: a carried clean check is never trusted under the lock.
#[test]
fn a_carried_clean_check_is_never_trusted() {
    let (_dir, root, db) = small_py_graph();
    forget_check(&db);
    let pre = checked(&db).unwrap();
    assert!(pre.freshness.clean());
    std::fs::write(root.join("a.py"), "def alpha():\n    return 3\n").unwrap();
    let mark = phase_mark();
    let v = try_sync_with_freshness(&root, &db, Some(pre))
        .unwrap()
        .unwrap();
    assert_eq!(v["sync"], "incremental", "{v}");
    let checks = phases_since(mark)
        .iter()
        .filter(|(n, _)| *n == "check")
        .count();
    assert_eq!(checks, 1);
}

#[test]
#[ignore = "benchmark: set FOOTNOTE_RUN_BENCHES=1 to run"]
fn bench_dirty_query_510() {
    if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none_or(|v| v != "1") {
        return;
    }
    if cfg!(debug_assertions) {
        eprintln!("bench_dirty_query_510: skipped in debug build; run with --release");
        return;
    }
    let n_files: usize = std::env::var("FOOTNOTE_SYNC_BENCH_FILES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2400)
        .max(2);
    let dir = match std::env::var_os("FOOTNOTE_BENCH_WORK_DIR") {
        Some(base) => tempfile::tempdir_in(base).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"bench\"\n").unwrap();
    let per_dir = 50usize;
    for i in 0..n_files {
        let d = root.join(format!("m{}", i / per_dir));
        if i % per_dir == 0 {
            std::fs::create_dir_all(&d).unwrap();
        }
        let next = (i + 1) % n_files;
        let body = format!(
            "from m{}.f{next} import fn_{next}\n\ndef fn_{i}(x):\n    return fn_{next}(x + 1)\n",
            next / per_dir
        );
        std::fs::write(d.join(format!("f{i}.py")), body).unwrap();
    }
    let git_ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .output()
        .is_ok_and(|o| o.status.success());
    let listing = if git_ok {
        let _ = std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output();
        "git"
    } else {
        "walker"
    };
    // Avoid racy timestamps on the 2,399 unchanged files so `check` does not re-hash the entire tree.
    std::thread::sleep(Duration::from_nanos(
        u64::try_from(RACY_NS).unwrap_or(3_000_000_000) + 100_000_000,
    ));
    let db = dir.path().join("graph.db");
    crate::index_parser(&root, &db).unwrap();

    #[derive(Default)]
    struct Sample {
        check: f64,
        snapshot: f64,
        facts: f64,
        write: f64,
        replace: f64,
        other: f64,
        total: f64,
    }

    let edit_target = root.join("m0/f0.py");
    let mut iter_seq = 1usize;
    let mut run_arm = |after: bool| -> Sample {
        iter_seq += 1;
        let body =
            format!("from m0.f1 import fn_1\n\ndef fn_0(x):\n    return fn_1(x + {iter_seq})\n");
        std::fs::write(&edit_target, body).unwrap();
        forget_check(&db);
        PHASES.with(|p| p.borrow_mut().clear());
        let t0 = Instant::now();
        if after {
            let r = reconcile(&root, &db, 32, Duration::from_secs(2)).unwrap();
            match r {
                Reconciled::Synced(v) => {
                    assert_eq!(v["sync"], "incremental", "{v}");
                    assert_eq!(v["changed"], 1, "{v}");
                }
                other => panic!("expected Synced, got {other:?}"),
            }
        } else {
            let c = checked(&db).unwrap();
            assert_eq!(c.freshness.changed(), 1);
            let v = try_sync_with_freshness(&root, &db, None).unwrap().unwrap();
            assert_eq!(v["sync"], "incremental", "{v}");
            assert_eq!(v["changed"], 1, "{v}");
        }
        let total = t0.elapsed().as_secs_f64() * 1000.0;
        let ps = PHASES.with(|p| p.borrow().clone());
        let checks = ps.iter().filter(|(n, _)| *n == "check").count();
        assert_eq!(checks, if after { 1 } else { 2 }, "phases={ps:?}");
        let sum = |name: &str| -> f64 {
            ps.iter()
                .filter(|(n, _)| *n == name)
                .map(|(_, d)| d.as_secs_f64() * 1000.0)
                .sum()
        };
        let check = sum("check");
        let snapshot = sum("snapshot");
        let facts = sum("facts");
        let write = sum("write");
        let replace = sum("replace");
        let other = (total - (check + snapshot + facts + write + replace)).max(0.0);
        Sample {
            check,
            snapshot,
            facts,
            write,
            replace,
            other,
            total,
        }
    };

    let warmups = 2usize;
    let pairs = 15usize;
    for w in 0..warmups {
        if w % 2 == 0 {
            let _ = run_arm(false);
            let _ = run_arm(true);
        } else {
            let _ = run_arm(true);
            let _ = run_arm(false);
        }
    }
    let mut before_samples = Vec::with_capacity(pairs);
    let mut after_samples = Vec::with_capacity(pairs);
    let mut deltas = Vec::with_capacity(pairs);
    for p in 0..pairs {
        let (b, a) = if p % 2 == 0 {
            let b = run_arm(false);
            let a = run_arm(true);
            (b, a)
        } else {
            let a = run_arm(true);
            let b = run_arm(false);
            (b, a)
        };
        deltas.push(a.total - b.total);
        before_samples.push(b);
        after_samples.push(a);
    }

    let stats = |mut v: Vec<f64>| -> (f64, f64, f64) {
        v.sort_by(f64::total_cmp);
        let mid = v.len() / 2;
        let med = if v.len() % 2 == 1 {
            v[mid]
        } else {
            (v[mid - 1] + v[mid]) / 2.0
        };
        (med, v[0], v[v.len() - 1])
    };
    let fmt_phase = |samples: &[Sample], f: fn(&Sample) -> f64| -> String {
        let (med, lo, hi) = stats(samples.iter().map(f).collect());
        format!("{med:.2} ({lo:.2}..{hi:.2})")
    };
    let (b_med, _, _) = stats(before_samples.iter().map(|s| s.total).collect());
    let (a_med, _, _) = stats(after_samples.iter().map(|s| s.total).collect());
    let (d_med, _, _) = stats(deltas);
    let pct = if b_med > 0.0 {
        d_med / b_med * 100.0
    } else {
        0.0
    };
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    eprintln!(
        "bench_dirty_query_510 files={n_files} changed=1 pairs={pairs} listing={listing} fs={} cpus={cpus}",
        dir.path().display()
    );
    eprintln!(
        "phase_ms after:  check={} snapshot={} facts={} write={} replace={} other={} total={}",
        fmt_phase(&after_samples, |s| s.check),
        fmt_phase(&after_samples, |s| s.snapshot),
        fmt_phase(&after_samples, |s| s.facts),
        fmt_phase(&after_samples, |s| s.write),
        fmt_phase(&after_samples, |s| s.replace),
        fmt_phase(&after_samples, |s| s.other),
        fmt_phase(&after_samples, |s| s.total),
    );
    eprintln!(
        "phase_ms before: check={}(x2) snapshot={} facts={} write={} replace={} other={} total={}",
        fmt_phase(&before_samples, |s| s.check),
        fmt_phase(&before_samples, |s| s.snapshot),
        fmt_phase(&before_samples, |s| s.facts),
        fmt_phase(&before_samples, |s| s.write),
        fmt_phase(&before_samples, |s| s.replace),
        fmt_phase(&before_samples, |s| s.other),
        fmt_phase(&before_samples, |s| s.total),
    );
    eprintln!(
        "reconcile+try_sync ms: before={b_med:.2} after={a_med:.2} paired_delta_median={d_med:+.2} ({pct:+.1}%)"
    );
}

#[cfg(test)]
mod carry_overflow_tests {
    use super::*;

    #[test]
    fn carry_saturates_extreme_i32_ranges() {
        let known = scip::Document {
            path: "a.rs".into(),
            occurrences: vec![scip::Occurrence {
                range: [i32::MIN, 0, i32::MIN, 1],
                symbol: "demo 0.1.0 f().".into(),
                roles: scip::DEFINITION,
                enclosing: None,
                ..Default::default()
            }],
            symbols: vec![scip::Symbol {
                symbol: "demo 0.1.0 f().".into(),
                display_name: "f".into(),
                signature: "fn f()".into(),
            }],
            ..Default::default()
        };
        let parsed = scip::Document {
            path: "a.rs".into(),
            occurrences: vec![scip::Occurrence {
                range: [i32::MAX, 0, i32::MAX, 1],
                symbol: "local 0".into(),
                roles: scip::DEFINITION,
                enclosing: None,
                ..Default::default()
            }],
            symbols: vec![],
            ..Default::default()
        };
        let mut mapped = HashMap::new();
        mapped.insert("local 0".into(), "demo 0.1.0 f().".into());
        let mut keep = HashMap::new();
        keep.insert("demo 0.1.0 f().".into(), "f".into());
        let _ = carry(&known, &mapped, &keep, Some(&parsed), "fn f() {}");
    }

    #[test]
    fn is_input_recognizes_nested_gitignore() {
        assert!(is_input(".gitignore"));
        assert!(is_input("sub/.gitignore"));
        assert!(is_input("a/b/.footnoteignore"));
    }

    #[test]
    fn sync_removes_newly_ignored_files_after_ignore_edit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(dir.path().join(".footnoteignore"), "").unwrap();
        let db = dir.path().join(".footnote.db");
        crate::index_fast(dir.path(), &db).unwrap();

        std::fs::write(dir.path().join(".footnoteignore"), "src/b.rs\n").unwrap();
        sync(dir.path(), &db).unwrap();

        let c = rusqlite::Connection::open(&db).unwrap();
        let files: Vec<String> = c
            .prepare("SELECT path FROM files ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(files, vec!["src/a.rs"]);
        let docs: Vec<String> = c
            .prepare("SELECT path FROM docs ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(docs, vec!["src/a.rs"]);
    }

    #[test]
    fn sync_removes_stale_docs_when_file_grows_past_parser_limit() {
        let (_dir, root, db) = small_py_graph();
        let ref_rows = |path: &Path| -> Vec<(String, String, Option<String>, i64, String)> {
            let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let mut q = c
                .prepare(
                    "SELECT f.path, s.scip, cs.scip, r.line, r.origin \
                     FROM refs r \
                     JOIN files f ON f.id = r.file_id \
                     JOIN symbols s ON s.id = r.symbol_id \
                     LEFT JOIN symbols cs ON cs.id = r.caller_id \
                     ORDER BY f.path, s.scip, cs.scip, r.line, r.origin",
                )
                .unwrap();
            q.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let stamp_paths = |path: &Path| -> Vec<String> {
            let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let mut q = c.prepare("SELECT path FROM stamps ORDER BY path").unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let unresolved_rows = |path: &Path| -> Vec<(String, i64, Option<String>, String)> {
            let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let mut q = c
                .prepare(
                    "SELECT f.path, u.line, cs.scip, u.name \
                     FROM unresolved u \
                     JOIN files f ON f.id = u.file_id \
                     LEFT JOIN symbols cs ON cs.id = u.caller_id \
                     ORDER BY f.path, u.line, cs.scip, u.name",
                )
                .unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };

        let before_refs = ref_rows(&db);
        assert!(
            before_refs
                .iter()
                .any(|(f, s, ..)| f == "b.py" && s.contains("a.py") && s.contains("alpha")),
            "expected initial b.py -> a.py alpha edge, got {before_refs:?}"
        );

        let mut big = String::from("def alpha():\n    return 1\n");
        let pad = "#x\n".repeat(usize::try_from(ts::MAX_FILE).unwrap() / 3 + 1);
        big.push_str(&pad);
        assert!(big.len() as u64 > ts::MAX_FILE);
        std::fs::write(root.join("a.py"), big).unwrap();

        forget_check(&db);
        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");

        let db_clean = root.parent().unwrap().join("clean.db");
        crate::index_parser(&root, &db_clean).unwrap();

        let inc_snap = graph_snapshot(&db);
        assert!(
            !inc_snap.files.iter().any(|(p, _)| p == "a.py"),
            "stale a.py remained in files: {:?}",
            inc_snap.files
        );
        assert!(
            !inc_snap.docs.iter().any(|(p, ..)| p == "a.py"),
            "stale a.py remained in docs: {:?}",
            inc_snap.docs
        );
        assert!(
            !inc_snap.symbols.iter().any(|(p, ..)| p == "a.py"),
            "stale a.py symbol remained: {:?}",
            inc_snap.symbols
        );
        assert_eq!(inc_snap, graph_snapshot(&db_clean));
        assert_eq!(ref_rows(&db), ref_rows(&db_clean));
        assert!(
            !ref_rows(&db)
                .iter()
                .any(|(_, s, ..)| s.contains("a.py") || s.contains("alpha")),
            "stale ref to a.py/alpha remained: {:?}",
            ref_rows(&db)
        );
        assert_eq!(unresolved_rows(&db), unresolved_rows(&db_clean));
        assert_eq!(stamp_paths(&db), stamp_paths(&db_clean));
    }

    #[test]
    fn summary_meta_matches_graph_after_cold_and_incremental_sync() {
        let assert_summary = |db: &Path| {
            let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let paths: Vec<String> = c
                .prepare("SELECT path FROM files ORDER BY path")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let expected_blocks: HashSet<String> = paths
                .iter()
                .map(|p| crate::indexer::code_block_depth2(p).into_owned())
                .collect();
            let expected_symbols: i64 = c
                .query_row(
                    "SELECT count(*) FROM symbols WHERE kind != 'module'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(meta(&c, "summary_version").as_deref(), Some("1"));
            assert_eq!(
                meta(&c, "summary_files").as_deref(),
                Some(paths.len().to_string().as_str())
            );
            assert_eq!(
                meta(&c, "summary_blocks").as_deref(),
                Some(expected_blocks.len().to_string().as_str())
            );
            assert_eq!(
                meta(&c, "summary_symbols").as_deref(),
                Some(expected_symbols.to_string().as_str())
            );
        };

        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::create_dir_all(root.join("crates/core/src")).unwrap();
        std::fs::write(root.join("top.py"), "def top_fn():\n    return 1\n").unwrap();
        std::fs::write(root.join("src/a.rs"), "pub mod sub;\npub fn a() {}\n").unwrap();
        std::fs::write(root.join("src/sub/b.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(
            root.join("crates/core/src/lib.rs"),
            "pub struct Item;\npub fn make() -> Item { Item }\n",
        )
        .unwrap();
        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();
        assert_summary(&db);

        // Incremental sync adding a file in a new depth-2 block and extra symbols.
        std::fs::create_dir_all(root.join("lib/util")).unwrap();
        std::fs::write(
            root.join("lib/util/helpers.py"),
            "def h1():\n    return 1\n\ndef h2():\n    return h1()\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/a.rs"),
            "pub mod sub;\npub fn a() {}\npub fn a2() { a(); }\n",
        )
        .unwrap();
        forget_check(&db);
        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        assert_summary(&db);
    }

    fn stamp_paths(db: &Path) -> Vec<String> {
        let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        c.prepare("SELECT path FROM stamps ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn skipped_paths(db: &Path) -> Vec<String> {
        let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        c.prepare("SELECT path FROM skipped_files ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn adding_file_beside_minified_bundle_reports_only_new_file() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.js"),
            "export function alpha() { return 1; }\n",
        )
        .unwrap();
        // Content-minified JS without a `.min.js` suffix so only content filtering skips it.
        let minified = format!(
            "var a=1;{}\n",
            (0..400)
                .map(|i| format!("function f{i}(x){{return x+{i};}}"))
                .collect::<String>()
        );
        assert!(
            ts::is_minified_or_bundle("src/vendor.js", Some(minified.as_bytes())),
            "test fixture must trigger content-based minification filter"
        );
        std::fs::write(root.join("src/vendor.js"), &minified).unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();

        assert_eq!(skipped_paths(&db), vec!["src/vendor.js"]);
        assert!(!stamp_paths(&db).iter().any(|p| p == "src/vendor.js"));

        forget_check(&db);
        let f = check(&db).unwrap();
        assert!(f.added.is_empty(), "unexpected added: {:?}", f.added);
        assert!(f.clean(), "expected clean graph: {f:?}");

        // Adding a file beside the minified bundle moves `src`'s mtime; only the new file is `added`.
        std::fs::write(
            root.join("src/b.js"),
            "export function beta() { return 2; }\n",
        )
        .unwrap();
        forget_check(&db);
        let f = check(&db).unwrap();
        assert_eq!(f.added, vec!["src/b.js"], "freshness: {f:?}");

        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        assert_eq!(skipped_paths(&db), vec!["src/vendor.js"]);
        assert!(stamp_paths(&db).iter().any(|p| p == "src/b.js"));
        assert!(!stamp_paths(&db).iter().any(|p| p == "src/vendor.js"));
    }

    #[test]
    fn editing_skipped_file_to_become_eligible_triggers_reindexing_and_delete_prunes() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "def alpha():\n    return 1\n").unwrap();
        let big = vec![b'#'; usize::try_from(ts::MAX_FILE).unwrap() + 100];
        std::fs::write(root.join("src/big.py"), &big).unwrap();
        let minified = format!(
            "var a=1;{}\n",
            (0..400)
                .map(|i| format!("function f{i}(x){{return x+{i};}}"))
                .collect::<String>()
        );
        std::fs::write(root.join("src/drop_me.js"), &minified).unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();

        assert_eq!(skipped_paths(&db), vec!["src/big.py", "src/drop_me.js"]);
        assert!(!stamp_paths(&db).iter().any(|p| p == "src/big.py"));

        // Edit in place to shrink below MAX_FILE (does not move parent folder mtime).
        std::fs::write(
            root.join("src/big.py"),
            "def newly_eligible():\n    return 42\n",
        )
        .unwrap();
        forget_check(&db);
        let r = reconcile(&root, &db, 32, Duration::from_secs(2)).unwrap();
        assert!(
            matches!(r, Reconciled::Synced(_)),
            "expected Synced after skipped file became eligible, got {r:?}"
        );
        assert!(stamp_paths(&db).iter().any(|p| p == "src/big.py"));
        assert_eq!(skipped_paths(&db), vec!["src/drop_me.js"]);

        // Deleting a skipped file prunes it from `skipped_files`.
        std::fs::remove_file(root.join("src/drop_me.js")).unwrap();
        forget_check(&db);
        let r = reconcile(&root, &db, 32, Duration::from_secs(2)).unwrap();
        assert!(
            matches!(r, Reconciled::Fresh),
            "expected Fresh (stamp refresh/prune) after deleting skipped file, got {r:?}"
        );
        assert!(
            skipped_paths(&db).is_empty(),
            "expected deleted skipped file to be pruned, got {:?}",
            skipped_paths(&db)
        );
    }

    #[test]
    fn sibling_linked_worktree_under_non_git_umbrella_never_added() {
        let t = tempfile::tempdir().unwrap();
        let umbrella = t.path().join("umbrella");
        let app = umbrella.join("app");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();

        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&app)
                .args(args)
                .output()
                .expect("git must be installed");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        let db = t.path().join("graph.db");
        crate::index_parser(&umbrella, &db).unwrap();

        let wip = umbrella.join("app-wip");
        git(&["worktree", "add", "-b", "wip", wip.to_str().unwrap()]);
        assert!(wip.join("src/main.rs").is_file());

        forget_check(&db);
        let f = check(&db).unwrap();
        assert!(
            f.added.is_empty(),
            "sibling linked worktree should never be reported as added: {:?}",
            f.added
        );
        let r = reconcile(&umbrella, &db, 32, Duration::from_secs(2)).unwrap();
        assert!(
            matches!(r, Reconciled::Fresh),
            "expected Fresh (stamps refreshed) for sibling linked worktree, got {r:?}"
        );
        forget_check(&db);
        assert!(check(&db).unwrap().clean());
    }

    #[test]
    fn existing_graph_without_skipped_files_table_opens_cleanly() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();

        {
            let c = Connection::open(&db).unwrap();
            c.execute("DROP TABLE skipped_files", []).unwrap();
            assert!(!has_table(&c, "skipped_files"));
        }

        forget_check(&db);
        let f = check(&db).unwrap();
        assert!(
            f.tracked,
            "graph should remain tracked without skipped_files"
        );
        assert!(f.clean(), "expected clean graph: {f:?}");

        std::fs::write(
            root.join("src/a.rs"),
            "pub fn alpha() {}\npub fn beta() { alpha(); }\n",
        )
        .unwrap();
        forget_check(&db);
        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
    }

    #[test]
    fn compose_compiler_drops_ignored_and_marks_unparsed_edited_defs_gone() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/secret.rs"), "pub const SECRET: i32 = 1;\n").unwrap();
        std::fs::write(root.join("src/big.rs"), "pub const BIG_CONST: i32 = 2;\n").unwrap();
        std::fs::write(root.join("src/user.rs"), "pub fn use_both() {}\n").unwrap();

        let db = t.path().join("graph.db");
        let mut store = Store::open(&db, true).unwrap();
        let secret_sha = hash_file(&root, "src/secret.rs").unwrap();
        let big_sha_old = "old-sha-big".to_string();
        let user_sha = hash_file(&root, "src/user.rs").unwrap();

        let make_doc = |path: &str, syms: Vec<(&str, &str, i32, i32)>| scip::Document {
            path: path.to_string(),
            symbols: syms
                .iter()
                .filter(|(.., r)| r & scip::DEFINITION != 0)
                .map(|(s, n, ..)| scip::Symbol {
                    symbol: (*s).to_string(),
                    display_name: (*n).to_string(),
                    signature: String::new(),
                })
                .collect(),
            occurrences: syms
                .into_iter()
                .map(|(s, _, line, roles)| scip::Occurrence {
                    range: [line, 0, line, 5],
                    symbol: s.to_string(),
                    roles,
                    enclosing: None,
                    rule: "",
                })
                .collect(),
            unresolved: Vec::new(),
        };

        let secret_doc = make_doc(
            "src/secret.rs",
            vec![(
                "rust-analyzer cargo app 0.1 SECRET.",
                "SECRET",
                0,
                scip::DEFINITION,
            )],
        );
        let big_doc = make_doc(
            "src/big.rs",
            vec![(
                "rust-analyzer cargo app 0.1 BIG_CONST.",
                "BIG_CONST",
                0,
                scip::DEFINITION,
            )],
        );
        let user_doc = make_doc(
            "src/user.rs",
            vec![
                (
                    "rust-analyzer cargo app 0.1 use_both().",
                    "use_both",
                    0,
                    scip::DEFINITION,
                ),
                ("rust-analyzer cargo app 0.1 SECRET.", "SECRET", 0, 0),
                ("rust-analyzer cargo app 0.1 BIG_CONST.", "BIG_CONST", 0, 0),
            ],
        );
        store
            .put_compiler(&[
                ("src/secret.rs".into(), secret_sha.clone(), &secret_doc),
                ("src/big.rs".into(), big_sha_old.clone(), &big_doc),
                ("src/user.rs".into(), user_sha.clone(), &user_doc),
            ])
            .unwrap();

        let old = Old {
            origin: "compiler".into(),
            precise_at: None,
            docs: vec![
                (
                    "src/secret.rs".into(),
                    DocKind::Compiler,
                    secret_sha,
                    String::new(),
                ),
                (
                    "src/big.rs".into(),
                    DocKind::Compiler,
                    big_sha_old,
                    String::new(),
                ),
                (
                    "src/user.rs".into(),
                    DocKind::Compiler,
                    user_sha.clone(),
                    String::new(),
                ),
            ],
            graph: std::cell::RefCell::new(None),
        };
        let big_sha_new = hash_file(&root, "src/big.rs").unwrap();
        let sha_of: HashMap<&str, &str> = [
            ("src/big.rs", big_sha_new.as_str()),
            ("src/user.rs", user_sha.as_str()),
        ]
        .into_iter()
        .collect();
        // `src/secret.rs` still exists on disk but is absent from `snap_set` (ignored).
        // `src/big.rs` is in `snap_set`, edited, and absent from `pdocs` (e.g. oversized).
        let snap_set: HashSet<&str> = ["src/big.rs", "src/user.rs"].into_iter().collect();
        let pdocs = vec![make_doc(
            "src/user.rs",
            vec![(
                "scip-rust user use_both().",
                "use_both",
                0,
                scip::DEFINITION,
            )],
        )];
        let (docs, flags, rows) = compose_compiler(
            &root,
            &old,
            pdocs,
            &sha_of,
            &snap_set,
            &HashMap::new(),
            &store,
        )
        .unwrap()
        .unwrap();

        assert!(
            !docs.iter().any(|d| d.path == "src/secret.rs"),
            "ignored compiler doc must be dropped even when still on disk"
        );
        assert!(
            !docs.iter().any(|d| d.path == "src/big.rs"),
            "unparsed edited compiler doc must be dropped"
        );
        let user_idx = rows.iter().position(|r| r.path == "src/user.rs").unwrap();
        assert!(
            !flags[user_idx] && rows[user_idx].kind == DocKind::Reparsed,
            "user.rs must be downgraded when referencing gone const from unparsed edited file"
        );
    }

    #[test]
    fn refresh_stamps_detects_new_folder_with_bare_x_or_negation_rules() {
        for ignore_rule in ["x\n", "sub/*\n!sub/keep.rs\n"] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().join("repo");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join(".footnoteignore"), ignore_rule).unwrap();
            std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();

            let db = t.path().join("graph.db");
            crate::index_parser(&root, &db).unwrap();

            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::write(root.join("sub/keep.rs"), "pub fn kept() {}\n").unwrap();

            assert!(
                !refresh_stamps(&root, &db).unwrap(),
                "refresh_stamps must not skip new folder 'sub' for ignore rule {ignore_rule:?}"
            );
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RustGraphSnapshot {
        files: Vec<(String, String)>,
        symbols: Vec<(String, String, String, String, String, i64, i64)>,
        refs: Vec<(String, String, i64, Option<String>, String)>,
        unresolved: Vec<(String, i64, Option<String>, String, String)>,
    }

    fn rust_graph_snapshot(db: &Path) -> RustGraphSnapshot {
        let c = Connection::open(db).unwrap();
        let mut files: Vec<(String, String)> = c
            .prepare("SELECT path, sha256 FROM files")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        files.sort();
        let mut symbols: Vec<(String, String, String, String, String, i64, i64)> = c
            .prepare(
                "SELECT s.scip, s.name, s.kind, s.signature, f.path, s.line, s.end_line
                 FROM symbols s JOIN files f ON f.id = s.file_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        symbols.sort();
        let mut refs: Vec<(String, String, i64, Option<String>, String)> = c
            .prepare(
                "SELECT s.scip, f.path, r.line, caller.scip, r.origin
                 FROM refs r
                 JOIN symbols s ON s.id = r.symbol_id
                 JOIN files f ON f.id = r.file_id
                 LEFT JOIN symbols caller ON caller.id = r.caller_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        refs.sort();
        let mut unresolved: Vec<(String, i64, Option<String>, String, String)> = c
            .prepare(
                "SELECT f.path, u.line, caller.scip, u.name, u.candidates
                 FROM unresolved u
                 JOIN files f ON f.id = u.file_id
                 LEFT JOIN symbols caller ON caller.id = u.caller_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        unresolved.sort();
        RustGraphSnapshot {
            files,
            symbols,
            refs,
            unresolved,
        }
    }

    fn assert_graph_matches_fresh(root: &Path, synced_db: &Path) {
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh_db = fresh_dir.path().join("fresh.db");
        crate::index_parser(root, &fresh_db).unwrap();
        assert_eq!(
            rust_graph_snapshot(synced_db),
            rust_graph_snapshot(&fresh_db),
            "incremental sync graph diverged from fresh parser build"
        );
    }

    #[test]
    fn warm_sync_reuses_rust_refs_on_body_edit_with_exact_parity() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "pub fn target_a() {}\n").unwrap();
        std::fs::write(
            root.join("src/b.rs"),
            "pub fn target_b() {}\npub fn target_gamma() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/caller.rs"),
            "fn caller() {\n    target_a();\n}\n",
        )
        .unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();

        // First warm sync after index_parser hits the #1110 fast path.
        std::fs::write(
            root.join("src/caller.rs"),
            "fn caller() {\n    target_b();\n}\n",
        )
        .unwrap();
        forget_check(&db);
        let v1 = sync(&root, &db).unwrap();
        assert_eq!(v1["sync"], "incremental", "{v1}");
        assert_eq!(take_last_replay_reused(), Some(true));
        assert_graph_matches_fresh(&root, &db);

        // Second consecutive body edit keeps hitting the fast path (with changed file size).
        std::fs::write(
            root.join("src/caller.rs"),
            "fn caller() {\n    target_gamma();\n}\n",
        )
        .unwrap();
        forget_check(&db);
        let v2 = sync(&root, &db).unwrap();
        assert_eq!(v2["sync"], "incremental", "{v2}");
        assert_eq!(take_last_replay_reused(), Some(true));
        assert_graph_matches_fresh(&root, &db);
    }

    #[test]
    fn warm_sync_falls_back_when_rust_declaration_or_import_changes() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "pub fn target() {}\n").unwrap();
        std::fs::write(root.join("src/b.rs"), "// other module\n").unwrap();
        std::fs::write(
            root.join("src/caller.rs"),
            "// import slot\nfn caller() {\n    target();\n}\n",
        )
        .unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();

        // Declaration change (adds an ambiguous definition with the same name).
        std::fs::write(root.join("src/b.rs"), "pub fn target() {}\n").unwrap();
        forget_check(&db);
        let v1 = sync(&root, &db).unwrap();
        assert_eq!(v1["sync"], "incremental", "{v1}");
        assert_eq!(take_last_replay_reused(), Some(false));
        assert_graph_matches_fresh(&root, &db);

        // Import change in caller.rs without shifting any definition spans.
        std::fs::write(
            root.join("src/caller.rs"),
            "use crate::a::target;\nfn caller() {\n    target();\n}\n",
        )
        .unwrap();
        forget_check(&db);
        let v2 = sync(&root, &db).unwrap();
        assert_eq!(v2["sync"], "incremental", "{v2}");
        assert_eq!(take_last_replay_reused(), Some(false));
        assert_graph_matches_fresh(&root, &db);
    }

    #[test]
    fn warm_sync_keeps_unchanged_caller_edges_identical() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/defs.rs"),
            "pub fn target_one() {}\npub fn target_two() {}\npub fn shared() {}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/other.rs"), "pub fn shared() {}\n").unwrap();
        std::fs::write(
            root.join("src/unchanged_caller.rs"),
            "fn local_helper() {}\npub fn stable() {\n    local_helper();\n    shared();\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/edited.rs"),
            "pub fn mover() {\n    target_one();\n}\n",
        )
        .unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();
        let before = rust_graph_snapshot(&db);
        let before_refs: Vec<_> = before
            .refs
            .iter()
            .filter(|(_, path, ..)| path == "src/unchanged_caller.rs")
            .cloned()
            .collect();
        let before_unresolved: Vec<_> = before
            .unresolved
            .iter()
            .filter(|(path, ..)| path == "src/unchanged_caller.rs")
            .cloned()
            .collect();
        assert!(!before_refs.is_empty(), "snapshot={before:?}");
        assert!(!before_unresolved.is_empty(), "snapshot={before:?}");

        std::fs::write(
            root.join("src/edited.rs"),
            "pub fn mover() {\n    target_two();\n}\n",
        )
        .unwrap();
        forget_check(&db);
        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        assert_eq!(take_last_replay_reused(), Some(true));

        let after = rust_graph_snapshot(&db);
        let after_refs: Vec<_> = after
            .refs
            .into_iter()
            .filter(|(_, path, ..)| path == "src/unchanged_caller.rs")
            .collect();
        let after_unresolved: Vec<_> = after
            .unresolved
            .into_iter()
            .filter(|(path, ..)| path == "src/unchanged_caller.rs")
            .collect();
        assert_eq!(after_refs, before_refs);
        assert_eq!(after_unresolved, before_unresolved);
        assert_graph_matches_fresh(&root, &db);
    }

    #[test]
    fn warm_sync_reuses_rust_replay_across_threads() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib_defs.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/caller.rs"),
            "pub fn run() {\n    alpha();\n}\n",
        )
        .unwrap();

        let db = t.path().join("graph.db");
        let root_a = root.clone();
        let db_a = db.clone();
        std::thread::spawn(move || {
            crate::index_parser(&root_a, &db_a).unwrap();
        })
        .join()
        .unwrap();

        std::fs::write(
            root.join("src/caller.rs"),
            "pub fn run() {\n    beta();\n}\n",
        )
        .unwrap();

        let root_b = root.clone();
        let db_b = db.clone();
        let (v, reused) = std::thread::spawn(move || {
            forget_check(&db_b);
            let v = sync(&root_b, &db_b).unwrap();
            (v, take_last_replay_reused())
        })
        .join()
        .unwrap();

        assert_eq!(v["sync"], "incremental", "{v}");
        assert_eq!(reused, Some(true));
        assert_graph_matches_fresh(&root, &db);
    }

    #[test]
    fn external_graph_replacement_invalidates_rust_replay() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/defs.rs"),
            "pub fn target_a() {}\npub fn target_b() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/caller.rs"),
            "pub fn caller() {\n    target_a();\n}\n",
        )
        .unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();
        let stamped_before = Connection::open(&db)
            .ok()
            .and_then(|c| meta(&c, "stamped_at"));

        // Replace `db` externally with a freshly built graph that has a distinct GraphId.
        let external_db = t.path().join("external.db");
        std::thread::sleep(std::time::Duration::from_millis(2));
        crate::index_parser(&root, &external_db).unwrap();
        let stamped_after = Connection::open(&external_db)
            .ok()
            .and_then(|c| meta(&c, "stamped_at"));
        assert_ne!(stamped_before, stamped_after);
        std::fs::copy(&external_db, &db).unwrap();

        std::fs::write(
            root.join("src/caller.rs"),
            "pub fn caller() {\n    target_b();\n}\n",
        )
        .unwrap();
        forget_check(&db);
        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        assert_eq!(take_last_replay_reused(), Some(false));
        assert_graph_matches_fresh(&root, &db);
    }

    #[test]
    fn failed_publication_does_not_poison_rust_replay() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/defs.rs"),
            "pub fn target_a() {}\npub fn target_b() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/caller.rs"),
            "pub fn caller() {\n    target_a();\n}\n",
        )
        .unwrap();

        let db = t.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();
        let old = read_old(&db).unwrap().unwrap();
        let graph_id = GraphId {
            mtime: db_mtime(&db),
            stamped_at: old.stamped_at(),
        };
        old.close();

        // Simulate a sync that reuses the cached replay for a new edit, then fails in `replace_db`
        // before committing the replay guard.
        std::fs::write(
            root.join("src/caller.rs"),
            "pub fn caller() {\n    target_b();\n}\n",
        )
        .unwrap();
        {
            let replay_guard = ReplayGuard::install(&db, Some(&graph_id));
            let mut store = Store::open_with(&db, false, STORE_BUSY).unwrap();
            let snap = Snapshot::take(&root);
            let _ =
                ts::index_with(&root, &crate::project_name(&root), snap.all, &mut store).unwrap();
            assert_eq!(take_last_replay_reused(), Some(true));
            let missing_building = t.path().join("missing-building.db");
            assert!(crate::replace_db(&missing_building, &db).is_err());
            drop(replay_guard);
        }
        assert!(!wants_replay_capture());

        // The uncommitted replay must not have been published into the cache.
        forget_check(&db);
        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        assert_eq!(take_last_replay_reused(), Some(false));
        assert_graph_matches_fresh(&root, &db);
    }

    fn capture_sample_replay(root: &Path) -> ts::RustReplay {
        let guard = ReplayGuard::install_capture();
        let snap = Snapshot::take(root);
        let parsed =
            ts::index_with(root, "replay-budget-test", snap.all, &mut ts::NoCache).unwrap();
        let outcome = REPLAY_SLOT
            .with(|slot| slot.borrow_mut().take().and_then(|a| a.outcome))
            .expect("pure Rust repo captures a replay");
        drop(guard);
        outcome.pending.into_replay(parsed.docs)
    }

    #[test]
    fn rust_replay_cache_skips_oversized_evicts_oldest_and_clears() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

        let id = GraphId {
            mtime: None,
            stamped_at: Some("1".into()),
        };
        let r1 = capture_sample_replay(&root);
        let entry_bytes = r1.estimated_bytes();
        assert!(entry_bytes > 0);

        let cache = std::sync::Mutex::new(Vec::new());
        let p1 = t.path().join("one.db");
        let p2 = t.path().join("two.db");
        let p3 = t.path().join("three.db");

        // Budget fits two entries; inserting a third evicts the oldest (`p1`).
        let max_bytes = entry_bytes.saturating_mul(2);
        store_replay_with_limits(&cache, &p1, id.clone(), r1, 64, max_bytes);
        let r2 = capture_sample_replay(&root);
        let r2_bytes = r2.estimated_bytes();
        let r3 = capture_sample_replay(&root);
        let r3_bytes = r3.estimated_bytes();
        let max_bytes = entry_bytes.max(r2_bytes).max(r3_bytes).saturating_mul(2);
        store_replay_with_limits(&cache, &p2, id.clone(), r2, 64, max_bytes);
        store_replay_with_limits(&cache, &p3, id.clone(), r3, 64, max_bytes);
        {
            let entries = cache.lock().unwrap();
            let paths: Vec<_> = entries.iter().map(|e| e.0.clone()).collect();
            assert_eq!(paths, vec![p2.clone(), p3.clone()]);
        }

        // An oversized single entry is skipped and removes any stale entry for the same db path.
        let r_big = capture_sample_replay(&root);
        let tiny_budget = r_big.estimated_bytes().saturating_sub(1);
        store_replay_with_limits(&cache, &p2, id, r_big, 64, tiny_budget);
        {
            let entries = cache.lock().unwrap();
            let paths: Vec<_> = entries.iter().map(|e| e.0.clone()).collect();
            assert_eq!(paths, vec![p3]);
        }

        clear_replay_cache_in(&cache);
        assert!(cache.lock().unwrap().is_empty());
    }
}
