use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

fn run_footnote(state: &Path, args: &[&str]) -> (bool, Value) {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", state.join("empty-path"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(args)
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.success(), v)
}

fn build_sample_repo(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("db")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join(".env.example"),
        "SERVICE_PORT=8080\nDB_DSN=postgres://localhost/sample\n",
    )
    .unwrap();
    fs::write(
        repo.join("db/schema.sql"),
        "CREATE TABLE orders (id INTEGER PRIMARY KEY);\nCREATE VIEW open_orders AS SELECT id FROM orders;\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/api.rs"),
        r#"use std::env;
use std::fs;

pub fn handle_order() {
    let _dsn = env::var("DB_DSN").unwrap();
    let _raw = fs::read_to_string("data/orders.json").unwrap();
    let _ = fs::write("data/receipt.json", "ok");
    let _timeout = settings.get("api.timeout_ms");
    let _q = "INSERT INTO orders (id) VALUES (1)";
    let _r = router.route("/v1/orders", post(handle_order));
}

pub fn health_check() {
    let _port = env::var("SERVICE_PORT").unwrap();
    let _r = router.route("/health", get(health_check));
}
"#,
    )
    .unwrap();
}

#[test]
fn cli_and_mcp_io_map_extracts_all_categories_and_scopes_by_target() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    build_sample_repo(&repo);
    let root = repo.to_str().unwrap();

    // Works gracefully before code-index (missing DB -> indexed: false).
    let (ok, unindexed) = run_footnote(&state, &["code-io", "--root", root]);
    assert!(ok, "{unindexed}");
    assert_eq!(unindexed["indexed"], false, "{unindexed}");
    assert!(unindexed["counts"]["files"].as_u64().unwrap() >= 2);
    assert!(unindexed["counts"]["config"].as_u64().unwrap() >= 2);
    assert!(unindexed["counts"]["env_vars"].as_u64().unwrap() >= 2);
    assert!(unindexed["counts"]["tables"].as_u64().unwrap() >= 2);
    assert!(unindexed["counts"]["routes"].as_u64().unwrap() >= 2);

    // Index the repo via parser (empty PATH guarantees zero external tool execution).
    let (idx_ok, idx) = run_footnote(&state, &["code-index", root]);
    assert!(idx_ok, "{idx}");

    // CLI code-io, code-map --io, and code-map --depth 0 (used by the Tauri launcher) match byte-for-byte.
    let (ok1, via_cli) = run_footnote(&state, &["code-io", "--root", root]);
    let (ok2, via_flag) = run_footnote(&state, &["code-map", "--root", root, "--io"]);
    let (ok3, via_depth0) = run_footnote(&state, &["code-map", "--root", root, "--depth", "0"]);
    assert!(ok1 && ok2 && ok3);
    assert_eq!(via_cli["indexed"], true);
    assert_eq!(via_cli, via_flag);
    assert_eq!(via_cli, via_depth0);

    // Determinism across repeated runs.
    let (_, repeat) = run_footnote(&state, &["code-io", "--root", root]);
    assert_eq!(via_cli, repeat);

    // Verify exact repo-relative path:line citations.
    let route_items = via_cli["routes"].as_array().unwrap();
    let orders_route = route_items
        .iter()
        .find(|r| r["name"] == "POST /v1/orders")
        .expect("POST /v1/orders route");
    assert_eq!(orders_route["direction"], "input");
    assert_eq!(orders_route["evidence"][0]["cite"], "src/api.rs:10");

    // Target narrowing: symbol target extracts only that symbol's I/O.
    let (ok_sym, sym_io) = run_footnote(
        &state,
        &["code-io", "--root", root, "--target", "health_check"],
    );
    assert!(ok_sym, "{sym_io}");
    let sym_envs: Vec<&str> = sym_io["env_vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(sym_envs, vec!["SERVICE_PORT"], "{sym_io}");
    let sym_routes: Vec<&str> = sym_io["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(sym_routes, vec!["GET /health"], "{sym_io}");

    // Batch all 3 MCP `footnote_code(op="io")` calls over one server stream.
    let stranger = dir.path().join("stranger");
    fs::create_dir_all(&stranger).unwrap();
    let kb = state.join("kb.db");
    let replies = crate::common::mcp_batch(
        &state,
        Some(&kb),
        None,
        &[
            (1, "footnote_code", json!({"op": "io", "root": root})),
            (
                2,
                "footnote_code",
                json!({"op": "io", "root": root, "target": "src/api.rs", "limit": 1}),
            ),
            (
                3,
                "footnote_code",
                json!({"op": "io", "root": stranger.to_str().unwrap()}),
            ),
        ],
    );
    let reply = &replies[0];
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let mcp_payload: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp_payload["counts"], via_cli["counts"]);
    assert_eq!(mcp_payload["routes"], via_cli["routes"]);

    let scoped_reply = &replies[1];
    assert_eq!(scoped_reply["result"]["isError"], false, "{scoped_reply}");
    let scoped: Value = serde_json::from_str(
        scoped_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(scoped["files"].as_array().unwrap().len() <= 1);
    assert_eq!(scoped["truncated"], true);

    let refused = &replies[2];
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(refused.to_string().contains("not a project Footnote knows"));
}

#[test]
fn empty_repo_and_missing_db_behave_gracefully() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let empty_repo = dir.path().join("empty");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&empty_repo).unwrap();

    let (ok, res) = run_footnote(&state, &["code-io", "--root", empty_repo.to_str().unwrap()]);
    assert!(ok, "{res}");
    assert_eq!(res["indexed"], false);
    assert_eq!(res["counts"]["total"], 0);
    assert_eq!(res["files"], json!([]));
    assert_eq!(res["config"], json!([]));
    assert_eq!(res["env_vars"], json!([]));
    assert_eq!(res["tables"], json!([]));
    assert_eq!(res["routes"], json!([]));
}

