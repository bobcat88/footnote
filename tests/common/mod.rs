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

const SCRUBBED_AGENT_HOME_VARS: &[&str] =
    &["CLAUDE_CONFIG_DIR", "CODEX_HOME", "DSH_HOME", "GEMINI_HOME"];

/// Variable-name prefixes scrubbed from a child's environment: git state, plus the agent-session variables that make the
/// hook treat a run as a subagent (CLAUDE*, T3_*, T3CODE_*, FOOTNOTE_SUBAGENT) or change its rewrites (BASH_*, Claude
/// Code's time limits), so tests pass inside a delegated shell.
fn scrubbed_by_prefix(var: &std::ffi::OsStr) -> bool {
    let name = var.to_string_lossy().to_ascii_uppercase();
    [
        "GIT_",
        "CLAUDE",
        "T3_",
        "T3CODE_",
        "FOOTNOTE_SUBAGENT",
        "BASH_",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

/// Build an isolated `assert_cmd::Command` for the `footnote` binary.
///
/// Sets `FOOTNOTE_STATE_DIR` to `state`, points `FOOTNOTE_POLICY_FILE` at a
/// non-existent sentinel inside `state` so host `/etc/footnote/policy.json` or
/// `%ProgramData%/footnote/policy.json` cannot leak into tests, sets
/// `FOOTNOTE_INSTALL_SKIP_DAEMON=1` so `install` calls cannot mutate host
/// scheduled tasks or services, and scrubs `GIT_*` and agent config-home
/// environment variables inherited from hooks, worktree shells, or the host
/// environment.
#[allow(dead_code)]
pub fn cli_cmd(state: &Path) -> assert_cmd::Command {
    cli_cmd_for(assert_cmd::cargo::cargo_bin!("footnote"), state)
}

/// Build an isolated `assert_cmd::Command` for an arbitrary `footnote` binary
/// path.
///
/// Applies the same isolation as [`cli_cmd`]: sets `FOOTNOTE_STATE_DIR`,
/// `FOOTNOTE_POLICY_FILE`, and `FOOTNOTE_INSTALL_SKIP_DAEMON=1`, and scrubs
/// `GIT_*` and agent config-home environment variables.
#[allow(dead_code)]
pub fn cli_cmd_for(exe: impl AsRef<std::ffi::OsStr>, state: &Path) -> assert_cmd::Command {
    let mut cmd = assert_cmd::Command::new(exe);
    cmd.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("FOOTNOTE_INSTALL_SKIP_DAEMON", "1");
    for (var, _) in std::env::vars_os() {
        if scrubbed_by_prefix(&var) {
            cmd.env_remove(var);
        }
    }
    for var in SCRUBBED_GIT_VARS.iter().chain(SCRUBBED_AGENT_HOME_VARS) {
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
///
/// Applies the same isolation as [`cli_cmd`]: sets `FOOTNOTE_STATE_DIR`,
/// `FOOTNOTE_POLICY_FILE`, and `FOOTNOTE_INSTALL_SKIP_DAEMON=1`, and scrubs
/// `GIT_*` and agent config-home environment variables.
#[allow(dead_code)]
pub fn std_cmd_for(exe: &Path, state: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("FOOTNOTE_INSTALL_SKIP_DAEMON", "1");
    for (var, _) in std::env::vars_os() {
        if scrubbed_by_prefix(&var) {
            cmd.env_remove(var);
        }
    }
    for var in SCRUBBED_GIT_VARS.iter().chain(SCRUBBED_AGENT_HOME_VARS) {
        cmd.env_remove(var);
    }
    cmd
}

/// Wait for a daemon to publish its endpoint, reporting early exits immediately.
#[allow(dead_code)]
pub fn wait_for_daemon_endpoint(daemon: &mut Child, state: &Path) {
    use std::io::Read;
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = daemon.try_wait().expect("check daemon status") {
            let mut stdout = String::new();
            let mut stderr = String::new();
            if let Some(mut pipe) = daemon.stdout.take() {
                let _ = pipe.read_to_string(&mut stdout);
            }
            if let Some(mut pipe) = daemon.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            panic!(
                "daemon exited before publishing endpoint: {status}; stdout: {stdout}; stderr: {stderr}"
            );
        }
        if state.join("daemon.endpoint").is_file() && state.join("daemon.token").is_file() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not publish endpoint and token in time"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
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

#[allow(dead_code)]
pub fn scrub_git_env(cmd: &mut Command) {
    for (var, _) in std::env::vars_os() {
        if scrubbed_by_prefix(&var) {
            cmd.env_remove(var);
        }
    }
}

#[allow(dead_code)]
pub fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    scrub_git_env(&mut cmd);
    cmd
}

/// Make `dir` a git repository. A non-git folder under the system temp root is ephemeral scratch and resolves to the
/// `global` scope (#176), so a test that needs a named project there gives it a real repo; its folder name is the scope.
// Some feature sets compile out every test that calls it.
#[allow(dead_code)]
pub fn init_git_repo(dir: &Path) {
    let out = git_cmd()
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

/// Create an isolated temporary directory, honouring `TMPDIR` when set.
#[allow(dead_code)]
pub fn tmp() -> tempfile::TempDir {
    tempfile::tempdir_in(
        std::env::var("TMPDIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into()),
    )
    .unwrap()
}

/// `PATH` stripped of directories containing Footnote Code compiler indexers
/// (`rust-analyzer`, `scip-typescript`, `scip-python`).
#[allow(dead_code)]
pub fn path_without_indexers() -> &'static std::ffi::OsString {
    static PATH: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let has_indexer = |dir: &Path| {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                    ["rust-analyzer", "scip-typescript", "scip-python"]
                        .iter()
                        .any(|t| {
                            name.strip_prefix(t)
                                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                        })
                })
        };
        std::env::join_paths(std::env::split_paths(&path).filter(|d| !has_indexer(d))).unwrap()
    })
}

/// Recursively copy `src` into `dst`.
#[allow(dead_code)]
pub fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).unwrap();
        }
    }
}

