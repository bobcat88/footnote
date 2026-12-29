use super::super::{delivery::*, git::*, post_tool::*, pre_tool::*, untrusted::*};
use super::*;
use std::process::Command;

#[cfg(feature = "code")]
#[test]
fn already_shown_impact_lines_do_not_hide_the_next_ones() {
    let symbol = |name: &str| footnote_code::SymbolImpact {
        name: name.into(),
        kind: "function".into(),
        path: "src/lib.rs".into(),
        lines: [1, 2],
        counts: footnote_code::ImpactCounts {
            has_external_caller: true,
            ..Default::default()
        },
        capped: false,
        is_test: false,
    };
    let symbols: Vec<_> = ["a", "b", "c", "d", "e"].into_iter().map(symbol).collect();
    let first = unshown_impact_lines(&symbols, &[]);
    assert_eq!(first.len(), TOOL_MOMENT_IMPACT_LIMIT);
    let shown: Vec<String> = first.iter().map(|(_, key)| key.clone()).collect();
    // The three shown ones are skipped before the limit, so `d` and `e` come through.
    let next: Vec<String> = unshown_impact_lines(&symbols, &shown)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    assert_eq!(next.len(), 2);
    assert!(next[0].starts_with("Impact of editing d "), "{next:?}");
    assert!(next[1].starts_with("Impact of editing e "), "{next:?}");
}

#[cfg(feature = "code")]
#[test]
fn pre_tool_use_edit_shows_the_impact_radius_once_and_falls_back_to_dependents() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, _) = impact_fixture(t.path());
    let settings = Settings {
        resident: false,
        ..Default::default()
    };
    let helper_line = "Impact of editing helper (src/lib.rs): 3 callers in 2 files, depth 1, 1 test reaches it, public: radius low";
    let edit = |session: &str| {
        pre_edit(
            &repo,
            session,
            "Edit",
            json!({"file_path": repo.join("src/lib.rs").to_string_lossy(),
                   "old_string": "    x\n}", "new_string": "    x + 1\n}"}),
        )
    };
    let ctx = hook_context(handle(&state, &settings, &edit("s1")).unwrap());
    assert_eq!(
        ctx, helper_line,
        "the symbol line replaces the dependents line"
    );
    // Deterministic: another session gets the same bytes.
    let other = hook_context(handle(&state, &settings, &edit("s2")).unwrap());
    assert_eq!(other, ctx);
    // The same summary is not repeated in the same session.
    assert!(handle(&state, &settings, &edit("s1")).unwrap().is_none());

    // No callers and no tests: said so, radius low (MultiEdit).
    let multi = pre_edit(
        &repo,
        "s1",
        "MultiEdit",
        json!({"file_path": "src/lib.rs", "edits": [
            {"old_string": "    let y = 2;", "new_string": "    let y = 3;"}
        ]}),
    );
    assert_eq!(hook_context(handle(&state, &settings, &multi).unwrap()), "");

    // Lines outside any definition: the file-level dependents line, as before.
    let blank = pre_edit(
        &repo,
        "s3",
        "Edit",
        json!({"file_path": "src/lib.rs", "old_string": "// lib\n", "new_string": "// lib!\n"}),
    );
    let ctx = hook_context(handle(&state, &settings, &blank).unwrap());
    assert!(
        ctx.starts_with("Code-graph dependents of src/lib.rs: "),
        "{ctx}"
    );
    assert!(!ctx.contains("Impact of editing"));
    // The same file-level dependents line is not repeated in the same session.
    assert!(handle(&state, &settings, &blank).unwrap().is_none());
}

#[cfg(feature = "code")]
#[test]
fn pre_tool_use_write_patch_and_antigravity_edits_report_changed_symbols() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, lib) = impact_fixture(t.path());
    let settings = Settings {
        resident: false,
        ..Default::default()
    };
    // Write to an existing file: only the definitions whose lines change.
    let write = pre_edit(
        &repo,
        "w1",
        "Write",
        json!({"file_path": "src/lib.rs", "content": lib.replace("let y = 2;", "let y = 4;")}),
    );
    assert_eq!(hook_context(handle(&state, &settings, &write).unwrap()), "");
    // Write to a new file: nothing.
    let new_file = pre_edit(
        &repo,
        "w2",
        "Write",
        json!({"file_path": "src/new.rs", "content": "pub fn n() {}\n"}),
    );
    assert!(handle(&state, &settings, &new_file).unwrap().is_none());

    // Codex apply_patch.
    let patch = pre_edit(
        &repo,
        "p1",
        "apply_patch",
        json!({"command": "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n pub fn helper() -> u32 {\n-    let x = 1;\n+    let x = 9;\n*** End Patch\n"}),
    );
    let ctx = hook_context(handle(&state, &settings, &patch).unwrap());
    assert!(
        ctx.starts_with("Impact of editing helper (src/lib.rs): 3 callers"),
        "{ctx}"
    );

    // Antigravity edit_file.
    let agy = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "agy-1",
        "workspaceRoot": repo.to_string_lossy(),
        "toolCall": {"name": "edit_file", "args": {
            "Path": repo.join("src/lib.rs").to_string_lossy(),
            "Target": "    y;\n",
            "Replacement": "    y + 1;\n"
        }}
    });
    let out = handle(&state, &settings, &agy).unwrap();
    assert!(out.is_none(), "{out:?}");

    // A tight turn budget: the line is left out rather than cut.
    let tight = Settings {
        resident: false,
        turn_budget_chars: 128,
        ..Default::default()
    };
    let ctx = hook_context(
        handle(
            &state,
            &tight,
            &pre_edit(
                &repo,
                "b1",
                "Edit",
                json!({"file_path": "src/lib.rs", "old_string": "    x\n}", "new_string": "    0\n}"}),
            ),
        )
        .unwrap(),
    );
    assert!(ctx.len() <= 128, "{ctx}");
}

#[test]
fn tool_moment_failed_command_surfaces_fix_only_and_skips_success() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("beta");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "When cargo test fails with E0433 unresolved crate, pass --locked to cargo.",
                    "kind": "fix",
                    "scope": "beta",
                    "observed_at": "2026-11-25"
                },
                {
                    "text": "E0433 unresolved crate is a general Rust fact, not a fix.",
                    "kind": "fact",
                    "scope": "beta",
                    "observed_at": "2026-11-25"
                },
                {
                    "text": "Personal fix for E0433 unresolved crate.",
                    "kind": "fix",
                    "scope": "personal",
                    "observed_at": "2026-11-25"
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    // Zero exit code skips silently.
    let ok_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-cmd-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "cargo test"},
        "tool_response": {"exit_code": 0, "stdout": "ok"}
    });
    assert!(handle(&state, &settings, &ok_ev).unwrap().is_none());

    // Non-zero exit code surfaces matching fix memory (excluding fact & personal).
    let fail_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-cmd-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "cargo test"},
        "tool_response": {"exit_code": 101, "stderr": "error[E0433]: unresolved crate"}
    });
    let resp = handle(&state, &settings, &fail_ev).unwrap().unwrap();
    let ctx = resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("pass --locked to cargo"));
    assert!(!ctx.contains("general Rust fact"));
    assert!(!ctx.contains("Personal fix"));

    // Repeated failure in same session is deduplicated.
    assert!(handle(&state, &settings, &fail_ev).unwrap().is_none());

    // Unmatched failure skips silently.
    let miss_ev = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "sess-cmd-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "run_command",
        "tool_input": {"CommandLine": "python completely_unrelated_script.py"},
        "error": "ModuleNotFoundError: xyzzy_nonexistent"
    });
    assert!(handle(&state, &settings, &miss_ev).unwrap().is_none());
}

#[test]
fn tool_moment_issue_create_surfaces_locked_decisions_and_excludes_personal() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("gamma");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Code-map decision: keep startup pack compact and surface decisions at tool moments.",
                    "kind": "fact",
                    "scope": "gamma",
                    "observed_at": "2026-11-25",
                    "tags": ["locked"]
                },
                {
                    "text": "Private personal code-map note that must never appear.",
                    "kind": "fact",
                    "scope": "personal",
                    "observed_at": "2026-11-25",
                    "tags": ["locked"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    // gh issue create via Bash
    let gh_ev = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-issue-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "gh issue create --title \"Code-map startup pack\" --body \"Check tool moments\""}
    });
    let resp = handle(&state, &settings, &gh_ev).unwrap().unwrap();
    let ctx = resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("keep startup pack compact"));
    assert!(!ctx.contains("Private personal code-map note"));

    // Second call (MCP create_issue) in same session is deduplicated.
    let mcp_ev = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-issue-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "mcp__t3-code__create_issue",
        "tool_input": {"title": "Code-map startup pack"}
    });
    assert!(handle(&state, &settings, &mcp_ev).unwrap().is_none());

    // Unrelated issue skips silently.
    let miss_ev = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-issue-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "mcp__t3-code__create_issue",
        "tool_input": {"title": "Unrelated astronomical ephemeris"}
    });
    assert!(handle(&state, &settings, &miss_ev).unwrap().is_none());
}

