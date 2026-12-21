use assert_cmd::Command;
use serde_json::{Value, json};
use std::time::Duration;

#[cfg(feature = "code")]
use crate::common;

#[test]
fn isolation_rescope_default_db() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    cmd.env("FOOTNOTE_STATE_DIR", dir.path())
        .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
        .args(["memory-rescope", "--from", "alpha", "--to", "beta"])
        .assert()
        .success();
}

/// A scheduled cleaning whose agent cannot start retires nothing, records the failure and retries tomorrow (#437).
#[test]
fn a_failed_scheduled_cleaning_changes_nothing_and_retries_tomorrow() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let run = |args: &[&str], stdin: Option<Value>| {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .env("PATH", state.join("no-agents")) // no `claude` to run
            .args(args)
            .timeout(Duration::from_secs(30));
        if let Some(v) = stdin {
            c.write_stdin(v.to_string());
        }
        c.output().unwrap()
    };
    let db = state.join("memory.db");
    let today = time::OffsetDateTime::now_utc().date();
    let m = |text: &str| json!({"text": text, "kind": "fact", "scope": "alpha", "observed_at": today.to_string()});
    let saved = run(
        &["--db", db.to_str().unwrap(), "remember"],
        Some(json!([
            m("Pool size is 64."),
            m("Deploys go out on Fridays.")
        ])),
    );
    assert!(saved.status.success());
    let live = || -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM sources WHERE status='indexed'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let before = live();
    assert!(before > 0);

    let cleaned = run(&["memory-clean", "--scheduled", "--agent", "claude"], None);
    assert!(!cleaned.status.success());
    let st: Value =
        serde_json::from_slice(&std::fs::read(state.join("memory-clean.json")).unwrap()).unwrap();
    assert_eq!(st["failures"], 1);
    assert_eq!(
        st["next_due"],
        (today + time::Duration::days(1)).to_string()
    );
    assert_eq!(live(), before, "a failed run retires nothing");
}

#[test]
fn codex_selection_uses_local_rules_without_starting_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let mut save = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    save.env("FOOTNOTE_STATE_DIR", dir.path()).arg("--db").arg(&db).arg("remember")
        .write_stdin(json!([{"text":"Synthetic project fact","kind":"fact","scope":"alpha","observed_at":"2026-11-20"}]).to_string())
        .assert().success();
    let mut clean = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    let result = clean
        .env("FOOTNOTE_STATE_DIR", dir.path())
        .env("PATH", dir.path().join("no-agents"))
        .args(["memory-clean", "--agent", "codex", "--dry-run"])
        .assert()
        .success();
    let report: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(report["model_review"], "skipped_agent_not_found");
    assert!(report["usage"].is_null());
}

fn run_footnote(
    state: &std::path::Path,
    args: &[&str],
    stdin: Option<&Value>,
) -> std::process::Output {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    cmd.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", state.join("no-agents"))
        .args(args)
        .timeout(Duration::from_secs(30));
    if let Some(v) = stdin {
        cmd.write_stdin(v.to_string());
    }
    cmd.output().unwrap()
}

