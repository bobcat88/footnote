use super::super::{budget::*, delivery::*, git::*, pre_tool::*, workspace::*};
use super::*;
use std::process::Command;

#[test]
fn startup_pack_full_prefers_project_fact_under_tight_hook_budget() {
    let mut allocator = TurnAllocator::new(280);
    for (rank, memory) in [
        json!({"id": 1, "kind": "fact", "scope": "project", "observed_at": "2026-12-01",
               "text": format!("Project detail {}", "a".repeat(145))}),
        json!({"id": 2, "kind": "fix", "scope": "global", "observed_at": "2026-12-03",
               "text": format!("Global fix {}", "b".repeat(145)), "tags": ["gotcha"]}),
    ]
    .into_iter()
    .enumerate()
    {
        allocator.push_memory(
            TurnSection::StartupPack,
            startup_memory_score(&memory, rank, crate::memory::PackMode::Full, None),
            rank,
            memory,
            MemoryLineStyle::FullPack,
            MemoryFitPolicy::FullOnly,
        );
    }
    let delivered = allocator.allocate();
    assert!(
        delivered.text.contains("Project detail"),
        "{}",
        delivered.text
    );
    assert!(!delivered.text.contains("Global fix"), "{}", delivered.text);
}

#[test]
fn startup_pack_full_keeps_locked_global_context_ahead_of_ordinary_project_facts() {
    let project = json!({"kind": "fact", "scope": "project"});
    let locked = json!({"kind": "fact", "scope": "global", "tags": ["locked"]});
    let mode = crate::memory::PackMode::Full;
    let project_score = startup_memory_score(&project, 0, mode, None);
    let locked_score = startup_memory_score(&locked, 1, mode, None);
    assert!(
        locked_score > project_score,
        "locked global score {locked_score} must exceed project score {project_score}"
    );
}

#[test]
fn push_or_pull_rule_decides_full_pointer_or_omit_from_session_economics() {
    let early = PushOrPullContext::from_session(1, Some(12_000));
    // Below floor: omit.
    assert_eq!(early.decide(0.10, 200, 60), PushDecision::Omit);
    assert_eq!(early.decide(f64::NAN, 200, 60), PushDecision::Omit);
    // High relevance, moderate snippet: pull_expected (0.85 * 3000 = 2550) > push_extra (35 * 38 = 1330) -> Full.
    assert_eq!(early.decide(0.85, 200, 60), PushDecision::Full);
    // Moderate relevance below push min (0.35 < 0.45): Pointer.
    assert_eq!(early.decide(0.35, 200, 60), PushDecision::Pointer);
    // Large item early in session (delta = 100 tok * 38 = 3800 >= 0.85 * 3000 = 2550): Pointer.
    assert_eq!(early.decide(0.85, 460, 60), PushDecision::Pointer);
    // Very large item early in session (delta = 210 tok * 38 = 7980 > 0.85 * 3000 = 2550): Pointer.
    assert_eq!(early.decide(0.85, 900, 60), PushDecision::Pointer);
    // Late in a 154k session (C_rt = 38_500, calls_left = 10): pull_expected (0.85 * 38_500 = 32_725) > 100 * 10 -> Full.
    let late = PushOrPullContext::from_session(18, Some(154_000));
    assert_eq!(late.decide(0.85, 460, 60), PushDecision::Full);
    // Relevance probability calibration on hybrid dense cosine & anchor matches.
    assert!(recall_relevance_prob(&json!({"match": "anchor", "kind": "fix"}), 0) >= 0.90);
    assert!(recall_relevance_prob(&json!({"dense_cosine": 0.75}), 0) >= 0.85);
    assert!(recall_relevance_prob(&json!({"dense_cosine": 0.50}), 2) < PUSH_FULL_MIN_PROB);
    assert!(recall_relevance_prob(&json!({"dense_cosine": 0.38}), 2) < PUSH_POINTER_FLOOR);
}

#[test]
fn round_trip_cost_tokens_uses_025_c_ctx_with_clamp() {
    let default_ctx = PushOrPullContext::from_session(1, Some(12_000));
    assert!((default_ctx.round_trip_cost_tokens() - 3_000.0).abs() < f64::EPSILON);

    let small_ctx = PushOrPullContext::from_session(1, Some(2_000));
    assert!((small_ctx.round_trip_cost_tokens() - MIN_RT_COST_TOKENS).abs() < f64::EPSILON);

    let mid_ctx = PushOrPullContext::from_session(10, Some(154_000));
    assert!((mid_ctx.round_trip_cost_tokens() - 38_500.0).abs() < f64::EPSILON);

    let huge_ctx = PushOrPullContext::from_session(10, Some(200_000));
    assert!((huge_ctx.round_trip_cost_tokens() - MAX_RT_COST_TOKENS).abs() < f64::EPSILON);
}

#[test]
fn unified_turn_budget_enforces_single_cap_and_avoids_phantom_shown_or_double_turn() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("budget-repo");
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
                    "text": "Binding guardrail: always enforce one byte cap across every hook section.",
                    "kind": "preference",
                    "scope": "global",
                    "observed_at": "2026-11-25",
                    "tags": ["binding"]
                },
                {
                    "text": format!("Project architecture note with French accents éàçù: {}", "alpha ".repeat(90)),
                    "kind": "fact",
                    "scope": "budget-repo",
                    "observed_at": "2026-11-25",
                    "tags": ["project-context"]
                },
                {
                    "text": format!("Recall hit one about allocator scoring: {}", "detail ".repeat(40)),
                    "kind": "fix",
                    "scope": "budget-repo",
                    "observed_at": "2026-11-25"
                },
                {
                    "text": format!("Recall hit two about allocator scoring: {}", "more ".repeat(40)),
                    "kind": "fact",
                    "scope": "budget-repo",
                    "observed_at": "2026-11-24"
                },
                {
                    "text": format!("Recall hit three about allocator scoring: {}", "extra ".repeat(40)),
                    "kind": "fact",
                    "scope": "budget-repo",
                    "observed_at": "2026-11-23"
                },
                {
                    "text": format!("Recall hit four about allocator scoring: {}", "tail ".repeat(40)),
                    "kind": "fact",
                    "scope": "budget-repo",
                    "observed_at": "2026-11-22"
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    // Tight unified SessionStart budget (500 bytes) with Lean B rules + startup pack + VISIBLE:
    // total must NEVER exceed 500 bytes, Lean B rules (~2315 B) are cleanly excluded, and
    // unrendered memories are NEVER added to st.shown.
    let settings = Settings {
        resident: false,
        clean_days: 0,
        lean_rules: true,
        turn_budget_chars: 500,
        ..Default::default()
    };
    let start = handle(
        &state,
        &settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "sess-tight-budget",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("SessionStart output");
    let start_ctx = start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        start_ctx.len() <= 500,
        "SessionStart exceeded 500B budget: {} bytes:\n{start_ctx}",
        start_ctx.len()
    );
    assert!(start_ctx.contains("Binding guardrail"), "{start_ctx}");
    assert!(
        !start_ctx.contains("Code ladder"),
        "Lean B should not blow 500B cap"
    );
    let st_after_start = load_session(&session_path(
        &state.join("memory-hook"),
        "sess-tight-budget",
    ));
    assert_eq!(
        st_after_start.shown.len(),
        1,
        "only the rendered binding rule may be in st.shown: {:?}",
        st_after_start.shown
    );

    // Tight prompt budget (360 bytes): only rendered memories enter st.shown, and a
    // subsequent PreInvocation on the exact same prompt does NOT double-count turns or inject again.
    let prompt_settings = Settings {
        resident: false,
        clean_days: 0,
        turn_budget_chars: 360,
        ..Default::default()
    };
    let prompt_ev = json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "sess-tight-budget",
        "cwd": repo.to_string_lossy(),
        "prompt": "Explain allocator scoring"
    });
    let p_resp = handle(&state, &prompt_settings, &prompt_ev)
        .unwrap()
        .expect("UserPromptSubmit output");
    let p_ctx = p_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        p_ctx.len() <= 360,
        "UserPromptSubmit exceeded 360B budget: {} bytes:\n{p_ctx}",
        p_ctx.len()
    );
    let st_after_prompt = load_session(&session_path(
        &state.join("memory-hook"),
        "sess-tight-budget",
    ));
    assert_eq!(st_after_prompt.turns, 1);
    assert!(
        st_after_prompt.shown.len() < 5,
        "dropped hits must not be marked shown: {:?}",
        st_after_prompt.shown
    );

    let pre_inv = json!({
        "hookEventName": "PreInvocation",
        "conversationId": "sess-tight-budget",
        "cwd": repo.to_string_lossy(),
        "userPrompt": "Explain allocator scoring"
    });
    let dup = handle(&state, &prompt_settings, &pre_inv).unwrap();
    assert!(
        dup.is_none(),
        "same-turn PreInvocation must not re-inject: {dup:?}"
    );
    let st_after_pre = load_session(&session_path(
        &state.join("memory-hook"),
        "sess-tight-budget",
    ));
    assert_eq!(
        st_after_pre.turns, 1,
        "same-turn PreInvocation must not double-count turns"
    );
}

