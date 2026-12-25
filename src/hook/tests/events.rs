//! Each session event handler, called directly with its own context (#525).
use super::*;

/// A git repository `events-repo` and a memory database with one binding rule and one project fact.
fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("events-repo");
    fs::create_dir_all(state.join("memory-hook")).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    let mut c = crate::app::open(&state.join("memory.db"), true).unwrap();
    crate::memory::remember(
        &mut c,
        &json!([
            {
                "text": "Binding rule: handler tests check one session event at a time.",
                "kind": "preference",
                "scope": "global",
                "observed_at": "2026-12-08",
                "tags": ["binding"]
            },
            {
                "text": "The allocator scoring favours anchored fixes over plain facts.",
                "kind": "fact",
                "scope": "events-repo",
                "observed_at": "2026-12-08"
            }
        ]),
        &[],
        "cli",
    )
    .unwrap();
    (t, state, repo)
}

fn settings() -> Settings {
    Settings {
        resident: false,
        clean_days: 0,
        ..Default::default()
    }
}

/// Runs `f` with the context `handle` would build for `event`, over the session `st`.
fn with_ctx<R>(
    state: &Path,
    s: &Settings,
    event: &Value,
    st: &mut Session,
    sync: &mut Option<SharedDeliverySync>,
    f: impl FnOnce(EventCtx<'_>) -> R,
) -> R {
    let e = Event::normalize(event);
    let repo = read_repo(&e.cwd);
    let project = project_of_repo(&e.cwd, &repo);
    let dir = state.join("memory-hook");
    let path = session_path(&dir, &e.session);
    let session_id = safe_session_id(&e.session);
    let db = s.db(state);
    let observed = Observed {
        reset_epoch: st.reset_epoch,
        turn_epoch: st.turn_epoch,
        turns: st.turns,
    };
    f(EventCtx {
        env: HookEnv {
            state,
            s,
            e: &e,
            repo: &repo,
            project: &project,
            dir: &dir,
            path: &path,
            session_id: &session_id,
            db: &db,
            env: Some(&|_| None),
        },
        st,
        sync,
        observed,
    })
}

fn additional_context(out: &Value) -> &str {
    out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
}

#[test]
fn session_start_handler_resets_the_context_and_leaves_the_save_to_the_caller() {
    let (_t, state, repo) = fixture();
    let s = settings();
    let event = json!({"hook_event_name": "SessionStart", "session_id": "ev-start", "cwd": repo.to_string_lossy()});
    let mut st = Session {
        handoff_asked: true,
        turn_epoch: 5,
        shown: vec![999],
        ..Default::default()
    };
    let out = with_ctx(&state, &s, &event, &mut st, &mut None, handle_session_start)
        .unwrap()
        .expect("startup pack");
    assert!(
        additional_context(&out).contains("check one session event at a time"),
        "{out}"
    );
    assert!(!st.handoff_asked);
    assert_eq!(st.turn_epoch, 0);
    assert!(!st.shown.contains(&999), "{:?}", st.shown);
    assert!(!st.shown.is_empty(), "the delivered pack is marked shown");
    assert!(
        !session_path(&state.join("memory-hook"), "ev-start").exists(),
        "the caller saves the session"
    );
}

#[test]
fn prompt_handler_counts_the_turn_recalls_and_saves_the_session_itself() {
    let (_t, state, repo) = fixture();
    let s = settings();
    let event = json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "ev-prompt",
        "cwd": repo.to_string_lossy(),
        "prompt": "Explain allocator scoring"
    });
    let mut st = Session::default();
    let err = with_ctx(&state, &s, &event, &mut st, &mut None, handle_prompt_submit).unwrap_err();
    assert!(err.to_string().contains("sync not opened"), "{err}");

    let mut st = Session::default();
    let mut sync = None;
    let out = with_ctx(&state, &s, &event, &mut st, &mut sync, |cx| {
        let e = cx.env.e;
        *cx.sync = Some(SharedDeliverySync::open(
            cx.env.dir,
            cx.st,
            e,
            cx.env.project,
            cx.env.db,
            false,
        ));
        handle_prompt_submit(cx)
    })
    .unwrap()
    .expect("recalled memory");
    assert!(
        additional_context(&out).contains("allocator scoring favours anchored fixes"),
        "{out}"
    );
    assert_eq!(st.turns, 1);
    assert!(sync.is_none(), "the handler commits the sync");
    let saved = load_session(&session_path(&state.join("memory-hook"), "ev-prompt"));
    assert_eq!(saved.turns, 1, "the handler saves the session");
    assert_eq!(saved.shown, st.shown);
}

