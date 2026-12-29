use super::analyzer::SubwordTokenizer;
use super::build::{WRITER_HEAP, WRITER_HEAP_MIN, staging_prefix, url_slug, writer_heap};
use super::lifecycle::{invalidate_with, swap_in_with};
use super::lock::acquire_in_proc_lock;
use super::search::IdFilter;
use super::*;
use std::collections::BTreeSet;
use tantivy::IndexWriter;
use tantivy::tokenizer::{TokenStream, Tokenizer};
/// Tokens of `text` with their byte offsets, in order, as the analyzer's tokenizer gives them.
fn subwords(text: &str) -> Vec<(String, usize, usize)> {
    let mut tokenizer = SubwordTokenizer::default();
    let mut stream = tokenizer.token_stream(text);
    let mut out = Vec::new();
    while stream.advance() {
        let t = stream.token();
        out.push((t.text.clone(), t.offset_from, t.offset_to));
    }
    out
}

fn db(dir: &Path) -> Connection {
    let c = Connection::open(dir.join("k.db")).unwrap();
    c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
    c
}

#[test]
fn plaintext_tail_is_visible_before_commit_and_idle_flushes() {
    let t = tempfile::tempdir().unwrap();
    let writer = db(t.path());
    let reader = Connection::open(t.path().join("k.db")).unwrap();
    assert_eq!(sync(&writer).unwrap(), Some(0));
    writer
        .execute(
            "INSERT INTO chunks(heading,text) VALUES ('', 'l’élève HTTPServer running')",
            [],
        )
        .unwrap();
    assert_eq!(maybe_sync(&writer).unwrap(), Some(0));
    for query in ["eleve", "http", "server", "runs"] {
        assert_eq!(top_ids(&reader, query, 10).unwrap().unwrap(), vec![1]);
    }
    assert!(
        ready_only(|| top_ids(&reader, "server", 10))
            .unwrap()
            .is_none()
    );
    let only = [1].into_iter().collect();
    let except = [1].into_iter().collect();
    assert_eq!(
        filtered_hits(&reader, "server", 10, Some(&only), None)
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    assert!(
        filtered_hits(&reader, "server", 10, None, Some(&except))
            .unwrap()
            .unwrap()
            .is_empty()
    );
    flush_idle_tails();
    assert_eq!(index_state(&reader).unwrap(), Some(IndexState::Built));
    assert_eq!(top_ids(&reader, "server", 10).unwrap().unwrap(), vec![1]);
}

#[test]
fn tail_threshold_and_top_k_before_after_sync() {
    let t = tempfile::tempdir().unwrap();
    let writer = db(t.path());
    let reader = Connection::open(t.path().join("k.db")).unwrap();
    assert_eq!(sync(&writer).unwrap(), Some(0));
    for text in [
        "nouveau terme rare rare",
        "nouveau terme",
        "autre nouveau terme",
    ] {
        writer
            .execute("INSERT INTO chunks(heading,text) VALUES ('', ?1)", [text])
            .unwrap();
    }
    assert_eq!(maybe_sync(&writer).unwrap(), Some(0));
    let before = top_ids(&reader, "nouveau", 2).unwrap().unwrap();
    sync(&writer).unwrap();
    assert_eq!(top_ids(&reader, "nouveau", 2).unwrap().unwrap(), before);
    let max = tail_flush_threshold();
    if max == 64 {
        for i in 0..64 {
            writer
                .execute(
                    "INSERT INTO chunks(heading,text) VALUES ('', ?1)",
                    [format!("threshold {i}")],
                )
                .unwrap();
        }
        assert_eq!(maybe_sync(&writer).unwrap(), Some(67));
    }
}

#[test]
fn zero_tail_threshold_uses_legacy_sync() {
    if std::env::var("FOOTNOTE_LEXICAL_TAIL_MAX").as_deref() != Ok("0") {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lexical::tests::zero_tail_threshold_uses_legacy_sync",
            ])
            .env("FOOTNOTE_LEXICAL_TAIL_MAX", "0")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    assert_eq!(sync(&c).unwrap(), Some(0));
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES ('', 'legacy immediate')",
        [],
    )
    .unwrap();
    assert_eq!(maybe_sync(&c).unwrap(), Some(1));
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
}

