use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path};

mod common;

fn cmd(db: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    c.arg("--db").arg(db).args(args);
    c
}
fn run(db: &Path, args: &[&str], stdin: Option<Value>) -> Value {
    let mut c = cmd(db, args);
    if let Some(v) = stdin {
        c.write_stdin(v.to_string());
    }
    serde_json::from_slice(&c.assert().success().get_output().stdout).unwrap()
}
fn fails(db: &Path, args: &[&str], stdin: Value) -> String {
    let out = cmd(db, args)
        .write_stdin(stdin.to_string())
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}
fn mem(text: &str, kind: &str, scope: &str, date: &str) -> Value {
    json!({"text": text, "kind": kind, "scope": scope, "observed_at": date})
}
fn texts(v: &Value) -> Vec<String> {
    v["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn memories_are_scoped_deduplicated_superseded_and_forgotten() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("memory.db");
    let stored = run(
        &db,
        &["remember"],
        Some(json!([
            mem(
                "Always show relative % gaps in benchmark tables.",
                "preference",
                "global",
                "2026-11-13"
            ),
            mem(
                "Footnote v1.2 was released on 2026-11-03.",
                "fact",
                "footnote",
                "2026-11-04"
            ),
            mem(
                "Cargo looked missing: Rust is in Program Files, not on the shell PATH.",
                "fix",
                "footnote",
                "2026-11-14"
            ),
            mem(
                "Northwind uses the internal mirror for every package install.",
                "fact",
                "northwind",
                "2026-11-10"
            ),
        ])),
    );
    assert_eq!(stored["stored"].as_array().unwrap().len(), 4);
    // The same memory again is a duplicate, not a second row.
    let again = run(
        &db,
        &["remember"],
        Some(json!([mem(
            "Always show relative % gaps in benchmark tables.",
            "preference",
            "global",
            "2026-11-13"
        )])),
    );
    assert_eq!(again["duplicates"], 1);

    // Pack: the global preference first, this project's memories next, never another project's.
    let pack = run(
        &db,
        &["memory-pack", "--full", "--project", "footnote"],
        None,
    );
    let p = texts(&pack);
    assert_eq!(p[0], "Always show relative % gaps in benchmark tables.");
    assert_eq!(p.len(), 3);
    assert!(!p.iter().any(|x| x.contains("Northwind")));

    // Recall is scoped the same way.
    let r = run(
        &db,
        &[
            "memory-recall",
            "package install mirror",
            "--project",
            "footnote",
        ],
        None,
    );
    assert!(!texts(&r).iter().any(|x| x.contains("Northwind")));
    let r = run(
        &db,
        &[
            "memory-recall",
            "package install mirror",
            "--project",
            "northwind",
        ],
        None,
    );
    assert!(texts(&r)[0].contains("Northwind"));

    // Hits say they are agent memories, with kind, scope and date in the heading.
    let release = run(
        &db,
        &["memory-recall", "released", "--project", "footnote"],
        None,
    );
    let id = release["memories"][0]["id"].as_i64().unwrap();
    let hit = run(&db, &["get", &id.to_string()], None);
    assert_eq!(hit["freshness"], "agent_memory");
    assert_eq!(hit["heading"], "fact · footnote · 2026-11-04");

    // A correction supersedes the old fact: only the new one is recalled.
    run(
        &db,
        &["remember"],
        Some(
            json!([{"text": "Footnote v1.2 was released on 2026-11-05.", "kind": "fact", "scope": "footnote", "observed_at": "2026-11-14", "supersedes": id}]),
        ),
    );
    let r = texts(&run(
        &db,
        &["memory-recall", "released", "--project", "footnote"],
        None,
    ));
    assert!(
        r.iter().any(|x| x.contains("2026-11-05")) && !r.iter().any(|x| x.contains("2026-11-03"))
    );

    // Forget removes it from recall and from the pack.
    let fix = run(
        &db,
        &["memory-recall", "cargo PATH", "--project", "footnote"],
        None,
    )["memories"][0]["id"]
        .as_i64()
        .unwrap();
    run(&db, &["forget", &fix.to_string()], None);
    assert!(
        !texts(&run(
            &db,
            &["memory-pack", "--full", "--project", "footnote"],
            None
        ))
        .iter()
        .any(|x| x.contains("Cargo"))
    );

    // Invalid input is refused.
    assert!(
        fails(
            &db,
            &["remember"],
            json!([mem("x", "opinion", "global", "2026-11-14")])
        )
        .contains("kind")
    );
    assert!(
        fails(
            &db,
            &["remember"],
            json!([mem("x", "fact", "global", "14/11/2026")])
        )
        .contains("YYYY-MM-DD")
    );
}

#[test]
fn corpus_and_memory_databases_never_mix() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.md"), "# A\nsome text\n").unwrap();
    let r = root.to_str().unwrap();
    let corpus = t.path().join("corpus.db");
    run(&corpus, &["index", "--root", r, "--allow", r], None);
    let before = fs::read(&corpus).unwrap();
    assert!(
        fails(
            &corpus,
            &["remember"],
            json!([mem("x", "fact", "global", "2026-11-14")])
        )
        .contains("corpus")
    );
    assert_eq!(
        fs::read(&corpus).unwrap(),
        before,
        "a refused remember must not touch the corpus"
    );

    let memory = t.path().join("memory.db");
    run(
        &memory,
        &["remember"],
        Some(json!([mem("y", "fact", "global", "2026-11-14")])),
    );
    let out = cmd(&memory, &["index", "--root", r, "--allow", r])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    assert!(String::from_utf8(out).unwrap().contains("memory database"));
}

