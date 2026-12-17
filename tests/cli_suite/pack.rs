//! Integration tests for `footnote pack` (#83): deterministic 1-2 KB context packet builder.
//!
//! Every test isolates state via `FOOTNOTE_STATE_DIR` inside a `tempfile::TempDir` and never
//! touches `%LOCALAPPDATA%\footnote`.

use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

use crate::common;

fn run_raw(state: &Path, args: &[&str]) -> std::process::Output {
    Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(args)
        .timeout(Duration::from_secs(120))
        .output()
        .expect("run footnote")
}

fn run_json(state: &Path, args: &[&str]) -> Value {
    let out = run_raw(state, args);
    assert!(
        out.status.success(),
        "footnote {:?} failed (status {:?}):\nstdout={}\nstderr={}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid json from footnote {:?}: {e}\nstdout={}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

#[cfg(feature = "memory")]
fn remember(state: &Path, db: &Path, memories: Value) -> Value {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .arg("--db")
        .arg(db)
        .args(["remember"])
        .write_stdin(memories.to_string())
        .timeout(Duration::from_secs(60))
        .output()
        .expect("run remember");
    assert!(
        out.status.success(),
        "remember failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("remember json")
}

#[test]
fn pack_gracefully_handles_missing_code_index_and_missing_memory_db() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("alpha-app");
    fs::create_dir_all(repo.join("src")).unwrap();
    common::init_git_repo(&repo);
    fs::write(
        repo.join("src/engine.rs"),
        "pub fn execute_plan() -> usize {\n    42\n}\n",
    )
    .unwrap();

    let root = repo.to_str().unwrap();
    let res = run_json(
        &state,
        &[
            "pack",
            "--task",
            "Refactor execute_plan in src/engine.rs",
            "--root",
            root,
            "--files",
            "src/engine.rs",
        ],
    );

    assert_eq!(res["kind"], "context_packet");
    assert_eq!(res["project"], "alpha-app");
    assert_eq!(res["budget_bytes"], 1800);
    let packet = res["packet"].as_str().unwrap();
    assert_eq!(res["packet_bytes"].as_u64().unwrap() as usize, packet.len());
    assert!(packet.len() <= 1800);
    assert!(packet.contains("# Context Packet: alpha-app"));
    assert!(packet.contains("src/engine.rs"));

    if cfg!(feature = "code") {
        assert_eq!(res["code"]["state"], "missing_index");
    } else {
        assert_eq!(res["code"]["state"], "not_built");
    }
    assert_eq!(res["code"]["symbols"], json!([]));

    if cfg!(feature = "memory") {
        assert_eq!(res["memory_state"], "empty");
    } else {
        assert_eq!(res["memory_state"], "not_built");
    }
    assert_eq!(res["files"][0]["path"], "src/engine.rs");
    assert_eq!(res["files"][0]["exists"], true);
    assert_eq!(res["files"][0]["lines"], 3);
}

#[cfg(feature = "memory")]
#[test]
fn pack_is_deterministic_excludes_personal_and_inactive_and_ranks_decisions_first() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("ledger-svc");
    fs::create_dir_all(repo.join("src")).unwrap();
    common::init_git_repo(&repo);
    fs::write(repo.join("src/wal.rs"), "pub fn checkpoint_wal() {}\n").unwrap();
    fs::write(repo.join("src/api.rs"), "pub fn serve_api() {}\n").unwrap();

    let mem_db = state.join("memory.db");
    fs::create_dir_all(&state).unwrap();

    let saved = remember(
        &state,
        &mem_db,
        json!([
            {
                "text": "Locked architectural decision: WAL checkpoints must never run on the request thread in src/wal.rs.",
                "kind": "fact",
                "scope": "ledger-svc",
                "observed_at": "2026-11-24",
                "tags": ["locked", "decision"],
                "code": ["src/wal.rs"]
            },
            {
                "text": "Fix for SQLITE_BUSY in src/wal.rs: open read-only connections with busy_timeout before checkpoint_wal.",
                "kind": "fix",
                "scope": "ledger-svc",
                "observed_at": "2026-11-23",
                "tags": ["gotcha"],
                "code": ["src/wal.rs"]
            },
            {
                "text": "Anchored context note: src/wal.rs uses schema v5 frame headers.",
                "kind": "fact",
                "scope": "ledger-svc",
                "observed_at": "2026-11-22",
                "code": ["src/wal.rs"]
            },
            {
                "text": "SUPERSEDED_SENTINEL: Old sync checkpoint workaround that was replaced.",
                "kind": "fix",
                "scope": "ledger-svc",
                "observed_at": "2026-11-10",
                "code": ["src/wal.rs"]
            },
            {
                "text": "FORGOTTEN_SENTINEL: Obsolete memory that must be retired.",
                "kind": "fact",
                "scope": "ledger-svc",
                "observed_at": "2026-11-11",
                "tags": ["locked"],
                "code": ["src/wal.rs"]
            },
            {
                "text": "FOREIGN_PROJECT_SENTINEL: Completely unrelated project rule.",
                "kind": "fact",
                "scope": "other-repo",
                "observed_at": "2026-11-24",
                "tags": ["locked"],
                "code": ["src/wal.rs"]
            },
            {
                "text": "PERSONAL_SECRET_SENTINEL: Private doctor appointment and banking PIN.",
                "kind": "fact",
                "scope": "personal",
                "observed_at": "2026-11-25",
                "tags": ["locked", "decision"],
                "code": ["src/wal.rs"]
            }
        ]),
    );

    let stored = saved["stored"].as_array().unwrap();
    let superseded_id = stored[3]["id"].as_i64().unwrap();
    let forgotten_id = stored[4]["id"].as_i64().unwrap();

    // Supersede memory #3 with a fresh active fix.
    remember(
        &state,
        &mem_db,
        json!([{
            "text": "Current fix: background WAL checkpoint uses TRUNCATE mode safely.",
            "kind": "fix",
            "scope": "ledger-svc",
            "observed_at": "2026-11-25",
            "supersedes": superseded_id,
            "code": ["src/wal.rs"]
        }]),
    );

    // Forget memory #4.
    let forget_out = run_json(
        &state,
        &[
            "--db",
            mem_db.to_str().unwrap(),
            "forget",
            &forgotten_id.to_string(),
        ],
    );
    assert_eq!(forget_out["forgotten"], forgotten_id);

    let root = repo.to_str().unwrap();
    let run1 = run_json(
        &state,
        &[
            "pack",
            "--task",
            "Fix checkpoint_wal contention in src/wal.rs",
            "--root",
            root,
            "--files",
            "src/wal.rs",
            "src/api.rs",
            "--budget",
            "1800",
        ],
    );
    // Reversed `--files` order must produce the exact same byte-identical packet!
    let run2 = run_json(
        &state,
        &[
            "pack",
            "--task",
            "Fix checkpoint_wal contention in src/wal.rs",
            "--root",
            root,
            "--files",
            "src/api.rs",
            "src/wal.rs",
            "--budget",
            "1800",
        ],
    );

    assert_eq!(
        run1, run2,
        "identical inputs must yield byte-identical JSON"
    );
    assert_eq!(
        run1["packet"].as_str().unwrap(),
        run2["packet"].as_str().unwrap()
    );

    let full_json = run1.to_string();
    let packet = run1["packet"].as_str().unwrap();
    assert!(packet.contains("## Decisions & Guardrails"));
    assert!(packet.contains("WAL checkpoints must never run on the request thread"));
    assert!(packet.contains("SQLITE_BUSY"));
    assert!(packet.contains("background WAL checkpoint uses TRUNCATE mode safely"));
    assert!(packet.contains("schema v5 frame headers"));

    // Zero leaks of personal, inactive (forgotten / superseded), or foreign-project records.
    for forbidden in [
        "PERSONAL_SECRET_SENTINEL",
        "FORGOTTEN_SENTINEL",
        "SUPERSEDED_SENTINEL",
        "FOREIGN_PROJECT_SENTINEL",
    ] {
        assert!(
            !full_json.contains(forbidden),
            "forbidden record leaked into JSON: {forbidden}\n{full_json}"
        );
        assert!(
            !packet.contains(forbidden),
            "forbidden record leaked into packet: {forbidden}\n{packet}"
        );
    }

    // Even explicitly passing `--project personal` or pointing at a folder named `personal`
    // must NEVER leak personal memories.
    let personal_req = run_json(
        &state,
        &[
            "pack",
            "--task",
            "Check src/wal.rs personal notes",
            "--root",
            root,
            "--project",
            "personal",
            "--files",
            "src/wal.rs",
        ],
    );
    assert_eq!(personal_req["project"], "global");
    assert!(
        !personal_req
            .to_string()
            .contains("PERSONAL_SECRET_SENTINEL")
    );

    // Tight 256 B budget: JSON packet and `--format markdown` stdout stay <=256 B and byte-identical
    // (full 5-budget UTF-8 sweep is covered in `src/pack.rs` unit tests).
    let tight_json = run_json(
        &state,
        &[
            "pack",
            "--task",
            "Refactor checkpoint_wal in src/wal.rs",
            "--root",
            root,
            "--files",
            "src/wal.rs",
            "--budget",
            "256",
        ],
    );
    let tight_pkt = tight_json["packet"].as_str().unwrap();
    assert!(tight_pkt.len() <= 256, "len={}", tight_pkt.len());
    assert_eq!(
        tight_json["packet_bytes"].as_u64().unwrap() as usize,
        tight_pkt.len()
    );
    let tight_md = run_raw(
        &state,
        &[
            "pack",
            "--task",
            "Refactor checkpoint_wal in src/wal.rs",
            "--root",
            root,
            "--files",
            "src/wal.rs",
            "--budget",
            "256",
            "--format",
            "markdown",
        ],
    );
    assert!(tight_md.status.success());
    assert_eq!(
        String::from_utf8(tight_md.stdout).expect("utf-8 markdown"),
        tight_pkt
    );
}

#[cfg(feature = "code")]
#[test]
fn pack_includes_code_graph_slice_with_callers_and_callees_when_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("billing-app");
    fs::create_dir_all(&repo).unwrap();

    fs::write(
        repo.join("billing.py"),
        "def round_cents(amount):\n    return round(amount, 2)\n\ndef compute_tax(subtotal, rate):\n    return round_cents(subtotal * rate)\n",
    )
    .unwrap();
    fs::write(
        repo.join("checkout.py"),
        "from billing import compute_tax\n\ndef finish_checkout(subtotal):\n    return subtotal + compute_tax(subtotal, 0.2)\n",
    )
    .unwrap();

    let root = repo.to_str().unwrap();
    let indexed = run_json(&state, &["code-index", root]);
    assert!(indexed["symbols"].as_u64().unwrap() >= 3, "{indexed}");

    let res = run_json(
        &state,
        &[
            "pack",
            "--task",
            "Update compute_tax rounding behavior in billing.py",
            "--root",
            root,
            "--files",
            "billing.py",
            "--budget",
            "1800",
        ],
    );

    assert_eq!(res["code"]["state"], "ok", "{res}");
    let syms = res["code"]["symbols"].as_array().unwrap();
    let tax = syms
        .iter()
        .find(|s| s["name"] == "compute_tax")
        .unwrap_or_else(|| panic!("missing compute_tax in code slice: {res}"));
    assert_eq!(tax["path"], "billing.py");
    assert!(
        tax["callers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c.as_str().unwrap_or("").contains("finish_checkout")),
        "expected caller finish_checkout in {tax}"
    );
    assert!(
        tax["callees"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c.as_str().unwrap_or("").contains("round_cents")),
        "expected callee round_cents in {tax}"
    );

    let packet = res["packet"].as_str().unwrap();
    assert!(packet.contains("## Code Graph"), "{packet}");
    assert!(packet.contains("compute_tax"), "{packet}");
    assert!(packet.contains("finish_checkout"), "{packet}");
    assert!(packet.contains("round_cents"), "{packet}");
    assert!(res["files"][0]["symbol_count"].as_u64().unwrap() >= 2);
}

#[cfg(feature = "memory")]
#[test]
fn mcp_footnote_pack_helper_returns_deterministic_bounded_packet_without_bloating_tools_list() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("mcp-pack-repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("mod.rs"), "pub fn dispatch_job() {}\n").unwrap();

    let mem_db = state.join("memory.db");
    fs::create_dir_all(&state).unwrap();
    remember(
        &state,
        &mem_db,
        json!([
            {
                "text": "Locked rule: dispatch_job must stay idempotent across retries.",
                "kind": "fact",
                "scope": "mcp-pack-repo",
                "observed_at": "2026-11-25",
                "tags": ["locked"],
                "code": ["mod.rs"]
            },
            {
                "text": "PERSONAL_MCP_SECRET: never return via footnote_pack.",
                "kind": "fact",
                "scope": "personal",
                "observed_at": "2026-11-25",
                "tags": ["locked"],
                "code": ["mod.rs"]
            }
        ]),
    );

    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"footnote_pack",
            "arguments":{
                "task":"Fix dispatch_job retry handling in mod.rs",
                "project":"mcp-pack-repo",
                "files":["mod.rs"],
                "budget":900,
                "format":"json"
            }
        }}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":"footnote_pack",
            "arguments":{
                "task":"Fix dispatch_job retry handling in mod.rs",
                "project":"mcp-pack-repo",
                "files":["mod.rs"],
                "budget":900,
                "format":"markdown"
            }
        }}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
            "name":"footnote_pack",
            "arguments":{
                "task":"bad arg test",
                "bogus":true
            }
        }}),
    ];
    let stdin_payload: String = requests.iter().map(|v| format!("{v}\n")).collect();
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .arg("--db")
        .arg(&mem_db)
        .args(["serve", "--mcp"])
        .write_stdin(stdin_payload)
        .timeout(Duration::from_secs(60))
        .output()
        .expect("serve --mcp");
    assert!(out.status.success());

    let stdout = String::from_utf8(out.stdout).unwrap();
    let resps: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 4);

    // tools/list stays compact and within the Turn-1 schema budget.
    let tools = resps[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), if cfg!(feature = "code") { 10 } else { 9 });

    // JSON response.
    assert_eq!(resps[1]["result"]["isError"], false);
    let json_text = resps[1]["result"]["content"][0]["text"].as_str().unwrap();
    let pack_json: Value = serde_json::from_str(json_text).unwrap();
    let packet_from_json = pack_json["packet"].as_str().unwrap();
    assert!(packet_from_json.len() <= 900);
    assert!(packet_from_json.contains("dispatch_job must stay idempotent"));
    assert!(!json_text.contains("PERSONAL_MCP_SECRET"));

    // Markdown response matches JSON `packet` byte-for-byte.
    assert_eq!(resps[2]["result"]["isError"], false);
    let md_text = resps[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(md_text, packet_from_json);
    assert!(md_text.len() <= 900);

    // Unknown argument fails closed as tool error.
    assert_eq!(resps[3]["result"]["isError"], true);
}