#[test]
fn stop_handler_asks_for_the_periodic_save_only_when_due() {
    let (_t, state, repo) = fixture();
    let s = settings();
    let event =
        json!({"hook_event_name": "Stop", "session_id": "ev-stop", "cwd": repo.to_string_lossy()});

    let mut st = Session {
        turns: 1,
        turn_prompt_hash: Some("h".into()),
        ..Default::default()
    };
    let out = with_ctx(&state, &s, &event, &mut st, &mut None, handle_stop).unwrap();
    assert!(out.is_none(), "{out:?}");
    assert_eq!(st.turn_prompt_hash, None, "a quiet Stop ends the turn");

    let mut st = Session {
        turns: s.every_turns,
        ..Default::default()
    };
    let out = with_ctx(&state, &s, &event, &mut st, &mut None, handle_stop)
        .unwrap()
        .expect("save request");
    assert_eq!(out["decision"], "block");
    let reason = out["reason"].as_str().unwrap();
    assert!(reason.contains("footnote_remember"), "{reason}");
    assert!(reason.contains("\"events-repo\""), "{reason}");
    assert_eq!(st.asked_at, s.every_turns);
    assert!(
        !session_path(&state.join("memory-hook"), "ev-stop").exists(),
        "the caller saves the session"
    );
}

#[test]
fn event_reads_the_repository_once_and_shares_it() {
    let (_t, _state, repo) = fixture();
    let e = Event::normalize(&json!({
        "hook_event_name": "PostToolUse",
        "cwd": repo.to_string_lossy(),
    }));
    let first: *const Repo = e.repo();
    let second: *const Repo = e.repo();
    assert!(std::ptr::eq(first, second));
    assert!(matches!(e.repo(), Repo::Read(_) | Repo::AskGit));
}

#[test]
fn micro_prompt_detection_abstains_on_acks_and_keeps_substantive_prompts() {
    for ack in [
        "",
        "   ",
        "...",
        "👍",
        "ok",
        "OK!",
        "go",
        "yes",
        "no",
        "continue",
        "oui",
        "non",
        "merci",
        "thanks",
        "lgtm",
        "ship it",
        "go all",
        "enchaine",
        "enchaîne",
        "do it",
        "proceed",
        "vas-y",
        "c'est bon",
    ] {
        assert!(is_micro_prompt(ack), "expected micro prompt: {ack:?}");
    }

    for keep in [
        "Explain allocator scoring",
        "fix auth",
        "why?",
        "what failed?",
        "src/hook/mod.rs",
        "check foo::bar",
        "fix my_symbol",
        "check mod.rs",
        "fix #123",
        "check buildQuery",
        "`ok`",
        "ok, now update the allocator budget",
    ] {
        assert!(
            !is_micro_prompt(keep),
            "expected non-micro prompt: {keep:?}"
        );
    }
}

#[test]
fn prompt_handler_abstains_on_micro_prompt_and_logs_recall_skip() {
    let (_t, state, repo) = fixture();
    let s = settings();
    let event = json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "ev-micro",
        "cwd": repo.to_string_lossy(),
        "prompt": "ship it"
    });
    let mut st = Session::default();
    let mut sync = None;
    let out = with_ctx(&state, &s, &event, &mut st, &mut sync, |cx| {
        let e = cx.env.e;
        *cx.sync = Some(SharedDeliverySync::open(
            cx.env.dir,
            cx.st,
            e,
            cx.env.project,
            cx.env.db,
            false,
        ));
        handle_prompt_submit(cx)
    })
    .unwrap();
    assert!(out.is_none(), "micro prompt should inject nothing: {out:?}");
    let act_raw = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    let rows: Vec<Value> = act_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        rows.iter().any(|r| r["session"] == "ev-micro"
            && r["event"] == "recall_skip"
            && r["reason"] == "micro_prompt"),
        "{rows:?}"
    );
}

