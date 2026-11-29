//! #425: `docs list` and `corpora` report each corpus's keyword index; `docs reindex` and `corpora reindex` build it now.
#![cfg(feature = "library")]
use assert_cmd::Command;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

fn tantivy(db: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", db.display()))
}

/// #424: `corpora prune` (both modes) reports the keyword indexes interrupted builds left at a `.part` name as
/// `orphan_indexes`, and settles only those older than an hour (`find::sweep_orphan_indexes` is tested with a shorter
/// age): orphans made a moment ago, one whose `.part` database is being built and a database's own index all stay.
#[test]
fn prune_reports_orphan_indexes_and_keeps_recent_ones() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let run = |args: &[&str]| -> Value {
        let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_NO_LIVE_FETCH", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let (site, corpora) = (state.join("docs").join("acme"), state.join("corpora"));
    let folder = |dir: &Path, name: &str| -> PathBuf {
        let p = dir.join(name);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("seg"), b"x").unwrap();
        p
    };
    let kept = [
        folder(&site, "1.0.db.part.tantivy"),
        folder(&corpora, ".notes.db.4242.part.tantivy"),
        folder(&site, "2.0.db.part.tantivy"),
        folder(&site, "1.0.db.tantivy"),
    ];
    fs::write(site.join("2.0.db.part"), b"").unwrap();

    let dry = run(&["corpora", "prune", "--dry-run"]);
    assert_eq!(
        dry["orphan_indexes"],
        json!({"would_remove": 0, "would_free": 0, "would_adopt": 0}),
        "{dry}"
    );
    for args in [
        &["corpora", "prune"][..],
        &["corpora", "prune", "--missing"],
    ] {
        let done = run(args);
        assert_eq!(
            done["orphan_indexes"],
            json!({"removed": 0, "bytes_freed": 0, "adopted": 0}),
            "{done}"
        );
    }
    assert!(kept.iter().all(|p| p.join("seg").is_file()));
}

