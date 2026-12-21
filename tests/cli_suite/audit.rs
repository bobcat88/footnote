//! Audit-log integration tests: chain integrity, MAC binding, tamper detection
//! and fail-closed behaviour. These drive the real binary.
use crate::common;
use assert_cmd::Command;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

const KEY_HEX: &str = "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4";
const WRONG_KEY_HEX: &str = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";

fn bin(state: &Path) -> Command {
    // An isolated per-test state folder: without it, `audit verify` with no --mac-key picks up this machine's managed key
    // (once any daemon or MCP session has created one) and an unkeyed test log fails with "MAC mismatch".
    common::cli_cmd(state)
}

fn state_dir_for(path: &Path) -> PathBuf {
    path.parent()
        .expect("test path has a parent TempDir")
        .join("state")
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
    bin(&t.path().join("state"))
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

fn key_file(t: &tempfile::TempDir, name: &str, hex: &str) -> PathBuf {
    let path = t.path().join(name);
    fs::write(&path, hex).unwrap();
    path
}

/// Run one MCP session with auditing enabled and return raw stdout.
fn serve_audited(db: &Path, audit: &Path, key: Option<&Path>, lines: &[Value]) -> (Output, String) {
    let input: String = lines
        .iter()
        .map(|v| format!("{v}\n"))
        .collect::<Vec<_>>()
        .concat();
    let mut cmd = bin(&state_dir_for(audit));
    cmd.arg("--db")
        .arg(db)
        .args(["serve", "--mcp", "--audit"])
        .arg(audit);
    if let Some(k) = key {
        cmd.arg("--mac-key").arg(k);
    }
    let out = cmd.write_stdin(input).output().unwrap();
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    (out, stdout)
}

fn two_calls() -> Vec<Value> {
    vec![
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"footnote_stats","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_recall","arguments":{"query":"checkpoint","limit":1}}}),
    ]
}

fn verify(audit: &Path, key: Option<&Path>, expect_last: Option<&str>) -> Output {
    let mut cmd = bin(&state_dir_for(audit));
    cmd.args(["audit", "verify", "--file"]).arg(audit);
    if let Some(k) = key {
        cmd.arg("--mac-key").arg(k);
    }
    if let Some(head) = expect_last {
        cmd.arg("--expect-last").arg(head);
    }
    cmd.output().unwrap()
}

fn verify_ok(audit: &Path, key: Option<&Path>) -> Value {
    let out = verify(audit, key, None);
    assert!(out.status.success(), "verify failed: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn audit_lines(audit: &Path) -> Vec<Value> {
    fs::read_to_string(audit)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn every_tool_call_is_logged_chained_and_bound_to_its_response() {
    let t = tmp();
    let pid_dir = std::env::temp_dir().join(format!("footnote-audit-test-{}", std::process::id()));
    let pid_dir_existed_before = pid_dir.exists();
    let db = fixture(&t);
    let audit = t.path().join("audit.jsonl");
    let key = key_file(&t, "key.txt", KEY_HEX);

    let (out, stdout) = serve_audited(&db, &audit, Some(&key), &two_calls());
    assert!(out.status.success(), "serve failed: {out:?}");

    // Responses carry a _meta.footnote binding to the audit line.
    let mut seqs = Vec::new();
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let response: Value = serde_json::from_str(line).unwrap();
        let meta = &response["result"]["_meta"]["footnote"];
        assert_eq!(meta["mac"].as_str().map(|m| m.len()), Some(64));
        seqs.push(meta["seq"].as_u64().unwrap());
    }
    assert_eq!(seqs, vec![1, 2]);

    let entries = audit_lines(&audit);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["tool"], "footnote_stats");
    assert_eq!(entries[1]["tool"], "footnote_recall");
    // Queries are hashed, never stored verbatim.
    assert!(entries[1]["args_sha256"].as_str().unwrap().len() == 64);
    assert!(!fs::read_to_string(&audit).unwrap().contains("checkpoint"));

    let report = verify_ok(&audit, Some(&key));
    assert_eq!(report["entries"], 2);
    assert_eq!(report["mac"], "verified");
    assert_eq!(report["legacy_partial"], 0);
    assert_eq!(report["head"], "not_checked");
    assert_eq!(state_dir_for(&audit), t.path().join("state"));
    if !pid_dir_existed_before {
        assert!(
            !pid_dir.exists(),
            "audit tests must use per-test TempDir state, never a PID-keyed temp folder"
        );
    }
}

