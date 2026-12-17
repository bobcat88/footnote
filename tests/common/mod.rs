//! Helpers shared by integration tests (`mod common;`).

use std::{path::Path, process::Command};

/// Make `dir` a git repository. A non-git folder under the system temp root is ephemeral scratch and resolves to the
/// `global` scope (#176), so a test that needs a named project there gives it a real repo; its folder name is the scope.
// Some feature sets compile out every test that calls it.
#[allow(dead_code)]
pub fn init_git_repo(dir: &Path) {
    let out = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// Send `initialize`, `notifications/initialized`, and `N` `tools/call` lines over a single
/// `footnote serve --mcp` stdio stream, returning the `N` JSON-RPC response objects for `calls`.
#[allow(dead_code)]
pub fn mcp_batch(
    state: &Path,
    db: Option<&Path>,
    cwd: Option<&Path>,
    calls: &[(i64, &str, serde_json::Value)],
) -> Vec<serde_json::Value> {
    let mut lines = Vec::with_capacity(calls.len() + 2);
    lines.push(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {}
    }));
    lines.push(serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
    for (id, name, arguments) in calls {
        lines.push(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }));
    }
    let input: String = lines.iter().map(|v| format!("{v}\n")).collect();
    let mut cmd = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    cmd.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    if let Some(db) = db {
        cmd.arg("--db").arg(db);
    }
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let out = cmd
        .args(["serve", "--mcp"])
        .write_stdin(input)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(out).unwrap();
    let mut responses: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| match serde_json::from_str(l) {
            Ok(v) => v,
            Err(e) => panic!("stdout line is not JSON-RPC ({e}): {l:?}"),
        })
        .collect();
    assert_eq!(
        responses.len(),
        calls.len() + 1,
        "expected {} responses (init + {} calls), got {}: {responses:?}",
        calls.len() + 1,
        calls.len(),
        responses.len()
    );
    let init = responses.remove(0);
    assert_eq!(init["id"], 0, "unexpected init response: {init}");
    assert!(init.get("error").is_none(), "init error: {init}");
    responses
}
