//! `footnote find`: one search over the products that are in the build and switched on (goal 13).
use assert_cmd::Command;
use serde_json::Value;
use std::fs;

#[test]
fn find_searches_each_switched_on_product_and_says_why_one_has_nothing() {
    // Outside the system temp folder: corpora there are deliberately not recorded.
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state);
        c
    };
    let run = |args: &[&str]| -> Value {
        let out = footnote().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let product = |v: &Value, name: &str| {
        v["products"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["product"] == name)
            .unwrap()
            .clone()
    };

    // Nothing indexed yet: Library has no corpus to search, and says so.
    let v = run(&["find", "checkpoint"]);
    assert_eq!(product(&v, "library")["state"], "empty", "{v}");

    // Indexing a corpus records it, so status lists it and find searches it.
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("wal.md"),
        "# SQLite\n## WAL\nCheckpoint latency is amortized by batching writes.\n",
    )
    .unwrap();
    let db = t.path().join("k.db");
    let r = root.to_str().unwrap();
    footnote()
        .arg("--db")
        .arg(&db)
        .args(["index", "--root", r, "--allow", r])
        .assert()
        .success();
    let status = run(&["status"]);
    assert!(
        status["products"]["library"]["corpora"]
            .to_string()
            .contains("k.db"),
        "{status}"
    );
    let v = run(&["find", "checkpoint latency"]);
    let lib = product(&v, "library");
    assert_eq!(lib["state"], "ok", "{v}");
    assert!(
        lib["results"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("wal.md"),
        "{v}"
    );
    // Code looks symbols up by name: a phrase is not one.
    assert_eq!(product(&v, "code")["state"], "not_a_symbol", "{v}");
    // A word that matches nothing is "nothing found", not an error.
    assert_eq!(
        product(&run(&["find", "zebra"]), "library")["state"],
        "nothing_found"
    );

    // A corpus in the system temp folder (test runs, scratch indexes) is not recorded.
    let scratch = tempfile::tempdir().unwrap();
    let sdb = scratch.path().join("scratch.db");
    footnote()
        .arg("--db")
        .arg(&sdb)
        .args(["index", "--root", r, "--allow", r])
        .assert()
        .success();
    assert!(
        !run(&["status"])["products"]["library"]["corpora"]
            .to_string()
            .contains("scratch.db")
    );

    // A corpus deleted since it was indexed is skipped and counted, not an error.
    fs::remove_file(&db).unwrap();
    let lib = product(&run(&["find", "checkpoint"]), "library");
    assert_eq!(
        (lib["state"].as_str(), lib["missing"].as_u64()),
        (Some("empty"), Some(1)),
        "{lib}"
    );

    // A switched-off product is not searched.
    footnote()
        .args(["config", "set", "library.enabled", "false"])
        .assert()
        .success();
    let lib = product(&run(&["find", "checkpoint"]), "library");
    assert_eq!(
        (
            lib["state"].as_str(),
            lib["results"].as_array().unwrap().len()
        ),
        (Some("off"), 0)
    );

    // An empty query is refused.
    assert!(
        !footnote()
            .args(["find", "  "])
            .output()
            .unwrap()
            .status
            .success()
    );
}

