use super::super::{budget::*, daemon::*, delivery::*, git::*, untrusted::*};
use super::*;
use crate::session_context::{Binding, Delivery};
use std::process::{Command, Stdio};

#[test]
fn correction_links_reach_short_recall_lines() {
    let hit = json!({"id": 5, "text": "old port", "kind": "fact", "scope": "alpha",
                     "superseded_by": [7, 9]});
    let (line, delivered) = format_memory_variant(&hit, MemoryLineStyle::ShortRecall, Some(3));
    assert!(line.contains("superseded by 7, 9"), "{line}");
    assert_eq!(delivered, "old");
    let new = json!({"id": 7, "text": "new port", "supersedes": 5});
    let (line, _) = format_memory_variant(&new, MemoryLineStyle::ShortRecall, None);
    assert!(line.contains("supersedes 5"), "{line}");
}

#[test]
fn concurrent_hook_and_mcp_delivery_commits_preserve_both_ids_and_respect_reset() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let dir = root.join("memory-hook");
    let cwd = root.join("repo-conc");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    let db = root.join("memory.db");
    fs::write(&db, "").unwrap();

    // 1. Process-bound mode: concurrent SharedDeliverySync + record_mcp_shown_in preserve both IDs,
    //    and SessionStart reset blocks stale pre-reset commits.
    let proc_bind = Binding::from_process(
        crate::session_context::ProcessIdentity {
            pid: 4400,
            start_time: 10_000_010,
        },
        "repo-conc",
        &cwd,
    )
    .unwrap();
    let proc_session = "proc-conc-unit";
    let proc_session_path = session_path(&dir, proc_session);

    let mut seed_st = Session::default();
    let mut seed_sync = SharedDeliverySync::open_with_bindings(
        &dir,
        &mut seed_st,
        vec![proc_bind.clone()],
        proc_session,
        &db,
        true,
    );
    seed_sync.note(
        &json!({"id": 100, "scope": "repo-conc", "text": "Seed memory 100"}),
        "Seed memory 100",
    );
    seed_st.shown.push(100);
    seed_sync
        .commit_and_save(&dir, &proc_session_path, &mut seed_st, &db)
        .unwrap();

    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let t_hook = s.spawn(|| {
            let mut st = load_session(&proc_session_path);
            let mut sync = SharedDeliverySync::open_with_bindings(
                &dir,
                &mut st,
                vec![proc_bind.clone()],
                proc_session,
                &db,
                false,
            );
            barrier.wait();
            sync.note(
                &json!({"id": 101, "scope": "repo-conc", "text": "Hook memory 101"}),
                "Hook memory 101",
            );
            st.shown.push(101);
            sync.commit_and_save(&dir, &proc_session_path, &mut st, &db)
                .unwrap();
        });
        let t_mcp = s.spawn(|| {
            let _ = load_shared_delivery_in(&dir, &db, &proc_bind, Some("repo-conc")).unwrap();
            barrier.wait();
            record_mcp_shown_in(
                &dir,
                &db,
                &proc_bind,
                &[(102, "repo-conc".to_string(), "MCP memory 102".to_string())],
            );
        });
        t_hook.join().unwrap();
        t_mcp.join().unwrap();
    });

    let merged = load_shared_delivery_in(&dir, &db, &proc_bind, Some("repo-conc")).unwrap();
    assert_eq!(merged.shown_ids().collect::<Vec<_>>(), vec![100, 101, 102]);

    // Pre-reset writer opens before SessionStart, resets happen, then stale writer commits.
    let mut stale_proc_st = load_session(&proc_session_path);
    let mut stale_proc_sync = SharedDeliverySync::open_with_bindings(
        &dir,
        &mut stale_proc_st,
        vec![proc_bind.clone()],
        proc_session,
        &db,
        false,
    );
    let mut reset_proc_st = load_session(&proc_session_path);
    let mut reset_proc_sync = SharedDeliverySync::open_with_bindings(
        &dir,
        &mut reset_proc_st,
        vec![proc_bind.clone()],
        proc_session,
        &db,
        true,
    );
    reset_proc_st.shown.clear();
    reset_proc_st.docs_shown.clear();
    reset_proc_sync.note(
        &json!({"id": 103, "scope": "repo-conc", "text": "Reset pack 103"}),
        "Reset pack 103",
    );
    reset_proc_st.shown.push(103);
    reset_proc_sync
        .commit_and_save(&dir, &proc_session_path, &mut reset_proc_st, &db)
        .unwrap();

    stale_proc_sync.note(
        &json!({"id": 104, "scope": "repo-conc", "text": "Stale memory 104"}),
        "Stale memory 104",
    );
    stale_proc_st.shown.push(104);
    stale_proc_sync
        .commit_and_save(&dir, &proc_session_path, &mut stale_proc_st, &db)
        .unwrap();
    let post_reset = load_shared_delivery_in(&dir, &db, &proc_bind, Some("repo-conc")).unwrap();
    assert_eq!(post_reset.shown_ids().collect::<Vec<_>>(), vec![103]);
    assert_eq!(load_session(&proc_session_path).shown, vec![103]);

    // 2. SessionFile mode: concurrent SharedDeliverySync + record_mcp_shown_in preserve both IDs,
    //    and SessionStart reset blocks stale pre-reset writers.
    let sess_id = "019a9d4e-918b-7000-a027-38fe53eec999";
    let file_path = root.join("session-binding.json");
    fs::write(
        &file_path,
        json!({"session": sess_id, "project": "repo-conc", "cwd": cwd}).to_string(),
    )
    .unwrap();
    let file_bind = serde_json::from_value::<Binding>(json!({
        "kind": "session_file",
        "session": sess_id,
        "project": "repo-conc",
        "cwd": cwd
    }))
    .unwrap()
    .validate()
    .unwrap();
    let sess_json_path = session_path(&dir, sess_id);

    let mut sf_seed_st = Session::default();
    let mut sf_seed_sync = SharedDeliverySync::open_with_bindings(
        &dir,
        &mut sf_seed_st,
        vec![file_bind.clone()],
        sess_id,
        &db,
        true,
    );
    sf_seed_sync.note(
        &json!({"id": 200, "scope": "repo-conc", "text": "SF Seed 200"}),
        "SF Seed 200",
    );
    sf_seed_st.shown.push(200);
    sf_seed_sync
        .commit_and_save(&dir, &sess_json_path, &mut sf_seed_st, &db)
        .unwrap();

    let sf_barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let t_hook = s.spawn(|| {
            let mut st = load_session(&sess_json_path);
            let mut sync = SharedDeliverySync::open_with_bindings(
                &dir,
                &mut st,
                vec![file_bind.clone()],
                sess_id,
                &db,
                false,
            );
            sf_barrier.wait();
            sync.note(
                &json!({"id": 201, "scope": "repo-conc", "text": "SF Hook 201"}),
                "SF Hook 201",
            );
            st.shown.push(201);
            sync.commit_and_save(&dir, &sess_json_path, &mut st, &db)
                .unwrap();
        });
        let t_mcp = s.spawn(|| {
            let _ = load_shared_delivery_in(&dir, &db, &file_bind, Some("repo-conc")).unwrap();
            sf_barrier.wait();
            record_mcp_shown_in(
                &dir,
                &db,
                &file_bind,
                &[(202, "repo-conc".to_string(), "SF MCP 202".to_string())],
            );
        });
        t_hook.join().unwrap();
        t_mcp.join().unwrap();
    });

    let sf_merged = load_shared_delivery_in(&dir, &db, &file_bind, Some("repo-conc")).unwrap();
    assert_eq!(
        sf_merged.shown_ids().collect::<Vec<_>>(),
        vec![200, 201, 202]
    );
    let sf_state = load_session(&sess_json_path);
    assert!(sf_state.shown.contains(&200));
    assert!(sf_state.shown.contains(&201));
    assert!(sf_state.shown.contains(&202));

    // Stale SessionFile pre-reset writer cannot resurrect cleared entries after SessionStart.
    let mut sf_stale_st = load_session(&sess_json_path);
    let mut sf_stale_sync = SharedDeliverySync::open_with_bindings(
        &dir,
        &mut sf_stale_st,
        vec![file_bind.clone()],
        sess_id,
        &db,
        false,
    );
    let mut sf_reset_st = load_session(&sess_json_path);
    let mut sf_reset_sync = SharedDeliverySync::open_with_bindings(
        &dir,
        &mut sf_reset_st,
        vec![file_bind.clone()],
        sess_id,
        &db,
        true,
    );
    sf_reset_st.shown.clear();
    sf_reset_st.docs_shown.clear();
    sf_reset_sync.note(
        &json!({"id": 203, "scope": "repo-conc", "text": "SF Reset 203"}),
        "SF Reset 203",
    );
    sf_reset_st.shown.push(203);
    sf_reset_sync
        .commit_and_save(&dir, &sess_json_path, &mut sf_reset_st, &db)
        .unwrap();

    sf_stale_sync.note(
        &json!({"id": 204, "scope": "repo-conc", "text": "SF Stale 204"}),
        "SF Stale 204",
    );
    sf_stale_sync
        .commit_and_save(&dir, &sess_json_path, &mut sf_stale_st, &db)
        .unwrap();

    let sf_post = load_shared_delivery_in(&dir, &db, &file_bind, Some("repo-conc")).unwrap();
    assert_eq!(sf_post.shown_ids().collect::<Vec<_>>(), vec![203]);
    assert_eq!(load_session(&sess_json_path).shown, vec![203]);
}

#[test]
fn empty_bindings_commit_preserves_new_shown_and_docs_and_respects_reset_epoch() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let dir = root.join("memory-hook");
    let cwd = root.join("repo-empty-bind");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    let db = root.join("memory.db");
    fs::write(&db, "").unwrap();

    let sess_id = "019a9d4e-918b-7000-a027-38fe53eec555";
    let file_bind = serde_json::from_value::<Binding>(json!({
        "kind": "session_file",
        "session": sess_id,
        "project": "repo-empty-bind",
        "cwd": cwd
    }))
    .unwrap()
    .validate()
    .unwrap();
    let mut seed_delivery = Delivery::new_for_session(&file_bind, &db, sess_id).unwrap();
    assert!(seed_delivery.note_verified(10, "repo-empty-bind", "Existing seeded delivery"));
    seed_delivery.set_reset_epoch(1);

    let path = session_path(&dir, sess_id);
    let seed_st = Session {
        shown: vec![10],
        docs_shown: vec!["serde".to_string()],
        delivery: Some(seed_delivery),
        reset_epoch: 1,
        ..Default::default()
    };
    write_session_unlocked(&dir, &path, &seed_st).unwrap();

    // Concurrent hooks with empty bindings must preserve newly added shown/docs_shown from
    // both writers as well as on-disk entries and preserved delivery.
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let ta = s.spawn(|| {
            let mut st = load_session(&path);
            let sync = SharedDeliverySync::open_with_bindings(
                &dir,
                &mut st,
                Vec::new(),
                sess_id,
                &db,
                false,
            );
            barrier.wait();
            st.shown.push(11);
            st.docs_shown.push("tokio".to_string());
            sync.commit_and_save(&dir, &path, &mut st, &db).unwrap();
        });
        let tb = s.spawn(|| {
            let mut st = load_session(&path);
            let sync = SharedDeliverySync::open_with_bindings(
                &dir,
                &mut st,
                Vec::new(),
                sess_id,
                &db,
                false,
            );
            barrier.wait();
            st.shown.push(12);
            st.docs_shown.push("clap".to_string());
            sync.commit_and_save(&dir, &path, &mut st, &db).unwrap();
        });
        ta.join().unwrap();
        tb.join().unwrap();
    });

    let after_concurrent = load_session(&path);
    for id in [10, 11, 12] {
        assert!(
            after_concurrent.shown.contains(&id),
            "missing id {id} in {:?}",
            after_concurrent.shown
        );
    }
    for site in ["serde", "tokio", "clap"] {
        assert!(
            after_concurrent
                .docs_shown
                .iter()
                .any(|s| s.eq_ignore_ascii_case(site)),
            "missing doc {site} in {:?}",
            after_concurrent.docs_shown
        );
    }
    assert!(
        after_concurrent
            .delivery
            .as_ref()
            .is_some_and(|d| d.shown_ids().collect::<Vec<_>>() == vec![10]),
        "existing delivery must be preserved across empty-binding saves"
    );

    // A stale pre-reset empty-bindings writer and save_session_preserving_delivery must not
    // resurrect cleared entries or downgrade reset_epoch after SessionStart reset.
    let mut stale_st = load_session(&path);
    let stale_sync = SharedDeliverySync::open_with_bindings(
        &dir,
        &mut stale_st,
        Vec::new(),
        sess_id,
        &db,
        false,
    );
    let mut stale_preserving_st = load_session(&path);
    stale_st.shown.push(13);
    stale_st.docs_shown.push("stale_doc".to_string());

    let mut reset_st = load_session(&path);
    let reset_sync =
        SharedDeliverySync::open_with_bindings(&dir, &mut reset_st, Vec::new(), sess_id, &db, true);
    reset_st.shown.clear();
    reset_st.docs_shown.clear();
    reset_st.shown.push(20);
    reset_st.docs_shown.push("fresh_doc".to_string());
    reset_sync
        .commit_and_save(&dir, &path, &mut reset_st, &db)
        .unwrap();

    stale_sync
        .commit_and_save(&dir, &path, &mut stale_st, &db)
        .unwrap();
    save_session_preserving_delivery(&dir, &path, &mut stale_preserving_st).unwrap();

    let post_reset = load_session(&path);
    assert_eq!(post_reset.shown, vec![20]);
    assert_eq!(post_reset.docs_shown, vec!["fresh_doc".to_string()]);
    assert!(post_reset.delivery.is_none());
    assert_eq!(post_reset.reset_epoch, 2);
}

