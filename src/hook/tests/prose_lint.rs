use super::super::prose_lint::{
    HookFinding, HookSeverity, MAX_FINDINGS, compute_column, format_findings, is_eligible_doc_path,
    parse_hook_severity, reconstruct_pre_edit,
};
use super::*;
use std::process::Command;
use std::time::Instant;

fn post_edit(repo: &Path, session: Option<&str>, tool: &str, input: Value) -> Value {
    let mut ev = json!({
        "hook_event_name": "PostToolUse",
        "cwd": repo.to_string_lossy(),
        "tool_name": tool,
        "tool_input": input,
        "tool_response": {"ok": true},
    });
    if let Some(sid) = session {
        ev["session_id"] = json!(sid);
    }
    ev
}

fn post_ctx(out: Option<Value>) -> String {
    out.map(|v| {
        assert!(
            v.get("decision").is_none(),
            "prose-lint hook must stay advisory and never emit decision: {v}"
        );
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    })
    .unwrap_or_default()
}

fn commit_all(repo: &Path, msg: &str) {
    let hooks = repo.join(".no-hooks");
    for args in [
        &["add", "."][..],
        &["commit", "--no-gpg-sign", "-qm", msg][..],
    ] {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .arg("-c")
            .arg(format!("core.hooksPath={}", hooks.display()))
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    }
}

#[test]
fn prose_lint_defaults_to_false_and_skips_dirty_docs() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    init_git_repo(&repo);

    let doc = repo.join("docs/guide.md");
    fs::write(
        &doc,
        "Great question! We leverage a seamless pipeline in order to unlock value.\n",
    )
    .unwrap();

    let settings = Settings::default();
    assert!(!settings.prose_lint);
    assert!(!settings.prose_lint_against);

    let ev = post_edit(
        &repo,
        Some("s-default"),
        "Write",
        json!({"file_path": doc.to_string_lossy(), "content": "..."}),
    );
    assert!(
        handle(&state, &settings, &ev).unwrap().is_none(),
        "opt-in toggle must default to off and emit 0 bytes"
    );
}

#[test]
fn prose_lint_path_filter_strictly_matches_docs_and_excludes_code_and_skills() {
    for allowed in [
        "README.md",
        "readme.md",
        "CHANGELOG.md",
        "docs/guide.md",
        "docs/README.md",
        "docs/adr/0001-record.md",
        "docs/wiki/Memory.md",
        "./docs/OPERATIONS.md",
        r"docs\OPERATIONS.md",
    ] {
        assert!(
            is_eligible_doc_path(allowed),
            "expected eligible: {allowed}"
        );
    }

    for rejected in [
        "src/lib.rs",
        "scripts/check.py",
        "Cargo.toml",
        "AGENTS.md",
        "CLAUDE.md",
        "HOW-TO.md",
        "SKILL.md",
        "skills/write-plainly/SKILL.md",
        "skills/write-plainly/README.md",
        "docs/skills/guide.md",
        "docs/SKILL.md",
        "docs/notes.txt",
        "docs/data.json",
        "crates/core/README.md",
        ".github/README.md",
        "docs/.hidden/guide.md",
        "../README.md",
        "docs/../src/lib.rs",
        "node_modules/pkg/README.md",
        "target/docs/out.md",
        "/abs/README.md",
        "",
    ] {
        assert!(
            !is_eligible_doc_path(rejected),
            "expected rejected: {rejected}"
        );
    }
}

