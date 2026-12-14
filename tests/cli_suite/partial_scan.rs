use assert_cmd::Command;
use serde_json::Value;
use std::fs;

#[test]
fn stats_status_and_corpora_report_a_partial_scan_until_it_completes() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    for i in 0..3 {
        fs::write(
            root.join(format!("seed_{i}.md")),
            format!("# Seed {i}\nok\n"),
        )
        .unwrap();
    }
    let db = t.path().join("k.db");
    let r = root.to_str().unwrap();

    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_NO_LIVE_FETCH", "1");
        c
    };
    let run = |args: &[&str]| -> Value {
        let out = footnote().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let initial = run(&[
        "--db",
        db.to_str().unwrap(),
        "index",
        "--root",
        r,
        "--allow",
        r,
    ]);
    assert_eq!(initial["previous_scan_partial"], false, "{initial}");

    for i in 0..250 {
        fs::write(
            root.join(format!("f{i:03}.md")),
            format!("# Doc {i}\ncontent {i}\n"),
        )
        .unwrap();
    }
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TRIGGER boom BEFORE INSERT ON sources WHEN NEW.path LIKE '%f150.md' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    )
    .unwrap();
    drop(c);

    let failed = footnote()
        .arg("--db")
        .arg(&db)
        .args(["index", "--root", r, "--allow", r])
        .output()
        .unwrap();
    assert!(!failed.status.success(), "{failed:?}");

    let stats = run(&["--db", db.to_str().unwrap(), "stats"]);
    let partial = stats["partial_scans"]
        .as_array()
        .expect("partial_scans array");
    assert_eq!(partial.len(), 1, "{stats}");
    assert!(
        partial[0]["root"].as_str().unwrap().ends_with("notes"),
        "{stats}"
    );
    assert!(partial[0]["started_at_ms"].is_u64(), "{stats}");

    let status = run(&["status"]);
    let status_row = status["products"]["library"]["corpora"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"].as_str() == Some(db.to_str().unwrap()))
        .expect("corpus in status");
    assert_eq!(
        status_row["partial_scans"].as_array().unwrap().len(),
        1,
        "{status}"
    );

    let corpora = run(&["corpora"]);
    let corpora_row = corpora["corpora"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"].as_str() == Some(db.to_str().unwrap()))
        .expect("corpus in corpora");
    assert_eq!(
        corpora_row["partial_scans"].as_array().unwrap().len(),
        1,
        "{corpora}"
    );

    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("DROP TRIGGER boom;").unwrap();
    drop(c);

    let recovered = run(&[
        "--db",
        db.to_str().unwrap(),
        "index",
        "--root",
        r,
        "--allow",
        r,
    ]);
    assert_eq!(recovered["previous_scan_partial"], true, "{recovered}");

    let stats_after = run(&["--db", db.to_str().unwrap(), "stats"]);
    assert_eq!(
        stats_after["partial_scans"],
        serde_json::json!([]),
        "{stats_after}"
    );

    let status_after = run(&["status"]);
    let status_row_after = status_after["products"]["library"]["corpora"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"].as_str() == Some(db.to_str().unwrap()))
        .unwrap();
    assert_eq!(
        status_row_after["partial_scans"],
        serde_json::json!([]),
        "{status_after}"
    );

    let corpora_after = run(&["corpora"]);
    let corpora_row_after = corpora_after["corpora"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"].as_str() == Some(db.to_str().unwrap()))
        .unwrap();
    assert_eq!(
        corpora_row_after["partial_scans"],
        serde_json::json!([]),
        "{corpora_after}"
    );
}