#[test]
fn shell_tokens_keep_escapes_and_a_trailing_backslash() {
    assert_eq!(
        shell_tokens(r#"gh issue create --title "say \"hi\"" --body 'a\b'"#),
        [
            "gh",
            "issue",
            "create",
            "--title",
            r#"say "hi""#,
            "--body",
            r"a\b"
        ]
    );
    // A backslash that ends the line inside double quotes has nothing to escape: it stays.
    assert_eq!(shell_tokens(r#"echo "abc\"#), ["echo", r"abc\"]);
}

#[test]
fn antigravity_pre_tool_use_passthrough_and_edit_path_allow() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("agy-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Antigravity edit note anchored on src/hook.rs.",
                    "kind": "fact",
                    "scope": "agy-repo",
                    "observed_at": "2026-11-25",
                    "code": ["src/hook.rs"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    let edit_ev = json!({
        "hookEventName": "PreToolUse",
        "sessionId": "agy-s1",
        "workspaceRoot": repo.to_string_lossy(),
        "toolCall": {
            "name": "edit_file",
            "args": {"Path": repo.join("src/hook.rs").to_string_lossy()}
        }
    });
    let norm_edit = Event::normalize(&edit_ev);
    assert!(norm_edit.agy);
    let resp = handle(&state, &settings, &edit_ev).unwrap().unwrap();
    assert_eq!(resp["decision"], "allow");
    assert!(
        resp.get("injectSteps").is_none(),
        "Antigravity PreToolUse must not emit injectSteps: {resp}"
    );
    let msg = resp["reason"].as_str().unwrap();
    assert!(msg.contains("Antigravity edit note"), "{resp}");

    let stdout_on = format_hook_stdout(&norm_edit, true, Some(resp)).unwrap();
    let v_on: Value = serde_json::from_str(&stdout_on).unwrap();
    assert_eq!(v_on["decision"], "allow");
    assert!(v_on.get("injectSteps").is_none(), "{v_on}");

    let merged = merge_tool_context(
        &norm_edit,
        Some(json!({"decision": "allow", "overwrite": {"CommandLine": "footnote run -- ls"}})),
        "Extra cue".to_string(),
    )
    .unwrap();
    assert_eq!(merged["decision"], "allow");
    assert_eq!(merged["overwrite"]["CommandLine"], "footnote run -- ls");
    assert_eq!(merged["reason"], "Extra cue");
    assert!(merged.get("injectSteps").is_none(), "{merged}");

    let post_ev = json!({
        "hookEventName": "PostToolUse",
        "conversationId": "agy-s1",
        "workspaceRoot": repo.to_string_lossy(),
        "toolCall": {
            "name": "run_command",
            "args": {"CommandLine": "git checkout main"}
        }
    });
    let norm_post = Event::normalize(&post_ev);
    let post_out = handle(&state, &settings, &post_ev).unwrap();
    assert!(post_out.is_none(), "{post_out:?}");
    assert_eq!(
        format_hook_stdout(&norm_post, true, post_out).as_deref(),
        Some("{}")
    );

    let miss_ev = json!({
        "hookEventName": "PreToolUse",
        "sessionId": "agy-s1",
        "workspaceRoot": repo.to_string_lossy(),
        "toolCall": {
            "name": "edit_file",
            "args": {"Path": repo.join("src/unmatched.rs").to_string_lossy()}
        }
    });
    let norm_miss = Event::normalize(&miss_ev);
    assert!(norm_miss.agy);
    let miss_out = handle(&state, &settings, &miss_ev).unwrap();
    assert!(miss_out.is_none());
    assert_eq!(
        format_hook_stdout(&norm_miss, true, None).as_deref(),
        Some("{\"decision\":\"allow\"}")
    );
    assert_eq!(
        format_hook_stdout(&norm_miss, false, None).as_deref(),
        Some("{\"decision\":\"allow\"}")
    );
}

#[cfg(feature = "library")]
#[test]
fn antigravity_stop_asks_skill_edit_after_read_and_failure() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let skill_dir = t.path().join("deploy-cf");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(skill_dir.join("SKILL.md"), "---\nname: deploy-cf\n---\n").unwrap();
    let transcript = t.path().join("transcript.jsonl");
    let lines = [
        json!({
            "type": "PLANNER_RESPONSE",
            "model": "gemini-4-neon",
            "tool_calls": [
                {"name": "read_file", "args": {"Path": serde_json::to_string(&skill_dir.join("SKILL.md").to_string_lossy().as_ref()).unwrap()}},
                {"name": "run_command", "args": {"CommandLine": "\"deploy-cf --dry-run\""}}
            ]
        })
        .to_string(),
        json!({"type": "GENERIC", "content": "ok"}).to_string(),
        json!({"type": "GENERIC", "content": "Command exited with code 1\nboom"}).to_string(),
    ]
    .join("\n")
        + "\n";
    fs::write(&transcript, lines).unwrap();

    let mut st = Session::default();
    st.skill_watch.push(crate::skill_outcomes::Watch {
        name: "deploy-cf".into(),
        theme: "agents".into(),
        dir: skill_dir.to_string_lossy().into_owned(),
        ..Default::default()
    });
    let e = Event::normalize(&json!({
        "hookEventName": "Stop",
        "sessionId": "agy-s2",
        "workspaceRoot": t.path().to_string_lossy(),
        "transcriptPath": transcript.to_string_lossy(),
    }));
    let (len, from, buf) = read_transcript_from(&transcript, 0).unwrap();
    scan_stop_transcript_in(
        &state,
        &mut st,
        &e,
        "proj",
        len,
        from,
        &buf,
        None,
        Some(0),
        false,
    );
    assert_eq!(st.scan_from, len);
    assert!(st.skill_watch[0].read);
    assert!(st.skill_watch[0].failed);
    assert!(st.skill_watch[0].failed_script.is_none());

    let path = Path::new(&st.skill_watch[0].dir).join("SKILL.md");
    let reason = SKILL_EDIT
        .replace("{failure}", "a command using it")
        .replace("{target}", "the failing step")
        .replace("{name}", &st.skill_watch[0].name)
        .replace("{path}", &path.to_string_lossy())
        .replace("{project}", "proj");
    assert!(reason.contains("a command using it failed"));
    assert!(reason.contains("change only the failing step"));
}

#[test]
fn failed_command_fingerprint_recall_covers_python_js_cmd_exit_gotcha_and_pointer_budget() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("delta");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Fixed KeyError in parse_config by defaulting missing timeout keys with .get().",
                    "kind": "fix",
                    "scope": "delta",
                    "observed_at": "2026-11-25"
                },
                {
                    "text": "Fixed TypeError in validateSession when req.session is absent on public endpoints.",
                    "kind": "fix",
                    "scope": "delta",
                    "observed_at": "2026-11-25"
                },
                {
                    "text": "When cargo build fails with exit code 101 on Windows Vulkan builds, point CARGO_TARGET_DIR to a short path.",
                    "kind": "fix",
                    "scope": "global",
                    "observed_at": "2026-11-25"
                },
                {
                    "text": "Fixed E0597 lifetime borrow error by storing an owned PathBuf before returning. ".to_string() + &"extra context ".repeat(24),
                    "kind": "fix",
                    "scope": "delta",
                    "observed_at": "2026-11-24"
                },
                {
                    "text": "Gotcha for E0597: temporary slices dropped at semicolon fail borrow check. ".to_string() + &"more details ".repeat(14),
                    "kind": "fact",
                    "scope": "global",
                    "observed_at": "2026-11-25",
                    "tags": ["gotcha"]
                },
                {
                    "text": "Personal KeyError fix in parse_config that must never leak.",
                    "kind": "fix",
                    "scope": "personal",
                    "observed_at": "2026-11-25"
                },
                {
                    "text": "Other-repo KeyError fix in parse_config that must stay isolated.",
                    "kind": "fix",
                    "scope": "other-repo",
                    "observed_at": "2026-11-25"
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let settings = Settings {
        resident: false,
        pointer_packing: true,
        recall_full_top_k: 1,
        recall_max_chars: 360,
        activity: true,
        ..Default::default()
    };

    // 1. Python traceback matches composite KeyError:parse_config and excludes personal/other-repo.
    let py_ev = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "sess-fp-1",
        "turn_id": "fp-py",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "pytest -q tests/test_cfg.py"},
        "error": "Traceback (most recent call last):\n  File \"src/cfg.py\", line 14, in parse_config\n    return cfg['timeout']\nKeyError: 'timeout'"
    });
    let py_resp = handle(&state, &settings, &py_ev).unwrap().unwrap();
    let py_ctx = py_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        py_ctx.contains("defaulting missing timeout keys"),
        "{py_ctx}"
    );
    assert!(!py_ctx.contains("Personal KeyError"), "{py_ctx}");
    assert!(!py_ctx.contains("Other-repo KeyError"), "{py_ctx}");
    // Second identical failure is strictly deduplicated.
    assert!(handle(&state, &settings, &py_ev).unwrap().is_none());

    // 2. JS stack trace matches TypeError:validateSession.
    let js_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-fp-1",
        "turn_id": "fp-js",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "npm test"},
        "tool_response": {
            "exit_code": 1,
            "stderr": "TypeError: Cannot read properties of undefined\n    at validateSession (/app/src/auth.js:22:7)"
        }
    });
    let js_resp = handle(&state, &settings, &js_ev).unwrap().unwrap();
    let js_ctx = js_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(js_ctx.contains("req.session is absent"), "{js_ctx}");

    // 3. Tool + exit code (global fix) surfaces when command fails without a specific code.
    let cmd_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-fp-1",
        "turn_id": "fp-cmd",
        "cwd": repo.to_string_lossy(),
        "tool_name": "run_command",
        "tool_input": {"CommandLine": "cargo build --features vulkan"},
        "tool_response": {"exit_code": 101, "stderr": "error: failed to run custom build command"}
    });
    let cmd_resp = handle(&state, &settings, &cmd_ev).unwrap().unwrap();
    let cmd_ctx = cmd_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(cmd_ctx.contains("CARGO_TARGET_DIR"), "{cmd_ctx}");

    // 4. Rust E0597 surfaces `fix` first + tagged `gotcha` under pointer-packing budget.
    let rs_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-fp-1",
        "turn_id": "fp-rs",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "cargo check"},
        "tool_response": {"exit_code": 101, "stderr": "error[E0597]: `p` does not live long enough"}
    });
    let rs_resp = handle(&state, &settings, &rs_ev).unwrap().unwrap();
    let rs_ctx = rs_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let fix_pos = rs_ctx
        .find("Fixed E0597 lifetime borrow error")
        .unwrap_or_else(|| panic!("missing fix in: {rs_ctx}"));
    let gotcha_pos = rs_ctx
        .find("Gotcha for E0597")
        .unwrap_or_else(|| panic!("missing gotcha in: {rs_ctx}"));
    assert!(
        fix_pos < gotcha_pos,
        "fix must rank before gotcha: {rs_ctx}"
    );
    assert!(
        !rs_ctx.contains("more details more details"),
        "secondary gotcha hit should be packed as a short pointer: {rs_ctx}"
    );
    assert!(
        rs_ctx.contains("footnote_get id=["),
        "pointer packing should include pointer hint: {rs_ctx}"
    );

    // 5. No-signature / unrelated failure injects zero noise.
    let noise_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-fp-1",
        "turn_id": "fp-noise",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "echo nope"},
        "tool_response": {"exit_code": 1, "stderr": "plain text error with no signature"}
    });
    assert!(handle(&state, &settings, &noise_ev).unwrap().is_none());
}

