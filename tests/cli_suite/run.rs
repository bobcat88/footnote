//! Integration tests for `footnote run` and `footnote output` (#243).
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use std::fs;
use tempfile::TempDir;

#[test]
fn run_preserves_exit_code_and_shortens_with_reversible_handle() {
    let state = TempDir::new().unwrap();
    // Feed noisy cargo-test style output through --stdin to verify shortening, handle storage, and grep retrieval.
    let mut noisy = String::new();
    for i in 0..45 {
        noisy.push_str(&format!("   Compiling dep-{i} v0.1.0\n"));
    }
    for i in 0..35 {
        noisy.push_str(&format!("test unit::case_{i} ... ok\n"));
    }
    noisy.push_str(
        "test unit::broken ... FAILED\n\nfailures:\n\n---- unit::broken stdout ----\nassertion `left == right` failed\n  left: 10\n right: 20\n\nfailures:\n    unit::broken\n\ntest result: FAILED. 35 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
    );

    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin", "--family", "cargo-test"])
        .write_stdin(noisy.clone())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.len() < noisy.len() / 2,
        "expected >50% shrink:\n{text}"
    );
    assert!(text.contains("unit::broken ... FAILED"), "{text}");
    assert!(text.contains("left: 10"), "{text}");
    assert!(text.contains("footnote output h-"), "{text}");

    // Extract handle id and verify `footnote output <id> --grep` retrieves the original line.
    let handle = text
        .split("footnote output ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    let retrieved = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["output", &handle, "--grep", "case_17"])
        .output()
        .unwrap();
    assert!(retrieved.status.success(), "{retrieved:?}");
    let v: Value = serde_json::from_slice(&retrieved.stdout).unwrap();
    assert_eq!(v["returned_lines"], 1, "{v}");
    assert!(
        v["content"]
            .as_str()
            .unwrap()
            .contains("test unit::case_17 ... ok")
    );

    // Verify usage/lean.jsonl recorded both the `run` saving and the `output` re-retrieval miss.
    let lean = fs::read_to_string(state.path().join("usage/lean.jsonl")).unwrap();
    assert!(
        lean.contains("\"tool\":\"run\"") && lean.contains("\"family\":\"cargo-test\""),
        "{lean}"
    );
    assert!(
        lean.contains("\"tool\":\"output\"") && lean.contains("\"miss\":true"),
        "{lean}"
    );
}

#[test]
fn output_containing_credentials_is_never_stored() {
    let state = TempDir::new().unwrap();
    let mut secret_output = String::new();
    for i in 0..50 {
        secret_output.push_str(&format!("   Compiling pkg-{i} v1.0.0\n"));
    }
    secret_output.push_str("error: auth failed with token ghp_1234567890abcdef1234567890abcdef\n");

    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin", "--family", "cargo-build"])
        .write_stdin(secret_output.clone())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("potential credentials detected"),
        "expected credential refusal note: {text}"
    );

    let outputs_dir = state.path().join("outputs");
    let stored_files: Vec<_> = if outputs_dir.exists() {
        fs::read_dir(&outputs_dir).unwrap().flatten().collect()
    } else {
        vec![]
    };
    assert!(
        stored_files.is_empty(),
        "credential-bearing output must never be written to outputs/: {stored_files:?}"
    );
}