fn sha256_hex(data: &[u8]) -> String {
    footnote_core::hex_lower(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

/// A pre-v2 entry: its MAC covers only `seq|result_sha256|prev`, and `hash` chains the rest without a key.
fn legacy_line(key: &[u8], seq: u64, prev: &str, tool: &str) -> (String, String) {
    let result_sha = sha256_hex(b"legacy result");
    let mut entry = json!({
        "seq": seq, "prev": prev, "ts_ms": 100, "session": "legacy session",
        "tool": tool, "args_sha256": sha256_hex(b"legacy args"), "ok": true,
        "result_sha256": result_sha, "elapsed_ms": 7,
        "mac": footnote_core::audit::hmac_sha256(key, format!("{seq}|{result_sha}|{prev}").as_bytes()),
    });
    let hash = sha256_hex(format!("{prev}|{entry}").as_bytes());
    entry["hash"] = json!(hash);
    (format!("{entry}\n"), hash)
}

/// #466: an attacker without the key can rewrite `tool` on a legacy entry and re-chain the hashes. A keyed verify must not
/// call that "verified": it fails unless --allow-legacy is passed, and then reports the weaker guarantee.
#[test]
fn legacy_macs_need_allow_legacy_and_are_reported_as_partial() {
    let t = tmp();
    let audit = t.path().join("audit.jsonl");
    let key = key_file(&t, "key.txt", KEY_HEX);
    let raw = footnote_core::audit::load_key(&key).unwrap();
    let (first, head) = legacy_line(&raw, 1, footnote_core::audit::GENESIS, "footnote_stats");
    let (second, _) = legacy_line(&raw, 2, &head, "forged_tool");
    fs::write(&audit, format!("{first}{second}")).unwrap();

    let out = verify(&audit, Some(&key), None);
    assert!(!out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("2 legacy_partial") && stdout.contains("--allow-legacy"),
        "{stdout}"
    );

    let mut cmd = bin(&t.path().join("state"));
    cmd.args(["audit", "verify", "--allow-legacy", "--file"])
        .arg(&audit)
        .arg("--mac-key")
        .arg(&key);
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "verify failed: {out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["entries"], 2);
    assert_eq!(report["mac"], "partial_legacy");
    assert_eq!(report["legacy_partial"], 2);

    // Without a key nothing is authenticated, and the report says so as before.
    let report = verify_ok(&audit, None);
    assert_eq!(report["mac"], "not_checked");
    assert_eq!(report["legacy_partial"], 0);
}

/// Tamper detection, wrong MAC key, sequence gaps, tail truncation vs pinned head, corrupt log refusal,
/// and `--mac-key` without `--audit` rejection — all verified on one shared fixture DB.
#[test]
fn audit_tamper_wrong_key_gap_truncation_and_fail_closed_checks() {
    let t = tmp();
    let db = fixture(&t);
    let key = key_file(&t, "key.txt", KEY_HEX);
    let wrong = key_file(&t, "wrong.txt", WRONG_KEY_HEX);

    // 1. --mac-key without --audit is rejected.
    let no_audit = bin(&t.path().join("state"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--mcp", "--mac-key"])
        .arg(&key)
        .write_stdin("")
        .output()
        .unwrap();
    assert!(!no_audit.status.success());
    let stderr = String::from_utf8_lossy(&no_audit.stderr);
    assert!(stderr.contains("--mac-key requires --audit"), "{stderr}");

    // 2. Unkeyed audited log: verify baseline head, then test tamper, corrupt serve, gap, and tail truncation.
    let audit = t.path().join("audit.jsonl");
    serve_audited(&db, &audit, None, &two_calls());
    let original = fs::read_to_string(&audit).unwrap();
    let pinned = verify_ok(&audit, None)["last_hash"]
        .as_str()
        .unwrap()
        .to_string();

    // Modified entry breaks the hash chain AND causes serve to refuse starting.
    let tampered = t.path().join("tampered.jsonl");
    fs::write(&tampered, original.replace("\"ok\":true", "\"ok\":false")).unwrap();
    let out = verify(&tampered, None, None);
    assert!(!out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("hash mismatch"), "{stdout}");

    let refuse = bin(&t.path().join("state"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--mcp", "--audit"])
        .arg(&tampered)
        .write_stdin("")
        .output()
        .unwrap();
    assert!(!refuse.status.success());
    let stderr = String::from_utf8_lossy(&refuse.stderr);
    assert!(stderr.contains("refusing to serve"), "{stderr}");

    // Dropping the first entry is detected as a sequence gap.
    let gapped = t.path().join("gap.jsonl");
    let second = original.lines().nth(1).unwrap();
    fs::write(&gapped, format!("{second}\n")).unwrap();
    let gap_out = verify(&gapped, None, None);
    assert!(!gap_out.status.success());
    let stdout = String::from_utf8(gap_out.stdout).unwrap();
    assert!(stdout.contains("sequence gap"), "{stdout}");

    // Tail truncation looks valid unpinned, fails closed against a pinned head.
    let truncated = t.path().join("trunc.jsonl");
    let first = original.lines().next().unwrap();
    fs::write(&truncated, format!("{first}\n")).unwrap();
    let unpinned = verify(&truncated, None, None);
    assert!(unpinned.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&unpinned.stdout).unwrap()["entries"],
        1
    );
    let pinned_out = verify(&truncated, None, Some(&pinned));
    assert!(!pinned_out.status.success());
    let stdout = String::from_utf8(pinned_out.stdout).unwrap();
    assert!(stdout.contains("audit head mismatch"), "{stdout}");

    // 3. Keyed audited log: wrong MAC key is rejected.
    let keyed = t.path().join("keyed.jsonl");
    serve_audited(&db, &keyed, Some(&key), &two_calls());
    let wrong_out = verify(&keyed, Some(&wrong), None);
    assert!(!wrong_out.status.success());
    let stdout = String::from_utf8(wrong_out.stdout).unwrap();
    assert!(stdout.contains("MAC mismatch"), "{stdout}");
}

#[test]
fn two_sessions_open_at_once_keep_one_chain() {
    // Found 2026-11-15: each server kept the head it read at start, so the second session to write forked the chain (two lines with
    // the same seq) and every later start refused to serve.
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let t = tmp();
    let db = fixture(&t);
    let audit = t.path().join("audit.jsonl");
    let state = t.path().join("state");
    let start = || {
        let mut c = common::std_cmd(&state);
        c.arg("--db")
            .arg(&db)
            .args(["serve", "--mcp", "--audit"])
            .arg(&audit)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = common::KillOnDrop::new(c.spawn().unwrap());
        let out = BufReader::new(child.stdout.take().unwrap());
        (child, out)
    };
    let (mut a, mut a_out) = start();
    let (mut b, mut b_out) = start();
    let call = |child: &mut std::process::Child,
                out: &mut BufReader<std::process::ChildStdout>,
                id: u64| {
        let msg = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"footnote_stats","arguments":{}}});
        writeln!(child.stdin.as_mut().unwrap(), "{msg}").unwrap();
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        assert!(line.contains("\"result\""), "call failed: {line}");
    };
    call(&mut a, &mut a_out, 1);
    call(&mut b, &mut b_out, 1);
    call(&mut a, &mut a_out, 2);
    call(&mut b, &mut b_out, 2);
    drop(a.stdin.take());
    drop(b.stdin.take());
    a.wait().unwrap();
    b.wait().unwrap();
    let report = verify_ok(&audit, None);
    let seqs: Vec<u64> = audit_lines(&audit)
        .iter()
        .map(|l| l["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, vec![1, 2, 3, 4], "{report}");
}

/// #167: a server that starts while another session holds the audit log's lock (appending) waits for it, instead of reading a
/// locked file, failing verification and refusing to serve.
#[test]
fn a_server_starting_during_an_append_waits_instead_of_refusing() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;
    let t = tmp();
    let db = fixture(&t);
    let audit = t.path().join("audit.jsonl");
    let state = t.path().join("state");
    let serve = || {
        let mut c = common::std_cmd(&state);
        c.arg("--db")
            .arg(&db)
            .args(["serve", "--mcp", "--audit"])
            .arg(&audit);
        c
    };
    // One call first, so the log exists and has a chain to verify.
    let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"footnote_stats","arguments":{}}});
    let first = common::KillOnDrop::new(
        serve()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let out = first.wait_with_output_after(&format!("{msg}\n"));
    assert!(out.contains("\"result\""), "{out}");

    // Hold the append lock, start a second server, and send a request while the lock is held.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(&audit)
        .unwrap();
    held.lock().unwrap();
    let mut child = common::KillOnDrop::new(
        serve()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    writeln!(child.stdin.as_mut().unwrap(), "{msg}").unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();

    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        let res = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = tx.send(res);
    });

    // Observe that the second server has attempted startup and does NOT respond before unlock.
    match rx.recv_timeout(Duration::from_millis(300)) {
        Ok(Ok(line)) => {
            held.unlock().unwrap();
            drop(child.stdin.take());
            let _ = reader.join();
            let status = child.wait_with_output().unwrap();
            panic!(
                "server responded before append lock was released: {line} stderr={}",
                String::from_utf8_lossy(&status.stderr)
            );
        }
        Ok(Err(e)) => {
            held.unlock().unwrap();
            drop(child.stdin.take());
            let _ = reader.join();
            let status = child.wait_with_output().unwrap();
            panic!(
                "failed reading stdout while append lock was held: {e} stderr={}",
                String::from_utf8_lossy(&status.stderr)
            );
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            held.unlock().unwrap();
            drop(child.stdin.take());
            let _ = reader.join();
            let status = child.wait_with_output().unwrap();
            panic!(
                "server closed stdout before append lock was released; status={} stderr={}",
                status.status,
                String::from_utf8_lossy(&status.stderr)
            );
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            assert!(
                child.try_wait().unwrap().is_none(),
                "server exited prematurely while append lock was held"
            );
        }
    }

    held.unlock().unwrap();

    // After unlock, require a successful response within a bounded deadline.
    let line = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(line)) => line,
        Ok(Err(e)) => {
            drop(child.stdin.take());
            let _ = reader.join();
            let status = child.wait_with_output().unwrap();
            panic!(
                "failed reading server response after unlock: {e} status={} stderr={}",
                status.status,
                String::from_utf8_lossy(&status.stderr)
            );
        }
        Err(err) => {
            let _ = child.kill();
            drop(child.stdin.take());
            let _ = reader.join();
            let status = child.wait_with_output().unwrap();
            panic!(
                "timed out or disconnected waiting for server response after unlock ({err}); status={} stderr={}",
                status.status,
                String::from_utf8_lossy(&status.stderr)
            );
        }
    };
    drop(child.stdin.take());
    let _ = reader.join();
    let status = child.wait_with_output().unwrap();
    assert!(
        line.contains("\"result\""),
        "server refused: {line} status={} stderr={}",
        status.status,
        String::from_utf8_lossy(&status.stderr)
    );
}

trait WaitAfter {
    fn wait_with_output_after(self, input: &str) -> String;
}
impl WaitAfter for common::KillOnDrop {
    fn wait_with_output_after(mut self, input: &str) -> String {
        use std::io::Write;
        self.stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        String::from_utf8_lossy(&self.wait_with_output().unwrap().stdout).to_string()
    }
}