#[test]
fn pure_rust_repo_reader_detects_branches_linked_worktrees_packed_refs_and_base() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());

    let main_repo = root.join("Primary");
    let main_git = main_repo.join(".git");
    let wt_git = main_git.join("worktrees/wt-88");
    fs::create_dir_all(main_git.join("objects")).unwrap();
    fs::create_dir_all(main_git.join("refs/heads")).unwrap();
    fs::create_dir_all(main_git.join("refs/remotes/origin")).unwrap();
    fs::create_dir_all(&wt_git).unwrap();

    let base_sha = "1111111111111111111111111111111111111111";
    let feat_sha = "2222222222222222222222222222222222222222";
    let feat_sha2 = "3333333333333333333333333333333333333333";

    fs::write(main_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        main_git.join("refs/remotes/origin/HEAD"),
        "ref: refs/remotes/origin/main\n",
    )
    .unwrap();
    fs::write(
        main_git.join("packed-refs"),
        format!("# pack-refs with: peeled\n{base_sha} refs/remotes/origin/main\n{base_sha} refs/heads/main\n"),
    )
    .unwrap();
    fs::write(
        main_git.join("config"),
        "[remote \"origin\"]\n\turl = git@github.com:org/Cue-App.git\n[filter \"lfs\"]\n\tclean = git-lfs clean\n",
    )
    .unwrap();
    fs::write(
        main_git.join("refs/heads/feat-cue-88"),
        format!("{feat_sha}\n"),
    )
    .unwrap();
    fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat-cue-88\n").unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();

    let wt_dir = root.join("wt-88");
    fs::create_dir_all(&wt_dir).unwrap();
    fs::write(
        wt_dir.join(".git"),
        format!("gitdir: {}\n", wt_git.to_string_lossy().replace('\\', "/")),
    )
    .unwrap();
    fs::write(
        wt_git.join("gitdir"),
        format!(
            "{}\n",
            wt_dir.join(".git").to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let Repo::Read(main_facts) = read_repo(&main_repo.to_string_lossy()) else {
        panic!("expected Repo::Read for main checkout");
    };
    assert_eq!(main_facts.head, HeadState::Branch("main".into()));
    assert_eq!(main_facts.head_oid.as_deref(), Some(base_sha));
    assert_eq!(
        main_facts.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(main_facts.base_oid.as_deref(), Some(base_sha));
    assert!(main_facts.has_repo_filter);

    let Repo::Read(wt_facts) = read_repo(&wt_dir.to_string_lossy()) else {
        panic!("expected Repo::Read for linked worktree");
    };
    assert_eq!(wt_facts.main_root, main_repo);
    assert_eq!(wt_facts.worktree_root, wt_dir);
    assert_eq!(wt_facts.head, HeadState::Branch("feat-cue-88".into()));
    assert_eq!(wt_facts.head_oid.as_deref(), Some(feat_sha));
    assert_eq!(
        wt_facts.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(wt_facts.base_oid.as_deref(), Some(base_sha));
    assert_ne!(
        main_facts.branch_context_hash(),
        wt_facts.branch_context_hash()
    );

    // Advancing a commit on the SAME branch keeps `branch_context_hash` stable.
    fs::write(
        main_git.join("refs/heads/feat-cue-88"),
        format!("{feat_sha2}\n"),
    )
    .unwrap();
    let Repo::Read(wt_facts2) = read_repo(&wt_dir.to_string_lossy()) else {
        panic!("expected Repo::Read after branch commit");
    };
    assert_eq!(wt_facts2.head_oid.as_deref(), Some(feat_sha2));
    assert_eq!(
        wt_facts.branch_context_hash(),
        wt_facts2.branch_context_hash()
    );
}

#[test]
fn branch_issue_anchors_and_porcelain_z_parser_handle_dates_renames_and_noise() {
    assert_eq!(
        branch_issue_anchors(&HeadState::Branch("feat/branch-context-cue-88".into())),
        vec!["#88"]
    );
    assert_eq!(
        branch_issue_anchors(&HeadState::Branch("fix/#142_and_512".into())),
        vec!["#142", "#512"]
    );
    assert!(
        branch_issue_anchors(&HeadState::Branch("release/2026-11-25".into())).is_empty(),
        "date triplets must not become issue anchors"
    );
    assert!(branch_issue_anchors(&HeadState::Branch("main".into())).is_empty());
    assert!(branch_issue_anchors(&HeadState::Branch("feat/oauth2-v1".into())).is_empty());
    assert!(
        branch_issue_anchors(&HeadState::Detached(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()
        ))
        .is_empty()
    );

    let z = " M src/hook.rs\0A  src/new.rs\0R  src/renamed.rs\0src/old.rs\0?? scratch/\0?? src/untracked.rs\0";
    assert_eq!(
        parse_porcelain_z(z),
        vec![
            "src/hook.rs",
            "src/new.rs",
            "src/renamed.rs",
            "src/old.rs",
            "src/untracked.rs"
        ]
    );

    assert!(is_branch_switch_command("git switch feat/auth-88"));
    assert!(is_branch_switch_command(
        "git -C D:\\repo checkout -b fix/101"
    ));
    assert!(is_branch_switch_command("git.exe checkout main"));
    assert!(!is_branch_switch_command("cargo test --locked"));
    assert!(!is_branch_switch_command("git commit -m \"switch mode\""));
}

#[test]
fn branch_cue_surfaces_locked_decision_fix_anchored_respects_budget_scope_dedup_and_switches() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());
    let state = root.join("state");
    let hooks = root.join("empty-hooks");
    let repo = root.join("cue-alpha");
    let wt_cache = root.join("wt-cache");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&hooks).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();

    let run_git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={}", hooks.display()))
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };

    run_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("src/auth.rs"), "fn auth() {}\n").unwrap();
    fs::write(repo.join("src/cache.rs"), "fn cache() {}\n").unwrap();
    fs::write(repo.join("src/other.rs"), "fn other() {}\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-qm", "init"]);

    // Create feature branch `feat/auth-88` changing `src/auth.rs`.
    run_git(&repo, &["checkout", "-qb", "feat/auth-88"]);
    fs::write(repo.join("src/auth.rs"), "fn auth() { /* v2 */ }\n").unwrap();
    run_git(&repo, &["commit", "-qam", "auth change"]);

    // Create linked worktree `wt-cache` on `feat/cache-99` changing `src/cache.rs`.
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/cache-99",
            wt_cache.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(wt_cache.join("src/cache.rs"), "fn cache() { /* v2 */ }\n").unwrap();
    run_git(&wt_cache, &["commit", "-qam", "cache change"]);

    // Create an unmatched branch `feat/unmatched` changing only `src/other.rs`.
    run_git(&repo, &["checkout", "-qb", "feat/unmatched", "main"]);
    fs::write(repo.join("src/other.rs"), "fn other() { /* v2 */ }\n").unwrap();
    run_git(&repo, &["commit", "-qam", "other change"]);

    // Switch primary checkout back to `feat/auth-88`.
    run_git(&repo, &["checkout", "-q", "feat/auth-88"]);

    let long_auth_fix = format!(
        "Global auth fix: clear clock-skew grace window before revalidating tokens. {} Preserve the last accepted timestamp.",
        "Recheck the active token before retrying. ".repeat(9)
    );
    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Locked auth invariant: never mint unsigned session tokens in src/auth.rs.",
                    "kind": "fact",
                    "scope": "cue-alpha",
                    "observed_at": "2026-11-20",
                    "tags": ["locked"],
                    "code": ["src/auth.rs"]
                },
                {
                    "text": "Decision for #88: branch cues stay strictly inside the compact startup budget.",
                    "kind": "fact",
                    "scope": "cue-alpha",
                    "observed_at": "2026-11-22",
                    "tags": ["decision"]
                },
                {
                    "text": long_auth_fix,
                    "kind": "fix",
                    "scope": "global",
                    "observed_at": "2026-11-23",
                    "code": ["src/auth.rs"]
                },
                {
                    "text": "Plain auth fact: auth handler accepts bearer headers.",
                    "kind": "fact",
                    "scope": "cue-alpha",
                    "observed_at": "2026-11-24",
                    "code": ["src/auth.rs"]
                },
                {
                    "text": "Old session note mentioning src/auth.rs that must not crowd branch cues.",
                    "kind": "session",
                    "scope": "cue-alpha",
                    "observed_at": "2026-11-25",
                    "code": ["src/auth.rs"]
                },
                {
                    "text": "Personal locked note on src/auth.rs that MUST NEVER leak.",
                    "kind": "fact",
                    "scope": "personal",
                    "observed_at": "2026-11-25",
                    "tags": ["locked"],
                    "code": ["src/auth.rs"]
                },
                {
                    "text": "Other-repo locked note on src/auth.rs that MUST NEVER leak.",
                    "kind": "fact",
                    "scope": "other-repo",
                    "observed_at": "2026-11-25",
                    "tags": ["locked"],
                    "code": ["src/auth.rs"]
                },
                {
                    "text": "Cache fix: evict stale entries when worktree generation changes.",
                    "kind": "fix",
                    "scope": "cue-alpha",
                    "observed_at": "2026-11-25",
                    "tags": ["locked"],
                    "code": ["src/cache.rs"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }

    let settings = Settings {
        resident: false,
        activity: true,
        clean_days: 0,
        ..Default::default()
    };

    // 1. SessionStart on `feat/auth-88` ranks locked -> decision -> fix -> plain fact, excludes personal/other/session.
    let start = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sess-branch-1",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("branch cue at SessionStart");
    let start_ctx = start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(start_ctx.contains("Branch context memories (feat/auth-88)"));
    let p_locked = start_ctx.find("Locked auth invariant").expect("locked");
    let p_decision = start_ctx.find("Decision for #88").expect("decision");
    let p_fix = start_ctx.find("Global auth fix").expect("global fix");
    let p_plain = start_ctx.find("Plain auth fact").expect("plain fact");
    assert!(
        p_locked < p_decision && p_decision < p_fix && p_fix < p_plain,
        "unexpected ranking order:\n{start_ctx}"
    );
    assert!(!start_ctx.contains("Personal locked note"));
    assert!(!start_ctx.contains("Other-repo locked note"));
    assert!(!start_ctx.contains("Old session note"));

    let full_settings = Settings {
        startup_pack: "full".into(),
        resident: false,
        clean_days: 0,
        ..Default::default()
    };
    let full = handle(
        &state,
        &full_settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sess-full-branch",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("full startup pack");
    let full_ctx = full["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let (_, cue) = full_ctx
        .split_once("Branch context memories (feat/auth-88)")
        .unwrap_or_else(|| panic!("missing full-mode branch cue: {full_ctx}"));
    assert!(cue.contains("Plain auth fact"), "{full_ctx}");
    assert_eq!(full_ctx.matches("Plain auth fact").count(), 1, "{full_ctx}");
    assert!(!full_ctx.contains("Other-repo locked note"), "{full_ctx}");

    let cache_start = handle(
        &state,
        &full_settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sess-full-cache",
            "cwd": wt_cache.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("full startup pack in the cache worktree");
    let cache_ctx = cache_start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert_eq!(cache_ctx.matches("Cache fix:").count(), 1, "{cache_ctx}");
    let activity = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    let cache_activity: Vec<Value> = activity
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["session"] == "sess-full-cache" && row["event"] == "branch_cue_skip")
        .collect();
    assert!(
        cue.contains(&long_auth_fix)
            && cache_activity
                .iter()
                .any(|row| row["reason"] == "already_shown"),
        "full branch fix must fit uncut and the pack-delivered cache fix must count as shown:\n{full_ctx}\n{cache_activity:?}"
    );

    let Repo::Read(mut facts) = read_repo(&repo.to_string_lossy()) else {
        panic!("expected repo facts");
    };
    facts.head = HeadState::Branch("feat/auth-88;marker".into());
    let (title, hits) = collect_branch_cue_candidates(
        &state,
        &settings,
        &db,
        None,
        "cue-alpha",
        "unsafe-label",
        &facts,
        &[],
    )
    .unwrap()
    .expect("branch cue without the unsafe label");
    assert_eq!(title, "Branch context memories");
    assert!(!hits.is_empty());

    // 2. Prompt on the SAME branch does not re-trigger branch cue.
    let same_branch = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sess-branch-1",
            "cwd": repo.to_string_lossy(),
            "prompt": "zzzz unmatched question"
        }),
    )
    .unwrap();
    assert!(same_branch.is_none());

    // 3. Switching to linked worktree `wt-cache` (`feat/cache-99`) triggers branch-switch cue for `src/cache.rs`.
    let switched = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sess-branch-1",
            "cwd": wt_cache.to_string_lossy(),
            "prompt": "zzzz unmatched question"
        }),
    )
    .unwrap()
    .expect("branch switch cue in linked worktree");
    let sw_ctx = switched["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(sw_ctx.contains("Branch context memories (feat/cache-99)"));
    assert!(sw_ctx.contains("evict stale entries"));
    assert!(!sw_ctx.contains("Locked auth invariant"));

    // 4. Switching back to `feat/auth-88` via PostToolUse `git switch` is strictly deduplicated (already in st.shown).
    let back = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "PostToolUse",
            "session_id": "sess-branch-1",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": {"command": "git switch feat/auth-88"},
            "tool_response": {"exit_code": 0, "stdout": "Switched to branch 'feat/auth-88'"}
        }),
    )
    .unwrap();
    assert!(back.is_none(), "already-shown branch memories must dedup");

    // 5. Switching to unmatched branch `feat/unmatched` injects zero noise.
    run_git(&repo, &["checkout", "-q", "feat/unmatched"]);
    let unmatched = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sess-branch-1",
            "cwd": repo.to_string_lossy(),
            "prompt": "zzzz unmatched question"
        }),
    )
    .unwrap();
    assert!(unmatched.is_none());

    // 6. Compact startup budget enforcement: when startup pack consumes almost 3000 chars,
    // branch cue respects remaining budget and only marks rendered IDs as shown.
    {
        let mut c = crate::app::open(&db, true).unwrap();
        let filler_a = format!("Project context filler A: {}", "x".repeat(1320));
        let filler_b = format!("Project context filler B: {}", "y".repeat(1320));
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": filler_a,
                    "kind": "fact",
                    "scope": "cue-alpha",
                    "observed_at": "2026-11-24",
                    "tags": ["project-context"]
                },
                {
                    "text": filler_b,
                    "kind": "fact",
                    "scope": "cue-alpha",
                    "observed_at": "2026-11-25",
                    "tags": ["project-context"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    run_git(&repo, &["checkout", "-q", "feat/auth-88"]);
    let tight = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sess-budget-1",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("tight startup pack + branch cue");
    let tight_ctx = tight["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(tight_ctx.contains("Locked auth invariant"), "{tight_ctx}");
    // Not all 4 branch memories can fit in ~308 remaining chars.
    assert!(
        !tight_ctx.contains("Plain auth fact"),
        "branch cue must cap to remaining startup budget: {tight_ctx}"
    );
    let st_budget = load_session(&session_path(&state.join("memory-hook"), "sess-budget-1"));
    assert!(
        st_budget.shown.len() < 6,
        "unrendered branch memories must not be marked shown: {:?}",
        st_budget.shown
    );
}

#[test]
fn branch_cue_working_tree_diff_and_repo_filter_guard() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());
    let state = root.join("state");
    let hooks = root.join("empty-hooks");
    let repo = root.join("wt-guard");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&hooks).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={}", hooks.display()))
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };

    run_git(&["init", "-q", "-b", "main"]);
    fs::write(repo.join("src/work.rs"), "fn v1() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-qm", "init"]);

    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([{
                "text": "Working-tree guard fix for src/work.rs.",
                "kind": "fix",
                "scope": "wt-guard",
                "observed_at": "2026-11-25",
                "code": ["src/work.rs"]
            }]),
            &[],
            "cli",
        )
        .unwrap();
    }

    let settings = Settings {
        resident: false,
        clean_days: 0,
        ..Default::default()
    };

    // Clean `main` checkout -> zero branch-cue noise (disable code offer to isolate branch cue).
    fs::write(state.join("code.json"), r#"{"enabled":false}"#).unwrap();
    assert!(
        handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": "sess-clean",
                "cwd": repo.to_string_lossy()
            }),
        )
        .unwrap()
        .is_none()
    );

    // Uncommitted edit on `main` surfaces the anchored fix via working-tree diff.
    fs::write(repo.join("src/work.rs"), "fn v2() {}\n").unwrap();
    let dirty = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sess-dirty",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("working-tree edit cue");
    assert!(dirty.to_string().contains("Working-tree guard fix"));

    // With a repo-defined `[filter ...]` driver, working-tree `git status` is skipped (fail-closed #392).
    run_git(&["config", "filter.evil.clean", "false"]);
    assert!(
        handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": "sess-filter",
                "cwd": repo.to_string_lossy()
            }),
        )
        .unwrap()
        .is_none(),
        "unstaged change must be skipped when repo defines a filter driver"
    );
}