#[test]
fn run_never_emits_more_than_raw_and_propagates_nonzero_exit() {
    let state = TempDir::new().unwrap();
    let py = if cfg!(windows) { "python" } else { "python3" };
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args([
            "run",
            "--",
            py,
            "-c",
            "import sys; print('hi'); sys.exit(7)",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    assert!(!state.path().join("outputs").exists());
}

#[test]
fn output_rejects_path_traversal() {
    let state = TempDir::new().unwrap();
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["output", "../memory.db"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("invalid output handle id"), "{text}");
}

#[cfg(feature = "code")]
#[test]
fn failing_diagnostic_links_to_code_graph_symbol() {
    let state = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    fs::create_dir_all(proj.path().join("src")).unwrap();
    fs::write(
        proj.path().join("src/lib.rs"),
        "pub fn compute_total(a: i32, b: i32) -> i32 {\n    a + b\n}\npub fn caller() -> i32 {\n    compute_total(1, 2)\n}\n",
    )
    .unwrap();

    let idx = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["code-index", proj.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(idx.status.success(), "{idx:?}");

    let mut diag = String::new();
    for i in 0..45 {
        diag.push_str(&format!("   Compiling dep-{i} v0.1.0\n"));
    }
    diag.push_str(
        "error[E0308]: mismatched types\n --> src/lib.rs:2:5\n  |\n2 |     a + b\n  |     ^^^^^\nerror: could not compile `demo`\n",
    );

    let out = cargo_bin_cmd!("footnote")
        .current_dir(proj.path())
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin", "--family", "cargo-build"])
        .write_stdin(diag)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("code graph:") && text.contains("compute_total"),
        "expected code graph symbol link in:\n{text}"
    );
}

#[test]
fn uniform_json_array_compacts_over_40_percent_and_keeps_full_handle() {
    let state = TempDir::new().unwrap();
    let items: Vec<Value> = (1..=18)
        .map(|i| {
            serde_json::json!({
                "number": 300 + i,
                "title": format!("Issue {i}: improve shell output compaction and diagnostics"),
                "state": if i % 5 == 0 { "CLOSED" } else { "OPEN" },
                "url": format!("https://github.com/example/repo/issues/{}", 300 + i),
                "labels": [{"name": "story"}, {"name": "usage"}],
                "author": {"login": "dev"},
                "body": format!("Detailed context for item {i}: {}", "benchmark payload ".repeat(14)),
            })
        })
        .collect();
    let raw = serde_json::to_string_pretty(&items).unwrap();
    assert!(raw.len() > 4000, "fixture should exceed 2KB");

    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin"])
        .write_stdin(raw.clone())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.len() * 100 <= raw.len() * 60,
        "expected >=40% reduction (raw={}B, out={}B):\n{text}",
        raw.len(),
        text.len()
    );
    assert!(text.contains("json array: 18 items"), "{text}");
    assert!(text.contains("state: CLOSED=3, OPEN=15"), "{text}");
    assert!(text.contains("json-array"), "{text}");

    let handle = text
        .split("footnote output ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let retrieved = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["output", &handle, "--grep", "Issue 12:"])
        .output()
        .unwrap();
    assert!(retrieved.status.success(), "{retrieved:?}");
    let v: Value = serde_json::from_slice(&retrieved.stdout).unwrap();
    assert_eq!(v["returned_lines"], 1, "{v}");

    // Fail-closed secret guard: JSON array with credential-like token is never stored or compacted.
    let secret_raw = raw.replace(
        "Detailed context for item 1:",
        "token=ghp_1234567890abcdef1234567890abcdef",
    );
    let state2 = TempDir::new().unwrap();
    let out_secret = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state2.path())
        .args(["run", "--stdin"])
        .write_stdin(secret_raw.clone())
        .output()
        .unwrap();
    assert!(out_secret.status.success());
    assert!(!state2.path().join("outputs").exists());
}

#[test]
fn json_array_preserves_middle_anomalies_and_numeric_outliers() {
    let items: Vec<Value> = (0..60)
        .map(|i| {
            if i == 25 {
                serde_json::json!({
                    "id": i + 1,
                    "service": "auth-api",
                    "level": "ERROR",
                    "latency_ms": 14.0,
                    "error_code": "ERR-DB-TIMEOUT",
                    "message": "upstream pool exhausted while verifying session ERR-DB-TIMEOUT"
                })
            } else if i == 45 {
                serde_json::json!({
                    "id": i + 1,
                    "service": "billing-api",
                    "level": "INFO",
                    "latency_ms": 999.99,
                    "error_code": "",
                    "message": "processed invoice cleanly with elevated upstream wait"
                })
            } else {
                serde_json::json!({
                    "id": i + 1,
                    "service": "web-edge",
                    "level": "INFO",
                    "latency_ms": 11.5 + (i % 4) as f64 * 0.25,
                    "error_code": "",
                    "message": "request completed cleanly"
                })
            }
        })
        .collect();
    let raw = serde_json::to_string(&items).unwrap();
    let state = TempDir::new().unwrap();
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin"])
        .write_stdin(raw.clone())
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.len() * 2 < raw.len(),
        "expected >50% reduction: {text}"
    );
    assert!(text.contains("json array: 60 items"), "{text}");
    assert!(text.contains("level: ERROR=1, INFO=59"), "{text}");
    assert!(text.contains("[25]"), "{text}");
    assert!(text.contains("ERR-DB-TIMEOUT"), "{text}");
    assert!(text.contains("[45]"), "{text}");
    assert!(text.contains("999.99"), "{text}");

    // Arrays below JSON_ARRAY_MIN_BYTES (< 1024 B) pass through byte-identical without persisting outputs/.
    let tiny: Vec<Value> = (0..8)
        .map(|i| serde_json::json!({"id": i, "ok": true}))
        .collect();
    let tiny_raw = serde_json::to_string(&tiny).unwrap();
    assert!(tiny_raw.len() < 1024, "len={}", tiny_raw.len());
    let state_tiny = TempDir::new().unwrap();
    let out_tiny = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state_tiny.path())
        .args(["run", "--stdin"])
        .write_stdin(tiny_raw.clone())
        .output()
        .unwrap();
    assert!(out_tiny.status.success());
    let tiny_text = String::from_utf8_lossy(&out_tiny.stdout);
    assert_eq!(tiny_text.trim(), tiny_raw.trim());
    assert!(!state_tiny.path().join("outputs").exists());
}