/// `footnote corpora`: an existing corpus joins Search without re-indexing (even from a temp folder, since the user asked),
/// the memory database and missing files are refused, and removing keeps the database.
#[test]
fn corpora_are_added_and_removed_by_hand() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state);
        c
    };
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("wal.md"),
        "# WAL\nCheckpoint latency is amortized by batching writes.\n",
    )
    .unwrap();
    let db = t.path().join("k.db");
    let r = root.to_str().unwrap();
    footnote()
        .arg("--db")
        .arg(&db)
        .args(["index", "--root", r, "--allow", r])
        .assert()
        .success();
    let listed = |v: &[u8]| String::from_utf8_lossy(v).contains("k.db");
    assert!(
        !listed(&footnote().arg("corpora").output().unwrap().stdout),
        "temp corpora are not recorded on index"
    );

    footnote()
        .args(["corpora", "add"])
        .arg(&db)
        .assert()
        .success();
    assert!(listed(&footnote().arg("corpora").output().unwrap().stdout));
    let found: Value = serde_json::from_slice(
        &footnote()
            .args(["find", "checkpoint latency"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(found.to_string().contains("wal.md"), "{found}");

    let memory = state.join("memory.db");
    let note = serde_json::json!([{"text": "x memory", "kind": "fact", "scope": "global", "observed_at": "2026-11-17"}]);
    footnote()
        .arg("--db")
        .arg(&memory)
        .arg("remember")
        .write_stdin(note.to_string())
        .assert()
        .success();
    assert!(
        !footnote()
            .args(["corpora", "add"])
            .arg(&memory)
            .output()
            .unwrap()
            .status
            .success(),
        "memory db refused"
    );
    assert!(
        !footnote()
            .args(["corpora", "add"])
            .arg(t.path().join("none.db"))
            .output()
            .unwrap()
            .status
            .success()
    );

    footnote()
        .args(["corpora", "remove"])
        .arg(&db)
        .assert()
        .success();
    assert!(!listed(&footnote().arg("corpora").output().unwrap().stdout));
    assert!(db.exists(), "removing keeps the database");
}

#[test]
fn mcp_recall_with_all_searches_every_library_corpus() {
    // An agent wired to the memory server reaches the Library corpora too, without a server per corpus (#344).
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("wal.md"),
        "# SQLite\n## WAL\nCheckpoint latency is amortized by batching writes.\n",
    )
    .unwrap();
    let r = root.to_str().unwrap();
    Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .arg("--db")
        .arg(t.path().join("k.db"))
        .args(["index", "--root", r, "--allow", r])
        .assert()
        .success();
    // In-process MCP: `resident: false` keeps `mcp` from starting a daemon in this temp state dir.
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("memory.json"), r#"{"resident": false}"#).unwrap();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_recall","arguments":{"query":"checkpoint latency","all":true}}}"#,
        "\n",
    );
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_NO_LIVE_FETCH", "1")
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("mcp")
        .write_stdin(input)
        .output()
        .unwrap();
    let reply = String::from_utf8_lossy(&out.stdout);
    let last: Value = serde_json::from_str(reply.lines().last().unwrap()).unwrap();
    assert_eq!(last["result"]["isError"], false, "{reply}");
    let text = last["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("wal.md"), "{text}");
    assert!(text.contains("Checkpoint latency"), "{text}");
}

/// #670: every corpus answered `limit` hits, so 24 corpora gave `24 x limit` hits in registration order; the library now
/// answers with the best `limit` of them all, and the MCP answer drops the database paths.
#[test]
fn the_library_answers_with_the_best_hits_of_all_its_corpora_at_most_limit() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_NO_LIVE_FETCH", "1");
        c
    };
    for n in 0..4 {
        let root = t.path().join(format!("notes{n}"));
        fs::create_dir(&root).unwrap();
        for d in 0..3 {
            fs::write(
                root.join(format!("doc{d}.md")),
                format!("# Doc {n}.{d}\n## WAL\nCheckpoint latency number {n} {d} is amortized by batching writes.\n"),
            )
            .unwrap();
        }
        let r = root.to_str().unwrap();
        footnote()
            .arg("--db")
            .arg(t.path().join(format!("k{n}.db")))
            .args(["index", "--root", r, "--allow", r])
            .assert()
            .success();
    }
    let out = footnote()
        .args(["find", "checkpoint latency", "--limit", "2"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let library = v["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["product"] == "library")
        .unwrap();
    assert_eq!(library["corpora"], 4, "{v}");
    assert_eq!(library["results"].as_array().unwrap().len(), 2, "{v}");
    assert!(library["results"][0]["source"].is_string(), "{v}");

    // In-process MCP: `resident: false` keeps `mcp` from starting a daemon in this temp state dir.
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("memory.json"), r#"{"resident": false}"#).unwrap();
    let ask = |verbose: bool| -> String {
        let input = format!(
            "{}\n{}\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
            format_args!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"footnote_recall","arguments":{{"query":"checkpoint latency","all":true,"limit":2,"verbose":{verbose}}}}}}}"#
            ),
        );
        let out = footnote()
            .arg("--db")
            .arg(state.join("memory.db"))
            .arg("mcp")
            .write_stdin(input)
            .output()
            .unwrap();
        let reply = String::from_utf8_lossy(&out.stdout).to_string();
        let last: Value = serde_json::from_str(reply.lines().last().unwrap()).unwrap();
        assert_eq!(last["result"]["isError"], false, "{reply}");
        last["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let answer = |text: &str| -> Value { serde_json::from_str(text).unwrap() };
    let lean = answer(&ask(false));
    let hits = lean["products"][1]["results"].as_array().unwrap().clone();
    assert_eq!(hits.len(), 2, "{lean}");
    assert!(hits.iter().all(|h| h["source"].is_null()), "{lean}");
    assert!(hits.iter().all(|h| h["snippet"].is_string()), "{lean}");
    let full = answer(&ask(true));
    assert!(full["products"][1]["results"][0]["source"].is_string());
}

