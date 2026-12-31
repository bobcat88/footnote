//! End-to-end checks for the zero-configuration agent path.
//!
//! These deliberately avoid starting a child daemon: on Windows a spawned child
//! inherits the test binary's stdout pipe and keeps it open, which hangs the test
//! harness. The shared-daemon protocol is covered by unit tests inside
//! `src/daemon.rs`, which bind the listener in-process.
use assert_cmd::Command;
use serde_json::Value;
use std::{fs, path::PathBuf};

mod common;

/// Poll every 20 ms until `ready` holds or `cap` passes; `true` when it held. Caps stay generous, so a loaded machine only
/// costs time, while a fast one no longer waits out a fixed pause.
fn wait_until(cap: std::time::Duration, mut ready: impl FnMut() -> bool) -> bool {
    let end = std::time::Instant::now() + cap;
    loop {
        if ready() {
            return true;
        }
        if std::time::Instant::now() >= end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn bin(state: &std::path::Path) -> Command {
    common::cli_cmd(state)
}

/// Assert no resident daemon was spawned in `state`, killing any stray PID before failing so binaries are not locked.
fn assert_no_daemon_spawned(state: &std::path::Path) {
    let pid_file = state.join("daemon.pid");
    if pid_file.is_file() {
        if let Ok(pid) = fs::read_to_string(&pid_file) {
            let pid = pid.trim();
            if !pid.is_empty() {
                let _ = if cfg!(windows) {
                    std::process::Command::new("taskkill")
                        .args(["/F", "/PID", pid])
                        .status()
                } else {
                    std::process::Command::new("kill").arg(pid).status()
                };
            }
        }
        panic!(
            "temp-state mcp test must not spawn a daemon ({})",
            pid_file.display()
        );
    }
}

fn tmp() -> tempfile::TempDir {
    common::tmp()
}

fn fixture(t: &tempfile::TempDir) -> PathBuf {
    let root = t.path().join("notes");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("sqlite.md"),
        "# SQLite\n## WAL\nCheckpoint latency is amortized by batching writes.\n",
    )
    .unwrap();
    let db = t.path().join("k.db");
    let state = t.path().join("fixture-state");
    bin(&state)
        .arg("--db")
        .arg(&db)
        .args(["index", "--root"])
        .arg(&root)
        .arg("--allow")
        .arg(&root)
        .assert()
        .success();
    db
}

#[test]
fn an_agent_gets_working_tools_and_automatic_security_state() {
    let t = tmp();
    let db = fixture(&t);
    let state = t.path().join("state");
    // In-process MCP: `resident: false` keeps `mcp` from starting a daemon in this temp state dir.
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("memory.json"), r#"{"resident": false}"#).unwrap();

    let input = format!(
        "{}\n{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_stats","arguments":{}}}),
    );
    let out = bin(&state)
        .arg("--db")
        .arg(&db)
        .arg("mcp")
        .write_stdin(input)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(out).unwrap();
    assert!(stdout.contains("serverInfo"), "{stdout}");
    assert!(
        stdout.contains("_meta"),
        "tool result not audit-bound: {stdout}"
    );

    // Security material appears without any flag or key file being supplied.
    for name in ["audit.jsonl", "audit.key"] {
        assert!(state.join(name).exists(), "missing automatic {name}");
    }
    // And the automatic log verifies against the automatic key.
    let verified = bin(&state)
        .args(["audit", "verify", "--file"])
        .arg(state.join("audit.jsonl"))
        .arg("--mac-key")
        .arg(state.join("audit.key"))
        .output()
        .unwrap();
    assert!(verified.status.success(), "{verified:?}");
    let report: Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(report["entries"], 1);
    assert_eq!(report["mac"], "verified");
    assert_no_daemon_spawned(&state);
}