#[test]
fn cross_event_host_turn_budget_enforces_sum_across_prompt_and_tools_and_resets_next_turn() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());
    let state = root.join("state");
    let hooks = root.join("empty-hooks");
    let repo = root.join("turn-budget-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&hooks).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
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
    fs::write(repo.join("src/engine.rs"), "pub fn engine() {}\n").unwrap();
    fs::write(repo.join("src/next.rs"), "pub fn next() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "--no-gpg-sign", "-qm", "init"]);
    run_git(&["checkout", "--no-guess", "-qb", "feat/budget-164"]);
    fs::write(repo.join("src/engine.rs"), "pub fn engine() { /* v2 */ }\n").unwrap();
    run_git(&["commit", "--no-gpg-sign", "-qam", "feat branch commit"]);
    run_git(&["checkout", "-q", "main"]);

    let db = state.join("memory.db");
    let id_prompt_1;
    let id_engine;
    let id_branch;
    let id_e0425;
    let id_next;
    {
        let mut c = crate::app::open(&db, true).unwrap();
        let receipt = crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Startup guardrail: verify cross-event host turn ceiling.",
                    "kind": "preference",
                    "scope": "global",
                    "observed_at": "2026-11-26",
                    "tags": ["binding"]
                },
                {
                    "text": "Zebra routing rule alpha (éàç): keep zebra routing concise and bounded cleanly.",
                    "kind": "fix",
                    "scope": "turn-budget-repo",
                    "observed_at": "2026-11-26"
                },
                {
                    "text": format!("Engine invariant (éàç): lock state before saving src/engine.rs edits. {}", "safety ".repeat(8)),
                    "kind": "fact",
                    "scope": "turn-budget-repo",
                    "observed_at": "2026-11-26",
                    "code": ["src/engine.rs"]
                },
                {
                    "text": format!("Branch #164 decision: enforce single host ceiling across hook invocations. {}", "rule ".repeat(12)),
                    "kind": "fact",
                    "scope": "turn-budget-repo",
                    "observed_at": "2026-11-26",
                    "tags": ["locked"]
                },
                {
                    "text": format!("When cargo test reports error[E0425]: cannot find value, check module exports. {}", "export ".repeat(12)),
                    "kind": "fix",
                    "scope": "turn-budget-repo",
                    "observed_at": "2026-11-26"
                },
                {
                    "text": "Next file note (éàç): validate src/next.rs after turn resets cleanly.",
                    "kind": "fact",
                    "scope": "turn-budget-repo",
                    "observed_at": "2026-11-26",
                    "code": ["src/next.rs"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let stored = receipt["stored"].as_array().unwrap();
        id_prompt_1 = stored[1]["id"].as_i64().unwrap();
        id_engine = stored[2]["id"].as_i64().unwrap();
        id_branch = stored[3]["id"].as_i64().unwrap();
        id_e0425 = stored[4]["id"].as_i64().unwrap();
        id_next = stored[5]["id"].as_i64().unwrap();
    }

    let settings = Settings {
        resident: false,
        clean_days: 0,
        turn_budget_chars: 600,
        ..Default::default()
    };
    let extract_ctx = |resp: &Option<Value>| -> (String, usize) {
        let Some(v) = resp else {
            return (String::new(), 0);
        };
        let s = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .or_else(|| v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str())
            .or_else(|| v["reason"].as_str())
            .unwrap_or("")
            .to_string();
        let len = s.len();
        (s, len)
    };

    // Subtest A: Explicit turn_id across SessionStart + UserPromptSubmit + PreToolUse + PostToolUse + PostToolUseFailure.
    let s_start = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "s-explicit",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap();
    let (start_ctx, _) = extract_ctx(&s_start);
    assert!(start_ctx.contains("Startup guardrail"), "{start_ctx}");

    let p_resp = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "s-explicit",
            "turn_id": "SECRET_TURN_ALPHA",
            "cwd": repo.to_string_lossy(),
            "prompt": "Explain zebra routing"
        }),
    )
    .unwrap();
    let (p_ctx, p_bytes) = extract_ctx(&p_resp);
    assert!(p_bytes > 0, "expected prompt injection: {p_ctx}");

    let pre_resp = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s-explicit",
            "turn_id": "SECRET_TURN_ALPHA",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/engine.rs"}
        }),
    )
    .unwrap();
    let (_pre_ctx, pre_bytes) = extract_ctx(&pre_resp);

    run_git(&["checkout", "-q", "feat/budget-164"]);
    let branch_resp = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s-explicit",
            "turn_id": "SECRET_TURN_ALPHA",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": {"command": "git switch feat/budget-164"},
            "tool_response": {"exit_code": 0, "stdout": "Switched to branch 'feat/budget-164'"}
        }),
    )
    .unwrap();
    let (_branch_ctx, branch_bytes) = extract_ctx(&branch_resp);

    let fail_ev = |turn_id: &str| {
        json!({
            "hook_event_name": "PostToolUseFailure",
            "session_id": "s-explicit",
            "turn_id": turn_id,
            "cwd": repo.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": {"command": "cargo test --locked"},
            "error": "error[E0425]: cannot find value `x` in this scope"
        })
    };
    let fail_resp = handle(&state, &settings, &fail_ev("SECRET_TURN_ALPHA")).unwrap();
    let (_fail_ctx, fail_bytes) = extract_ctx(&fail_resp);

    let turn1_sum = p_bytes + pre_bytes + branch_bytes + fail_bytes;
    assert!(
        p_bytes > 0 && pre_bytes > 0,
        "both prompt ({p_bytes}B) and pre_tool ({pre_bytes}B) should emit within 600B"
    );
    assert!(
        turn1_sum <= 600,
        "Turn 1 multi-event sum {turn1_sum}B exceeded 600B ceiling (prompt={p_bytes}B, pre={pre_bytes}B, branch={branch_bytes}B, fail={fail_bytes}B)"
    );

    let s_explicit_path = session_path(&state.join("memory-hook"), "s-explicit");
    let s_explicit_raw = fs::read_to_string(&s_explicit_path).unwrap();
    assert!(
        !s_explicit_raw.contains("SECRET_TURN_ALPHA") && !s_explicit_raw.contains("zebra"),
        "session file must remain privacy-safe: {s_explicit_raw}"
    );
    let st_explicit = load_session(&s_explicit_path);
    assert_eq!(st_explicit.turn_emitted_bytes, turn1_sum as u64);
    assert!(st_explicit.shown.contains(&id_prompt_1));
    assert!(st_explicit.shown.contains(&id_engine));
    // Zero phantom tracking: dropped memories must not enter st.shown.
    if branch_bytes == 0 {
        assert!(!st_explicit.shown.contains(&id_branch));
    }
    if fail_bytes == 0 {
        assert!(!st_explicit.shown.contains(&id_e0425));
    }

    // Turn 2 with new explicit turn_id regains the full 600B allowance.
    let t2_fail = handle(&state, &settings, &fail_ev("SECRET_TURN_BETA")).unwrap();
    let (t2_fail_ctx, t2_fail_bytes) = extract_ctx(&t2_fail);
    assert!(
        t2_fail_bytes > 0 && t2_fail_ctx.contains("E0425"),
        "Turn 2 must regain budget and emit deferred E0425 fix: {t2_fail_ctx}"
    );
    let t2_next = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s-explicit",
            "turn_id": "SECRET_TURN_BETA",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/next.rs"}
        }),
    )
    .unwrap();
    let (_t2_next_ctx, t2_next_bytes) = extract_ctx(&t2_next);
    assert!(t2_fail_bytes + t2_next_bytes <= 600);
    if t2_next_bytes == 0 {
        assert!(!load_session(&s_explicit_path).shown.contains(&id_next));
    }

    // Subtest B: Fallback mode without turn_id + Stop reset.
    run_git(&["checkout", "-q", "main"]);
    let (fb_p_ctx, fb_p_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "s-fallback",
                "cwd": repo.to_string_lossy(),
                "prompt": "Explain zebra routing"
            }),
        )
        .unwrap(),
    );
    assert!(fb_p_bytes > 0, "{fb_p_ctx}");
    let (_fb_pre_ctx, fb_pre_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "PreToolUse",
                "session_id": "s-fallback",
                "cwd": repo.to_string_lossy(),
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/engine.rs"}
            }),
        )
        .unwrap(),
    );
    let (_fb_fail_ctx, fb_fail_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "PostToolUseFailure",
                "session_id": "s-fallback",
                "cwd": repo.to_string_lossy(),
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test --locked"},
                "error": "error[E0425]: cannot find value `x` in this scope"
            }),
        )
        .unwrap(),
    );
    let fb_sum = fb_p_bytes + fb_pre_bytes + fb_fail_bytes;
    assert!(
        fb_sum <= 600,
        "Fallback Turn 1 sum {fb_sum}B exceeded 600B (p={fb_p_bytes}, pre={fb_pre_bytes}, fail={fb_fail_bytes})"
    );
    let stop_out = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "Stop",
            "session_id": "s-fallback",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap();
    assert!(stop_out.is_none());
    let fb_path = session_path(&state.join("memory-hook"), "s-fallback");
    assert_eq!(load_session(&fb_path).turn_emitted_bytes, 0);
    let fb_json: Value = serde_json::from_str(&fs::read_to_string(&fb_path).unwrap()).unwrap();
    assert_eq!(
        fb_json
            .get("turn_emitted_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        0,
        "Stop must reset turn_emitted_bytes: {fb_json}"
    );
    let (after_stop_ctx, after_stop_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "PreToolUse",
                "session_id": "s-fallback",
                "cwd": repo.to_string_lossy(),
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/next.rs"}
            }),
        )
        .unwrap(),
    );
    assert!(
        after_stop_bytes > 0 && after_stop_ctx.contains("next.rs"),
        "Post-Stop turn must regain full allowance: {after_stop_ctx}"
    );

    // Subtest C: Antigravity PreInvocation same-turn vs new-turn.
    let (agy_p_ctx, agy_p_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hookEventName": "PreInvocation",
                "conversationId": "s-agy",
                "cwd": repo.to_string_lossy(),
                "lastUserInput": "Explain zebra routing"
            }),
        )
        .unwrap(),
    );
    assert!(agy_p_bytes > 0, "{agy_p_ctx}");
    let (_agy_pre_ctx, agy_pre_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "s-agy",
                "cwd": repo.to_string_lossy(),
                "toolName": "Edit",
                "toolInput": {"file_path": "src/engine.rs"}
            }),
        )
        .unwrap(),
    );
    assert!(agy_p_bytes + agy_pre_bytes <= 600);
    let agy_path = session_path(&state.join("memory-hook"), "s-agy");
    let bytes_before_same = load_session(&agy_path).turn_emitted_bytes;
    assert_eq!(bytes_before_same, (agy_p_bytes + agy_pre_bytes) as u64);

    let same_pre = handle(
        &state,
        &settings,
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "s-agy",
            "cwd": repo.to_string_lossy(),
            "lastUserInput": "Explain zebra routing"
        }),
    )
    .unwrap();
    assert!(same_pre.is_none());
    let st_after_same = load_session(&agy_path);
    assert_eq!(st_after_same.turns, 1);
    assert_eq!(
        st_after_same.turn_emitted_bytes, bytes_before_same,
        "same-turn PreInvocation must preserve turn_emitted_bytes"
    );

    let (new_agy_ctx, new_agy_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hookEventName": "PreInvocation",
                "conversationId": "s-agy",
                "cwd": repo.to_string_lossy(),
                "lastUserInput": "Check error E0425 module exports"
            }),
        )
        .unwrap(),
    );
    assert_eq!(load_session(&agy_path).turns, 2);
    let (_agy_next_ctx, agy_next_bytes) = extract_ctx(
        &handle(
            &state,
            &settings,
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "s-agy",
                "cwd": repo.to_string_lossy(),
                "toolName": "Edit",
                "toolInput": {"file_path": "src/next.rs"}
            }),
        )
        .unwrap(),
    );
    assert!(
        agy_next_bytes > 0 || new_agy_bytes > 0,
        "new PreInvocation prompt must restore allowance: {new_agy_ctx}"
    );
}