#[test]
#[ignore = "manual release write/read measurement"]
fn bench_tail_write_read() {
    let t = tempfile::tempdir().unwrap();
    let writer = db(t.path());
    let reader = Connection::open(t.path().join("k.db")).unwrap();
    sync(&writer).unwrap();
    let mut write = std::time::Duration::ZERO;
    let mut read = std::time::Duration::ZERO;
    for i in 0..32 {
        let start = std::time::Instant::now();
        writer
            .execute(
                "INSERT INTO chunks(heading,text) VALUES ('', ?1)",
                [format!("benchmark unique{i} common")],
            )
            .unwrap();
        maybe_sync(&writer).unwrap();
        write += start.elapsed();
        let start = std::time::Instant::now();
        assert_eq!(
            top_ids(&reader, &format!("unique{i}"), 5)
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        read += start.elapsed();
    }
    eprintln!(
        "write_total_ms={:.3} read_total_ms={:.3} iterations=32",
        write.as_secs_f64() * 1000.0,
        read.as_secs_f64() * 1000.0
    );
}
#[test]
fn subword_token_stream_gives_parts_then_joined_with_byte_offsets() {
    let t = |w: &str, a, b| (w.to_owned(), a, b);
    assert_eq!(subwords(""), vec![]);
    assert_eq!(subwords("__ _"), vec![]);
    assert_eq!(
        subwords("run_flags"),
        vec![t("run", 0, 3), t("flags", 4, 9), t("runflags", 0, 9)]
    );
    assert_eq!(
        subwords("é HTTPServer"),
        vec![
            t("é", 0, 2),
            t("HTTP", 3, 7),
            t("Server", 7, 13),
            t("HTTPServer", 3, 13)
        ]
    );
    assert_eq!(
        subwords("日本 ed25519 _a_B"),
        vec![
            t("日本", 0, 6),
            t("ed25519", 7, 14),
            t("a", 16, 17),
            t("B", 18, 19),
            t("aB", 15, 19)
        ]
    );
}
#[test]
fn identifiers_give_their_parts_and_the_parts_joined() {
    let words = |t: &str| subwords(t).into_iter().map(|w| w.0).collect::<Vec<_>>();
    assert_eq!(words("run_flags"), ["run", "flags", "runflags"]);
    assert_eq!(
        words("RunFlags RUN_FLAGS"),
        ["Run", "Flags", "RunFlags", "RUN", "FLAGS", "RUNFLAGS"]
    );
    assert_eq!(
        words("HTTPServer, ed25519 __init__ é"),
        ["HTTP", "Server", "HTTPServer", "ed25519", "init", "é"]
    );
    assert_eq!(subwords("a hashMap")[2], ("Map".to_owned(), 6, 9));
}
#[test]
fn an_identifier_matches_in_any_spelling() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    for (h, x) in [
        ("a", "struct RunFlags { quiet: bool }"),
        ("b", "run the flags parser"),
    ] {
        c.execute("INSERT INTO chunks(heading,text) VALUES(?1,?2)", [h, x])
            .unwrap();
    }
    assert_eq!(top_ids(&c, "run_flags", 5).unwrap().unwrap()[0], 1);
    assert_eq!(top_ids(&c, "runflags", 5).unwrap().unwrap(), vec![1]);
}
#[test]
fn ranks_by_bm25_stems_and_folds_accents() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    for (h, x) in [
        ("a", "running dogs bark loudly"),
        ("b", "the cat sleeps"),
        ("c", "élève rapide"),
    ] {
        c.execute("INSERT INTO chunks(heading,text) VALUES(?1,?2)", [h, x])
            .unwrap();
    }
    assert_eq!(top_ids(&c, "dog runs", 5).unwrap().unwrap(), vec![1]);
    assert_eq!(top_ids(&c, "eleve", 5).unwrap().unwrap(), vec![3]);
    assert!(top_ids(&c, "???", 5).unwrap().unwrap().is_empty());
}
#[test]
fn new_chunks_are_appended_without_a_rebuild() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('a','alpha beta')",
        [],
    )
    .unwrap();
    assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('b','alpha gamma gamma')",
        [],
    )
    .unwrap();
    let ids = top_ids(&c, "gamma", 5).unwrap().unwrap();
    assert_eq!(ids, vec![2]);
    assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap().len(), 2);
}
/// #361: equal BM25 scores order by chunk id, whatever segment layout the build gave the chunks. Each fresh index is built by
/// several writer threads, so `DocAddress` order differs between builds; the ranking must not.
#[test]
fn tied_scores_rank_by_chunk_id_in_every_build() {
    let want: Vec<i64> = (1..=40).collect();
    for _ in 0..4 {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        c.execute_batch("BEGIN").unwrap();
        for i in 0..6000 {
            c.execute(
                "INSERT INTO chunks(heading,text) VALUES('h',?1)",
                [format!("alpha beta gamma {}", i % 7)],
            )
            .unwrap();
        }
        c.execute_batch("COMMIT").unwrap();
        let got = top_ids(&c, "alpha beta", 40).unwrap().unwrap();
        assert_eq!(got, want);
    }
}
/// #421: inside `ready_only` a search never builds, extends or waits for the derived index; FTS5 answers instead.
#[test]
fn ready_only_searches_never_build_extend_or_wait() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    let dir = t.path().join("k.db.tantivy");
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
    assert!(!dir.exists(), "no index is built");
    sync(&c).unwrap();
    assert_eq!(
        ready_only(|| top_ids(&c, "alpha", 5)).unwrap(),
        Some(vec![1])
    );
    c.execute("INSERT INTO chunks(heading,text) VALUES('b','alpha')", [])
        .unwrap();
    assert!(
        ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none(),
        "an index behind its database is not extended"
    );
    assert!(matches!(
        read_built(&dir, None).unwrap(),
        MetaState::Ready(1)
    ));
    sync(&c).unwrap();
    // Another holder of the lock (a build in another process): the search answers at once, from FTS5.
    let (held, release) = (
        std::sync::mpsc::channel::<()>(),
        std::sync::mpsc::channel::<()>(),
    );
    let lock = lock_path_of(&dir);
    let holder = std::thread::spawn(move || {
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock)
            .unwrap();
        f.lock().unwrap();
        held.0.send(()).unwrap();
        release.1.recv().unwrap();
    });
    held.1.recv().unwrap();
    assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
    release.0.send(()).unwrap();
    holder.join().unwrap();
    let mut ids = ready_only(|| top_ids(&c, "alpha", 5)).unwrap().unwrap();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2], "the index is used once the lock is free");
    assert!(!is_ready_only(), "the mode ends with its scope");
}
/// #425: the listing probe reads every state without building, extending or creating anything.
#[test]
fn index_state_reads_without_building() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    let dir = t.path().join("k.db.tantivy");
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    // Only an index left at the `.part` name: still missing.
    fs::create_dir_all(t.path().join("k.db.part.tantivy")).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Missing));
    assert!(
        !dir.exists() && !lock_path_of(&dir).exists(),
        "nothing created"
    );
    // An interrupted build (no `footnote.json`): missing too.
    fs::create_dir_all(&dir).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Missing));
    fs::remove_dir_all(&dir).unwrap();
    sync(&c).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    c.execute("INSERT INTO chunks(heading,text) VALUES('b','beta')", [])
        .unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
    assert!(
        matches!(read_built(&dir, None).unwrap(), MetaState::Ready(1)),
        "not extended"
    );
    // Built by another analyzer: stale.
    fs::write(
        dir.join(META),
        r#"{"built_seq":2,"analyzer":"old","schema":1}"#,
    )
    .unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
    sync(&c).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    // A holder of the lock in another thread (or process): building, answered at once.
    let (held, release) = (
        std::sync::mpsc::channel::<()>(),
        std::sync::mpsc::channel::<()>(),
    );
    let lock = lock_path_of(&dir);
    let holder = std::thread::spawn(move || {
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock)
            .unwrap();
        f.lock().unwrap();
        held.0.send(()).unwrap();
        release.1.recv().unwrap();
    });
    held.1.recv().unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Building));
    release.0.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    // This process's own build: building.
    let gate = acquire_in_proc_lock(&dir).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Building));
    drop(gate);
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    let mem = Connection::open_in_memory().unwrap();
    assert_eq!(index_state(&mem).unwrap(), None, "in-memory: no index");
}
/// #1191: a corrupt `footnote.json` reports `IndexState::Unreadable` instead of `Missing`.
#[test]
fn corrupt_meta_reports_unreadable_index_state() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    let dir = t.path().join("k.db.tantivy");
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    sync(&c).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    fs::write(dir.join(META), b"{not json").unwrap();
    let state = index_state(&c).unwrap();
    assert_eq!(state, Some(IndexState::Unreadable));
    assert_eq!(state.unwrap().as_str(), "unreadable");
}
/// #425: an orphan index at the `.part` name goes only under its lock, and only while `<db>.part` is gone.
#[test]
fn orphans_are_removed_only_under_their_lock() {
    let t = tempfile::tempdir().unwrap();
    let part = t.path().join("k.db.part");
    let dir = t.path().join("k.db.part.tantivy");
    let lock = lock_path_of(&dir);
    assert!(!remove_orphan(&part).unwrap(), "nothing there");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("seg"), b"x").unwrap();
    fs::write(&part, b"").unwrap();
    assert!(
        !remove_orphan(&part).unwrap(),
        "a live `<db>.part` keeps its index"
    );
    assert!(dir.exists());
    fs::remove_file(&part).unwrap();
    // Another process holds the lock (a crawl moving its index): kept, lock file untouched.
    let (held, release) = (
        std::sync::mpsc::channel::<()>(),
        std::sync::mpsc::channel::<()>(),
    );
    let lock_for_holder = lock.clone();
    let holder = std::thread::spawn(move || {
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_for_holder)
            .unwrap();
        f.lock().unwrap();
        held.0.send(()).unwrap();
        release.1.recv().unwrap();
    });
    held.1.recv().unwrap();
    assert!(!remove_orphan(&part).unwrap(), "a held index is kept");
    assert!(dir.exists() && lock.exists());
    release.0.send(()).unwrap();
    holder.join().unwrap();
    assert!(remove_orphan(&part).unwrap());
    assert!(!dir.exists(), "index gone");
    assert!(!lock.exists(), "orphan lock gone");

    // A standalone orphan lock file without an index folder is also cleaned.
    fs::write(&lock, b"").unwrap();
    assert!(remove_orphan(&part).unwrap());
    assert!(!lock.exists(), "standalone orphan lock gone");
}
/// #422: a corpus built as `<db>.part` keeps its index after the rename, and an earlier version's index goes.
#[test]
fn a_moved_database_takes_its_index_along() {
    let t = tempfile::tempdir().unwrap();
    let (part, db_path) = (t.path().join("k.db.part"), t.path().join("k.db"));
    let old = PathBuf::from(format!("{}.tantivy", db_path.display()));
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("stale"), b"x").unwrap();
    {
        let c = Connection::open(&part).unwrap();
        c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);
             INSERT INTO chunks(heading,text) VALUES('a','alpha');")
            .unwrap();
        sync(&c).unwrap();
    }
    swap_in(&part, &db_path).unwrap();
    assert!(!part.exists() && db_path.is_file());
    assert!(!t.path().join("k.db.part.tantivy").exists());
    assert!(
        !lock_path_of(&t.path().join("k.db.part.tantivy")).exists(),
        "staging .part lock must be removed by swap_in"
    );
    assert!(!old.join("stale").exists(), "the earlier index is gone");
    let c = Connection::open(&db_path).unwrap();
    assert_eq!(
        ready_only(|| top_ids(&c, "alpha", 5)).unwrap(),
        Some(vec![1]),
        "the moved index is current and used"
    );
}
/// A database `n` chunks long holding `word`, with an identity (a crawl's `<db>.part`).
fn identified(path: &Path, word: &str, n: usize) -> Connection {
    let c = Connection::open(path).unwrap();
    c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
    for _ in 0..n {
        c.execute("INSERT INTO chunks(heading,text) VALUES('h',?1)", [word])
            .unwrap();
    }
    assign_identity(&c).unwrap();
    c
}
/// #286: a re-fetch interrupted between the database rename and the index move leaves the earlier index beside the new
/// database, whose chunk sequence it has already passed; the identity makes it stale, so no search returns its ids.
#[test]
fn an_index_of_another_database_is_never_used() {
    let t = tempfile::tempdir().unwrap();
    let (part, db_path) = (t.path().join("k.db.part"), t.path().join("k.db"));
    let old = identified(&db_path, "alpha", 3);
    sync(&old).unwrap();
    drop(old);
    drop(identified(&part, "beta", 2));
    fs::rename(&part, &db_path).unwrap(); // interrupted here: the move of the index never ran
    let c = Connection::open(&db_path).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
    assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![]));
    assert_eq!(top_ids(&c, "beta", 5).unwrap().unwrap().len(), 2);
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
}
/// #286: a swap whose earlier index cannot be removed (another process holds it) still succeeds and never serves it.
#[test]
fn a_swap_whose_earlier_index_cannot_go_still_never_serves_it() {
    let t = tempfile::tempdir().unwrap();
    let (part, db_path) = (t.path().join("k.db.part"), t.path().join("k.db"));
    let old = identified(&db_path, "alpha", 3);
    sync(&old).unwrap();
    drop(old);
    let new = identified(&part, "beta", 2);
    sync(&new).unwrap();
    drop(new);
    let refused = |_: &Path| Err(std::io::Error::other("held open"));
    swap_in_with(&part, &db_path, refused).unwrap();
    assert!(
        db_path.is_file() && !part.exists(),
        "the new database is in place"
    );
    let c = Connection::open(&db_path).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
    assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![]));
    assert_eq!(top_ids(&c, "beta", 5).unwrap().unwrap().len(), 2);
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
}
/// #286: when the database grows between the sequence check and the open, a `ready_only` search leaves the index as it is.
#[test]
fn ready_only_never_writes_to_an_index() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    let dir = t.path().join("k.db.tantivy");
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    sync(&c).unwrap();
    let meta = || fs::read(dir.join(META)).unwrap();
    let before = meta();
    c.execute("INSERT INTO chunks(heading,text) VALUES('b','beta')", [])
        .unwrap();
    assert!(
        ready_only(|| open_locked(&c, dir.clone(), None))
            .unwrap()
            .is_none()
    );
    assert_eq!(meta(), before, "footnote.json untouched");
    assert!(matches!(
        read_built(&dir, None).unwrap(),
        MetaState::Ready(1)
    ));
}
/// #286: a `.part.tantivy` folder with no `.part` beside it goes; one whose build still runs, one too new and any other
/// folder stay. Nothing leaves on a dry run.
#[test]
fn the_sweep_removes_only_orphaned_part_indexes() {
    let t = tempfile::tempdir().unwrap();
    let folder = |name: &str| {
        let d = t.path().join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("data"), vec![0u8; 100]).unwrap();
        d
    };
    let orphan = folder("a.db.part.tantivy");
    let running = folder("b.db.part.tantivy");
    fs::write(t.path().join("b.db.part"), b"").unwrap();
    let built = folder("c.db.tantivy");
    let zero = std::time::Duration::ZERO;
    assert_eq!(
        sweep_orphans(t.path(), std::time::Duration::from_secs(3600), false),
        (0, 0),
        "too new"
    );
    assert_eq!(sweep_orphans(t.path(), zero, true), (1, 100));
    assert!(orphan.exists(), "a dry run removes nothing");
    assert_eq!(sweep_orphans(t.path(), zero, false), (1, 100));
    assert!(!orphan.exists() && running.exists() && built.exists());
    assert_eq!(sweep_orphans(&t.path().join("none"), zero, false), (0, 0));
}
#[test]
fn in_memory_databases_have_no_derived_index() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT,text TEXT);",
    )
    .unwrap();
    assert!(top_ids(&c, "x", 5).unwrap().is_none());
}
#[test]
fn corrupt_metadata_fails_closed_with_diagnostic() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("corrupt_meta.db");
    let c = crate::store::open(&db_path, true).unwrap();
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
        [],
    )
    .unwrap();
    // Absent derived dir builds cleanly on first sync.
    assert!(sync(&c).unwrap().is_some());
    let dir = dir_of(&c).unwrap();
    assert!(dir.join(META).is_file());

    // Malformed footnote.json must fail closed, never silently wipe or fall back.
    fs::write(dir.join(META), b"{not valid json").unwrap();
    let err = top_hits(&c, "alpha", 5).unwrap_err().to_string();
    assert!(err.contains("corrupt derived lexical index"), "{err}");
    let search_err = crate::store::search(&c, "alpha", 5, &crate::records::Filters::default())
        .unwrap_err()
        .to_string();
    assert!(
        search_err.contains("corrupt derived lexical index"),
        "{search_err}"
    );
    // Directory was NOT silently deleted.
    assert!(dir.join(META).is_file());

    // Valid JSON missing integer built_seq must also fail closed.
    fs::write(dir.join(META), b"{}").unwrap();
    let err = top_hits(&c, "alpha", 5).unwrap_err().to_string();
    assert!(err.contains("missing integer built_seq"), "{err}");
}
#[test]
fn french_elisions_are_stripped_without_affecting_english_or_code() {
    let words = |t: &str| subwords(t).into_iter().map(|w| w.0).collect::<Vec<_>>();
    // All 13 French elision prefixes with ASCII and typographic apostrophes, mixed case, vowels and silent h
    assert_eq!(
        words(
            "l'école d'eau c'est j'ai m'aider n'est s'il t'en qu'est-ce \
             jusqu'au lorsqu'on puisqu'il quoiqu'il L'Homme D'HONNEUR l\u{2019}équation"
        ),
        [
            "école",
            "eau",
            "est",
            "ai",
            "aider",
            "est",
            "il",
            "en",
            "est",
            "ce",
            "au",
            "on",
            "il",
            "il",
            "Homme",
            "HONNEUR",
            "équation"
        ]
    );
    // English contractions and possessives stay untouched
    assert_eq!(
        words("don't isn't user's M's C's I'm I've it's Rust's"),
        [
            "don", "t", "isn", "t", "user", "s", "M", "s", "C", "s", "I", "m", "I", "ve", "it",
            "s", "Rust", "s"
        ]
    );
    // Standalone letters and scientific terms stay untouched
    assert_eq!(
        words("Vitamin C Vitamin D T cell B cell fn f(x) Option<T>"),
        [
            "Vitamin", "C", "Vitamin", "D", "T", "cell", "B", "cell", "fn", "f", "x", "Option", "T"
        ]
    );
    // Code identifiers (including compound names ending in a prefix letter before an apostrophe) stay untouched
    assert_eq!(
        words("l_value d_bus qu_len foo_l'a 'l'eau l' "),
        [
            "l", "value", "lvalue", "d", "bus", "dbus", "qu", "len", "qulen", "foo", "l", "fool",
            "a", "l", "eau", "l"
        ]
    );
}

