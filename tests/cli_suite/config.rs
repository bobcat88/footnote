use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

fn footnote(state: &Path, policy: &Path, args: &[&str]) -> Value {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", policy)
        .args(args)
        .timeout(Duration::from_secs(15))
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}
fn option<'a>(all: &'a Value, key: &str) -> &'a Value {
    all["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == key)
        .unwrap()
}

#[test]
fn config_options_validation_hook_silence_corpora_and_policy_locks() {
    let dir = tempfile::tempdir().unwrap();
    let (state, policy) = (dir.path().join("state"), dir.path().join("policy.json"));
    fs::create_dir_all(&state).unwrap();

    // 1. Default option metadata (`memory.enabled`, `memory.lean_rules`, `memory.lean_prose`).
    let all = footnote(&state, &policy, &["options"]);
    let enabled = option(&all, "memory.enabled");
    assert_eq!(
        (enabled["value"].clone(), enabled["source"].clone()),
        (json!(true), json!("default"))
    );
    assert!(
        enabled["gain"].as_str().unwrap().len() > 10
            && enabled["cost"].as_str().unwrap().len() > 10
    );
    let lean_rules = option(&all, "memory.lean_rules");
    assert_eq!(lean_rules["value"], false);
    assert_eq!(lean_rules["default"], false);
    let lean_prose = option(&all, "memory.lean_prose");
    assert_eq!(lean_prose["value"], "lite");
    assert_eq!(
        lean_prose["choices"],
        json!(["off", "lite", "full", "ultra"])
    );

    // 2. Bad values are refused and nothing is written.
    for args in [
        &["config", "set", "memory.recall_limit", "99"][..],
        &["config", "set", "memory.enabled", "maybe"],
        &["config", "set", "memory.nope", "1"],
        &["config", "set", "memory.lean_prose", "verbose"],
        &["config", "set", "library.corpora_dir", "relative/dir"],
    ] {
        assert!(
            footnote(&state, &policy, args)["error"].is_string(),
            "{args:?}"
        );
    }
    let traversal = format!("{}/../escape", dir.path().display());
    assert!(
        footnote(
            &state,
            &policy,
            &["config", "set", "library.corpora_dir", &traversal]
        )["error"]
            .is_string()
    );
    assert!(!state.join("memory.json").exists());

    // 3. Off: the hook answers nothing and keeps no session state; other settings in the file survive.
    fs::write(state.join("memory.json"), r#"{"every_turns": 4}"#).unwrap();
    assert_eq!(
        footnote(
            &state,
            &policy,
            &["config", "set", "memory.enabled", "false"]
        )["value"],
        false
    );
    let saved: Value =
        serde_json::from_slice(&fs::read(state.join("memory.json")).unwrap()).unwrap();
    assert_eq!(saved, json!({"every_turns": 4, "enabled": false}));
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", &policy)
        .arg("hook")
        .write_stdin(
            json!({"hook_event_name": "SessionStart", "session_id": "s", "cwd": "."}).to_string(),
        )
        .timeout(Duration::from_secs(15))
        .output()
        .unwrap();
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert!(
        !state.join("memory-hook").exists(),
        "a switched-off hook wrote state"
    );

    // 4. Lean rules/prose choices and corpora_dir set + empty reset.
    assert_eq!(
        footnote(
            &state,
            &policy,
            &["config", "set", "memory.lean_rules", "true"]
        )["value"],
        true
    );
    for level in ["off", "lite", "full", "ultra"] {
        assert_eq!(
            footnote(
                &state,
                &policy,
                &["config", "set", "memory.lean_prose", level]
            )["value"],
            level
        );
    }
    let custom = dir.path().join("custom-corpora");
    let set_custom = footnote(
        &state,
        &policy,
        &[
            "config",
            "set",
            "library.corpora_dir",
            custom.to_str().unwrap(),
        ],
    );
    assert_eq!(
        set_custom["value"],
        custom.to_str().unwrap(),
        "{set_custom}"
    );
    assert_eq!(
        footnote(&state, &policy, &["config", "get", "library.corpora_dir"])["value"],
        custom.to_str().unwrap()
    );
    assert_eq!(
        footnote(
            &state,
            &policy,
            &["config", "set", "library.corpora_dir", ""]
        )["value"],
        ""
    );

    // 5. Company policy: forced values are locked with reasons and refuse overrides across all options.
    let policy_dir = dir.path().join("policy-corpora");
    fs::write(
        &policy,
        json!({
            "options": {
                "memory.enabled": {"value": true, "reason": "required on managed laptops"},
                "memory.lean_prose": {"value": "lite", "reason": "readable prose in team sessions"},
                "library.corpora_dir": {
                    "value": policy_dir.to_str().unwrap(),
                    "reason": "managed laptops store corpora in the company directory"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let locked = footnote(&state, &policy, &["config", "get", "memory.enabled"]);
    assert_eq!(
        (locked["value"].clone(), locked["locked"].clone()),
        (json!(true), json!(true))
    );
    assert_eq!(locked["reason"], "required on managed laptops");
    assert!(
        footnote(
            &state,
            &policy,
            &["config", "set", "memory.enabled", "false"]
        )["error"]
            .as_str()
            .unwrap()
            .contains("required on managed laptops")
    );

    let locked_prose = footnote(&state, &policy, &["config", "get", "memory.lean_prose"]);
    assert_eq!(
        (
            locked_prose["value"].clone(),
            locked_prose["locked"].clone()
        ),
        (json!("lite"), json!(true))
    );
    assert!(
        footnote(
            &state,
            &policy,
            &["config", "set", "memory.lean_prose", "ultra"]
        )["error"]
            .as_str()
            .unwrap()
            .contains("readable prose")
    );

    let locked_dir = footnote(&state, &policy, &["config", "get", "library.corpora_dir"]);
    assert_eq!(
        locked_dir["value"],
        policy_dir.to_str().unwrap(),
        "{locked_dir}"
    );
    assert_eq!(locked_dir["locked"], true, "{locked_dir}");
    assert!(
        footnote(
            &state,
            &policy,
            &[
                "config",
                "set",
                "library.corpora_dir",
                custom.to_str().unwrap()
            ]
        )["error"]
            .as_str()
            .unwrap_or("")
            .contains("company directory")
    );

    // 6. A broken policy file is an error, never a silent unlock.
    fs::write(&policy, "{not json").unwrap();
    assert!(footnote(&state, &policy, &["options"])["error"].is_string());
}