#[test]
fn listings_report_the_index_and_reindex_builds_it() {
    // Outside the system temp folder: corpora there are deliberately not recorded by `index`.
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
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
    let fails = |args: &[&str]| -> String {
        let out = footnote().args(args).output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    };
    let notes = t.path().join("notes");
    fs::create_dir(&notes).unwrap();
    fs::write(notes.join("a.md"), "# Pool\nConnections are reused.\n").unwrap();
    let from = notes.to_str().unwrap();

    let added = run(&[
        "docs",
        "add",
        "--from",
        from,
        "--site",
        "acme",
        "--version",
        "1.0",
        "--no-embed",
    ]);
    let db = PathBuf::from(added["db"].as_str().unwrap());
    let index_of = || run(&["docs", "list"])["docs"][0]["index"].clone();
    assert_eq!(index_of(), "built", "a fresh crawl's index moved with it");

    // The site's job spans the whole build, a folder's too: it ends after the index was written and moved (#425).
    let crawl_jobs = |state_of: &str| -> Vec<Value> {
        run(&["jobs"])["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|j| j["kind"] == "docs.crawl" && j["label"] == "acme" && j["state"] == state_of)
            .cloned()
            .collect()
    };
    let done = crawl_jobs("done");
    assert_eq!(done.len(), 1, "a `--from` build has its job");
    let ms = |p: &Path| {
        fs::metadata(p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let indexed_at = ms(&tantivy(&db, ".tantivy").join("footnote.json"));
    assert!(
        done[0]["updated"].as_u64().unwrap() >= indexed_at,
        "the job ended after the index was built: {done:?}"
    );
    let empty = t.path().join("empty");
    fs::create_dir(&empty).unwrap();
    fails(&[
        "docs",
        "add",
        "--from",
        empty.to_str().unwrap(),
        "--site",
        "acme",
        "--version",
        "0.1",
        "--no-embed",
    ]);
    assert_eq!(
        crawl_jobs("failed").len(),
        1,
        "a failed build ends its job too"
    );
    assert!(crawl_jobs("running").is_empty());

    // Deleted, with only an index left at the `.part` name: missing, and listing builds nothing.
    fs::remove_dir_all(tantivy(&db, ".tantivy")).unwrap();
    fs::create_dir_all(tantivy(&db, ".part.tantivy")).unwrap();
    assert_eq!(index_of(), "missing");
    assert!(!tantivy(&db, ".tantivy").exists(), "listing built nothing");

    // Refused while the site is crawled (a live `docs.crawl` job: this test process).
    let jobs = state.join("jobs");
    fs::create_dir_all(&jobs).unwrap();
    let crawl = jobs.join("1-1-acme.json");
    fs::write(
        &crawl,
        json!({"id": "1-1-acme", "kind": "docs.crawl", "label": "acme", "pid": std::process::id(),
            "state": "running", "started": 1, "updated": 1})
        .to_string(),
    )
    .unwrap();
    let msg = fails(&["docs", "reindex", "acme", "--version", "1.0"]);
    assert!(msg.contains("being crawled"), "{msg}");
    assert!(!tantivy(&db, ".tantivy").exists());
    fs::remove_file(&crawl).unwrap();

    // Two builds at once: both succeed, the index is built, and nothing is left at the `.part` name.
    let spawn = || {
        footnote()
            .args(["docs", "reindex", "acme", "--version", "1.0"])
            .output()
    };
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(spawn);
        let b = s.spawn(spawn);
        (a.join().unwrap().unwrap(), b.join().unwrap().unwrap())
    });
    for out in [&a, &b] {
        assert!(out.status.success(), "{out:?}");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        // The second waits for the first's lock, then finds the index built.
        assert_eq!(v["built"][0]["index"], "built", "{v}");
        assert_eq!(v["built"][0]["site"], "acme", "{v}");
    }
    assert_eq!(index_of(), "built");
    assert!(
        !tantivy(&db, ".part.tantivy").exists(),
        "no index left at the .part name"
    );
    assert!(!tantivy(&db, ".part.tantivy.lock").exists());
    let again = run(&["docs", "reindex", "acme"]);
    assert_eq!(again["built"][0]["was"], "built", "{again}");
    let msg = fails(&["docs", "reindex", "acme", "--version", "9.9"]);
    assert!(msg.contains("not in the docs cache"), "{msg}");

    // Every version gets its own result: one that cannot be built does not stop the next.
    run(&[
        "docs",
        "add",
        "--from",
        from,
        "--site",
        "acme",
        "--version",
        "2.0",
        "--no-embed",
    ]);
    fs::remove_dir_all(tantivy(&db, ".tantivy")).unwrap();
    fs::write(tantivy(&db, ".tantivy"), b"not a folder").unwrap();
    let both = run(&["docs", "reindex", "acme"]);
    let rows = both["built"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{both}");
    let by = |v: &str| rows.iter().find(|r| r["version"] == v).unwrap().clone();
    assert!(by("1.0")["error"].is_string(), "{both}");
    assert_eq!(by("2.0")["index"], "built", "{both}");
    let msg = fails(&["docs", "reindex", "acme", "--version", "1.0"]);
    assert!(msg.contains("acme@1.0"), "{msg}");
    fs::remove_file(tantivy(&db, ".tantivy")).unwrap();
    assert_eq!(
        run(&["docs", "reindex", "acme", "--version", "1.0"])["built"][0]["index"],
        "built"
    );

    // A doc site's database is refused by `corpora reindex`, with the command that builds it.
    let msg = fails(&["corpora", "reindex", db.to_str().unwrap()]);
    assert!(
        msg.contains("footnote docs reindex acme --version 1.0"),
        "{msg}"
    );

    // A folder corpus: its new index moved off the `.part` name, so it reads as built; `corpora reindex` rebuilds it.
    let folder = t.path().join("handbook");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("h.md"), "# Leave\nAsk your lead first.\n").unwrap();
    let indexed = footnote()
        .args(["corpora", "index"])
        .arg(&folder)
        .arg("--no-embed")
        .output()
        .unwrap();
    assert!(indexed.status.success(), "{indexed:?}");
    let indexed: Value = serde_json::from_slice(&indexed.stdout).unwrap();
    let folder_db = PathBuf::from(indexed["db"].as_str().unwrap());
    let corpora_index = || {
        let listed = run(&["corpora"]);
        let rows = listed["corpora"].as_array().unwrap().clone();
        let row = |p: &Path| {
            rows.iter()
                .find(|r| Path::new(r["path"].as_str().unwrap()) == p)
                .unwrap()["index"]
                .clone()
        };
        (row(&folder_db), row(&db))
    };
    let (folder_state, doc_state) = corpora_index();
    assert_eq!(folder_state, "built");
    assert_eq!(
        doc_state,
        Value::Null,
        "doc sites are reported by `docs list`"
    );
    let leftovers: Vec<_> = fs::read_dir(folder_db.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    fs::remove_dir_all(tantivy(&folder_db, ".tantivy")).unwrap();
    assert_eq!(corpora_index().0, "missing");
    let built = run(&["corpora", "reindex", folder_db.to_str().unwrap()]);
    assert_eq!(built["index"], "built", "{built}");
    assert_eq!(built["was"], "missing", "{built}");
    assert_eq!(corpora_index().0, "built");
    let msg = fails(&[
        "corpora",
        "reindex",
        t.path().join("other.db").to_str().unwrap(),
    ]);
    assert!(msg.contains("not a registered corpus"), "{msg}");
}
