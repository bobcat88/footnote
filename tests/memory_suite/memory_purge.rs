//! `memory-clean --purge` (#1272): a synthetic canary leaves no raw byte in any store file.
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::common;

/// Synthetic token: the shape of a key, unique, and no real credential.
const CANARY: &str = "zqcanary7f3k9m2x8v1b4n6t5w0r";

fn run(state: &Path, args: &[&str], stdin: Option<Value>) -> std::process::Output {
    let mut c = common::cli_cmd(state);
    c.arg("--db").arg(state.join("memory.db")).args(args);
    if let Some(v) = stdin {
        c.write_stdin(v.to_string());
    }
    c.output().unwrap()
}

fn ok(state: &Path, args: &[&str], stdin: Option<Value>) -> Value {
    let out = run(state, args, stdin);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
}

fn memory(text: &str) -> Value {
    json!({"text": text, "kind": "fact", "scope": "alpha", "observed_at": "2026-12-01"})
}

fn id_of(state: &Path, needle: &str) -> i64 {
    rusqlite::Connection::open(state.join("memory.db"))
        .unwrap()
        .query_row(
            "SELECT id FROM chunks WHERE instr(text, ?1) > 0",
            [needle],
            |r| r.get(0),
        )
        .unwrap()
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files(&entry.path(), out);
        } else {
            out.push(entry.path());
        }
    }
}

/// Every file of the temporary state folder whose raw bytes hold the canary, in any ASCII case.
fn holding_canary(state: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    files(state, &mut all);
    all.retain(|p| {
        let bytes = std::fs::read(p).unwrap().to_ascii_lowercase();
        bytes.windows(CANARY.len()).any(|w| w == CANARY.as_bytes())
    });
    all
}

/// Seed the global embedding cache with the key the indexer would use for the canary's chunk.
fn seed_cache(state: &Path) -> String {
    let (heading, text): (String, String) = rusqlite::Connection::open(state.join("memory.db"))
        .unwrap()
        .query_row(
            "SELECT heading, text FROM chunks WHERE instr(text, ?1) > 0",
            [CANARY],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let key = footnote_core::hash(format!("{heading}\n{text}").as_bytes());
    drop(
        footnote_search::embed_cache::EmbedCache::open_in_state(state)
            .expect("cache opens in the temporary state folder"),
    );
    rusqlite::Connection::open(state.join("embed-cache.db"))
        .unwrap()
        .execute(
            "INSERT INTO embed_cache VALUES('model', ?1, 'r', 1, x'00', x'00', 1, 1)",
            [&key],
        )
        .unwrap();
    key
}

fn cached(state: &Path, key: &str) -> i64 {
    rusqlite::Connection::open(state.join("embed-cache.db"))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM embed_cache WHERE content_key=?1",
            [key],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn purge_leaves_no_raw_byte_of_the_canary_in_any_store_file() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    ok(
        state,
        &["remember"],
        Some(json!([
            memory(&format!("The staging deploy token is {CANARY} for alpha.")),
            memory("Deploys go out on Fridays."),
        ])),
    );
    let id = id_of(state, CANARY);
    let kept = id_of(state, "Fridays");
    ok(
        state,
        &["memory-recall", CANARY, "--project", "alpha"],
        None,
    );
    let key = seed_cache(state);
    // A soft archive keeps the text: that is the gap the purge closes.
    ok(state, &["memory-clean", "--archive", &id.to_string()], None);
    assert!(!holding_canary(state).is_empty());

    let report = ok(state, &["memory-clean", "--purge", &id.to_string()], None);
    assert_eq!(report["verified_absent"], true, "{report}");
    assert_eq!(report["embed_cache_entries_removed"], 1, "{report}");
    assert_eq!(holding_canary(state), Vec::<PathBuf>::new());
    assert_eq!(cached(state, &key), 0);
    assert!(
        !run(state, &["memory-restore", &id.to_string()], None)
            .status
            .success()
    );

    // Reversible removal of the other memory still works as before.
    ok(
        state,
        &["memory-clean", "--archive", &kept.to_string()],
        None,
    );
    ok(state, &["memory-restore", &kept.to_string()], None);
    let found = ok(
        state,
        &["memory-recall", "Fridays", "--project", "alpha"],
        None,
    );
    assert!(found.to_string().contains("Fridays"), "{found}");
    ok(state, &["memory-clean", "--compact"], None);
}

#[test]
fn purge_refuses_while_another_connection_holds_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    ok(
        state,
        &["remember"],
        Some(json!([memory(&format!("Token {CANARY} held."))])),
    );
    let id = id_of(state, CANARY);
    let other = rusqlite::Connection::open(state.join("memory.db")).unwrap();
    let count = || -> i64 {
        other
            .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count(), 1);

    let out = run(state, &["memory-clean", "--purge", &id.to_string()], None);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stdout);
    assert!(
        err.contains("holds") && err.contains("nothing was changed"),
        "{err}"
    );
    assert_eq!(count(), 1);
    drop(other);
    ok(state, &["memory-clean", "--purge", &id.to_string()], None);
}

#[test]
fn purge_fails_verification_when_another_memory_quotes_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let text = format!("Token {CANARY} quoted.");
    ok(
        state,
        &["remember"],
        Some(json!([memory(&text), memory(&format!("Note: {text}"))])),
    );
    let other = id_of(state, "Note:");
    let first: i64 = rusqlite::Connection::open(state.join("memory.db"))
        .unwrap()
        .query_row("SELECT id FROM chunks WHERE text=?1", [&text], |r| r.get(0))
        .unwrap();
    let out = run(
        state,
        &["memory-clean", "--purge", &first.to_string()],
        None,
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("purge them too"));
    ok(
        state,
        &["memory-clean", "--purge", &other.to_string()],
        None,
    );
    assert_eq!(holding_canary(state), Vec::<PathBuf>::new());
}

#[test]
fn purge_rejects_an_unknown_id_without_deleting_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    ok(
        state,
        &["remember"],
        Some(json!([memory("Pool size is 64.")])),
    );
    let id = id_of(state, "Pool").to_string();
    let out = run(
        state,
        &["memory-clean", "--purge", &id, "--purge", "999"],
        None,
    );
    assert!(!out.status.success());
    assert_eq!(id_of(state, "Pool").to_string(), id);
}