#[test]
fn replay_154k_session_measures_budget_and_zero_repeats_deterministically() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("replay-app");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let db = state.join("memory.db");
    let mut stored_ids: Vec<i64> = Vec::new();
    {
        let mut c = crate::app::open(&db, true).unwrap();
        let mut batch: Vec<Value> = Vec::new();
        // 10 global preferences (1 binding, 9 unpinned — mirrors #60's measured 154k session).
        batch.push(json!({
            "text": "Binding policy: keep every release change backed by a deterministic test.",
            "kind": "preference",
            "scope": "global",
            "observed_at": "2026-11-22",
            "tags": ["binding"]
        }));
        for i in 1..=9 {
            batch.push(json!({
                "text": format!("Global style preference #{i}: prefer concise explanations and avoid redundant boilerplate across repositories."),
                "kind": "preference",
                "scope": "global",
                "observed_at": format!("2026-11-{:02}", 10 + i)
            }));
        }
        // Project context + 8 project facts/fixes (long enough to exercise push-or-pull pointers).
        batch.push(json!({
            "text": "Replay-app uses SQLite WAL and deterministic hybrid search for local indexing.",
            "kind": "fact",
            "scope": "replay-app",
            "observed_at": "2026-11-22",
            "tags": ["project-context"]
        }));
        for (i, topic) in [
            "sqlite wal checkpoint lock timeout recovery",
            "sqlite wal journal busy handler retry",
            "sqlite wal page cache sizing guideline",
            "sqlite wal backup snapshot consistency note",
            "daemon handshake nonce hmac verification",
            "daemon handshake pipe sddl owner security",
            "daemon handshake idle timeout model unload",
            "daemon handshake client metadata propagation",
        ]
        .iter()
        .enumerate()
        {
            batch.push(json!({
                "text": format!(
                    "Project rule #{}: {topic} — {}",
                    i + 1,
                    "detailed implementation rationale and edge-case constraint ".repeat(6)
                ),
                "kind": if i % 2 == 0 { "fix" } else { "fact" },
                "scope": "replay-app",
                "observed_at": format!("2026-11-{:02}", 15 + i)
            }));
        }
        let receipt = crate::memory::remember(&mut c, &Value::Array(batch), &[], "cli").unwrap();
        stored_ids.extend(
            receipt["stored"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v["id"].as_i64()),
        );
    }

    // Legacy baseline (startup_pack = full + independent silos + Lean B rules):
    let legacy_full = {
        let conn = crate::app::open(&db, false).unwrap();
        let (pack, _) = crate::app::startup_memory_pack(
            &conn,
            Some("replay-app"),
            3000,
            usize::MAX,
            crate::memory::PackMode::Full,
        )
        .unwrap();
        let pack_text = render(&pack, "What you remember about this user and project");
        let lean_text = render_lean_rules("full");
        format!("{pack_text}\n\n{VISIBLE}\n\n{lean_text}")
    };
    let legacy_start_bytes = legacy_full.len();

    // Unified budget run (twice to verify byte-identical cache stability #242):
    let unified_settings = Settings {
        resident: false,
        clean_days: 0,
        lean_rules: true,
        ..Default::default()
    };
    let run_session = |sid: &str| -> (String, String, String, Vec<i64>) {
        let s_out = handle(
            &state,
            &unified_settings,
            &json!({"hook_event_name": "SessionStart", "session_id": sid, "cwd": repo.to_string_lossy()}),
        )
        .unwrap()
        .unwrap()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
        let p1 = handle(
            &state,
            &unified_settings,
            &json!({"hook_event_name": "UserPromptSubmit", "session_id": sid, "cwd": repo.to_string_lossy(), "prompt": "Fix sqlite wal checkpoint lock timeout"}),
        )
        .unwrap()
        .unwrap()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
        let p2 = handle(
            &state,
            &unified_settings,
            &json!({"hook_event_name": "UserPromptSubmit", "session_id": sid, "cwd": repo.to_string_lossy(), "prompt": "Check daemon handshake nonce hmac"}),
        )
        .unwrap()
        .unwrap()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
        let st = load_session(&session_path(&state.join("memory-hook"), sid));
        (s_out, p1, p2, st.shown)
    };

    let (s1, p1_a, p2_a, shown_a) = run_session("replay-a");
    let (s2, p1_b, p2_b, shown_b) = run_session("replay-b");
    assert_eq!(s1, s2, "SessionStart must be byte-identical (#242)");
    assert_eq!(p1_a, p1_b, "Prompt 1 must be byte-identical (#242)");
    assert_eq!(p2_a, p2_b, "Prompt 2 must be byte-identical (#242)");
    assert_eq!(shown_a, shown_b);

    // Strict budget caps on every turn.
    assert!(
        s1.len() <= SESSION_START_BUDGET_BYTES,
        "SessionStart {}B > cap",
        s1.len()
    );
    assert!(
        p1_a.len() <= PROMPT_TURN_BUDGET_BYTES,
        "Prompt 1 {}B > cap",
        p1_a.len()
    );
    assert!(
        p2_a.len() <= PROMPT_TURN_BUDGET_BYTES,
        "Prompt 2 {}B > cap",
        p2_a.len()
    );
    assert!(
        s1.len() < legacy_start_bytes,
        "unified SessionStart ({}B) should stay smaller than legacy unsiloed ({}B)",
        s1.len(),
        legacy_start_bytes
    );
    // Push-or-pull converts secondary hits (ranks 2-3) to concise pointers with `footnote_get` footer.
    assert!(
        p1_a.contains("footnote_get id=["),
        "expected pointer hint in:\n{p1_a}"
    );
    assert!(
        p2_a.contains("footnote_get id=["),
        "expected pointer hint in:\n{p2_a}"
    );
    // Verify zero duplicate IDs across the whole session.
    let unique: std::collections::BTreeSet<i64> = shown_a.iter().copied().collect();
    assert_eq!(
        unique.len(),
        shown_a.len(),
        "no duplicate memory IDs across turns"
    );
    assert!(!stored_ids.is_empty());
    eprintln!(
        "REPLAY_METRICS: legacy_start={}B ({}tok) unified_start={}B ({}tok) p1={}B ({}tok) p2={}B ({}tok) shown_unique={}",
        legacy_start_bytes,
        legacy_start_bytes.div_ceil(BYTES_PER_TOKEN),
        s1.len(),
        s1.len().div_ceil(BYTES_PER_TOKEN),
        p1_a.len(),
        p1_a.len().div_ceil(BYTES_PER_TOKEN),
        p2_a.len(),
        p2_a.len().div_ceil(BYTES_PER_TOKEN),
        unique.len()
    );

    // Multi-event host-turn replay (#164): one prompt + multiple eligible tool hooks under 700 B.
    let multi_t = tempfile::tempdir().unwrap();
    let multi_root = strip_verbatim(fs::canonicalize(multi_t.path()).unwrap());
    let multi_state = multi_root.join("state");
    let multi_hooks = multi_root.join("empty-hooks");
    let multi_repo = multi_root.join("replay-multi");
    fs::create_dir_all(&multi_state).unwrap();
    fs::create_dir_all(&multi_hooks).unwrap();
    fs::create_dir_all(multi_repo.join("src")).unwrap();
    let run_multi_git = |args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=Replay",
                "-c",
                "user.email=replay@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={}", multi_hooks.display()))
            .args(args)
            .current_dir(&multi_repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    run_multi_git(&["init", "-q", "-b", "main"]);
    fs::write(multi_repo.join("src/wal.rs"), "pub fn wal() {}\n").unwrap();
    run_multi_git(&["add", "."]);
    run_multi_git(&["commit", "--no-gpg-sign", "-qm", "init"]);
    run_multi_git(&["checkout", "--no-guess", "-qb", "feat/replay-99"]);
    fs::write(multi_repo.join("src/wal.rs"), "pub fn wal() { /* v2 */ }\n").unwrap();
    run_multi_git(&["commit", "--no-gpg-sign", "-qam", "wal v2"]);
    run_multi_git(&["checkout", "-q", "main"]);

    let multi_db = multi_state.join("memory.db");
    let multi_ids: Vec<i64>;
    {
        let mut c = crate::app::open(&multi_db, true).unwrap();
        let rec = crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Zebra checkpointing rule #1 (éàç): flush frames cleanly before compacting segments.",
                    "kind": "fix",
                    "scope": "replay-multi",
                    "observed_at": "2026-11-26"
                },
                {
                    "text": "Storage anchor invariant (éàç): acquire exclusive lock before editing src/wal.rs.",
                    "kind": "fact",
                    "scope": "replay-multi",
                    "observed_at": "2026-11-26",
                    "code": ["src/wal.rs"]
                },
                {
                    "text": format!("Branch #99 guardrail: verify single host ceiling across hook invocations. {}", "cap ".repeat(8)),
                    "kind": "fact",
                    "scope": "replay-multi",
                    "observed_at": "2026-11-26",
                    "tags": ["locked"]
                },
                {
                    "text": format!("When cargo test reports error[E0308]: mismatched types, pass &Path via as_path(). {}", "type ".repeat(14)),
                    "kind": "fix",
                    "scope": "replay-multi",
                    "observed_at": "2026-11-26"
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
        multi_ids = rec["stored"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["id"].as_i64())
            .collect();
    }
    let multi_settings = Settings {
        resident: false,
        clean_days: 0,
        turn_budget_chars: 700,
        ..Default::default()
    };
    let multi_ctx_len = |resp: &Option<Value>| -> (String, usize) {
        let Some(v) = resp else {
            return (String::new(), 0);
        };
        let s = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let len = s.len();
        (s, len)
    };

    // Measure per-event uncapped baseline (each event in its own fresh session with 700 B).
    let (_, base_p) = multi_ctx_len(
        &handle(
            &multi_state,
            &multi_settings,
            &json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "base-prompt",
                "cwd": multi_repo.to_string_lossy(),
                "prompt": "Explain zebra checkpointing rule"
            }),
        )
        .unwrap(),
    );
    let (_, base_pre) = multi_ctx_len(
        &handle(
            &multi_state,
            &multi_settings,
            &json!({
                "hook_event_name": "PreToolUse",
                "session_id": "base-pre",
                "cwd": multi_repo.to_string_lossy(),
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/wal.rs"}
            }),
        )
        .unwrap(),
    );
    let _ = handle(
        &multi_state,
        &multi_settings,
        &json!({"hook_event_name": "SessionStart", "session_id": "base-branch", "cwd": multi_repo.to_string_lossy()}),
    )
    .unwrap();
    run_multi_git(&["checkout", "-q", "feat/replay-99"]);
    let (_, base_branch) = multi_ctx_len(
        &handle(
            &multi_state,
            &multi_settings,
            &json!({
                "hook_event_name": "PostToolUse",
                "session_id": "base-branch",
                "cwd": multi_repo.to_string_lossy(),
                "tool_name": "Bash",
                "tool_input": {"command": "git switch feat/replay-99"},
                "tool_response": {"exit_code": 0, "stdout": "Switched"}
            }),
        )
        .unwrap(),
    );
    run_multi_git(&["checkout", "-q", "main"]);
    let (_, base_fail) = multi_ctx_len(
        &handle(
            &multi_state,
            &multi_settings,
            &json!({
                "hook_event_name": "PostToolUseFailure",
                "session_id": "base-fail",
                "cwd": multi_repo.to_string_lossy(),
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test --locked"},
                "error": "error[E0308]: mismatched types"
            }),
        )
        .unwrap(),
    );
    let uncapped_sum = base_p + base_pre + base_branch + base_fail;
    assert!(
        uncapped_sum > 700,
        "baseline independent-event sum ({uncapped_sum}B) must exceed 700B cap"
    );

    let run_multi_session = |sid: &str| -> (Vec<String>, Vec<usize>, usize, Vec<i64>) {
        run_multi_git(&["checkout", "-q", "main"]);
        let _ = handle(
            &multi_state,
            &multi_settings,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": sid,
                "cwd": multi_repo.to_string_lossy()
            }),
        )
        .unwrap();
        let (p_s, p_b) = multi_ctx_len(
            &handle(
                &multi_state,
                &multi_settings,
                &json!({
                    "hook_event_name": "UserPromptSubmit",
                    "session_id": sid,
                    "turn_id": "replay-turn-1",
                    "cwd": multi_repo.to_string_lossy(),
                    "prompt": "Explain zebra checkpointing rule"
                }),
            )
            .unwrap(),
        );
        let (pre_s, pre_b) = multi_ctx_len(
            &handle(
                &multi_state,
                &multi_settings,
                &json!({
                    "hook_event_name": "PreToolUse",
                    "session_id": sid,
                    "turn_id": "replay-turn-1",
                    "cwd": multi_repo.to_string_lossy(),
                    "tool_name": "Edit",
                    "tool_input": {"file_path": "src/wal.rs"}
                }),
            )
            .unwrap(),
        );
        run_multi_git(&["checkout", "-q", "feat/replay-99"]);
        let (br_s, br_b) = multi_ctx_len(
            &handle(
                &multi_state,
                &multi_settings,
                &json!({
                    "hook_event_name": "PostToolUse",
                    "session_id": sid,
                    "turn_id": "replay-turn-1",
                    "cwd": multi_repo.to_string_lossy(),
                    "tool_name": "Bash",
                    "tool_input": {"command": "git switch feat/replay-99"},
                    "tool_response": {"exit_code": 0, "stdout": "Switched"}
                }),
            )
            .unwrap(),
        );
        let (fl_s, fl_b) = multi_ctx_len(
            &handle(
                &multi_state,
                &multi_settings,
                &json!({
                    "hook_event_name": "PostToolUseFailure",
                    "session_id": sid,
                    "turn_id": "replay-turn-1",
                    "cwd": multi_repo.to_string_lossy(),
                    "tool_name": "Bash",
                    "tool_input": {"command": "cargo test --locked"},
                    "error": "error[E0308]: mismatched types"
                }),
            )
            .unwrap(),
        );
        let t1_st = load_session(&session_path(&multi_state.join("memory-hook"), sid));
        assert_eq!(t1_st.turn_emitted_bytes as usize, p_b + pre_b + br_b + fl_b);
        assert!(
            !t1_st.shown.contains(&multi_ids[3]),
            "budget-exhausted E0308 fix must not enter st.shown: {:?}",
            t1_st.shown
        );

        // Turn 2 regains full 700 B allowance and delivers the deferred E0308 fix.
        let (t2_s, t2_b) = multi_ctx_len(
            &handle(
                &multi_state,
                &multi_settings,
                &json!({
                    "hook_event_name": "PostToolUseFailure",
                    "session_id": sid,
                    "turn_id": "replay-turn-2",
                    "cwd": multi_repo.to_string_lossy(),
                    "tool_name": "Bash",
                    "tool_input": {"command": "cargo test --locked"},
                    "error": "error[E0308]: mismatched types"
                }),
            )
            .unwrap(),
        );
        let end_st = load_session(&session_path(&multi_state.join("memory-hook"), sid));
        (
            vec![p_s, pre_s, br_s, fl_s, t2_s],
            vec![p_b, pre_b, br_b, fl_b],
            t2_b,
            end_st.shown,
        )
    };

    let (ma_txt, ma_bytes, ma_t2, ma_shown) = run_multi_session("multi-a");
    if let Ok(c) = crate::app::open(&multi_db, true) {
        let _ = c.execute(
            "DELETE FROM memory_recurrences WHERE session_id = 'multi-a'",
            [],
        );
    }
    let (mb_txt, mb_bytes, mb_t2, mb_shown) = run_multi_session("multi-b");
    assert_eq!(
        ma_txt, mb_txt,
        "multi-event turn outputs must be deterministic"
    );
    assert_eq!(ma_bytes, mb_bytes);
    assert_eq!(ma_shown, mb_shown);
    let turn1_total: usize = ma_bytes.iter().sum();
    assert!(
        ma_bytes[0] > 0 && ma_bytes[1] > 0,
        "prompt ({}) and pre_tool ({}) must both fit inside 700B: {:?}",
        ma_bytes[0],
        ma_bytes[1],
        ma_bytes
    );
    assert!(
        turn1_total <= 700,
        "multi-event Turn 1 total {}B exceeded 700B cap: {:?}",
        turn1_total,
        ma_bytes
    );
    assert!(
        ma_t2 > 0 && ma_t2 <= 700 && ma_txt[4].contains("E0308"),
        "Turn 2 must regain allowance and emit deferred E0308 fix: {} ({}B)",
        ma_txt[4],
        ma_t2
    );
    assert_eq!(mb_t2, ma_t2);
    eprintln!(
        "REPLAY_MULTI_EVENT_TURN: cap=700B ({} est_tok) uncapped_sum={}B ({} est_tok) turn1_total={}B ({} est_tok) [prompt={}B pre_tool={}B post_branch={}B post_fail={}B] turn2_regained={}B ({} est_tok)",
        700usize.div_ceil(BYTES_PER_TOKEN),
        uncapped_sum,
        uncapped_sum.div_ceil(BYTES_PER_TOKEN),
        turn1_total,
        turn1_total.div_ceil(BYTES_PER_TOKEN),
        ma_bytes[0],
        ma_bytes[1],
        ma_bytes[2],
        ma_bytes[3],
        ma_t2,
        ma_t2.div_ceil(BYTES_PER_TOKEN),
    );
}