#[test]
fn french_elision_query_ranks_relevant_doc_above_elision_noise() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    for (h, x) in [
        (
            "grammaire",
            "En grammaire française, l'antécédent est le mot repris par le pronom relatif.",
        ),
        (
            "journal",
            "J'aime lire, j'observe la pluie, j'écris souvent qu'on m'écoute d'ailleurs.",
        ),
        (
            "recette",
            "Chauffer le four et mélanger la farine avec les œufs.",
        ),
    ] {
        c.execute("INSERT INTO chunks(heading,text) VALUES(?1,?2)", [h, x])
            .unwrap();
    }
    let hits = top_ids(&c, "j'ai une question sur l'antécédent, merci d'avance", 5)
        .unwrap()
        .unwrap();
    assert_eq!(hits[0], 1, "expected grammaire doc first, got {hits:?}");
    // Neither elision prefix ("j", "d", "l") was indexed as a standalone token.
    assert!(top_ids(&c, "j", 5).unwrap().unwrap().is_empty());
}

#[test]
fn an_index_of_an_older_analyzer_is_rebuilt() {
    for old_analyzer in ["footnote_en", "footnote_subword"] {
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("old.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','struct RunFlags l''école')",
            [],
        )
        .unwrap();
        sync(&c).unwrap();
        let dir = dir_of(&c).unwrap();
        fs::write(
            dir.join(META),
            format!(r#"{{"built_seq":1,"analyzer":"{old_analyzer}","tantivy":"0.27"}}"#),
        )
        .unwrap();
        fs::write(dir.join("left-by-the-old-index"), b"").unwrap();
        assert_eq!(top_ids(&c, "run_flags", 5).unwrap().unwrap(), vec![1]);
        assert!(!dir.join("left-by-the-old-index").exists());
        assert!(
            fs::read_to_string(dir.join(META))
                .unwrap()
                .contains(ANALYZER)
        );
    }
}
/// #670: alternating between databases never re-opens an index; a current one is not reloaded; the 33rd evicts the oldest.
#[test]
fn many_indexes_stay_open_side_by_side_up_to_the_cache_size() {
    let t = tempfile::tempdir().unwrap();
    let count = MAX_OPEN + 1;
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(count);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let built = std::sync::Mutex::new(Vec::with_capacity(count));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    let c = crate::store::open(&t.path().join(format!("c{i}.db")), true).unwrap();
                    c.execute(
                        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
                        [],
                    )
                    .unwrap();
                    c.execute(
                        "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
                        [],
                    )
                    .unwrap();
                    sync(&c).unwrap();
                    built.lock().unwrap().push((i, c));
                }
            });
        }
    });
    let mut built = built.into_inner().unwrap();
    built.sort_by_key(|(i, _)| *i);
    let dbs: Vec<Connection> = built.into_iter().map(|(_, c)| c).collect();

    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let _cache = exclusive_cache();
    let hits = |c: &Connection| top_hits(c, "alpha", 5).unwrap().unwrap().len();
    unload();
    let start = opened();
    // Memory and a corpus, alternating: two opens in all, not one per query.
    for _ in 0..6 {
        assert_eq!((hits(&dbs[0]), hits(&dbs[1])), (1, 1));
    }
    assert_eq!(opened() - start, 2);
    // Every other database: all 33 searched, the least recently used (db 0) left the cache of 32.
    for c in &dbs {
        assert_eq!(hits(c), 1);
    }
    assert_eq!(opened() - start, 2 + MAX_OPEN as u64 - 1, "31 new ones");
    let full = opened();
    assert_eq!(hits(&dbs[1]), 1);
    assert_eq!(opened(), full, "still open");
    assert_eq!(hits(&dbs[0]), 1);
    assert_eq!(opened(), full + 1, "evicted, so opened again");
    // A chunk added since: re-opened once and found, then current again.
    dbs[2]
        .execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','2','alpha gamma')",
            [],
        )
        .unwrap();
    let before = opened();
    assert_eq!(hits(&dbs[2]), 2);
    assert_eq!(hits(&dbs[2]), 2);
    assert_eq!(opened() - before, 1);
    // The index folder gone from under a cached index: not trusted, so it is opened (and refused) rather than read.
    std::fs::remove_file(dir_of(&dbs[3]).unwrap().join("meta.json")).unwrap();
    assert!(top_hits(&dbs[3], "alpha", 5).is_err());
    assert!(unload() >= 1);
    assert_eq!(unload(), 0);
}
#[test]
fn corrupt_tantivy_segment_fails_closed_with_diagnostic() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("corrupt_seg.db");
    let c = crate::store::open(&db_path, true).unwrap();
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','gamma delta')",
        [],
    )
    .unwrap();
    sync(&c).unwrap();
    let dir = dir_of(&c).unwrap();
    // Keep footnote.json intact, corrupt Tantivy's own meta.json.
    fs::write(dir.join("meta.json"), b"corrupt tantivy metadata").unwrap();
    let err = top_hits(&c, "gamma", 5).unwrap_err().to_string();
    assert!(err.contains("corrupt derived lexical index"), "{err}");
    let search_err = crate::store::search(&c, "gamma", 5, &crate::records::Filters::default())
        .unwrap_err()
        .to_string();
    assert!(
        search_err.contains("corrupt derived lexical index"),
        "{search_err}"
    );
}
#[test]
fn url_slug_strips_scheme_host_extension_and_separators() {
    assert_eq!(
        url_slug("https://pydantic.dev/docs/validation/latest/concepts/config/"),
        "docs validation latest concepts config"
    );
    assert_eq!(
        url_slug("https://docs.python.org/3/library/concurrent.futures.html#executor-objects"),
        "3 library concurrent futures"
    );
    assert_eq!(url_slug("https://example.com/docs/index.html?q=1"), "docs");
    assert_eq!(url_slug("https://example.com/index.html"), "");
}
#[test]
fn url_slug_boost_ranks_matching_page_first_when_urls_json_present() {
    let t = tempfile::tempdir().unwrap();
    let pages = t.path().join("pages");
    fs::create_dir_all(&pages).unwrap();
    fs::write(
        pages.join("urls.json"),
        r#"{"1.md":"https://example.com/docs/errors/validation/","2.md":"https://example.com/docs/concepts/config/"}"#,
    )
    .unwrap();
    let c = crate::store::open(&t.path().join("docs.db"), true).unwrap();
    for (i, md) in [(1, "1.md"), (2, "2.md")] {
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,1,'indexed','utf8-v3')",
            rusqlite::params![pages.to_str().unwrap(), pages.join(md).to_str().unwrap(), format!("h{i}")],
        )
        .unwrap();
    }
    // Chunk 1 mentions the target term in prose; chunk 2 has the term in its URL slug.
    c.execute(
        "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'Errors','1','Forbid extra attributes triggers validation error config forbid extra')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(source_id,heading,line,text) VALUES(2,'Configuration','1','Settings can control extra attribute validation behavior')",
        [],
    )
    .unwrap();
    let hits = top_ids(&c, "config", 5).unwrap().unwrap();
    assert_eq!(
        hits[0], 2,
        "URL slug match should elevate chunk 2 to rank 1, got {hits:?}"
    );
}
#[test]
fn an_index_without_schema_version_is_rebuilt() {
    let t = tempfile::tempdir().unwrap();
    let c = crate::store::open(&t.path().join("v1.db"), true).unwrap();
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
        [],
    )
    .unwrap();
    sync(&c).unwrap();
    let dir = dir_of(&c).unwrap();
    fs::write(
        dir.join(META),
        format!(r#"{{"built_seq":1,"analyzer":"{ANALYZER}","tantivy":"0.27"}}"#),
    )
    .unwrap();
    fs::write(dir.join("stale-marker"), b"").unwrap();
    assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
    assert!(!dir.join("stale-marker").exists());
    assert!(
        fs::read_to_string(dir.join(META))
            .unwrap()
            .contains(&format!("\"schema\":{SCHEMA_VERSION}"))
    );
}

#[test]
fn interrupted_initial_build_with_orphan_meta_json_recovers_cleanly() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("interrupted.db");
    let c = db(t.path());
    // `db()` uses `k.db`, so build directly on `c` whose dir is `k.db.tantivy`, and also check unrelated sibling preservation.
    drop(c);
    let _ = fs::remove_file(t.path().join("k.db"));
    let c = Connection::open(&db_path).unwrap();
    c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h','alpha interrupted beta')",
        [],
    )
    .unwrap();

    let dir = dir_of(&c).unwrap();
    let (schema, _, _, _) = schema();
    fs::create_dir_all(&dir).unwrap();
    Index::create_in_dir(&dir, schema).unwrap();
    fs::write(dir.join("partial.seg"), b"orphaned").unwrap();
    assert!(dir.join("meta.json").is_file());
    assert!(!dir.join(META).exists());

    // Leftover staging directory from an earlier killed build + an unrelated file in the parent folder.
    let mut stale_staging_name = staging_prefix(&dir);
    stale_staging_name.push("999999-0");
    let stale_staging = t.path().join(stale_staging_name);
    fs::create_dir_all(&stale_staging).unwrap();
    fs::write(stale_staging.join("meta.json"), b"partial").unwrap();
    let unrelated = t.path().join("other.db.tantivy.tmp-1-0");
    fs::create_dir_all(&unrelated).unwrap();

    assert_eq!(sync(&c).unwrap(), Some(1));
    assert_eq!(top_ids(&c, "interrupted", 5).unwrap().unwrap(), vec![1]);
    assert!(dir.join(META).is_file());
    assert!(!dir.join("partial.seg").exists());
    assert!(!stale_staging.exists());
    assert!(unrelated.is_dir(), "unrelated sibling dir must stay intact");

    // An empty `.tantivy` directory with neither `meta.json` nor `footnote.json` also recovers cleanly.
    let c2 = Connection::open(t.path().join("empty_dir.db")).unwrap();
    c2.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
    c2.execute(
        "INSERT INTO chunks(heading,text) VALUES('h','orphan empty directory')",
        [],
    )
    .unwrap();
    let dir2 = dir_of(&c2).unwrap();
    fs::create_dir_all(&dir2).unwrap();
    assert_eq!(top_ids(&c2, "orphan", 5).unwrap().unwrap(), vec![1]);
}

#[test]
fn incomplete_dir_with_active_writer_lock_fails_without_clobbering_then_recovers() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h','locked incomplete alpha')",
        [],
    )
    .unwrap();
    let dir = dir_of(&c).unwrap();
    let (schema, _, _, _) = schema();
    fs::create_dir_all(&dir).unwrap();
    let index = Index::create_in_dir(&dir, schema).unwrap();
    let writer: IndexWriter = index.writer(15_000_000).unwrap();

    let err = sync(&c).unwrap_err().to_string();
    assert!(err.contains("locked"), "{err}");
    assert!(dir.join("meta.json").is_file());

    drop(writer);
    drop(index);
    assert!(dir.join(".tantivy-writer.lock").exists());
    assert_eq!(sync(&c).unwrap(), Some(1));
    assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
}