#[test]
fn agents_can_remember_over_mcp_but_never_into_a_corpus() {
    let t = tempfile::tempdir().unwrap();
    let call = |db: &Path, tool: &str, args: Value| -> Value {
        let lines = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
        ];
        let input: String = lines.iter().map(|v| format!("{v}\n")).collect();
        let out = cmd(db, &["serve", "--mcp"])
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let last = String::from_utf8(out)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_string();
        serde_json::from_str::<Value>(&last).unwrap()["result"].clone()
    };
    let memory = t.path().join("memory.db");
    let ok = call(
        &memory,
        "footnote_remember",
        json!({"memories": [mem("Prefers French answers.", "preference", "global", "2026-11-14")]}),
    );
    assert_eq!(ok["isError"], false, "{ok}");
    // A global preference from an agent waits for the user's review (#207): no agent sees it until it is approved.
    assert!(texts(&run(&memory, &["memory-pack", "--full"], None)).is_empty());
    // memory-review reads the state folder's database, which is this test's folder.
    let review: Value = serde_json::from_slice(
        &cmd(&memory, &["memory-review"])
            .env("FOOTNOTE_STATE_DIR", t.path())
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(review["counts"]["pending"], 1, "{review}");
    let id = review["pending"][0]["id"].as_i64().unwrap().to_string();
    run(&memory, &["memory-restore", &id], None);
    assert_eq!(
        texts(&run(&memory, &["memory-pack", "--full"], None)),
        ["Prefers French answers."]
    );
    // A pending correction leaves the old preference live until the user approves it.
    let mut fix = mem(
        "Prefers English answers.",
        "preference",
        "global",
        "2026-11-15",
    );
    fix["supersedes"] = json!(id.parse::<i64>().unwrap());
    let saved = call(&memory, "footnote_remember", json!({"memories": [fix]}));
    let new_id: Value =
        serde_json::from_str(saved["content"][0]["text"].as_str().unwrap()).unwrap();
    let new_id = new_id["stored"][0]["id"].as_i64().unwrap().to_string();
    assert_eq!(
        texts(&run(&memory, &["memory-pack", "--full"], None)),
        ["Prefers French answers."]
    );
    run(&memory, &["memory-restore", &new_id], None);
    assert_eq!(
        texts(&run(&memory, &["memory-pack", "--full"], None)),
        ["Prefers English answers."]
    );
    // A global fact from an agent is live at once.
    call(
        &memory,
        "footnote_remember",
        json!({"memories": [mem("Ships on Windows first.", "fact", "global", "2026-11-14")]}),
    );
    assert!(
        texts(&run(&memory, &["memory-pack", "--full"], None))
            .contains(&"Ships on Windows first.".to_string())
    );
    // Each memory says who wrote it (#207): an agent over MCP, or a person at the command line.
    run(
        &memory,
        &["remember"],
        Some(json!([mem("Uses Rust.", "fact", "global", "2026-11-14")])),
    );
    let pack = run(&memory, &["memory-pack", "--full"], None);
    let origins: Vec<(&str, &str)> = pack["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["text"].as_str().unwrap(),
                m["origin"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert!(
        origins.contains(&("Prefers English answers.", "mcp"))
            && origins.contains(&("Uses Rust.", "cli")),
        "{pack}"
    );

    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.md"), "# A\nsome text\n").unwrap();
    let r = root.to_str().unwrap();
    let corpus = t.path().join("corpus.db");
    run(&corpus, &["index", "--root", r, "--allow", r], None);
    let before = fs::read(&corpus).unwrap();
    let refused = call(
        &corpus,
        "footnote_remember",
        json!({"memories": [mem("x", "fact", "global", "2026-11-14")]}),
    );
    assert_eq!(refused["isError"], true);
    let refused = call(&corpus, "footnote_forget", json!({"id": 1}));
    assert_eq!(refused["isError"], true);
    assert_eq!(fs::read(&corpus).unwrap(), before);
}

#[test]
fn rescope_moves_a_project_and_keeps_duplicate_detection() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("memory.db");
    run(
        &db,
        &["remember"],
        Some(json!([
            mem("Builds use cargo xtask.", "fact", "oldname", "2026-11-15"),
            mem("Prefers tables.", "preference", "oldname", "2026-11-15"),
            mem(
                "Always answer in French.",
                "preference",
                "global",
                "2026-11-15"
            ),
            mem("Prefers tables.", "preference", "newname", "2026-11-15"),
        ])),
    );
    let moved = run(
        &db,
        &["memory-rescope", "--from", "oldname", "--to", "newname"],
        None,
    );
    assert_eq!(moved["moved"], 1, "{moved}");
    assert_eq!(
        moved["kept_duplicates"].as_array().unwrap().len(),
        1,
        "the twin under newname stays apart"
    );
    let pack = run(
        &db,
        &["memory-pack", "--full", "--project", "newname"],
        None,
    );
    let all = texts(&pack).join("\n");
    assert!(
        all.contains("cargo xtask") && all.contains("French"),
        "{pack}"
    );
    // Saving the moved memory again under its new scope is recognised as a duplicate.
    let again = run(
        &db,
        &["remember"],
        Some(json!([mem(
            "Builds use cargo xtask.",
            "fact",
            "newname",
            "2026-11-15"
        )])),
    );
    assert_eq!(again["duplicates"], 1, "{again}");
    assert!(
        fails(
            &db,
            &["memory-rescope", "--from", "a", "--to", "a"],
            json!(null)
        )
        .contains("different")
    );
}

#[test]
fn tags_narrow_recall_before_ranking_and_untagged_memories_stay_candidates() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("memory.db");
    let tagged = |text: &str, tags: Value| {
        let mut m = mem(text, "fix", "footnote", "2026-11-16");
        m["tags"] = tags;
        m
    };
    let stored = run(
        &db,
        &["remember"],
        Some(json!([
            tagged(
                "The daemon socket on Windows needs a named pipe",
                json!(["windows", "daemon"])
            ),
            tagged(
                "The daemon socket on Linux is a Unix domain socket",
                json!(["linux", "daemon"])
            ),
            mem(
                "The daemon socket path lives in the state folder",
                "fact",
                "footnote",
                "2026-11-16"
            ),
            mem(
                "The daemon socket of the other project is a TCP port",
                "fact",
                "other",
                "2026-11-16"
            ),
        ])),
    );
    assert_eq!(stored["stored"][0]["tags"], json!(["daemon", "windows"]));
    let linux_id = stored["stored"][1]["id"].as_i64().unwrap().to_string();

    let recall = |extra: &[&str]| {
        let mut args = vec![
            "memory-recall",
            "daemon socket",
            "--project",
            "footnote",
            "--limit",
            "5",
        ];
        args.extend_from_slice(extra);
        texts(&run(&db, &args, None))
    };
    // Other projects never compete; the tag keeps windows and the untagged memory, drops linux.
    let all = recall(&[]);
    assert_eq!(all.len(), 3, "{all:?}");
    let windows = recall(&["--tag", "windows"]);
    assert_eq!(windows.len(), 2, "{windows:?}");
    assert!(windows.iter().all(|t| !t.contains("Linux")), "{windows:?}");

    // Tags change later: the Linux fix also turns out to apply on Windows.
    let retagged = run(
        &db,
        &[
            "memory-tag",
            &linux_id,
            "--add",
            "windows",
            "--remove",
            "linux",
        ],
        None,
    );
    assert_eq!(retagged["tags"], json!(["daemon", "windows"]));
    assert_eq!(recall(&["--tag", "windows"]).len(), 3);
    let listed = run(&db, &["memory-list"], None);
    assert!(
        listed["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["tags"] == json!(["daemon", "windows"]))
    );

    // Tag engine: tags named as whole words in the query filter on their own; none named, no filter.
    let inferred = run(
        &db,
        &[
            "memory-recall",
            "why does the daemon fail on Windows?",
            "--project",
            "footnote",
            "--limit",
            "5",
            "--infer-tags",
        ],
        None,
    );
    assert_eq!(
        inferred["tags_used"],
        json!(["daemon", "windows"]),
        "{inferred}"
    );
    let plain = run(
        &db,
        &[
            "memory-recall",
            "socket path",
            "--project",
            "footnote",
            "--limit",
            "5",
            "--infer-tags",
        ],
        None,
    );
    assert_eq!(plain["tags_used"], json!([]));
    assert_eq!(plain["candidates"], 3);

    // Validation: bad shape and more than ten tags are refused; nothing is stored.
    assert!(
        fails(
            &db,
            &["remember"],
            json!([tagged("x", json!(["Not Valid"]))])
        )
        .contains("lowercase")
    );
    let eleven: Vec<String> = (0..11).map(|i| format!("t{i}")).collect();
    assert!(fails(&db, &["remember"], json!([tagged("y", json!(eleven))])).contains("at most 10"));
}

#[cfg(feature = "memory")]
#[test]
fn memories_anchored_to_code_are_found_by_symbol_or_file() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("memory.db");
    let mut a = mem(
        "The usage reader counts Codex limits.",
        "fact",
        "footnote",
        "2026-11-17",
    );
    a["code"] = json!(["src\\usage.rs", "./claude_line"]);
    let stored = run(
        &db,
        &["remember"],
        Some(json!([
            a,
            mem("Unanchored note.", "fact", "footnote", "2026-11-17")
        ])),
    );
    assert_eq!(
        stored["stored"][0]["code"],
        json!(["claude_line", "src/usage.rs"])
    );
    let c = rusqlite::Connection::open(&db).unwrap();
    let by = |anchors: &[&str]| {
        let anchors: Vec<String> = anchors.iter().map(|s| s.to_string()).collect();
        footnote_memory::anchored(&c, &anchors, 5).unwrap()
    };
    assert_eq!(by(&["src/usage.rs"]).len(), 1);
    assert_eq!(by(&["claude_line", "src/usage.rs"]).len(), 1); // one memory, listed once
    assert!(by(&["src/find.rs"]).is_empty());
    let under = |f: &str| footnote_memory::anchored_under(&c, f, None, 5).unwrap().0;
    assert_eq!(
        (
            under("src"),
            under("sr"),
            under("src/usage.rs"),
            under("crates")
        ),
        (1, 0, 1, 0)
    );
    let id = stored["stored"][0]["id"].as_i64().unwrap().to_string();
    run(&db, &["forget", &id], None);
    assert!(
        by(&["src/usage.rs"]).is_empty(),
        "a forgotten memory is not returned"
    );
    let mut bad = mem("x", "fact", "footnote", "2026-11-17");
    bad["code"] = json!("src/usage.rs");
    assert!(fails(&db, &["remember"], json!([bad])).contains("`code` must be an array"));
}