#[test]
fn render_lean_rules_preserves_routing_and_exclusions_across_all_levels() {
    // #613: rendered bytes per level on main before the diet; the digest must stay >=30% smaller.
    let baseline = [
        ("off", 1332),
        ("lite", 1506),
        ("full", 1496),
        ("ultra", 1499),
    ];
    for (level, max) in baseline {
        let len = render_lean_rules(level).len();
        assert!(
            len * 100 <= max * 70,
            "lean_prose={level} must be >=30% below {max}: {len}"
        );
    }
    for level in ["off", "lite", "full", "ultra"] {
        let rendered = render_lean_rules(level);
        for required in [
            "New public behavior: one small test",
            "narrow fixes: none unless asked",
            "run edited files' tests first",
        ] {
            assert!(rendered.contains(required), "{level} missing `{required}`");
        }
        assert!(!rendered.contains("Non-trivial logic ships"));
        // #614: one batched read for multi-symbol audits; parallel whole-file reads only before edits.
        let batched = rendered
            .find("footnote_code(op=\"read\", target=[...])")
            .unwrap();
        let parallel = rendered
            .find("parallel read_file only for <=4 small files to edit")
            .unwrap();
        assert!(rendered.contains("Symbols/definitions across files: one footnote_code"));
        assert!(batched < parallel, "{level}: {rendered}");
        // Never-cut, `;` verification and first-rung guarantees survive the compression.
        for required in [
            "First rung that works",
            "shortcut: <the limit>, <when to upgrade>",
            "Keep input validation, data-loss error handling, security, accessibility, tests/callers, user asks.",
            "Verify with ; not && (-v targeted tests)",
        ] {
            assert!(rendered.contains(required), "{level} missing `{required}`");
        }
    }
    let off = render_lean_rules("off");
    assert!(off.contains("## 1. Code ladder"));
    assert!(off.contains("## 2. Never cut"));
    assert!(off.contains("## 3. Edits, not rewrites"));
    assert!(!off.contains("## 4. Prose levels"));
    assert!(off.contains("## 5. Routing"));
    assert!(off.contains("changelog"));
    assert!(off.len() < SESSION_START_BUDGET_BYTES);

    for level in ["lite", "full", "ultra"] {
        let rendered = render_lean_rules(level);
        assert!(rendered.contains(&format!("prose level: {level})")));
        assert!(rendered.contains("## 4. Prose levels"));
        assert!(rendered.contains("## 5. Routing"));
        assert!(rendered.contains("changelog"));
        assert!(rendered.len() < SESSION_START_BUDGET_BYTES);
        assert_eq!(rendered, render_lean_rules(level));
        assert!(off.len() < rendered.len());
    }

    assert!(!render_lean_rules_for("lite", false).contains("toolSummary"));
    let agy_lite = render_lean_rules_for("lite", true);
    assert!(agy_lite.contains("toolSummary"));
    assert!(agy_lite.contains("update_steps"));
    assert!(agy_lite.len() < SESSION_START_BUDGET_BYTES);
    assert_eq!(agy_lite, render_lean_rules_for("lite", true));
    assert!(render_lean_rules_for("off", true).len() < agy_lite.len());
}

