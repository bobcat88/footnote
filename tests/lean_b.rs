#![cfg(feature = "memory")]

//! Lean B: write less (#45) deterministic rule-contract and SessionStart hook integration tests.

use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

mod common;

const LEAN_B_MD: &str = include_str!("../rules/lean/LEAN-B.md");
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

/// #45: `rules/lean/LEAN-B.md` must declare the ordered code ladder, never-cut invariants,
/// diff-sized edits / no tool recaps, all four prose levels, explicit durable-prose exclusions,
/// and strong-to-cheap mechanical routing.
#[test]
fn lean_b_markdown_enforces_all_issue_45_rule_invariants() {
    let doc = LEAN_B_MD.replace("\r\n", "\n");
    let lower = doc.to_ascii_lowercase();

    // Experimental / opt-in status.
    assert!(
        lower.contains("not on by default"),
        "LEAN-B.md must state opt-in status:\n{doc}"
    );

    // 1. Ordered code ladder: reuse -> platform -> one line -> minimum code -> shortcut comment.
    let ladder_start = doc.find("## 1. Code ladder").expect("section 1 missing");
    let never_cut_start = doc.find("## 2. Never cut").expect("section 2 missing");
    let ladder = doc[ladder_start..never_cut_start].to_ascii_lowercase();

    let reuse = ladder.find("2. reuse").expect("reuse rung missing");
    let platform = ladder
        .find("3. use the language or platform standard library")
        .expect("platform rung missing");
    let one_line = ladder.find("5. one line").expect("one-line rung missing");
    let minimum = ladder
        .find("6. otherwise the minimum code")
        .expect("minimum-code rung missing");
    let shortcut = ladder
        .find("shortcut: <the limit>, <when to upgrade>")
        .expect("shortcut comment rule missing");
    assert!(
        reuse < platform && platform < one_line && one_line < minimum && minimum < shortcut,
        "code ladder rungs must stay ordered: reuse={reuse}, platform={platform}, one_line={one_line}, minimum={minimum}, shortcut={shortcut}"
    );

    // #611: narrow fixes add no test files; run targeted tests before full-suite discovery.
    for required in [
        "new public behavior",
        "narrow or single-function fix adds no test files unless the user asks",
        "before full-suite discovery",
    ] {
        assert!(
            ladder.contains(required),
            "code ladder missing `{required}`:
{ladder}"
        );
    }

    // 2. Never-cut invariants: validation, error handling, security, accessibility.
    let edits_start = doc
        .find("## 3. Edits, not rewrites")
        .expect("section 3 missing");
    let never_cut = doc[never_cut_start..edits_start].to_ascii_lowercase();
    for required in [
        "input validation",
        "error handling",
        "security",
        "accessibility",
    ] {
        assert!(
            never_cut.contains(required),
            "Never cut section missing `{required}`:\n{never_cut}"
        );
    }

    // 3. Edits, not rewrites: diff-sized edits, no reprinting files, no tool recaps, no restating question.
    let prose_start = doc.find("## 4. Prose levels").expect("section 4 missing");
    let edits = doc[edits_start..prose_start].to_ascii_lowercase();
    for required in [
        "edit the lines that change",
        "do not reprint a file the user can open",
        "no recap of tool output",
        "no restating the question",
    ] {
        assert!(
            edits.contains(required),
            "Edits section missing `{required}`:\n{edits}"
        );
    }

    // 4. Prose levels (off, lite, full, ultra) + strict exclusions for durable/user-facing text.
    let routing_start = doc.find("## 5. Routing").expect("section 5 missing");
    let prose = doc[prose_start..routing_start].to_ascii_lowercase();
    for level in ["| off |", "| lite |", "| full |", "| ultra |"] {
        assert!(
            prose.contains(level),
            "Prose levels table missing `{level}`:\n{prose}"
        );
    }
    for exclusion in [
        "documentation",
        "commit messages",
        "pr and issue bodies",
        "changelog entries",
        "release notes",
        "user-facing text",
        "safety warnings",
    ] {
        assert!(
            prose.contains(exclusion),
            "Prose exclusions missing `{exclusion}`:\n{prose}"
        );
    }

    // 5. Mechanical routing: strong model structures work, cheap model handles mechanical work.
    let routing = doc[routing_start..].to_ascii_lowercase();
    for required in [
        "strong model",
        "mechanical",
        "cheap model",
        "do not route design, debugging or review",
    ] {
        assert!(
            routing.contains(required),
            "Routing section missing `{required}`:\n{routing}"
        );
    }
}

/// #45: `memory.lean_rules` must default to `false` when unset, both in config options and at SessionStart.
#[test]
fn lean_rules_defaults_to_false_when_unset() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // Config option reports false default and value.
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

    // SessionStart emits nothing when lean_rules is unset and no memories exist.
    assert_eq!(hook(&state, session_start("default-off", &repo)), "");
}

/// #45: End-to-end `footnote hook` (`SessionStart`) across all four `lean_prose` levels
/// (`off`, `lite`, `full`, `ultra`):
/// - byte-identical determinism across repeated sessions,
/// - strict adherence to the unified `TurnAllocator` ceiling (`3,400 B`),
/// - explicit prose-off wording for docs, commits, PR/issue bodies, changelog entries, and user-facing text,
/// - `off` omits section 4 prose levels while preserving code ladder, never-cut, edits, and section 5 routing.
#[test]
fn session_start_lean_b_levels_are_deterministic_bounded_and_preserve_exclusions() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();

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

        // Core code, never-cut, edit, and routing rules stay active at EVERY level (including `off`).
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

        // Explicit prose-off wording for durable and user-facing artifacts at EVERY level.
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

    // `off` strips section 4 prose levels, so its rendered payload is strictly smaller than active prose levels.
    assert!(
        sizes["off"] < sizes["lite"]
            && sizes["off"] < sizes["full"]
            && sizes["off"] < sizes["ultra"],
        "expected `off` smaller than active prose levels: {sizes:?}"
    );
}

/// #45 / #60: When `lean_rules: true` coexists with startup memories inside `TurnAllocator`,
/// compact startup + Lean B fit cleanly under the default `3,400 B` ceiling, and a tight
/// `turn_budget_chars` ceiling prioritizes binding rules over Lean B without ever overflowing.
#[test]
fn lean_b_coexists_with_startup_pack_under_unified_turn_allocator() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("coexist-app");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    common::init_git_repo(&repo);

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

    // Default 3,400 B budget fits compact startup pack + VISIBLE + Lean B (`full`).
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

    // Under a tight 900 B cap, higher-priority binding rules survive and Lean B yields cleanly.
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