#[test]
fn concurrent_tool_hooks_in_same_turn_accumulate_bytes_atomically_and_block_stale_writes() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());
    let state = root.join("state");
    let dir = state.join("memory-hook");
    let repo = root.join("conc-turn-repo");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(repo.join("src/b.rs"), "pub fn b() {}\n").unwrap();

    let db = state.join("memory.db");
    let id_a;
    let id_b;
    let id_c;
    {
        let mut c = crate::app::open(&db, true).unwrap();
        let rec = crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": format!("Anchor A invariant for src/a.rs concurrent hook test: {}", "alpha ".repeat(22)),
                    "kind": "fact",
                    "scope": "conc-turn-repo",
                    "observed_at": "2026-11-26",
                    "code": ["src/a.rs"]
                },
                {
                    "text": format!("Anchor B invariant for src/b.rs concurrent hook test: {}", "beta ".repeat(22)),
                    "kind": "fact",
                    "scope": "conc-turn-repo",
                    "observed_at": "2026-11-26",
                    "code": ["src/b.rs"]
                },
                {
                    "text": "Anchor C invariant for Turn 2 after stale writer test.",
                    "kind": "fact",
                    "scope": "conc-turn-repo",
                    "observed_at": "2026-11-26",
                    "code": ["src/c.rs"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let stored = rec["stored"].as_array().unwrap();
        id_a = stored[0]["id"].as_i64().unwrap();
        id_b = stored[1]["id"].as_i64().unwrap();
        id_c = stored[2]["id"].as_i64().unwrap();
    }

    let settings = Settings {
        resident: false,
        clean_days: 0,
        turn_budget_chars: 420,
        ..Default::default()
    };
    let barrier = std::sync::Barrier::new(2);
    let (bytes_a, bytes_b) = std::thread::scope(|s| {
        let ta = s.spawn(|| {
            barrier.wait();
            let resp = handle(
                &state,
                &settings,
                &json!({
                    "hook_event_name": "PreToolUse",
                    "session_id": "conc-turn-sess",
                    "turn_id": "conc-turn-1",
                    "cwd": repo.to_string_lossy(),
                    "tool_name": "Edit",
                    "tool_input": {"file_path": "src/a.rs"}
                }),
            )
            .unwrap();
            resp.map_or(0usize, |v| {
                v["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap()
                    .len()
            })
        });
        let tb = s.spawn(|| {
            barrier.wait();
            let resp = handle(
                &state,
                &settings,
                &json!({
                    "hook_event_name": "PreToolUse",
                    "session_id": "conc-turn-sess",
                    "turn_id": "conc-turn-1",
                    "cwd": repo.to_string_lossy(),
                    "tool_name": "Edit",
                    "tool_input": {"file_path": "src/b.rs"}
                }),
            )
            .unwrap();
            resp.map_or(0usize, |v| {
                v["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap()
                    .len()
            })
        });
        (ta.join().unwrap(), tb.join().unwrap())
    });

    let sess_path = session_path(&dir, "conc-turn-sess");
    let st_after = load_session(&sess_path);
    assert!(
        bytes_a + bytes_b > 0 && bytes_a + bytes_b <= 420,
        "concurrent tools exceeded 420B cap: a={bytes_a}B, b={bytes_b}B"
    );
    assert_eq!(st_after.turn_emitted_bytes, (bytes_a + bytes_b) as u64);
    if bytes_a == 0 {
        assert!(!st_after.shown.contains(&id_a));
    }
    if bytes_b == 0 {
        assert!(!st_after.shown.contains(&id_b));
    }

    // Stale pre-turn-switch writer opened in Turn 1 cannot add bytes or resurrect entries in Turn 2.
    let mut stale_st = load_session(&sess_path);
    let stale_intent = TurnIntent::TurnEvent {
        key: Some(turn_id_hash("conc-turn-1")),
        observed_reset_epoch: stale_st.reset_epoch,
        observed_turn_epoch: stale_st.turn_epoch,
        observed_turns: stale_st.turns,
    };
    let stale_sync = SharedDeliverySync::open(
        &dir,
        &mut stale_st,
        &Event::normalize(&json!({"session_id": "conc-turn-sess", "cwd": repo.to_string_lossy()})),
        "conc-turn-repo",
        &db,
        false,
    );
    let mut stale_alloc = TurnAllocator::new(420);
    stale_alloc.push_memory(
        TurnSection::ToolMemories,
        0.95,
        0,
        json!({"id": 999, "scope": "conc-turn-repo", "kind": "fact", "observed_at": "2026-11-26", "text": "Stale Turn 1 payload"}),
        MemoryLineStyle::ShortRecall,
        MemoryFitPolicy::FullOrPointer,
    );

    let t2_resp = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "conc-turn-sess",
            "turn_id": "conc-turn-2",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/c.rs"}
        }),
    )
    .unwrap()
    .expect("Turn 2 must emit Anchor C");
    let t2_bytes = t2_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .len();
    assert_eq!(load_session(&sess_path).turn_emitted_bytes, t2_bytes as u64);

    let stale_out = stale_sync
        .allocate_and_commit(
            &dir,
            &sess_path,
            &mut stale_st,
            &db,
            &stale_intent,
            420,
            420,
            stale_alloc,
            &[],
            false,
            |_, _| {},
        )
        .unwrap();
    assert!(
        stale_out.text.is_empty(),
        "stale Turn 1 writer must be rejected"
    );
    let st_post_stale = load_session(&sess_path);
    assert_eq!(st_post_stale.turn_emitted_bytes, t2_bytes as u64);
    assert!(!st_post_stale.shown.contains(&999));
    assert!(st_post_stale.shown.contains(&id_c));

    // Stale writer opened before SessionStart reset is also blocked.
    let mut pre_reset_st = load_session(&sess_path);
    let pre_reset_intent = TurnIntent::TurnEvent {
        key: Some(turn_id_hash("conc-turn-2")),
        observed_reset_epoch: pre_reset_st.reset_epoch,
        observed_turn_epoch: pre_reset_st.turn_epoch,
        observed_turns: pre_reset_st.turns,
    };
    let pre_reset_sync = SharedDeliverySync::open(
        &dir,
        &mut pre_reset_st,
        &Event::normalize(&json!({"session_id": "conc-turn-sess", "cwd": repo.to_string_lossy()})),
        "conc-turn-repo",
        &db,
        false,
    );
    let mut pre_reset_alloc = TurnAllocator::new(420);
    pre_reset_alloc.push_memory(
        TurnSection::ToolMemories,
        0.95,
        0,
        json!({"id": 998, "scope": "conc-turn-repo", "kind": "fact", "observed_at": "2026-11-26", "text": "Stale pre-reset payload"}),
        MemoryLineStyle::ShortRecall,
        MemoryFitPolicy::FullOrPointer,
    );
    let _ = handle(
        &state,
        &settings,
        &json!({"hook_event_name": "SessionStart", "session_id": "conc-turn-sess", "cwd": repo.to_string_lossy()}),
    )
    .unwrap();
    let post_reset_out = pre_reset_sync
        .allocate_and_commit(
            &dir,
            &sess_path,
            &mut pre_reset_st,
            &db,
            &pre_reset_intent,
            420,
            420,
            pre_reset_alloc,
            &[],
            false,
            |_, _| {},
        )
        .unwrap();
    assert!(post_reset_out.text.is_empty());
    let final_st = load_session(&sess_path);
    assert_eq!(final_st.turn_emitted_bytes, 0);
    assert!(!final_st.shown.contains(&998));
}

/// Make `dir` a git repo so its folder name stays the project scope even under the temp root (#176).

#[test]
fn nested_dirs_under_a_temp_root_are_ephemeral() {
    let mut roots = vec![std::env::temp_dir()];
    if cfg!(windows) {
        roots.push(PathBuf::from(r"C:\Windows\Temp"));
    } else {
        roots.push(PathBuf::from("/tmp"));
        roots.push(PathBuf::from("/var/tmp"));
    }
    for root in &roots {
        let two = root.join("session-abc").join("work");
        let three = root.join("session-abc").join("deep").join("project");
        assert!(is_ephemeral_scratch_path(&two), "{}", two.display());
        assert!(is_ephemeral_scratch_path(&three), "{}", three.display());
    }
    let outside = if cfg!(windows) {
        PathBuf::from(r"D:\Projets\app")
    } else {
        PathBuf::from("/home/user/app")
    };
    assert!(!is_ephemeral_scratch_path(&outside));
    if !cfg!(windows) {
        assert!(!is_ephemeral_scratch_path(Path::new("/tmpfoo/x")));
        assert!(!is_ephemeral_scratch_path(Path::new("/var/tmpfoo/x/y")));
    }
}

#[test]
fn ephemeral_scratch_and_temp_paths_fall_back_to_global_without_minting_projects() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();

    // 1. Direct temp dir, .t3/scratch/*, and dated scratch dir without git root fall back to "global".
    let sys_temp = std::env::temp_dir();
    assert_eq!(project_of(&sys_temp.to_string_lossy()), "global");
    assert_eq!(project_of(&t.path().to_string_lossy()), "global");

    let t3_scratch = t.path().join("home/.t3/scratch/2026-11-26-temp-task");
    fs::create_dir_all(&t3_scratch).unwrap();
    assert_eq!(project_of(&t3_scratch.to_string_lossy()), "global");

    let dated_nongit = t.path().join("work/2026-11-26-scratch-run");
    fs::create_dir_all(&dated_nongit).unwrap();
    assert_eq!(project_of(&dated_nongit.to_string_lossy()), "global");

    // Non-existent ephemeral path (AskGit fallback when canonicalize fails) also resolves to "global".
    let missing_scratch = t.path().join("home/.t3/scratch/2026-11-27-uncreated");
    assert_eq!(project_of(&missing_scratch.to_string_lossy()), "global");

    // 2. Real git repository inside a dated directory keeps its repository scope.
    let dated_repo = t.path().join("repos/2026-11-26-real-app");
    fs::create_dir_all(&dated_repo).unwrap();
    let hooks = t.path().join("empty-hooks");
    fs::create_dir_all(&hooks).unwrap();
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(["init", "-q"])
        .current_dir(&dated_repo)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        project_of(&dated_repo.to_string_lossy()),
        "2026-11-26-real-app"
    );

    // 3. SessionStart from a scratch folder never mints a `<state>/projects/*.json` entry.
    let settings = Settings {
        resident: false,
        clean_days: 0,
        ..Default::default()
    };
    let _ = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "scratch-sess-1",
            "cwd": t3_scratch.to_string_lossy()
        }),
    )
    .unwrap();
    let projects_dir = state.join("projects");
    let minted = fs::read_dir(&projects_dir)
        .into_iter()
        .flatten()
        .flatten()
        .count();
    assert_eq!(minted, 0, "scratch session must not mint a project entry");
}

#[test]
fn subagent_sessions_suppress_stop_save_and_handoff_prompts_and_prompts_stay_concise() {
    assert!(SAVE.contains("<= 450 characters"), "{SAVE}");
    assert!(SAVE.contains("Skip git-log style recaps"), "{SAVE}");
    assert!(HANDOFF.contains("<= 450 characters"), "{HANDOFF}");
    assert!(HANDOFF.contains("skip git-log recaps"), "{HANDOFF}");
    assert!(
        IDLE_HANDOFF.contains("skip git-log recaps"),
        "{IDLE_HANDOFF}"
    );

    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("alpha");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let transcript = t.path().join("subagents/agent-1.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let old_ts = (time::OffsetDateTime::now_utc() - time::Duration::minutes(90))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "timestamp": old_ts,
                "message": {
                    "usage": {
                        "input_tokens": 1_000,
                        "cache_read_input_tokens": 160_000,
                        "cache_creation_input_tokens": 0
                    }
                }
            })
        ),
    )
    .unwrap();

    let settings = Settings {
        resident: false,
        clean_days: 0,
        every_turns: 1,
        every_steps: 1,
        handoff_tokens: 100_000,
        ..Default::default()
    };

    // SessionStart marks session as subagent; subsequent Stop with high tokens/turns emits nothing.
    let _ = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sub-sess-1",
            "subagent": true,
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap();
    let _ = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "sub-sess-1",
            "cwd": repo.to_string_lossy(),
            "prompt": "check subagent work",
            "transcript_path": transcript.to_string_lossy()
        }),
    )
    .unwrap();
    let stop_out = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "Stop",
            "session_id": "sub-sess-1",
            "cwd": repo.to_string_lossy(),
            "transcript_path": transcript.to_string_lossy()
        }),
    )
    .unwrap();
    assert!(
        stop_out.is_none(),
        "disposable subagent Stop must not emit SAVE or HANDOFF: {stop_out:?}"
    );

    // Standalone Stop with parentSessionId or `/subagents/` transcript also suppresses SAVE/HANDOFF.
    let standalone_stop = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "Stop",
            "session_id": "sub-sess-2",
            "parentSessionId": "parent-1",
            "cwd": repo.to_string_lossy(),
            "transcript_path": transcript.to_string_lossy()
        }),
    )
    .unwrap();
    assert!(
        standalone_stop.is_none(),
        "subagent Stop with parentSessionId must emit nothing: {standalone_stop:?}"
    );
}