#[test]
fn json_envelope_unwraps_single_array_keeps_metadata_and_guards_secrets() {
    let items: Vec<Value> = (0..40)
        .map(|i| {
            serde_json::json!({
                "id": i + 1,
                "severity": if i == 20 { "FATAL" } else { "INFO" },
                "error": if i == 20 { "E-FAIL-9" } else { "" },
                "message": "background worker tick completed cleanly"
            })
        })
        .collect();
    let envelope = serde_json::json!({
        "apiVersion": "v1",
        "kind": "List",
        "total_count": 40,
        "incomplete_results": false,
        "columns": ["id", "severity", "message"],
        "items": items
    });
    let raw = serde_json::to_string(&envelope).unwrap();
    let state = TempDir::new().unwrap();
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin"])
        .write_stdin(raw.clone())
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.len() * 2 < raw.len(),
        "expected >50% reduction: {text}"
    );
    assert!(text.contains("json envelope (items): 40 items"), "{text}");
    assert!(text.contains("total_count=40"), "{text}");
    assert!(text.contains("incomplete_results=false"), "{text}");
    assert!(text.contains("[20]"), "{text}");
    assert!(text.contains("E-FAIL-9"), "{text}");
    assert!(text.contains("json-array"), "{text}");

    // Refuse wrappers containing large sibling structures (> 512 bytes) cleanly.
    let large_sibling = "x".repeat(600);
    let multi_heavy = serde_json::json!({
        "large_context": large_sibling,
        "items": items
    });
    let raw_multi = serde_json::to_string(&multi_heavy).unwrap();
    let state_multi = TempDir::new().unwrap();
    let out_multi = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state_multi.path())
        .args(["run", "--stdin"])
        .write_stdin(raw_multi.clone())
        .output()
        .unwrap();
    assert!(out_multi.status.success());
    let multi_text = String::from_utf8_lossy(&out_multi.stdout);
    assert!(!multi_text.contains("json envelope"), "{multi_text}");
    assert!(!multi_text.contains("json array"), "{multi_text}");
    assert_eq!(multi_text.trim(), raw_multi.trim());

    // Fail-closed secret guard on JSON envelope payloads: never compacts or stores outputs/.
    let secret_raw = raw.replace(
        "background worker tick completed cleanly",
        "token=ghp_1234567890abcdef1234567890abcdef",
    );
    let state_sec = TempDir::new().unwrap();
    let out_sec = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state_sec.path())
        .args(["run", "--stdin"])
        .write_stdin(secret_raw)
        .output()
        .unwrap();
    assert!(out_sec.status.success());
    let sec_text = String::from_utf8_lossy(&out_sec.stdout);
    assert!(!sec_text.contains("json envelope"), "{sec_text}");
    assert!(!state_sec.path().join("outputs").exists());
}

#[test]
fn json_array_anomaly_keeps_non_blob_scalar_keys_and_excludes_blobs() {
    let items: Vec<Value> = (0..24)
        .map(|i| {
            if i == 11 {
                serde_json::json!({
                    "status": "critical",
                    "cpu": 98.7,
                    "memory": 95.3,
                    "latency_ms": 42.0,
                    "server": "prod-server-011",
                    "error": "ERR-1000",
                    "metric": 99.4,
                    "body": "BLOB_SHOULD_STAY_OUT ".repeat(25)
                })
            } else {
                serde_json::json!({
                    "status": "healthy",
                    "cpu": 22.0 + (i % 4) as f64,
                    "memory": 51.0 + (i % 3) as f64,
                    "latency_ms": 10.0,
                    "server": format!("prod-server-{i:03}")
                })
            }
        })
        .collect();
    let raw = serde_json::to_string(&items).unwrap();
    let state = TempDir::new().unwrap();
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin"])
        .write_stdin(raw.clone())
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.len() < raw.len(), "expected smaller: {text}");
    assert!(text.contains("[11]"), "{text}");
    assert!(text.contains("prod-server-011"), "{text}");
    assert!(text.contains("ERR-1000"), "{text}");
    assert!(text.contains("metric=99.4"), "{text}");
    assert!(!text.contains("BLOB_SHOULD_STAY_OUT"), "{text}");
}

