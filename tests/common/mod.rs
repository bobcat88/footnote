//! Helpers shared by integration tests (`mod common;`).

use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    process::{Child, Command, Output},
};

const SCRUBBED_GIT_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

/// Build an isolated `assert_cmd::Command` for the `footnote` binary.
///
/// Sets `FOOTNOTE_STATE_DIR` to `state`, points `FOOTNOTE_POLICY_FILE` at a
/// non-existent sentinel inside `state` so host `/etc/footnote/policy.json` or
/// `%ProgramData%/footnote/policy.json` cannot leak into tests, and scrubs
/// `GIT_*` environment variables inherited from git hooks or worktree shells.
#[allow(dead_code)]
pub fn cli_cmd(state: &Path) -> assert_cmd::Command {
    let mut cmd = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    cmd.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"));
    for var in SCRUBBED_GIT_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// Build an isolated `assert_cmd::Command` with `--db <db>` and a sibling
/// state directory (`<db-parent>/state`).
#[allow(dead_code)]
pub fn cli_cmd_for_db(db: &Path) -> assert_cmd::Command {
    let state = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("state");
    let mut cmd = cli_cmd(&state);
    cmd.arg("--db").arg(db);
    cmd
}

/// Build an isolated `std::process::Command` for the `footnote` binary.
#[allow(dead_code)]
pub fn std_cmd(state: &Path) -> Command {
    std_cmd_for(assert_cmd::cargo::cargo_bin!("footnote"), state)
}

/// Build an isolated `std::process::Command` for an arbitrary `footnote`
/// binary path (for example, a copied executable in binary-replacement tests).
#[allow(dead_code)]
pub fn std_cmd_for(exe: &Path, state: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"));
    for var in SCRUBBED_GIT_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// RAII guard that kills and reaps a spawned child process on drop so panics
/// never leave orphan `footnote` processes behind.
#[allow(dead_code)]
pub struct KillOnDrop(Option<Child>);

#[allow(dead_code)]
impl KillOnDrop {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }

    /// Consume the guard and wait for the child's output normally.
    pub fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0
            .take()
            .expect("KillOnDrop child already taken")
            .wait_with_output()
    }
}

impl Deref for KillOnDrop {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("KillOnDrop child already taken")
    }
}

impl DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("KillOnDrop child already taken")
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// RAII guard that kills any detached daemon recorded in `<state>/daemon.pid`
/// when dropped. Declare after `TempDir` so it runs before the directory is
/// removed.
#[allow(dead_code)]
pub struct KillDaemonOnDrop(PathBuf);

#[allow(dead_code)]
impl KillDaemonOnDrop {
    pub fn new(state: &Path) -> Self {
        Self(state.join("daemon.pid"))
    }
}

impl Drop for KillDaemonOnDrop {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(&self.0) {
            let pid = pid.trim();
            if !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()) {
                let _ = if cfg!(windows) {
                    Command::new("taskkill").args(["/F", "/PID", pid]).status()
                } else {
                    Command::new("kill").arg(pid).status()
                };
            }
        }
    }
}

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
    let mut cmd = cli_cmd(state);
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