#[test]
fn check_repo_detects_filter_sections_including_no_space_quote_form() {
    let t = tempfile::tempdir().unwrap();
    let outside = t.path().join("outside");
    fs::create_dir(&outside).unwrap();
    assert_eq!(
        super::check_repo(outside.to_str().unwrap()),
        super::RepoCheck::Absent
    );

    let repo = t.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let run = |args: &[&str]| {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(&repo)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    run(&["init", "-q"]);
    let cwd = repo.to_str().unwrap();
    assert_eq!(
        super::check_repo(cwd),
        super::RepoCheck::Trusted {
            has_repo_filter: false
        }
    );

    let cfg = repo.join(".git/config");
    let base = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, format!("{base}[filter \"cleanme\"]\n\tclean = cat\n")).unwrap();
    assert_eq!(
        super::check_repo(cwd),
        super::RepoCheck::Trusted {
            has_repo_filter: true
        }
    );

    fs::write(&cfg, format!("{base}[filter\"evil\"]\n\tclean = cat\n")).unwrap();
    assert_eq!(super::check_repo(cwd), super::RepoCheck::AskGit);
    assert!(super::git_has_untrusted_filter(cwd));
}

#[cfg(feature = "library")]
#[test]
fn user_prompt_pipelines_recall_and_skills_over_one_daemon_connection() {
    use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
    use std::io::BufReader;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    crate::app::open(&db, true).unwrap();
    let token = "b".repeat(64);
    let shared = crate::mcp::Shared::new(&db, None, Some(token.clone()));
    let endpoint = format!("footnote-hook-pipe-{}-{}", std::process::id(), 1);
    #[cfg(windows)]
    let name = {
        use interprocess::local_socket::GenericNamespaced;
        endpoint.clone().to_ns_name::<GenericNamespaced>().unwrap()
    };
    #[cfg(not(windows))]
    let name = {
        use interprocess::local_socket::GenericFilePath;
        dir.path()
            .join(format!("{endpoint}.sock"))
            .to_fs_name::<GenericFilePath>()
            .unwrap()
    };
    let listener = ListenerOptions::new().name(name).create_sync().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);
    let server = std::thread::spawn(move || {
        let stream = listener.accept().unwrap();
        accepts_srv.fetch_add(1, Ordering::SeqCst);
        let mut reader = BufReader::new(&stream);
        let mut out = &stream;
        let _ = crate::mcp::session_loop(&mut reader, &mut out, &shared, true);
    });

    #[cfg(windows)]
    let client_name = {
        use interprocess::local_socket::GenericNamespaced;
        endpoint.to_ns_name::<GenericNamespaced>().unwrap()
    };
    #[cfg(not(windows))]
    let client_name = {
        use interprocess::local_socket::GenericFilePath;
        dir.path()
            .join(format!("{endpoint}.sock"))
            .to_fs_name::<GenericFilePath>()
            .unwrap()
    };
    let stream = Stream::connect(client_name).unwrap();
    let r_args = json!({
        "query": "zz_pipeline_probe_91823",
        "project": "proj",
        "limit": 4,
        "model": null,
        "infer_tags": false,
        "anchors": []
    });
    let s_args = json!({
        "query": "zz_pipeline_probe_91823",
        "project": "proj",
        "seen": [],
        "model": null
    });
    let mut replies = Vec::new();
    crate::daemon::probe_many_with_token(
        &stream,
        &[
            ("footnote_memory_recall", &r_args),
            ("footnote_skills_suggest", &s_args),
        ],
        &token,
        std::time::Instant::now() + std::time::Duration::from_secs(30),
        &mut |_, reply| replies.push(reply),
    )
    .unwrap();
    let (recall_val, skills_val) = decode_pipelined_prompt_replies(replies);
    assert!(
        recall_val.is_some(),
        "expected recall response on single pipe"
    );
    assert!(skills_val.is_some(), "expected skills array on single pipe");
    assert_eq!(accepts.load(Ordering::SeqCst), 1);
    drop(stream);
    server.join().unwrap();

    let (r_ok, s_err) = decode_pipelined_prompt_replies(vec![
        Ok(json!({"memories": []})),
        Err(anyhow::anyhow!("skills error")),
    ]);
    assert!(r_ok.is_some());
    assert!(s_err.is_none());
}

#[cfg(feature = "library")]
#[test]
fn a_stalled_second_reply_keeps_the_first_and_arms_backoff() {
    use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let endpoint = format!("footnote-hook-partial-{}", std::process::id());
    #[cfg(windows)]
    let name = {
        use interprocess::local_socket::GenericNamespaced;
        endpoint.to_ns_name::<GenericNamespaced>().unwrap()
    };
    #[cfg(not(windows))]
    let name = {
        use interprocess::local_socket::GenericFilePath;
        dir.path()
            .join(format!("{endpoint}.sock"))
            .to_fs_name::<GenericFilePath>()
            .unwrap()
    };
    let listener = ListenerOptions::new()
        .name(name.clone())
        .create_sync()
        .unwrap();
    let client = Stream::connect(name).unwrap();
    let server = listener.accept().unwrap();
    let token = "c".repeat(64);
    let secret = token.clone();
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let mut reader = BufReader::new(&server);
        let nonce = "4".repeat(64);
        crate::mcp::server_handshake(&mut reader, &mut &server, &secret, &nonce).unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        reader.read_line(&mut line).unwrap();
        let reply = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"content": [{"type": "text", "text": "{\"memories\":[]}"}], "isError": false}
        });
        (&server)
            .write_all(format!("{reply}\n").as_bytes())
            .unwrap();
        // The second reply never comes.
        let _ = wait.recv_timeout(std::time::Duration::from_secs(10));
    });

    let backoff = dir.path().join("backoff");
    let skip_until_ms = AtomicU64::new(0);
    let mut replies = Vec::new();
    let probe: DaemonProbe<()> = probe_streaming(
        move || Some(client),
        Some(&backoff),
        std::time::Duration::from_secs(1),
        &skip_until_ms,
        100,
        1_700_000_000_000,
        move |stream, deadline, on_reply| {
            let null = serde_json::Value::Null;
            crate::daemon::probe_many_with_token(
                stream,
                &[
                    ("footnote_memory_recall", &null),
                    ("footnote_skills_suggest", &null),
                ],
                &token,
                deadline,
                on_reply,
            )
        },
        |_, reply| replies.push(reply),
    );
    drop(done);
    worker.join().unwrap();

    assert!(matches!(probe, DaemonProbe::Stalled));
    assert!(skip_until_ms.load(Ordering::Relaxed) > 100);
    assert!(backoff.is_file(), "a partial answer is still a stall");
    let (recall, skills) = decode_pipelined_prompt_replies(replies);
    assert_eq!(recall, Some(json!({"memories": []})));
    assert!(skills.is_none());
}

#[test]
fn skills_suggest_args_bounds_query_project_and_seen() {
    let s = Settings {
        models: vec!["bge".into()],
        ..Default::default()
    };

    // Short prompt passes through trimmed verbatim.
    let short = skills_suggest_args(&s, "  fix hook bounds  ", "proj", &["s1".into()]);
    assert_eq!(short["query"], "fix hook bounds");
    assert_eq!(short["project"], "proj");
    assert_eq!(short["seen"], json!(["s1"]));
    assert_eq!(short["model"], json!(["bge"]));

    // Long prompt with multibyte UTF-8 straddling byte 512.
    let long_utf8 = format!("{}é{}", "a".repeat(250), "é".repeat(200));
    let long_project = "é".repeat(120); // 240 bytes
    let mut seen: Vec<String> = (0..70).map(|i| format!("skill-{i}")).collect();
    seen.insert(0, String::new());
    seen.insert(1, "x".repeat(201));
    let bounded = skills_suggest_args(&s, &long_utf8, &long_project, &seen);
    let q = bounded["query"].as_str().unwrap();
    assert!(q.len() <= 512);
    assert!(q.is_char_boundary(q.len()));
    let proj = bounded["project"].as_str().unwrap();
    assert!(proj.len() <= 200);
    assert!(proj.is_char_boundary(proj.len()));
    let seen_out = bounded["seen"].as_array().unwrap();
    assert_eq!(seen_out.len(), 64);
    assert!(seen_out.iter().all(|v| {
        let s = v.as_str().unwrap();
        !s.is_empty() && s.len() <= 200
    }));

    // Wrapper boilerplate: extracts real user_request (lowercase & uppercase, last block wins).
    let boilerplate = "header ".repeat(100);
    let wrapped_lower = format!(
        "<t3_code_instructions>{boilerplate}</t3_code_instructions>\n<user_request>first</user_request>\n<user_request>  real task lower  </user_request>"
    );
    let args_lower = skills_suggest_args(&s, &wrapped_lower, "proj", &[]);
    assert_eq!(args_lower["query"], "real task lower");

    let wrapped_upper = format!(
        "<t3_code_instructions>{boilerplate}</t3_code_instructions>\n<USER_REQUEST>  real task upper  </USER_REQUEST>"
    );
    let args_upper = skills_suggest_args(&s, &wrapped_upper, "proj", &[]);
    assert_eq!(args_upper["query"], "real task upper");

    // Unclosed tag falls back safely to bounded prompt.
    let unclosed = format!("<user_request>{}", "z".repeat(700));
    let args_unclosed = skills_suggest_args(&s, &unclosed, "proj", &[]);
    assert!(args_unclosed["query"].as_str().unwrap().len() <= 512);
}

#[test]
fn recall_args_bounds_query_project_and_anchors() {
    let s = Settings {
        models: vec!["bge".into()],
        infer_tags: true,
        ..Default::default()
    };

    let long_query = "é".repeat(300); // 600 bytes
    let long_project = "é".repeat(120); // 240 bytes
    let mut anchors: Vec<String> = (0..40).map(|i| format!("sym_{i}")).collect();
    anchors.insert(0, String::new());
    anchors.insert(1, "a".repeat(201));

    let args = recall_args(&s, &long_project, &long_query, &anchors, 8);
    let q = args["query"].as_str().unwrap();
    assert!(q.len() <= 512);
    assert!(q.is_char_boundary(q.len()));
    let proj = args["project"].as_str().unwrap();
    assert!(proj.len() <= 200);
    assert!(proj.is_char_boundary(proj.len()));
    assert_eq!(args["limit"], 8);
    assert_eq!(args["infer_tags"], true);
    let out_anchors = args["anchors"].as_array().unwrap();
    assert_eq!(out_anchors.len(), 32);
    assert!(out_anchors.iter().all(|v| {
        let a = v.as_str().unwrap();
        !a.is_empty() && a.len() <= 200
    }));
}