#[cfg(feature = "code")]
#[test]
fn session_start_surfaces_workspace_code_graph_and_cached_docs_without_writes() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("demo-ws");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo-ws\"\n[dependencies]\nserde = \"1\"\ntokio = \"1\"\nclap = \"4\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn run() {}\n").unwrap();

    let code_db = write_test_code_db(
        &state,
        &repo,
        Some("compiler"),
        &["src/lib.rs", "src/main.rs", "crates/core/lib.rs"],
        5,
    );
    #[cfg(feature = "library")]
    let (serde_db, tokio_db) = {
        let s = write_test_doc_db(&state, "serde", "1.0", true);
        let tk = write_test_doc_db(&state, "tokio", "1.45", true);
        write_test_doc_db(&state, "clap", "4.0", false);
        write_test_doc_db(&state, "flask", "3.0", true);
        (s, tk)
    };

    let code_bytes_before = fs::read(&code_db).unwrap();
    #[cfg(feature = "library")]
    let (serde_bytes_before, tokio_bytes_before) =
        (fs::read(&serde_db).unwrap(), fs::read(&tokio_db).unwrap());
    let repo_entries_before: Vec<String> = fs::read_dir(&repo)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();

    let settings = Settings {
        resident: false,
        clean_days: 0,
        ..Default::default()
    };
    let run_start = |sid: &str, extra: Value| {
        let mut ev = json!({
            "hook_event_name": "SessionStart",
            "session_id": sid,
            "cwd": repo.to_string_lossy(),
        });
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                ev[k] = v.clone();
            }
        }
        handle(&state, &settings, &ev).unwrap()
    };

    let r1 = run_start("ws-s1", json!({})).expect("SessionStart capabilities");
    let r2 = run_start("ws-s2", json!({})).expect("SessionStart capabilities");
    assert_eq!(r1, r2, "SessionStart output must be byte-identical");

    let ctx = r1["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert_eq!(ctx.lines().count(), 1, "must be one compact line:\n{ctx}");
    assert!(
        ctx.contains("Code Graph (compiler, 3 files, 2 blocks, 5 symbols; batch via footnote_code(target=[...]))"),
        "{ctx}"
    );
    #[cfg(feature = "library")]
    {
        assert!(
            ctx.contains("cached Library docs (serde, tokio; use footnote_recall(all=true))"),
            "{ctx}"
        );
        assert!(!ctx.contains("clap"), "keyword-only docs excluded: {ctx}");
        assert!(!ctx.contains("flask"), "unrelated docs excluded: {ctx}");
    }

    // Zero writes to repo, code.db, or docs/*.db (and no journal/WAL sidecars).
    let repo_entries_after: Vec<String> = fs::read_dir(&repo)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(repo_entries_before, repo_entries_after);
    assert_eq!(fs::read(&code_db).unwrap(), code_bytes_before);
    for ext in ["-wal", "-shm", "-journal"] {
        assert!(!PathBuf::from(format!("{}{ext}", code_db.display())).exists());
    }
    #[cfg(feature = "library")]
    {
        assert_eq!(fs::read(&serde_db).unwrap(), serde_bytes_before);
        assert_eq!(fs::read(&tokio_db).unwrap(), tokio_bytes_before);
        for db_p in [&serde_db, &tokio_db] {
            assert!(!PathBuf::from(format!("{}-journal", db_p.display())).exists());
            let wal = PathBuf::from(format!("{}-wal", db_p.display()));
            assert!(
                !wal.exists() || fs::metadata(&wal).unwrap().len() == 0,
                "read-only SessionStart must not append WAL frames to {}",
                db_p.display()
            );
        }
    }

    // Subagent binding suppression (both event flag and setting).
    assert!(run_start("ws-sub1", json!({"subagent": true})).is_none());
    let binding_settings = Settings {
        resident: false,
        clean_days: 0,
        subagent_context: "binding".into(),
        ..Default::default()
    };
    assert!(
        handle(
            &state,
            &binding_settings,
            &json!({"hook_event_name": "SessionStart", "session_id": "ws-sub2", "cwd": repo.to_string_lossy()}),
        )
        .unwrap()
        .is_none()
    );

    // Product toggles: code.enabled=false and library.enabled=false.
    #[cfg(feature = "library")]
    {
        fs::write(state.join("code.json"), r#"{"enabled":false}"#).unwrap();
        let docs_only = run_start("ws-no-code", json!({})).expect("docs only");
        let docs_ctx = docs_only["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(!docs_ctx.contains("Code Graph"), "{docs_ctx}");
        assert!(
            docs_ctx.contains("cached Library docs (serde, tokio"),
            "{docs_ctx}"
        );

        fs::remove_file(state.join("code.json")).unwrap();
        fs::write(state.join("library.json"), r#"{"enabled":false}"#).unwrap();
        let code_only = run_start("ws-no-lib", json!({})).expect("code only");
        let code_ctx = code_only["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(code_ctx.contains("Code Graph (compiler"), "{code_ctx}");
        assert!(!code_ctx.contains("cached Library docs"), "{code_ctx}");

        fs::write(state.join("code.json"), r#"{"enabled":false}"#).unwrap();
        assert!(run_start("ws-neither", json!({})).is_none());
        fs::remove_file(state.join("code.json")).unwrap();
        fs::remove_file(state.join("library.json")).unwrap();
    }

    // Corrupt code.db fails closed cleanly without breaking SessionStart.
    fs::write(&code_db, b"not a sqlite file").unwrap();
    let after_corrupt = run_start("ws-corrupt", json!({}));
    #[cfg(feature = "library")]
    {
        let corrupt_ctx = after_corrupt.expect("docs survive corrupt code.db")
            ["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!corrupt_ctx.contains("Code Graph"), "{corrupt_ctx}");
        assert!(corrupt_ctx.contains("cached Library docs"), "{corrupt_ctx}");
    }
    #[cfg(not(feature = "library"))]
    assert!(after_corrupt.is_none());
}

#[cfg(feature = "code")]
#[test]
fn runtime_layout_cue_detects_workspaces_and_refuses_links() {
    let dir = tempfile::tempdir().unwrap();
    let py_repo = dir.path().join("py-src");
    fs::create_dir_all(py_repo.join("src/mypkg")).unwrap();
    fs::write(py_repo.join("pyproject.toml"), "[project]\nname = \"p\"\n").unwrap();
    fs::write(py_repo.join("src/mypkg/__init__.py"), "").unwrap();
    assert_eq!(
        super::workspace::runtime_layout_cue(&py_repo).as_deref(),
        Some("py: src/ (PYTHONPATH=src)")
    );
    let cold = super::workspace::probe_cold_workspace_orientation(&py_repo).unwrap();
    assert!(cold.contains("layout: py: src/ (PYTHONPATH=src)"), "{cold}");

    // Single .py module directly inside src/ also qualifies; plain non-workspace Rust does not.
    let py_mod = dir.path().join("py-mod");
    fs::create_dir_all(py_mod.join("src")).unwrap();
    fs::write(py_mod.join("pyproject.toml"), "[project]\nname = \"m\"\n").unwrap();
    fs::write(py_mod.join("src/cli.py"), "x = 1\n").unwrap();
    assert_eq!(
        super::workspace::runtime_layout_cue(&py_mod).as_deref(),
        Some("py: src/ (PYTHONPATH=src)")
    );

    let plain_rust = dir.path().join("plain-rust");
    fs::create_dir_all(plain_rust.join("src")).unwrap();
    fs::write(
        plain_rust.join("Cargo.toml"),
        "[package]\nname = \"solo\"\n",
    )
    .unwrap();
    fs::write(plain_rust.join("src/main.rs"), "fn main() {}\n").unwrap();
    assert_eq!(super::workspace::runtime_layout_cue(&plain_rust), None);

    // Rust workspace + Go workspace combine cleanly.
    let ws = dir.path().join("multi-ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n").unwrap();
    fs::write(ws.join("go.work"), "go 1.22\n").unwrap();
    assert_eq!(
        super::workspace::runtime_layout_cue(&ws).as_deref(),
        Some("rust: workspace, go: workspace")
    );

    // Symlink/junction src directory or manifest must be ignored.
    let linked = dir.path().join("linked-py");
    let external = dir.path().join("ext-src");
    fs::create_dir_all(external.join("evil")).unwrap();
    fs::write(external.join("evil/__init__.py"), "").unwrap();
    fs::create_dir_all(&linked).unwrap();
    fs::write(linked.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    #[cfg(unix)]
    let made_link = std::os::unix::fs::symlink(&external, linked.join("src")).is_ok();
    #[cfg(windows)]
    let made_link = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(linked.join("src"))
        .arg(&external)
        .status()
        .is_ok_and(|s| s.success());
    if made_link {
        assert_eq!(super::workspace::runtime_layout_cue(&linked), None);
    }
}

#[cfg(feature = "code")]
#[test]
fn session_start_omits_workspace_capabilities_on_unindexed_folder_and_respects_tight_budget() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let empty_repo = t.path().join("unindexed-folder");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&empty_repo).unwrap();

    let settings = Settings {
        resident: false,
        clean_days: 0,
        ..Default::default()
    };
    assert!(
        handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": "empty-s1",
                "cwd": empty_repo.to_string_lossy()
            }),
        )
        .unwrap()
        .is_none()
    );

    // Many ready matching docs + Code Graph must remain bounded <= MAX_WORKSPACE_CAPABILITY_BYTES.
    let busy_repo = t.path().join("busy-repo");
    fs::create_dir_all(&busy_repo).unwrap();
    write_test_code_db(
        &state,
        &busy_repo,
        Some("resolved"),
        &["src/main.rs", "src/lib.rs"],
        4,
    );
    #[cfg(feature = "library")]
    {
        let mut deps = String::from("[package]\nname = \"busy\"\n[dependencies]\n");
        for i in 1..=12 {
            let name = format!("crate{i:02}");
            deps.push_str(&format!("{name} = \"1\"\n"));
            write_test_doc_db(&state, &name, "1.0", true);
        }
        fs::write(busy_repo.join("Cargo.toml"), deps).unwrap();
        let bounded = handle(
            &state,
            &settings,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": "busy-s1",
                "cwd": busy_repo.to_string_lossy()
            }),
        )
        .unwrap()
        .expect("capabilities");
        let cap_ctx = bounded["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(cap_ctx.lines().count(), 1, "{cap_ctx}");
        assert!(
            cap_ctx.len() <= MAX_WORKSPACE_CAPABILITY_BYTES,
            "capability line {}B > cap:\n{cap_ctx}",
            cap_ctx.len()
        );
        assert!(
            cap_ctx.contains("+6 more;"),
            "expected overflow summary: {cap_ctx}"
        );
    }

    // Tight 500-byte SessionStart budget: binding guardrail + project-context must not be displaced.
    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                {
                    "text": "Binding guardrail: always run full verification before merging.",
                    "kind": "preference",
                    "scope": "global",
                    "observed_at": "2026-11-26",
                    "tags": ["binding"]
                },
                {
                    "text": format!("Project context note: {}", "context ".repeat(28)),
                    "kind": "fact",
                    "scope": "busy-repo",
                    "observed_at": "2026-11-26",
                    "tags": ["project-context"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let tight = Settings {
        resident: false,
        clean_days: 0,
        turn_budget_chars: 500,
        ..Default::default()
    };
    let tight_out = handle(
        &state,
        &tight,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "tight-ws",
            "cwd": busy_repo.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("tight output");
    let tight_ctx = tight_out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        tight_ctx.len() <= 500,
        "exceeded 500B budget ({}B):\n{tight_ctx}",
        tight_ctx.len()
    );
    assert!(tight_ctx.contains("Binding guardrail"), "{tight_ctx}");
    let st = load_session(&session_path(&state.join("memory-hook"), "tight-ws"));
    assert!(
        !st.shown.is_empty() && st.shown.len() <= 2,
        "st.shown must only record rendered memories: {:?}",
        st.shown
    );
}

#[cfg(feature = "code")]
#[test]
fn session_start_surfaces_cold_workspace_orientation_only_when_lean_rules_enabled() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("cold-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join(".git/objects")).unwrap();
    fs::create_dir_all(repo.join(".git/refs")).unwrap();
    fs::write(
        repo.join(".git/config"),
        "[core]\n\trepositoryformatversion = 0\n",
    )
    .unwrap();
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/cold\n").unwrap();
    fs::write(repo.join("Makefile"), "test:\n\tpytest\n").unwrap();

    let ev = |sid: &str| {
        json!({
            "hook_event_name": "SessionStart",
            "session_id": sid,
            "cwd": repo.to_string_lossy()
        })
    };

    // With lean_rules=false and no Code Graph/memories, SessionStart omits cold workspace orientation.
    let no_lean = Settings {
        resident: false,
        clean_days: 0,
        lean_rules: false,
        ..Default::default()
    };
    let no_lean_ctx = hook_context(handle(&state, &no_lean, &ev("cold-nolean")).unwrap());
    assert!(
        !no_lean_ctx.contains("Footnote workspace: "),
        "{no_lean_ctx}"
    );

    // With lean_rules=true, cold unindexed repos still get top/git/scripts orientation.
    let lean = Settings {
        resident: false,
        clean_days: 0,
        lean_rules: true,
        ..Default::default()
    };
    let out = handle(&state, &lean, &ev("cold-lean"))
        .unwrap()
        .expect("cold orientation + lean rules");
    let ctx = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("Footnote workspace: "), "{ctx}");
    assert!(ctx.contains("top: src/, Makefile"), "{ctx}");
    assert!(!ctx.contains("tree: "), "{ctx}");
    assert!(ctx.contains("git: feature/cold"), "{ctx}");
    assert!(ctx.contains("scripts: test"), "{ctx}");

    fs::write(
        repo.join(".git/HEAD"),
        "ref: refs/heads/feature/unsafe;marker\n",
    )
    .unwrap();
    let orientation = super::workspace::probe_cold_workspace_orientation(&repo).unwrap();
    assert!(!orientation.contains("git:"), "{orientation}");
    assert!(!orientation.contains("marker"), "{orientation}");
}

#[cfg(feature = "code")]
#[test]
fn layout_depth2_lists_children_skips_hidden_ignores_and_respects_budget() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("layout-repo");
    fs::create_dir_all(repo.join("tests/nested")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("__pycache__")).unwrap();
    fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(repo.join("empty_dir")).unwrap();
    fs::write(repo.join(".footnoteignore"), "secrets/\nsrc/ignored.py\n").unwrap();
    fs::create_dir_all(repo.join("secrets")).unwrap();
    fs::write(repo.join("secrets/token.txt"), "secret").unwrap();
    fs::write(repo.join("src/ignored.py"), "x = 1").unwrap();
    fs::write(repo.join("src/app.py"), "x = 2").unwrap();
    fs::write(repo.join("src/.env"), "K=V").unwrap();
    fs::write(repo.join("__pycache__/mod.pyc"), "bin").unwrap();
    for ch in ["a.py", "b.py", "c.py", "d.py", "e.py", "f.py"] {
        fs::write(repo.join("tests").join(ch), "").unwrap();
    }

    let tree = layout_depth2_entries(&repo).expect("tree");
    assert!(tree.contains("src/(app.py)"), "{tree}");
    assert!(
        tree.contains("tests/(nested/, a.py, b.py, c.py, d.py,+2)"),
        "{tree}"
    );
    assert!(!tree.contains("secrets"), "{tree}");
    assert!(!tree.contains("ignored.py"), "{tree}");
    assert!(!tree.contains(".env"), "{tree}");
    assert!(!tree.contains(".git"), "{tree}");
    assert!(!tree.contains("__pycache__"), "{tree}");
    assert!(!tree.contains("node_modules"), "{tree}");
    assert!(!tree.contains("empty_dir"), "{tree}");
    assert!(tree.len() <= 260, "tree exceeded 260B: {tree}");

    // #613: `top:` never repeats a directory that `tree:` already lists.
    let top = top_level_entries(&repo, &tree).unwrap_or_default();
    assert_eq!(top, "empty_dir/", "{top}");
    let full_top = top_level_entries(&repo, "").unwrap();
    assert!(
        full_top.contains("src/") && full_top.contains("tests/"),
        "{full_top}"
    );
    assert!(full_top.len() > top.len());
    assert!(!full_top.contains("secrets"), "{full_top}");

    // End-to-end SessionStart keeps both top: and tree: strictly <= MAX_WORKSPACE_CAPABILITY_BYTES.
    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let lean = Settings {
        resident: false,
        clean_days: 0,
        lean_rules: true,
        ..Default::default()
    };
    let out = handle(
        &state,
        &lean,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "layout-s1",
            "cwd": repo.to_string_lossy()
        }),
    )
    .unwrap()
    .expect("session start");
    let ctx = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("tree: "), "{ctx}");
    let ws_line = ctx
        .lines()
        .find(|l| l.starts_with("Footnote workspace: "))
        .unwrap();
    assert!(
        ws_line.len() <= MAX_WORKSPACE_CAPABILITY_BYTES,
        "workspace line {}B > {}: {ws_line}",
        ws_line.len(),
        MAX_WORKSPACE_CAPABILITY_BYTES
    );
}

