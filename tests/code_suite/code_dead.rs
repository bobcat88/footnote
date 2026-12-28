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

#[test]
fn cli_and_mcp_code_dead_reports_jcl_callers_and_dead_paragraphs() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();

    fs::write(
        repo.join("job.jcl"),
        "//DAILY JOB 'DAILY',CLASS=A\n//STEP1 EXEC PGM=BATCHPGM\n",
    )
    .unwrap();
    fs::write(
        repo.join("batch.cbl"),
        "       IDENTIFICATION DIVISION.
       PROGRAM-ID. BATCHPGM.
       PROCEDURE DIVISION.
       MAIN-PARA.
           STOP RUN.
       DEAD-PARA.
           DISPLAY 'DEAD'.
",
    )
    .unwrap();
    fs::write(
        repo.join("orphan.cbl"),
        "       IDENTIFICATION DIVISION.
       PROGRAM-ID. ORPHANPGM.
       PROCEDURE DIVISION.
       ONLY-PARA.
           GOBACK.
",
    )
    .unwrap();

    let root = repo.to_str().unwrap();
    let (idx_ok, idx) = run_footnote(&state, &["code-index", root]);
    assert!(idx_ok, "{idx}");

    let (cli_ok, via_cli) = run_footnote(&state, &["code-dead", "--root", root]);
    assert!(cli_ok, "{via_cli}");
    assert_eq!(via_cli["total_programs"], 2);
    assert_eq!(via_cli["unreferenced_programs"], json!(["ORPHANPGM"]));

    let programs = via_cli["programs"].as_array().unwrap();
    let batch = programs
        .iter()
        .find(|p| p["program"] == "BATCHPGM")
        .expect("BATCHPGM");
    assert_eq!(batch["status_label"], "referenced");
    assert_eq!(batch["callers_count"], 1);
    assert_eq!(batch["dead_candidates"][0]["name"], "DEAD-PARA");

    let orphan = programs
        .iter()
        .find(|p| p["program"] == "ORPHANPGM")
        .expect("ORPHANPGM");
    assert_eq!(orphan["status_label"], "unreferenced in these sources");
    assert_eq!(orphan["callers_count"], 0);

    let stranger = dir.path().join("stranger");
    fs::create_dir_all(&stranger).unwrap();
    let kb = state.join("kb.db");
    let replies = crate::common::mcp_batch(
        &state,
        Some(&kb),
        None,
        &[
            (1, "footnote_code", json!({"op": "dead", "root": root})),
            (
                2,
                "footnote_code",
                json!({"op": "dead", "root": stranger.to_str().unwrap()}),
            ),
        ],
    );
    let reply = &replies[0];
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let via_mcp: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(via_mcp, via_cli);

    let refused = &replies[1];
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(refused.to_string().contains("not a project Footnote knows"));
}

#[test]
fn cli_and_mcp_trace_cut_reports_callers_orphans_and_guards() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    let stranger = dir.path().join("stranger");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&stranger).unwrap();

    fs::write(
        repo.join("src/main.rs"),
        "fn main() { live(); }\nfn live() { helper(); }\nfn helper() { leaf(); }\nfn leaf() {}\n",
    )
    .unwrap();

    let root = repo.to_str().unwrap();
    let (idx_ok, idx) = run_footnote(&state, &["code-index", root]);
    assert!(idx_ok, "{idx}");

    let (cli_ok, via_cli) = run_footnote(&state, &["trace", "live", "--cut", "--root", root]);
    assert!(cli_ok, "{via_cli}");
    assert_eq!(via_cli["cut"], true, "{via_cli}");
    assert_eq!(via_cli["counts"]["callers"], 1, "{via_cli}");
    assert_eq!(via_cli["counts"]["orphaned"], 2, "{via_cli}");

    let kb = state.join("kb.db");
    let replies = crate::common::mcp_batch(
        &state,
        Some(&kb),
        None,
        &[
            (
                1,
                "footnote_code",
                json!({"op": "trace", "target": "live", "cut": true, "root": root}),
            ),
            (
                2,
                "footnote_code",
                json!({"op": "trace", "target": "live", "root": root}),
            ),
            (
                3,
                "footnote_code",
                json!({"op": "impact", "target": "live", "cut": true, "root": root}),
            ),
            (
                4,
                "footnote_code",
                json!({"op": "trace", "target": "live", "cut": true, "root": stranger.to_str().unwrap()}),
            ),
        ],
    );

    assert_eq!(replies[0]["result"]["isError"], false, "{}", replies[0]);
    let via_mcp: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(via_mcp, via_cli);

    assert_eq!(replies[1]["result"]["isError"], true, "{}", replies[1]);
    assert!(
        replies[1]
            .to_string()
            .contains("op=trace requires `cut: true` (for callers only, use op=impact)"),
        "{}",
        replies[1]
    );

    assert_eq!(replies[2]["result"]["isError"], true, "{}", replies[2]);
    assert!(
        replies[2]
            .to_string()
            .contains("only supported for op=trace"),
        "{}",
        replies[2]
    );

    assert_eq!(replies[3]["result"]["isError"], true, "{}", replies[3]);
    assert!(
        replies[3]
            .to_string()
            .contains("not a project Footnote knows"),
        "{}",
        replies[3]
    );
}

