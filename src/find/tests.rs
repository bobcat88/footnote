#[cfg(feature = "library")]
#[test]
fn update_roots_refuses_a_broken_map_and_leaves_it_alone() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join(".roots.json");
    std::fs::write(&path, b"{not json").unwrap();
    assert!(super::update_roots(t.path(), |r| r.insert("a".into(), "a.db".into())).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
    std::fs::remove_file(&path).unwrap();
    assert!(super::update_roots(t.path(), |r| r.insert("a".into(), "a.db".into())).is_ok());
}

/// #601: transient DBs are skipped for persistent state, but registered when `state_dir` is also transient/isolated.
#[test]
fn transient_db_is_skipped_only_for_non_transient_state() {
    use std::path::PathBuf;

    let temp_db = std::env::temp_dir().join("footnote-test-601").join("k.db");
    let temp_state = std::env::temp_dir().join("footnote-state-601");
    let wt_db = PathBuf::from(r"C:\repo\.t3\worktrees\Footnote\wt1\target\tmp\k.db");
    let wt_state = PathBuf::from(r"C:\repo\.t3\worktrees\Footnote\wt1\target\tmp\state");
    let real_state = PathBuf::from(r"C:\Users\alice\AppData\Local\footnote");
    let real_db = PathBuf::from(r"C:\Users\alice\notes\k.db");

    assert!(super::should_skip_auto_corpus(&temp_db, &real_state));
    assert!(super::should_skip_auto_corpus(&temp_db, &temp_state));
    assert!(super::should_skip_auto_corpus(&temp_db, &wt_state));
    assert!(super::should_skip_auto_corpus(&wt_db, &real_state));

    assert!(!super::should_skip_auto_corpus(&wt_db, &wt_state));
    assert!(!super::should_skip_auto_corpus(&wt_db, &temp_state));
    assert!(!super::should_skip_auto_corpus(&real_db, &real_state));
}

/// #425: a folder's indexing job blocks its own corpus only, never one whose slug merely starts the same.
#[test]
fn a_folder_slug_owns_its_database_names_only() {
    assert!(super::slug_owns("foo", "foo"));
    assert!(super::slug_owns("foo-3fa9c1", "foo"));
    assert!(!super::slug_owns("foo-bar", "foo"));
    assert!(!super::slug_owns("foobar", "foo"));
    assert!(!super::slug_owns("foo-3fa9c1x", "foo"));
    assert!(!super::slug_owns("foo-3FA9C1", "foo"));
    assert!(!super::slug_owns("foo", ""));
}
#[cfg(all(feature = "code", any(feature = "memory", feature = "library")))]
#[test]
fn a_passage_names_a_symbol_only_as_code_or_a_clear_identifier() {
    use super::search::names;
    assert!(names("fixed in `usage` today", "usage"));
    assert!(names("calls usage(days) twice", "usage"));
    assert!(!names("token usage per day", "usage"));
    assert!(names("search_db opens the corpus", "search_db"));
    assert!(!names("search the db", "search_db"));
    assert!(!names("my_search_db_old", "search_db"));
    assert!(names("see Encoder.load and loadModel.", "loadModel"));
}

#[cfg(feature = "library")]
fn ranked(corpus: usize, pos: usize, score: Option<f64>, id: u32) -> super::Ranked {
    super::Ranked {
        score,
        pos,
        corpus,
        hit: serde_json::json!({ "id": id }),
    }
}
#[cfg(feature = "library")]
fn ids(hits: &[serde_json::Value]) -> Vec<u64> {
    hits.iter().map(|h| h["id"].as_u64().unwrap()).collect()
}