#[cfg(all(feature = "library", feature = "code"))]
#[test]
fn extract_file_imports_handles_rust_python_js_go_and_256kb_cap() {
    let t = tempfile::tempdir().unwrap();

    let rs = t.path().join("lib.rs");
    fs::write(
        &rs,
        "use std::fs;\nuse crate::app;\nuse serde::{Deserialize, Serialize};\npub(crate) use tokio::{\n    sync::Mutex,\n};\nextern crate anyhow;\n",
    )
    .unwrap();
    assert_eq!(
        extract_file_imports(&rs),
        vec![
            ("cargo".into(), "anyhow".into()),
            ("cargo".into(), "serde".into()),
            ("cargo".into(), "tokio".into()),
        ]
    );

    let py = t.path().join("app.py");
    fs::write(
        &py,
        "import os, yaml, json\nfrom pathlib import Path\nfrom fastapi.routing import APIRouter\nfrom .local import helper\n",
    )
    .unwrap();
    assert_eq!(
        extract_file_imports(&py),
        vec![
            ("pypi".into(), "fastapi".into()),
            ("pypi".into(), "pyyaml".into()),
        ]
    );

    let ts = t.path().join("page.tsx");
    fs::write(
        &ts,
        "import fs from 'node:fs';\nimport React from 'react';\nimport { useTable } from '@tanstack/react-table/build';\nimport './local.css';\nconst req = require(\"express/lib/router\");\n",
    )
    .unwrap();
    assert_eq!(
        extract_file_imports(&ts),
        vec![
            ("npm".into(), "@tanstack/react-table".into()),
            ("npm".into(), "express".into()),
            ("npm".into(), "react".into()),
        ]
    );

    let go = t.path().join("main.go");
    fs::write(
        &go,
        "package main\nimport (\n\t\"fmt\"\n\t\"github.com/gin-gonic/gin\"\n\t\"gopkg.in/yaml.v3\"\n)\n",
    )
    .unwrap();
    assert_eq!(
        extract_file_imports(&go),
        vec![("go".into(), "gin".into()), ("go".into(), "yaml".into()),]
    );

    // Imports past 256 KB cap are ignored cleanly.
    let big = t.path().join("huge.rs");
    let mut content = String::from("use serde::Serialize;\n");
    content.push_str(&"// padding\n".repeat(30_000));
    content.push_str("use late_crate::NeverSeen;\n");
    fs::write(&big, content).unwrap();
    assert_eq!(
        extract_file_imports(&big),
        vec![("cargo".into(), "serde".into())]
    );
}