#[test]
fn write_built_is_atomic_under_concurrent_readers() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("atomic.db.tantivy");
    fs::create_dir_all(&dir).unwrap();
    write_built(&dir, 0, None).unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let dir = dir.clone();
        let stop = stop.clone();
        let barrier = barrier.clone();
        readers.push(std::thread::spawn(move || {
            barrier.wait();
            let mut prev = 0;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                match read_built(&dir, None).unwrap() {
                    MetaState::Ready(seq) => {
                        assert!(seq >= prev && seq <= 200, "unexpected seq {seq} < {prev}");
                        prev = seq;
                    }
                    other => panic!(
                        "unexpected state during atomic write: {:?}",
                        std::mem::discriminant(&other)
                    ),
                }
            }
        }));
    }

    barrier.wait();
    for seq in 1..=200 {
        write_built(&dir, seq, None).unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    for r in readers {
        r.join().unwrap();
    }
    assert!(matches!(
        read_built(&dir, None).unwrap(),
        MetaState::Ready(200)
    ));
    for entry in fs::read_dir(&dir).unwrap().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        assert!(!name.ends_with(".tmp"), "leftover temp file: {name}");
    }
}

#[test]
fn crash_between_commit_and_metadata_write_never_duplicates_chunks() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h1','alpha common')",
        [],
    )
    .unwrap();
    assert_eq!(sync(&c).unwrap(), Some(1));

    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h2','beta uniquecrash')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h3','gamma uniquecrash')",
        [],
    )
    .unwrap();
    assert_eq!(sync(&c).unwrap(), Some(3));

    // Simulate crash right after Tantivy `commit()` (payload built_seq=3) before `write_built()`.
    let dir = dir_of(&c).unwrap();
    write_built(&dir, 1, None).unwrap();
    unload();

    assert_eq!(sync(&c).unwrap(), Some(3));
    assert!(matches!(
        read_built(&dir, None).unwrap(),
        MetaState::Ready(3)
    ));
    let raw_index = Index::open_in_dir(&dir).unwrap();
    let raw_reader = raw_index.reader().unwrap();
    assert_eq!(raw_reader.searcher().num_docs(), 3);
    drop(raw_reader);
    drop(raw_index);

    // Simulate crash at seq=3 with lagging footnote.json=1, then insert chunk 4 before recovery.
    write_built(&dir, 1, None).unwrap();
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h4','delta uniquecrash')",
        [],
    )
    .unwrap();
    unload();

    let hits = top_hits(&c, "uniquecrash", 10).unwrap().unwrap();
    let ids: std::collections::BTreeSet<i64> = hits.iter().map(|(id, _)| *id).collect();
    assert_eq!(hits.len(), 3, "duplicate hits returned: {hits:?}");
    assert_eq!(ids, BTreeSet::from([2, 3, 4]));
    assert!(matches!(
        read_built(&dir, None).unwrap(),
        MetaState::Ready(4)
    ));

    let raw_index = Index::open_in_dir(&dir).unwrap();
    let raw_reader = raw_index.reader().unwrap();
    assert_eq!(raw_reader.searcher().num_docs(), 4);
}

#[test]
fn concurrent_sync_search_and_incremental_updates_succeed_without_duplicates() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("concurrent.db");
    let c = Connection::open(&db_path).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
    for i in 0..20 {
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
            [format!("h{i}"), format!("sharedtoken item_{i}")],
        )
        .unwrap();
    }
    unload();

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
    let mut handles = Vec::new();
    for tid in 0..6 {
        let db_path = db_path.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let conn = Connection::open(&db_path).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            barrier.wait();
            if tid == 3 {
                for i in 20..40 {
                    conn.execute(
                        "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
                        [format!("h{i}"), format!("sharedtoken item_{i}")],
                    )
                    .unwrap();
                    if i % 4 == 0 {
                        sync(&conn).unwrap();
                    }
                }
                sync(&conn).unwrap();
            } else if tid < 3 {
                for _ in 0..12 {
                    sync(&conn).unwrap();
                    let ids = top_ids(&conn, "sharedtoken", 100).unwrap().unwrap();
                    assert!(ids.len() >= 20, "expected >=20 hits, got {}", ids.len());
                }
            } else {
                for r in 0..12 {
                    if r % 3 == 0 {
                        unload();
                    }
                    let ids = top_ids(&conn, "sharedtoken", 100).unwrap().unwrap();
                    let unique: BTreeSet<i64> = ids.iter().copied().collect();
                    assert_eq!(ids.len(), unique.len(), "duplicate hit ids: {ids:?}");
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(sync(&c).unwrap(), Some(40));
    let ids = top_ids(&c, "sharedtoken", 100).unwrap().unwrap();
    assert_eq!(ids.len(), 40);
    let unique: BTreeSet<i64> = ids.iter().copied().collect();
    assert_eq!(unique.len(), 40);

    let dir = dir_of(&c).unwrap();
    let raw_index = Index::open_in_dir(&dir).unwrap();
    let raw_reader = raw_index.reader().unwrap();
    assert_eq!(raw_reader.searcher().num_docs(), 40);
}

#[test]
fn concurrent_stale_rebuilds_converge_without_errors_or_duplicates() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("stale_concurrent.db");
    let c = Connection::open(&db_path).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
    for i in 0..10 {
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
            [format!("h{i}"), format!("staletoken doc_{i}")],
        )
        .unwrap();
    }
    sync(&c).unwrap();
    let dir = dir_of(&c).unwrap();
    fs::write(
        dir.join(META),
        r#"{"built_seq":10,"analyzer":"footnote_subword","tantivy":"0.27"}"#,
    )
    .unwrap();
    fs::write(dir.join("stale-marker"), b"old").unwrap();
    unload();

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
    let mut handles = Vec::new();
    for tid in 0..6 {
        let db_path = db_path.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let conn = Connection::open(&db_path).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            barrier.wait();
            if tid % 2 == 0 {
                assert_eq!(sync(&conn).unwrap(), Some(10));
            } else {
                let ids = top_ids(&conn, "staletoken", 20).unwrap().unwrap();
                assert_eq!(ids.len(), 10);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert!(!dir.join("stale-marker").exists());
    assert!(
        fs::read_to_string(dir.join(META))
            .unwrap()
            .contains(ANALYZER)
    );
    assert!(
        fs::read_to_string(dir.join(META))
            .unwrap()
            .contains(&format!("\"schema\":{SCHEMA_VERSION}"))
    );
    let raw_index = Index::open_in_dir(&dir).unwrap();
    let raw_reader = raw_index.reader().unwrap();
    assert_eq!(raw_reader.searcher().num_docs(), 10);
}

#[test]
fn fast_field_id_lookup_matches_filtered_and_unfiltered_multi_segment_hits() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    for i in 1..=6 {
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
            [format!("H{i}"), format!("fastfield shared keyword doc {i}")],
        )
        .unwrap();
        // Separate sync per chunk creates multiple Tantivy segments.
        sync(&c).unwrap();
    }
    let all = top_hits(&c, "fastfield", 10).unwrap().unwrap();
    let all_ids: BTreeSet<i64> = all.iter().map(|(id, _)| *id).collect();
    assert_eq!(all_ids, BTreeSet::from([1, 2, 3, 4, 5, 6]));

    let only: std::collections::HashSet<i64> = [2, 4, 6].into_iter().collect();
    let filtered = filtered_hits(&c, "fastfield", 10, Some(&only), None)
        .unwrap()
        .unwrap();
    let filtered_ids: BTreeSet<i64> = filtered.iter().map(|(id, _)| *id).collect();
    assert_eq!(filtered_ids, BTreeSet::from([2, 4, 6]));
}
#[test]
fn writer_heap_scales_with_the_batch_between_tantivys_floor_and_the_bulk_heap() {
    assert_eq!(writer_heap(0), WRITER_HEAP_MIN);
    assert_eq!(writer_heap(1), WRITER_HEAP_MIN);
    assert!(writer_heap(2_000) > WRITER_HEAP_MIN && writer_heap(2_000) < WRITER_HEAP);
    assert_eq!(writer_heap(1_000_000), WRITER_HEAP);
    assert_eq!(writer_heap(u64::MAX), WRITER_HEAP);
    let sizes: Vec<usize> = (0..40_000).step_by(997).map(writer_heap).collect();
    assert!(sizes.windows(2).all(|w| w[0] <= w[1]), "monotonic");
    // Tantivy accepts the floor for a one-chunk writer.
    let (schema, ..) = schema();
    let index = Index::create_in_ram(schema);
    let _w: IndexWriter = index.writer(writer_heap(1)).unwrap();
}
#[test]
fn id_filter_matches_set_membership_dense_sparse_and_negative() {
    let cases: Vec<Vec<i64>> = vec![
        vec![],
        vec![0],
        vec![1, 2, 3, 63, 64, 65, 127, 128],
        vec![5, 10_000_000],
        vec![-3, 4, 9],
        (1..500).step_by(3).collect(),
    ];
    for ids in cases {
        let set: std::collections::HashSet<i64> = ids.iter().copied().collect();
        let f = IdFilter::new(&set);
        for probe in (0_i64..10_000_100).step_by(7).chain(ids.iter().copied()) {
            if probe >= 0 {
                assert_eq!(
                    f.contains(probe as u64),
                    set.contains(&probe),
                    "{ids:?} {probe}"
                );
            }
        }
        assert!(!f.contains(u64::MAX));
    }
    let dense: std::collections::HashSet<i64> = [1, 2, 3].into();
    let sparse: std::collections::HashSet<i64> = [5, 10_000_000].into();
    assert!(matches!(IdFilter::new(&dense), IdFilter::Bits(_)));
    assert!(matches!(IdFilter::new(&sparse), IdFilter::Sorted(_)));
}
#[test]
fn filtered_hits_equal_the_unfiltered_hits_restricted_to_the_set() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    for i in 1..=40 {
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
            [
                format!("H{i}"),
                format!("{}filler {i}", "refkey ".repeat(i % 5)),
            ],
        )
        .unwrap();
    }
    sync(&c).unwrap();
    let all = filtered_hits(&c, "refkey", 100, None, None)
        .unwrap()
        .unwrap();
    let first = all.first().unwrap().0;
    let except = [first].into_iter().collect();
    let actual = filtered_hits(&c, "refkey", 1, None, Some(&except))
        .unwrap()
        .unwrap();
    assert_eq!(actual, all[1..2]);

    assert!(all.len() > 20);
    for only in [
        (1..=40)
            .filter(|i| i % 3 == 0)
            .collect::<std::collections::HashSet<i64>>(),
        [2, 39, 1000].into_iter().collect(),
    ] {
        let want: Vec<(i64, f32)> = all
            .iter()
            .copied()
            .filter(|(id, _)| only.contains(id))
            .collect();
        let got = filtered_hits(&c, "refkey", 100, Some(&only), None)
            .unwrap()
            .unwrap();
        assert_eq!(got, want);
    }
}
#[test]
fn an_index_of_the_previous_schema_is_rebuilt() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    sync(&c).unwrap();
    let dir = t.path().join("k.db.tantivy");
    let meta = fs::read_to_string(dir.join(META)).unwrap();
    let now = format!("\"schema\":{SCHEMA_VERSION}");
    let prev = format!("\"schema\":{}", SCHEMA_VERSION - 1);
    assert!(meta.contains(&now), "{meta}");
    fs::write(dir.join(META), meta.replace(&now, &prev)).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
    sync(&c).unwrap();
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
}