#[test]
fn prose_lint_silent_on_clean_docs_and_non_doc_edits() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    let outside = t.path().join("outside");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("skills/demo")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    init_git_repo(&repo);

    fs::write(
        repo.join("README.md"),
        "# Tool\n\nThe loader reads the config file once and prints the result.\n",
    )
    .unwrap();
    fs::write(
        repo.join("CHANGELOG.md"),
        "# Changelog\n\n## v0.1.0\n\n- Added the local config reader.\n",
    )
    .unwrap();
    fs::write(
        repo.join("docs/clean.md"),
        "# Clean Guide\n\nEach command exits with code 0 on success.\n",
    )
    .unwrap();
    // Dirty prose in non-doc / excluded paths must never trigger the hook.
    fs::write(
        repo.join("src/lib.rs"),
        "// Great question! We leverage a seamless pipeline.\npub fn f() {}\n",
    )
    .unwrap();
    fs::write(
        repo.join("AGENTS.md"),
        "Great question! We leverage a seamless pipeline.\n",
    )
    .unwrap();
    fs::write(
        repo.join("skills/demo/SKILL.md"),
        "Great question! We leverage a seamless pipeline.\n",
    )
    .unwrap();
    fs::write(
        outside.join("README.md"),
        "Great question! We leverage a seamless pipeline.\n",
    )
    .unwrap();

    let settings = Settings {
        prose_lint: true,
        resident: false,
        ..Default::default()
    };

    for path in [
        repo.join("README.md"),
        repo.join("CHANGELOG.md"),
        repo.join("docs/clean.md"),
        repo.join("src/lib.rs"),
        repo.join("AGENTS.md"),
        repo.join("skills/demo/SKILL.md"),
        outside.join("README.md"),
    ] {
        let ev = post_edit(
            &repo,
            Some("s-clean"),
            "Edit",
            json!({"file_path": path.to_string_lossy()}),
        );
        let out = handle(&state, &settings, &ev).unwrap();
        assert!(
            out.is_none(),
            "expected 0 bytes for {}, got: {out:?}",
            path.display()
        );
    }
}

#[test]
fn prose_lint_emits_compact_capped_findings_with_line_col_and_verbs() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    init_git_repo(&repo);

    // 7 distinct findings across lines, with FAIL (`P1-chatbot`) on line 11 so we verify
    // error-first sorting ahead of earlier WARN lines under the 5-finding cap.
    let dirty = concat!(
        "# Guide\n",                               // 1
        "\n",                                      // 2
        "We leverage the cache.\n",                // 3: P2-ai-word col 4
        "We cache it in order to save time.\n",    // 4: P3-filler col 13
        "This could potentially break.\n",         // 5: P5-hedge col 6
        "It works \u{2014} mostly.\n",             // 6: P6-dash col 10
        "Use \u{201c}quoted\u{201d} text.\n",      // 7: P8-quotes col 5
        "We added a cache, highlighting speed.\n", // 8: P11-ing-tail col 18
        "Experts argue it matters.\n",             // 9: P12-vague-attr col 1
        "\n",                                      // 10
        "  Great question! I hope this helps.\n",  // 11: P1-chatbot col 3 (FAIL)
    );
    let doc = repo.join("docs/guide.md");
    fs::write(&doc, dirty).unwrap();

    let settings = Settings {
        prose_lint: true,
        resident: false,
        ..Default::default()
    };
    let ev = post_edit(
        &repo,
        Some("s-dirty"),
        "Write",
        json!({"file_path": doc.to_string_lossy(), "content": dirty}),
    );
    let out = handle(&state, &settings, &ev).unwrap();
    assert!(out.is_some(), "expected findings for dirty docs/guide.md");
    let ctx = post_ctx(out);

    assert!(
        ctx.starts_with("Footnote prose-lint (docs/guide.md: showing 5 of "),
        "expected capped header: {ctx}"
    );
    let item_lines: Vec<&str> = ctx.lines().filter(|l| l.starts_with("- ")).collect();
    assert_eq!(item_lines.len(), MAX_FINDINGS, "must cap at 5: {ctx}");
    // FAIL (`P1-chatbot`) must sort first despite appearing on line 11.
    assert!(
        item_lines[0].starts_with("- error docs/guide.md:11:3 P1-chatbot [cut]:"),
        "expected error P1-chatbot at 11:3 first, got: {}",
        item_lines[0]
    );
    assert!(
        item_lines[1].starts_with("- warn docs/guide.md:3:4 P2-ai-word [state-directly]:"),
        "expected P2-ai-word at 3:4 second, got: {}",
        item_lines[1]
    );
    assert!(
        item_lines[2].starts_with("- warn docs/guide.md:4:13 P3-filler [cut]:"),
        "expected P3-filler at 4:13 third, got: {}",
        item_lines[2]
    );
    assert!(
        item_lines[3].starts_with("- warn docs/guide.md:5:6 P5-hedge [cut]:"),
        "expected P5-hedge at 5:6 fourth, got: {}",
        item_lines[3]
    );
    assert!(
        item_lines[4].starts_with("- warn docs/guide.md:6:10 P6-dash [state-directly]:"),
        "expected P6-dash at 6:10 fifth, got: {}",
        item_lines[4]
    );
    assert!(
        ctx.contains("more; run `footnote prose-lint check docs/guide.md`"),
        "expected overflow footer: {ctx}"
    );
}