#[test]
fn stop_handler_defers_periodic_save_above_stop_defer_tokens() {
    let (t, state, repo) = fixture();
    let transcript = t.path().join("transcript.jsonl");
    let write_tokens = |tokens: u64| {
        let row = json!({
            "type": "assistant",
            "message": { "usage": { "input_tokens": tokens } }
        });
        fs::write(&transcript, format!("{row}\n")).unwrap();
    };
    let event = json!({
        "hook_event_name": "Stop",
        "session_id": "ev-defer",
        "cwd": repo.to_string_lossy(),
        "transcript_path": transcript.to_string_lossy()
    });

    // Above default threshold (70k) and below handoff_tokens (140k): periodic save is deferred.
    let s = settings();
    assert_eq!(s.stop_defer_tokens, 70_000);
    write_tokens(85_000);
    let mut st = Session {
        turns: s.every_turns,
        turn_prompt_hash: Some("h".into()),
        ..Default::default()
    };
    let out = with_ctx(&state, &s, &event, &mut st, &mut None, handle_stop).unwrap();
    assert!(out.is_none(), "expected deferral above 70k: {out:?}");
    assert_eq!(st.asked_at, 0, "deferred save must not mark asked_at");
    assert_eq!(st.turn_prompt_hash, None);

    // Below threshold (69_999): periodic save fires normally.
    write_tokens(69_999);
    let mut st = Session {
        turns: s.every_turns,
        ..Default::default()
    };
    let out = with_ctx(&state, &s, &event, &mut st, &mut None, handle_stop)
        .unwrap()
        .expect("low-context save request");
    assert_eq!(out["decision"], "block");
    assert_eq!(st.asked_at, s.every_turns);

    // Threshold 0 disables deferral even at 85k.
    write_tokens(85_000);
    let s_disabled = Settings {
        stop_defer_tokens: 0,
        ..settings()
    };
    let mut st = Session {
        turns: s_disabled.every_turns,
        ..Default::default()
    };
    let out = with_ctx(&state, &s_disabled, &event, &mut st, &mut None, handle_stop)
        .unwrap()
        .expect("save request when stop_defer_tokens=0");
    assert_eq!(out["decision"], "block");
}

#[test]
fn stop_active_returns_early_without_scanning_transcript() {
    let (_t, state, repo) = fixture();
    let transcript = repo.join("transcript.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            r#"{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","message":{"role":"assistant","usage":{"input_tokens":190000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
            "\n"
        ),
    )
    .unwrap();
    let s = settings();
    let event = json!({
        "hook_event_name": "Stop",
        "session_id": "ev-stop-active",
        "cwd": repo.to_string_lossy(),
        "transcript_path": transcript.to_string_lossy(),
        "stop_hook_active": true
    });
    let before_capture = serde_json::to_value(crate::fix_capture::Capture::default()).unwrap();
    let mut st = Session {
        turns: s.every_turns,
        turn_prompt_hash: Some("h".into()),
        fix_capture: Some(crate::fix_capture::Capture::default()),
        ..Default::default()
    };
    let out = with_ctx(&state, &s, &event, &mut st, &mut None, handle_stop).unwrap();
    assert!(out.is_none());
    assert!(!st.handoff_asked);
    assert_eq!(st.turn_prompt_hash, None);
    // Confirm the transcript was never scanned (scan_from/taint_scan_from/fix_capture offset stay 0).
    assert_eq!(st.scan_from, 0);
    assert_eq!(st.taint_scan_from, 0);
    assert_eq!(
        serde_json::to_value(st.fix_capture.as_ref().unwrap()).unwrap(),
        before_capture
    );
}