#[test]
fn corpora_add_rejects_arbitrary_sqlite_non_sqlite_and_fnbundle_without_mutating() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state);
        c
    };

    let text_db = t.path().join("notes.db");
    fs::write(&text_db, b"not a sqlite file at all").unwrap();
    let out = footnote()
        .args(["corpora", "add"])
        .arg(&text_db)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let msg = String::from_utf8_lossy(&out.stdout);
    assert!(msg.contains("not a Footnote corpus database"), "{msg}");

    let bundle_as_db = t.path().join("react.db");
    fs::write(&bundle_as_db, b"FNBUNDLE1\nfakebundle").unwrap();
    let out = footnote()
        .args(["corpora", "add"])
        .arg(&bundle_as_db)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let msg = String::from_utf8_lossy(&out.stdout);
    assert!(msg.contains("footnote docs install"), "{msg}");

    // Arbitrary third-party SQLite database: rejected cleanly and never modified.
    let foreign_db = t.path().join("foreign.db");
    {
        let c = rusqlite::Connection::open(&foreign_db).unwrap();
        c.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY, body TEXT); INSERT INTO items VALUES(1, 'hello');")
            .unwrap();
    }
    let before = fs::read(&foreign_db).unwrap();
    let out = footnote()
        .args(["corpora", "add"])
        .arg(&foreign_db)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let msg = String::from_utf8_lossy(&out.stdout);
    assert!(msg.contains("not a Footnote corpus database"), "{msg}");
    assert_eq!(fs::read(&foreign_db).unwrap(), before);
    assert!(!t.path().join("foreign.db-wal").exists());

    let listed = footnote().arg("corpora").output().unwrap();
    assert!(listed.status.success());
    let parsed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(parsed["corpora"].as_array().unwrap().is_empty(), "{parsed}");
}