#[test]
fn prose_lint_silences_advise_severity_and_respects_stet() {
    assert_eq!(parse_hook_severity("FAIL"), Some(HookSeverity::Error));
    assert_eq!(parse_hook_severity("error"), Some(HookSeverity::Error));
    assert_eq!(parse_hook_severity("WARN"), Some(HookSeverity::Warn));
    assert_eq!(parse_hook_severity("warning"), Some(HookSeverity::Warn));
    assert_eq!(parse_hook_severity("ADVISE"), None);
    assert_eq!(parse_hook_severity("advise"), None);
    assert_eq!(parse_hook_severity("INFO"), None);

    let mut empty: Vec<HookFinding> = Vec::new();
    assert!(format_findings(&mut empty, Some("docs/a.md"), MAX_FINDINGS, 900).is_none());

    // Exact column check ignores inline code spans that happen to contain the trigger word.
    assert_eq!(
        compute_column(
            "P2-ai-word",
            "",
            "Avoid `leverage` and leverage plain verbs."
        ),
        22
    );

    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    init_git_repo(&repo);

    let doc = repo.join("docs/stet.md");
    fs::write(
        &doc,
        "<!-- stet P2-ai-word: quoting the rule example -->\nWe leverage one loader.\n",
    )
    .unwrap();
    let settings = Settings {
        prose_lint: true,
        resident: false,
        ..Default::default()
    };
    let ev = post_edit(
        &repo,
        Some("s-stet"),
        "Write",
        json!({"file_path": doc.to_string_lossy()}),
    );
    assert!(
        handle(&state, &settings, &ev).unwrap().is_none(),
        "stet-suppressed doc must emit 0 bytes"
    );
}

