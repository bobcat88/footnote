use crate::common;
use std::fs;

fn index(db: &std::path::Path, root: &str, extra: &[&str]) -> assert_cmd::assert::Assert {
    common::cli_cmd_for_db(db)
        .args(["index", "--root", root, "--allow", root])
        .args(extra)
        .assert()
}

#[test]
fn scan_bounds_are_options_and_an_exceeded_bound_rolls_back() {
    let t = tempfile::tempdir_in(
        std::env::var("TMPDIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into()),
    )
    .unwrap();
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    for i in 0..3 {
        fs::write(
            root.join(format!("n{i}.md")),
            format!("# Note {i}\nsome text {i}"),
        )
        .unwrap();
    }
    let r = root.to_str().unwrap();
    let db = t.path().join("k.db");
    let out = index(&db, r, &["--max-files", "2"])
        .failure()
        .get_output()
        .stdout
        .clone();
    assert!(String::from_utf8_lossy(&out).contains("--max-files"));
    let c = rusqlite::Connection::open(&db).unwrap();
    let sources: i64 = c
        .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sources, 0, "an aborted scan must leave nothing behind");
    drop(c);
    index(&db, r, &["--max-mib", "0"]).failure();
    let out = index(&db, r, &[]).success().get_output().stdout.clone(); // the defaults are large
    let report: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(report["lexical_index"], "ready");
    assert!(
        t.path().join("k.db.tantivy").join("footnote.json").exists(),
        "no search ran yet, the lexical index must already be there"
    );
}

/// A same-size rewrite whose old modification time is put back, as `touch -r` or some sync tools do.
fn rewrite_keeping_mtime(p: &std::path::Path, text: &str) {
    let before = fs::metadata(p).unwrap().modified().unwrap();
    fs::write(p, text).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(before)
        .unwrap();
}

fn report(db: &std::path::Path, root: &str, extra: &[&str]) -> serde_json::Value {
    let out = index(db, root, extra).success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

#[test]
fn rehash_reads_every_file_and_catches_a_rewrite_with_its_old_time_restored() {
    let t = tempfile::tempdir_in(
        std::env::var("TMPDIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into()),
    )
    .unwrap();
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    let a = root.join("a.md");
    fs::write(&a, "# A\nfirst\n").unwrap();
    // Older than the 10-minute settling window, or the scan would hash it on every run.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
    fs::OpenOptions::new()
        .write(true)
        .open(&a)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let r = root.to_str().unwrap();
    let db = t.path().join("k.db");
    let first = report(&db, r, &[]);
    assert_eq!(first["hashed"], 1, "{first}");
    // Run 2 of one file (source id 1): the periodic re-verify (id + run divisible by 16) is not due.
    let quiet = report(&db, r, &[]);
    assert_eq!(
        (quiet["hashed"].as_u64(), quiet["unchanged"].as_u64()),
        (Some(0), Some(1)),
        "{quiet}"
    );
    rewrite_keeping_mtime(&a, "# A\nsecnd\n");
    if cfg!(windows) {
        // The accepted gap: size, modification and creation time all match the recorded ones.
        let missed = report(&db, r, &[]);
        assert_eq!(missed["indexed"], 0, "{missed}");
        assert_eq!(missed["hashed"], 0, "{missed}");
    }
    let full = report(&db, r, &["--rehash"]);
    assert_eq!(full["hashed"], 1, "every scanned file is hashed: {full}");
    assert_eq!(full["indexed"], 1, "the rewrite is re-indexed: {full}");
    let c = rusqlite::Connection::open(&db).unwrap();
    let hit: i64 = c
        .query_row(
            "SELECT count(*) FROM chunks WHERE text LIKE '%secnd%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hit, 1, "the new text is searchable");
}

#[test]
fn rejected_rescan_preserves_existing_sources_and_search_results() {
    let t = tempfile::tempdir_in(
        std::env::var("TMPDIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into()),
    )
    .unwrap();
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    let a = root.join("a.md");
    fs::write(&a, "# Alpha\nunique_sentinel_alpha\n").unwrap();
    let b = root.join("b.md");
    fs::write(&b, "# Beta\nunique_sentinel_beta\n").unwrap();
    let r = root.to_str().unwrap();
    let db = t.path().join("k.db");

    let first = report(&db, r, &[]);
    assert_eq!(first["indexed"], 2, "{first}");

    let count_sources = || {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let search = |query: &str| {
        let out = common::cli_cmd_for_db(&db)
            .args(["search", query])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8_lossy(&out).to_string()
    };

    assert_eq!(count_sources(), 2);
    assert!(search("unique_sentinel_alpha").contains("unique_sentinel_alpha"));

    // Exceed file count limit on a second scan (adds a third file).
    fs::write(root.join("c.md"), "# Gamma\nunique_sentinel_gamma\n").unwrap();
    let out = index(&db, r, &["--max-files", "2"])
        .failure()
        .get_output()
        .stdout
        .clone();
    assert!(String::from_utf8_lossy(&out).contains("--max-files"));
    assert_eq!(
        count_sources(),
        2,
        "rejected file-limit rescan must keep existing sources"
    );
    assert!(search("unique_sentinel_alpha").contains("unique_sentinel_alpha"));
    assert!(!search("unique_sentinel_gamma").contains("unique_sentinel_gamma"));

    // Exceed byte limit on a second scan.
    let out = index(&db, r, &["--max-mib", "0"])
        .failure()
        .get_output()
        .stdout
        .clone();
    assert!(String::from_utf8_lossy(&out).contains("--max-mib"));
    assert_eq!(
        count_sources(),
        2,
        "rejected byte-limit rescan must keep existing sources"
    );
    assert!(search("unique_sentinel_beta").contains("unique_sentinel_beta"));
}