/// Minimal SCIP protobuf fixture encoders shared by code-graph integration tests.
#[allow(dead_code)]
pub mod scip_fixture {
    pub fn varint(mut n: usize) -> Vec<u8> {
        let mut v = vec![];
        while n >= 0x80 {
            v.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        v.push(n as u8);
        v
    }

    pub fn field(n: u8, bytes: &[u8]) -> Vec<u8> {
        let mut v = vec![n << 3 | 2];
        v.extend(varint(bytes.len()));
        v.extend_from_slice(bytes);
        v
    }

    /// A SCIP index of `src/a.ts`: `f` and `g` defined, `g` calls `f`.
    pub fn mock_ts_scip_index() -> Vec<u8> {
        let (f, g) = (
            "scip-typescript npm demo 1.0.0 src/`a.ts`/f().",
            "scip-typescript npm demo 1.0.0 src/`a.ts`/g().",
        );
        let occ = |range: &[u8], sym: &str, roles: u8, enc: Option<&[u8]>| {
            let mut o = field(1, range);
            o.extend(field(2, sym.as_bytes()));
            if roles != 0 {
                o.extend([3 << 3, roles]);
            }
            if let Some(e) = enc {
                o.extend(field(7, e));
            }
            field(2, &o)
        };
        let mut doc = field(1, b"src/a.ts");
        doc.extend(occ(&[0, 9, 10], f, 1, Some(&[0, 0, 0, 15])));
        doc.extend(occ(&[1, 9, 10], g, 1, Some(&[1, 0, 1, 22])));
        doc.extend(occ(&[1, 15, 16], f, 0, None));
        field(2, &doc)
    }

    /// A SCIP index with a single definition occurrence in `path`.
    pub fn mock_ts_single_def_scip(path: &[u8], sym: &str) -> Vec<u8> {
        let mut occ = field(1, &[0, 16, 21]);
        occ.extend(field(2, sym.as_bytes()));
        occ.extend([3 << 3, 1]);
        occ.extend(field(7, &[0, 0, 0, 26]));
        let mut doc = field(1, path);
        doc.extend(field(2, &occ));
        field(2, &doc)
    }
}

/// Loopback HTTP mock server helpers for docs integration tests.
#[allow(dead_code)]
pub mod mock_http {
    use std::{
        collections::HashMap,
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };

    pub type Routes = Arc<Mutex<HashMap<String, (u16, &'static str, Vec<u8>)>>>;
    pub type Log = Arc<Mutex<Vec<String>>>;

    /// Both loopback families on one port: Windows takes 2 s to refuse `::1` before trying IPv4.
    fn bind_loopbacks() -> (u16, Vec<TcpListener>) {
        loop {
            let v4 = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = v4.local_addr().unwrap().port();
            match TcpListener::bind(("::1", port)) {
                Ok(v6) => return (port, vec![v4, v6]),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(_) => return (port, vec![v4]), // no IPv6 loopback on this host
            }
        }
    }

    /// Spawn a loopback HTTP server handling each request with `handler(path, raw_request) -> raw_http_response`.
    pub fn serve_raw<F>(handler: F) -> (u16, Log)
    where
        F: Fn(&str, &str) -> Vec<u8> + Send + Sync + 'static,
    {
        let (port, listeners) = bind_loopbacks();
        let log: Log = Arc::default();
        let seen = log.clone();
        let handler = Arc::new(handler);
        for listener in listeners {
            let (seen, handler) = (seen.clone(), handler.clone());
            thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let (seen, handler) = (seen.clone(), handler.clone());
                    thread::spawn(move || {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                        seen.lock().unwrap().push(path.clone());
                        let reply = handler(&path, &req);
                        let _ = stream.write_all(&reply);
                    });
                }
            });
        }
        (port, log)
    }

    #[test]
    fn loopback_server_answers_on_both_families() {
        if std::net::TcpListener::bind("[::1]:0").is_err() {
            return; // no IPv6 loopback on this host
        }
        let (port, _) = serve_routes(Routes::default());
        std::net::TcpStream::connect(("::1", port)).expect("[::1] must be listening");
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("127.0.0.1 must be listening");
    }

    /// Spawn a loopback HTTP server backed by a mutable `(status, content_type, body)` route map.
    pub fn serve_routes(routes: Routes) -> (u16, Log) {
        serve_raw(move |path, _req| {
            let entry = routes.lock().unwrap().get(path).cloned();
            let (status, ctype, body) = match entry {
                Some((code, ct, b)) => (code, ct, b),
                None => (404, "text/plain", Vec::new()),
            };
            let mut out = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(&body);
            out
        })
    }
}

/// Generate a throwaway Ed25519 keypair, returning `(pkcs8_der, public_key_hex)`.
#[allow(dead_code)]
pub fn generate_ed25519_keypair() -> (Vec<u8>, String) {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .unwrap()
        .as_ref()
        .to_vec();
    let pub_hex = footnote_core::hex_lower(
        Ed25519KeyPair::from_pkcs8(&pkcs8)
            .unwrap()
            .public_key()
            .as_ref(),
    );
    (pkcs8, pub_hex)
}

/// Sign a release `.sig` manifest for `asset` at `version` with `sha256` using `pkcs8` DER bytes.
#[allow(dead_code)]
pub fn sign_release_sig(pkcs8: &[u8], asset: &str, version: &str, sha256: &str) -> String {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8).unwrap();
    let kid =
        footnote_core::hex_lower(&footnote_core::Sha256::digest(pair.public_key().as_ref())[..8]);
    let v = version.trim().strip_prefix('v').unwrap_or(version.trim());
    let payload =
        format!("footnote-sig-v1\nkey_id={kid}\nasset={asset}\nversion={v}\nsha256={sha256}\n");
    let sig = pair.sign(payload.as_bytes());
    format!("{payload}sig={}\n", footnote_core::hex_lower(sig.as_ref()))
}

/// Sign arbitrary bytes with an Ed25519 PKCS#8 DER key.
#[allow(dead_code)]
pub fn sign_ed25519_pkcs8(der: &[u8], payload: &[u8]) -> Vec<u8> {
    ring::signature::Ed25519KeyPair::from_pkcs8(der)
        .unwrap()
        .sign(payload)
        .as_ref()
        .to_vec()
}