#[test]
fn prose_lint_against_detects_dropped_facts_via_pre_edit_and_git_head() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    init_git_repo(&repo);

    let before = "# Perf\n\nRun `footnote status` in 8 ms. It does not retry.\n";
    let after = "# Perf\n\nRun the status command quickly. It retries.\n";
    let doc = repo.join("docs/perf.md");
    fs::write(&doc, before).unwrap();
    commit_all(&repo, "init docs");

    // Verify in-memory reconstruction works cleanly on unique Edit chunks.
    let rebuilt = reconstruct_pre_edit(
        after,
        &[(
            "Run `footnote status` in 8 ms. It does not retry.".to_string(),
            Some("Run the status command quickly. It retries.".to_string()),
            false,
        )],
    );
    assert_eq!(rebuilt.as_deref(), Some(before));

    // Write post-edit text to disk.
    fs::write(&doc, after).unwrap();

    // 1. With prose_lint_against = false, clean prose emits 0 bytes even if facts changed.
    let without_against = Settings {
        prose_lint: true,
        prose_lint_against: false,
        resident: false,
        ..Default::default()
    };
    let edit_ev = post_edit(
        &repo,
        Some("s-against-off"),
        "Edit",
        json!({
            "file_path": doc.to_string_lossy(),
            "old_string": "Run `footnote status` in 8 ms. It does not retry.",
            "new_string": "Run the status command quickly. It retries."
        }),
    );
    assert!(
        handle(&state, &without_against, &edit_ev)
            .unwrap()
            .is_none()
    );

    // 2. With prose_lint_against = true on Edit, pre-edit snapshot flags D1/D2/D5 with repo path.
    let with_against = Settings {
        prose_lint: true,
        prose_lint_against: true,
        resident: false,
        ..Default::default()
    };
    let ctx_edit = post_ctx(handle(&state, &with_against, &edit_ev).unwrap());
    assert!(ctx_edit.contains("D1-number"), "{ctx_edit}");
    assert!(ctx_edit.contains("D2-code"), "{ctx_edit}");
    assert!(ctx_edit.contains("D5-negation"), "{ctx_edit}");
    assert!(
        ctx_edit.contains("docs/perf.md:3:"),
        "must report repo-relative path and line:col: {ctx_edit}"
    );
    assert!(
        !ctx_edit.contains("footnote-prose-before-"),
        "must never leak temp snapshot filename: {ctx_edit}"
    );

    // 3. On full Write (no old_string), falls back to git HEAD and still catches dropped facts.
    let write_ev = post_edit(
        &repo,
        Some("s-against-head"),
        "Write",
        json!({"file_path": doc.to_string_lossy(), "content": after}),
    );
    let ctx_write = post_ctx(handle(&state, &with_against, &write_ev).unwrap());
    assert!(ctx_write.contains("D1-number"), "{ctx_write}");
    assert!(ctx_write.contains("D2-code"), "{ctx_write}");
    assert!(ctx_write.contains("D5-negation"), "{ctx_write}");
    assert!(
        !ctx_write.contains("footnote-prose-before-"),
        "must never leak temp snapshot filename: {ctx_write}"
    );
}

#[test]
fn prose_lint_apply_patch_failed_and_antigravity_and_missing_session_id() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);

    fs::write(
        repo.join("src/lib.rs"),
        "// Great question!\npub fn a() {}\n",
    )
    .unwrap();
    fs::write(
        repo.join("docs/notes.md"),
        "# Notes\n\nWe leverage a seamless loader.\n",
    )
    .unwrap();

    let settings = Settings {
        prose_lint: true,
        resident: false,
        ..Default::default()
    };

    // 1. Codex apply_patch touching src/lib.rs and docs/notes.md lints only docs/notes.md,
    // even when session_id is omitted (and creates no unknown.json).
    let patch_ev = post_edit(
        &repo,
        None,
        "apply_patch",
        json!({
            "command": "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n+pub fn a() {}\n*** Update File: docs/notes.md\n@@\n+We leverage a seamless loader.\n*** End Patch\n"
        }),
    );
    let ctx = post_ctx(handle(&state, &settings, &patch_ev).unwrap());
    assert!(ctx.contains("docs/notes.md:3:4 P2-ai-word"), "{ctx}");
    assert!(!ctx.contains("src/lib.rs"), "{ctx}");
    assert!(!state.join("memory-hook/unknown.json").exists());

    // 2. PostToolUseFailure or is_error: true emits None.
    let fail_ev = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "s-fail",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": {"file_path": repo.join("docs/notes.md").to_string_lossy()},
        "error": "old_string not found"
    });
    assert!(handle(&state, &settings, &fail_ev).unwrap().is_none());

    let err_resp_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "s-fail",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": {"file_path": repo.join("docs/notes.md").to_string_lossy()},
        "tool_response": {"is_error": true, "error": "permission denied"}
    });
    assert!(handle(&state, &settings, &err_resp_ev).unwrap().is_none());

    // 3. Antigravity PostToolUse never emits injectSteps and formats to `{}`.
    let agy_ev = json!({
        "hookEventName": "PostToolUse",
        "conversationId": "agy-prose-1",
        "workspaceRoot": repo.to_string_lossy(),
        "toolCall": {
            "name": "edit_file",
            "args": {"Path": repo.join("docs/notes.md").to_string_lossy()}
        }
    });
    let norm = Event::normalize(&agy_ev);
    let out = handle(&state, &settings, &agy_ev).unwrap();
    assert!(out.is_none());
    assert_eq!(format_hook_stdout(&norm, true, out).as_deref(), Some("{}"));
}