#[cfg(feature = "memory")]
#[test]
fn anchored_in_scope_respects_project_boundaries_and_prefers_fixes() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("memory.db");
    let mut fact_fn = mem(
        "Fact about main entrypoint.",
        "fact",
        "footnote",
        "2026-11-18",
    );
    fact_fn["code"] = json!(["src/main.rs"]);
    let mut fix_fn = mem(
        "Fix: moved 8MB stack thread to main.",
        "fix",
        "footnote",
        "2026-11-17",
    );
    fix_fn["code"] = json!(["src/main.rs"]);
    let mut global_fix = mem(
        "Global fix on shared helper.",
        "fix",
        "global",
        "2026-11-16",
    );
    global_fix["code"] = json!(["src/main.rs"]);
    let mut other_fix = mem(
        "Other project crash in main.",
        "fix",
        "other-repo",
        "2026-11-20",
    );
    other_fix["code"] = json!(["src/main.rs"]);
    run(
        &db,
        &["remember"],
        Some(json!([fact_fn, fix_fn, global_fix, other_fix])),
    );
    let c = rusqlite::Connection::open(&db).unwrap();
    let hits =
        footnote_memory::anchored_in_scope(&c, &["./src\\main.rs".into()], Some("footnote"), 10)
            .unwrap();
    assert_eq!(hits.len(), 3, "{hits:?}");
    assert!(hits.iter().all(|h| h["scope"] != "other-repo"), "{hits:?}");
    assert_eq!(hits[0]["kind"], "fix", "{hits:?}");
    assert_eq!(hits[1]["kind"], "fix", "{hits:?}");
    assert_eq!(hits[2]["kind"], "fact", "{hits:?}");
    assert_eq!(hits[0]["match"], "anchor", "{hits:?}");
}