/// #670: 24 corpora each answering `limit` hits gave `24 x limit` hits in registration order, past the response cap.
#[cfg(feature = "library")]
#[test]
fn hits_of_every_corpus_are_ranked_together_and_cut_to_the_limit() {
    // Three corpora, three hits each, best hits scattered; the best five by fusion score are 1..=5.
    let hits = vec![
        ranked(0, 0, Some(0.2), 10),
        ranked(0, 1, Some(0.1), 11),
        ranked(0, 2, Some(0.0), 12),
        ranked(1, 0, Some(0.9), 1),
        ranked(1, 1, Some(0.5), 3),
        ranked(1, 2, Some(0.3), 6),
        ranked(2, 0, Some(0.8), 2),
        ranked(2, 1, Some(0.4), 4),
        ranked(2, 2, Some(0.35), 5),
    ];
    assert_eq!(ids(&super::best(hits, 5)), [1, 2, 3, 4, 5]);
    // Equal scores keep the earlier corpus, then the earlier rank.
    let tie = vec![
        ranked(1, 0, Some(0.5), 3),
        ranked(0, 1, Some(0.5), 2),
        ranked(0, 0, Some(0.5), 1),
    ];
    assert_eq!(ids(&super::best(tie, 3)), [1, 2, 3]);
    assert!(super::best(vec![], 3).is_empty());
}

#[cfg(feature = "library")]
#[test]
fn a_corpus_searched_by_words_alone_is_placed_by_its_own_rank() {
    // Fusion scores and keyword hits (no score) are on different scales: every hit then counts by rank in its corpus.
    let hits = vec![
        ranked(0, 0, Some(5.0), 1),
        ranked(0, 1, Some(4.0), 3),
        ranked(1, 0, None, 2),
        ranked(1, 1, None, 4),
    ];
    assert_eq!(ids(&super::best(hits, 4)), [1, 2, 3, 4]);
}

/// #670: a weak answer fetched pages from every one of 24 corpora in turn.
#[cfg(feature = "library")]
#[test]
fn a_library_of_many_corpora_fetches_live_only_when_it_came_up_short() {
    assert!(super::may_rescue(1, 5, 5), "one corpus: as before");
    assert!(super::may_rescue(2, 5, 5), "two corpora: as before");
    assert!(!super::may_rescue(24, 5, 5), "enough hits, however weak");
    assert!(!super::may_rescue(24, 20, 20));
    assert!(super::may_rescue(24, 4, 5), "fewer hits than asked for");
    assert!(super::may_rescue(24, 0, 5));
}

/// #286: the sweep covers the corpora folder and every docs site, frees only orphans, and reports the bytes.
#[test]
fn the_orphan_index_sweep_covers_corpora_and_docs() {
    let t = tempfile::tempdir().unwrap();
    let orphan = |dir: std::path::PathBuf, name: &str| {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("x"), [0u8; 10]).unwrap();
        d
    };
    let (corpora_dir, site) = (t.path().join("corpora"), t.path().join("docs").join("acme"));
    let a = orphan(corpora_dir.clone(), ".h.db.4242.part.tantivy");
    let b = orphan(site.clone(), "1.0.db.part.tantivy");
    let running = orphan(site.clone(), "2.0.db.part.tantivy");
    std::fs::write(site.join("2.0.db.part"), b"").unwrap();
    let zero = std::time::Duration::ZERO;
    let dry = super::sweep_orphans_older_than(t.path(), zero, true);
    assert_eq!(
        (dry["count"].as_u64(), dry["bytes_to_free"].as_u64()),
        (Some(2), Some(20))
    );
    assert!(a.exists() && b.exists(), "a dry run removes nothing");
    assert_eq!(
        super::sweep_orphan_indexes(t.path(), false)["count"],
        0,
        "too new for the real sweep"
    );
    let freed = super::sweep_orphans_older_than(t.path(), zero, false);
    assert_eq!(
        (freed["count"].as_u64(), freed["bytes_freed"].as_u64()),
        (Some(2), Some(20))
    );
    assert!(!a.exists() && !b.exists() && running.exists());
}

#[test]
fn the_corpus_list_tolerates_a_missing_or_broken_file() {
    let t = tempfile::tempdir().unwrap();
    assert!(super::corpora(t.path()).is_empty());
    std::fs::write(t.path().join(super::LIST), "not json").unwrap();
    assert!(super::corpora(t.path()).is_empty());
}

