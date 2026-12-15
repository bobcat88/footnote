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

fn mcp_call(state: &Path, args: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "footnote_code",
            "arguments": args,
        }
    });
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .args([
            "--db",
            state.join("kb.db").to_str().unwrap(),
            "serve",
            "--mcp",
        ])
        .write_stdin(format!("{req}\n"))
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mcp stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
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

    let reply = mcp_call(&state, json!({"op": "dead", "root": root}));
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let via_mcp: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(via_mcp, via_cli);

    let stranger = dir.path().join("stranger");
    fs::create_dir_all(&stranger).unwrap();
    let refused = mcp_call(
        &state,
        json!({"op": "dead", "root": stranger.to_str().unwrap()}),
    );
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(refused.to_string().contains("not a project Footnote knows"));
}
