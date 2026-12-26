//! #1066: the resident daemon's `footnote_memory_recall` under concurrent load with a model that cannot load, and the
//! category the audit log keeps for a call that does fail. Everything lives in a temp state folder.
#![cfg(feature = "memory")]

use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Output, Stdio},
};

mod common;

const CALLS: usize = 16;

/// A temp state with one memory, an installed model that cannot load, and a running daemon on it.
struct Daemon {
    // Field order is drop order: the daemon dies before its folder is removed.
    _child: common::KillOnDrop,
    state: PathBuf,
    db: PathBuf,
    _dir: tempfile::TempDir,
}

fn daemon() -> Daemon {
    let dir = common::tmp();
    let state = dir.path().join("state");
    let db = state.join("memory.db");
    fs::create_dir_all(state.join("models/broken")).unwrap();
    fs::write(state.join("models/broken/manifest.json"), "not a manifest").unwrap();
    common::cli_cmd(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(
            json!([{"text": "The parser retries a locked checkpoint.", "kind": "fact",
                    "scope": "global", "observed_at": "2026-11-14"}])
            .to_string(),
        )
        .assert()
        .success();
    let mut child = common::KillOnDrop::new(
        common::std_cmd(&state)
            .env_remove("FOOTNOTE_MODELS_DIR")
            .arg("--db")
            .arg(&db)
            .args(["serve", "--mcp", "--daemon", "--idle-seconds", "120"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    common::wait_for_daemon_endpoint(&mut child, &state);
    Daemon {
        _child: child,
        state,
        db,
        _dir: dir,
    }
}

fn recall(state: &Path, db: &Path, model: &Path) -> Output {
    common::cli_cmd(state)
        .env_remove("FOOTNOTE_MODELS_DIR")
        .arg("--db")
        .arg(db)
        .args([
            "memory-recall",
            "parser checkpoint",
            "--resident",
            "--model",
        ])
        .arg(model)
        .output()
        .unwrap()
}

/// The memory-recall lines of the daemon's audit log, after `audit verify` accepted the whole chain and every MAC.
fn verified_recalls(state: &Path) -> Vec<Value> {
    let log = state.join("audit.jsonl");
    let verified = common::cli_cmd(state)
        .args(["audit", "verify", "--file"])
        .arg(&log)
        .arg("--mac-key")
        .arg(state.join("audit.key"))
        .output()
        .unwrap();
    assert!(verified.status.success(), "{verified:?}");
    let report: Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(report["mac"], "verified", "{report}");
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["tool"] == "footnote_memory_recall")
        .collect()
}

#[test]
fn a_burst_of_recalls_is_answered_by_keyword_when_the_model_cannot_load() {
    let d = daemon();
    let outputs: Vec<Output> = std::thread::scope(|s| {
        let calls: Vec<_> = (0..CALLS)
            .map(|_| s.spawn(|| recall(&d.state, &d.db, Path::new("broken"))))
            .collect();
        calls.into_iter().map(|c| c.join().unwrap()).collect()
    });
    for out in outputs {
        assert!(out.status.success(), "{out:?}");
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reply["memories"].as_array().unwrap().len(), 1, "{reply}");
        assert_eq!(reply["lexical_fallback"], true, "{reply}");
    }
    let entries = verified_recalls(&d.state);
    assert_eq!(entries.len(), CALLS);
    assert!(entries.iter().all(|e| e["ok"] == true), "{entries:?}");
}

#[test]
fn a_refused_recall_is_audited_with_a_category_and_no_text() {
    let d = daemon();
    // A folder outside the models folder that holds no vectors of this database: refused, never downgraded.
    let outside = d.state.parent().unwrap().join("elsewhere");
    fs::create_dir_all(&outside).unwrap();
    let out = recall(&d.state, &d.db, &outside);
    assert!(!out.status.success(), "{out:?}");
    let entries = verified_recalls(&d.state);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["ok"], false);
    assert_eq!(entries[0]["error_category"], "validation");
    let line = entries[0].to_string();
    assert!(
        !line.contains("elsewhere") && !line.contains("checkpoint"),
        "{line}"
    );
}