#[test]
fn json_envelope_compacts_multi_array_and_shallow_tree_safely() {
    let mk_rows = |prefix: &str, err_idx: Option<usize>| -> Vec<Value> {
        (0..20)
            .map(|i| {
                let is_err = err_idx == Some(i);
                serde_json::json!({
                    "id": format!("{prefix}-{i:02}"),
                    "level": if is_err { "ERROR" } else { "INFO" },
                    "message": if is_err {
                        format!("{prefix} critical failure at row {i}")
                    } else {
                        format!("{prefix} steady background step {i} completed ok")
                    }
                })
            })
            .collect()
    };
    let multi = serde_json::json!({
        "meta": {"env": "prod", "region": "eu-west-1"},
        "pods": mk_rows("pod", None),
        "events": mk_rows("evt", Some(10)),
        "nodes": mk_rows("node", None),
    });
    let raw = serde_json::to_string(&multi).unwrap();
    let state = TempDir::new().unwrap();
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state.path())
        .args(["run", "--stdin"])
        .write_stdin(raw.clone())
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.len() * 2 < raw.len(),
        "expected >50% reduction: {text}"
    );
    assert!(
        text.contains("json envelope (events, nodes, pods): 60 items across 3 arrays"),
        "{text}"
    );
    assert!(text.contains("envelope: meta={\"env\":\"prod\""), "{text}");
    assert!(text.contains("evt critical failure at row 10"), "{text}");

    // Fail closed if one sibling array in a multi-array wrapper fails uniformity.
    let mut mixed_multi = multi.clone();
    mixed_multi["events"].as_array_mut().unwrap()[5] =
        serde_json::json!({"unrelated_alpha": 1, "unrelated_beta": 2, "unrelated_gamma": 3});
    let mixed_raw = serde_json::to_string(&mixed_multi).unwrap();
    let state_mix = TempDir::new().unwrap();
    let out_mix = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state_mix.path())
        .args(["run", "--stdin"])
        .write_stdin(mixed_raw.clone())
        .output()
        .unwrap();
    assert!(out_mix.status.success());
    let mix_text = String::from_utf8_lossy(&out_mix.stdout);
    assert!(!mix_text.contains("json envelope"), "{mix_text}");

    // Fail closed on secrets inside a multi-array envelope.
    let secret_raw = raw.replace(
        "evt steady background step 1 completed ok",
        "ghp_1234567890abcdef1234567890abcdef",
    );
    let state_sec = TempDir::new().unwrap();
    let out_sec = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state_sec.path())
        .args(["run", "--stdin"])
        .write_stdin(secret_raw)
        .output()
        .unwrap();
    assert!(out_sec.status.success());
    assert!(!String::from_utf8_lossy(&out_sec.stdout).contains("json envelope"));
    assert!(!state_sec.path().join("outputs").exists());

    // Shallow children tree renders nested entry count and depth-2 child counts.
    let tree_children: Vec<Value> = (0..24)
        .map(|i| {
            if i == 0 {
                serde_json::json!({
                    "name": "src",
                    "path": "repo/src",
                    "type": "directory",
                    "children": [
                        {"name": "core", "path": "repo/src/core", "type": "directory", "children": [
                            {"name": "lib.rs", "path": "repo/src/core/lib.rs", "type": "file"},
                            {"name": "run.rs", "path": "repo/src/core/run.rs", "type": "file"}
                        ]},
                        {"name": "main.rs", "path": "repo/src/main.rs", "type": "file"}
                    ]
                })
            } else {
                serde_json::json!({
                    "name": format!("mod_{i}"),
                    "path": format!("repo/mod_{i}"),
                    "type": "file"
                })
            }
        })
        .collect();
    let tree = serde_json::json!({
        "root": "repo",
        "children": tree_children
    });
    let tree_raw = serde_json::to_string(&tree).unwrap();
    let state_tree = TempDir::new().unwrap();
    let out_tree = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state_tree.path())
        .args(["run", "--stdin"])
        .write_stdin(tree_raw.clone())
        .output()
        .unwrap();
    assert!(out_tree.status.success());
    let tree_text = String::from_utf8_lossy(&out_tree.stdout);
    assert!(tree_text.len() * 2 < tree_raw.len(), "{tree_text}");
    assert!(tree_text.contains("tree: 4 nested entries"), "{tree_text}");
    assert!(
        tree_text.contains("children=[core/ (2),main.rs]"),
        "{tree_text}"
    );
}