#[cfg(all(feature = "library", feature = "code"))]
#[test]
fn extract_file_imports_ignores_commented_and_string_literal_imports() {
    let t = tempfile::tempdir().unwrap();

    let rs = t.path().join("fake.rs");
    fs::write(
        &rs,
        concat!(
            "// use fake_comment::Item;\n",
            "/* extern crate fake_block; */\n",
            "const DOC: &str = \"use fake_str::Item;\";\n",
            "use serde::Serialize;\n",
        ),
    )
    .unwrap();
    assert_eq!(
        extract_file_imports(&rs),
        vec![("cargo".into(), "serde".into())]
    );

    let py = t.path().join("fake.py");
    fs::write(
        &py,
        concat!(
            "\"\"\"\nimport fake_doc\nfrom fake_doc_from import X\n\"\"\"\n",
            "# import fake_comment\n",
            "msg = \"import fake_str\"\n",
            "import yaml\n",
            "from PIL import Image\n",
        ),
    )
    .unwrap();
    assert_eq!(
        extract_file_imports(&py),
        vec![
            ("pypi".into(), "pillow".into()),
            ("pypi".into(), "pyyaml".into()),
        ]
    );

    let ts = t.path().join("fake.tsx");
    fs::write(
        &ts,
        concat!(
            "// import a from 'fake-comment';\n",
            "/* const b = require('fake-block'); */\n",
            "const s = \"import c from 'fake-str'\";\n",
            "import React from 'react';\n",
            "export const App = () => <div>{s}</div>;\n",
        ),
    )
    .unwrap();
    assert_eq!(
        extract_file_imports(&ts),
        vec![("npm".into(), "react".into())]
    );

    let go = t.path().join("fake.go");
    fs::write(
        &go,
        concat!(
            "package main\n",
            "// import \"github.com/fake/comment\"\n",
            "const s = `import \"github.com/fake/str\"`\n",
            "import \"github.com/gin-gonic/gin\"\n",
        ),
    )
    .unwrap();
    assert_eq!(extract_file_imports(&go), vec![("go".into(), "gin".into())]);
}

