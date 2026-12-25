#![cfg(feature = "memory")]

//! Lean B: write less (#45) deterministic rule-contract and SessionStart hook integration tests.

use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

use crate::common;

const SESSION_START_BUDGET_BYTES: usize = 3_400;
/// #613: rendered Lean B bytes per level on main before the diet; the digest must stay at least 30% smaller.
const LEAN_B_BASELINE_BYTES: [(&str, usize); 4] = [
    ("off", 1_332),
    ("lite", 1_506),
    ("full", 1_496),
    ("ultra", 1_499),
];

fn footnote(state: &Path) -> Command {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    c.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .timeout(Duration::from_secs(60));
    c
}

fn hook(state: &Path, event: Value) -> String {
    let out = footnote(state)
        .arg("hook")
        .write_stdin(event.to_string())
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(
        out.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8 stdout")
}

fn session_start(session: &str, cwd: &Path) -> Value {
    json!({
        "hook_event_name": "SessionStart",
        "session_id": session,
        "cwd": cwd,
    })
}

fn extract_context(raw: &str) -> String {
    let v: Value = serde_json::from_str(raw).expect("valid hook JSON");
    v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext string")
        .to_string()
}

/// #45 / #60: End-to-end `footnote hook` (`SessionStart`) contract for Lean B:
/// - defaults to `false` in config and emits nothing when unset,
/// - across all four `lean_prose` levels (`off`, `lite`, `full`, `ultra`): deterministic, <= 3,400 B,
///   >=30% below baseline, preserves code ladder, never-cut, edits, routing, and explicit prose-off wording,
/// - coexists with startup memories under `TurnAllocator` and yields cleanly under a tight 900 B cap.
#[test]
fn session_start_lean_b_default_levels_and_turn_allocator_coexistence() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("coexist-app");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    common::init_git_repo(&repo);

    // 1. Default-off in config and at SessionStart before any memories exist.
    let out = footnote(&state)
        .args(["config", "get", "memory.lean_rules"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let cfg: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(cfg["default"], false, "{cfg}");
    assert_eq!(cfg["value"], false, "{cfg}");
    assert_eq!(hook(&state, session_start("default-off", &repo)), "");

    // 2. All four `lean_prose` levels: deterministic, bounded, >=30% diet, and exclusions intact.
    let mut sizes = std::collections::BTreeMap::<&str, usize>::new();
    for (level, baseline) in LEAN_B_BASELINE_BYTES {
        fs::write(
            state.join("memory.json"),
            json!({
                "resident": false,
                "clean_days": 0,
                "lean_rules": true,
                "lean_prose": level
            })
            .to_string(),
        )
        .unwrap();

        let raw_a = hook(&state, session_start(&format!("s-{level}-a"), &repo));
        let raw_b = hook(&state, session_start(&format!("s-{level}-b"), &repo));
        assert_eq!(
            raw_a, raw_b,
            "SessionStart must be byte-identical across sessions for lean_prose={level}"
        );

        let ctx = extract_context(&raw_a);
        assert!(
            ctx.len() <= SESSION_START_BUDGET_BYTES,
            "lean_prose={level} exceeded SessionStart TurnAllocator cap: {} > {}",
            ctx.len(),
            SESSION_START_BUDGET_BYTES
        );
        sizes.insert(level, ctx.len());
        let lean = &ctx[ctx.find("Footnote Lean B").expect("Lean B header")..];
        assert!(
            lean.len() * 100 <= baseline * 70,
            "lean_prose={level} Lean B must be >=30% below {baseline}: {}",
            lean.len()
        );
        // #614: multi-symbol audits take one batched `footnote_code` read before whole-file reads.
        let batched = lean
            .find("footnote_code(op=\"read\", target=[...])")
            .expect("batched footnote_code read cue");
        let parallel = lean
            .find("parallel read_file")
            .expect("parallel read_file cue");
        assert!(
            batched < parallel && lean.contains("Symbols/definitions across files"),
            "lean_prose={level} read routing order: {lean}"
        );
        for required in [
            "New public behavior: one small test",
            "narrow fixes: none unless asked",
            "run edited files' tests first",
        ] {
            assert!(
                lean.contains(required),
                "lean_prose={level} missing `{required}`"
            );
        }

        for required in [
            "## 1. Code ladder",
            "## 2. Never cut",
            "## 3. Edits, not rewrites",
            "## 5. Routing",
            "shortcut: <the limit>, <when to upgrade>",
            "no recap of tool output",
            "cheap model",
        ] {
            assert!(
                ctx.contains(required),
                "lean_prose={level} missing `{required}`:\n{ctx}"
            );
        }

        let lower = ctx.to_ascii_lowercase();
        for required in [
            "docs",
            "commits",
            "pr/issue bodies",
            "changelog",
            "user-facing text",
        ] {
            assert!(
                lower.contains(required),
                "lean_prose={level} missing explicit prose-off wording `{required}`:\n{ctx}"
            );
        }

        if level == "off" {
            assert!(
                ctx.contains("prose level: off"),
                "off level header mismatch:\n{ctx}"
            );
            assert!(
                !ctx.contains("## 4. Prose levels"),
                "off level must omit section 4 prose levels:\n{ctx}"
            );
        } else {
            assert!(
                ctx.contains(&format!("prose level: {level})")),
                "active prose level header mismatch for {level}:\n{ctx}"
            );
            assert!(
                ctx.contains("## 4. Prose levels"),
                "{level} must include section 4 prose levels:\n{ctx}"
            );
            assert!(
                ctx.contains("**Off, always, at any level:**"),
                "{level} must include bold durable-prose exclusion line:\n{ctx}"
            );
        }
    }

    assert!(
        sizes["off"] < sizes["lite"]
            && sizes["off"] < sizes["full"]
            && sizes["off"] < sizes["ultra"],
        "expected `off` smaller than active prose levels: {sizes:?}"
    );

    // 3. Coexistence with startup pack under default 3,400 B and tight 900 B caps.
    let today = time::OffsetDateTime::now_utc().date().to_string();
    footnote(&state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "kind": "preference",
                    "scope": "global",
                    "observed_at": today,
                    "text": "Binding policy: keep changes backed by a deterministic test.",
                    "tags": ["binding"]
                },
                {
                    "kind": "fact",
                    "scope": "coexist-app",
                    "observed_at": today,
                    "text": "Coexist-app stores local state in SQLite WAL.",
                    "tags": ["project-context"]
                }
            ])
            .to_string(),
        )
        .assert()
        .success();

    fs::write(
        state.join("memory.json"),
        json!({
            "resident": false,
            "clean_days": 0,
            "lean_rules": true,
            "lean_prose": "full"
        })
        .to_string(),
    )
    .unwrap();
    let full_ctx = extract_context(&hook(&state, session_start("coexist-default", &repo)));
    assert!(
        full_ctx.len() <= SESSION_START_BUDGET_BYTES,
        "len {} > {}",
        full_ctx.len(),
        SESSION_START_BUDGET_BYTES
    );
    assert!(full_ctx.contains("Binding policy"), "{full_ctx}");
    assert!(full_ctx.contains("Coexist-app stores"), "{full_ctx}");
    assert!(full_ctx.contains("## 1. Code ladder"), "{full_ctx}");
    assert!(full_ctx.contains("## 5. Routing"), "{full_ctx}");

    fs::write(
        state.join("memory.json"),
        json!({
            "resident": false,
            "clean_days": 0,
            "lean_rules": true,
            "lean_prose": "full",
            "turn_budget_chars": 900
        })
        .to_string(),
    )
    .unwrap();
    let tight_ctx = extract_context(&hook(&state, session_start("coexist-tight", &repo)));
    assert!(
        tight_ctx.len() <= 900,
        "tight budget exceeded: {} > 900\n{tight_ctx}",
        tight_ctx.len()
    );
    assert!(tight_ctx.contains("Binding policy"), "{tight_ctx}");
    assert!(
        !tight_ctx.contains("## 1. Code ladder"),
        "Lean B must yield under a 900 B cap:\n{tight_ctx}"
    );
}