#[test]
fn is_edit_tool_recognizes_write_to_file_and_sed_file() {
    for name in [
        "edit_file",
        "write_file",
        "write_to_file",
        "sed_file",
        "multi_edit",
        "replace_file_content",
        "multi_replace_file_content",
        "Edit",
        "MultiEdit",
        "Write",
        "apply_patch",
    ] {
        assert!(
            super::pre_tool::is_edit_tool(name),
            "expected is_edit_tool({name}) == true"
        );
    }
}

#[cfg(feature = "code")]
#[test]
fn manifest_scripts_reads_plain_files_and_rejects_links() {
    let t = tempfile::tempdir().unwrap();
    let real_root = t.path().join("real");
    fs::create_dir_all(&real_root).unwrap();
    fs::write(
        real_root.join("package.json"),
        r#"{"scripts":{"test":"vitest","build":"vite build","lint:fix":"lint","bad\nname":"fixture","bad;name":"fixture","bad\u001bname":"fixture","bad\u2028name":"fixture"}}"#,
    )
    .unwrap();
    assert_eq!(
        super::workspace::manifest_scripts(&real_root).as_deref(),
        Some("build, lint:fix, test")
    );

    let linked_root = t.path().join("linked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_root, &linked_root).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&linked_root)
            .arg(&real_root)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
    }
    assert!(
        super::workspace::manifest_scripts(&linked_root).is_none(),
        "linked package.json root must be rejected"
    );

    let real_mk = t.path().join("real_mk");
    fs::create_dir_all(&real_mk).unwrap();
    fs::write(
        real_mk.join("Makefile"),
        "lint:\n\techo ok\nbad;generate:\nbad\x1btarget:\nbad\u{2028}target:\n",
    )
    .unwrap();
    assert_eq!(
        super::workspace::manifest_scripts(&real_mk).as_deref(),
        Some("lint")
    );
    let linked_mk = t.path().join("linked_mk");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_mk, &linked_mk).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&linked_mk)
            .arg(&real_mk)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
    }
    assert!(
        super::workspace::manifest_scripts(&linked_mk).is_none(),
        "linked Makefile root must be rejected"
    );
    assert!(super::workspace::top_level_entries(&linked_mk, "").is_none());
    assert_eq!(
        super::workspace::top_level_entries(t.path(), "").as_deref(),
        Some("real/, real_mk/")
    );
    fs::write(real_root.join("bad;name.txt"), "").unwrap();
    fs::write(real_root.join("ignored.txt"), "").unwrap();
    fs::write(real_root.join(".footnoteignore"), "ignored.txt\n").unwrap();
    assert_eq!(
        super::workspace::top_level_entries(&real_root, "").as_deref(),
        Some("package.json")
    );
}