#[cfg(all(feature = "library", feature = "code"))]
#[test]
fn cached_text_is_capped_at_256kb_before_parsing() {
    let mut big_text = String::from("use serde::Serialize;\n// ");
    big_text.push_str(&"é".repeat(132_000));
    big_text.push_str("\nuse late_crate::NeverSeen;\n");
    assert!(big_text.len() > 256 * 1024);
    assert_eq!(
        extract_file_imports_from_text("rs", &big_text),
        vec![("cargo".into(), "serde".into())]
    );

    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    for site in ["serde", "late_crate"] {
        let db = state.join("docs").join(site).join("1.0.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let c = crate::app::open(&db, true).unwrap();
        c.execute(
            "INSERT INTO sources(root, path, sha256, revision, status, extractor) VALUES ('r', 'p.md', 's', 1, 'indexed', 'md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id, heading, page, line, text) VALUES (1, 'H', NULL, 1, 'doc body')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension) VALUES ('m', '{}', 'h', 2)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model, kind, id, signature, vector) VALUES ('m', 'chunk', 1, 'sig', '[1.0,0.0]')",
            [],
        )
        .unwrap();
    }
    assert_eq!(
        probe_jit_doc_hints_with_text(&state, &repo, "src/main.rs", &[], Some(&big_text)),
        vec!["serde".to_string()]
    );
}

#[cfg(all(feature = "library", feature = "code"))]
#[test]
fn pre_tool_use_jit_doc_hints_emit_once_per_session_and_respect_budget() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("jit-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);

    let src_file = repo.join("src/main.rs");
    fs::write(
        &src_file,
        "use serde::Serialize;\nuse clap::Parser;\nuse uncached_pkg::Foo;\nfn main() {}\n",
    )
    .unwrap();

    // Ready doc corpus (serde) vs keyword-only corpus (clap) vs generic language doc (rust-book).
    let write_doc = |site: &str, version: &str, ready: bool| {
        let db = state.join("docs").join(site).join(format!("{version}.db"));
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let c = crate::app::open(&db, true).unwrap();
        c.execute(
            "INSERT INTO sources(root, path, sha256, revision, status, extractor) VALUES ('r', 'p.md', 's', 1, 'indexed', 'md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id, heading, page, line, text) VALUES (1, 'H', NULL, 1, 'doc body')",
            [],
        )
        .unwrap();
        if ready {
            c.execute(
                "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension) VALUES ('m', '{}', 'h', 2)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings(model, kind, id, signature, vector) VALUES ('m', 'chunk', 1, 'sig', '[1.0,0.0]')",
                [],
            )
            .unwrap();
        }
    };
    write_doc("serde", "1.0", true);
    write_doc("clap", "4.0", false);
    write_doc("rust-book", "latest", true);

    let settings = Settings {
        resident: false,
        clean_days: 0,
        ..Default::default()
    };
    let edit_ev = |sid: &str| {
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": sid,
            "cwd": repo.to_string_lossy(),
            "tool_name": "Edit",
            "tool_input": {"file_path": src_file.to_string_lossy()}
        })
    };

    // (a) First edit emits compact hint for ready cached `serde` only (skips keyword-only `clap`, uncached `uncached_pkg`, and generic `rust-book`).
    let first = handle(&state, &settings, &edit_ev("jit-s1"))
        .unwrap()
        .expect("expected JIT doc hint");
    let ctx = first["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert_eq!(ctx.lines().count(), 1, "{ctx}");
    assert!(ctx.contains("serde"), "{ctx}");
    assert!(!ctx.contains("clap"), "{ctx}");
    assert!(!ctx.contains("uncached_pkg"), "{ctx}");
    assert!(!ctx.contains("rust-book"), "{ctx}");

    // (b) Second edit in the same session deduplicates the hint.
    assert!(
        handle(&state, &settings, &edit_ev("jit-s1"))
            .unwrap()
            .is_none()
    );

    // SessionStart clears docs_shown so a new compacted context surfaces it again.
    let _ = handle(
        &state,
        &settings,
        &json!({"hook_event_name": "SessionStart", "session_id": "jit-s1", "cwd": repo.to_string_lossy()}),
    )
    .unwrap();
    let after_start = handle(&state, &settings, &edit_ev("jit-s1"))
        .unwrap()
        .expect("expected JIT doc hint after SessionStart reset");
    assert!(
        after_start["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("serde")
    );

    // (c) Tight budget never lets DocHints displace anchored memories and does not mark dropped hints as shown.
    let mem_db = state.join("memory.db");
    {
        let mut c = crate::app::open(&mem_db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([{
                "text": format!("Anchored invariant for main.rs: {}", "keep ".repeat(14)),
                "kind": "fact",
                "scope": "jit-repo",
                "observed_at": "2026-11-26",
                "code": ["src/main.rs"]
            }]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let tight = Settings {
        resident: false,
        clean_days: 0,
        turn_budget_chars: 260,
        ..Default::default()
    };
    let tight_res = handle(&state, &tight, &edit_ev("jit-tight"))
        .unwrap()
        .expect("anchored memory fits");
    let tight_ctx = tight_res["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(tight_ctx.len() <= 260, "{tight_ctx}");
    assert!(tight_ctx.contains("Anchored invariant"), "{tight_ctx}");
    assert!(!tight_ctx.contains("Cached Library docs"), "{tight_ctx}");
    let st = load_session(&session_path(&state.join("memory-hook"), "jit-tight"));
    assert!(
        st.docs_shown.is_empty(),
        "dropped doc hint must not enter docs_shown: {:?}",
        st.docs_shown
    );
}

/// #45: `rules/lean/LEAN-B.md` must declare the ordered code ladder, never-cut invariants,
/// diff-sized edits / no tool recaps, all four prose levels, explicit durable-prose exclusions,
/// and strong-to-cheap mechanical routing.
#[test]
fn lean_b_markdown_enforces_all_issue_45_rule_invariants() {
    let doc = include_str!("../../../rules/lean/LEAN-B.md").replace("\r\n", "\n");
    let lower = doc.to_ascii_lowercase();

    assert!(
        lower.contains("not on by default"),
        "LEAN-B.md must state opt-in status:\n{doc}"
    );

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

    for required in [
        "new public behavior",
        "narrow or single-function fix adds no test files unless the user asks",
        "before full-suite discovery",
    ] {
        assert!(
            ladder.contains(required),
            "code ladder missing `{required}`:\n{ladder}"
        );
    }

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
