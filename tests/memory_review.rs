//! Goal 11: `memory-review` lists memories worth a second look and changes nothing; `forget` retires one (kept as history) and
//! `memory-restore` brings it back.
use assert_cmd::Command;
use serde_json::Value;

#[test]
fn review_lists_candidates_and_every_choice_is_reversible() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let db = state.join("memory.db");
    std::fs::create_dir_all(&state).unwrap();
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state);
        c
    };
    let run = |args: &[&str]| -> Value {
        let out = footnote().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let memories = serde_json::json!([
        {"text": "Prune branches after their PR is merged, locally and on GitHub.", "kind": "preference", "scope": "global", "observed_at": "2026-11-10"},
        {"text": "Prune branches after their PR is merged locally and on GitHub", "kind": "preference", "scope": "global", "observed_at": "2026-11-17"},
        {"text": "Session of 2 October: the crawler was rewritten; tests left to write.", "kind": "session", "scope": "footnote", "observed_at": "2026-10-02"},
        {"text": "The daemon falls back to serving in-process when the relay loses it.", "kind": "fix", "scope": "footnote", "observed_at": "2026-11-17"}
    ]);
    footnote()
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(memories.to_string())
        .assert()
        .success();

    let v = run(&["memory-review"]);
    assert_eq!(v["counts"]["memories"], 4, "{v}");
    assert_eq!(v["duplicates"].as_array().unwrap().len(), 1, "{v}");
    let older = v["duplicates"][0]["older"]["id"].as_i64().unwrap();
    assert!(
        v["old_sessions"]
            .to_string()
            .contains("crawler was rewritten"),
        "{v}"
    );
    // Reviewing changes nothing.
    assert_eq!(run(&["memory-review"])["counts"]["memories"], 4);

    // Forget the older copy: it leaves the review and recall, and is kept as history.
    // The launcher calls forget and memory-restore without --db: both use the memory database.
    run(&["forget", &older.to_string()]);
    let v = run(&["memory-review"]);
    assert_eq!(
        (
            v["counts"]["memories"].as_u64(),
            v["duplicates"].as_array().unwrap().len()
        ),
        (Some(3), 0),
        "{v}"
    );

    // Restore undoes it.
    let r = run(&["memory-restore", &older.to_string()]);
    assert_eq!(r["was"], "deleted", "{r}");
    assert_eq!(run(&["memory-review"])["counts"]["memories"], 4);
    let found = run(&[
        "--db",
        db.to_str().unwrap(),
        "memory-recall",
        "--",
        "branches pruned",
    ]);
    assert!(
        found["memories"]
            .to_string()
            .contains(&format!("\"id\":{older}")),
        "{found}"
    );
    // Restoring a live memory is refused.
    assert!(
        !footnote()
            .args([
                "--db",
                db.to_str().unwrap(),
                "memory-restore",
                &older.to_string()
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn review_never_lists_personal_memories() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let db = state.join("memory.db");
    std::fs::create_dir_all(&state).unwrap();
    let footnote = || {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", &state);
        c
    };
    // Two near-identical personal memories (duplicates), an old personal one (unused, never recalled)
    // and an old personal session (old_sessions), plus one public memory that must still be listed.
    let memories = serde_json::json!([
        {"text": "Johan keeps his tax papers in the blue cabinet on the left.", "kind": "fact", "scope": "personal", "observed_at": "2026-09-01"},
        {"text": "Johan keeps his tax papers in the blue cabinet on the left", "kind": "fact", "scope": "personal", "observed_at": "2026-09-02"},
        {"text": "Personal session of 2 October: moved flats, boxes still to unpack.", "kind": "session", "scope": "personal", "observed_at": "2026-10-02"},
        {"text": "The daemon falls back to serving in-process when the relay loses it.", "kind": "fix", "scope": "footnote", "observed_at": "2026-09-03"}
    ]);
    footnote()
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(memories.to_string())
        .assert()
        .success();
    // A non-empty activity log makes "unused" meaningful (nothing was ever given to a prompt).
    std::fs::create_dir_all(state.join("memory-hook")).unwrap();
    std::fs::write(
        state.join("memory-hook/activity.jsonl"),
        "{\"t\":1790000000000,\"ids\":[]}\n",
    )
    .unwrap();

    let out = footnote().arg("memory-review").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = v.to_string();
    for private in ["tax papers", "moved flats"] {
        assert!(!text.contains(private), "{private} leaked: {v}");
    }
    assert_eq!(v["counts"]["memories"], 1, "{v}");
    assert_eq!(v["duplicates"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(v["old_sessions"].as_array().unwrap().len(), 0, "{v}");
    // The public memory is still reviewed (old and unused).
    assert!(text.contains("relay loses it"), "{v}");
}