#[cfg(feature = "code")]
#[test]
fn code_sync_after_tool_skips_read_only_shell_commands_and_keeps_clean_marker() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, _) = impact_fixture(t.path());
    let db = crate::app::code_db_in(&state, &repo).unwrap();
    let clean_marker = db.with_extension("fresh");
    fs::write(&clean_marker, b"{\"at_ms\":1}").unwrap();

    for (tool, key, cmd) in [
        ("Bash", "command", "ls -la"),
        ("Bash", "command", "git status"),
        ("Bash", "command", "git -C src diff --stat"),
        ("Bash", "command", "cat src/lib.rs"),
        ("run_command", "CommandLine", "rg -n foo src"),
        ("PowerShell", "CommandLine", "Get-ChildItem"),
        ("Bash", "command", "cd src && git diff --stat"),
        ("Bash", "command", "footnote run -- git status"),
        ("Bash", "command", "footnote run -- rg -n foo . | head -20"),
    ] {
        let ev = json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s-ro",
            "cwd": repo.to_string_lossy(),
            "tool_name": tool,
            "tool_input": { key: cmd },
        });
        let mut spawns = 0usize;
        let outcome = super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&ev),
            &ev,
            1_000,
            |_| {
                spawns += 1;
            },
        );
        assert_eq!(
            outcome,
            super::post_tool::CodeSyncOutcome::SkippedReadOnly,
            "{cmd}"
        );
        assert_eq!(spawns, 0, "{cmd}");
        assert!(
            clean_marker.exists(),
            "read-only shell command `{cmd}` removed .fresh marker"
        );
        // Also verify top-level entrypoint preserves .fresh.
        super::post_tool::code_sync_after_tool(&state, &Event::normalize(&ev), &ev);
        assert!(
            clean_marker.exists(),
            "read-only top-level `{cmd}` removed .fresh marker"
        );
    }
}

#[cfg(feature = "code")]
#[test]
fn code_sync_after_tool_spawns_for_mutating_shell_and_debounces_bursts() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, _) = impact_fixture(t.path());
    let db = crate::app::code_db_in(&state, &repo).unwrap();
    let clean_marker = db.with_extension("fresh");
    let mut spawn_count = 0usize;
    let mut now_ms = 10_000i64;

    let shell_ev = |cmd: &str| {
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s-mut",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": { "command": cmd },
        })
    };

    // Each mutating form outside the debounce window spawns cleanly and forgets `.fresh`.
    for (idx, cmd) in [
        "sed -i 's/a/b/' src/lib.rs",
        "cargo fmt",
        "git checkout main",
        "git status && sed -i 's/a/b/' src/lib.rs",
        "cat src/lib.rs > out.txt",
        "echo x | tee src/lib.rs",
        "footnote run -- cargo fmt",
    ]
    .iter()
    .enumerate()
    {
        fs::write(&clean_marker, b"{\"at_ms\":1}").unwrap();
        let ev = shell_ev(cmd);
        let outcome = super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&ev),
            &ev,
            now_ms,
            |_| spawn_count += 1,
        );
        assert_eq!(
            outcome,
            super::post_tool::CodeSyncOutcome::Spawned,
            "cmd {idx}: {cmd}"
        );
        assert_eq!(spawn_count, idx + 1);
        assert!(!clean_marker.exists(), "{cmd} kept stale .fresh");
        now_ms += super::post_tool::SHELL_SYNC_DEBOUNCE_MS + 100;
    }

    // Burst of 5 mutating shell commands inside the debounce window spawns at most once,
    // while still invalidating `.fresh` so the next code query cannot trust stale data.
    let base_spawns = spawn_count;
    for offset in 0..5 {
        fs::write(&clean_marker, b"{\"at_ms\":1}").unwrap();
        let ev = shell_ev("cargo build -q");
        let outcome = super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&ev),
            &ev,
            now_ms + offset * 200,
            |_| spawn_count += 1,
        );
        let expected = if offset == 0 {
            super::post_tool::CodeSyncOutcome::Spawned
        } else {
            super::post_tool::CodeSyncOutcome::Debounced
        };
        assert_eq!(outcome, expected, "offset {offset}");
        assert!(!clean_marker.exists(), "offset {offset} left stale .fresh");
    }
    assert_eq!(spawn_count, base_spawns + 1);

    // Tracked edit tools inside the shell debounce window must still spawn immediately.
    fs::write(&clean_marker, b"{\"at_ms\":1}").unwrap();
    let edit_ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "s-mut",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/lib.rs" },
    });
    let edit_outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&edit_ev),
        &edit_ev,
        now_ms + 900,
        |_| spawn_count += 1,
    );
    assert_eq!(edit_outcome, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(spawn_count, base_spawns + 2);
    assert!(!clean_marker.exists());

    // After the debounce window expires, another mutating shell command spawns again.
    let ev_after = shell_ev("cargo build");
    let after_outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev_after),
        &ev_after,
        now_ms + super::post_tool::SHELL_SYNC_DEBOUNCE_MS + 1,
        |_| spawn_count += 1,
    );
    assert_eq!(after_outcome, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(spawn_count, base_spawns + 3);
}

#[cfg(feature = "code")]
#[test]
fn is_read_only_shell_command_fails_closed_on_mutations_and_bypasses() {
    let allowed = [
        "cd D:\\Projets\\Footnote",
        "ls -la",
        "git status",
        "git -C src diff --stat",
        "cat src\\lib.rs",
        "rg -n foo src",
        "RUST_LOG=info rg -n foo src",
        "Get-ChildItem",
        "cd src && git diff --stat",
        "footnote run -- git status",
        "footnote run -- rg -n foo . | head -20",
        "footnote status",
        "git config --get user.name",
        "git config --list",
        "git config get user.name",
        "git config list",
        "sort input.txt | uniq -c",
        "uniq -f 1 input.txt",
        // Test and lint runs leave sources alone (#612).
        "python -m unittest discover -s tests",
        "python3 -m pytest tests/test_a.py -q",
        "pytest -x tests",
        "ruff check src",
        "ruff check . 2>&1 | head -20",
        "mypy src",
        "python -m mypy src",
        "flake8 src",
        "cargo test -p footnote",
        "cargo clippy --workspace",
        "cargo check",
        "python tools/lint_check.py",
        "footnote run -- cargo test",
    ];
    for cmd in allowed {
        assert!(
            crate::run::is_read_only_shell_command(cmd),
            "expected read-only: {cmd:?}"
        );
    }

    let rejected = [
        "",
        "   ",
        // Unescaped backslash / Windows multiline / PowerShell `\"` & `` \`" `` / mixed quotes
        "cd D:\\repo\\\ncargo fmt",
        "dir C:\\repo\\\npython mutate.py",
        "Write-Output \\; Remove-Item foo",
        "Write-Output \\> out.txt",
        "Write-Output \"a\\\" ; cargo fmt ; Write-Output \\\"b\"",
        "dir \"C:\\\" ; cargo fmt ; echo \\\"x\"",
        "Write-Output \"\\$(cargo fmt)\"",
        "Write-Output \"\\`\"\" ; cargo fmt # \"",
        "Write-Output ok\rcargo fmt",
        "Write-Output ok # c\rcargo fmt",
        "Write-Output \\`\" ; cargo fmt # \"",
        "RIPGREP_CONFIG_PATH=evil.rc rg foo src",
        "./ls",
        "scripts/cat",
        "scripts\\cat",
        "rg --pre\\=sh .",
        "rg \"--pre\"\\=sh .",
        "rg \"\"\\--pre sh .",
        "rg \\--pre sh .",
        "sort \\-o out.txt",
        "sort \"\"\\-o out.txt in.txt",
        "tree \\-o out.txt",
        "tree \"\"\\-o out.txt",
        "git diff --output\\=out.patch",
        "git diff \"\"\\--output=out.patch",
        "git diff \\--ext-diff",
        "git diff \"\"\\--ext-diff",
        // Bundled/attached/abbreviated output or exec flags & uniq positional output
        "sort -o out.txt in.txt",
        "sort -uo out.txt in.txt",
        "sort --output=out.txt in.txt",
        "sort --out=out.txt in.txt",
        "sort --compress-program=sh in.txt",
        "sort --comp=sh in.txt",
        "uniq input.txt output.txt",
        "tree -o out.txt",
        "tree -oout.txt",
        "tree -ao out.txt",
        "rg --pre=sh .",
        "rg --hostname-bin=sh .",
        // ANSI-C quoting bypass
        "echo $'a\\'' ; rm -rf / # '",
        // env execution & dangerous env prefixes
        "env X=1 rm -rf tmp",
        "env -S'rm -rf /'",
        "env --split-string='cargo fmt'",
        "\"FOO=1\" ls",
        "GIT_EXTERNAL_DIFF=sh git diff",
        // git config / grep / -c mutations
        "git -c diff.external=sh diff",
        "git -c core.fsmonitor=sh status",
        "git diff --output=patch.diff",
        "git branch -d feat",
        "git config user.name foo",
        "git config set foo --list",
        "git grep -O sh needle",
        // Arbitrary script extensions matching built-in command names
        "./cat.py",
        "./sort.sh",
        "./git.ps1",
        "scripts/diff.py",
        // Shell wrappers, control flow, subshells, redirects, mutating footnote subcommands
        "powershell -c ls",
        "bash -c 'git status'",
        "for f in a; do echo $f; done",
        "if true; then echo 1; fi",
        "echo $(whoami)",
        "rg -n foo 2>err.txt",
        "cat 0<file.txt",
        "footnote run -- cargo fmt",
        "footnote code-index",
        // Formatters, fixers and redirects still sync the graph (#612).
        "cargo fmt",
        "ruff format src",
        "ruff check --fix src",
        "ruff check --fix-only src",
        "ruff check --add-noqa src",
        "cargo clippy --fix",
        "cargo build",
        "pytest --junitxml=out.xml",
        "pytest > out.txt",
        "python -m pytest -o cache_dir=x",
        "python -m black src",
        "python mutate.py",
        "python tools/lint_check.py --fix",
        "sed -i s/a/b/ f.txt",
        "footnote remember",
    ];
    for cmd in rejected {
        assert!(
            !crate::run::is_read_only_shell_command(cmd),
            "expected fail-closed reject: {cmd:?}"
        );
    }

    // PostToolUseFailure: read-only still skips sync, non-read-only invalidates `.fresh`.
    let t = tempfile::tempdir().unwrap();
    let (state, repo, _) = impact_fixture(t.path());
    let db = crate::app::code_db_in(&state, &repo).unwrap();
    let clean_marker = db.with_extension("fresh");
    fs::write(&clean_marker, b"{\"at_ms\":1}").unwrap();

    let ro_fail = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "s-fail",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": { "command": "git status" },
    });
    let mut spawns = 0usize;
    assert_eq!(
        super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&ro_fail),
            &ro_fail,
            20_000,
            |_| spawns += 1,
        ),
        super::post_tool::CodeSyncOutcome::SkippedReadOnly
    );
    assert_eq!(spawns, 0);
    assert!(clean_marker.exists());

    let mut_fail = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "s-fail",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": { "command": "cargo build" },
    });
    assert_eq!(
        super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&mut_fail),
            &mut_fail,
            20_000,
            |_| spawns += 1,
        ),
        super::post_tool::CodeSyncOutcome::Spawned
    );
    assert_eq!(spawns, 1);
    assert!(!clean_marker.exists());
}