#[test]
fn swap_in_removes_stale_wal_and_shm_sidecars() {
    let t = tempfile::tempdir().unwrap();
    let from = t.path().join("k.db.part");
    let to = t.path().join("k.db");
    fs::write(&from, b"new").unwrap();
    fs::write(&to, b"old").unwrap();
    for p in [
        format!("{}-shm", to.display()),
        format!("{}-shm", from.display()),
    ] {
        fs::write(p, b"stale").unwrap();
    }
    fs::write(format!("{}-wal", to.display()), b"").unwrap();
    fs::write(format!("{}-wal", from.display()), b"").unwrap();
    swap_in(&from, &to).unwrap();
    assert!(!from.exists());
    assert_eq!(fs::read(&to).unwrap(), b"new");
    for p in [
        format!("{}-wal", to.display()),
        format!("{}-shm", to.display()),
        format!("{}-wal", from.display()),
        format!("{}-shm", from.display()),
    ] {
        assert!(!Path::new(&p).exists(), "stale sidecar remains: {p}");
    }
}

#[test]
fn swap_in_refuses_non_empty_destination_wal_and_preserves_state() {
    let t = tempfile::tempdir().unwrap();
    let from = t.path().join("k.db.part");
    let to = t.path().join("k.db");
    let to_wal = t.path().join("k.db-wal");
    let to_shm = t.path().join("k.db-shm");
    let dst_idx = t.path().join("k.db.tantivy");
    fs::write(&from, b"new").unwrap();
    fs::write(&to, b"old").unwrap();
    fs::write(&to_wal, b"committed-frames").unwrap();
    fs::write(&to_shm, b"shm-state").unwrap();
    fs::create_dir_all(&dst_idx).unwrap();
    fs::write(dst_idx.join("meta.json"), b"{}").unwrap();

    let err = swap_in(&from, &to).unwrap_err().to_string();
    assert!(
        err.contains("destination WAL is not empty"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&from).unwrap(), b"new");
    assert_eq!(fs::read(&to).unwrap(), b"old");
    assert_eq!(fs::read(&to_wal).unwrap(), b"committed-frames");
    assert_eq!(fs::read(&to_shm).unwrap(), b"shm-state");
    assert!(dst_idx.join("meta.json").exists());
}

#[test]
fn swap_in_keeps_destination_sidecars_on_failed_rename() {
    let t = tempfile::tempdir().unwrap();
    let from = t.path().join("missing.db.part");
    let to = t.path().join("k.db");
    let to_wal = t.path().join("k.db-wal");
    let to_shm = t.path().join("k.db-shm");
    fs::write(&to, b"old").unwrap();
    fs::write(&to_wal, b"").unwrap();
    fs::write(&to_shm, b"shm-state").unwrap();

    assert!(swap_in(&from, &to).is_err());
    assert_eq!(fs::read(&to).unwrap(), b"old");
    assert!(to_wal.exists());
    assert_eq!(fs::read(&to_shm).unwrap(), b"shm-state");
}

#[test]
fn swap_in_ignores_post_rename_cleanup_failure() {
    let t = tempfile::tempdir().unwrap();
    let from = t.path().join("k.db.part");
    let to = t.path().join("k.db");
    let from_shm = t.path().join("k.db.part-shm");
    fs::write(&from, b"new").unwrap();
    fs::write(&to, b"old").unwrap();
    // A directory at `<from>-shm` causes `fs::remove_file` to fail post-rename; swap must still succeed.
    fs::create_dir_all(&from_shm).unwrap();

    swap_in(&from, &to).unwrap();
    assert!(!from.exists());
    assert_eq!(fs::read(&to).unwrap(), b"new");
    assert!(from_shm.is_dir());
}

#[test]
fn external_swap_with_equal_seq_and_different_db_id_does_not_alias_cache() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("k.db");
    let part_path = t.path().join("k.db.part");
    {
        let c1 = db(t.path());
        c1.pragma_update(None, "application_id", 111_i64).unwrap();
        c1.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
            .unwrap();
        sync(&c1).unwrap();
        let hits = filtered_hits(&c1, "alpha", 5, None, None).unwrap().unwrap();
        assert_eq!(hits.len(), 1);
    }
    {
        let c2 = Connection::open(&part_path).unwrap();
        c2.pragma_update(None, "application_id", 222_i64).unwrap();
        c2.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT, heading TEXT, text TEXT);",
        )
        .unwrap();
        c2.execute("INSERT INTO chunks(heading,text) VALUES('b','beta')", [])
            .unwrap();
    }
    // Replace only the SQLite DB without evicting OPEN so cached Open has seq=1 and db_id=Some(111).
    fs::remove_file(&db_path).unwrap();
    fs::rename(&part_path, &db_path).unwrap();
    let c3 = Connection::open(&db_path).unwrap();
    let beta_hits = filtered_hits(&c3, "beta", 5, None, None).unwrap().unwrap();
    assert_eq!(beta_hits.len(), 1, "expected hit from swapped-in DB");
    let alpha_hits = filtered_hits(&c3, "alpha", 5, None, None).unwrap().unwrap();
    assert!(alpha_hits.is_empty(), "stale cached reader aliased new DB");
}

#[test]
fn lockless_open_retries_missing_dir_and_keeps_failing_closed_on_corruption() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    c.pragma_update(None, "application_id", 333_i64).unwrap();
    c.execute("INSERT INTO chunks(heading,text) VALUES('g','gamma')", [])
        .unwrap();
    sync(&c).unwrap();
    let dir = t.path().join("k.db.tantivy");
    let seq = sequence(&c).unwrap();
    let db_id = db_identity(&c).unwrap();

    evict_cached(&dir, &None);
    fs::remove_dir_all(&dir).unwrap();
    assert!(
        open_with_state(
            &c,
            dir.clone(),
            None,
            seq,
            OpenMode::Unlocked {
                db_id,
                state: MetaState::Ready(seq),
            },
        )
        .is_err(),
        "unlocked open with prechecked Ready state should fail when dir vanished"
    );
    let hits = filtered_hits(&c, "gamma", 5, None, None).unwrap().unwrap();
    assert_eq!(hits.len(), 1);

    // Genuine corruption still fails closed after acquiring DirLock on retry.
    evict_cached(&dir, &None);
    fs::write(dir.join("meta.json"), b"not-valid-tantivy-json").unwrap();
    let err = filtered_hits(&c, "gamma", 5, None, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("corrupt derived lexical index"), "{err}");
}

#[cfg(windows)]
#[test]
fn locked_segment_preserves_stale_marker_across_cleanup_retries() {
    use std::os::windows::fs::OpenOptionsExt;
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("k.db");
    let c = crate::store::open(&db_path, true).unwrap();
    c.execute_batch(
        "INSERT INTO sources VALUES(1,'memory','memory:1','hash',1,'indexed','memory')",
    )
    .unwrap();
    crate::store::add_chunk(&c, 1, "alpha", None, 1, "beta", "").unwrap();
    sync(&c).unwrap();
    let dir = t.path().join("k.db.tantivy");
    let held = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(dir.join("zzz.segment"))
        .unwrap();
    invalidate(&db_path).unwrap();
    for _ in 0..2 {
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
        let out = crate::store::search(&c, "beta", 1, &Default::default()).unwrap();
        assert_eq!(out["mode"], "lexical_fts5");
        assert_eq!(out["results"][0]["id"], 1);
    }
    drop(held);
    assert_eq!(top_ids(&c, "beta", 1).unwrap(), Some(vec![1]));
}

#[test]
fn invalidate_marks_stale_even_when_dir_is_held_open() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("k.db");
    let c = db(t.path());
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('alpha-project','unique payload')",
        [],
    )
    .unwrap();
    sync(&c).unwrap();
    assert_eq!(top_ids(&c, "alpha-project", 5).unwrap().unwrap().len(), 1);

    let dir = t.path().join("k.db.tantivy");
    invalidate_with(&db_path, |_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "sharing violation",
        ))
    })
    .unwrap();
    assert!(dir.is_dir(), "simulated open handle kept directory");
    assert!(
        lock_path_of(&dir).exists(),
        "live DB lock must stay intact on invalidate"
    );
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
    assert!(
        ready_only(|| top_ids(&c, "alpha-project", 5))
            .unwrap()
            .is_none(),
        "stale index must never be served read-only"
    );

    // Once the heading updates in SQLite and handles release, search rebuilds cleanly.
    c.execute("UPDATE chunks SET heading='beta-repo' WHERE id=1", [])
        .unwrap();
    assert!(top_ids(&c, "alpha-project", 5).unwrap().unwrap().is_empty());
    assert_eq!(top_ids(&c, "beta-repo", 5).unwrap().unwrap().len(), 1);
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
}

#[cfg(feature = "encryption")]
#[test]
fn encrypted_lexical_sync_and_search_incrementally_without_duplication() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("enc_lex.db");
    let dir = PathBuf::from(format!("{}.tantivy", db_path.display()));
    let key = [0x22u8; 32];
    let c = crate::store::open_encrypted(&db_path, true, &key).unwrap();
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c, 1, "H1", None, 1, "alpha encrypted chunk", "").unwrap();

    let opened_before = OPENED.with(|n| n.get());
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));
    assert_eq!(OPENED.with(|n| n.get()) - opened_before, 1);

    // Add chunk 2, sync, add chunk 3, sync, then search.
    crate::store::add_chunk(&c, 1, "H2", None, 2, "beta encrypted chunk", "").unwrap();
    let s2 = maybe_sync(&c).unwrap();
    assert_eq!(s2, Some(2));
    flush_idle_tails();
    assert!(!dir.exists(), "encrypted indexes must remain in RAM");
    crate::store::add_chunk(&c, 1, "H3", None, 3, "gamma encrypted chunk", "").unwrap();
    let s3 = sync(&c).unwrap();
    assert_eq!(s3, Some(3));

    let salt = cipher_salt(&c).unwrap();
    let cached = find_cached(&dir, &salt, None).expect("cached encrypted Open");
    assert_eq!(cached.built_seq, 3, "sync must advance OPEN built_seq");
    assert_eq!(
        cached.reader.searcher().num_docs(),
        3,
        "incremental sync must not duplicate earlier chunks"
    );
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));
    assert_eq!(top_ids(&c, "gamma", 5).unwrap(), Some(vec![3]));
}

#[test]
fn unencrypted_search_reloads_cached_reader_on_growth() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    let dir = t.path().join("k.db.tantivy");
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));
    let db_id = db_identity(&c).unwrap();
    let first_reader = find_cached(&dir, &None, db_id).unwrap().reader.clone();

    c.execute("INSERT INTO chunks(heading,text) VALUES('b','beta')", [])
        .unwrap();
    assert_eq!(top_ids(&c, "beta", 5).unwrap(), Some(vec![2]));
    let second_reader = find_cached(&dir, &None, db_id).unwrap().reader.clone();
    assert_eq!(second_reader.searcher().num_docs(), 1);
    assert_eq!(sync(&c).unwrap(), Some(2));
    assert_eq!(
        first_reader.searcher().num_docs(),
        2,
        "existing cached IndexReader must be reloaded instead of evicted before open_with_state"
    );
    assert_eq!(second_reader.searcher().num_docs(), 2);
}

#[test]
fn take_current_cached_evicts_when_meta_stamp_changes() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("k.db");
    let dir = PathBuf::from(format!("{}.tantivy", db_path.display()));
    let c = db(t.path());
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));
    let db_id = db_identity(&c).unwrap();
    let cell = OPEN.get_or_init(|| Mutex::new(Vec::new()));
    assert!(
        take_current_cached(cell, &dir, &None, 1, db_id)
            .unwrap()
            .is_some()
    );

    // Simulate metadata rewrite at the same built_seq (e.g. rescope/rebuild) with a distinct mtime/size.
    std::thread::sleep(std::time::Duration::from_millis(25));
    let payload = serde_json::json!({
        "built_seq": 1,
        "db_id": db_id,
        "analyzer": ANALYZER,
        "schema": SCHEMA_VERSION,
        "tantivy": "0.27",
        "rescope": "changed"
    })
    .to_string();
    fs::write(dir.join(META), &payload).unwrap();
    assert!(
        take_current_cached(cell, &dir, &None, 1, db_id)
            .unwrap()
            .is_none(),
        "take_current_cached must evict when meta_stamp changed even if built_seq >= seq"
    );
}