#[cfg(feature = "code")]
#[test]
fn pack_preserves_cross_file_caller_priority_and_reports_truncated_edge_counts() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("pack-trunc");
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("a_def.py"),
        "def helper(x):\n    return x + 1\n\n\
         def local_a(x):\n    return helper(x)\n\n\
         def local_b(x):\n    return helper(x)\n\n\
         def quiet(x):\n    return x\n\n\
         def quiet_caller(x):\n    return quiet(x)\n",
    )
    .unwrap();
    for file in ["b", "c", "d", "e"] {
        fs::write(
            repo.join(format!("{file}.py")),
            format!("from a_def import helper\n\ndef call_{file}(x):\n    return helper(x)\n"),
        )
        .unwrap();
    }

    let root = repo.to_str().unwrap();
    let indexed = run_json(&state, &["code-index", root]);
    assert!(indexed["symbols"].as_u64().unwrap() >= 6, "{indexed}");

    // Truncated (> 4 callers): cross-file callers b..e crowd into the top 4 ahead of a_def.py,
    // Markdown shows 3 + "(+3 more)", and JSON carries more_callers/total_callers.
    let res = run_json(
        &state,
        &[
            "pack",
            "--task",
            "Inspect helper and quiet in a_def.py",
            "--root",
            root,
            "--files",
            "a_def.py",
            "--budget",
            "2400",
        ],
    );
    assert_eq!(res["code"]["state"], "ok", "{res}");
    let syms = res["code"]["symbols"].as_array().unwrap();
    let helper = syms
        .iter()
        .find(|s| s["name"] == "helper")
        .unwrap_or_else(|| panic!("missing helper in {res}"));
    let helper_callers: Vec<&str> = helper["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(helper_callers.len(), 4, "{helper}");
    assert!(
        helper_callers.iter().all(|c| !c.contains("a_def.py")),
        "expected cross-file callers b..e before same-file a_def.py callers: {helper}"
    );
    assert_eq!(helper["more_callers"], true, "{helper}");
    assert_eq!(helper["total_callers"], 6, "{helper}");
    assert!(helper.get("more_callees").is_none(), "{helper}");
    assert!(helper.get("total_callees").is_none(), "{helper}");

    let packet = res["packet"].as_str().unwrap();
    assert!(
        packet.contains("(+3 more)"),
        "expected markdown caller truncation note in packet:\n{packet}"
    );

    // Non-truncated symbol (`quiet` has 1 caller) omits truncation keys cleanly.
    let quiet = syms
        .iter()
        .find(|s| s["name"] == "quiet")
        .unwrap_or_else(|| panic!("missing quiet in {res}"));
    assert_eq!(quiet["callers"].as_array().unwrap().len(), 1, "{quiet}");
    assert!(quiet.get("more_callers").is_none(), "{quiet}");
    assert!(quiet.get("total_callers").is_none(), "{quiet}");
}