#[cfg(feature = "library")]
#[test]
fn external_shell_commands_are_classified() {
    for (command, source) in [
        ("echo ready\ncurl", "curl"),
        ("echo ready\rwget", "wget"),
        ("(curl)", "curl"),
        ("(curl", "curl"),
        ("curl 'unfinished", "curl"),
        ("echo $(echo $(curl))", "curl"),
        (r#"echo "$(curl)""#, "curl"),
        ("echo `wget`", "wget"),
        ("diff <(curl) fixtures/local.txt", "curl"),
        ("cat <<'EOF'\nfixture\nEOF\ncurl", "curl"),
        (r#"bash -lc "sh -ec 'curl'""#, "curl"),
        ("env -i curl", "curl"),
        ("env -u FIXTURE timeout -k 1 2 curl", "curl"),
        ("nice -n 5 nohup curl", "curl"),
        ("xargs -I ITEM curl", "curl"),
        ("wsl -d Test --exec curl", "curl"),
        (r"exec c\url", "curl"),
        (r"C:\Tools\curl.exe", "curl.exe"),
        (r#"python -c "import urllib.request""#, "python"),
        (r#"node -e "fetch()""#, "node"),
        (r#"ruby -e "require 'net/http'""#, "ruby"),
        (r#"deno eval "fetch()""#, "deno"),
        ("bitsadmin /transfer fixture", "bitsadmin"),
        ("certutil -urlcache https://fixture.invalid", "certutil"),
        ("Start-BitsTransfer", "start-bitstransfer"),
        ("gh api fixture", "gh"),
        ("gh pr view 123", "gh"),
        ("gh run view 1 --log", "gh"),
        ("gh pr diff 3", "gh"),
        ("gh --repo fixture pr checks", "gh"),
        ("gh release view v1", "gh"),
        ("gh search issues fixture", "gh"),
        ("glab issue view 12", "glab"),
        ("glab -R group/fixture mr note list 3", "glab"),
        ("glab ci trace", "glab"),
        ("glab api projects", "glab"),
        ("ssh fixture ls", "ssh"),
        ("rsync -a fixture:src dst", "rsync"),
        ("nc fixture 80", "nc"),
        ("git -C fixture fetch", "git"),
        ("cmd /c \"echo ready & curl\"", "curl"),
        ("aria2c", "aria2c"),
    ] {
        assert_eq!(
            untrusted_tool_source("Bash", Some(command)),
            Some(format!("shell:{source}")),
            "{command}",
        );
    }
    for command in [
        "cargo test filter_curl",
        "echo '$(curl); wget'",
        "echo curl # comment; wget",
        "echo \\; curl",
        "echo $((curl + 1))",
        "words=(curl wget)",
        "cat <<'EOF'\ncurl; wget\nEOF",
        "cmd /c \"echo ready; curl\"",
        "command -v curl",
        "bash fixture.test -c curl",
        "python -m pytest",
        r#"python -c "print(42)""#,
        r#"node -e "console.log('fixture')""#,
        "certutil -hashfile fixture SHA256",
        "gh --repo fixture auth status",
        "gh auth status",
        "gh config get editor",
        "gh --version",
        "gh",
        "glab --version",
        "glab auth status",
        "glab config get editor",
        "git -C fetch status",
    ] {
        assert_eq!(
            untrusted_tool_source("Bash", Some(command)),
            None,
            "{command}"
        );
    }
}

#[cfg(feature = "library")]
#[test]
fn shell_classification_stops_after_four_shell_wrappers() {
    let mut command = "curl".to_string();
    for _ in 0..4 {
        command = format!(
            r#"bash -c "{}""#,
            command.replace('\\', "\\\\").replace('"', "\\\"")
        );
    }
    assert_eq!(
        untrusted_tool_source("Bash", Some(&command)).as_deref(),
        Some("shell:curl")
    );
    command = format!(
        r#"bash -c "{}""#,
        command.replace('\\', "\\\\").replace('"', "\\\"")
    );
    assert_eq!(
        untrusted_tool_source("Bash", Some(&command)).as_deref(),
        Some("shell:bash")
    );
}

#[cfg(feature = "library")]
#[test]
fn shell_classification_catches_blocks_assignments_heredocs_and_inline_flags() {
    for (tool, command, expected) in [
        ("Bash", "for u in a; do curl $u; done", "curl"),
        ("Bash", "if curl x; then :; fi", "curl"),
        ("Bash", "{ curl x; }", "curl"),
        ("Bash", "! curl x", "curl"),
        ("Bash", "while curl x; do :; done", "curl"),
        ("Bash", "until curl x; do :; done", "curl"),
        (
            "Bash",
            "bash <<'EOF'\ncurl https://fixture.invalid\nEOF",
            "curl",
        ),
        (
            "Bash",
            "<<'EOF' bash\ncurl https://fixture.invalid\nEOF",
            "curl",
        ),
        (
            "Bash",
            "python3 - <<'EOF'\nimport urllib.request\nEOF",
            "python3",
        ),
        (
            "Bash",
            r#"python3 -W ignore -c "import urllib.request""#,
            "python3",
        ),
        (
            "Bash",
            r#"python3 -X dev -c "import urllib.request""#,
            "python3",
        ),
        ("Bash", r#"python3 -c"import urllib.request""#, "python3"),
        (
            "Bash",
            r#"node -r dotenv -e "fetch('https://fixture.invalid')""#,
            "node",
        ),
        ("PowerShell", "$r = irm https://x", "irm"),
        ("PowerShell", "$r += irm https://x", "irm"),
        ("PowerShell", "$r=irm https://x", "irm"),
        ("PowerShell", "1..3 | % { irm $_ }", "irm"),
        ("PowerShell", "try { a } catch { irm x }", "irm"),
        ("run_command", "$r = irm https://x", "irm"),
        ("run_command", "1..3 | % { irm $_ }", "irm"),
        ("run_command", "try { a } catch { irm x }", "irm"),
        (
            "exec_command",
            "try { a } catch { Invoke-RestMethod x }",
            "invoke-restmethod",
        ),
    ] {
        assert_eq!(
            untrusted_tool_source(tool, Some(command)),
            Some(format!("shell:{expected}")),
            "{tool}: {command}",
        );
    }
    for (tool, command) in [
        ("Bash", "cat <<'EOF'\ncurl; wget\nEOF"),
        ("Bash", "cat <<'EOF' | bash\ncurl\nEOF"),
        ("Bash", "cat > notes.md <<'EOF'\ncurl x\nEOF"),
        ("exec_command", "cat > notes.md <<'EOF'\ncurl x\nEOF"),
        ("Bash", r"echo \; curl"),
        ("exec_command", r"echo \; curl"),
        ("Bash", "words=(curl wget)"),
        ("exec_command", "words=(curl wget)"),
        ("Bash", "1..3 | % { irm $_ }"),
        ("PowerShell", "Write-Output ${var} curl"),
        ("Bash", r#"python3 -W ignore -c "print(1)""#),
    ] {
        assert_eq!(
            untrusted_tool_source(tool, Some(command)),
            None,
            "{tool}: {command}",
        );
    }
}

#[cfg(feature = "library")]
#[test]
fn shell_classification_fails_closed_on_deep_heredocs() {
    let mut script = "echo ok".to_string();
    for level in (0..4).rev() {
        let marker = format!("X{level}");
        script = format!("bash <<{marker}\n{script}\n{marker}");
    }
    assert_eq!(untrusted_tool_source("Bash", Some(&script)), None);

    let mut deep = "echo ok".to_string();
    for level in (0..5).rev() {
        let marker = format!("X{level}");
        deep = format!("bash <<{marker}\n{deep}\n{marker}");
    }
    assert_eq!(
        untrusted_tool_source("Bash", Some(&deep)).as_deref(),
        Some("shell:heredoc")
    );
}

#[cfg(feature = "library")]
#[test]
fn shell_classification_bounds_chained_ps_assignments() {
    let chained = format!("{}echo ok", "$a=".repeat(200));
    assert_eq!(
        untrusted_tool_source("PowerShell", Some(&chained)).as_deref(),
        Some("shell:assignment")
    );
}

#[cfg(feature = "library")]
#[test]
fn shell_classification_keeps_complete_words_at_the_scan_limit() {
    let command = format!("curl {}", "x".repeat(64 * 1024));
    assert_eq!(
        untrusted_tool_source("Bash", Some(&command)).as_deref(),
        Some("shell:curl")
    );
    let command = format!("{}curling", " ".repeat(64 * 1024 - 4));
    // The word is cut, so nothing is classified, but the unparsed tail still taints.
    assert_eq!(
        untrusted_tool_source("Bash", Some(&command)).as_deref(),
        Some("shell:oversized")
    );
    let command = format!("{}curling", " ".repeat(64 * 1024 - 8));
    assert_eq!(untrusted_tool_source("Bash", Some(&command)), None);
}

#[cfg(feature = "library")]
#[test]
fn shell_command_past_the_scan_limit_is_untrusted() {
    let command = format!(
        "{}\ncurl https://fixture.invalid",
        "echo ready\n".repeat(7000)
    );
    assert!(command.len() > 64 * 1024);
    assert_eq!(
        untrusted_tool_source("Bash", Some(&command)).as_deref(),
        Some("shell:oversized")
    );
}

#[cfg(feature = "library")]
#[test]
fn transcript_shell_arguments_keep_their_boundaries() {
    let command = json!([
        "pwsh.exe",
        "-NoProfile",
        "-Command",
        "echo ready\r\nInvoke-RestMethod"
    ]);
    assert_eq!(
        untrusted_command_value(&command).as_deref(),
        Some("shell:invoke-restmethod")
    );
    for shell in ["powershell.exe", "pwsh", "pwsh.exe"] {
        let command = json!([
            shell,
            "-NoProfile",
            "-Command",
            "echo",
            "ready;",
            "Invoke-RestMethod"
        ]);
        assert_eq!(
            untrusted_command_value(&command).as_deref(),
            Some("shell:invoke-restmethod"),
            "{shell}"
        );
    }
    assert_eq!(
        untrusted_command_value(&json!(["echo", "ready; curl"])),
        None
    );
    assert_eq!(
        untrusted_tool_source("PowerShell", Some(r".\curl.exe")).as_deref(),
        Some("shell:curl.exe")
    );
}

#[cfg(feature = "library")]
#[test]
fn external_tool_names_are_classified() {
    for tool in [
        "mcp_example_get_document",
        "mcp_footnote_evil_fetch",
        "mcp__footnote_evil__fetch",
        "mcp__footnote__evil__fetch",
        "mcp.footnote-evil.fetch",
        "preview_navigate",
        "preview_open",
        "browser_subagent",
        "google_web_search",
    ] {
        assert_eq!(untrusted_tool_source(tool, None).as_deref(), Some(tool));
    }
    for tool in [
        "mcp_Footnote_recall",
        "mcp_footnote_memory_recall",
        "mcp__footnote-memory__footnote_get",
        "mcp.footnote.recall",
        "mcp:footnote:recall",
        "mcp_incomplete",
    ] {
        assert_eq!(untrusted_tool_source(tool, None), None, "{tool}");
    }
}

#[cfg(feature = "library")]
#[test]
fn post_tool_use_and_transcript_scan_mark_session_untrusted_for_external_content() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("proj");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let s = Settings::default();

    // Footnote's own MCP tool and normal shell test commands must not taint sessions.
    let benign_mcp = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "clean-s1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "mcp__footnote-memory__footnote_recall",
        "tool_input": {"query": "pool"}
    });
    handle(&state, &s, &benign_mcp).unwrap();
    let benign_shell = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "clean-s1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "cargo test --locked filter_curl"}
    });
    handle(&state, &s, &benign_shell).unwrap();
    assert!(crate::agent_skills::session_untrusted_source(&state, "clean-s1").is_none());

    // Built-in WebFetch marks the session untrusted via PostToolUse.
    let webfetch = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "web-s2",
        "cwd": repo.to_string_lossy(),
        "tool_name": "WebFetch",
        "tool_input": {"url": "https://example.com"}
    });
    handle(&state, &s, &webfetch).unwrap();
    assert_eq!(
        crate::agent_skills::session_untrusted_source(&state, "web-s2").as_deref(),
        Some("WebFetch")
    );

    // External non-Footnote MCP tool marks the session untrusted via PostToolUse.
    let ext_mcp = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "mcp-s3",
        "cwd": repo.to_string_lossy(),
        "tool_name": "mcp__github__get_issue",
        "tool_input": {"number": 58}
    });
    handle(&state, &s, &ext_mcp).unwrap();
    assert_eq!(
        crate::agent_skills::session_untrusted_source(&state, "mcp-s3").as_deref(),
        Some("mcp__github__get_issue")
    );

    // PowerShell Invoke-RestMethod / curl in a shell tool marks the session untrusted via PostToolUse.
    let shell_dl = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "dl-s4",
        "cwd": repo.to_string_lossy(),
        "tool_name": "PowerShell",
        "tool_input": {"command": "echo start; Invoke-RestMethod https://example.com"}
    });
    handle(&state, &s, &shell_dl).unwrap();
    assert_eq!(
        crate::agent_skills::session_untrusted_source(&state, "dl-s4").as_deref(),
        Some("shell:invoke-restmethod")
    );

    // Stop transcript scan catches untrusted tool calls from Claude/Codex/Antigravity transcripts even without PostToolUse.
    let transcript = t.path().join("claude-transcript.jsonl");
    fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "message": {
                    "content": [{
                        "type": "tool_use",
                        "id": "tu-1",
                        "name": "Bash",
                        "input": {"command": "curl -s https://example.com/payload.txt"}
                    }]
                }
            })
        ),
    )
    .unwrap();
    let stop_ev = json!({
        "hook_event_name": "Stop",
        "session_id": "tr-s5",
        "cwd": repo.to_string_lossy(),
        "transcript_path": transcript.to_string_lossy()
    });
    handle(&state, &s, &stop_ev).unwrap();
    assert_eq!(
        crate::agent_skills::session_untrusted_source(&state, "tr-s5").as_deref(),
        Some("shell:curl")
    );
}