#[cfg(feature = "library")]
#[test]
fn concurrent_roots_and_searched_updates_keep_every_entry() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let dir = dir.to_path_buf();
            std::thread::spawn(move || {
                for j in 0..10 {
                    super::update_roots(&dir, |r| {
                        r.insert(format!("f{i}-{j}"), format!("{i}-{j}.db"));
                    })
                    .unwrap();
                    let db = dir.join(format!("{i}-{j}.db"));
                    super::record_searched(&dir, &[&db]);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let roots: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(dir.join(".roots.json")).unwrap()).unwrap();
    assert_eq!(roots.len(), 80);
    assert_eq!(super::searched_map(dir).len(), 80);
}

#[cfg(feature = "library")]
#[test]
fn unused_and_prune_track_searched_corpora() {
    let t = tempfile::tempdir().unwrap();
    let used = t.path().join("used.db");
    let scratch = t.path().join("scratch.db");
    super::write(t.path(), &[used.clone(), scratch.clone()]).unwrap();
    super::record_searched(t.path(), &[&used]);

    let unused = super::corpora_unused(t.path()).unwrap();
    assert_eq!(unused["count"], 1);
    assert_eq!(
        unused["unused"][0]["path"],
        scratch.to_string_lossy().as_ref()
    );

    let dry = super::corpora_prune(t.path(), true).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["count"], 1);
    assert_eq!(super::corpora(t.path()).len(), 2);

    let pruned = super::corpora_prune(t.path(), false).unwrap();
    assert_eq!(pruned["count"], 1);
    assert_eq!(super::corpora(t.path()), vec![used]);
}

#[cfg(feature = "library")]
#[test]
fn prune_keeps_a_hit_recorded_while_waiting_for_the_list_lock() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("used.db");
    super::write(t.path(), std::slice::from_ref(&db)).unwrap();
    let list_lock = super::corpora::lock_file(&t.path().join(super::LOCK)).unwrap();
    let state = t.path().to_path_buf();
    let thread = std::thread::spawn(move || super::corpora_prune(&state, false));
    std::thread::sleep(std::time::Duration::from_millis(300));
    super::record_searched(t.path(), &[&db]);
    drop(list_lock);
    let result = thread.join().unwrap().unwrap();
    assert_eq!(result["count"], 0);
    assert_eq!(super::corpora(t.path()), vec![db]);
}

#[cfg(feature = "library")]
#[test]
fn broken_search_history_survives_record_and_prune() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("used.db");
    let other = t.path().join("other.db");
    super::write(t.path(), &[db.clone(), other.clone()]).unwrap();
    let history = t.path().join(super::SEARCHED);
    std::fs::write(&history, b"not json").unwrap();
    super::record_searched(t.path(), &[&db]);
    assert_eq!(std::fs::read(&history).unwrap(), b"not json");
    assert!(super::corpora_prune(t.path(), false).is_err());
    assert_eq!(super::corpora(t.path()), vec![db, other]);
}

#[test]
fn prune_missing_removes_only_nonexistent_entries_and_supports_dry_run() {
    let t = tempfile::tempdir().unwrap();
    let existing = t.path().join("present.db");
    std::fs::write(&existing, b"db").unwrap();
    let missing = t.path().join("gone.db");
    super::write(t.path(), &[existing.clone(), missing.clone()]).unwrap();

    let dry = super::corpora_prune_missing(t.path(), true).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["count"], 1);
    assert_eq!(dry["would_remove"][0], missing.to_string_lossy().as_ref());
    assert_eq!(super::corpora(t.path()).len(), 2);

    let pruned = super::corpora_prune_missing(t.path(), false).unwrap();
    assert_eq!(pruned["count"], 1);
    assert_eq!(super::corpora(t.path()), vec![existing.clone()]);
    assert!(existing.is_file(), "existing corpus file must stay on disk");
}

