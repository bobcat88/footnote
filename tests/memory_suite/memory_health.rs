//! `footnote memory health` (#312): retire handoffs past `memory.handoff_ttl_hours`, record the run, honour the settings.
use assert_cmd::Command;
use serde_json::{Value, json};
use std::time::Duration;

fn run(state: &std::path::Path, args: &[&str], stdin: Option<Value>) -> (bool, Value) {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    c.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .args(args)
        .timeout(Duration::from_secs(30));
    if let Some(v) = stdin {
        c.write_stdin(v.to_string());
    }
    let out = c.output().unwrap();
    let v = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.success(), v)
}

/// A state folder whose memory database holds a handoff saved long ago, one saved just now, and a global one.
fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let day =
        |ago: i64| (time::OffsetDateTime::now_utc().date() - time::Duration::days(ago)).to_string();
    let h = |text: &str, scope: &str, ago: i64| json!({"text": text, "kind": "session", "scope": scope, "observed_at": day(ago), "tags": ["handoff"]});
    // Same-scope handoffs supersede each other on save, so the scopes differ.
    let (ok, _) = run(
        dir.path(),
        &["--db", db.to_str().unwrap(), "remember"],
        Some(json!([
            h("Handoff: old work on alpha.", "alpha", 2),
            h("Handoff: fresh work on beta.", "beta", 0),
            h("Handoff: global and old.", "legacy", 9)
        ])),
    );
    assert!(ok);
    // Simulate a global handoff saved before session routing.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE memories SET scope='global' WHERE scope='legacy'",
            [],
        )
        .unwrap();
    // Age the alpha handoff to 100 hours, as if it had been saved then.
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute(
        "UPDATE memory_saved_at SET saved_at=saved_at-100*3600 WHERE source_id=(SELECT source_id FROM memories WHERE scope='alpha')",
        [],
    )
    .unwrap();
    (dir, db)
}

fn live(db: &std::path::Path) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sources WHERE status='indexed'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn memory_health_dry_run_config_override_retire_and_last_run() {
    let (dir, db) = fixture();
    let before = live(&db);

    // 1. Before any run, `--last` is null and reports default session TTL.
    let (ok, last_before) = run(dir.path(), &["memory", "health", "--last"], None);
    assert!(ok, "{last_before}");
    assert_eq!(last_before["last"], Value::Null);
    assert_eq!(last_before["session_ttl_days"], 14);

    // 2. Dry-run lists candidates, changes nothing, and records nothing.
    let (ok, r) = run(dir.path(), &["memory", "health", "--dry-run"], None);
    assert!(ok, "{r}");
    assert_eq!(r["dry_run"], true);
    assert_eq!(r["would_retire"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["handoff_ttl_hours"], 48);
    assert_eq!(live(&db), before);
    assert!(!dir.path().join("memory-health.json").exists());

    // 3. Config lifetime (`200h`) keeps the 100h handoff; `--handoff-ttl 24` overrides it; `0` is refused.
    let (ok, _) = run(
        dir.path(),
        &["config", "set", "memory.handoff_ttl_hours", "200"],
        None,
    );
    assert!(ok);
    let (_, r) = run(dir.path(), &["memory", "health", "--dry-run"], None);
    assert_eq!(r["handoff_ttl_hours"], 200);
    assert_eq!(r["would_retire"].as_array().unwrap().len(), 0, "{r}");
    let (_, r) = run(
        dir.path(),
        &["memory", "health", "--dry-run", "--handoff-ttl", "24"],
        None,
    );
    assert_eq!(r["would_retire"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(live(&db), before);
    let (ok, _) = run(
        dir.path(),
        &["config", "set", "memory.handoff_ttl_hours", "0"],
        None,
    );
    assert!(!ok);

    // 4. Reset config to 48h and run live: retires only the expired handoff and records counts.
    let (ok, _) = run(
        dir.path(),
        &["config", "set", "memory.handoff_ttl_hours", "48"],
        None,
    );
    assert!(ok);
    let (ok, r) = run(dir.path(), &["memory", "health"], None);
    assert!(ok, "{r}");
    assert_eq!(
        (r["handoffs"].as_i64(), r["sessions"].as_i64()),
        (Some(1), Some(0))
    );
    assert_eq!(
        live(&db),
        before - 1,
        "the fresh and the global handoff stay"
    );
    let (_, last) = run(dir.path(), &["memory", "health", "--last"], None);
    assert_eq!(last["last"]["handoffs"], 1);
    assert!(last["last"]["ran_at"].as_i64().unwrap() > 0);
    assert_eq!(last["last"]["error"], Value::Null);
}

#[test]
fn recurrences_defaults_to_state_memory_db_without_db_flag() {
    let dir = tempfile::tempdir().unwrap();
    let (ok, r) = run(dir.path(), &["memory", "recurrences"], None);
    assert!(ok, "{r}");
    assert_eq!(r, json!({"recurrences": [], "total": 0}));

    let db = dir.path().join("memory.db");
    let (ok, r) = run(
        dir.path(),
        &["--db", db.to_str().unwrap(), "remember"],
        Some(
            json!([{"text": "init", "kind": "fact", "scope": "alpha", "observed_at": "2026-12-02"}]),
        ),
    );
    assert!(ok, "{r}");

    let (ok, r) = run(dir.path(), &["memory", "recurrences"], None);
    assert!(ok, "{r}");
    assert_eq!(r["total"], 0, "{r}");
    assert_eq!(r["recurrences"], json!([]));
}
