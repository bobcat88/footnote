//! Correctness gates of the size and modification time pre-check (#549).
use super::*;
use std::time::{Duration, SystemTime};

const NO_VERIFY: Scan = Scan::Precheck { verify_every: None };
const DAY: Duration = Duration::from_secs(86_400);

struct Share {
    dir: tempfile::TempDir,
    root: PathBuf,
}

fn share() -> Share {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("share");
    fs::create_dir(&root).unwrap();
    Share { dir, root }
}

fn set_mtime(p: &Path, t: SystemTime) {
    fs::OpenOptions::new()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// Rewrite a file and put its old modification time back, as `touch -r` or some sync tools do.
fn rewrite_keeping_mtime(p: &Path, text: &str) {
    let before = fs::metadata(p).unwrap().modified().unwrap();
    fs::write(p, text).unwrap();
    set_mtime(p, before);
}

impl Share {
    /// Write `name` with a modification time `age` in the past (`None`: now, the racy case).
    fn write(&self, name: &str, text: &str, age: Option<Duration>) -> PathBuf {
        let p = self.root.join(name);
        fs::write(&p, text).unwrap();
        if let Some(age) = age {
            set_mtime(&p, SystemTime::now() - age);
        }
        p
    }

    fn open(&self, db: &str) -> Connection {
        footnote_search::store::open(&self.dir.path().join(db), true).unwrap()
    }

    fn index(&self, db: &str, scan: Scan) -> Value {
        index_with(
            &mut self.open(db),
            &self.root,
            std::slice::from_ref(&self.root),
            10_000,
            1_024,
            scan,
            &mut |_, _| {},
        )
        .unwrap()
    }

    /// Everything a scan decides, comparable between two databases of the same share.
    fn state(&self, db: &str) -> Vec<String> {
        let c = self.open(db);
        let rows = |sql: &str| -> Vec<String> {
            let mut s = c.prepare(sql).unwrap();
            s.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let mut out = rows(
            "SELECT path||'|'||sha256||'|'||status||'|'||revision||'|'||extractor FROM sources ORDER BY path",
        );
        out.extend(rows(
            "SELECT s.path||'|'||k.line||'|'||k.heading||'|'||k.text FROM chunks k JOIN sources s ON s.id=k.source_id ORDER BY s.path,k.line",
        ));
        out.extend(rows("SELECT 'fts '||count(*) FROM search_fts"));
        out
    }
}

fn counts(v: &Value, keys: &[&str]) -> Vec<u64> {
    keys.iter().map(|k| v[*k].as_u64().unwrap()).collect()
}

#[test]
fn precheck_skips_settled_files_and_hashes_changed_ones() {
    let s = share();
    let a = s.write("a.md", "# A\nalpha one\n", Some(DAY));
    let b = s.write("b.md", "# B\nbravo two\n", Some(DAY));
    s.write("c.txt", "charlie\n", Some(DAY));
    let first = s.index("k.db", Scan::default());
    assert_eq!(counts(&first, &["indexed", "hashed"]), [3, 3], "{first}");
    let again = s.index("k.db", NO_VERIFY);
    assert_eq!(counts(&again, &["unchanged", "hashed"]), [3, 0], "{again}");
    // New size, old modification time kept: the size alone gives it away.
    rewrite_keeping_mtime(&a, "# A\nalpha one, longer\n");
    // Same size, newer modification time.
    let old = fs::metadata(&b).unwrap().modified().unwrap();
    fs::write(&b, "# B\nbravo 2!2\n").unwrap();
    set_mtime(&b, old + Duration::from_secs(1));
    let v = s.index("k.db", NO_VERIFY);
    assert_eq!(
        counts(&v, &["indexed", "unchanged", "hashed"]),
        [2, 1, 2],
        "{v}"
    );
    let c = s.open("k.db");
    let mut q = c.prepare("SELECT path,sha256 FROM sources").unwrap();
    let rows: Vec<(String, String)> = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows.len(), 3);
    for (p, sha) in rows {
        assert_eq!(sha, hash(&fs::read(&p).unwrap()), "{p}");
    }
}

#[test]
fn same_size_rewrite_inside_the_racy_window_is_hashed_again() {
    let s = share();
    let a = s.write("a.md", "# A\nfirst\n", None);
    s.index("k.db", Scan::default());
    rewrite_keeping_mtime(&a, "# A\nsecnd\n");
    let v = s.index("k.db", NO_VERIFY);
    assert_eq!(counts(&v, &["indexed", "hashed"]), [1, 1], "{v}");
}

#[test]
fn future_modification_time_is_never_trusted() {
    let s = share();
    let a = s.write("a.md", "# A\nfirst\n", None);
    set_mtime(&a, SystemTime::now() + DAY);
    s.index("k.db", Scan::default());
    rewrite_keeping_mtime(&a, "# A\nsecnd\n");
    assert_eq!(s.index("k.db", NO_VERIFY)["indexed"], 1);
}

#[test]
fn extractor_change_reextracts_even_when_the_stat_matches() {
    let s = share();
    s.write("a.md", "# A\nfirst\n", Some(DAY));
    s.index("k.db", Scan::default());
    s.open("k.db")
        .execute("UPDATE sources SET extractor='utf8-v1'", [])
        .unwrap();
    assert_eq!(s.index("k.db", NO_VERIFY)["indexed"], 1);
}

#[test]
fn deleted_then_restored_file_is_indexed_again() {
    let s = share();
    let a = s.write("a.md", "# A\nfirst\n", Some(DAY));
    let when = fs::metadata(&a).unwrap().modified().unwrap();
    s.index("k.db", Scan::default());
    fs::remove_file(&a).unwrap();
    assert_eq!(s.index("k.db", NO_VERIFY)["deleted"], 1);
    fs::write(&a, "# A\nfirst\n").unwrap();
    set_mtime(&a, when);
    assert_eq!(s.index("k.db", NO_VERIFY)["indexed"], 1);
    assert!(s.state("k.db")[0].contains("|indexed|"));
}

#[test]
fn restored_timestamp_rewrite_is_caught_by_full_scan_and_rolling_verify() {
    let s = share();
    let a = s.write("a.md", "# A\nfirst\n", Some(DAY));
    let b = s.write("b.md", "# B\nfirst\n", Some(DAY));
    s.index("k.db", Scan::default());
    rewrite_keeping_mtime(&a, "# A\nsecnd\n");
    rewrite_keeping_mtime(&b, "# B\nsecnd\n");
    let gap = s.index("k.db", NO_VERIFY);
    if cfg!(unix) {
        // The change time moved, and `touch -r` cannot set it back: no gap on Unix.
        assert_eq!(gap["indexed"], 2, "{gap}");
        return;
    }
    // The accepted gap (decision rule): same size, old modification time restored.
    assert_eq!(gap["indexed"], 0, "{gap}");
    assert_eq!(s.index("k.db", Scan::Full)["indexed"], 2);
    // Rolling re-verify: with n = 2, each file is hashed in exactly one of any two consecutive runs.
    rewrite_keeping_mtime(&a, "# A\nthird\n");
    rewrite_keeping_mtime(&b, "# B\nthird\n");
    let every2 = Scan::Precheck {
        verify_every: NonZeroU32::new(2),
    };
    let runs = [s.index("k.db", every2), s.index("k.db", every2)];
    let found = counts(&runs[0], &["indexed"])[0] + counts(&runs[1], &["indexed"])[0];
    assert_eq!(found, 2, "{runs:?}");
}

#[test]
fn precheck_matches_a_full_scan_after_mixed_edits() {
    let s = share();
    let path = |i: usize| s.root.join(format!("f{i:02}.md"));
    for i in 0..30 {
        s.write(
            &format!("f{i:02}.md"),
            &format!("# F{i}\nbody {i}\n"),
            Some(DAY),
        );
    }
    for _ in 0..2 {
        s.index("p.db", Scan::default());
        s.index("f.db", Scan::Full);
    }
    for round in 0..2 {
        let r = round * 10;
        for i in r..r + 3 {
            // Bigger, old modification time kept.
            rewrite_keeping_mtime(
                &path(i),
                &format!("# F{i}\nbody {i} grown in round {round}\n"),
            );
        }
        for i in r + 3..r + 6 {
            // Same size, new modification time.
            let text = fs::read_to_string(path(i)).unwrap().replace("body", "BODY");
            fs::write(path(i), text).unwrap();
            set_mtime(&path(i), SystemTime::now() - DAY / 2);
        }
        for i in r + 6..r + 8 {
            fs::remove_file(path(i)).unwrap();
        }
        for i in 0..2 {
            s.write(&format!("new{round}{i}.md"), "# New\nadded\n", Some(DAY));
        }
        // A fresh file, and one touched without a content change.
        s.write(&format!("fresh{round}.md"), "# Fresh\nnow\n", None);
        set_mtime(&path(r + 8), SystemTime::now() - DAY / 3);
        let (p, f) = (s.index("p.db", NO_VERIFY), s.index("f.db", Scan::Full));
        let keys = ["indexed", "unchanged", "deleted", "failed"];
        assert_eq!(counts(&p, &keys), counts(&f, &keys), "{p} vs {f}");
        assert!(p["hashed"].as_u64() < f["hashed"].as_u64(), "{p} vs {f}");
        assert_eq!(s.state("p.db"), s.state("f.db"), "round {round}");
    }
}

#[test]
fn stat_trust_rule() {
    let st = |size, mtime_ns| Stamp {
        size,
        mtime_ns,
        aux_ns: 7,
    };
    let at = 10 * SETTLE_NS;
    let settled = Some(st(5, at - SETTLE_NS));
    let rec = Some((st(5, at - SETTLE_NS), at));
    assert!(stat_trusted(NO_VERIFY, settled, rec, 1, 1));
    assert!(!stat_trusted(Scan::Full, settled, rec, 1, 1));
    assert!(!stat_trusted(
        NO_VERIFY,
        Some(st(6, at - SETTLE_NS)),
        rec,
        1,
        1
    ));
    assert!(!stat_trusted(NO_VERIFY, None, rec, 1, 1));
    assert!(!stat_trusted(NO_VERIFY, settled, None, 1, 1));
    let racy = Some(st(5, at - SETTLE_NS + 1));
    assert!(!stat_trusted(NO_VERIFY, racy, racy.map(|r| (r, at)), 1, 1));
    let n4 = Scan::Precheck {
        verify_every: NonZeroU32::new(4),
    };
    let due: Vec<i64> = (0..8)
        .filter(|run| !stat_trusted(n4, settled, rec, 3, *run))
        .collect();
    assert_eq!(due, [1, 5]);
}

#[test]
fn oversize_file_fails_alone_and_keeps_its_old_record() {
    let s = share();
    s.write("small.md", "# Small\nstill indexed\n", Some(DAY));
    let big = s.write("scan.txt", "tiny\n", Some(DAY));
    let first = s.index("o.db", NO_VERIFY);
    assert_eq!(counts(&first, &["indexed", "failed"]), [2, 0], "{first}");
    // The file grows past the 16 MiB read bound: it fails, the other file and the old record stay.
    fs::OpenOptions::new()
        .write(true)
        .open(&big)
        .unwrap()
        .set_len(17 * 1024 * 1024)
        .unwrap();
    s.write("later.md", "# Later\nnew file\n", Some(DAY));
    let v = s.index("o.db", NO_VERIFY);
    assert_eq!(
        counts(&v, &["indexed", "failed", "deleted"]),
        [1, 1, 0],
        "{v}"
    );
    assert_eq!(v["failures"][0]["status"], "unreadable", "{v}");
    assert!(
        v["failures"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("16 MiB"),
        "{v}"
    );
    assert!(
        v["failures"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("scan.txt"),
        "{v}"
    );
    let status: String = s
        .open("o.db")
        .query_row(
            "SELECT status FROM sources WHERE path LIKE '%scan.txt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "indexed");
}

#[test]
fn oversize_file_in_a_fresh_folder_does_not_block_the_rest() {
    let s = share();
    s.write("small.md", "# Small\nok\n", Some(DAY));
    let big = s.write("scan.txt", "x", Some(DAY));
    fs::OpenOptions::new()
        .write(true)
        .open(&big)
        .unwrap()
        .set_len(20 * 1024 * 1024)
        .unwrap();
    let v = s.index("f.db", NO_VERIFY);
    assert_eq!(counts(&v, &["indexed", "failed"]), [1, 1], "{v}");
}

#[test]
fn paths_under_a_skipped_entry_are_not_marked_deleted() {
    let s = share();
    s.write("a.md", "# A\nalpha\n", Some(DAY));
    let sub = s.root.join("locked");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("b.md"), "# B\nbravo\n").unwrap();
    s.index("d.db", NO_VERIFY);
    let mut c = s.open("d.db");
    let problems = Problems {
        skipped: vec![(fs::canonicalize(&sub).unwrap(), "permission denied".into())],
        ..Problems::default()
    };
    let outcome = Outcome {
        seen: std::collections::HashSet::new(),
        unchanged: 0,
        hashed: 0,
        excluded_entries: 0,
        problems,
    };
    let root = fs::canonicalize(&s.root).unwrap().to_string_lossy().into();
    let v = Applier::new(&mut c, root, 0).finish(outcome).unwrap();
    // Only `a.md` is gone from the walk; `locked/b.md` was never looked at.
    assert_eq!(counts(&v, &["deleted", "skipped"]), [1, 1], "{v}");
    assert_eq!(v["failures"][0]["status"], "skipped", "{v}");
    let live: i64 = c
        .query_row(
            "SELECT count(*) FROM sources WHERE status='indexed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(live, 1);
}

#[cfg(unix)]
#[test]
fn permission_denied_directory_is_skipped_not_fatal() {
    use std::os::unix::fs::PermissionsExt;
    let s = share();
    s.write("a.md", "# A\nalpha\n", Some(DAY));
    let sub = s.root.join("locked");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("b.md"), "# B\nbravo\n").unwrap();
    s.index("p.db", NO_VERIFY);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fs::read_dir(&sub).is_err();
    let v = s.index("p.db", NO_VERIFY);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    if denied {
        assert_eq!(counts(&v, &["deleted", "skipped"]), [0, 1], "{v}");
    }
}

#[test]
fn scan_that_errors_partway_is_partial_until_the_root_is_scanned_again() {
    let s = share();
    for i in 0..250 {
        s.write(
            &format!("f{i:03}.md"),
            &format!("# F{i}\nbody {i}\n"),
            Some(DAY),
        );
    }
    let mut c = s.open("k.db");
    c.execute_batch(
        "CREATE TRIGGER boom BEFORE INSERT ON sources WHEN NEW.path LIKE '%f150.md' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    )
    .unwrap();
    let err = index_with(
        &mut c,
        &s.root,
        std::slice::from_ref(&s.root),
        10_000,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap_err();
    assert!(err.to_string().contains("boom"), "{err}");
    let indexed: i64 = c
        .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
        .unwrap();
    assert_eq!(indexed, 100);
    let partial = partial_scans(&c).unwrap();
    assert_eq!(partial.len(), 1, "{partial:?}");
    let expected_root = display_scan_root(
        fs::canonicalize(&s.root)
            .unwrap()
            .to_string_lossy()
            .as_ref(),
    );
    assert_eq!(partial[0]["root"], expected_root);
    assert!(!partial[0]["root"].as_str().unwrap().starts_with(r"\\?\"));
    assert!(partial[0]["started_at_ms"].is_u64(), "{partial:?}");

    c.execute_batch("DROP TRIGGER boom;").unwrap();
    let second = index_with(
        &mut c,
        &s.root,
        std::slice::from_ref(&s.root),
        10_000,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(second["previous_scan_partial"], true, "{second}");
    assert_eq!(second["indexed"], 150, "{second}");
    assert_eq!(second["unchanged"], 100, "{second}");
    assert!(partial_scans(&c).unwrap().is_empty());

    let third = index_with(
        &mut c,
        &s.root,
        std::slice::from_ref(&s.root),
        10_000,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(third["previous_scan_partial"], false, "{third}");
}

#[test]
fn walk_time_bail_records_nothing() {
    let s = share();
    s.write("a.md", "# A\nalpha\n", Some(DAY));
    s.write("b.md", "# B\nbravo\n", Some(DAY));
    let mut c = s.open("k.db");
    let err = index_with(
        &mut c,
        &s.root,
        std::slice::from_ref(&s.root),
        1,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap_err();
    assert!(err.to_string().contains("file limit"), "{err}");
    assert!(!has_table(&c, "index_scans").unwrap());
    assert!(partial_scans(&c).unwrap().is_empty());

    // An existing partial mark survives a walk-time bail on the same root.
    let canonical = fs::canonicalize(&s.root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut applier = Applier::new(&mut c, canonical, 1_000_000_000);
    applier
        .push(WorkResult {
            path: "a.md".into(),
            stamp: None,
            bytes_len: 1,
            kind: WorkKind::KeptAfterTransient,
        })
        .unwrap();
    applier.write_batch(None).unwrap();
    drop(applier);
    assert_eq!(partial_scans(&c).unwrap().len(), 1);

    let err = index_with(
        &mut c,
        &s.root,
        std::slice::from_ref(&s.root),
        1,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap_err();
    assert!(err.to_string().contains("file limit"), "{err}");
    assert_eq!(partial_scans(&c).unwrap().len(), 1);
}

#[test]
fn error_in_the_only_transaction_leaves_no_mark() {
    let s = share();
    for i in 0..3 {
        s.write(&format!("f{i}.md"), &format!("# F{i}\nbody\n"), Some(DAY));
    }
    let mut c = s.open("k.db");
    c.execute_batch(
        "CREATE TRIGGER boom BEFORE INSERT ON sources WHEN NEW.path LIKE '%f2.md' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    )
    .unwrap();
    let err = index_with(
        &mut c,
        &s.root,
        std::slice::from_ref(&s.root),
        10_000,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap_err();
    assert!(err.to_string().contains("boom"), "{err}");
    let sources: i64 = c
        .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sources, 0);
    assert!(partial_scans(&c).unwrap().is_empty());
}

#[test]
fn killed_after_a_batch_commit_reads_as_partial() {
    let s = share();
    let mut c = s.open("k.db");
    let root = fs::canonicalize(&s.root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut applier = Applier::new(&mut c, root.clone(), 1_000_000_000);
    applier
        .push(WorkResult {
            path: "a.md".into(),
            stamp: None,
            bytes_len: 1,
            kind: WorkKind::KeptAfterTransient,
        })
        .unwrap();
    applier.write_batch(None).unwrap();
    drop(applier);
    let partial = partial_scans(&c).unwrap();
    assert_eq!(partial.len(), 1, "{partial:?}");
    assert_eq!(partial[0]["root"], display_scan_root(&root));
    assert!(!partial[0]["root"].as_str().unwrap().starts_with(r"\\?\"));
    assert_eq!(partial[0]["started_at_ms"], 1000);
}

#[test]
fn partial_marks_are_per_root() {
    let dir = tempfile::tempdir().unwrap();
    let root_a = dir.path().join("a");
    let root_b = dir.path().join("b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    for i in 0..250 {
        fs::write(
            root_a.join(format!("f{i:03}.md")),
            format!("# A{i}\nbody\n"),
        )
        .unwrap();
    }
    fs::write(root_b.join("b.md"), "# B\nbody\n").unwrap();

    let mut c = footnote_search::store::open(&dir.path().join("k.db"), true).unwrap();
    c.execute_batch(
        "CREATE TRIGGER boom BEFORE INSERT ON sources WHEN NEW.path LIKE '%f150.md' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    )
    .unwrap();
    index_with(
        &mut c,
        &root_a,
        std::slice::from_ref(&root_a),
        10_000,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap_err();
    c.execute_batch("DROP TRIGGER boom;").unwrap();

    let b_report = index_with(
        &mut c,
        &root_b,
        std::slice::from_ref(&root_b),
        10_000,
        1_024,
        NO_VERIFY,
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(b_report["previous_scan_partial"], false, "{b_report}");
    let partial = partial_scans(&c).unwrap();
    assert_eq!(partial.len(), 1, "{partial:?}");
    assert_eq!(
        partial[0]["root"],
        display_scan_root(
            fs::canonicalize(&root_a)
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
    assert!(!partial[0]["root"].as_str().unwrap().starts_with(r"\\?\"));
}

#[test]
fn empty_scan_completes_and_clears_the_mark() {
    let s = share();
    let mut c = s.open("k.db");
    let root = fs::canonicalize(&s.root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut applier = Applier::new(&mut c, root, 1_000_000_000);
    applier
        .push(WorkResult {
            path: "a.md".into(),
            stamp: None,
            bytes_len: 1,
            kind: WorkKind::KeptAfterTransient,
        })
        .unwrap();
    applier.write_batch(None).unwrap();
    drop(applier);
    assert_eq!(partial_scans(&c).unwrap().len(), 1);

    let report = s.index("k.db", NO_VERIFY);
    assert_eq!(report["previous_scan_partial"], true, "{report}");
    assert!(partial_scans(&c).unwrap().is_empty());
}

#[test]
fn old_database_reads_as_not_partial_on_a_read_only_connection() {
    let s = share();
    let db_path = s.dir.path().join("legacy.db");
    {
        let c = footnote_search::store::open(&db_path, true).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS index_runs(root TEXT PRIMARY KEY,runs INTEGER NOT NULL);
             INSERT INTO index_runs(root,runs) VALUES('legacy', 1);",
        )
        .unwrap();
        assert!(!has_table(&c, "index_scans").unwrap());
    }
    let ro = footnote_search::store::open(&db_path, false).unwrap();
    assert_eq!(partial_scans(&ro).unwrap(), Vec::<Value>::new());
    assert!(!has_table(&ro, "index_scans").unwrap());
}

#[test]
fn an_earlier_start_time_does_not_fake_a_finished_scan() {
    let s = share();
    let mut c = s.open("k.db");
    let root = fs::canonicalize(&s.root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let applier = Applier::new(&mut c, root.clone(), i64::MAX / 2);
    applier
        .finish(Outcome {
            seen: std::collections::HashSet::new(),
            unchanged: 0,
            hashed: 0,
            excluded_entries: 0,
            problems: Problems::default(),
        })
        .unwrap();
    assert!(partial_scans(&c).unwrap().is_empty());

    let mut partial_applier = Applier::new(&mut c, root.clone(), 1_000_000_000);
    partial_applier
        .push(WorkResult {
            path: "a.md".into(),
            stamp: None,
            bytes_len: 1,
            kind: WorkKind::KeptAfterTransient,
        })
        .unwrap();
    partial_applier.write_batch(None).unwrap();
    drop(partial_applier);

    let partial = partial_scans(&c).unwrap();
    assert_eq!(partial.len(), 1, "{partial:?}");
    assert_eq!(partial[0]["root"], display_scan_root(&root));
    assert!(!partial[0]["root"].as_str().unwrap().starts_with(r"\\?\"));
    assert_eq!(partial[0]["started_at_ms"], 1000);
}

#[test]
fn display_scan_root_handles_windows_verbatim_prefixes_safely() {
    #[cfg(windows)]
    {
        assert_eq!(display_scan_root(r"\\?\C:\notes"), r"C:\notes");
        assert_eq!(
            display_scan_root(r"\\?\UNC\server\share\notes"),
            r"\\server\share\notes"
        );
        assert_eq!(
            display_scan_root(r"\\?\unc\server\share\notes"),
            r"\\server\share\notes"
        );
        assert_eq!(
            display_scan_root(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\notes"),
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\notes"
        );
        assert_eq!(
            display_scan_root(r"\\?\GLOBALROOT\Device\HarddiskVolume1\notes"),
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\notes"
        );
        assert_eq!(display_scan_root(r"\\?\é🔥\notes"), r"\\?\é🔥\notes");
        assert_eq!(display_scan_root(r"\\?\C:"), r"\\?\C:");
        assert_eq!(display_scan_root(r"\\?\UNC\"), r"\\?\UNC\");
        assert_eq!(display_scan_root(r"C:\notes"), r"C:\notes");
    }
    #[cfg(not(windows))]
    {
        assert_eq!(display_scan_root(r"\\?\C:\notes"), r"\\?\C:\notes");
        assert_eq!(
            display_scan_root(r"\\?\UNC\server\share\notes"),
            r"\\?\UNC\server\share\notes"
        );
        assert_eq!(display_scan_root("/tmp/notes"), "/tmp/notes");
    }
}

#[test]
fn excluded_entries_counted_and_warn_only_when_nothing_indexed() {
    let s = share();
    fs::create_dir(s.root.join(".hidden")).unwrap();
    fs::write(s.root.join(".hidden/note.md"), "# Hidden\nignored\n").unwrap();
    fs::create_dir(s.root.join("my_secrets")).unwrap();
    fs::write(s.root.join("my_secrets/key.md"), "# Secret\nignored\n").unwrap();

    // Only excluded entries exist: count reported (without names), skipped stays 0, warning emitted.
    let zero = s.index("k.db", NO_VERIFY);
    assert_eq!(
        counts(
            &zero,
            &["indexed", "unchanged", "skipped", "excluded_entries"]
        ),
        [0, 0, 0, 2],
        "{zero}"
    );
    assert_eq!(zero["failures"], json!([]), "{zero}");
    let warning = zero["warning"]
        .as_str()
        .expect("warning expected when 0 files indexed with excluded entries");
    assert!(warning.contains("2 entries"), "{warning}");
    assert!(
        !warning.contains(".hidden"),
        "never leak excluded names: {warning}"
    );
    assert!(
        !warning.contains("my_secrets"),
        "never leak excluded names: {warning}"
    );
    let serialized = zero.to_string();
    assert!(
        !serialized.contains(".hidden"),
        "never leak names: {serialized}"
    );
    assert!(
        !serialized.contains("my_secrets"),
        "never leak names: {serialized}"
    );

    // Adding a normal file indexes it, keeps excluded_entries count and skipped=0, and omits warning.
    s.write("visible.md", "# Visible\nhello\n", Some(DAY));
    let first = s.index("k.db", NO_VERIFY);
    assert_eq!(
        counts(
            &first,
            &["indexed", "unchanged", "skipped", "excluded_entries"]
        ),
        [1, 0, 0, 2],
        "{first}"
    );
    assert!(
        first.get("warning").is_none(),
        "no warning when indexed > 0: {first}"
    );

    // Re-scan with 1 unchanged file also omits warning while keeping excluded_entries count.
    let second = s.index("k.db", NO_VERIFY);
    assert_eq!(
        counts(
            &second,
            &["indexed", "unchanged", "skipped", "excluded_entries"]
        ),
        [0, 1, 0, 2],
        "{second}"
    );
    assert!(
        second.get("warning").is_none(),
        "no warning when unchanged > 0: {second}"
    );

    // Confirm privacy protection still excluded the hidden/secret files from the database.
    let c = s.open("k.db");
    let indexed_count: i64 = c
        .query_row(
            "SELECT count(*) FROM sources WHERE status='indexed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(indexed_count, 1);
}

#[test]
fn empty_folder_without_exclusions_emits_no_warning() {
    let s = share();
    let report = s.index("k.db", NO_VERIFY);
    assert_eq!(
        counts(
            &report,
            &["indexed", "unchanged", "skipped", "excluded_entries"]
        ),
        [0, 0, 0, 0],
        "{report}"
    );
    assert!(report.get("warning").is_none(), "{report}");
}