#[test]
fn an_mcp_client_cannot_load_a_model_folder_of_its_choosing() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    // A folder that brings its own manifest: the encoder would check the files against hashes the client chose.
    let planted = t.path().join("planted");
    fs::create_dir(&planted).unwrap();
    fs::write(planted.join("manifest.json"), r#"{"runtime":"onnx"}"#).unwrap();
    let call = |model: Value| -> Value {
        let lines = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_remember","arguments":
                {"memories": [mem("x", "fact", "global", "2026-11-18")], "model": model}}}),
        ];
        let input: String = lines.iter().map(|v| format!("{v}\n")).collect();
        let out = cmd(&t.path().join("memory.db"), &["serve", "--mcp"])
            .env("FOOTNOTE_STATE_DIR", &state)
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let last = String::from_utf8(out)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_string();
        serde_json::from_str::<Value>(&last).unwrap()["result"].clone()
    };
    for model in [
        json!(planted.to_str().unwrap()),
        json!([planted.to_str().unwrap()]),
        json!("not-installed"),
        json!(".."),
        json!(state.join("models").join("..").to_str().unwrap()),
    ] {
        let refused = call(model.clone());
        assert_eq!(refused["isError"], true, "{model}: {refused}");
        assert!(
            refused.to_string().contains("installed model"),
            "{model}: {refused}"
        );
    }
}