fn run_json(state: &std::path::Path, args: &[&str], stdin: Option<&Value>) -> Value {
    let out = run_footnote(state, args, stdin);
    assert!(
        out.status.success(),
        "footnote {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// End-to-end Code Graph linked stale-anchor sweeper (#86):
/// indexes a live repository with `footnote code-index`, renames a file and a symbol,
/// detects stale path/symbol anchors without deleting memories, and verifies reversible
/// `--reanchor`, `--undo-reanchor`, `--supersede`, `--archive`, and `memory-restore`.
#[cfg(feature = "code")]
#[test]
fn stale_anchor_sweeper_links_to_code_graph_and_remediates_reversibly() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let repo = dir.path().join("demo-repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    common::init_git_repo(&repo);
    std::fs::write(
        repo.join("src/auth.rs"),
        "pub fn verify_session_token(raw: &str) -> bool { !raw.is_empty() }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/billing.rs"),
        "pub fn calculate_legacy_fee(cents: u64) -> u64 { cents / 10 }\npub fn kept_billing_helper() -> u64 { 1 }\n",
    )
    .unwrap();
    std::fs::write(repo.join("src/obsolete.rs"), "pub fn old_migration() {}\n").unwrap();

    // 1. Index the live repository with the real Code Graph (tree-sitter fallback since PATH has no rust-analyzer).
    let indexed = run_json(&state, &["code-index", repo.to_str().unwrap()], None);
    assert!(indexed["files"].as_u64().unwrap() >= 3, "{indexed}");

    // 2. Save memories pointing to files and symbols in `demo-repo`.
    let db = state.join("memory.db");
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let saved = run_json(
        &state,
        &["--db", db.to_str().unwrap(), "remember"],
        Some(&json!([
            {
                "text": "Token checks live in src/auth.rs inside `verify_session_token`.",
                "kind": "fact",
                "scope": "demo-repo",
                "observed_at": today,
                "code": ["src/auth.rs", "verify_session_token"]
            },
            {
                "text": "Billing fees are computed in src/billing.rs via `calculate_legacy_fee`.",
                "kind": "fact",
                "scope": "demo-repo",
                "observed_at": today,
                "code": ["src/billing.rs", "calculate_legacy_fee"]
            },
            {
                "text": "Old migration lives in src/obsolete.rs inside `old_migration`.",
                "kind": "fix",
                "scope": "demo-repo",
                "observed_at": today,
                "code": ["src/obsolete.rs", "old_migration"]
            },
            {
                "text": "Keep using `kept_billing_helper` in src/billing.rs (#86).",
                "kind": "fact",
                "scope": "demo-repo",
                "observed_at": today,
                "code": ["src/billing.rs", "kept_billing_helper", "#86", "err:code:e0308"]
            }
        ])),
    );
    let ids: Vec<i64> = saved["stored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids.len(), 4);

    // Initially everything is live -> 0 stale anchors.
    let initial = run_json(
        &state,
        &[
            "memory-clean",
            "--stale-anchors",
            "--root",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(initial["counts"]["stale_memories"], 0, "{initial}");
    assert_eq!(initial["projects_checked"][0]["code_graph"], true);

    // 3. Mutate the live repo: rename src/auth.rs -> src/security/auth.rs, rename symbol in src/billing.rs, delete src/obsolete.rs.
    std::fs::create_dir_all(repo.join("src/security")).unwrap();
    std::fs::rename(repo.join("src/auth.rs"), repo.join("src/security/auth.rs")).unwrap();
    std::fs::write(
        repo.join("src/billing.rs"),
        "pub fn calculate_invoice_fee(cents: u64) -> u64 { cents / 10 }\npub fn kept_billing_helper() -> u64 { 1 }\n",
    )
    .unwrap();
    std::fs::remove_file(repo.join("src/obsolete.rs")).unwrap();

    // Re-index Code Graph so it reflects the renamed file and renamed symbol.
    run_json(&state, &["code-index", repo.to_str().unwrap()], None);

    // 4. Sweep detects all 3 stale memories, suggests exact renames, and NEVER deletes anything.
    let sweep = run_json(
        &state,
        &[
            "memory-clean",
            "--stale-anchors",
            "--root",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(sweep["changed"], false);
    assert_eq!(sweep["counts"]["stale_memories"], 3, "{sweep}");
    let stale = sweep["stale"].as_array().unwrap();
    let by_id = |id: i64| stale.iter().find(|e| e["id"] == id).unwrap();

    let m0 = by_id(ids[0]);
    assert_eq!(m0["stale_anchors"][0]["anchor"], "src/auth.rs");
    assert_eq!(
        m0["stale_anchors"][0]["suggestions"][0],
        "src/security/auth.rs"
    );
    assert_eq!(m0["live_anchors"], json!(["verify_session_token"]));

    let m1 = by_id(ids[1]);
    assert_eq!(m1["stale_anchors"][0]["anchor"], "calculate_legacy_fee");
    assert_eq!(m1["stale_anchors"][0]["kind"], "symbol");
    assert_eq!(
        m1["stale_anchors"][0]["suggestions"][0],
        "calculate_invoice_fee"
    );

    let m2 = by_id(ids[2]);
    assert_eq!(m2["stale_anchors"].as_array().unwrap().len(), 2);
    assert!(stale.iter().all(|e| e["id"] != ids[3]));

    // Normal `memory-clean --agent codex --dry-run --root ...` also surfaces `stale_anchors` without deleting memories.
    let dry = run_json(
        &state,
        &[
            "memory-clean",
            "--agent",
            "codex",
            "--dry-run",
            "--root",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(dry["stale_anchors"]["counts"]["stale_memories"], 3, "{dry}");

    // 5a. Safe action: `--reanchor` + `--undo-reanchor` reversibility on ids[0].
    let re = run_json(
        &state,
        &[
            "memory-clean",
            "--reanchor",
            &ids[0].to_string(),
            "--from",
            "src/auth.rs",
            "--to",
            "src/security/auth.rs",
        ],
        None,
    );
    assert_eq!(re["action"], "reanchor");
    let after_re = run_json(
        &state,
        &[
            "memory-clean",
            "--stale-anchors",
            "--root",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(after_re["counts"]["stale_memories"], 2, "{after_re}");

    let undone = run_json(
        &state,
        &["memory-clean", "--undo-reanchor", &ids[0].to_string()],
        None,
    );
    assert_eq!(undone["action"], "undo_reanchor");
    assert_eq!(undone["restored_anchor"], "src/auth.rs");
    let after_undo = run_json(
        &state,
        &[
            "memory-clean",
            "--stale-anchors",
            "--root",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(after_undo["counts"]["stale_memories"], 3, "{after_undo}");
    // Re-apply re-anchor cleanly.
    run_json(
        &state,
        &[
            "memory-clean",
            "--reanchor",
            &ids[0].to_string(),
            "--from",
            "src/auth.rs",
            "--to",
            "src/security/auth.rs",
        ],
        None,
    );

    // 5b. Safe action: `--supersede` on ids[1], reversible via `memory-restore`.
    let sup = run_json(
        &state,
        &[
            "memory-clean",
            "--supersede",
            &ids[1].to_string(),
            "--text",
            "Billing fees are now computed in src/billing.rs via `calculate_invoice_fee`.",
        ],
        None,
    );
    assert_eq!(sup["action"], "supersede");
    assert_eq!(sup["superseded"], ids[1]);

    // 5c. Safe action: `--archive` on ids[2], reversible via `memory-restore`.
    let arch = run_json(
        &state,
        &["memory-clean", "--archive", &ids[2].to_string()],
        None,
    );
    assert_eq!(arch["action"], "archive");
    assert_eq!(arch["archived"], ids[2]);

    // All 3 remediated -> 0 stale anchors left.
    let clean_now = run_json(
        &state,
        &[
            "memory-clean",
            "--stale-anchors",
            "--root",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(clean_now["counts"]["stale_memories"], 0, "{clean_now}");

    // Restoring the archived memory brings it back whole (proves archive never deleted it).
    let restored = run_json(&state, &["memory-restore", &ids[2].to_string()], None);
    assert_eq!(restored["restored"], ids[2]);
    assert_eq!(restored["was"], "deleted");
    let after_restore = run_json(
        &state,
        &[
            "memory-clean",
            "--stale-anchors",
            "--root",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(after_restore["counts"]["stale_memories"], 1);
    assert_eq!(after_restore["stale"][0]["id"], ids[2]);
}

/// Scope isolation and explicit `--code-db` verification (compiles and runs even in memory-only builds):
/// checks `project` + `global` scope, excludes foreign projects and `personal`, and refuses mutating `personal` ids.
#[test]
fn stale_anchor_sweeper_cli_enforces_scope_isolation_and_blocks_personal_leaks() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let repo = dir.path().join("alpha");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/live.rs"), "pub fn live_sym() {}\n").unwrap();

    // Create a minimal Code Graph DB directly so this test runs regardless of `code` feature flag.
    let graph_db = dir.path().join("graph.db");
    {
        let g = rusqlite::Connection::open(&graph_db).unwrap();
        g.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
             CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
                 signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);",
        )
        .unwrap();
        g.execute(
            "INSERT INTO meta(key, value) VALUES ('root', ?1), ('origin', 'resolved')",
            [repo.to_string_lossy()],
        )
        .unwrap();
        g.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/live.rs', '')",
            [],
        )
        .unwrap();
        g.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
             VALUES (1, 's1', 'live_sym', 'function', 'pub fn live_sym()', 1, 1, 1)",
            [],
        )
        .unwrap();
    }

    let db = state.join("memory.db");
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let saved = run_json(
        &state,
        &["--db", db.to_str().unwrap(), "remember"],
        Some(&json!([
            {"text": "Alpha stale path src/deleted_alpha.rs and missing `gone_sym`.", "kind": "fact", "scope": "alpha", "observed_at": today, "code": ["src/deleted_alpha.rs", "gone_sym"]},
            {"text": "Beta stale path src/deleted_beta.rs.", "kind": "fact", "scope": "beta", "observed_at": today, "code": ["src/deleted_beta.rs"]},
            {"text": "Global stale path src/deleted_global.rs.", "kind": "fact", "scope": "global", "observed_at": today, "code": ["src/deleted_global.rs"]},
            {"text": "Personal secret path src/deleted_personal.rs.", "kind": "fact", "scope": "personal", "observed_at": today, "code": ["src/deleted_personal.rs"]},
            {"text": "Alpha healthy src/live.rs and `live_sym`.", "kind": "fact", "scope": "alpha", "observed_at": today, "code": ["src/live.rs", "live_sym"]}
        ])),
    );
    let ids: Vec<i64> = saved["stored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();

    let sweep = run_json(
        &state,
        &[
            "memory-clean",
            "--stale-anchors",
            "--root",
            repo.to_str().unwrap(),
            "--project",
            "alpha",
            "--code-db",
            graph_db.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(sweep["changed"], false);
    assert_eq!(sweep["counts"]["stale_memories"], 2, "{sweep}");
    let stale_ids: Vec<i64> = sweep["stale"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert!(stale_ids.contains(&ids[0]), "alpha stale memory surfaced");
    assert!(stale_ids.contains(&ids[2]), "global stale memory surfaced");
    assert!(!stale_ids.contains(&ids[1]), "beta memory isolated");
    assert!(!stale_ids.contains(&ids[3]), "personal memory never leaked");
    assert!(
        !stale_ids.contains(&ids[4]),
        "healthy alpha memory not flagged"
    );

    // Attempting any safe action against a personal memory id must fail cleanly.
    let personal_id = ids[3].to_string();
    for args in [
        vec!["memory-clean", "--archive", &personal_id],
        vec![
            "memory-clean",
            "--reanchor",
            &personal_id,
            "--from",
            "src/deleted_personal.rs",
            "--to",
            "src/live.rs",
        ],
        vec![
            "memory-clean",
            "--supersede",
            &personal_id,
            "--text",
            "Attempt to overwrite personal",
        ],
    ] {
        let out = run_footnote(&state, &args, None);
        assert!(
            !out.status.success(),
            "personal memory action {args:?} must be refused"
        );
    }
}