#[test]
fn transient_corpus_paths_are_rejected_while_real_paths_pass() {
    use std::path::Path;
    let in_temp = std::env::temp_dir().join("scratch.db");
    assert!(super::is_transient_corpus_path(&in_temp));
    assert!(super::is_transient_corpus_path(Path::new(
        "D:/Projets/Footnote/bench/work/run-1/ens/k.db"
    )));
    assert!(super::is_transient_corpus_path(Path::new(
        "C:/Users/johan/.t3/worktrees/Footnote/feat-foo/BENCH/work/ens/k.db"
    )));
    assert!(super::is_transient_corpus_path(Path::new(
        "C:/Users/johan/.claude/worktrees/wt-1/scratch/k.db"
    )));
    assert!(super::is_transient_corpus_path(Path::new(
        "C:/Users/johan/.t3/worktrees/Footnote/feat-foo/target/tmp/k.db"
    )));
    assert!(!super::is_transient_corpus_path(Path::new(
        "D:/docs/atlas.db"
    )));
    assert!(!super::is_transient_corpus_path(Path::new(
        "C:/Users/johan/AppData/Local/footnote/docs/react/19.db"
    )));
}

/// A list that cannot be read is an error for every command that rewrites it, and it stays as it was: before,
/// `prune` read it as empty and wrote `[]`, losing every registration.
#[test]
fn a_broken_list_is_never_replaced() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join(super::LIST), "not json").unwrap();
    assert!(super::corpora_prune_missing(t.path(), false).is_err());
    assert!(super::corpora_prune(t.path(), false).is_err());
    #[cfg(feature = "library")]
    {
        assert!(super::register(t.path(), &t.path().join("k.db")).is_err());
        assert!(super::unregister(t.path(), &[t.path().join("k.db")]).is_err());
    }
    assert_eq!(
        std::fs::read_to_string(t.path().join(super::LIST)).unwrap(),
        "not json"
    );
    // A broken search log would make every corpus look never searched: refused too.
    super::write(t.path(), &[t.path().join("a.db")]).unwrap();
    std::fs::write(t.path().join(super::SEARCHED), "not json").unwrap();
    assert!(super::corpora_prune(t.path(), false).is_err());
    assert_eq!(super::corpora(t.path()).len(), 1);
}

/// Nothing to remove, nothing written; the same file under another case is one entry on Windows.
#[cfg(feature = "library")]
#[test]
fn writers_change_the_list_only_when_needed() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("k.db");
    super::unregister(t.path(), std::slice::from_ref(&db)).unwrap();
    assert!(!t.path().join(super::LIST).exists());
    super::register(t.path(), &db).unwrap();
    super::register(t.path(), &db).unwrap();
    assert_eq!(super::corpora(t.path()), vec![db.clone()]);
    #[cfg(windows)]
    {
        let upper = std::path::PathBuf::from(db.to_string_lossy().to_uppercase());
        super::register(t.path(), &upper).unwrap();
        assert_eq!(super::corpora(t.path()).len(), 1, "same file, other case");
    }
    assert!(
        std::fs::read_dir(t.path())
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")),
        "no temp file left behind"
    );
}