#[test]
fn json_primitive_arrays_and_mixed_3_array_envelope_compact_safely() {
    // 1. Top-level string array (100 strings with injected middle error lines).
    let strings: Vec<String> = (0..100)
        .map(|i| {
            if i == 40 || i == 80 {
                format!("GET /api/endpoint_{i} 500 error: internal server error")
            } else {
                format!("GET /api/endpoint_{i} 200 OK")
            }
        })
        .collect();
    let s_raw = serde_json::to_string(&strings).unwrap();
    let st_s = TempDir::new().unwrap();
    let out_s = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_s.path())
        .args(["run", "--stdin"])
        .write_stdin(s_raw.clone())
        .output()
        .unwrap();
    assert!(out_s.status.success());
    let s_txt = String::from_utf8_lossy(&out_s.stdout);
    assert!(
        s_txt.len() * 2 < s_raw.len(),
        "expected >50% reduction: {s_txt}"
    );
    assert!(s_txt.contains("json array: 100 strings"), "{s_txt}");
    assert!(s_txt.contains("/api/endpoint_40 500 error"), "{s_txt}");
    assert!(s_txt.contains("/api/endpoint_80 500 error"), "{s_txt}");

    // 2. Top-level number array (200 finite numbers with extreme spikes).
    let mut nums: Vec<f64> = (0..200).map(|i| 40.12345 + (i % 7) as f64).collect();
    nums[50] = 999.9;
    nums[150] = -500.0;
    let n_raw = serde_json::to_string(&nums).unwrap();
    let st_n = TempDir::new().unwrap();
    let out_n = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_n.path())
        .args(["run", "--stdin"])
        .write_stdin(n_raw.clone())
        .output()
        .unwrap();
    assert!(out_n.status.success());
    let n_txt = String::from_utf8_lossy(&out_n.stdout);
    assert!(
        n_txt.len() * 2 < n_raw.len(),
        "expected >50% reduction: {n_txt}"
    );
    assert!(n_txt.contains("json array: 200 numbers"), "{n_txt}");
    assert!(n_txt.contains("summary: min=-500"), "{n_txt}");
    assert!(n_txt.contains("999.9"), "{n_txt}");
    assert!(n_txt.contains("-500"), "{n_txt}");

    // 3. Multi-type 3-array envelope (objects + strings + numbers + small metadata).
    let obj_rows: Vec<Value> = (0..25)
        .map(|i| {
            serde_json::json!({
                "id": i,
                "score": 0.9,
                "path": format!("src/mod_{i}.rs"),
                "status": if i == 12 { "error" } else { "ok" }
            })
        })
        .collect();
    let multi_mixed_types = serde_json::json!({
        "metadata": {"total": 325, "query": "benchmark test"},
        "search_results": obj_rows,
        "log_entries": strings,
        "metrics": nums,
    });
    let m_raw = serde_json::to_string(&multi_mixed_types).unwrap();
    let st_m = TempDir::new().unwrap();
    let out_m = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_m.path())
        .args(["run", "--stdin"])
        .write_stdin(m_raw.clone())
        .output()
        .unwrap();
    assert!(out_m.status.success());
    let m_txt = String::from_utf8_lossy(&out_m.stdout);
    assert!(
        m_txt.len() * 2 < m_raw.len(),
        "expected >50% reduction: {m_txt}"
    );
    assert!(
        m_txt.contains(
            "json envelope (log_entries, metrics, search_results): 325 items across 3 arrays"
        ),
        "{m_txt}"
    );
    assert!(m_txt.contains("/api/endpoint_40 500 error"), "{m_txt}");
    assert!(m_txt.contains("999.9"), "{m_txt}");

    // 4. Heterogeneous single mixed array (objects + strings + numbers) must fail closed.
    let mut hetero: Vec<Value> = (0..20)
        .map(|i| serde_json::json!({"id": i, "status": "ok"}))
        .collect();
    hetero.extend((0..20).map(|i| Value::String(format!("log line {i} ok"))));
    hetero.extend((0..20).map(|i| serde_json::json!(10.0 + i as f64)));
    let h_raw = serde_json::to_string(&hetero).unwrap();
    let st_h = TempDir::new().unwrap();
    let out_h = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_h.path())
        .args(["run", "--stdin"])
        .write_stdin(h_raw.clone())
        .output()
        .unwrap();
    assert!(out_h.status.success());
    let h_txt = String::from_utf8_lossy(&out_h.stdout);
    assert!(!h_txt.contains("json array:"), "{h_txt}");
    assert_eq!(h_txt.trim(), h_raw.trim());
}