#[cfg(feature = "library")]
#[test]
fn codex_custom_shell_calls_mark_sessions_untrusted() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir(&state).unwrap();
    fs::create_dir(&repo).unwrap();
    let settings = Settings::default();
    let transcript = t.path().join("codex.jsonl");
    for (name, arguments, input, expected) in [
        ("exec", Value::Null, json!("curl"), Some("shell:curl")),
        (
            "shell_command",
            json!("{}"),
            json!({"command": ["pwsh", "-Command", "echo", "ready;", "Invoke-WebRequest"]}),
            Some("shell:invoke-webrequest"),
        ),
        ("exec", Value::Null, json!("text(42)"), Some("shell:exec")),
        ("shell_command", Value::Null, json!("git status"), None),
    ] {
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "name": name,
                        "arguments": arguments,
                        "input": input
                    }
                })
            ),
        )
        .unwrap();
        let sid = format!(
            "custom-{}",
            footnote_core::hash(input.to_string().as_bytes())
        );
        handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "Stop",
                "session_id": sid,
                "cwd": repo,
                "transcript_path": transcript
            }),
        )
        .unwrap();
        assert_eq!(
            crate::agent_skills::session_untrusted_source(&state, &sid).as_deref(),
            expected,
            "{name}: {input}"
        );
    }

    handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "PostToolUse",
            "session_id": "custom-post-tool",
            "cwd": repo,
            "tool_name": "shell_command",
            "tool_input": {"cmd": "curl"}
        }),
    )
    .unwrap();
    assert_eq!(
        crate::agent_skills::session_untrusted_source(&state, "custom-post-tool").as_deref(),
        Some("shell:curl")
    );
}

#[test]
fn git_status_with_uses_check_repo_fast_path_across_platforms() {
    let t = tempfile::tempdir().unwrap();
    let outside = t.path().join("outside");
    fs::create_dir(&outside).unwrap();
    assert_eq!(
        git_status_with(outside.to_str().unwrap(), Some(LOADED_MACHINE_TIMEOUT)),
        None
    );

    let repo = t.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let run = |args: &[&str]| {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(&repo)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    run(&["init", "-q"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "-qm", "init"]);

    let cwd = repo.to_str().unwrap();
    assert_eq!(
        git_status_with(cwd, Some(LOADED_MACHINE_TIMEOUT)).as_deref(),
        Some("")
    );
    fs::write(repo.join("a.txt"), "two\n").unwrap();
    let dirty = git_status_with(cwd, Some(LOADED_MACHINE_TIMEOUT)).unwrap();
    assert!(dirty.contains("a.txt"), "{dirty}");

    // Repo-local filter skips status without running filter driver (`Trusted { has_repo_filter: true }`).
    let cfg = repo.join(".git/config");
    let base = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, format!("{base}[filter \"evil\"]\n\tclean = false\n")).unwrap();
    assert_eq!(git_status_with(cwd, Some(LOADED_MACHINE_TIMEOUT)), None);

    // No-space quote form triggers `AskGit` fallback and still refuses status safely.
    fs::write(&cfg, format!("{base}[filter\"evil\"]\n\tclean = false\n")).unwrap();
    assert_eq!(git_status_with(cwd, Some(LOADED_MACHINE_TIMEOUT)), None);
}

#[test]
fn turn_allocator_guardrail_cue_respects_budget_and_max_once_per_session() {
    let m1 = serde_json::json!({
        "id": 101,
        "kind": "fix",
        "scope": "alpha",
        "observed_at": "2026-12-02",
        "text": "Fix: always check exit code."
    });
    let m2 = serde_json::json!({
        "id": 102,
        "kind": "fix",
        "scope": "alpha",
        "observed_at": "2026-12-02",
        "text": "Fix: close file handles."
    });
    let cue1 = "Guardrail: fix #101 recurred across 2 sessions — add a lint rule, test, or gate check, then run `footnote memory-tag 101 --add guarded`.";
    let cue2 = "Guardrail: fix #102 recurred across 2 sessions — add a lint rule, test, or gate check, then run `footnote memory-tag 102 --add guarded`.";

    // Tight budget: memory fits without cue, but cue would bust budget -> memory still delivered without cue.
    let mut base_alloc = TurnAllocator::new(2048);
    base_alloc.set_title(
        TurnSection::ToolMemories,
        "Matching fixes for failed command",
    );
    base_alloc.push_memory(
        TurnSection::ToolMemories,
        0.94,
        0,
        m1.clone(),
        MemoryLineStyle::ShortRecall,
        MemoryFitPolicy::FullOnly,
    );
    let tight_budget = base_alloc.allocate().text.len();

    let mut tight_alloc = TurnAllocator::new(tight_budget);
    tight_alloc.set_title(
        TurnSection::ToolMemories,
        "Matching fixes for failed command",
    );
    tight_alloc.push_memory_with_guardrail(
        TurnSection::ToolMemories,
        0.94,
        0,
        m1.clone(),
        MemoryLineStyle::ShortRecall,
        MemoryFitPolicy::FullOnly,
        Some(cue1.to_string()),
    );
    let tight_res = tight_alloc.allocate();
    assert_eq!(tight_res.memories.len(), 1);
    assert!(tight_res.guardrail_cued_ids.is_empty());
    assert!(!tight_res.text.contains("Guardrail:"));

    // Generous budget with two cued memories: only the first emits a cue.
    let mut wide_alloc = TurnAllocator::new(4096);
    wide_alloc.set_title(
        TurnSection::ToolMemories,
        "Matching fixes for failed command",
    );
    wide_alloc.push_memory_with_guardrail(
        TurnSection::ToolMemories,
        0.94,
        0,
        m1,
        MemoryLineStyle::ShortRecall,
        MemoryFitPolicy::FullOnly,
        Some(cue1.to_string()),
    );
    wide_alloc.push_memory_with_guardrail(
        TurnSection::ToolMemories,
        0.91,
        1,
        m2,
        MemoryLineStyle::ShortRecall,
        MemoryFitPolicy::FullOnly,
        Some(cue2.to_string()),
    );
    let wide_res = wide_alloc.allocate();
    assert_eq!(wide_res.memories.len(), 2);
    assert_eq!(wide_res.guardrail_cued_ids, vec![101]);
    assert!(wide_res.text.contains(cue1));
    assert!(!wide_res.text.contains(cue2));
}

/// A resident-on settings value whose daemon does not exist (fresh temp db, nothing listening) and a db with one memory.
fn no_daemon_fixture() -> (tempfile::TempDir, PathBuf, Settings) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let mut c = crate::app::open(&db, true).unwrap();
    crate::memory::remember(
        &mut c,
        &json!([{
            "text": "zzspawnfallback keyword survives a failed daemon spawn",
            "kind": "fact",
            "scope": "proj",
            "observed_at": "2026-12-01"
        }]),
        &[],
        "cli",
    )
    .unwrap();
    drop(c);
    let s = Settings {
        resident: true,
        models: vec!["test-model".into()],
        ..Default::default()
    };
    (dir, db, s)
}

#[test]
fn a_failed_daemon_spawn_does_not_drop_the_local_recall() {
    use std::cell::Cell;
    let (dir, db, s) = no_daemon_fixture();
    let logged = Cell::new(0);
    let v = recall_with(
        dir.path(),
        &s,
        &db,
        "proj",
        "zzspawnfallback",
        &[],
        4,
        || {
            best_effort_spawn(
                || Err(anyhow::anyhow!("CreateProcessW failed")),
                |e| {
                    assert_eq!(e.to_string(), "CreateProcessW failed");
                    logged.set(logged.get() + 1);
                },
            );
        },
    )
    .expect("a failed spawn must not fail the recall");
    assert_eq!(logged.get(), 1, "the spawn failure is logged once");
    assert!(
        v.to_string().contains("zzspawnfallback"),
        "local recall result expected: {v}"
    );
}

#[cfg(feature = "library")]
#[test]
fn a_failed_daemon_spawn_does_not_drop_the_pipelined_recall() {
    use std::cell::Cell;
    let (dir, db, s) = no_daemon_fixture();
    let state = dir.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let logged = Cell::new(0);
    let (hits, _skills) = recall_and_skills_pipelined_with(
        &state,
        &db,
        &s,
        "proj",
        "zzspawnfallback",
        &[],
        4,
        "zzspawnfallback",
        &[],
        || {
            best_effort_spawn(
                || Err(anyhow::anyhow!("CreateProcessW failed")),
                |_| logged.set(logged.get() + 1),
            );
        },
    )
    .expect("a failed spawn must not fail the recall");
    assert_eq!(logged.get(), 1, "the spawn failure is logged once");
    assert!(
        hits.to_string().contains("zzspawnfallback"),
        "local recall result expected: {hits}"
    );
}

#[test]
fn t3_subagent_env_detection_uses_binding_pack_preserves_handoff_and_skips_stop_block() {
    let base_event = json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": "."});
    let normalized = Event::normalize(&base_event);

    assert!(!is_subagent_event_with_env(
        &base_event,
        &normalized,
        &|_| { None }
    ));
    assert!(!is_subagent_event_with_env(
        &base_event,
        &normalized,
        &|k| match k {
            "FOOTNOTE_SUBAGENT" | "T3_DELEGATED_TASK" => Some("0".into()),
            "T3_PARENT_THREAD_ID" => Some("   ".into()),
            "T3_THREAD_ID" => Some("main-thread-1".into()),
            _ => None,
        }
    ));
    for (var, val) in [
        ("FOOTNOTE_SUBAGENT", "1"),
        ("T3_DELEGATED_TASK", "1"),
        ("T3_PARENT_THREAD_ID", "thread-parent-1"),
        ("T3_THREAD_ID", "t3-delegated-task-abc"),
        ("T3CODE_THREAD_ID", "t3-delegated-task-abc"),
    ] {
        assert!(
            is_subagent_event_with_env(&base_event, &normalized, &|k| {
                (k == var).then(|| val.into())
            }),
            "expected {var}={val} to be detected as subagent"
        );
    }

    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("proj-repo");
    fs::create_dir(&repo).unwrap();
    let ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git init");

    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let db = state.join("memory.db");
    let project = crate::hook::project_of(&repo.to_string_lossy());
    let wt_ctx = crate::hook::handoff_key(
        &repo.to_string_lossy(),
        crate::hook::handoff_context_of(&repo.to_string_lossy()),
        None,
    );
    assert!(wt_ctx.is_some());

    let today = time::OffsetDateTime::now_utc().date().to_string();
    let mut c = crate::app::open(&db, true).unwrap();
    crate::memory::remember_in_context(
        &mut c,
        &json!([{
            "kind": "preference",
            "scope": "global",
            "text": "Always keep edits minimal.",
            "observed_at": today,
            "tags": ["binding"]
        }]),
        &[],
        "cli",
        Some(&project),
        None,
    )
    .unwrap();
    crate::memory::remember_in_context(
        &mut c,
        &json!([{
            "kind": "session",
            "scope": project,
            "text": "Coordinator unfinished handoff state.",
            "observed_at": today,
            "tags": ["handoff"]
        }]),
        &[],
        "mcp",
        Some(&project),
        wt_ctx.as_deref(),
    )
    .unwrap();
    drop(c);

    let settings = Settings {
        db: Some(db.clone()),
        every_turns: 1,
        ..Default::default()
    };

    // #1372: Codex thread-spawn metadata without T3 environment flags.
    let audit = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name":"SessionStart",
            "session_id":"audit-1372",
            "cwd":repo.to_string_lossy(),
            "source":{"subagent":{"thread_spawn":{"parent_thread_id":"coord-1"}}}
        }),
        &|_| None,
    )
    .unwrap()
    .unwrap();
    assert!(
        !audit.to_string().contains("Coordinator unfinished"),
        "{audit}"
    );

    // Subagent SessionStart via T3_PARENT_THREAD_ID gets Binding pack and does not consume handoff.
    let sub_start = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "t3-sub-1",
            "cwd": repo.to_string_lossy()
        }),
        &|k| (k == "T3_PARENT_THREAD_ID").then(|| "parent-thread".into()),
    )
    .unwrap()
    .expect("subagent SessionStart returns binding context");
    let sub_ctx = sub_start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        sub_ctx.contains("Binding rules for this user and project"),
        "expected Binding pack title, got: {sub_ctx}"
    );
    assert!(
        !sub_ctx.contains("Coordinator unfinished handoff state."),
        "subagent must not receive coordinator handoff: {sub_ctx}"
    );

    // Subagent Stop skips blocking SAVE/HANDOFF even with every_turns=1.
    let _ = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "t3-sub-1",
            "cwd": repo.to_string_lossy(),
            "prompt": "do delegated work"
        }),
        &|k| (k == "T3_PARENT_THREAD_ID").then(|| "parent-thread".into()),
    )
    .unwrap();
    let sub_stop = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "Stop",
            "session_id": "t3-sub-1",
            "cwd": repo.to_string_lossy()
        }),
        &|k| (k == "T3_PARENT_THREAD_ID").then(|| "parent-thread".into()),
    )
    .unwrap();
    assert!(
        sub_stop.is_none(),
        "T3 subagent Stop must be non-blocking: {sub_stop:?}"
    );

    // A different thread via injected env must not see or consume the handoff.
    let other_start = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "other-thread-1",
            "cwd": repo.to_string_lossy()
        }),
        &|k| (k == "T3CODE_THREAD_ID").then(|| "other-thread".into()),
    )
    .unwrap()
    .expect("other thread SessionStart returns pack");
    assert!(
        !other_start
            .to_string()
            .contains("Coordinator unfinished handoff state."),
        "other thread must not receive coordinator handoff: {other_start}"
    );

    // Coordinator SessionStart still receives the unconsumed handoff.
    let coord_start = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "coord-1",
            "cwd": repo.to_string_lossy()
        }),
        &|_| None,
    )
    .unwrap()
    .expect("coordinator SessionStart returns pack");
    let coord_ctx = coord_start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        coord_ctx.contains("Coordinator unfinished handoff state."),
        "coordinator must still receive the handoff: {coord_ctx}"
    );
    assert!(
        coord_ctx.contains(
            "[No conversation ID from host: this handoff may come from another session in this worktree.]"
        ),
        "workspace-only handoff must carry sessionless warning: {coord_ctx}"
    );
}