#[test]
fn rejects_traversal_targets_and_skips_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let secret_file = outside.join("secret.rs");
    fs::write(
        &secret_file,
        "pub fn leak() { let _ = std::env::var(\"OUTSIDE_SECRET_ENV\"); }\n",
    )
    .unwrap();
    fs::write(
        repo.join("ok.rs"),
        "pub fn safe() { let _ = std::env::var(\"INSIDE_SAFE_ENV\"); }\n",
    )
    .unwrap();

    // Path traversal targets must fail closed.
    for bad in [
        "../outside/secret.rs",
        "/etc/passwd",
        "C:\\Windows\\win.ini",
    ] {
        let (ok, res) = run_footnote(
            &state,
            &["code-io", "--root", repo.to_str().unwrap(), "--target", bad],
        );
        assert!(!ok, "expected refusal for {bad}: {res}");
        assert!(
            res["error"].as_str().unwrap_or("").contains("escapes"),
            "{res}"
        );
    }

    // Create a symlink inside the repo pointing to outside/secret.rs (when OS privileges allow).
    let link_path = repo.join("linked.rs");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&secret_file, &link_path).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&secret_file, &link_path).is_ok();

    if linked {
        let (ok, res) = run_footnote(&state, &["code-io", "--root", repo.to_str().unwrap()]);
        assert!(ok, "{res}");
        let body = res.to_string();
        assert!(body.contains("INSIDE_SAFE_ENV"), "{res}");
        assert!(
            !body.contains("OUTSIDE_SECRET_ENV"),
            "symlink outside repo must never be read: {res}"
        );

        let (ok_target, target_res) = run_footnote(
            &state,
            &[
                "code-io",
                "--root",
                repo.to_str().unwrap(),
                "--target",
                "linked.rs",
            ],
        );
        assert!(
            !ok_target,
            "explicit symlink target must be refused: {target_res}"
        );
    }
}

#[test]
fn file_qualified_symbol_fails_closed_when_unresolved() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    build_sample_repo(&repo);
    let root = repo.to_str().unwrap();

    // 1. Missing index (no DB): must fail closed instead of scanning the whole file.
    let (ok_unindexed, unindexed) = run_footnote(
        &state,
        &[
            "code-io",
            "--root",
            root,
            "--target",
            "src/api.rs::health_check",
        ],
    );
    assert!(ok_unindexed, "{unindexed}");
    assert_eq!(unindexed["indexed"], false, "{unindexed}");
    assert_eq!(unindexed["files_scanned"], 0, "{unindexed}");
    assert_eq!(unindexed["files_total"], 0, "{unindexed}");
    assert_eq!(unindexed["counts"]["total"], 0, "{unindexed}");
    assert_eq!(unindexed["files"], json!([]));
    assert_eq!(unindexed["config"], json!([]));
    assert_eq!(unindexed["env_vars"], json!([]));
    assert_eq!(unindexed["tables"], json!([]));
    assert_eq!(unindexed["routes"], json!([]));
    assert_eq!(
        unindexed["resolved_symbol"],
        json!({ "name": "src/api.rs::health_check", "files": [] }),
        "{unindexed}"
    );

    // Index the repo via parser (empty PATH guarantees zero external tool execution).
    let (idx_ok, idx) = run_footnote(&state, &["code-index", root]);
    assert!(idx_ok, "{idx}");

    // 2. Missing symbol in an indexed file: must fail closed instead of scanning the whole file.
    let (ok_missing, missing) = run_footnote(
        &state,
        &[
            "code-io",
            "--root",
            root,
            "--target",
            "src/api.rs::does_not_exist",
        ],
    );
    assert!(ok_missing, "{missing}");
    assert_eq!(missing["indexed"], true, "{missing}");
    assert_eq!(missing["files_scanned"], 0, "{missing}");
    assert_eq!(missing["files_total"], 0, "{missing}");
    assert_eq!(missing["counts"]["total"], 0, "{missing}");
    assert_eq!(missing["files"], json!([]));
    assert_eq!(missing["config"], json!([]));
    assert_eq!(missing["env_vars"], json!([]));
    assert_eq!(missing["tables"], json!([]));
    assert_eq!(missing["routes"], json!([]));
    assert_eq!(
        missing["resolved_symbol"],
        json!({ "name": "src/api.rs::does_not_exist", "files": [] }),
        "{missing}"
    );

    // 3. Resolved file-qualified symbol: returns only that symbol's I/O, not sibling functions.
    let (ok_resolved, resolved) = run_footnote(
        &state,
        &[
            "code-io",
            "--root",
            root,
            "--target",
            "src/api.rs::health_check",
        ],
    );
    assert!(ok_resolved, "{resolved}");
    assert_eq!(resolved["indexed"], true, "{resolved}");
    assert_eq!(resolved["files_scanned"], 1, "{resolved}");
    assert_eq!(resolved["files_total"], 1, "{resolved}");
    let envs: Vec<&str> = resolved["env_vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(envs, vec!["SERVICE_PORT"], "{resolved}");
    let routes: Vec<&str> = resolved["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(routes, vec!["GET /health"], "{resolved}");
    assert_eq!(resolved["files"], json!([]), "{resolved}");
    assert_eq!(resolved["config"], json!([]), "{resolved}");
    assert_eq!(resolved["tables"], json!([]), "{resolved}");
}