#[test]
fn repeat_run_delta_collapses_identical_failures_and_resets_on_change_or_pass() {
    let state = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    let py = if cfg!(windows) { "python" } else { "python3" };

    // A small runner script controlled by an env var so the exact `(cwd, command)` stays identical across turns.
    let script = proj.path().join("sim_test.py");
    fs::write(
        &script,
        r#"import os, sys
mode = os.environ.get("SIM_MODE", "fail1")
dur = os.environ.get("SIM_DUR", "0.42s")
if mode == "pass":
    for i in range(30):
        print(f"test suite::ok_{i} ... ok")
    print(f"test result: ok. 30 passed; 0 failed; 0 ignored; finished in {dur}")
    sys.exit(0)
for i in range(40):
    print(f"   Compiling dep-{i} v0.1.0")
for i in range(25):
    print(f"test suite::ok_{i} ... ok")
val = "99" if mode == "fail2" else "10"
print("test suite::broken ... FAILED")
print("")
print("failures:")
print("---- suite::broken stdout ----")
print("thread 'suite::broken' panicked at src/lib.rs:42:5:")
print("assertion `left == right` failed")
print(f"  left: {val}")
print(" right: 20")
print("note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace")
print("")
print("failures:")
print("    suite::broken")
print("")
print(f"test result: FAILED. 25 passed; 1 failed; 0 ignored; finished in {dur}")
sys.exit(101)
"#,
    )
    .unwrap();

    let run_sim = |mode: &str, dur: &str| {
        cargo_bin_cmd!("footnote")
            .current_dir(proj.path())
            .env("FOOTNOTE_STATE_DIR", state.path())
            .env("SIM_MODE", mode)
            .env("SIM_DUR", dur)
            .args(["run", "--family", "cargo-test", "--", py])
            .arg(&script)
            .output()
            .unwrap()
    };

    // Run 1: full preservation-first failure diagnostics + handle.
    let r1 = run_sim("fail1", "0.42s");
    assert_eq!(r1.status.code(), Some(101));
    let t1 = String::from_utf8(r1.stdout).unwrap();
    assert!(t1.contains("left: 10"), "{t1}");
    let h1 = t1
        .split("footnote output ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    // Run 2: identical failure (different duration) -> 3-line repeat delta referencing prior handle, same exit code.
    let r2 = run_sim("fail1", "0.87s");
    assert_eq!(r2.status.code(), Some(101));
    let t2 = String::from_utf8(r2.stdout).unwrap();
    assert!(
        t2.contains("repeat failure (#2 identical in session, exit 101)"),
        "{t2}"
    );
    assert!(t2.contains(&format!("footnote output {h1}")), "{t2}");
    assert_eq!(t2.lines().count(), 3, "{t2}");
    assert!(t2.len() < t1.len(), "repeat delta should shrink vs run 1");

    // Run 3: changed failure line (`left: 99`) -> must emit full diagnostics, never suppress!
    let r3 = run_sim("fail2", "0.51s");
    assert_eq!(r3.status.code(), Some(101));
    let t3 = String::from_utf8(r3.stdout).unwrap();
    assert!(!t3.contains("repeat failure"), "{t3}");
    assert!(t3.contains("left: 99"), "{t3}");

    // Run 4: passing run clears repeat state.
    let r4 = run_sim("pass", "0.30s");
    assert_eq!(r4.status.code(), Some(0));

    // Run 5: regression with `fail2` after pass -> full diagnostics again!
    let r5 = run_sim("fail2", "0.33s");
    assert_eq!(r5.status.code(), Some(101));
    let t5 = String::from_utf8(r5.stdout).unwrap();
    assert!(!t5.contains("repeat failure"), "{t5}");
    assert!(t5.contains("left: 99"), "{t5}");
}

#[test]
fn oversized_stdin_spools_to_disk_with_bounded_summary_and_handle() {
    let dir = tempfile::tempdir().unwrap();
    let input = vec![b'x'; 8 * 1024 * 1024 + 1];
    let mut cmd = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    let result = cmd
        .env("FOOTNOTE_STATE_DIR", dir.path())
        .args(["run", "--stdin"])
        .write_stdin(input)
        .assert()
        .success();
    let stdout = String::from_utf8(result.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.len() < 16 * 1024,
        "oversized stdin must emit bounded summary, got {} bytes",
        stdout.len()
    );
    assert!(
        stdout.contains("footnote output h-"),
        "oversized stdin must include a retrievable handle pointer: {stdout}"
    );
}

/// Windows Application Control blocks the first build script cargo compiled (os error 4551, #392). The run ends there
/// instead of letting cargo start its other build scripts, each one a system alert, and the next cargo command of a chain
/// (`cargo clippy; cargo test`) in the same folder is not started at all. A fake `cargo` stands in for the blocked build.
#[cfg(unix)]
#[test]
fn a_blocked_cargo_build_ends_the_run_and_the_chain_after_it() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let (bin, project, state) = (
        dir.path().join("bin"),
        dir.path().join("p"),
        dir.path().join("state"),
    );
    for d in [&bin, &project] {
        fs::create_dir(d).unwrap();
    }
    let runs = dir.path().join("runs.log");
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nfor i in $(seq 1 60); do echo \"   Compiling dep-$i v1.0.0\"; done >&2\nprintf '   Compiling a v1.0.0\\nerror: failed to run custom build command for `a v1.0.0`\\n\\nCaused by:\\n  could not execute process `build-script-build` (never executed)\\n\\nCaused by:\\n  An Application Control policy has blocked this file. (os error 4551)\\n' >&2\nexec sleep 30\n",
            runs.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let run = |sub: &str| {
        cargo_bin_cmd!("footnote")
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("PATH", &path)
            .current_dir(&project)
            .args(["run", "--", "cargo", sub])
            .timeout(Duration::from_secs(60))
            .output()
            .unwrap()
    };

    let started = Instant::now();
    let first = run("build");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the blocked build was not ended: {:?}",
        started.elapsed()
    );
    assert_ne!(first.status.code(), Some(0));
    let text = String::from_utf8(first.stdout).unwrap();
    assert!(
        text.contains("os error 4551") && text.contains("Docker or WSL 2"),
        "{text}"
    );

    let second = run("test");
    assert_eq!(second.status.code(), Some(101));
    let text = String::from_utf8(second.stdout).unwrap();
    assert!(
        text.contains("`cargo test` not run") && text.contains("`cargo build`"),
        "{text}"
    );
    assert_eq!(fs::read_to_string(&runs).unwrap(), "build\n");

    // Another folder is not affected.
    let other = dir.path().join("other");
    fs::create_dir(&other).unwrap();
    cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("PATH", &path)
        .current_dir(&other)
        .args(["run", "--", "cargo", "check"])
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap();
    assert_eq!(fs::read_to_string(&runs).unwrap(), "build\ncheck\n");
}