#[test]
fn prose_lint_config_toggle_round_trip() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();

    let default_loaded = Settings::load(&state).unwrap();
    assert!(!default_loaded.prose_lint);
    assert!(!default_loaded.prose_lint_against);

    footnote_core::config::set(&state, "memory.prose_lint", "true").unwrap();
    footnote_core::config::set(&state, "memory.prose_lint_against", "true").unwrap();
    let enabled = Settings::load(&state).unwrap();
    assert!(enabled.prose_lint);
    assert!(enabled.prose_lint_against);
}

#[test]
fn prose_lint_latency_overhead_stays_under_budget() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);

    let mut clean_body = String::from("# Architecture Notes\n\n");
    for i in 0..20 {
        clean_body.push_str(&format!(
            "Step {i} opens SQLite.\n\n\
             The reader scans each local row in order and returns the matching fields after closing the handle.\n\n"
        ));
    }
    let clean_doc = repo.join("docs/clean.md");
    fs::write(&clean_doc, &clean_body).unwrap();

    let mut dirty_body = clean_body.clone();
    dirty_body.push_str("We leverage a seamless pipeline in order to unlock value.\n");
    let dirty_doc = repo.join("docs/dirty.md");
    fs::write(&dirty_doc, &dirty_body).unwrap();

    let code_file = repo.join("src/main.rs");
    fs::write(&code_file, "fn main() {}\n").unwrap();

    let settings = Settings {
        prose_lint: true,
        resident: false,
        ..Default::default()
    };

    let measure = |path: &Path, expect_some: bool| -> Vec<u128> {
        // Each call is its own host turn: identical findings repeat only within a turn (#1140).
        let ev_at = |turn: usize| {
            let mut ev = post_edit(
                &repo,
                Some("s-lat"),
                "Edit",
                json!({"file_path": path.to_string_lossy()}),
            );
            ev["turn_id"] = json!(format!("lat-{}-{turn}", path.display()));
            ev
        };
        // Warm up once.
        let warm = handle(&state, &settings, &ev_at(0)).unwrap();
        assert_eq!(warm.is_some(), expect_some);
        let mut samples = Vec::with_capacity(25);
        for turn in 1..=25 {
            let ev = ev_at(turn);
            let start = Instant::now();
            let out = handle(&state, &settings, &ev).unwrap();
            let elapsed_us = start.elapsed().as_micros();
            assert_eq!(out.is_some(), expect_some);
            samples.push(elapsed_us);
        }
        samples.sort_unstable();
        samples
    };

    let code_us = measure(&code_file, false);
    let clean_us = measure(&clean_doc, false);
    let dirty_us = measure(&dirty_doc, true);
    let p50 = |s: &[u128]| s[s.len() / 2];
    let p95 = |s: &[u128]| s[(s.len() * 95 / 100).min(s.len() - 1)];

    eprintln!(
        "prose-lint hook latency (us): non-doc p50={} p95={} | clean-md p50={} p95={} | dirty-md p50={} p95={}",
        p50(&code_us),
        p95(&code_us),
        p50(&clean_us),
        p95(&clean_us),
        p50(&dirty_us),
        p95(&dirty_us)
    );

    // Structural fast-path proof: non-Markdown edits exit before any disk or git I/O.
    let missing_code = post_edit(
        &repo.join("nonexistent-subdir"),
        Some("s-lat"),
        "Edit",
        json!({"file_path": "src/does_not_exist.rs"}),
    );
    assert!(handle(&state, &settings, &missing_code).unwrap().is_none());
}

const DIRTY_DOC: &str = concat!(
    "# Guide\n\n",
    "We leverage the cache.\n",
    "We cache it in order to save time.\n",
    "This could potentially break.\n",
    "It works \u{2014} mostly.\n",
    "  Great question! I hope this helps.\n",
);

fn post_edit_turn(repo: &Path, session: &str, turn: &str, doc: &Path) -> Value {
    let mut ev = post_edit(
        repo,
        Some(session),
        "Write",
        json!({"file_path": doc.to_string_lossy()}),
    );
    ev["turn_id"] = json!(turn);
    ev
}