#[test]
fn unlocked_open_does_not_capture_stale_meta_stamp() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("k.db.tantivy");
    let c = db(t.path());
    c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
        .unwrap();
    sync(&c).unwrap();
    let db_id = db_identity(&c).unwrap();
    let stale_state = read_built_with(&dir, leaf_no_link, db_id).unwrap();
    assert!(matches!(stale_state, MetaState::Ready(1)));

    // Simulate concurrent mark_stale before Unlocked open_with_state finishes.
    filesystem::mark_stale(&dir).unwrap();
    let res = open_with_state(
        &c,
        dir.clone(),
        None,
        1,
        OpenMode::Unlocked {
            db_id,
            state: stale_state,
        },
    );
    assert!(
        !matches!(res, Ok(Some(_))),
        "Unlocked open_with_state must not return Ok(Some) with stale meta_stamp"
    );
}

#[test]
fn zero_chunk_append_skips_writer_and_advances_metadata() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    let dir = t.path().join("k.db.tantivy");

    // Empty initial build (0 chunks) skips opening an IndexWriter (payload remains None).
    assert_eq!(sync(&c).unwrap(), Some(0));
    assert!(matches!(
        read_built(&dir, None).unwrap(),
        MetaState::Ready(0)
    ));
    let initial_metas = Index::open_in_dir(&dir).unwrap().load_metas().unwrap();
    assert!(initial_metas.payload.is_none());
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![]));

    // Insert chunk 1 and sync -> commits payload built_seq=1.
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h1','alpha one')",
        [],
    )
    .unwrap();
    assert_eq!(sync(&c).unwrap(), Some(1));
    let metas_after_one = Index::open_in_dir(&dir).unwrap().load_metas().unwrap();
    assert_eq!(payload_seq(&metas_after_one, &dir).unwrap(), Some(1));
    let opstamp_after_one = metas_after_one.opstamp;

    // Advance sqlite_sequence to 2 without leaving any chunk row with id=2 (rolled back / deleted).
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h2','deleted row')",
        [],
    )
    .unwrap();
    c.execute("DELETE FROM chunks WHERE id = 2", []).unwrap();
    assert_eq!(sequence(&c).unwrap(), 2);

    // Sync advances footnote.json to 2 without opening a writer or bumping Tantivy's opstamp/payload.
    assert_eq!(sync(&c).unwrap(), Some(2));
    assert!(matches!(
        read_built(&dir, None).unwrap(),
        MetaState::Ready(2)
    ));
    let metas_after_zero = Index::open_in_dir(&dir).unwrap().load_metas().unwrap();
    assert_eq!(payload_seq(&metas_after_zero, &dir).unwrap(), Some(1));
    assert_eq!(metas_after_zero.opstamp, opstamp_after_one);
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));
}

#[test]
fn unencrypted_sync_reuses_cached_reader_and_reloads_on_meta_change() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let _cache = exclusive_cache();
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    let dir = t.path().join("k.db.tantivy");
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h1','alpha one')",
        [],
    )
    .unwrap();
    unload();
    let start = opened();

    // First sync builds and populates OPEN cache.
    assert_eq!(sync(&c).unwrap(), Some(1));
    assert_eq!(opened() - start, 1);
    let db_id = db_identity(&c).unwrap();
    let first_reader = find_cached(&dir, &None, db_id)
        .expect("unencrypted sync must insert reader into OPEN cache")
        .reader
        .clone();

    // No-op sync and subsequent search both hit the cached reader with 0 disk opens.
    assert_eq!(sync(&c).unwrap(), Some(1));
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));
    assert_eq!(opened() - start, 1);

    // Simulate another process incrementally appending chunk 2 and updating footnote.json on disk
    // while our OPEN cache still holds built_seq=1 and the old meta_stamp.
    c.execute(
        "INSERT INTO chunks(heading,text) VALUES('h2','beta two')",
        [],
    )
    .unwrap();
    let ext_index = Index::open_in_dir(&dir).unwrap();
    ext_index.tokenizers().register(ANALYZER, analyzer());
    let (_, id, body, url) = schema();
    let fields = SchemaFields { id, body, url };
    index_chunks_and_commit(&c, &ext_index, fields, 1, 2, Some(false)).unwrap();
    write_built(&dir, 2, db_id).unwrap();
    drop(ext_index);

    // Search detects meta_stamp change with Ready(2) > cached.built_seq(1) and reloads first_reader in place.
    assert_eq!(top_ids(&c, "beta", 5).unwrap(), Some(vec![2]));
    assert_eq!(
        opened() - start,
        1,
        "meta_stamp change from incremental append must reload cached reader instead of reopening"
    );
    assert_eq!(first_reader.searcher().num_docs(), 2);
}

#[test]
fn threshold_pruning_preserves_equal_score_tie_breaking_and_nan_handling() {
    let t = tempfile::tempdir().unwrap();
    let c = db(t.path());
    c.execute_batch("BEGIN").unwrap();
    // Mix high, equal-middle (50 tied docs), and low BM25 scores to trigger TopNComputer threshold pruning.
    for i in 0..80 {
        let text = if i < 10 {
            format!("tiekey tiekey tiekey high {i}")
        } else if i < 60 {
            "tiekey same length payload".to_string()
        } else {
            format!("tiekey filler a b c d e f g h i j k l m n {i}")
        };
        c.execute("INSERT INTO chunks(heading,text) VALUES('h',?1)", [text])
            .unwrap();
    }
    c.execute_batch("COMMIT").unwrap();
    sync(&c).unwrap();

    let all = filtered_hits(&c, "tiekey", 200, None, None)
        .unwrap()
        .unwrap();
    assert_eq!(all.len(), 80);
    for limit in [5, 10, 15, 25, 45] {
        let got = filtered_hits(&c, "tiekey", limit, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(got, all[..limit], "parity mismatch at limit={limit}");
    }

    // Direct synthetic check on IdFilteredSegmentCollector: score < min_score, score == min_score tie-break, and NaN.
    let (schema, id_field, body_field, url_field) = schema();
    let index = Index::create_in_ram(schema);
    index.tokenizers().register(ANALYZER, analyzer());
    let mut writer: IndexWriter = index.writer(15_000_000).unwrap();
    // Reverse chunk IDs relative to doc ordinals so later docs with equal score must beat earlier docs by smaller id.
    for (doc_idx, chunk_id) in (100_u64..120).rev().enumerate() {
        writer
            .add_document(tantivy::doc!(
                id_field => chunk_id,
                body_field => format!("doc {doc_idx}"),
                url_field => ""
            ))
            .unwrap();
    }
    writer.commit().unwrap();
    let reader = index.reader().unwrap();
    let searcher = reader.searcher();
    let seg = &searcher.segment_readers()[0];
    let ids = seg
        .fast_fields()
        .u64("id")
        .unwrap()
        .first_or_default_col(u64::MAX);

    let scored_docs: Vec<(tantivy::DocId, tantivy::Score)> = vec![
        (0, 5.0),
        (1, 3.0),
        (2, 4.0),
        (3, 3.0),
        (4, 2.0), // fills buffer to 2*limit (limit=3 -> cap 6), sets threshold after next push
        (5, 3.0),
        (6, 1.0),      // strictly below threshold -> pruned before id lookup
        (7, f32::NAN), // NaN -> must match NaturalComparator behavior (not corrupt or win)
        (8, 3.0),      // equal to threshold with smaller id -> must win tie-break
        (9, 0.5),      // strictly below threshold
        (10, 3.0),     // equal to threshold with even smaller id -> must win tie-break
        (11, 6.0),     // strictly above threshold
        (12, f32::NAN),
        (13, 4.0), // equal to new threshold with smaller id -> must win tie-break
    ];
    let (pruned, reference) = search::collect_with_synthetic_scores(ids, 3, &scored_docs);
    assert_eq!(pruned, reference);
    assert_eq!(pruned.len(), 3);
    assert!(pruned.iter().all(|(_, s)| !s.is_nan()));
}

#[test]
fn has_url_terms_is_false_without_urls_and_true_with_url_slugs() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let pages = t.path().join("pages");
    fs::create_dir_all(&pages).unwrap();
    fs::write(
        pages.join("urls.json"),
        r#"{"2.md":"https://example.com/docs/guides/urlonlytoken/"}"#,
    )
    .unwrap();

    let c = crate::store::open(&t.path().join("urls_flag.db"), true).unwrap();
    let dir = dir_of(&c).unwrap();
    let db_id = db_identity(&c).unwrap();

    // Source 1 has no URL mapping (Memory/Code DB behavior).
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','memory:1','h1',1,'indexed','memory')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H1','1','alpha memory body')",
        [],
    )
    .unwrap();
    sync(&c).unwrap();
    let cached = find_cached(&dir, &None, db_id).expect("cached Open after sync");
    assert!(
        !cached.segments.has_url_terms,
        "corpus with zero URL terms must set has_url_terms = false"
    );
    assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));

    // Source 2 introduces a URL slug -> incremental append + reload flips has_url_terms to true.
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,?1,?2,'h2',1,'indexed','utf8-v3')",
        rusqlite::params![pages.to_str().unwrap(), pages.join("2.md").to_str().unwrap()],
    )
    .unwrap();
    c.execute(
        "INSERT INTO chunks(source_id,heading,line,text) VALUES(2,'H2','1','plain guide text')",
        [],
    )
    .unwrap();
    sync(&c).unwrap();
    let cached = find_cached(&dir, &None, db_id).expect("cached Open after url append");
    assert!(
        cached.segments.has_url_terms,
        "adding a URL-slug chunk must flip has_url_terms = true on reload"
    );
    assert_eq!(top_ids(&c, "urlonlytoken", 5).unwrap(), Some(vec![2]));
}

#[cfg(feature = "encryption")]
#[test]
fn encrypted_ram_index_is_pinned_against_disk_lru_eviction() {
    let t = tempfile::tempdir().unwrap();
    let disk_count = MAX_OPEN + 2;
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(disk_count);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let built = std::sync::Mutex::new(Vec::with_capacity(disk_count));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= disk_count {
                        break;
                    }
                    let c = crate::store::open(&t.path().join(format!("d{i}.db")), true).unwrap();
                    c.execute(
                        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
                        [],
                    )
                    .unwrap();
                    c.execute(
                        "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','diskword')",
                        [],
                    )
                    .unwrap();
                    sync(&c).unwrap();
                    built.lock().unwrap().push((i, c));
                }
            });
        }
    });
    let mut built = built.into_inner().unwrap();
    built.sort_by_key(|(i, _)| *i);
    let disk_dbs: Vec<Connection> = built.into_iter().map(|(_, c)| c).collect();

    let enc_path = t.path().join("pinned_enc.db");
    let enc_dir = PathBuf::from(format!("{}.tantivy", enc_path.display()));
    let key = [0x33u8; 32];
    let enc = crate::store::open_encrypted(&enc_path, true, &key).unwrap();
    enc.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&enc, 1, "Enc", None, 1, "pinnedsecret token", "").unwrap();

    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let _cache = exclusive_cache();
    unload();

    assert_eq!(sync(&enc).unwrap(), Some(1));
    let enc_salt = cipher_salt(&enc).unwrap();
    assert!(find_cached(&enc_dir, &enc_salt, None).is_some());

    // Touch more than MAX_OPEN unencrypted disk corpora to overflow the 32-slot disk LRU.
    for c in &disk_dbs {
        assert_eq!(top_ids(c, "diskword", 5).unwrap(), Some(vec![1]));
    }

    // Encrypted RAM index must remain pinned and answer with 0 reopens.
    assert!(
        find_cached(&enc_dir, &enc_salt, None).is_some(),
        "disk LRU overflow must never evict an encrypted RAM index"
    );
    let before = opened();
    assert_eq!(top_ids(&enc, "pinnedsecret", 5).unwrap(), Some(vec![1]));
    assert_eq!(
        opened(),
        before,
        "pinned encrypted RAM index must not rebuild"
    );
}