#[test]
fn cli_and_mcp_code_dead_reports_rust_unbuilt_variants() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();

    fs::write(
        repo.join("src/main.rs"),
        r#"
enum Mode {
    Active,
    Ghost,
}

fn main() {
    let m = Mode::Active;
    let _ = match m {
        Mode::Active => 1,
        Mode::Ghost => 2,
    };
}
"#,
    )
    .unwrap();

    let root = repo.to_str().unwrap();
    let (idx_ok, idx) = run_footnote(&state, &["code-index", root]);
    assert!(idx_ok, "{idx}");

    let (cli_ok, via_cli) = run_footnote(&state, &["code-dead", "--root", root]);
    assert!(cli_ok, "{via_cli}");
    assert_eq!(
        via_cli["unbuilt_variants"]["supported_languages"],
        json!(["rust"]),
        "{via_cli}"
    );
    let findings = via_cli["unbuilt_variants"]["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{via_cli}");
    assert_eq!(findings[0]["name"], "Mode::Ghost", "{via_cli}");
    assert_eq!(findings[0]["status"], "unbuilt-variant", "{via_cli}");
    assert_eq!(findings[0]["confidence"], "likely", "{via_cli}");

    let kb = state.join("kb.db");
    let replies = crate::common::mcp_batch(
        &state,
        Some(&kb),
        None,
        &[(1, "footnote_code", json!({"op": "dead", "root": root}))],
    );
    assert_eq!(replies[0]["result"]["isError"], false, "{}", replies[0]);
    let via_mcp: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(via_mcp["unbuilt_variants"], via_cli["unbuilt_variants"]);
}

#[test]
fn cli_and_mcp_code_dead_support_filters_pagination_and_guards() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src/mcp")).unwrap();

    fs::write(
        repo.join("src/mcp/mod.rs"),
        "fn dead_one() {}\nfn dead_two() { dead_three(); }\nfn dead_three() {}\n",
    )
    .unwrap();
    fs::write(repo.join("src/mcp_shared.rs"), "fn shared_dead() {}\n").unwrap();
    fs::write(repo.join("src/util.py"), "def py_unused():\n    return 1\n").unwrap();

    let root = repo.to_str().unwrap();
    let (idx_ok, idx) = run_footnote(&state, &["code-index", root]);
    assert!(idx_ok, "{idx}");

    let (cli_ok, via_cli) = run_footnote(
        &state,
        &[
            "code-dead",
            "--root",
            root,
            "--path",
            "src/mcp",
            "--confidence",
            "likely",
            "--limit",
            "1",
            "--offset",
            "1",
        ],
    );
    assert!(cli_ok, "{via_cli}");
    let syms = &via_cli["symbols"];
    assert_eq!(syms["counts"]["found"], 3, "{syms}");
    assert_eq!(syms["counts"]["unreferenced"], 2, "{syms}");
    assert_eq!(syms["counts"]["unreachable"], 1, "{syms}");
    assert_eq!(syms["offset"], 1, "{syms}");
    assert_eq!(syms["limit"], 1, "{syms}");
    assert_eq!(syms["truncated"], true, "{syms}");
    assert_eq!(syms["findings"].as_array().unwrap().len(), 1, "{syms}");
    assert_eq!(syms["findings"][0]["name"], "dead_two", "{syms}");

    let kb = state.join("kb.db");
    let replies = crate::common::mcp_batch(
        &state,
        Some(&kb),
        None,
        &[
            (
                1,
                "footnote_code",
                json!({
                    "op": "dead",
                    "root": root,
                    "path": "src/mcp",
                    "confidence": "likely",
                    "limit": 1,
                    "offset": 1
                }),
            ),
            (
                2,
                "footnote_code",
                json!({"op": "dead", "root": root, "status": "unreachable"}),
            ),
            (
                3,
                "footnote_code",
                json!({"op": "dead", "root": root, "confidence": "invalid"}),
            ),
            (
                4,
                "footnote_code",
                json!({"op": "dead", "root": root, "offset": -1}),
            ),
            (
                5,
                "footnote_code",
                json!({"op": "impact", "target": "dead_one", "path": "src/mcp", "root": root}),
            ),
        ],
    );

    assert_eq!(replies[0]["result"]["isError"], false, "{}", replies[0]);
    let via_mcp: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(via_mcp, via_cli);

    assert_eq!(replies[1]["result"]["isError"], false, "{}", replies[1]);
    let unreach: Value =
        serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(unreach["symbols"]["counts"]["found"], 1, "{unreach}");
    assert_eq!(
        unreach["symbols"]["findings"][0]["name"], "dead_three",
        "{unreach}"
    );

    assert_eq!(replies[2]["result"]["isError"], true, "{}", replies[2]);
    assert!(
        replies[2].to_string().contains("confidence"),
        "{}",
        replies[2]
    );

    assert_eq!(replies[3]["result"]["isError"], true, "{}", replies[3]);
    assert!(replies[3].to_string().contains("offset"), "{}", replies[3]);

    assert_eq!(replies[4]["result"]["isError"], true, "{}", replies[4]);
    assert!(
        replies[4]
            .to_string()
            .contains("only supported for op=dead"),
        "{}",
        replies[4]
    );
}