/// Dry-run writes nothing, then real install registers detected agents so the user does not hand-edit files.
#[test]
fn install_dry_run_and_registers_detected_agents() {
    let t = tmp();
    let db = fixture(&t);
    let state = t.path().join("state");
    let home = t.path().join("home");
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::create_dir_all(home.join(".gemini/config")).unwrap();

    let dry = bin(&state)
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        .arg("--db")
        .arg(&db)
        .args(["install", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry.status.success(), "{dry:?}");
    let report: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    // Windows registers a logon task (dry run: nothing created); elsewhere registration is manual for now.
    let expected = if cfg!(windows) {
        "dry-run"
    } else {
        "manual on this platform"
    };
    assert_eq!(report["daemon"]["status"], expected);
    assert!(
        !home.join(".codex/config.toml").exists(),
        "dry run wrote an agent config"
    );
    assert!(
        !home.join(".gemini/config/mcp_config.json").exists(),
        "dry run wrote an agent config"
    );

    let out = bin(&state)
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        .env("FOOTNOTE_INSTALL_SKIP_DAEMON", "1")
        .arg("--db")
        .arg(&db)
        .arg("install")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let install_report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(install_report["daemon"]["status"], "skipped");

    let codex = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(codex.contains("[mcp_servers.footnote]"), "{codex}");
    assert!(codex.contains("mcp"), "{codex}");

    let agy: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(agy["mcpServers"]["footnote"]["args"][2], "mcp");
    assert_eq!(
        agy["mcpServers"]["footnote"]["tools"]["footnote_recall"]["eager"],
        true
    );
    #[cfg(feature = "code")]
    assert_eq!(
        agy["mcpServers"]["footnote"]["tools"]["footnote_code"]["eager"],
        true
    );
    assert!(!home.join(".gemini/settings.json").exists());
}

/// The memory hook's per-prompt recall through a daemon started on demand, which leaves by itself once idle.
/// The daemon's stdio is null, so it cannot hold the harness's pipes open (see the module note).
#[test]
fn the_hook_recalls_through_a_resident_daemon_that_leaves_when_idle() {
    use std::process::Stdio;
    let t = tmp();
    let db = t.path().join("memory.db");
    let state = t.path().join("state");
    // Metrics on (#517): every daemon request writes a span with its outcome.
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("memory.json"), r#"{"metrics": true}"#).unwrap();
    let memory = serde_json::json!([{"text": "Always show relative % gaps in every benchmark table.", "kind": "preference",
                                     "scope": "global", "observed_at": "2026-11-15"}]);
    bin(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(memory.to_string())
        .assert()
        .success();
    let recall = |extra: &[&str]| {
        bin(&state)
            .arg("--db")
            .arg(&db)
            .args(["memory-recall", "--resident"])
            .args(extra)
            .args(["--", "benchmark table gaps"])
            .output()
            .unwrap()
    };
    let answered =
        |o: &std::process::Output| !String::from_utf8_lossy(&o.stdout).contains("\"error\"");
    // No daemon: --resident fails, so the hook falls back to its own search.
    assert!(!answered(&recall(&[])));

    let mut daemon = common::KillOnDrop::new(
        common::std_cmd(&state)
            .arg("--db")
            .arg(&db)
            .args([
                "serve",
                "--mcp",
                "--daemon",
                "--no-audit",
                "--idle-seconds",
                "5",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Wait for the daemon to be ready, not for a fixed few seconds: a loaded machine can take far longer to start it.
    let pid = state.join("daemon.pid");
    wait_until(std::time::Duration::from_secs(60), || {
        pid.is_file() || daemon.try_wait().unwrap().is_some()
    });
    if let Some(status) = daemon.try_wait().unwrap() {
        panic!("daemon exited before publishing endpoint: {status}");
    }
    assert!(pid.is_file(), "daemon did not publish PID");
    assert!(state.join("daemon.identity").is_file());
    assert!(state.join("daemon.endpoint").is_file());
    let ready_by = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut out = recall(&[]);
    while !answered(&out) && std::time::Instant::now() < ready_by {
        if let Some(status) = daemon.try_wait().unwrap() {
            panic!("daemon exited before answering recall: {status}");
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
        out = recall(&[]);
    }
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    assert!(v["memories"].to_string().contains("relative % gaps"), "{v}");

    // Idle with no session open: the daemon exits on its own.
    let mut gone = None;
    wait_until(std::time::Duration::from_secs(60), || {
        gone = daemon.try_wait().unwrap();
        gone.is_some()
    });
    let Some(status) = gone else {
        daemon.kill().unwrap();
        panic!("daemon still running after its idle time");
    };
    assert!(status.success(), "daemon exited with {status}");
    for name in ["daemon.pid", "daemon.identity", "daemon.endpoint"] {
        assert!(!state.join(name).exists(), "left {name} after idle exit");
    }
    let spans: Vec<Value> = std::fs::read_to_string(state.join("metrics.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &Value| v["span"].is_string())
        .collect();
    for name in ["daemon.tools/call", "mcp.footnote_memory_recall"] {
        assert!(
            spans.iter().any(|v| v["span"] == name && v["ok"] == true),
            "{name} missing: {spans:?}"
        );
    }
}

/// `footnote update` replaces the binary under a running daemon: the daemon leaves so the next hook call starts the
/// new build (#515), even with no idle limit (the logon task's daemon).
#[test]
fn a_daemon_leaves_once_its_binary_is_replaced() {
    use std::process::Stdio;
    let t = tmp();
    let db = fixture(&t);
    let exe = t
        .path()
        .join(format!("footnote{}", std::env::consts::EXE_SUFFIX));
    fs::copy(assert_cmd::cargo::cargo_bin!("footnote"), &exe).unwrap();
    let state_dir = t.path().join("state");
    fs::create_dir(&state_dir).unwrap();
    let sentinel = t.path().join("original");
    fs::write(&sentinel, "untouched").unwrap();
    fs::hard_link(&sentinel, state_dir.join("daemon.endpoint")).unwrap();
    let mut daemon = common::KillOnDrop::new(
        common::std_cmd_for(&exe, &state_dir)
            .arg("--db")
            .arg(&db)
            .args(["serve", "--mcp", "--daemon", "--no-audit"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Started once it has published its endpoint (a socket file on Unix); it must still be running then.
    wait_until(std::time::Duration::from_secs(60), || {
        daemon.try_wait().unwrap().is_some()
            || fs::read_to_string(state_dir.join("daemon.endpoint"))
                .is_ok_and(|s| s.starts_with("footnote-"))
    });
    assert!(daemon.try_wait().unwrap().is_none(), "daemon did not start");

    // What `footnote update` does: set the running binary aside, put another build in its place.
    fs::rename(&exe, t.path().join("footnote.replaced")).unwrap();
    fs::write(&exe, b"another build").unwrap();
    let mut gone = None;
    wait_until(std::time::Duration::from_secs(60), || {
        gone = daemon.try_wait().unwrap();
        gone.is_some()
    });
    if gone.is_none() {
        daemon.kill().unwrap();
        panic!("daemon still serving the old build after the update");
    }
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "untouched");
    for name in ["daemon.pid", "daemon.identity", "daemon.endpoint"] {
        assert!(!state_dir.join(name).exists(), "left {name} after update");
    }
}

#[test]
fn private_state_precedes_even_a_failed_token_load() {
    let t = tmp();
    let state = t.path().join("state");
    fs::create_dir(&state).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(state.join("daemon.token"), "bad").unwrap();
    bin(&state)
        .arg("--db")
        .arg(t.path().join("memory.db"))
        .args(["serve", "--mcp", "--daemon", "--no-audit"])
        .assert()
        .failure();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    #[cfg(windows)]
    {
        let acl = std::process::Command::new("icacls")
            .arg(&state)
            .output()
            .unwrap();
        assert!(acl.status.success());
        assert!(!String::from_utf8_lossy(&acl.stdout).contains("(I)"));
    }
    assert!(!state.join("daemon.endpoint").exists());
}

/// Run a real proxy with stdin kept open across a transport failure.
fn with_relay(check: impl FnOnce(&mut std::process::Child, &mut std::process::Child)) {
    use std::process::Stdio;
    let t = tmp();
    let db = fixture(&t);
    let state = t.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("memory.json"), r#"{"resident":false}"#).unwrap();
    let footnote = || {
        let mut c = common::std_cmd(&state);
        c.arg("--db").arg(&db);
        c
    };
    let mut daemon = common::KillOnDrop::new(
        footnote()
            .args(["serve", "--mcp", "--daemon", "--no-audit"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let endpoint = state.join("daemon.endpoint");
    wait_until(std::time::Duration::from_secs(60), || {
        endpoint.exists() || daemon.try_wait().unwrap().is_some()
    });
    if let Some(status) = daemon.try_wait().unwrap() {
        panic!("daemon exited before publishing endpoint: {status}");
    }
    assert!(endpoint.exists(), "daemon did not publish endpoint");
    let mut proxy = common::KillOnDrop::new(
        footnote()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    use std::io::{BufRead, Write};
    writeln!(
        proxy.stdin.as_mut().unwrap(),
        "{}",
        serde_json::json!({"id":1,"method":"ping"})
    )
    .unwrap();
    let mut reply = String::new();
    std::io::BufReader::new(proxy.stdout.as_mut().unwrap())
        .read_line(&mut reply)
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["id"], 1);
    check(&mut daemon, &mut proxy);
}

#[test]
fn nested_id_does_not_delay_relay_eof() {
    use std::io::Write;
    with_relay(|_, proxy| {
        writeln!(
            proxy.stdin.take().unwrap(),
            "{}",
            serde_json::json!({"method":"notifications/progress","params":{"id":2}})
        )
        .unwrap();
        assert!(wait_until(std::time::Duration::from_secs(30), || proxy
            .try_wait()
            .unwrap()
            .is_some_and(|s| s.success())));
    });
}

#[test]
fn closed_stdout_stops_relay_with_stdin_open() {
    use std::io::Write;
    with_relay(|_, proxy| {
        drop(proxy.stdout.take());
        writeln!(
            proxy.stdin.as_mut().unwrap(),
            "{}",
            serde_json::json!({"id":2,"method":"ping"})
        )
        .unwrap();
        assert!(wait_until(std::time::Duration::from_secs(30), || proxy
            .try_wait()
            .unwrap()
            .is_some_and(|s| s.success())));
    });
}

#[test]
fn daemon_eof_wakes_relay_with_stdin_open() {
    use std::io::{BufRead, BufReader};
    with_relay(|daemon, proxy| {
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        let err = proxy.stderr.take().unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if line.contains("serving in-process") {
                    let _ = send.send(());
                    break;
                }
            }
        });
        recv.recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        // An unterminated final request consumes EOF while reading its line.
        // The next read must still see EOF after falling back in-process.
        use std::io::Write;
        proxy
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"id":2,"method":"ping"}"#)
            .unwrap();
        assert!(wait_until(std::time::Duration::from_secs(30), || proxy
            .try_wait()
            .unwrap()
            .is_some_and(|s| s.success())));
        let mut reply = String::new();
        BufReader::new(proxy.stdout.take().unwrap())
            .read_line(&mut reply)
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["id"], 2);
    });
}

/// Feed `input` to a real proxy, close its stdin, and return every reply line it printed (#719).
fn relay_replies(input: Vec<u8>) -> Vec<Value> {
    use std::io::Read;
    let mut replies = Vec::new();
    with_relay(|_, proxy| {
        let mut stdin = proxy.stdin.take().unwrap();
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&input);
        });
        assert!(wait_until(std::time::Duration::from_secs(30), || proxy
            .try_wait()
            .unwrap()
            .is_some()));
        let mut out = String::new();
        proxy
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let _ = writer.join();
        replies = out
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
    });
    replies
}

#[test]
fn relay_answers_an_unterminated_final_request() {
    let replies = relay_replies(br#"{"id":2,"method":"ping"}"#.to_vec());
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["id"], 2);
}

#[test]
fn relay_waits_for_the_error_to_a_batch_or_malformed_json() {
    let replies = relay_replies(b"[{\"id\":2,\"method\":\"ping\"}]\n".to_vec());
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["error"]["code"], -32600);
    let replies = relay_replies(b"{not json\n".to_vec());
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["error"]["code"], -32700);
}

#[test]
fn relay_rejects_an_oversize_frame_and_keeps_serving() {
    let mut input = br#"{"id":3,"method":"ping","pad":""#.to_vec();
    input.resize(1_100_000, b'x');
    input.extend_from_slice(b"\"}\n{\"id\":4,\"method\":\"ping\"}\n");
    let replies = relay_replies(input);
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["id"], 4);
}

#[test]
fn relay_closes_when_oversize_frame_exceeds_discard_cap() {
    use std::io::{Read, Write};
    with_relay(|_, proxy| {
        let mut stdin = proxy.stdin.take().unwrap();
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let input = vec![b'x'; 1_000_001 + 64 * 1024 * 1024];
            let _ = stdin.write_all(&input);
            let _ = stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":862,\"method\":\"ping\"}\n");
            let _ = hold.recv();
        });
        let closed = wait_until(std::time::Duration::from_secs(30), || {
            proxy.try_wait().unwrap().is_some()
        });
        drop(release);
        writer.join().unwrap();
        assert!(closed, "relay kept the session open");
        let mut out = String::new();
        proxy
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert!(out.is_empty(), "unexpected replies: {out}");
    });
}