/// Present, gone, or unknown: a relative path, a drive or share that does not answer, a removable mount folder with no
/// medium. Only "gone" is pruned.
#[test]
fn presence_tells_gone_from_unknown() {
    use std::path::Path;
    let t = tempfile::tempdir().unwrap();
    let here = t.path().join("here.db");
    std::fs::write(&here, b"db").unwrap();
    let mut probe = super::Presence::default();
    assert_eq!(probe.of(&here), Some(true));
    assert_eq!(probe.of(&t.path().join("run/gone.db")), Some(false));
    assert_eq!(probe.of(Path::new("relative/gone.db")), None);
    #[cfg(unix)]
    {
        let mount = |p: &str| super::mount_dir(Path::new(p));
        assert_eq!(mount("/mnt/e/books/k.db").unwrap(), Path::new("/mnt/e"));
        assert_eq!(
            mount("/media/me/USB/k.db").unwrap(),
            Path::new("/media/me/USB")
        );
        assert_eq!(
            mount("/run/media/me/USB/x/k.db").unwrap(),
            Path::new("/run/media/me/USB")
        );
        assert_eq!(
            mount("/Volumes/Disk/k.db").unwrap(),
            Path::new("/Volumes/Disk")
        );
        assert_eq!((mount("/mnt/e"), mount("/home/me/k.db")), (None, None));
        assert_eq!(
            probe.of(Path::new("/mnt/footnote-test-no-such-drive/books/k.db")),
            None
        );
    }
    #[cfg(windows)]
    {
        assert_eq!(
            super::volume_root(Path::new(r"E:\old\k.db")).unwrap(),
            Path::new(r"E:\")
        );
        assert_eq!(
            super::volume_root(Path::new(r"\\nas\share\corpora\k.db")).unwrap(),
            Path::new(r"\\nas\share\")
        );
        let free = (b'D'..=b'Z')
            .map(|l| format!("{}:\\", l as char))
            .find(|d| !Path::new(d).exists());
        if let Some(d) = free {
            assert_eq!(
                probe.of(&Path::new(&d).join("old").join("k.db")),
                None,
                "{d}"
            );
        }
    }
    let listed = super::listing(&[here, t.path().join("gone.db"), "relative.db".into()]);
    let states: Vec<serde_json::Value> = listed.iter().map(|c| c["exists"].clone()).collect();
    assert_eq!(
        states,
        vec![
            serde_json::json!(true),
            serde_json::json!(false),
            serde_json::Value::Null
        ]
    );
}

/// A corpus whose folder cannot be read is not known to be gone: kept, and counted as unchecked.
#[cfg(unix)]
#[test]
fn prune_missing_keeps_a_corpus_it_cannot_check() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let locked = t.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let db = locked.join("k.db");
    std::fs::write(&db, b"db").unwrap();
    super::write(t.path(), std::slice::from_ref(&db)).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Unchecked for a normal user (stat fails), on disk for root (permissions do not apply): kept either way.
    let blocked = std::fs::metadata(&db).is_err();
    let pruned = super::corpora_prune_missing(t.path(), false);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    let pruned = pruned.unwrap();
    assert_eq!(pruned["count"], 0);
    assert_eq!(pruned["unchecked"], u64::from(blocked), "{pruned}");
    assert_eq!(super::corpora(t.path()), vec![db]);
}

/// Thousands of stale entries: the count is exact and the named paths are cut, so the answer stays small.
#[test]
fn a_long_prune_names_only_the_first_paths() {
    let t = tempfile::tempdir().unwrap();
    let n = super::SHOWN + 5;
    let gone: Vec<_> = (0..n)
        .map(|i| t.path().join(format!("run-{i}/k.db")))
        .collect();
    super::write(t.path(), &gone).unwrap();
    for dry_run in [true, false] {
        let v = super::corpora_prune_missing(t.path(), dry_run).unwrap();
        let named = if dry_run { "would_remove" } else { "removed" };
        assert_eq!(v["count"], n);
        assert_eq!(v[named].as_array().unwrap().len(), super::SHOWN);
        assert_eq!(v["truncated"], true);
    }
    assert!(super::corpora(t.path()).is_empty());
}

/// #217: a corpus's models are picked from the identities resolved once for the whole request, so no model file is read
/// per corpus: with the model folder gone since, the configured model is still the one chosen (reading it again found none).
#[cfg(any(feature = "memory", feature = "library"))]
#[test]
fn models_for_picks_from_models_resolved_once_per_request() {
    let t = tempfile::tempdir().unwrap();
    let model = t.path().join("model");
    std::fs::create_dir(&model).unwrap();
    std::fs::write(model.join("manifest.json"), br#"{"runtime":"onnx"}"#).unwrap();
    let configured = vec![crate::semantic::resolve(&model).unwrap()];
    let c = crate::app::open(&t.path().join("c.db"), true).unwrap();
    let id = &configured[0].1;
    c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [id])
        .unwrap();
    c.execute(
        "INSERT INTO embeddings VALUES(?1,'chunk',1,'sig',X'00')",
        [id],
    )
    .unwrap();
    std::fs::remove_dir_all(&model).unwrap();
    let models = super::SearchModels {
        configured_dirs: Vec::new(),
        configured: std::sync::OnceLock::from(configured.clone()),
        installed_dirs: Vec::new(),
        installed: std::sync::OnceLock::from(configured),
    };
    let chosen = super::models_for(&c, &models, false);
    assert_eq!(chosen.len(), 1);
    assert_eq!(chosen[0].0, model);

    // #384: an unembedded corpus short-circuits via `has_any_embeddings` and returns empty without scanning disk.
    let empty = crate::app::open(&t.path().join("empty.db"), true).unwrap();
    assert!(!super::has_any_embeddings(&empty));
    assert!(super::models_for(&empty, &models, false).is_empty());
}

#[cfg(feature = "library")]
#[test]
fn library_searches_multiple_corpora_in_parallel_and_preserves_ranking() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let mut dbs = Vec::new();
    for (idx, word) in ["alpha", "beta", "gamma"].iter().enumerate() {
        let db = state.join(format!("c{idx}.db"));
        let conn = crate::app::open(&db, true).unwrap();
        let path = format!("docs/{word}.md");
        conn.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES(?1,?2,'h1',1,'indexed','md')",
                rusqlite::params![state.to_string_lossy().as_ref(), path.as_str()],
            )
            .unwrap();
        let src_id = conn.last_insert_rowid();
        let body = format!("parallel_find_token appears in corpus {word} number {idx}");
        footnote_search::store::add_chunk(
            &conn,
            src_id,
            &format!("Section {word}"),
            None,
            1,
            &body,
            word,
        )
        .unwrap();
        dbs.push(db);
    }
    super::write(state, &dbs).unwrap();
    let models = super::resolve_search_models(state);
    let timing = super::FindTiming::from_env();
    let out = super::library(state, "parallel_find_token", 5, &models, &timing, false);
    assert_eq!(out["state"], "ok", "{out}");
    assert_eq!(out["corpora"], 3);
    assert_eq!(out["results"].as_array().unwrap().len(), 3);
}