#[cfg(feature = "library")]
#[test]
fn corpora_index_indexes_local_folders_offline_disambiguates_and_rejects_empty() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_NO_LIVE_FETCH", "1");
        c
    };

    let dir_a = t.path().join("team-a").join("docs");
    let dir_b = t.path().join("team-b").join("docs");
    let empty_dir = t.path().join("empty");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    fs::write(
        dir_a.join("runbook.md"),
        "# Alpha\nalpha_needle_token lives in team a.\n",
    )
    .unwrap();
    fs::write(
        dir_b.join("runbook.md"),
        "# Beta\nbeta_needle_token lives in team b.\n",
    )
    .unwrap();

    // Empty folder fails cleanly without leaving a corpus DB or registering anything.
    let empty_out = footnote()
        .args(["corpora", "index"])
        .arg(&empty_dir)
        .arg("--no-embed")
        .output()
        .unwrap();
    assert!(!empty_out.status.success());
    assert!(
        String::from_utf8_lossy(&empty_out.stdout).contains("no supported documents"),
        "{empty_out:?}"
    );

    let first: Value = serde_json::from_slice(
        &footnote()
            .args(["corpora", "index"])
            .arg(&dir_a)
            .arg("--no-embed")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(first["name"], "docs", "{first}");
    assert_eq!(first["indexed"], 1, "{first}");

    // Second folder sharing the same basename ("docs") gets a disambiguated filename.
    let second: Value = serde_json::from_slice(
        &footnote()
            .args(["corpora", "index"])
            .arg(&dir_b)
            .arg("--no-embed")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_ne!(first["db"], second["db"], "{first} vs {second}");

    // Re-indexing the first folder reuses the exact same DB file without duplicate registrations.
    let repeat: Value = serde_json::from_slice(
        &footnote()
            .args(["corpora", "index"])
            .arg(&dir_a)
            .arg("--no-embed")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(first["db"], repeat["db"]);

    let corpora: Value =
        serde_json::from_slice(&footnote().arg("corpora").output().unwrap().stdout).unwrap();
    assert_eq!(corpora["corpora"].as_array().unwrap().len(), 2, "{corpora}");

    let hit_a: Value = serde_json::from_slice(
        &footnote()
            .args(["find", "alpha_needle_token"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let hit_b: Value = serde_json::from_slice(
        &footnote()
            .args(["find", "beta_needle_token"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(hit_a.to_string().contains("runbook.md"), "{hit_a}");
    assert!(hit_b.to_string().contains("runbook.md"), "{hit_b}");
}

#[cfg(feature = "library")]
#[test]
fn disabling_crawler_blocks_online_crawl_refresh_and_auto_yes_while_offline_works() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state);
        c
    };

    // Loopback HTTP trap: must receive zero requests while `library.crawler_enabled = false`.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let (drain_tx, drain_rx) = mpsc::channel::<mpsc::Sender<()>>();
    let listener_thread = std::thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok((_stream, _)) => {
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    while let Ok(ack) = drain_rx.try_recv() {
                        let _ = ack.send(());
                    }
                    if stop_bg.load(Ordering::SeqCst) {
                        while listener.accept().is_ok() {
                            hits_bg.fetch_add(1, Ordering::SeqCst);
                        }
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let drain_listener = || {
        let (ack_tx, ack_rx) = mpsc::channel();
        drain_tx.send(ack_tx).unwrap();
        ack_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("listener thread did not drain pending connections in time");
    };

    footnote()
        .args(["config", "set", "library.crawler_enabled", "false"])
        .assert()
        .success();

    let url = format!("http://127.0.0.1:{port}/docs/");
    let crawl_out = footnote()
        .args(["crawl", &url, "--out"])
        .arg(t.path().join("pages"))
        .output()
        .unwrap();
    assert!(!crawl_out.status.success());
    assert!(String::from_utf8_lossy(&crawl_out.stdout).contains("crawler"));

    let add_out = footnote()
        .args(["docs", "add", &url, "--site", "blocked", "--no-embed"])
        .output()
        .unwrap();
    assert!(!add_out.status.success());
    assert!(String::from_utf8_lossy(&add_out.stdout).contains("crawler"));

    let refresh_out = footnote().args(["docs", "refresh"]).output().unwrap();
    assert!(!refresh_out.status.success());
    assert!(String::from_utf8_lossy(&refresh_out.stdout).contains("crawler"));

    #[cfg(feature = "code")]
    {
        let proj = t.path().join("proj");
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::write(proj.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        fs::write(
            proj.join("Cargo.toml"),
            "[package]\nname = \"proj\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let auto_out = footnote()
            .args(["docs", "auto", "--yes"])
            .arg(&proj)
            .output()
            .unwrap();
        assert!(!auto_out.status.success());
        assert!(String::from_utf8_lossy(&auto_out.stdout).contains("crawler"));
    }

    drain_listener();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "no HTTP request may fire when crawler is off"
    );

    // Confirm the synchronized listener reliably detects an injected connection.
    drop(
        std::net::TcpStream::connect(("127.0.0.1", port))
            .expect("failed to inject probe connection to listener"),
    );
    drain_listener();
    stop.store(true, Ordering::SeqCst);
    listener_thread.join().unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "listener must detect the single injected probe connection after draining and joining"
    );

    // Local offline indexing paths still work with `library.crawler_enabled = false`.
    let docs_dir = t.path().join("offline-docs");
    fs::create_dir(&docs_dir).unwrap();
    fs::write(
        docs_dir.join("guide.md"),
        "# Offline\noffline_docs_marker works without network.\n",
    )
    .unwrap();
    footnote()
        .args(["docs", "add", "--from"])
        .arg(&docs_dir)
        .args(["--site", "offline-site", "--no-embed"])
        .assert()
        .success();

    let local_dir = t.path().join("notes");
    fs::create_dir(&local_dir).unwrap();
    fs::write(
        local_dir.join("notes.md"),
        "# Local\nlocal_corpus_marker indexed strictly offline.\n",
    )
    .unwrap();
    footnote()
        .args(["corpora", "index"])
        .arg(&local_dir)
        .arg("--no-embed")
        .assert()
        .success();

    let f1: Value = serde_json::from_slice(
        &footnote()
            .args(["find", "offline_docs_marker"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let f2: Value = serde_json::from_slice(
        &footnote()
            .args(["find", "local_corpus_marker"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(f1.to_string().contains("guide.md"), "{f1}");
    assert!(f2.to_string().contains("notes.md"), "{f2}");
}

#[cfg(feature = "library")]
#[test]
fn index_without_db_uses_default_custom_and_policy_corpora_dir_and_blocks_escapes() {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let state = t.path().join("state");
    let policy = t.path().join("policy.json");
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", &policy);
        c
    };

    let notes_a = t.path().join("alpha-notes");
    fs::create_dir(&notes_a).unwrap();
    fs::write(
        notes_a.join("guide.md"),
        "# Alpha\npolicy_default_needle lives here.\n",
    )
    .unwrap();

    // Default: `footnote index <folder>` without `--db` stores in `<state>/corpora/` and records a job.
    let res_default: Value = serde_json::from_slice(
        &footnote()
            .args(["index"])
            .arg(&notes_a)
            .arg("--no-embed")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let db_default = std::path::PathBuf::from(res_default["db"].as_str().unwrap());
    assert!(
        db_default.starts_with(state.join("corpora")),
        "{res_default}"
    );
    assert!(db_default.is_file(), "{res_default}");
    assert_eq!(res_default["policy_locked"], false, "{res_default}");
    let jobs: Value =
        serde_json::from_slice(&footnote().arg("jobs").output().unwrap().stdout).unwrap();
    assert!(
        jobs["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["kind"] == "library.index"),
        "{jobs}"
    );

    // Custom `library.corpora_dir`: routes indexing there and reports it in `corpora`.
    let custom_dir = t.path().join("custom-corpora");
    footnote()
        .args(["config", "set", "library.corpora_dir"])
        .arg(&custom_dir)
        .assert()
        .success();
    let notes_b = t.path().join("beta-notes");
    fs::create_dir(&notes_b).unwrap();
    fs::write(
        notes_b.join("guide.md"),
        "# Beta\npolicy_custom_needle lives here.\n",
    )
    .unwrap();
    let res_custom: Value = serde_json::from_slice(
        &footnote()
            .args(["index"])
            .arg(&notes_b)
            .arg("--no-embed")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let db_custom = std::path::PathBuf::from(res_custom["db"].as_str().unwrap());
    assert!(db_custom.starts_with(&custom_dir), "{res_custom}");
    let listed: Value =
        serde_json::from_slice(&footnote().arg("corpora").output().unwrap().stdout).unwrap();
    assert_eq!(listed["corpora_dir_locked"], false, "{listed}");
    assert_eq!(
        std::path::PathBuf::from(listed["corpora_dir"].as_str().unwrap()),
        custom_dir,
        "{listed}"
    );

    // Policy lock: `corpora index` and `footnote index` both write to policy dir; escapes are blocked.
    let policy_dir = t.path().join("policy-corpora");
    fs::create_dir(&policy_dir).unwrap();
    fs::write(
        &policy,
        serde_json::json!({
            "options": {
                "library.corpora_dir": {
                    "value": policy_dir.to_str().unwrap(),
                    "reason": "managed laptops lock corpora location"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let notes_c = t.path().join("gamma-notes");
    fs::create_dir(&notes_c).unwrap();
    fs::write(
        notes_c.join("guide.md"),
        "# Gamma\npolicy_locked_needle lives here.\n",
    )
    .unwrap();
    let res_policy: Value = serde_json::from_slice(
        &footnote()
            .args(["corpora", "index"])
            .arg(&notes_c)
            .arg("--no-embed")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let db_policy = std::path::PathBuf::from(res_policy["db"].as_str().unwrap());
    assert!(db_policy.starts_with(&policy_dir), "{res_policy}");
    assert_eq!(res_policy["policy_locked"], true, "{res_policy}");

    // Explicit `--db` outside `policy_dir` or using `..` traversal is refused before creating the file.
    let outside_db = t.path().join("outside").join("rogue.db");
    let outside_out = footnote()
        .arg("--db")
        .arg(&outside_db)
        .args(["index"])
        .arg(&notes_c)
        .output()
        .unwrap();
    assert!(!outside_out.status.success());
    assert!(!outside_db.exists(), "rogue db must not be created");

    let traversal_db = policy_dir.join("..").join("outside.db");
    let trav_out = footnote()
        .arg("--db")
        .arg(&traversal_db)
        .args(["index"])
        .arg(&notes_c)
        .output()
        .unwrap();
    assert!(!trav_out.status.success());
    assert!(!t.path().join("outside.db").exists());

    // Symlink (Unix) / directory junction (Windows) inside `policy_dir` pointing outside is blocked.
    let link_outside = t.path().join("real-outside");
    fs::create_dir(&link_outside).unwrap();
    let junction = policy_dir.join("escape-link");
    #[cfg(windows)]
    {
        // cmd reads `/x` in a forward-slash path as a switch, so use backslashes.
        let win = |p: &std::path::Path| p.to_string_lossy().replace('/', "\\");
        let out = Command::new("cmd")
            .args(["/C", "mklink", "/J", &win(&junction), &win(&link_outside)])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mklink /J failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&link_outside, &junction).unwrap();

    let link_db = junction.join("escaped.db");
    let link_out = footnote()
        .arg("--db")
        .arg(&link_db)
        .args(["index"])
        .arg(&notes_c)
        .output()
        .unwrap();
    assert!(!link_out.status.success(), "{link_out:?}");
    assert!(!link_outside.join("escaped.db").exists());
}
