//! The desktop window's reads over the resident daemon (#258): the same bytes as a spawned `footnote <args>`, only for
//! the allowlisted reads, and only on a connection that asked for the window role in its handshake.
//!
//! The daemon runs as a child with null stdio so it cannot hold the harness's pipes open (see `tests/daemon.rs`).
use crate::common;
use interprocess::local_socket::{GenericFilePath, GenericNamespaced, Stream, prelude::*};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::Stdio,
};

fn proof(token: &str, side: &str, server_nonce: &str, client_nonce: &str) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, token.as_bytes());
    let tag = ring::hmac::sign(
        &key,
        format!("{side}|{server_nonce}|{client_nonce}").as_bytes(),
    );
    tag.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// One authenticated connection; `window` asks for the window role.
struct Client {
    reader: BufReader<Stream>,
    next: u64,
}

impl Client {
    fn connect(state: &std::path::Path, window: bool) -> Self {
        let endpoint = std::fs::read_to_string(state.join("daemon.endpoint")).unwrap();
        let token = std::fs::read_to_string(state.join("daemon.token")).unwrap();
        let (endpoint, token) = (endpoint.trim(), token.trim());
        let name = if cfg!(windows) {
            endpoint.to_ns_name::<GenericNamespaced>().unwrap()
        } else {
            state
                .join(format!("{endpoint}.sock"))
                .to_fs_name::<GenericFilePath>()
                .unwrap()
        };
        let mut reader = BufReader::new(Stream::connect(name).unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(&line).unwrap();
        let server_nonce = hello["footnote"]["hello"]["nonce"].as_str().unwrap();
        let client_nonce = "ab".repeat(32);
        let mut auth =
            json!({"nonce": client_nonce, "proof": proof(token, "c", server_nonce, &client_nonce)});
        if window {
            auth["role"] = json!("window");
        }
        writeln!(reader.get_mut(), "{}", json!({"footnote": {"auth": auth}})).unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let ready: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            ready["footnote"]["ready"]["proof"],
            proof(token, "s", server_nonce, &client_nonce),
            "the daemon did not prove it holds the token"
        );
        Self { reader, next: 1 }
    }

    fn read(&mut self, args: &[&str]) -> Value {
        let id = self.next;
        self.next += 1;
        let request =
            json!({"jsonrpc":"2.0","id":id,"method":"footnote/read","params":{"args":args}});
        writeln!(self.reader.get_mut(), "{request}").unwrap();
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

#[test]
fn the_window_reads_the_same_bytes_over_the_daemon_as_from_a_spawned_command() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let db = t.path().join("memory.db");
    std::fs::create_dir_all(&state).unwrap();
    common::cli_cmd(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(json!([{"text": "Parity fixture.", "kind": "fact", "scope": "global", "observed_at": "2026-11-15"}]).to_string())
        .assert()
        .success();
    let cli = |args: &[&str]| {
        let out = common::cli_cmd(&state)
            .env("FOOTNOTE_NO_LIVE_FETCH", "1")
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let mut daemon = common::KillOnDrop::new(
        common::std_cmd(&state)
            .env("FOOTNOTE_NO_LIVE_FETCH", "1")
            .arg("--db")
            .arg(&db)
            .args([
                "serve",
                "--mcp",
                "--daemon",
                "--no-audit",
                "--idle-seconds",
                "60",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    common::wait_for_daemon_endpoint(&mut daemon, &state);

    let reads: &[&[&str]] = &[
        &["jobs"],
        &["projects"],
        &["projects", "--quick"],
        &["activity"],
        &["corpora"],
        &["docs", "list"],
        &["docs", "auto"],
        &["options"],
        &["memory-review"],
        &["config", "get", "launcher.update_check"],
    ];
    let mut window = Client::connect(&state, true);
    let mut outcome = Ok(());
    for args in reads {
        let reply = window.read(args);
        let over_pipe = reply["result"]["output"].as_str().map(str::to_string);
        let spawned = cli(args);
        if over_pipe.as_deref() != Some(spawned.trim_end_matches('\n')) {
            outcome = Err(format!("{args:?}: pipe {reply} != spawned {spawned}"));
            break;
        }
    }
    // Everything else is refused, including what is safe to run: the list is exact, not a pattern.
    let refused = window.read(&["status"]);
    let widened = window.read(&["projects", "--quick", "--extra"]);
    let mut agent = Client::connect(&state, false);
    let hidden = agent.read(&["jobs"]);
    let _ = daemon.kill();
    let _ = daemon.wait();
    outcome.unwrap();
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not a read"),
        "{refused}"
    );
    assert!(
        widened["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not a read"),
        "{widened}"
    );
    assert_eq!(
        hidden["error"]["code"], -32601,
        "an agent session reached the window reads: {hidden}"
    );
}

/// `docs list` and `docs auto` share the `cli.docs` span, so each window read also records which one it was (#1079).
#[test]
fn a_window_read_records_which_read_it_was() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let mut daemon = common::KillOnDrop::new(
        common::std_cmd(&state)
            .env("FOOTNOTE_METRICS", "1")
            .arg("--db")
            .arg(t.path().join("memory.db"))
            .args([
                "serve",
                "--mcp",
                "--daemon",
                "--no-audit",
                "--idle-seconds",
                "60",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    common::wait_for_daemon_endpoint(&mut daemon, &state);
    let mut window = Client::connect(&state, true);
    for args in [["docs", "list"], ["docs", "auto"]] {
        let reply = window.read(&args);
        assert!(reply["result"]["output"].is_string(), "{reply}");
    }
    let refused = window.read(&["status", "--secret-looking-argument"]);
    assert!(refused["error"].is_object(), "{refused}");
    let _ = daemon.kill();
    let _ = daemon.wait();
    let metrics = std::fs::read_to_string(state.join("metrics.jsonl")).unwrap();
    let reads: Vec<String> = metrics
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|line| line["span"].as_str().map(str::to_string))
        .filter(|span| span.starts_with("read."))
        .collect();
    assert_eq!(reads, ["read.docs list", "read.docs auto"], "{metrics}");
    assert!(!metrics.contains("secret-looking"), "{metrics}");
}