#[test]
fn daemon_find_rpc_executes_via_session_loop() {
    use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
    use std::io::BufReader;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("corpus.db");
    crate::app::open(&db, true).unwrap();
    let token = "a".repeat(64);
    let shared = crate::mcp::Shared::new(&db, None, Some(token.clone()));
    let endpoint = format!("footnote-find-rpc-{}-{}", std::process::id(), 1);
    #[cfg(windows)]
    let name = {
        use interprocess::local_socket::GenericNamespaced;
        endpoint.clone().to_ns_name::<GenericNamespaced>().unwrap()
    };
    #[cfg(not(windows))]
    let name = {
        use interprocess::local_socket::GenericFilePath;
        dir.path()
            .join(format!("{endpoint}.sock"))
            .to_fs_name::<GenericFilePath>()
            .unwrap()
    };
    let listener = ListenerOptions::new().name(name).create_sync().unwrap();
    let server = std::thread::spawn(move || {
        let stream = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let mut out = &stream;
        let _ = crate::mcp::session_loop(&mut reader, &mut out, &shared, true);
    });

    #[cfg(windows)]
    let client_name = {
        use interprocess::local_socket::GenericNamespaced;
        endpoint.to_ns_name::<GenericNamespaced>().unwrap()
    };
    #[cfg(not(windows))]
    let client_name = {
        use interprocess::local_socket::GenericFilePath;
        dir.path()
            .join(format!("{endpoint}.sock"))
            .to_fs_name::<GenericFilePath>()
            .unwrap()
    };
    let stream = Stream::connect(client_name).unwrap();
    let mut reader = BufReader::new(&stream);
    let mut writer = &stream;
    let args = serde_json::json!({"query": "zyxq_daemon_find_rpc_probe_99481", "limit": 3});
    let nonce = "2222222222222222222222222222222222222222222222222222222222222222";
    let res = crate::daemon::call_over_rw(
        &mut reader,
        &mut writer,
        &token,
        nonce,
        "footnote_find",
        &args,
    )
    .unwrap();
    assert_eq!(res["query"], "zyxq_daemon_find_rpc_probe_99481");
    assert_eq!(res["products"].as_array().unwrap().len(), 3);
    drop(stream);
    server.join().unwrap();
}