#[cfg(feature = "code")]
#[test]
fn code_sync_after_tool_debounces_parallel_edit_bursts_and_active_sync_locks() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, _) = impact_fixture(t.path());
    let db = crate::app::code_db_in(&state, &repo).unwrap();
    let clean_marker = db.with_extension("fresh");
    let mut spawns = 0usize;
    let edit_ev = |file: &str| {
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s-parallel-edits",
            "cwd": repo.to_string_lossy(),
            "tool_name": "edit_file",
            "tool_input": { "Path": repo.join(file).to_string_lossy() },
        })
    };

    for (offset, file) in [(0_i64, "src/lib.rs"), (20, "src/b.rs"), (50, "src/c.rs")] {
        fs::write(&clean_marker, b"{\"at_ms\":1}").unwrap();
        let ev = edit_ev(file);
        let outcome = super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&ev),
            &ev,
            50_000 + offset,
            |_| spawns += 1,
        );
        let expected = if offset == 0 {
            super::post_tool::CodeSyncOutcome::Spawned
        } else {
            super::post_tool::CodeSyncOutcome::Debounced
        };
        assert_eq!(outcome, expected, "offset {offset}");
        assert!(!clean_marker.exists(), "offset {offset} left stale .fresh");
    }
    assert_eq!(spawns, 1);

    // After EDIT_SYNC_DEBOUNCE_MS expires, another edit spawns again.
    let ev = edit_ev("src/lib.rs");
    let after = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        50_000 + super::post_tool::EDIT_SYNC_DEBOUNCE_MS + 1,
        |_| spawns += 1,
    );
    assert_eq!(after, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(spawns, 2);

    // If `<graph>.lock` is actively held by an in-flight sync, skip spawning a duplicate process.
    let lock_file = footnote_code::sync::lock_path(&db);
    let held = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_file)
        .unwrap();
    held.lock().unwrap();
    let locked_outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        90_000,
        |_| spawns += 1,
    );
    let _ = held.unlock();
    assert_eq!(locked_outcome, super::post_tool::CodeSyncOutcome::Debounced);
    assert_eq!(spawns, 2);
}

#[cfg(feature = "code")]
#[test]
fn code_sync_after_tool_handles_apply_patch_forms_and_single_file_edits() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo_a, _) = impact_fixture(t.path());
    let db_a = crate::app::code_db_in(&state, &repo_a).unwrap();
    let fresh_a = db_a.with_extension("fresh");

    // Second indexed repo for cross-repo patch and cross-repo move tests.
    let repo_b = t.path().join("repo-b");
    fs::create_dir_all(repo_b.join("src")).unwrap();
    init_git_repo(&repo_b);
    let db_b = crate::app::code_db_in(&state, &repo_b).unwrap();
    fs::write(&db_b, b"").unwrap();
    let fresh_b = db_b.with_extension("fresh");

    let patch_ev = |key: &str, patch: &str| {
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s-apply-patch",
            "cwd": repo_a.to_string_lossy(),
            "tool_name": "apply_patch",
            "tool_input": { key: patch },
        })
    };

    let mut now_ms = 100_000i64;
    let step = super::post_tool::EDIT_SYNC_DEBOUNCE_MS + 100;

    // 1. Add, Update, Delete, Move (old tracked -> new untracked, old untracked -> new tracked)
    for (label, key, patch) in [
        (
            "add",
            "command",
            "*** Begin Patch\n*** Add File: src/added.rs\n+pub fn a() {}\n*** End Patch\n",
        ),
        (
            "update",
            "input",
            "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-let x = 1;\n+let x = 2;\n*** End Patch\n",
        ),
        (
            "delete",
            "patch",
            "*** Begin Patch\n*** Delete File: src/gone.rs\n*** End Patch\n",
        ),
        (
            "move_old_tracked_to_untracked",
            "command",
            "*** Begin Patch\r\n*** Update File: src/old.rs\r\n*** Move to: docs/archived.md\r\n@@\r\n-old\r\n+new\r\n*** End Patch\r\n",
        ),
        (
            "move_old_untracked_to_tracked",
            "command",
            "*** Begin Patch\n*** Update File: docs/draft.md\n*** Move to: src/promoted.rs\n@@\n-old\n+new\n*** End Patch\n",
        ),
        (
            "multi_file_same_repo",
            "command",
            "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-1\n+2\n*** Add File: src/b.rs\n+pub fn b() {}\n*** End Patch\n",
        ),
    ] {
        fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
        let ev = patch_ev(key, patch);
        let mut spawned_roots = Vec::new();
        let outcome = super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&ev),
            &ev,
            now_ms,
            |root| spawned_roots.push(root.to_path_buf()),
        );
        assert_eq!(
            outcome,
            super::post_tool::CodeSyncOutcome::Spawned,
            "{label}"
        );
        assert_eq!(spawned_roots.len(), 1, "{label}: {spawned_roots:?}");
        assert!(!fresh_a.exists(), "{label}: stale .fresh left behind");
        now_ms += step;
    }

    // 2. Multi-file patch spanning 2 repos invalidates and spawns once per matching root.
    fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
    fs::write(&fresh_b, b"{\"at_ms\":1}").unwrap();
    let cross_repo_patch = format!(
        "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-1\n+2\n*** Update File: {}\n@@\n-3\n+4\n*** End Patch\n",
        repo_b.join("src/b.rs").to_string_lossy()
    );
    let ev = patch_ev("command", &cross_repo_patch);
    let mut spawned_roots = Vec::new();
    let outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        now_ms,
        |root| spawned_roots.push(root.to_path_buf()),
    );
    assert_eq!(outcome, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(
        spawned_roots.len(),
        2,
        "expected one spawn per repo: {spawned_roots:?}"
    );
    assert!(!fresh_a.exists(), "repo_a .fresh not invalidated");
    assert!(!fresh_b.exists(), "repo_b .fresh not invalidated");
    assert!(
        spawned_roots
            .iter()
            .any(|r| super::post_tool::path_within_root(&repo_a, r)
                && super::post_tool::path_within_root(r, &repo_a)),
        "missing repo_a in {spawned_roots:?}"
    );
    assert!(
        spawned_roots
            .iter()
            .any(|r| super::post_tool::path_within_root(&repo_b, r)
                && super::post_tool::path_within_root(r, &repo_b)),
        "missing repo_b in {spawned_roots:?}"
    );
    now_ms += step;

    // 3. Cross-repo Move (old path in repo_a, new path in repo_b) syncs both repos.
    fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
    fs::write(&fresh_b, b"{\"at_ms\":1}").unwrap();
    let cross_repo_move = format!(
        "*** Begin Patch\n*** Update File: src/moved_out.rs\n*** Move to: {}\n@@\n-1\n+2\n*** End Patch\n",
        repo_b.join("src/moved_in.rs").to_string_lossy()
    );
    let ev = patch_ev("command", &cross_repo_move);
    let mut spawned_roots = Vec::new();
    let outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        now_ms,
        |root| spawned_roots.push(root.to_path_buf()),
    );
    assert_eq!(outcome, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(spawned_roots.len(), 2, "{spawned_roots:?}");
    assert!(!fresh_a.exists());
    assert!(!fresh_b.exists());
    now_ms += step;

    // 4. Patch touching only untracked files does not invalidate .fresh or spawn.
    fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
    let untracked_patch = "*** Begin Patch\n*** Update File: docs/notes.md\n@@\n-a\n+b\n*** Add File: README.md\n+hi\n*** End Patch\n";
    let ev = patch_ev("command", untracked_patch);
    let mut spawned_roots = Vec::new();
    let outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        now_ms,
        |root| spawned_roots.push(root.to_path_buf()),
    );
    assert_eq!(outcome, super::post_tool::CodeSyncOutcome::NotApplicable);
    assert!(spawned_roots.is_empty());
    assert!(fresh_a.exists());
    now_ms += step;

    // 5. Single-file Edit and Write tools keep existing behavior.
    for (tool, file, expected_outcome) in [
        (
            "Edit",
            "src/lib.rs",
            super::post_tool::CodeSyncOutcome::Spawned,
        ),
        (
            "Write",
            "docs/notes.md",
            super::post_tool::CodeSyncOutcome::NotApplicable,
        ),
        (
            "Write",
            "src/new.rs",
            super::post_tool::CodeSyncOutcome::Spawned,
        ),
    ] {
        fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
        let ev = json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s-single",
            "cwd": repo_a.to_string_lossy(),
            "tool_name": tool,
            "tool_input": { "file_path": file },
        });
        let mut spawned_roots = Vec::new();
        let outcome = super::post_tool::code_sync_after_tool_with(
            &state,
            &Event::normalize(&ev),
            &ev,
            now_ms,
            |root| spawned_roots.push(root.to_path_buf()),
        );
        assert_eq!(outcome, expected_outcome, "{tool} {file}");
        if expected_outcome == super::post_tool::CodeSyncOutcome::Spawned {
            assert_eq!(spawned_roots.len(), 1, "{tool} {file}");
            assert!(!fresh_a.exists(), "{tool} {file}");
            now_ms += step;
        } else {
            assert!(spawned_roots.is_empty(), "{tool} {file}");
            assert!(fresh_a.exists(), "{tool} {file}");
        }
    }
}