#[cfg(feature = "encryption")]
#[test]
fn encrypted_reload_error_recovery_checks_payload_seq_without_duplicating_docs() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("enc_reload_safe.db");
    let dir = PathBuf::from(format!("{}.tantivy", db_path.display()));
    let key = [0x44u8; 32];
    let c = crate::store::open_encrypted(&db_path, true, &key).unwrap();
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c, 1, "H1", None, 1, "sharedenc alpha", "").unwrap();
    assert_eq!(sync(&c).unwrap(), Some(1));

    let salt = cipher_salt(&c).unwrap();
    let (_, id, body, url) = schema();
    let fields = SchemaFields { id, body, url };

    // Insert chunk 2 and simulate index_chunks_and_commit succeeding followed by cached.reader.reload() failing
    // (RAM index has payload built_seq=2, while OPEN still records built_seq=1).
    crate::store::add_chunk(&c, 1, "H2", None, 2, "sharedenc beta", "").unwrap();
    {
        let cached = find_cached(&dir, &salt, None).expect("cached encrypted Open");
        let index = cached.reader.searcher().index().clone();
        index_chunks_and_commit(&c, &index, fields, 1, 2, cached.has_sources).unwrap();
        assert_eq!(cached.built_seq, 1);
    }

    // Recovery at seq=2 must see payload_seq==2, skip re-adding chunk 2, reload reader, and hold exactly 2 docs.
    assert_eq!(sync(&c).unwrap(), Some(2));
    let cached2 = find_cached(&dir, &salt, None).expect("cached encrypted Open after recovery");
    assert_eq!(cached2.built_seq, 2);
    assert_eq!(cached2.reader.searcher().num_docs(), 2);
    assert_eq!(top_ids(&c, "beta", 5).unwrap(), Some(vec![2]));

    // Simulate the same reload failure at seq=3, then insert chunk 4 before recovery -> must only append chunk 4.
    crate::store::add_chunk(&c, 1, "H3", None, 3, "sharedenc gamma", "").unwrap();
    {
        let cached = find_cached(&dir, &salt, None).expect("cached encrypted Open");
        let index = cached.reader.searcher().index().clone();
        index_chunks_and_commit(&c, &index, fields, 2, 3, cached.has_sources).unwrap();
    }
    crate::store::add_chunk(&c, 1, "H4", None, 4, "sharedenc delta", "").unwrap();

    assert_eq!(sync(&c).unwrap(), Some(4));
    let cached4 = find_cached(&dir, &salt, None).expect("cached encrypted Open at seq=4");
    assert_eq!(cached4.built_seq, 4);
    assert_eq!(cached4.reader.searcher().num_docs(), 4);
    let hits = top_ids(&c, "sharedenc", 10).unwrap().unwrap();
    assert_eq!(hits.len(), 4);
    let unique: BTreeSet<i64> = hits.into_iter().collect();
    assert_eq!(unique, BTreeSet::from([1, 2, 3, 4]));
}

#[cfg(windows)]
#[test]
fn swap_in_retries_a_held_destination() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("new.db");
    let to = dir.path().join("old.db");
    fs::write(&from, b"new").unwrap();
    fs::write(&to, b"old").unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&to)
        .unwrap();
    assert!(fs::rename(&from, &to).is_err());
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(40));
        drop(held);
    });
    swap_in_with(&from, &to, |path| fs::remove_dir_all(path)).unwrap();
    release.join().unwrap();
    assert_eq!(fs::read(to).unwrap(), b"new");
}

/// #910: sidecar paths of a name that is not valid UTF-16 are built and stripped unchanged. A lossy copy of such a name
/// is the name with U+FFFD, which here is another database whose files must stay.
#[cfg(windows)]
#[test]
fn sidecars_of_an_unpaired_surrogate_name_are_handled_without_lossy_conversion() {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    let t = tempfile::tempdir().unwrap();
    let wide = |suffix: &str| {
        let mut units = vec![u16::from(b'a'), 0xD800];
        units.extend(suffix.encode_utf16());
        t.path().join(OsString::from_wide(&units))
    };
    let lossy = |suffix: &str| t.path().join(format!("a\u{FFFD}{suffix}"));
    let folder = |d: PathBuf| {
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("data"), vec![0u8; 100]).unwrap();
        d
    };
    let zero = std::time::Duration::ZERO;

    // The database exists: its sidecar stays.
    fs::write(wide(".db.part"), b"db").unwrap();
    let orphan = folder(wide(".db.part.tantivy"));
    assert_eq!(sweep_orphans(t.path(), zero, false), (0, 0));
    assert!(!remove_orphan(&wide(".db.part")).unwrap());
    assert!(orphan.exists());

    // The database is gone: its sidecar goes, and the U+FFFD name's stays.
    fs::remove_file(wide(".db.part")).unwrap();
    fs::write(lossy(".db.part"), b"other").unwrap();
    let other = folder(lossy(".db.part.tantivy"));
    assert_eq!(sweep_orphans(t.path(), zero, false), (1, 100));
    assert!(!orphan.exists() && other.exists());
    let orphan = folder(wide(".db.part.tantivy"));
    assert!(remove_orphan(&wide(".db.part")).unwrap());
    assert!(!orphan.exists() && other.exists());

    // A swap removes its own -wal/-shm and moves its own index, never the U+FFFD name's.
    for name in [".db", ".db.part"] {
        fs::write(wide(name), name).unwrap();
        for side in ["-wal", "-shm"] {
            let bytes = if name == ".db.part" && side == "-wal" {
                b"".as_slice()
            } else {
                b"stale".as_slice()
            };
            fs::write(wide(&format!("{name}{side}")), bytes).unwrap();
            fs::write(lossy(&format!("{name}{side}")), b"keep").unwrap();
        }
    }
    let new_index = folder(wide(".db.part.tantivy"));
    swap_in(&wide(".db.part"), &wide(".db")).unwrap();
    assert!(wide(".db.tantivy").is_dir() && !new_index.exists());
    for name in [".db", ".db.part"] {
        for side in ["-wal", "-shm"] {
            assert!(!wide(&format!("{name}{side}")).exists(), "{name}{side}");
            assert!(lossy(&format!("{name}{side}")).exists(), "{name}{side}");
        }
    }

    // Invalidation drops the database's own index.
    invalidate(&wide(".db")).unwrap();
    assert!(!wide(".db.tantivy").exists() && other.exists());
}

#[test]
fn tantivy_and_fts5_align_chunks_title_across_intro_sections_and_wal_tail() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("title_parity.db");
    let c = crate::store::open(&db_path, true).unwrap();
    assert_eq!(sync(&c).unwrap(), Some(0));

    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','guide.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    let doc = format!(
        "PreludeNote {}\n\n# QuasarGuide\nMainSection {}\n\n## SubOrbit\nSectionDetails\n",
        "prelude ".repeat(110),
        "mainline ".repeat(110),
    );
    crate::store::text_chunks(&c, 1, &doc, None).unwrap();
    let guide_ids: Vec<i64> = c
        .prepare("SELECT id FROM chunks WHERE source_id=1 ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(guide_ids.len(), 3);
    let intro_id = guide_ids[0];
    let intro_heading: String = c
        .query_row("SELECT heading FROM chunks WHERE id=?1", [intro_id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(intro_heading, "");

    crate::store::add_chunk(
        &c,
        1,
        "ManualChapter",
        None,
        500,
        "direct payload body",
        "DirectBanner",
    )
    .unwrap();
    let direct_id = c.last_insert_rowid();

    // Two level > 1 style chunks with identical body: title == prefix vs title == "" must score identically.
    crate::store::add_chunk(
        &c,
        1,
        "NebulaToken > Core",
        None,
        600,
        "shared parity filler words",
        "NebulaToken",
    )
    .unwrap();
    let nebula_with_title = c.last_insert_rowid();
    crate::store::add_chunk(
        &c,
        1,
        "NebulaToken > Core",
        None,
        601,
        "shared parity filler words",
        "",
    )
    .unwrap();
    let nebula_without_title = c.last_insert_rowid();

    // Keep chunks in the un-flushed WAL tail first to verify `search::tail_hits` parity.
    assert_eq!(maybe_sync(&c).unwrap(), Some(0));
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));

    let fts_ids = |q: &str| -> BTreeSet<i64> {
        let expr = crate::store::match_expr(q);
        c.prepare("SELECT rowid FROM search_fts WHERE search_fts MATCH ?1")
            .unwrap()
            .query_map([expr], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };

    for (query, expected_contains) in [
        ("QuasarGuide", intro_id),
        ("DirectBanner", direct_id),
        ("ManualChapter", direct_id),
    ] {
        let fts = fts_ids(query);
        assert!(fts.contains(&expected_contains), "fts {query}: {fts:?}");
        let tail: BTreeSet<i64> = top_ids(&c, query, 10)
            .unwrap()
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            tail, fts,
            "Tantivy WAL tail must match FTS5 for query {query:?}"
        );
    }

    let tail_nebula = top_hits(&c, "NebulaToken", 10).unwrap().unwrap();
    let tail_s1 = tail_nebula
        .iter()
        .find(|(id, _)| *id == nebula_with_title)
        .unwrap()
        .1;
    let tail_s2 = tail_nebula
        .iter()
        .find(|(id, _)| *id == nebula_without_title)
        .unwrap()
        .1;
    assert!(
        (tail_s1 - tail_s2).abs() < 1e-6,
        "WAL tail must not double-count title: with={tail_s1}, without={tail_s2}"
    );

    // Flush to committed Tantivy segments and re-verify full Tantivy <-> FTS5 parity.
    assert!(sync(&c).unwrap().is_some());
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));

    for query in ["QuasarGuide", "DirectBanner", "ManualChapter", "SubOrbit"] {
        let fts = fts_ids(query);
        let tantivy: BTreeSet<i64> = top_ids(&c, query, 10)
            .unwrap()
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            tantivy, fts,
            "Committed Tantivy index must match FTS5 for query {query:?}"
        );
    }
    assert!(
        top_ids(&c, "QuasarGuide", 10)
            .unwrap()
            .unwrap()
            .contains(&intro_id)
    );

    let synced_nebula = top_hits(&c, "NebulaToken", 10).unwrap().unwrap();
    let synced_s1 = synced_nebula
        .iter()
        .find(|(id, _)| *id == nebula_with_title)
        .unwrap()
        .1;
    let synced_s2 = synced_nebula
        .iter()
        .find(|(id, _)| *id == nebula_without_title)
        .unwrap()
        .1;
    assert!(
        (synced_s1 - synced_s2).abs() < 1e-6,
        "Committed Tantivy index must not double-count title: with={synced_s1}, without={synced_s2}"
    );
}