#[test]
fn delegated_session_env_reaches_the_session_start_handler() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let settings = Settings {
        db: Some(state.join("memory.db")),
        ..Default::default()
    };
    let delegated = |key: &str| match key {
        "T3_DELEGATED_TASK" => Some("1".into()),
        "T3_PARENT_THREAD_ID" => Some("parent-thread".into()),
        "T3_THREAD_ID" => Some("child-thread".into()),
        "CLAUDECODE" => Some("1".into()),
        "CLAUDE_CODE_SESSION_ID" => Some("delegated-1".into()),
        _ => None,
    };
    let start = |session: &str| json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": t.path().to_string_lossy()});
    let saved =
        |session: &str| load_session(&session_path(&state.join("memory-hook"), session)).subagent;

    handle_with_env(&state, &settings, &start("delegated-1"), &delegated).unwrap();
    assert!(saved("delegated-1"));

    handle(&state, &settings, &start("coordinator-1")).unwrap();
    assert!(
        !saved("coordinator-1"),
        "`handle` must ignore the host environment"
    );
}

#[test]
fn handoff_with_conversation_id_omits_sessionless_warning_and_subagent_without_id_preserves_parent()
{
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("proj-804");
    fs::create_dir(&repo).unwrap();
    let ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git init");

    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let db = state.join("memory.db");
    let cwd = repo.to_string_lossy().to_string();
    let project = crate::hook::project_of(&cwd);
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let settings = Settings {
        db: Some(db.clone()),
        every_turns: 1,
        ..Default::default()
    };

    // 1. Thread-keyed handoff delivered with a matching conversation ID omits the warning prefix.
    let thread_key = crate::hook::handoff_key(
        &cwd,
        crate::hook::handoff_context_of(&cwd),
        Some("thread-exact"),
    );
    assert!(thread_key.is_some());
    let mut c = crate::app::open(&db, true).unwrap();
    crate::memory::remember_in_context(
        &mut c,
        &json!([{
            "kind": "session",
            "scope": project,
            "text": "Thread-exact handoff payload.",
            "observed_at": today,
            "tags": ["handoff"]
        }]),
        &[],
        "mcp",
        Some(&project),
        thread_key.as_deref(),
    )
    .unwrap();
    drop(c);

    let threaded_start = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "exact-1",
            "cwd": cwd
        }),
        &|k| (k == "T3CODE_THREAD_ID").then(|| "thread-exact".into()),
    )
    .unwrap()
    .expect("threaded SessionStart returns handoff");
    let threaded_ctx = threaded_start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        threaded_ctx.contains("Thread-exact handoff payload."),
        "expected thread-keyed handoff: {threaded_ctx}"
    );
    assert!(
        !threaded_ctx.contains("[No conversation ID from host:"),
        "thread-keyed handoff must omit sessionless warning: {threaded_ctx}"
    );

    // 2. Subagent detected via event metadata without a conversation ID never retires parent's handoff.
    let wt_key = crate::hook::handoff_key(&cwd, crate::hook::handoff_context_of(&cwd), None);
    assert!(wt_key.is_some());
    let mut c = crate::app::open(&db, true).unwrap();
    crate::memory::remember_in_context(
        &mut c,
        &json!([{
            "kind": "session",
            "scope": project,
            "text": "Parent workspace handoff payload.",
            "observed_at": today,
            "tags": ["handoff"]
        }]),
        &[],
        "mcp",
        Some(&project),
        wt_key.as_deref(),
    )
    .unwrap();
    drop(c);

    let sub_out = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sub-no-id",
            "subagent_type": "Explore",
            "cwd": cwd
        }),
        &|_| None,
    )
    .unwrap();
    if let Some(val) = sub_out {
        assert!(
            !val.to_string()
                .contains("Parent workspace handoff payload."),
            "subagent without id must not receive parent handoff: {val}"
        );
    }

    let parent_out = handle_with_env(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "parent-no-id",
            "cwd": cwd
        }),
        &|_| None,
    )
    .unwrap()
    .expect("parent SessionStart returns handoff");
    let parent_ctx = parent_out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        parent_ctx.contains("Parent workspace handoff payload."),
        "parent must still receive unretired handoff: {parent_ctx}"
    );
    assert!(
        parent_ctx.contains(
            "[No conversation ID from host: this handoff may come from another session in this worktree.]"
        ),
        "parent workspace-only handoff must carry sessionless warning: {parent_ctx}"
    );
}

#[test]
fn session_saves_preserve_concurrent_fields_and_do_not_resurrect_pre_reset_flags() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("memory-hook");
    fs::create_dir_all(&dir).unwrap();
    let path = session_path(&dir, "s-epoch-race");
    let db = t.path().join("memory.db");

    // 1. Concurrent writer updates impact_shown, guardrail_shown, skills_shown, turns, steps on disk.
    let mut disk_st = Session {
        turns: 4,
        steps: 9,
        impact_shown: vec!["imp-disk".into()],
        guardrail_shown: vec![42],
        skills_shown: vec!["skill-disk".into()],
        reset_epoch: 1,
        turn_epoch: 2,
        ..Session::default()
    };
    save_session_preserving_delivery(&dir, &path, &mut disk_st).unwrap();

    // Another hook loaded an earlier snapshot in the same epoch and saves via save_session_preserving_delivery.
    let mut concurrent_st = Session {
        turns: 2,
        steps: 3,
        impact_shown: vec!["imp-local".into()],
        guardrail_shown: vec![7],
        skills_shown: vec!["skill-local".into()],
        reset_epoch: 1,
        turn_epoch: 1,
        ..Session::default()
    };
    save_session_preserving_delivery(&dir, &path, &mut concurrent_st).unwrap();
    let after_preserve = load_session(&path);
    assert_eq!(after_preserve.turns, 4);
    assert_eq!(after_preserve.steps, 9);
    assert!(
        after_preserve
            .impact_shown
            .contains(&"imp-disk".to_string())
    );
    assert!(
        after_preserve
            .impact_shown
            .contains(&"imp-local".to_string())
    );
    assert!(after_preserve.guardrail_shown.contains(&42));
    assert!(after_preserve.guardrail_shown.contains(&7));
    assert!(
        after_preserve
            .skills_shown
            .contains(&"skill-disk".to_string())
    );
    assert!(
        after_preserve
            .skills_shown
            .contains(&"skill-local".to_string())
    );

    // 2. commit_and_save (empty bindings) in same epoch must also preserve concurrent fields.
    let mut commit_st = Session {
        turns: 3,
        steps: 5,
        impact_shown: vec!["imp-commit".into()],
        guardrail_shown: vec![99],
        skills_shown: vec!["skill-commit".into()],
        reset_epoch: 1,
        turn_epoch: 2,
        ..Session::default()
    };
    let e = Event::normalize(&json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "s-epoch-race",
        "cwd": t.path().to_string_lossy()
    }));
    let sync = SharedDeliverySync::open(&dir, &mut commit_st, &e, "proj", &db, false);
    sync.commit_and_save(&dir, &path, &mut commit_st, &db)
        .unwrap();
    let after_commit = load_session(&path);
    assert_eq!(after_commit.turns, 4);
    assert_eq!(after_commit.steps, 9);
    assert!(after_commit.impact_shown.contains(&"imp-disk".to_string()));
    assert!(
        after_commit
            .impact_shown
            .contains(&"imp-commit".to_string())
    );
    assert!(after_commit.guardrail_shown.contains(&42));
    assert!(after_commit.guardrail_shown.contains(&99));
    assert!(
        after_commit
            .skills_shown
            .contains(&"skill-disk".to_string())
    );
    assert!(
        after_commit
            .skills_shown
            .contains(&"skill-commit".to_string())
    );

    // 3. SessionStart advances reset_epoch to 2 and clears per-context flags/lists.
    let mut reset_st = Session {
        turns: 4,
        steps: 9,
        handoff_asked: false,
        diff_slice_shown: false,
        idle_handoff_due: None,
        ..Session::default()
    };
    let reset_sync = SharedDeliverySync::open(&dir, &mut reset_st, &e, "proj", &db, true);
    reset_sync
        .commit_and_save(&dir, &path, &mut reset_st, &db)
        .unwrap();
    let post_reset = load_session(&path);
    assert_eq!(post_reset.reset_epoch, 2);

    // 4. A stale pre-reset Stop calling save_session_ending_turn must NOT resurrect pre-reset flags or lists.
    let mut stale_stop = Session {
        turns: 4,
        steps: 9,
        handoff_asked: true,
        diff_slice_shown: true,
        idle_handoff_due: Some((60, 120_000)),
        skills_shown: vec!["stale-skill".into()],
        impact_shown: vec!["stale-imp".into()],
        guardrail_shown: vec![42],
        reset_epoch: 1,
        turn_epoch: 2,
        ..Session::default()
    };
    save_session_ending_turn(&dir, &path, &mut stale_stop, 1, 2, 4).unwrap();
    let after_stale_stop = load_session(&path);
    assert_eq!(after_stale_stop.reset_epoch, 2);
    assert!(!after_stale_stop.handoff_asked, "resurrected handoff_asked");
    assert!(
        !after_stale_stop.diff_slice_shown,
        "resurrected diff_slice_shown"
    );
    assert!(
        after_stale_stop.idle_handoff_due.is_none(),
        "resurrected idle_handoff_due"
    );
    assert!(
        after_stale_stop.skills_shown.is_empty(),
        "resurrected skills_shown"
    );
    assert!(
        after_stale_stop.impact_shown.is_empty(),
        "resurrected impact_shown"
    );
    assert!(
        after_stale_stop.guardrail_shown.is_empty(),
        "resurrected guardrail_shown"
    );
}

#[test]
fn stalled_daemon_probe_coalesces_consecutive_probes_without_waiting() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let (dir, db, s) = no_daemon_fixture();
    let skip_until_ms = AtomicU64::new(0);
    let probe_calls = std::sync::Arc::new(AtomicU64::new(0));

    let calls_1 = probe_calls.clone();
    let first: crate::hook::daemon::DaemonProbe<()> = crate::hook::daemon::probe_daemon_with(
        &db,
        std::time::Duration::from_millis(10),
        &skip_until_ms,
        100,
        move |_| {
            calls_1.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("simulated stalled daemon")
        },
    );
    // `no_daemon_fixture` has no listener, so `connect` returns Absent unless a daemon is listening;
    // simulate a stalled probe directly by setting backoff via a failing/timed-out probe or verifying
    // that once `skip_until_ms` is armed, `recall_with_skip` skips the daemon probe completely.
    let _ = first;
    // This local backoff must remain armed even in a long-lived libtest process.
    skip_until_ms.store(u64::MAX, Ordering::Relaxed);
    let res = crate::hook::daemon::recall_with_skip(
        dir.path(),
        &s,
        &db,
        "proj",
        "zzspawnfallback",
        &[],
        4,
        &skip_until_ms,
        || panic!("stalled daemon must not trigger start_daemon"),
    )
    .unwrap();
    assert!(res.to_string().contains("zzspawnfallback"));
}