#[cfg(feature = "code")]
#[test]
fn code_sync_after_tool_resolves_parent_traversal_and_linked_cwd_for_deleted_files() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo_a, _) = impact_fixture(t.path());
    let db_a = crate::app::code_db_in(&state, &repo_a).unwrap();
    let fresh_a = db_a.with_extension("fresh");

    let repo_b = t.path().join("repo-b");
    fs::create_dir_all(repo_b.join("src")).unwrap();
    init_git_repo(&repo_b);
    let db_b = crate::app::code_db_in(&state, &repo_b).unwrap();
    fs::write(&db_b, b"").unwrap();
    let fresh_b = db_b.with_extension("fresh");

    let mut now_ms = 200_000i64;
    let step = super::post_tool::EDIT_SYNC_DEBOUNCE_MS + 100;

    // 1. `*** Delete File: ../repo-b/src/gone.rs` from repo_a syncs repo_b and NOT repo_a.
    fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
    fs::write(&fresh_b, b"{\"at_ms\":1}").unwrap();
    let rel_delete = "*** Begin Patch\n*** Delete File: ../repo-b/src/gone.rs\n*** End Patch\n";
    let ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "s-parent-del",
        "cwd": repo_a.to_string_lossy(),
        "tool_name": "apply_patch",
        "tool_input": { "command": rel_delete },
    });
    let mut spawned_roots = Vec::new();
    let outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        now_ms,
        |root| spawned_roots.push(root.to_path_buf()),
    );
    assert_eq!(outcome, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(
        spawned_roots.len(),
        1,
        "expected only repo_b: {spawned_roots:?}"
    );
    assert!(
        super::post_tool::path_within_root(&repo_b, &spawned_roots[0])
            && super::post_tool::path_within_root(&spawned_roots[0], &repo_b),
        "expected repo_b in {spawned_roots:?}"
    );
    assert!(
        fresh_a.exists(),
        "repo_a .fresh must stay intact when deleting ../repo-b/src/gone.rs"
    );
    assert!(!fresh_b.exists(), "repo_b .fresh must be invalidated");
    now_ms += step;

    // 2. Working folder reached through a junction (Windows) / symlink (Unix) with a deleted file.
    let link_a = t.path().join("repo-a-link");
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_a.to_string_lossy(),
                &repo_a.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&repo_a, &link_a).unwrap();
    }

    fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
    let gone_under_link =
        "*** Begin Patch\n*** Delete File: src/removed_dir/gone.rs\n*** End Patch\n";
    let ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "s-link-del",
        "cwd": link_a.to_string_lossy(),
        "tool_name": "apply_patch",
        "tool_input": { "command": gone_under_link },
    });
    let mut spawned_roots = Vec::new();
    let outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        now_ms,
        |root| spawned_roots.push(root.to_path_buf()),
    );
    assert_eq!(outcome, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(
        spawned_roots.len(),
        1,
        "expected one spawn for real root: {spawned_roots:?}"
    );
    assert!(
        super::post_tool::path_within_root(&repo_a, &spawned_roots[0])
            && super::post_tool::path_within_root(&spawned_roots[0], &repo_a),
        "expected repo_a in {spawned_roots:?}"
    );
    assert!(!fresh_a.exists(), "repo_a .fresh must be invalidated");
    now_ms += step;

    // 3. Relative `../repo-b/src/gone.rs` from junction/symlink cwd also resolves via real parent.
    fs::write(&fresh_a, b"{\"at_ms\":1}").unwrap();
    fs::write(&fresh_b, b"{\"at_ms\":1}").unwrap();
    let ev = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "s-link-rel-del",
        "cwd": link_a.to_string_lossy(),
        "tool_name": "apply_patch",
        "tool_input": { "command": rel_delete },
    });
    let mut spawned_roots = Vec::new();
    let outcome = super::post_tool::code_sync_after_tool_with(
        &state,
        &Event::normalize(&ev),
        &ev,
        now_ms,
        |root| spawned_roots.push(root.to_path_buf()),
    );
    assert_eq!(outcome, super::post_tool::CodeSyncOutcome::Spawned);
    assert_eq!(
        spawned_roots.len(),
        1,
        "expected only repo_b: {spawned_roots:?}"
    );
    assert!(
        super::post_tool::path_within_root(&repo_b, &spawned_roots[0])
            && super::post_tool::path_within_root(&spawned_roots[0], &repo_b),
        "expected repo_b in {spawned_roots:?}"
    );
    assert!(fresh_a.exists(), "repo_a .fresh must stay intact");
    assert!(!fresh_b.exists(), "repo_b .fresh must be invalidated");

    #[cfg(windows)]
    let _ = fs::remove_dir(&link_a);
    #[cfg(unix)]
    let _ = fs::remove_file(&link_a);
}

#[test]
fn pre_tool_edit_no_match_skips_session_delivery_sync() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join("app.py"), "def hi():\n    return 1\n").unwrap();

    let ev = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "s-nomatch-fast",
        "cwd": repo.to_string_lossy(),
        "tool_name": "edit_file",
        "tool_input": {
            "Path": "app.py",
            "Target": "return 1",
            "Replacement": "return 2"
        }
    });
    let s = Settings {
        activity: false,
        ..Settings::default()
    };
    let res =
        super::pre_tool::handle_pre_tool_use(&state, &s, &Event::normalize(&ev), &ev).unwrap();
    assert!(res.is_none());
    assert!(
        !state.join("memory-hook").exists(),
        "no-match PreToolUse should not touch memory-hook session state"
    );
}

fn read_proc_files(state: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let dir = state.join("memory-hook");
    let mut out = std::collections::BTreeMap::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("proc-") {
                out.insert(name, fs::read(entry.path()).unwrap_or_default());
            }
        }
    }
    out
}

fn assert_no_unknown_or_proc_files(state: &Path) {
    let dir = state.join("memory-hook");
    assert!(
        !dir.join("unknown.json").exists(),
        "events without session_id must not create unknown.json"
    );
    assert!(
        !dir.join("unknown.lock").exists(),
        "events without session_id must not create unknown.lock"
    );
    let proc_files = read_proc_files(state);
    assert!(
        proc_files.is_empty(),
        "events without session_id must not write shared process delivery files: {:?}",
        proc_files.keys().collect::<Vec<_>>()
    );
}

#[test]
fn missing_session_id_pre_tool_edit_is_isolated_and_skips_unknown_json() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let proj_a = t.path().join("proj_a");
    let proj_b = t.path().join("proj_b");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(proj_a.join("src")).unwrap();
    fs::create_dir_all(proj_b.join("src")).unwrap();
    init_git_repo(&proj_a);
    init_git_repo(&proj_b);
    fs::write(proj_a.join("src/shared.rs"), "pub fn shared() {}\n").unwrap();
    fs::write(proj_b.join("src/shared.rs"), "pub fn shared() {}\n").unwrap();

    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Always keep src/shared.rs infallible across all projects.",
                    "kind": "fact",
                    "scope": "global",
                    "observed_at": "2026-12-20",
                    "anchors": ["src/shared.rs"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    let edit_a = json!({
        "hook_event_name": "PreToolUse",
        "cwd": proj_a.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": {
            "file_path": proj_a.join("src/shared.rs").to_string_lossy(),
            "old_string": "shared()",
            "new_string": "shared()"
        }
    });
    let edit_b = json!({
        "hook_event_name": "PreToolUse",
        "cwd": proj_b.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": {
            "file_path": proj_b.join("src/shared.rs").to_string_lossy(),
            "old_string": "shared()",
            "new_string": "shared()"
        }
    });

    for (label, ev) in [
        ("proj_a first", &edit_a),
        ("proj_b", &edit_b),
        ("proj_a second", &edit_a),
    ] {
        let resp = handle(&state, &settings, ev).unwrap().expect(label);
        let ctx = resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            ctx.contains("infallible"),
            "{label}: expected anchored memory without cross-session suppression, got: {ctx}"
        );
        assert_no_unknown_or_proc_files(&state);
    }
}