#[test]
fn scoped_recall_keeps_a_match_below_the_global_shortlist() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memories.db");
    let date = "2026-11-20";
    run(
        &db,
        &["remember"],
        Some(json!([mem(
            "The north project checkpoint policy is recorded in its maintenance guide.",
            "fact",
            "north",
            date
        )])),
    );
    for batch in 0..13 {
        let rows: Vec<_> = (0..50)
            .map(|i| {
                mem(
                    &format!("checkpoint checkpoint {}", batch * 50 + i),
                    "fact",
                    "south",
                    date,
                )
            })
            .collect();
        run(&db, &["remember"], Some(json!(rows)));
    }
    let recalled = run(
        &db,
        &["memory-recall", "checkpoint", "--project", "north"],
        None,
    );
    assert_eq!(recalled["candidates"], 1);
    assert_eq!(recalled["memories"].as_array().unwrap().len(), 1);
    assert_eq!(recalled["memories"][0]["scope"], "north");
}

#[test]
fn user_scoped_save_naming_current_project_routes_to_project() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let project_dir = dir.path().join("northwind");
    fs::create_dir(&project_dir).unwrap();
    common::init_git_repo(&project_dir);

    // MCP `serve --mcp` in `northwind` routes a `user`-scoped save mentioning Northwind to `northwind`,
    // while keeping a truly cross-project `user` preference in `global` (pending review).
    let lines = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_remember","arguments":{"memories":[
            mem("Northwind uses the internal mirror for every build.", "preference", "user", "2026-11-24"),
            mem("Always answer in short bullet lists.", "preference", "user", "2026-11-24")
        ]}}}),
    ];
    let input: String = lines.iter().map(|v| format!("{v}\n")).collect();
    let out = cmd(&db, &["serve", "--mcp"])
        .current_dir(&project_dir)
        .write_stdin(input)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let last = String::from_utf8(out)
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .to_string();
    let rpc: Value = serde_json::from_str(&last).unwrap();
    assert_eq!(rpc["result"]["isError"], false, "{rpc}");
    let report: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(report["routed"], 1, "{report}");
    let stored = report["stored"].as_array().unwrap();
    assert_eq!(stored.len(), 2, "{report}");
    assert_eq!(stored[0]["scope"], "northwind", "{report}");
    assert_eq!(stored[0]["routed_from"], "user", "{report}");
    assert!(
        stored[0]["pending_review"].is_null(),
        "project preference is live at once: {report}"
    );
    assert_eq!(stored[1]["scope"], "global", "{report}");
    assert!(stored[1]["routed_from"].is_null(), "{report}");
    assert_eq!(stored[1]["pending_review"], true, "{report}");

    // The routed memory is visible in `northwind` and absent from an unrelated project.
    let north = texts(&run(
        &db,
        &["memory-pack", "--full", "--project", "northwind"],
        None,
    ));
    assert!(
        north.iter().any(|t| t.contains("Northwind")),
        "expected routed memory in northwind: {north:?}"
    );
    let other = texts(&run(
        &db,
        &["memory-pack", "--full", "--project", "southwind"],
        None,
    ));
    assert!(
        !other.iter().any(|t| t.contains("Northwind")),
        "routed memory must not leak into unrelated project: {other:?}"
    );
}