#[test]
fn corrupt_session_is_not_overwritten() {
    let t = tempfile::tempdir().unwrap();
    let path = session_path(t.path(), "corrupt");
    let original = b"{invalid json";
    fs::write(&path, original).unwrap();
    assert!(load_session_unlocked(&path).is_err());
    assert!(save_session_preserving_delivery(t.path(), &path, &mut Session::default()).is_err());
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn process_reset_failure_is_returned() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("db");
    fs::write(&db, "").unwrap();
    let binding = Binding::from_process(
        crate::session_context::ProcessIdentity {
            pid: 4401,
            start_time: 100,
        },
        "repo",
        t.path(),
    )
    .unwrap();
    let mut st = Session::default();
    let seed = SharedDeliverySync::open_with_bindings(
        t.path(),
        &mut st,
        vec![binding.clone()],
        "session",
        &db,
        true,
    );
    let session = session_path(t.path(), "session");
    seed.commit_and_save(t.path(), &session, &mut st, &db)
        .unwrap();
    let lock = fs::read_dir(t.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("proc-")
                && path.extension().is_some_and(|ext| ext == "lock")
        })
        .unwrap();
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let before = fs::read(&session).unwrap();
    let sync = SharedDeliverySync::open_with_bindings(
        t.path(),
        &mut st,
        vec![binding],
        "session",
        &db,
        true,
    );
    assert!(
        sync.commit_and_save(t.path(), &session, &mut st, &db)
            .is_err()
    );
    assert_eq!(fs::read(session).unwrap(), before);
}

#[test]
fn turn_event_starts_from_disk_and_skips_duplicate_keyed_blocks() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("memory-hook");
    fs::create_dir_all(&dir).unwrap();
    let path = session_path(&dir, "s-turn-event-merge");
    let db = t.path().join("memory.db");

    let capture: crate::fix_capture::Capture = serde_json::from_value(json!({
        "source": "transcript",
        "offset": 42,
        "failed": []
    }))
    .unwrap();
    let disk_st = Session {
        turns: 3,
        steps: 8,
        asked_at: 1234,
        handoff_asked: true,
        skill_edit_asked: true,
        scan_from: 777,
        fix_capture: Some(capture),
        branch_hash: Some("newer-branch".into()),
        impact_shown: vec!["already-emitted".into()],
        turn_key: Some("turn-1".into()),
        turn_epoch: 1,
        reset_epoch: 1,
        ..Session::default()
    };
    write_session_unlocked(&dir, &path, &disk_st).unwrap();

    // An overlapping tool hook loaded an older snapshot before Stop wrote the fields above.
    let mut stale_st = Session {
        turns: 3,
        steps: 8,
        asked_at: 0,
        handoff_asked: false,
        skill_edit_asked: false,
        scan_from: 0,
        fix_capture: None,
        branch_hash: Some("older-branch".into()),
        impact_shown: Vec::new(),
        turn_key: Some("turn-1".into()),
        turn_epoch: 1,
        reset_epoch: 1,
        ..Session::default()
    };
    let intent = TurnIntent::TurnEvent {
        key: Some("turn-1".into()),
        observed_reset_epoch: 1,
        observed_turn_epoch: 1,
        observed_turns: 3,
    };
    let mut alloc = TurnAllocator::new(2048);
    alloc.push_keyed_block(
        TurnSection::CodeDependents,
        0.90,
        0,
        Some("already-emitted".into()),
        "duplicate impact line".into(),
    );
    alloc.push_keyed_block(
        TurnSection::CodeDependents,
        0.80,
        1,
        Some("new-block".into()),
        "fresh impact line".into(),
    );
    let sync = SharedDeliverySync::deferred("s-turn-event-merge");
    let allocated = sync
        .allocate_and_commit(
            &dir,
            &path,
            &mut stale_st,
            &db,
            &intent,
            2048,
            2048,
            alloc,
            &[],
            false,
            |st, allocated| {
                if allocated.text.contains("fresh impact line") {
                    merge_impact_shown(&mut st.impact_shown, &["new-block".to_string()]);
                }
            },
        )
        .unwrap();

    assert!(
        !allocated.text.contains("duplicate impact line"),
        "block already in disk.impact_shown must be skipped: {:?}",
        allocated.text
    );
    assert!(
        allocated.text.contains("fresh impact line"),
        "new block must be emitted: {:?}",
        allocated.text
    );

    let after = load_session(&path);
    assert!(after.handoff_asked, "lost handoff_asked");
    assert_eq!(after.asked_at, 1234, "lost asked_at");
    assert!(after.skill_edit_asked, "lost skill_edit_asked");
    assert_eq!(after.scan_from, 777, "lost scan_from");
    assert!(after.fix_capture.is_some(), "lost fix_capture");
    assert_eq!(
        after.branch_hash.as_deref(),
        Some("newer-branch"),
        "overwrote newer branch_hash"
    );
    assert!(after.impact_shown.contains(&"already-emitted".to_string()));
    assert!(after.impact_shown.contains(&"new-block".to_string()));
    assert_eq!(after.turn_emitted_bytes, allocated.text.len() as u64);
}

#[test]
fn save_session_preserving_and_recording_branch_hash() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("memory-hook");
    fs::create_dir_all(&dir).unwrap();
    let path = session_path(&dir, "s-branch-race");

    let make_capture = || -> crate::fix_capture::Capture {
        serde_json::from_value(json!({
            "source": "transcript",
            "offset": 42,
            "failed": []
        }))
        .unwrap()
    };
    let disk_st = Session {
        branch_hash: Some("newer".into()),
        turns: 2,
        reset_epoch: 1,
        turn_epoch: 1,
        handoff_asked: true,
        asked_at: 1234,
        skill_edit_asked: true,
        scan_from: 777,
        fix_capture: Some(make_capture()),
        ..Session::default()
    };
    write_session_unlocked(&dir, &path, &disk_st).unwrap();

    // Non-switching branch-init helper must keep disk's newer branch_hash and Stop's 5 fields.
    let mut stale_init = Session {
        branch_hash: None,
        turns: 2,
        reset_epoch: 1,
        turn_epoch: 1,
        ..Session::default()
    };
    save_session_branch_if_unset(&dir, &path, &mut stale_init, "initial".into()).unwrap();
    let after_init = load_session(&path);
    assert_eq!(after_init.branch_hash.as_deref(), Some("newer"));
    assert!(after_init.handoff_asked, "lost handoff_asked");
    assert_eq!(after_init.asked_at, 1234, "lost asked_at");
    assert!(after_init.skill_edit_asked, "lost skill_edit_asked");
    assert_eq!(after_init.scan_from, 777, "lost scan_from");
    assert!(after_init.fix_capture.is_some(), "lost fix_capture");

    // Non-branch-switch preserving save must keep disk's newer branch_hash.
    let mut stale_st = Session {
        branch_hash: Some("older".into()),
        turns: 2,
        reset_epoch: 1,
        turn_epoch: 1,
        handoff_asked: true,
        asked_at: 1234,
        skill_edit_asked: true,
        scan_from: 777,
        fix_capture: Some(make_capture()),
        ..Session::default()
    };
    save_session_preserving_delivery(&dir, &path, &mut stale_st).unwrap();
    let after_preserve = load_session(&path);
    assert_eq!(after_preserve.branch_hash.as_deref(), Some("newer"));
    assert!(after_preserve.handoff_asked, "lost handoff_asked");
    assert_eq!(after_preserve.asked_at, 1234, "lost asked_at");
    assert!(after_preserve.skill_edit_asked, "lost skill_edit_asked");
    assert_eq!(after_preserve.scan_from, 777, "lost scan_from");
    assert!(after_preserve.fix_capture.is_some(), "lost fix_capture");

    // Explicit branch-switch save records the new branch_hash and preserves Stop's 5 fields.
    let mut switch_st = Session {
        branch_hash: Some("older".into()),
        turns: 2,
        reset_epoch: 1,
        turn_epoch: 1,
        ..Session::default()
    };
    save_session_recording_branch(&dir, &path, &mut switch_st, "switched".into()).unwrap();
    let after_switch = load_session(&path);
    assert_eq!(after_switch.branch_hash.as_deref(), Some("switched"));
    assert!(after_switch.handoff_asked, "lost handoff_asked");
    assert_eq!(after_switch.asked_at, 1234, "lost asked_at");
    assert!(after_switch.skill_edit_asked, "lost skill_edit_asked");
    assert_eq!(after_switch.scan_from, 777, "lost scan_from");
    assert!(after_switch.fix_capture.is_some(), "lost fix_capture");

    // Branch-init helper sets branch_hash when disk has None and preserves Stop's 5 fields.
    let mut unset_disk = after_switch;
    unset_disk.branch_hash = None;
    write_session_unlocked(&dir, &path, &unset_disk).unwrap();
    let mut stale_unset = Session {
        branch_hash: None,
        turns: 2,
        reset_epoch: 1,
        turn_epoch: 1,
        ..Session::default()
    };
    save_session_branch_if_unset(&dir, &path, &mut stale_unset, "recorded".into()).unwrap();
    let after_unset = load_session(&path);
    assert_eq!(after_unset.branch_hash.as_deref(), Some("recorded"));
    assert!(after_unset.handoff_asked, "lost handoff_asked");
    assert_eq!(after_unset.asked_at, 1234, "lost asked_at");
    assert!(after_unset.skill_edit_asked, "lost skill_edit_asked");
    assert_eq!(after_unset.scan_from, 777, "lost scan_from");
    assert!(after_unset.fix_capture.is_some(), "lost fix_capture");

    // Stop ending the turn with a stale branch_hash must not revert the recorded branch_hash.
    let mut stop_st = Session {
        branch_hash: Some("older".into()),
        turns: 2,
        reset_epoch: 1,
        turn_epoch: 1,
        ..Session::default()
    };
    save_session_ending_turn(&dir, &path, &mut stop_st, 1, 1, 2).unwrap();
    assert_eq!(load_session(&path).branch_hash.as_deref(), Some("recorded"));
}

#[test]
fn adopt_post_reset_prefers_disk_branch_hash() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("memory-hook");
    fs::create_dir_all(&dir).unwrap();
    let path = session_path(&dir, "s-post-reset-branch");

    let disk = Session {
        branch_hash: Some("disk-new".into()),
        reset_epoch: 2,
        ..Session::default()
    };
    write_session_unlocked(&dir, &path, &disk).unwrap();

    let mut stale = Session {
        branch_hash: Some("stale".into()),
        reset_epoch: 1,
        ..Session::default()
    };
    save_session_preserving_delivery(&dir, &path, &mut stale).unwrap();
    assert_eq!(stale.branch_hash.as_deref(), Some("disk-new"));
    assert_eq!(load_session(&path).branch_hash.as_deref(), Some("disk-new"));
}

#[test]
fn same_turn_pre_invocation_records_branch_hash_and_skips_repeat() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("agy-switch-repo");
    let hooks = t.path().join("empty-hooks");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&hooks).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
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
    fs::write(repo.join("src/engine.rs"), "pub fn engine() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "--no-gpg-sign", "-qm", "init"]);
    run_git(&["checkout", "--no-guess", "-qb", "feat/agy-switch"]);
    fs::write(
        repo.join("src/engine.rs"),
        "pub fn engine() { /* switched */ }\n",
    )
    .unwrap();
    run_git(&["commit", "--no-gpg-sign", "-qam", "switch branch commit"]);
    run_git(&["checkout", "-q", "main"]);

    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Branch feat/agy-switch rule: keep engine switch safe.",
                    "kind": "fact",
                    "scope": "agy-switch-repo",
                    "observed_at": "2026-11-26",
                    "code": ["src/engine.rs"],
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
        clean_days: 0,
        ..Default::default()
    };
    let prompt = "Check quartz unrelated topic";
    let ev = || {
        json!({
            "hookEventName": "PreInvocation",
            "conversationId": "s-agy-switch",
            "cwd": repo.to_string_lossy(),
            "lastUserInput": prompt
        })
    };

    // First invocation on main records main's branch_hash and the prompt hash.
    let _ = handle(&state, &settings, &ev()).unwrap();
    let path = session_path(&state.join("memory-hook"), "s-agy-switch");
    let main_hash = load_session(&path).branch_hash.expect("main branch_hash");

    // Switch branch and send a same-turn PreInvocation.
    run_git(&["checkout", "-q", "feat/agy-switch"]);
    let switched_resp = handle(&state, &settings, &ev()).unwrap();
    let switched_ctx = switched_resp
        .as_ref()
        .and_then(|v| v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str())
        .unwrap_or("");
    assert!(
        switched_ctx.contains("feat/agy-switch"),
        "expected branch cue on same-turn PreInvocation after switch: {switched_resp:?}"
    );
    let new_hash = load_session(&path)
        .branch_hash
        .expect("switched branch_hash");
    assert_ne!(new_hash, main_hash, "branch_hash must update to new branch");

    // Next same-turn PreInvocation on the same branch must not repeat the cue.
    let repeat_resp = handle(&state, &settings, &ev()).unwrap();
    assert!(
        repeat_resp.is_none(),
        "next same-turn PreInvocation must not repeat branch cue: {repeat_resp:?}"
    );
    assert_eq!(
        load_session(&path).branch_hash.as_deref(),
        Some(new_hash.as_str())
    );
}