/// An agent's relay outlives its daemon: once the daemon stops (an install replacing the binary, a crash), the
/// next call is answered in-process instead of the agent losing its memory tools until it reconnects.
#[test]
fn an_agent_keeps_its_tools_when_the_daemon_stops() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let t = tmp();
    let db = t.path().join("memory.db");
    let state = t.path().join("state");
    let memory = serde_json::json!([{"text": "The relay falls back in-process.", "kind": "fact",
                                     "scope": "global", "observed_at": "2026-11-17"}]);
    bin(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(memory.to_string())
        .assert()
        .success();
    let footnote = || {
        let mut c = common::std_cmd(&state);
        c.arg("--db").arg(&db);
        c
    };
    let mut daemon = common::KillOnDrop::new(
        footnote()
            .args([
                "serve",
                "--mcp",
                "--daemon",
                "--no-audit",
                "--idle-seconds",
                "30",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Wait until the daemon answers, so the relay below really connects to it.
    let up = || {
        let o = footnote()
            .args(["memory-recall", "--resident", "--", "relay"])
            .output()
            .unwrap();
        !String::from_utf8_lossy(&o.stdout).contains("\"error\"")
    };
    assert!(wait_until(std::time::Duration::from_secs(60), up));

    let mut relay = common::KillOnDrop::new(
        footnote()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = relay.stdin.take().unwrap();
    let mut output = BufReader::new(relay.stdout.take().unwrap());
    let mut call = |id: u64| {
        let req = serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/list"});
        writeln!(input, "{req}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let v: Value =
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("reply {id}: {line:?}"));
        assert_eq!(v["id"], id, "{v}");
        assert!(v["result"]["tools"].is_array(), "{v}");
    };
    call(1);
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    call(2);
    call(3);
    drop(call);
    drop(input);
    let done = relay.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    assert!(
        String::from_utf8_lossy(&done.stderr).contains("serving in-process"),
        "{done:?}"
    );
}

/// The memory hook starts a daemon only when none is there. A daemon that is there but slow to answer (still loading its
/// models after a start, or busy) keeps its socket and the hook answers that prompt by keyword: a second daemon would take
/// the socket over (on Unix a new listener replaces the socket file) and leave the first one holding its models with no new
/// connection.
#[cfg(unix)]
#[test]
fn the_hook_starts_a_daemon_only_when_none_is_there() {
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::{Command as Std, Stdio};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};
    /// A daemon this test started, stopped when dropped: also when an assertion fails half-way.
    struct Started(std::process::Child);
    impl Drop for Started {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let t = tmp();
    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let db = state.join("memory.db");
    let memory = serde_json::json!([{"text": "Always show relative % gaps in every benchmark table.", "kind": "preference",
                                     "scope": "global", "observed_at": "2026-11-23"}]);
    bin(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(memory.to_string())
        .assert()
        .success();
    // A model folder makes the hook recall through the resident daemon; the hook itself never loads it.
    fs::write(
        state.join("memory.json"),
        serde_json::json!({"models": [t.path().join("model")], "resident": true, "idle_seconds": 2}).to_string(),
    )
    .unwrap();
    let hook = |session: &str| {
        let event = serde_json::json!({"hook_event_name": "UserPromptSubmit", "session_id": session,
                                       "cwd": env!("CARGO_MANIFEST_DIR"), "prompt": "benchmark table gaps"});
        let out = bin(&state)
            .arg("hook")
            .write_stdin(event.to_string())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let pid = || fs::read_to_string(state.join("daemon.pid")).unwrap_or_default();
    let start_daemon = || {
        Started(
            common::std_cmd(&state)
                .arg("--db")
                .arg(&db)
                .args(["serve", "--mcp", "--daemon", "--no-audit"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };

    // The daemon's socket path, from a daemon started and killed (the socket file stays behind).
    let daemon = start_daemon();
    let deadline = Instant::now() + Duration::from_secs(60);
    let sock = loop {
        let found = fs::read_dir(&state)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "sock"));
        if let Some(sock) = found {
            break sock;
        }
        assert!(Instant::now() < deadline, "the daemon made no socket");
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(daemon);
    let _ = fs::remove_file(&sock);

    // A daemon that accepts connections and does not answer yet, like one still loading its models.
    let listener = UnixListener::bind(&sock).unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    let before = pid();
    assert!(hook("slow").contains("relative % gaps"), "keyword answer");
    assert!(wait_until(Duration::from_secs(10), || accepted
        .load(Ordering::SeqCst)
        >= 1));
    let seen = accepted.load(Ordering::SeqCst);
    assert!(seen >= 1, "the hook did not try the daemon");
    let _probe = UnixStream::connect(&sock).unwrap();
    // The accept thread counts the probe; wait for that, then check that nothing else was accepted.
    wait_until(Duration::from_secs(10), || {
        accepted.load(Ordering::SeqCst) > seen
    });
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        seen + 1,
        "another daemon took the socket over"
    );
    assert_eq!(pid(), before, "the hook started a second daemon");

    // A real daemon that answers in time but fails this call (the model folder does not exist): it keeps its socket too.
    // Clear the stall backoff written by the hanging-listener scenario above so the next scenarios actually probe.
    fs::remove_file(&sock).unwrap();
    let _ = fs::remove_dir_all(state.join("memory-hook/daemon-backoff"));
    let mut daemon = start_daemon();
    let serving = daemon.0.id().to_string();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !(pid() == serving && UnixStream::connect(&sock).is_ok()) {
        assert!(Instant::now() < deadline, "the daemon did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        hook("failing").contains("relative % gaps"),
        "keyword answer"
    );
    assert!(
        UnixStream::connect(&sock).is_ok(),
        "daemon socket disappeared"
    );
    assert_eq!(pid(), serving, "the hook started a second daemon");
    assert!(daemon.0.try_wait().unwrap().is_none(), "the daemon stopped");
    drop(daemon);

    // No daemon at all: the hook starts one for the next prompts, which leaves after its idle time.
    let _ = fs::remove_file(&sock);
    let before = pid();
    let _daemon_guard = common::KillDaemonOnDrop::new(&state);
    assert!(hook("none").contains("relative % gaps"), "keyword answer");
    let deadline = Instant::now() + Duration::from_secs(60);
    let started = loop {
        let now = pid();
        if now != before && UnixStream::connect(&sock).is_ok() {
            break now;
        }
        assert!(
            Instant::now() < deadline,
            "no daemon started when none was there"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let alive = || {
        Std::new("kill")
            .args(["-0", started.trim()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while alive() {
        if Instant::now() > deadline {
            let _ = Std::new("kill").arg(started.trim()).status();
            panic!("the daemon the hook started did not leave after its idle time");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Each product's switch (goal 12): off removes its tools from the agent's list and refuses calls at once, on a server
/// already running; the other products keep working.
#[test]
fn a_switched_off_product_leaves_the_agents_tools() {
    let t = tmp();
    let corpus = fixture(&t);
    let memory = t.path().join("memory.db");
    let state = t.path().join("state");
    // In-process MCP: `resident: false` keeps `mcp` from starting a daemon in this temp state dir.
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("memory.json"), r#"{"resident": false}"#).unwrap();
    let footnote = || bin(&state);
    let session = |db: &PathBuf, calls: &[Value]| -> Vec<Value> {
        let input: String = calls.iter().map(|c| format!("{c}\n")).collect();
        let out = footnote()
            .arg("--db")
            .arg(db)
            .arg("mcp")
            .write_stdin(input)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let list = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let call = |name: &str, args: Value| serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}});
    let names = |r: &Value| -> Vec<String> {
        r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    let refused = |r: &Value| {
        r["result"]["isError"] == true && r["result"].to_string().contains("switched off")
    };
    let set = |key: &str, v: &str| {
        footnote()
            .args(["config", "set", key, v])
            .assert()
            .success()
    };

    let note = serde_json::json!([{"text": "Switches are per product.", "kind": "fact", "scope": "global", "observed_at": "2026-11-17"}]);
    footnote()
        .arg("--db")
        .arg(&memory)
        .arg("remember")
        .write_stdin(note.to_string())
        .assert()
        .success();
    let on = session(&memory, std::slice::from_ref(&list));
    assert_no_daemon_spawned(&state);
    assert!(
        names(&on[0]).contains(&"footnote_remember".to_string()),
        "{on:?}"
    );

    if names(&on[0]).iter().any(|n| n == "footnote_code") {
        set("code.enabled", "false");
        let r = session(
            &memory,
            &[
                list.clone(),
                call("footnote_code", serde_json::json!({"target": "main"})),
            ],
        );
        assert!(!names(&r[0]).iter().any(|n| n == "footnote_code"), "{r:?}");
        assert!(
            names(&r[0]).iter().any(|n| n == "footnote_remember"),
            "{r:?}"
        );
        assert!(refused(&r[1]), "{r:?}");
    }

    set("memory.enabled", "false");
    let r = session(
        &memory,
        &[list.clone(), call("footnote_stats", serde_json::json!({}))],
    );
    assert!(
        !names(&r[0])
            .iter()
            .any(|n| n == "footnote_remember" || n == "footnote_stats"),
        "{r:?}"
    );
    assert!(refused(&r[1]), "{r:?}");
    // Library is its own switch: its corpus still answers while Memory is off.
    let r = session(
        &corpus,
        &[call(
            "footnote_recall",
            serde_json::json!({"query": "checkpoint"}),
        )],
    );
    assert_eq!(r[0]["result"]["isError"], false, "{r:?}");

    set("library.enabled", "false");
    let r = session(
        &corpus,
        &[
            list.clone(),
            call(
                "footnote_recall",
                serde_json::json!({"query": "checkpoint"}),
            ),
        ],
    );
    assert!(
        !names(&r[0]).iter().any(|n| n == "footnote_recall"),
        "{r:?}"
    );
    assert!(refused(&r[1]), "{r:?}");

    set("memory.enabled", "true");
    let r = session(&memory, &[call("footnote_stats", serde_json::json!({}))]);
    assert_eq!(r[0]["result"]["isError"], false, "{r:?}");

    let status: Value =
        serde_json::from_slice(&footnote().arg("status").output().unwrap().stdout).unwrap();
    assert_eq!(status["products"]["library"]["enabled"], false, "{status}");
    assert_no_daemon_spawned(&state);
}

/// The daemon runs the memory health check when it starts (#312): an expired handoff leaves recall although nothing was
/// saved, and the run is recorded for the launcher.
#[test]
fn the_daemon_retires_expired_handoffs_when_it_starts() {
    use std::process::Stdio;
    let t = tmp();
    let state = t.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let db = state.join("memory.db");
    let day = (time::OffsetDateTime::now_utc().date() - time::Duration::days(1)).to_string();
    let memory = serde_json::json!([{"text": "Handoff: finish the exporter.", "kind": "session",
                                     "scope": "alpha", "observed_at": day, "tags": ["handoff"]}]);
    bin(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(memory.to_string())
        .assert()
        .success();
    // Saved 60 hours ago.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE memory_saved_at SET saved_at=saved_at-60*3600", [])
        .unwrap();
    let mut daemon = common::KillOnDrop::new(
        common::std_cmd(&state)
            .arg("--db")
            .arg(&db)
            .args(["serve", "--mcp", "--daemon", "--no-audit"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let recorded = state.join("memory-health.json");
    let by = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !recorded.exists() && std::time::Instant::now() < by {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    daemon.kill().unwrap();
    let _ = daemon.wait();
    let last: Value = serde_json::from_slice(&std::fs::read(&recorded).unwrap()).unwrap();
    assert_eq!(last["handoffs"], 1, "{last}");
    assert_eq!(last["trigger"], "daemon");
    let live: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sources WHERE status='indexed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(live, 0, "the expired handoff is out of recall");
}

/// An MCP server started with no daemon running starts one and is served by it, so the session never holds a private copy
/// of the models (#391). The daemon is the test's own, in its own state folder, and leaves after two idle seconds.
#[test]
fn an_agent_started_without_a_daemon_starts_one_and_uses_it() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command as Std, Stdio};
    let t = tmp();
    let db = t.path().join("memory.db");
    let state = t.path().join("state");
    fs::create_dir(&state).unwrap();
    // Models are only read at the first recall; the daemon starts without them.
    fs::write(
        state.join("memory.json"),
        serde_json::json!({"models": [t.path().join("m").to_string_lossy()], "idle_seconds": 2})
            .to_string(),
    )
    .unwrap();
    let footnote = || {
        let mut c = common::std_cmd(&state);
        c.arg("--db").arg(&db);
        c
    };
    let _daemon_guard = common::KillDaemonOnDrop::new(&state);
    bin(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(r#"[{"text": "Started on demand.", "kind": "fact", "scope": "global", "observed_at": "2026-12-01"}]"#)
        .assert()
        .success();
    let mut mcp = common::KillOnDrop::new(
        footnote()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = mcp.stdin.take().unwrap();
    let mut output = BufReader::new(mcp.stdout.take().unwrap());
    let req = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    writeln!(input, "{req}").unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let v: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("reply: {line:?}"));
    assert!(v["result"]["tools"].is_array(), "{v}");
    // Capture the PID while the open session keeps the daemon alive.
    let pid =
        fs::read_to_string(state.join("daemon.pid")).expect("no daemon started for this corpus");
    drop(input);
    let done = mcp.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    assert!(
        !String::from_utf8_lossy(&done.stderr).contains("serving in-process"),
        "the session was not served by the daemon: {done:?}"
    );
    // The daemon leaves after its idle time: nothing stays behind.
    let alive = || {
        if cfg!(windows) {
            let o = Std::new("tasklist")
                .args(["/FI", &format!("PID eq {}", pid.trim()), "/NH"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).contains("footnote")
        } else {
            Std::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while alive() {
        if std::time::Instant::now() > deadline {
            let _ = if cfg!(windows) {
                Std::new("taskkill")
                    .args(["/F", "/PID", pid.trim()])
                    .status()
            } else {
                Std::new("kill").arg(pid.trim()).status()
            };
            panic!("the daemon did not leave after its idle time");
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(feature = "code")]
#[test]
fn daemon_code_graph_pool_and_internal_rpcs_enforce_known_project() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let t = tmp();
    let state = t.path().join("state");
    let db = state.join("memory.db");
    let repo = t.path().join("known-repo");
    let stranger = t.path().join("unregistered-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(stranger.join("src")).unwrap();

    fs::write(
        repo.join("src/util.py"),
        "def compute(x: int) -> int:\n    return x + 1\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/app.py"),
        "from src.util import compute\n\ndef entry() -> int:\n    return compute(1)\n",
    )
    .unwrap();
    fs::write(stranger.join("src/s.py"), "def s():\n    return 1\n").unwrap();

    bin(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(r#"[{"text":"Pool fixture.","kind":"fact","scope":"global","observed_at":"2026-12-07"}]"#)
        .assert()
        .success();

    bin(&state)
        .env("FOOTNOTE_CODE_PARSER", "1")
        .args(["code-index", repo.to_str().unwrap()])
        .assert()
        .success();

    let mut daemon_guard = common::KillOnDrop::new(
        common::std_cmd(&state)
            .arg("--db")
            .arg(&db)
            .args(["serve", "--mcp", "--daemon", "--no-audit"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    common::wait_for_daemon_endpoint(&mut daemon_guard, &state);

    let mut mcp = common::KillOnDrop::new(
        common::std_cmd(&state)
            .arg("--db")
            .arg(&db)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut mcp_stdin = mcp.stdin.take().unwrap();
    let mut mcp_stdout = BufReader::new(mcp.stdout.take().unwrap());
    let mut rpc = |requests: &[Value]| -> Vec<Value> {
        for req in requests {
            writeln!(mcp_stdin, "{req}").unwrap();
        }
        mcp_stdin.flush().unwrap();
        let mut out = Vec::with_capacity(requests.len());
        for _ in 0..requests.len() {
            let mut line = String::new();
            loop {
                line.clear();
                let n = mcp_stdout.read_line(&mut line).unwrap();
                assert!(n > 0, "footnote mcp exited prematurely");
                if !line.trim().is_empty() {
                    out.push(serde_json::from_str(&line).unwrap());
                    break;
                }
            }
        }
        out
    };

    // 1. Neither hidden RPC appears in tools/list, and unknown roots fail closed.
    let resps = rpc(&[
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        serde_json::json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"footnote_edit_impact","arguments":{
                "root": stranger.to_string_lossy(),
                "anchor": "src/s.py",
                "sites": [{"path":"src/s.py","ranges":[[1,1]]}]
            }}
        }),
        serde_json::json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"footnote_code_sync_queue","arguments":{
                "root": stranger.to_string_lossy()
            }}
        }),
        serde_json::json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"footnote_edit_impact","arguments":{
                "root": repo.to_string_lossy(),
                "anchor": "src/util.py",
                "sites": [{"path":"src/util.py","ranges":[[1,2]]}]
            }}
        }),
    ]);
    let tools = resps[0]["result"]["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|t| matches!(
        t["name"].as_str(),
        Some("footnote_edit_impact" | "footnote_code_sync_queue")
    )));
    assert!(
        resps[1].get("error").is_some() || resps[1]["result"]["isError"] == true,
        "unregistered root must be rejected: {:?}",
        resps[1]
    );
    assert!(
        resps[2].get("error").is_some() || resps[2]["result"]["isError"] == true,
        "unregistered root sync queue must be rejected: {:?}",
        resps[2]
    );

    let impact_txt = resps[3]["result"]["content"][0]["text"].as_str().unwrap();
    let impact_val: Value = serde_json::from_str(impact_txt).unwrap();
    assert_eq!(impact_val["mapped"], serde_json::json!(["src/util.py"]));
    assert!(
        !impact_val["impact_lines"].as_array().unwrap().is_empty(),
        "expected external caller impact line: {impact_val}"
    );

    // 2. External agent MCP sessions cannot invoke `footnote_code_sync_queue` even for a known root.
    let q_resp = rpc(&[serde_json::json!({
        "jsonrpc":"2.0","id":5,"method":"tools/call",
        "params":{"name":"footnote_code_sync_queue","arguments":{
            "root": repo.to_string_lossy()
        }}
    })]);
    assert!(
        q_resp[0]["result"]["isError"] == true,
        "internal RPC must be rejected for agent MCP sessions: {:?}",
        q_resp[0]
    );
    let q_txt = q_resp[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        q_txt.contains("internal RPC"),
        "unexpected error for internal RPC: {q_txt}"
    );

    // 3. Edit repo, queue a background sync via the CLI, and verify updated symbol serves via pooled daemon reader.
    fs::write(
        repo.join("src/util.py"),
        "def compute(x: int) -> int:\n    return x + 1\n\ndef refreshed_symbol() -> int:\n    return 42\n",
    )
    .unwrap();
    bin(&state)
        .env("FOOTNOTE_CODE_PARSER", "1")
        .args(["code-sync", "--queued", "--root", repo.to_str().unwrap()])
        .assert()
        .success();

    let sync_by = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut synced = false;
    while std::time::Instant::now() < sync_by {
        let lookup = rpc(&[serde_json::json!({
            "jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"footnote_code","arguments":{
                "op": "symbol",
                "target": "refreshed_symbol",
                "root": repo.to_string_lossy()
            }}
        })]);
        let payload: Value =
            serde_json::from_str(lookup[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        if payload["symbols"].as_array().is_some_and(|a| !a.is_empty()) {
            synced = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        synced,
        "in-daemon coalesced code-sync did not publish refreshed_symbol"
    );
    drop(mcp_stdin);
    let out = mcp.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn common_std_cmd_isolates_state_policy_and_git_env() {
    let t = tmp();
    let state = t.path().join("state");
    let cmd = common::std_cmd(&state);
    let envs: std::collections::HashMap<_, _> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|s| s.to_os_string()),
            )
        })
        .collect();
    assert_eq!(
        envs.get("FOOTNOTE_STATE_DIR").and_then(|v| v.as_deref()),
        Some(state.as_os_str())
    );
    assert_eq!(
        envs.get("FOOTNOTE_POLICY_FILE").and_then(|v| v.as_deref()),
        Some(state.join("no-policy.json").as_os_str())
    );
    for git_var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
    ] {
        assert_eq!(
            envs.get(git_var),
            Some(&None),
            "{git_var} must be explicitly scrubbed"
        );
    }
}

#[test]
fn common_kill_on_drop_terminates_spawned_child() {
    use std::process::Stdio;
    let t = tmp();
    let state = t.path().join("state");
    let db = t.path().join("k.db");
    fs::create_dir_all(&state).unwrap();
    let guard = common::KillOnDrop::new(
        common::std_cmd(&state)
            .arg("--db")
            .arg(&db)
            .args(["serve", "--mcp", "--no-audit"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = guard.id();
    drop(guard);
    let alive = || {
        if cfg!(windows) {
            let o = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).contains("footnote")
        } else {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
    };
    assert!(
        wait_until(std::time::Duration::from_secs(10), || !alive()),
        "KillOnDrop did not terminate child process {pid}"
    );
}