#[test]
fn rescope_by_id_moves_selected_memories_and_is_reversible() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let saved = run(
        &db,
        &["remember"],
        Some(json!([
            mem(
                "Alpha project builds with ninja.",
                "fact",
                "user",
                "2026-11-24"
            ),
            mem("Keep answers concise.", "preference", "user", "2026-11-24"),
        ])),
    );
    let id_alpha = saved["stored"][0]["id"].as_i64().unwrap();
    let id_alpha_s = id_alpha.to_string();

    let moved = run(
        &db,
        &["memory-rescope", "--id", &id_alpha_s, "--to", "alpha"],
        None,
    );
    assert_eq!(moved["moved"], 1, "{moved}");
    assert_eq!(moved["items"][0]["from"], "global", "{moved}");
    assert_eq!(moved["items"][0]["to"], "alpha", "{moved}");

    let hit = run(&db, &["get", &id_alpha_s], None);
    assert_eq!(hit["heading"], "fact · alpha · 2026-11-24");

    let globals = run(&db, &["memory-list", "--project", "user"], None);
    assert_eq!(globals["total"], 1, "{globals}");
    assert_eq!(globals["memories"][0]["text"], "Keep answers concise.");

    // Reversible: move back to user/global.
    let back = run(
        &db,
        &["memory-rescope", "--id", &id_alpha_s, "--to", "user"],
        None,
    );
    assert_eq!(back["moved"], 1, "{back}");
    let globals = run(&db, &["memory-list", "--project", "global"], None);
    assert_eq!(globals["total"], 2, "{globals}");
}

#[test]
fn footnote_remember_omits_possible_supersedes_without_embeddings() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::create_dir(&state).unwrap();
    let db = state.join("memory.db");
    let call = |memories: Value| -> Value {
        let lines = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_remember","arguments":{"memories": memories}}}),
        ];
        let input: String = lines.iter().map(|v| format!("{v}\n")).collect();
        let out = cmd(&db, &["serve", "--mcp"])
            .env("FOOTNOTE_STATE_DIR", &state)
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let last = String::from_utf8(out)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_string();
        let rpc: Value = serde_json::from_str(&last).unwrap();
        assert_eq!(rpc["result"]["isError"], false, "{rpc}");
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    let r1 = call(json!([mem(
        "Staging database port is 5433 for orchard.",
        "fact",
        "orchard",
        "2026-11-01"
    )]));
    assert!(r1["stored"][0].get("possible_supersedes").is_none(), "{r1}");

    let r2 = call(json!([mem(
        "Staging database port is 5434 for orchard.",
        "fact",
        "orchard",
        "2026-11-25"
    )]));
    assert!(
        r2["stored"][0].get("possible_supersedes").is_none(),
        "possible_supersedes must be omitted when no embeddings are configured: {r2}"
    );
}

#[test]
fn footnote_remember_returns_scoped_possible_supersedes_with_model_when_available() {
    let model = std::env::var_os("FOOTNOTE_TEST_MODEL")
        .map(std::path::PathBuf::from)
        .filter(|p| p.join("manifest.json").is_file())
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("artifacts/models/minilm")
        });
    if !model.join("manifest.json").is_file() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let models_dir = state.join("models/test-model");
    fs::create_dir_all(&models_dir).unwrap();
    for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
        if model.join(name).is_file() {
            fs::copy(model.join(name), models_dir.join(name)).unwrap();
        }
    }
    fs::write(
        state.join("memory.json"),
        json!({"models": [models_dir]}).to_string(),
    )
    .unwrap();
    let db = state.join("memory.db");

    // Seed an active project memory, an identical other-project memory, and a personal memory (CLI).
    let seeded = run(
        &db,
        &["remember", "--model", models_dir.to_str().unwrap()],
        Some(json!([
            mem(
                "Staging database port is 5433 for orchard.",
                "fact",
                "orchard",
                "2026-11-01"
            ),
            mem(
                "Staging database port is 5433 for orchard.",
                "fact",
                "other-proj",
                "2026-11-01"
            ),
            mem(
                "Staging database port is 5433 for orchard.",
                "fact",
                "personal",
                "2026-11-01"
            ),
        ])),
    );
    let orchard_old_id = seeded["stored"][0]["id"].as_i64().unwrap();

    let mcp_remember = |memories: Value| -> Value {
        let lines = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_remember","arguments":{"memories": memories}}}),
        ];
        let input: String = lines.iter().map(|v| format!("{v}\n")).collect();
        let out = cmd(&db, &["serve", "--mcp"])
            .env("FOOTNOTE_STATE_DIR", &state)
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let last = String::from_utf8(out)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_string();
        let rpc: Value = serde_json::from_str(&last).unwrap();
        assert_eq!(rpc["result"]["isError"], false, "{rpc}");
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    // Contradicting memory in `orchard` hints ONLY `orchard_old_id` (not other-proj or personal).
    let updated = mcp_remember(json!([mem(
        "Staging database port is 5434 for orchard.",
        "fact",
        "orchard",
        "2026-11-25"
    )]));
    let hints = updated["stored"][0]["possible_supersedes"]
        .as_array()
        .expect("expected possible_supersedes hint");
    assert_eq!(hints.len(), 1, "{updated}");
    assert_eq!(hints[0]["id"], orchard_old_id);
    assert_eq!(hints[0]["observed_at"], "2026-11-01");
    assert!(hints[0]["excerpt"].as_str().unwrap().contains("5433"));
    assert!(hints[0]["similarity"].as_f64().unwrap() > 0.80);

    // Unrelated memory in `orchard` omits `possible_supersedes`.
    let unrelated = mcp_remember(json!([mem(
        "Release changelog is generated with git-cliff from conventional commits.",
        "fact",
        "orchard",
        "2026-11-25"
    )]));
    assert!(
        unrelated["stored"][0].get("possible_supersedes").is_none(),
        "unrelated save must omit possible_supersedes: {unrelated}"
    );
}