#[test]
fn prose_lint_shares_the_per_turn_ceiling_with_other_hooks() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    init_git_repo(&repo);
    let settings = Settings {
        prose_lint: true,
        resident: false,
        ..Default::default()
    };

    let mut total = post_ctx(
        handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "s-turn-cap",
                "turn_id": "turn-1",
                "cwd": repo.to_string_lossy(),
                "prompt": "Explain the cache loader"
            }),
        )
        .unwrap(),
    )
    .len();
    let mut per_edit = Vec::new();
    for name in ["a.md", "b.md", "c.md"] {
        let doc = repo.join("docs").join(name);
        fs::write(&doc, DIRTY_DOC).unwrap();
        let ev = post_edit_turn(&repo, "s-turn-cap", "turn-1", &doc);
        let ctx = post_ctx(handle(&state, &settings, &ev).unwrap());
        per_edit.push(ctx.len());
        total += ctx.len();
    }
    assert!(
        per_edit[0] > 0,
        "the first edit must still report findings: {per_edit:?}"
    );
    assert!(
        total <= PROMPT_TURN_BUDGET_BYTES,
        "prompt + 3 prose-lint edits emitted {total}B (> {PROMPT_TURN_BUDGET_BYTES}B turn ceiling): {per_edit:?}"
    );
    let st = load_session(&session_path(&state.join("memory-hook"), "s-turn-cap"));
    assert_eq!(st.turn_emitted_bytes as usize, total);
}

#[test]
fn prose_lint_does_not_repeat_identical_findings_within_a_turn() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    init_git_repo(&repo);
    let settings = Settings {
        prose_lint: true,
        resident: false,
        ..Default::default()
    };
    let doc = repo.join("docs/dup.md");
    fs::write(&doc, DIRTY_DOC).unwrap();

    let first = post_ctx(
        handle(
            &state,
            &settings,
            &post_edit_turn(&repo, "s-dedup", "turn-1", &doc),
        )
        .unwrap(),
    );
    assert!(first.contains("docs/dup.md"), "first edit reports: {first}");
    let second = handle(
        &state,
        &settings,
        &post_edit_turn(&repo, "s-dedup", "turn-1", &doc),
    )
    .unwrap();
    assert!(
        second.is_none(),
        "identical findings on a same-turn re-edit must not repeat: {second:?}"
    );
    let st = load_session(&session_path(&state.join("memory-hook"), "s-dedup"));
    assert_eq!(st.turn_emitted_bytes as usize, first.len());

    // A new turn restores the allowance and reports the still-unfixed findings again.
    let next = post_ctx(
        handle(
            &state,
            &settings,
            &post_edit_turn(&repo, "s-dedup", "turn-2", &doc),
        )
        .unwrap(),
    );
    assert_eq!(next, first);
}

#[test]
fn prose_lint_compute_column_tracks_multibyte_utf8_in_code_and_urls() {
    // Multibyte inline code at start before finding.
    let line_start = "`é` delve here";
    let expected_start = line_start[..line_start.find("delve").unwrap()]
        .chars()
        .count()
        + 1;
    assert_eq!(
        compute_column("P2-ai-word", "replace delve", line_start),
        expected_start
    );

    // Multibyte inline code in middle before em-dash.
    let line_mid = "See `café` — done";
    let expected_mid = line_mid[..line_mid.find('\u{2014}').unwrap()]
        .chars()
        .count()
        + 1;
    assert_eq!(compute_column("P6-dash", "em dash", line_mid), expected_mid);

    // URL with accented UTF-8 characters before finding, plus multibyte inline code at end.
    let line_url = "Read https://example.com/café/résumé to leverage `日本語`";
    let expected_url = line_url[..line_url.find("leverage").unwrap()]
        .chars()
        .count()
        + 1;
    assert_eq!(
        compute_column("P2-ai-word", "replace leverage", line_url),
        expected_url
    );
}