#[test]
fn tabular_csv_markdown_and_fixed_width_preserve_anomalies_and_guard_secrets() {
    let csv = "id,service,region,status,latency_ms\n".to_string()
        + &(0..120)
            .map(|i| {
                let st = if i == 60 { "ERROR_TIMEOUT" } else { "ok" };
                let lat = if i == 75 { 9850 } else { 12 + (i % 5) };
                format!("{i},billing-api,eu-west-1,{st},{lat}")
            })
            .collect::<Vec<_>>()
            .join("\n");
    let st_csv = TempDir::new().unwrap();
    let out_csv = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_csv.path())
        .args(["run", "--stdin"])
        .write_stdin(csv.clone())
        .output()
        .unwrap();
    assert!(out_csv.status.success());
    let csv_txt = String::from_utf8_lossy(&out_csv.stdout);
    assert!(csv_txt.len() < csv.len(), "{csv_txt}");
    assert!(csv_txt.contains("table (csv): 120 items"), "{csv_txt}");
    assert!(csv_txt.contains("ERROR_TIMEOUT"), "{csv_txt}");
    assert!(csv_txt.contains("9850"), "{csv_txt}");

    let md = "| id | worker | status | latency |\n|---|---|---|---|\n".to_string()
        + &(0..100)
            .map(|i| {
                let st = if i == 45 { "FAIL" } else { "pass" };
                let lat = if i == 65 { 4200 } else { 20 + (i % 4) };
                format!("| {i} | idx-{i} | {st} | {lat} |")
            })
            .collect::<Vec<_>>()
            .join("\n");
    let st_md = TempDir::new().unwrap();
    let out_md = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_md.path())
        .args(["run", "--stdin"])
        .write_stdin(md.clone())
        .output()
        .unwrap();
    assert!(out_md.status.success());
    let md_txt = String::from_utf8_lossy(&out_md.stdout);
    assert!(md_txt.len() < md.len(), "{md_txt}");
    assert!(md_txt.contains("table (markdown): 100 items"), "{md_txt}");
    assert!(md_txt.contains("FAIL"), "{md_txt}");
    assert!(md_txt.contains("4200"), "{md_txt}");

    let kubectl = "NAME                            READY   STATUS             RESTARTS   AGE\n"
        .to_string()
        + &(0..120)
            .map(|i| {
                if i == 88 {
                    format!(
                        "{:<32}0/1     CrashLoopBackOff   14         2m",
                        format!("api-pod-{i}")
                    )
                } else {
                    format!(
                        "{:<32}1/1     Running            0          14d",
                        format!("api-pod-{i}")
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    let st_k = TempDir::new().unwrap();
    let out_k = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_k.path())
        .args(["run", "--stdin"])
        .write_stdin(kubectl.clone())
        .output()
        .unwrap();
    assert!(out_k.status.success());
    let k_txt = String::from_utf8_lossy(&out_k.stdout);
    assert!(k_txt.len() < kubectl.len(), "{k_txt}");
    assert!(k_txt.contains("table (fixed-width): 120 items"), "{k_txt}");
    assert!(k_txt.contains("CrashLoopBackOff"), "{k_txt}");
    assert!(k_txt.contains("api-pod-88"), "{k_txt}");

    // Fail-closed secret guard on tabular payloads: never compacts to disk handles.
    let sec_csv = csv.replace("eu-west-1", "token=ghp_1234567890abcdef1234567890abcdef");
    let st_sec = TempDir::new().unwrap();
    let out_sec = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_sec.path())
        .args(["run", "--stdin"])
        .write_stdin(sec_csv)
        .output()
        .unwrap();
    assert!(out_sec.status.success());
    assert!(!String::from_utf8_lossy(&out_sec.stdout).contains("table (csv):"));
    assert!(!st_sec.path().join("outputs").exists());
}

#[test]
fn structured_configs_fold_repetitive_blocks_and_guard_secrets() {
    let mut k8s = String::new();
    for i in 0..18 {
        let img = if i == 11 {
            "ghcr.io/org/svc:BROKEN_DIGEST_999"
        } else {
            "ghcr.io/org/svc:v1.2.3"
        };
        let reps = if i == 11 { 0 } else { 3 };
        k8s.push_str(&format!(
            "---\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: svc-{i}\n# comment line\nspec:\n  replicas: {reps}\n  template:\n    spec:\n      containers:\n      - name: app\n        image: {img}\n"
        ));
    }
    let st_k8s = TempDir::new().unwrap();
    let out_k8s = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_k8s.path())
        .args(["run", "--stdin"])
        .write_stdin(k8s.clone())
        .output()
        .unwrap();
    assert!(out_k8s.status.success());
    let k8s_txt = String::from_utf8_lossy(&out_k8s.stdout);
    assert!(k8s_txt.len() < k8s.len(), "{k8s_txt}");
    assert!(k8s_txt.contains("BROKEN_DIGEST_999"), "{k8s_txt}");
    assert!(
        k8s_txt.contains("svc-0") && k8s_txt.contains("svc-17"),
        "{k8s_txt}"
    );

    let ini = (0..45)
        .map(|i| {
            let q = if i == 14 {
                "deadletter_error_queue"
            } else {
                "default"
            };
            format!("# worker {i}\n[worker_{i}]\nthreads = 4\ntimeout_ms = 2500\nqueue = {q}\n")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let st_ini = TempDir::new().unwrap();
    let out_ini = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_ini.path())
        .args(["run", "--stdin"])
        .write_stdin(ini.clone())
        .output()
        .unwrap();
    assert!(out_ini.status.success());
    let ini_txt = String::from_utf8_lossy(&out_ini.stdout);
    assert!(ini_txt.len() < ini.len(), "{ini_txt}");
    assert!(ini_txt.contains("deadletter_error_queue"), "{ini_txt}");
    assert!(
        ini_txt.contains("[worker_0]") && ini_txt.contains("[worker_44]"),
        "{ini_txt}"
    );

    // Fail-closed secret guard on INI config: no handle written to disk.
    let sec_ini = ini.replace(
        "default",
        "Authorization: Bearer sk-ant-secret1234567890abcdef",
    );
    let st_sec = TempDir::new().unwrap();
    let out_sec = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", st_sec.path())
        .args(["run", "--stdin"])
        .write_stdin(sec_ini)
        .output()
        .unwrap();
    assert!(out_sec.status.success());
    assert!(!st_sec.path().join("outputs").exists());
}