#[cfg(all(feature = "memory", feature = "code", feature = "library"))]
#[test]
fn session_start_surfaces_workspace_capabilities_and_omits_unindexed() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let empty_repo = t.path().join("unindexed-ws");
    let ws_repo = t.path().join("indexed-ws");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&empty_repo).unwrap();
    fs::create_dir_all(ws_repo.join("src")).unwrap();

    let hook_call = |ev: Value| -> String {
        let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .arg("hook")
            .write_stdin(ev.to_string())
            .assert()
            .success()
            .get_output()
            .clone();
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    // Unindexed folder with no code.db and no matching docs emits nothing and creates no files in the folder.
    let empty_out = hook_call(json!({
        "hook_event_name": "SessionStart",
        "session_id": "it-empty",
        "cwd": empty_repo
    }));
    assert_eq!(empty_out, "");
    assert_eq!(fs::read_dir(&empty_repo).unwrap().count(), 0);

    // Indexed workspace with Cargo.toml (serde), code.db (resolved, 2 files, 2 blocks, 3 symbols),
    // ready doc (serde), keyword-only doc (tokio), and unrelated ready doc (flask).
    fs::write(
        ws_repo.join("Cargo.toml"),
        "[package]\nname = \"indexed-ws\"\n[dependencies]\nserde = \"1\"\ntokio = \"1\"\n",
    )
    .unwrap();
    fs::write(ws_repo.join("src/main.rs"), "fn main() {}\n").unwrap();

    let abs_ws = std::path::absolute(&ws_repo).unwrap();
    let key = footnote_core::hash(abs_ws.to_string_lossy().as_bytes());
    let code_db = state.join("code").join(format!("{}.db", &key[..16]));
    fs::create_dir_all(code_db.parent().unwrap()).unwrap();
    {
        let cc = rusqlite::Connection::open(&code_db).unwrap();
        cc.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
             CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
                 signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);
             INSERT INTO meta(key, value) VALUES ('origin', 'resolved');
             INSERT INTO files(id, path, sha256) VALUES (1, 'src/main.rs', 'a'), (2, 'crates/app/lib.rs', 'b');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                 (1, 's1', 'main', 'function', 'fn main()', 1, 1, 1),
                 (2, 's2', 'helper', 'function', 'fn helper()', 2, 1, 1),
                 (3, 's3', 'Config', 'type', 'struct Config', 2, 2, 4);",
        )
        .unwrap();
    }

    let seed_doc = |site: &str, ver: &str, ready: bool| {
        let p = state.join("docs").join(site).join(format!("{ver}.db"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let c = footnote_search::store::open(&p, true).unwrap();
        c.execute(
            "INSERT INTO sources(root, path, sha256, revision, status, extractor) VALUES ('r', 'p.md', 's', 1, 'indexed', 'md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id, heading, page, line, text) VALUES (1, 'H', NULL, 1, 'doc')",
            [],
        )
        .unwrap();
        if ready {
            c.execute(
                "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension) VALUES ('m', '{}', 'h', 2)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings(model, kind, id, signature, vector) VALUES ('m', 'chunk', 1, 'sig', '[1.0,0.0]')",
                [],
            )
            .unwrap();
        }
        p
    };
    let serde_doc = seed_doc("serde", "1.0", true);
    let _tokio_doc = seed_doc("tokio", "1.0", false);
    let _flask_doc = seed_doc("flask", "3.0", true);

    let code_bytes = fs::read(&code_db).unwrap();
    let serde_bytes = fs::read(&serde_doc).unwrap();
    let ws_before: Vec<String> = fs::read_dir(&ws_repo)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();

    let s1 = hook_call(json!({
        "hook_event_name": "SessionStart",
        "session_id": "it-ws-1",
        "cwd": ws_repo
    }));
    let s2 = hook_call(json!({
        "hook_event_name": "SessionStart",
        "session_id": "it-ws-2",
        "cwd": ws_repo
    }));
    assert_eq!(s1, s2, "SessionStart must be byte-identical");
    let v1: Value = serde_json::from_str(&s1).unwrap();
    let ctx = v1["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert_eq!(
        ctx,
        "Footnote workspace: Code Graph (resolved, 2 files, 2 blocks, 3 symbols; batch multi-file search/outline/slices via footnote_code(op=\"search\"|\"outline\"|\"read\", target=[...])); cached Library docs (serde; use footnote_recall(all=true)); top: src/, Cargo.toml; tree: src/(main.rs)."
    );
    assert!(!ctx.contains("flask") && !ctx.contains("tokio"));

    // Zero writes to workspace or DBs.
    let ws_after: Vec<String> = fs::read_dir(&ws_repo)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(ws_before, ws_after);
    assert_eq!(fs::read(&code_db).unwrap(), code_bytes);
    assert_eq!(fs::read(&serde_doc).unwrap(), serde_bytes);
    for ext in ["-wal", "-shm", "-journal"] {
        assert!(!std::path::PathBuf::from(format!("{}{ext}", code_db.display())).exists());
    }
    assert!(!std::path::PathBuf::from(format!("{}-journal", serde_doc.display())).exists());
    let serde_wal = std::path::PathBuf::from(format!("{}-wal", serde_doc.display()));
    assert!(
        !serde_wal.exists() || fs::metadata(&serde_wal).unwrap().len() == 0,
        "read-only SessionStart must not append WAL frames to {}",
        serde_doc.display()
    );

    // Subagent binding mode suppresses workspace capability line.
    assert_eq!(
        hook_call(json!({
            "hook_event_name": "SessionStart",
            "session_id": "it-ws-sub",
            "cwd": ws_repo,
            "subagent": true
        })),
        ""
    );

    // Tight 500B budget preserves binding memory without overflow.
    let mem_db = state.join("memory.db");
    run(
        &mem_db,
        &["remember"],
        Some(json!([{
            "text": "Binding guardrail: always keep tests deterministic.",
            "kind": "preference",
            "scope": "global",
            "observed_at": "2026-11-26",
            "tags": ["binding"]
        }])),
    );
    fs::write(
        state.join("memory.json"),
        json!({"resident": false, "clean_days": 0, "turn_budget_chars": 500}).to_string(),
    )
    .unwrap();
    let tight_raw = hook_call(json!({
        "hook_event_name": "SessionStart",
        "session_id": "it-ws-tight",
        "cwd": ws_repo
    }));
    let tight_v: Value = serde_json::from_str(&tight_raw).unwrap();
    let tight_ctx = tight_v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        tight_ctx.len() <= 500,
        "SessionStart exceeded 500B ({}B):\n{tight_ctx}",
        tight_ctx.len()
    );
    assert!(tight_ctx.contains("Binding guardrail"), "{tight_ctx}");
}

#[test]
fn memory_recall_without_db_uses_the_default_memory_database() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    fs::create_dir(&state).unwrap();
    let default_db = state.join("memory.db");
    run(
        &default_db,
        &["remember"],
        Some(json!([mem(
            "pack bounded context for agents",
            "fact",
            "global",
            "2026-11-20"
        )])),
    );
    let recall = |db: Option<&Path>| -> Value {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        if let Some(db) = db {
            c.arg("--db").arg(db);
        }
        c.args(["memory-recall", "bounded context", "--limit", "3"])
            .env("FOOTNOTE_STATE_DIR", &state);
        serde_json::from_slice(&c.assert().success().get_output().stdout).unwrap()
    };
    let found = recall(None);
    assert!(
        texts(&found).iter().any(|x| x.contains("bounded context")),
        "{found}"
    );
    // An explicit --db wins over the default.
    let other = t.path().join("other.db");
    run(
        &other,
        &["remember"],
        Some(json!([mem(
            "unrelated note about bounded context",
            "fact",
            "global",
            "2026-11-20"
        )])),
    );
    let found = recall(Some(&other));
    assert!(
        texts(&found).iter().all(|x| x.contains("unrelated note")),
        "{found}"
    );
}