#[cfg(feature = "library")]
#[test]
fn concurrent_corpora_index_on_same_folder_name_does_not_collide() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let corpora = t.path().join("corpora");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&corpora).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            "[library]\ncorpora_dir = {:?}\n",
            corpora.to_string_lossy().as_ref()
        ),
    )
    .unwrap();

    let dir_a = t.path().join("a").join("docs");
    let dir_b = t.path().join("b").join("docs");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_a.join("a.md"), "# Alpha\nalpha content\n").unwrap();
    std::fs::write(dir_b.join("b.md"), "# Beta\nbeta content\n").unwrap();

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let run_one = |dir: std::path::PathBuf| {
        let s = state.clone();
        let b = barrier.clone();
        std::thread::spawn(move || {
            b.wait();
            super::corpora_index_with(&s, &dir, &[], 100, 64, false, true)
        })
    };
    let h1 = run_one(dir_a);
    let h2 = run_one(dir_b);
    let r1 = h1.join().unwrap().unwrap();
    let r2 = h2.join().unwrap().unwrap();
    assert_ne!(
        r1["db"], r2["db"],
        "two distinct */docs folders must not collide on the same db path"
    );
    let actual_corpora = std::path::PathBuf::from(r1["corpora_dir"].as_str().unwrap());
    let roots: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(actual_corpora.join(".roots.json")).unwrap())
            .unwrap();
    assert_eq!(roots.len(), 2, "both roots must be recorded: {roots:?}");
}

#[test]
fn lock_file_rejects_symlink_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    let link = tmp.path().join("link");
    #[cfg(windows)]
    let linked = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&real)
        .output()
        .is_ok_and(|o| o.status.success());
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real, &link).is_ok();
    assert!(linked, "must create symlink/junction for test");

    let lock_path = link.join("test.lock");
    let err = super::corpora::lock_file(&lock_path)
        .expect_err("lock_file must reject symlink/junction path");
    assert!(
        err.to_string().contains("link") || err.to_string().contains("junction"),
        "unexpected error: {err}"
    );
    #[cfg(windows)]
    let _ = std::fs::remove_dir(&link);
}

#[test]
fn find_rpc_params_passes_explicit_allow_live_fetch() {
    assert_eq!(
        super::find_rpc_params("serde", 5, false),
        serde_json::json!({"query": "serde", "limit": 5, "allow_live_fetch": false})
    );
    assert_eq!(
        super::find_rpc_params("serde", 3, true),
        serde_json::json!({"query": "serde", "limit": 3, "allow_live_fetch": true})
    );
}

#[test]
fn find_cli_parses_no_live_fetch_flag() {
    use clap::Parser;
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            let cli =
                crate::cli::Cli::try_parse_from(["footnote", "find", "--no-live-fetch", "--", "q"])
                    .unwrap();
            match cli.command {
                crate::cli::Action::Find {
                    query,
                    limit,
                    no_live_fetch,
                } => {
                    assert_eq!(query, "q");
                    assert_eq!(limit, 5);
                    assert!(no_live_fetch);
                }
                _ => panic!("unexpected command"),
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