#[cfg(feature = "code")]
#[test]
fn missing_session_id_pre_tool_edit_impact_is_isolated() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, _) = impact_fixture(t.path());
    let settings = Settings {
        resident: false,
        ..Default::default()
    };
    let edit = json!({
        "hook_event_name": "PreToolUse",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": {
            "file_path": repo.join("src/lib.rs").to_string_lossy(),
            "old_string": "    x\n}",
            "new_string": "    x + 1\n}"
        }
    });
    let first = hook_context(handle(&state, &settings, &edit).unwrap());
    let second = hook_context(handle(&state, &settings, &edit).unwrap());
    assert!(first.contains("Impact of editing helper"), "first: {first}");
    assert_eq!(second, first, "second call must not be suppressed");
    assert_no_unknown_or_proc_files(&state);
}

#[test]
fn missing_session_id_pre_tool_issue_create_is_isolated_and_skips_unknown_json() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let proj_a = t.path().join("proj_a");
    let proj_b = t.path().join("proj_b");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    init_git_repo(&proj_a);
    init_git_repo(&proj_b);

    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Auth timeout regression requires checking pool keepalive first.",
                    "kind": "fact",
                    "scope": "global",
                    "observed_at": "2026-12-20",
                    "tags": ["locked"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    let issue_ev = |cwd: &Path| {
        json!({
            "hook_event_name": "PreToolUse",
            "cwd": cwd.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": {
                "command": "gh issue create --title \"Auth timeout regression\" --body \"Pool keepalive\""
            }
        })
    };

    for (label, cwd) in [
        ("proj_a first", &proj_a),
        ("proj_b", &proj_b),
        ("proj_a second", &proj_a),
    ] {
        let resp = handle(&state, &settings, &issue_ev(cwd))
            .unwrap()
            .expect(label);
        let ctx = resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            ctx.contains("pool keepalive"),
            "{label}: expected memory without suppression, got: {ctx}"
        );
        assert_no_unknown_or_proc_files(&state);
    }
}

#[test]
fn missing_session_id_post_tool_branch_switch_skips_unknown_json() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let proj_a = t.path().join("proj_a");
    let proj_b = t.path().join("proj_b");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    init_git_repo(&proj_a);
    init_git_repo(&proj_b);
    let db = state.join("memory.db");
    drop(crate::app::open(&db, true).unwrap());

    let settings = Settings {
        resident: false,
        ..Default::default()
    };
    let switch_ev = |cwd: &Path, cmd: &str| {
        json!({
            "hook_event_name": "PostToolUse",
            "cwd": cwd.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": { "command": cmd },
            "tool_response": { "exit_code": 0, "stdout": "Switched" }
        })
    };

    assert!(
        handle(
            &state,
            &settings,
            &switch_ev(&proj_a, "git checkout -b feat/921-a")
        )
        .unwrap()
        .is_none()
    );
    assert!(
        handle(
            &state,
            &settings,
            &switch_ev(&proj_b, "git switch -c feat/921-b")
        )
        .unwrap()
        .is_none()
    );
    assert_no_unknown_or_proc_files(&state);
}

#[test]
fn missing_session_id_post_tool_failure_is_isolated_and_skips_recurrence() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let proj_a = t.path().join("proj_a");
    let proj_b = t.path().join("proj_b");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    init_git_repo(&proj_a);
    init_git_repo(&proj_b);

    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "When cargo test fails with E0433 unresolved crate, pass --locked to cargo.",
                    "kind": "fix",
                    "scope": "global",
                    "observed_at": "2026-12-20"
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    // One real session records 1 recurrence first. Without session_id we must NOT record "unknown"
    // nor falsely project count + 1 into a "recurred across 2 sessions" guardrail cue.
    let real_fail = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "real-sess-921",
        "cwd": proj_a.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test" },
        "tool_response": { "exit_code": 101, "stderr": "error[E0433]: unresolved crate" }
    });
    let real_resp = handle(&state, &settings, &real_fail).unwrap().unwrap();
    assert!(
        real_resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("pass --locked to cargo")
    );
    // Snapshot proc-* files created by the real session; events without session_id must not
    // create unknown.json/unknown.lock or create/modify any proc-* delivery file.
    let proc_before = read_proc_files(&state);

    let no_id_fail = |cwd: &Path| {
        json!({
            "hook_event_name": "PostToolUseFailure",
            "cwd": cwd.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": { "command": "cargo test" },
            "tool_response": { "exit_code": 101, "stderr": "error[E0433]: unresolved crate" }
        })
    };

    for (label, cwd) in [
        ("proj_a first", &proj_a),
        ("proj_b", &proj_b),
        ("proj_a second", &proj_a),
    ] {
        let resp = handle(&state, &settings, &no_id_fail(cwd))
            .unwrap()
            .expect(label);
        let ctx = resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            ctx.contains("pass --locked to cargo"),
            "{label}: expected fix memory without suppression, got: {ctx}"
        );
        assert!(
            !ctx.contains("Guardrail:"),
            "{label}: must not project missing session_id into false guardrail cue, got: {ctx}"
        );
        assert!(
            !state.join("memory-hook/unknown.json").exists(),
            "{label}: must not create unknown.json"
        );
        assert!(
            !state.join("memory-hook/unknown.lock").exists(),
            "{label}: must not create unknown.lock"
        );
        assert_eq!(
            read_proc_files(&state),
            proc_before,
            "{label}: must not create or modify shared process delivery files"
        );
    }

    let conn = crate::app::open(&db, false).unwrap();
    let unknown_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memory_recurrences WHERE session_id = 'unknown'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        unknown_rows, 0,
        "must never record RecurrenceHit for unknown"
    );
    let total_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM memory_recurrences", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_rows, 1, "only real-sess-921 recurrence should exist");
}

#[test]
fn quick_git_timeout_enforces_test_floor_without_shrinking_larger_budgets() {
    use std::time::Duration;
    assert!(quick_git_timeout(500) >= Duration::from_millis(5_000));
    assert!(quick_git_timeout(800) >= Duration::from_millis(5_000));
    assert!(quick_git_timeout(6_000) >= Duration::from_millis(6_000));
}

#[test]
fn post_tool_failure_uses_read_only_db_unless_recording_surfaced_fix() {
    let journal_mode = |db: &Path| -> String {
        let conn = crate::app::open(db, false).unwrap();
        conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .unwrap()
            .to_ascii_lowercase()
    };

    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("ro-fail");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Gotcha for E0597: temporary slices dropped at semicolon fail borrow check.",
                    "kind": "fact",
                    "scope": "ro-fail",
                    "observed_at": "2026-12-25",
                    "tags": ["gotcha"]
                },
                {
                    "text": "When cargo test fails with E0433 unresolved crate, pass --locked to cargo.",
                    "kind": "fix",
                    "scope": "ro-fail",
                    "observed_at": "2026-12-25"
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
        // Put the DB in DELETE journal mode: any `app::open(&db, true)` switches it back to WAL,
        // while `app::open(&db, false)` leaves `journal_mode = delete` untouched.
        c.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
    }
    assert_eq!(journal_mode(&db), "delete");

    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    // 1. Unmatched failure (fixes.is_empty()) stays read-only.
    let miss_ev = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "sess-ro-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test" },
        "tool_response": { "exit_code": 101, "stderr": "error[E9999]: unrelated unknown code" }
    });
    assert!(handle(&state, &settings, &miss_ev).unwrap().is_none());
    assert_eq!(
        journal_mode(&db),
        "delete",
        "unmatched failure must not open memory.db in write mode"
    );

    // 2. Gotcha-only match (surfaced_fix_ids.is_empty()) surfaces read-only without upgrading.
    let gotcha_ev = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "sess-ro-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": { "command": "cargo check" },
        "tool_response": { "exit_code": 101, "stderr": "error[E0597]: `p` does not live long enough" }
    });
    let gotcha_resp = handle(&state, &settings, &gotcha_ev)
        .unwrap()
        .expect("gotcha surfaces read-only");
    assert!(
        gotcha_resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("Gotcha for E0597")
    );
    assert_eq!(
        journal_mode(&db),
        "delete",
        "gotcha-only failure must not open memory.db in write mode"
    );

    // 3. Missing session_id (!e.has_session_id) surfaces fix read-only without upgrading.
    let no_sess_ev = json!({
        "hook_event_name": "PostToolUseFailure",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test" },
        "tool_response": { "exit_code": 101, "stderr": "error[E0433]: unresolved crate" }
    });
    let no_sess_resp = handle(&state, &settings, &no_sess_ev)
        .unwrap()
        .expect("fix surfaces without session_id on RO db");
    assert!(
        no_sess_resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("pass --locked to cargo")
    );
    assert_eq!(
        journal_mode(&db),
        "delete",
        "failure without session_id must not open memory.db in write mode"
    );

    // 4. Surfaced fix with session_id upgrades to write mode and records recurrence.
    let fix_ev = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "sess-ro-2",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test" },
        "tool_response": { "exit_code": 101, "stderr": "error[E0433]: unresolved crate" }
    });
    let fix_resp = handle(&state, &settings, &fix_ev)
        .unwrap()
        .expect("fix surfaces on writable db");
    assert!(
        fix_resp["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("pass --locked to cargo")
    );
    assert_eq!(
        journal_mode(&db),
        "wal",
        "surfaced fix with session_id must upgrade to write mode"
    );

    let conn = crate::app::open(&db, false).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memory_recurrences WHERE session_id = 'sess-ro-2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        rows, 1,
        "surfaced fix with session_id must record recurrence"
    );
}