#[test]
fn v5_database_without_chunks_title_column_indexes_and_searches_cleanly() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("v5_no_title.db");
    {
        let c = Connection::open(&db_path).unwrap();
        c.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
             CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
             CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL,revision INTEGER NOT NULL,validation TEXT);
             CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
             CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
             CREATE TABLE memories(source_id INTEGER PRIMARY KEY REFERENCES sources(id),kind TEXT NOT NULL,scope TEXT NOT NULL,observed_at TEXT NOT NULL);
             INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
             INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'LegacyHeading',NULL,1,'legacy v5 body token');
             INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy v5 body token','LegacyHeading');
             PRAGMA user_version=5;",
        )
        .unwrap();
    }
    let ro = crate::store::open(&db_path, false).unwrap();
    assert_eq!(top_ids(&ro, "LegacyHeading", 5).unwrap(), Some(vec![1]));
    assert_eq!(top_ids(&ro, "token", 5).unwrap(), Some(vec![1]));
}

#[cfg(feature = "encryption")]
#[test]
fn encrypted_tantivy_and_fts5_align_chunks_title() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("enc_title_parity.db");
    let key = [0x55u8; 32];
    let c = crate::store::open_encrypted(&db_path, true, &key).unwrap();
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c, 1, "", None, 1, "encrypted intro body", "cipherintro").unwrap();
    crate::store::add_chunk(
        &c,
        1,
        "Sub",
        None,
        2,
        "encrypted section body",
        "vaultdirect",
    )
    .unwrap();
    crate::store::add_chunk(
        &c,
        1,
        "prismnested > Child",
        None,
        3,
        "same encrypted body",
        "prismnested",
    )
    .unwrap();
    crate::store::add_chunk(
        &c,
        1,
        "prismnested > Child",
        None,
        4,
        "same encrypted body",
        "",
    )
    .unwrap();

    assert_eq!(top_ids(&c, "cipherintro", 5).unwrap(), Some(vec![1]));
    assert_eq!(top_ids(&c, "vaultdirect", 5).unwrap(), Some(vec![2]));
    let nested = top_hits(&c, "prismnested", 5).unwrap().unwrap();
    let s3 = nested.iter().find(|(id, _)| *id == 3).unwrap().1;
    let s4 = nested.iter().find(|(id, _)| *id == 4).unwrap().1;
    assert!(
        (s3 - s4).abs() < 1e-6,
        "encrypted Tantivy must not double-count title: s3={s3}, s4={s4}"
    );
}

#[test]
fn extended_path_normalizes_without_double_prefix() {
    #[cfg(windows)]
    {
        assert_eq!(
            filesystem::extended(Path::new(r"C:\foo\bar.tantivy")).unwrap(),
            PathBuf::from(r"\\?\C:\foo\bar.tantivy")
        );
        assert_eq!(
            filesystem::extended(Path::new(r"\\?\C:\foo\bar.tantivy")).unwrap(),
            PathBuf::from(r"\\?\C:\foo\bar.tantivy")
        );
        assert_eq!(
            filesystem::extended(Path::new(r"\\?\UNC\server\share\idx.tantivy")).unwrap(),
            PathBuf::from(r"\\?\UNC\server\share\idx.tantivy")
        );
        assert_eq!(
            filesystem::extended(Path::new(r"\\.\C:\foo\bar.tantivy")).unwrap(),
            PathBuf::from(r"\\.\C:\foo\bar.tantivy")
        );
        assert_eq!(
            filesystem::extended(Path::new(r"\\server\share\dir\idx.tantivy")).unwrap(),
            PathBuf::from(r"\\?\UNC\server\share\dir\idx.tantivy")
        );
        assert_eq!(
            filesystem::extended(Path::new(r"\\server\share\")).unwrap(),
            PathBuf::from(r"\\?\UNC\server\share\")
        );
        assert_eq!(
            filesystem::extended(Path::new(r"C:\a\b\..\c\nonexistent.tantivy")).unwrap(),
            PathBuf::from(r"\\?\C:\a\c\nonexistent.tantivy")
        );
        let rel = filesystem::extended(Path::new("nonexistent_dir/sub.tantivy")).unwrap();
        let rel_str = rel.to_string_lossy();
        assert!(rel_str.starts_with(r"\\?\"), "got {rel_str}");
        assert!(
            rel_str.ends_with(r"\nonexistent_dir\sub.tantivy"),
            "got {rel_str}"
        );
    }
    #[cfg(not(windows))]
    {
        assert_eq!(
            filesystem::extended(Path::new("/tmp/nonexistent/a.tantivy")).unwrap(),
            PathBuf::from("/tmp/nonexistent/a.tantivy")
        );
        assert_eq!(
            filesystem::extended(Path::new("relative/a.tantivy")).unwrap(),
            PathBuf::from("relative/a.tantivy")
        );
        assert_eq!(
            filesystem::extended(Path::new(r"\\?\C:\foo\bar")).unwrap(),
            PathBuf::from(r"\\?\C:\foo\bar")
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_long_path_above_max_path_builds_reopens_and_queries() {
    let _g = exclusive_cache();
    let t = tempfile::tempdir().unwrap();
    let mut deep = t.path().to_path_buf();
    const TARGET_DB_LEN: usize = 244;
    let db_name = "long_lexical.db";
    let mut remaining = TARGET_DB_LEN.saturating_sub(deep.as_os_str().len() + 1 + db_name.len());
    let mut seg = 0_usize;
    while remaining > 4 {
        let take = remaining.min(48);
        let part = format!("s{seg:02}_{}", "a".repeat(take - 4));
        deep.push(part);
        remaining = remaining.saturating_sub(take + 1);
        seg += 1;
    }
    fs::create_dir_all(&deep).unwrap();
    let db_path = deep.join(db_name);
    let db_len = db_path.as_os_str().len();
    assert!(db_len < 260, "SQLite db path must be < 260, got {db_len}");

    let c = crate::store::open(&db_path, true).unwrap();
    let dir = dir_of(&c).unwrap();
    let lock_len = dir.join(".tantivy-writer.lock").as_os_str().len();
    let meta_len = dir.join(META).as_os_str().len();
    assert!(
        lock_len > 260 && meta_len > 260,
        "expected derived paths > 260 (db={db_len}, lock={lock_len}, meta={meta_len})"
    );

    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md')",
        [],
    )
    .unwrap();
    crate::store::add_chunk(&c, 1, "LongPath", None, 1, "hyperion signal alpha", "").unwrap();

    // 1. Fresh staging build + publish + open.
    assert_eq!(sync(&c).unwrap(), Some(1));
    assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    assert_eq!(top_ids(&c, "hyperion", 5).unwrap(), Some(vec![1]));

    // 2. Evict cache so the next search exercises disk reopen (`Index::open_in_dir` + meta stamps).
    unload();
    assert_eq!(top_ids(&c, "hyperion", 5).unwrap(), Some(vec![1]));

    // 3. Append a new chunk and sync (incremental commit + `write_built`).
    crate::store::add_chunk(&c, 1, "LongPath", None, 2, "zephyr beacon beta", "").unwrap();
    assert_eq!(sync(&c).unwrap(), Some(2));
    assert_eq!(top_ids(&c, "zephyr", 5).unwrap(), Some(vec![2]));

    // Clean up long derived dir cleanly before TempDir drops.
    unload();
    filesystem::remove_index(&dir).unwrap();
}

#[test]
fn swap_in_with_rejects_same_source_and_destination() {
    let t = tempfile::tempdir().unwrap();
    let db_path = t.path().join("same.db");
    fs::write(&db_path, b"db").unwrap();
    let sub = t.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    let alias = sub.join("..").join("same.db");
    let assert_same = |from: &Path, to: &Path| {
        let err = swap_in_with(from, to, |_| Ok(())).unwrap_err().to_string();
        assert!(
            err.contains("cannot swap lexical index onto itself"),
            "unexpected error for {} -> {}: {err}",
            from.display(),
            to.display()
        );
    };
    assert_same(&db_path, &db_path);
    assert_same(&alias, &db_path);
    assert_same(&db_path, &alias);

    // Fallback lexical normalization when the parent directory does not exist yet.
    let missing_a = t
        .path()
        .join("missing")
        .join("sub")
        .join("..")
        .join("same.db");
    let missing_b = t.path().join("missing").join("same.db");
    assert_same(&missing_a, &missing_b);

    #[cfg(windows)]
    {
        let upper = t.path().join("SAME.DB");
        assert_same(&upper, &db_path);
    }

    // Distinct filenames sharing the same lock-file inode/file-index (as on case-insensitive
    // APFS/ext4-casefold volumes or hardlinked locks) must also be rejected before taking the second lock.
    let a_db = t.path().join("alias_a.db");
    let b_db = t.path().join("alias_b.db");
    fs::write(&a_db, b"a").unwrap();
    fs::write(&b_db, b"b").unwrap();
    let a_lock = lock_path_of(&PathBuf::from(format!("{}.tantivy", a_db.display())));
    let b_lock = lock_path_of(&PathBuf::from(format!("{}.tantivy", b_db.display())));
    fs::write(&a_lock, b"").unwrap();
    fs::hard_link(&a_lock, &b_lock).unwrap();
    assert!(lifecycle::same_existing_file(&a_lock, &b_lock));
    assert!(!lifecycle::same_existing_file(&a_db, &b_db));
    assert!(!lifecycle::same_existing_file(
        &a_lock,
        &t.path().join("missing.lock")
    ));
    {
        // Identity lookup must succeed while the lock file is actively locked.
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&a_lock)
            .unwrap();
        held.lock().unwrap();
        assert!(lifecycle::same_existing_file(&a_lock, &b_lock));
    }
    assert_same(&a_db, &b_db);
}

#[test]
fn swap_in_with_evicts_encrypted_cached_entries() {
    let t = tempfile::tempdir().unwrap();
    let from = t.path().join("new.db");
    let to = t.path().join("old.db");
    fs::write(&from, b"new").unwrap();
    fs::write(&to, b"old").unwrap();

    let (schema, _id_field, body, url) = schema();
    let index = Index::create_in_ram(schema);
    index.tokenizers().register(ANALYZER, analyzer());
    let mut writer: tantivy::IndexWriter = index.writer(15_000_000).unwrap();
    writer.commit().unwrap();
    let reader = index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    let segments = search::SegmentCache::from_reader(&reader, url);
    let src_dir = PathBuf::from(format!("{}.tantivy", from.display()));
    let dst_dir = PathBuf::from(format!("{}.tantivy", to.display()));
    let salt = Some("deadbeef".to_string());
    let cell = OPEN.get_or_init(|| Mutex::new(Vec::new()));
    let make_open = |dir: PathBuf, reader: IndexReader, segments: search::SegmentCache| {
        std::sync::Arc::new(Open {
            dir,
            db_path: None,
            built_seq: 1,
            db_id: None,
            cipher_salt: salt.clone(),
            reader,
            body,
            url,
            meta_stamp: None,
            segments,
            has_sources: None,
        })
    };
    let dst_entry = make_open(dst_dir.clone(), reader.clone(), segments.clone());
    let src_entry = make_open(src_dir.clone(), reader, segments);
    {
        let mut cache = cell.lock().unwrap();
        cache.push(dst_entry);
        cache.push(src_entry);
    }

    swap_in_with(&from, &to, filesystem::remove_index).unwrap();
    assert!(
        find_cached(&dst_dir, &salt, None).is_none(),
        "swap_in_with must evict encrypted destination cache entry"
    );
    assert!(
        find_cached(&src_dir, &salt, None).is_none(),
        "swap_in_with must evict encrypted source cache entry"
    );
}
