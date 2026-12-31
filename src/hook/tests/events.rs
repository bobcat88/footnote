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

#[test]
fn fused_stop_scan_tracks_taint_skills_and_fix_capture_in_one_pass() {
    let (_t, state, repo) = fixture();
    let src_dir = repo.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let file = src_dir.join("lib.rs");
    fs::write(&file, "pub fn ok() {}\n").unwrap();

    let skill_dir = state.join("skills").join("demo");
    fs::create_dir_all(&skill_dir).unwrap();
    let skill_md = skill_dir.join("SKILL.md");
    fs::write(&skill_md, "# demo\n").unwrap();

    let transcript = repo.join("transcript.jsonl");
    fs::write(&transcript, "").unwrap();
    let mut capture = crate::fix_capture::Capture::default();
    capture.start(transcript.to_str().unwrap(), repo.to_str().unwrap());

    let cwd_str = repo.to_string_lossy().to_string();
    let lines = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        json!({
            "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:00Z",
            "message": {"content": [{"type": "tool_use", "id": "r1", "name": "Read", "input": {"file_path": skill_md.to_string_lossy()}}]}
        }),
        json!({
            "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:01Z",
            "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}}]}
        }),
        json!({
            "type": "user", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:02Z",
            "toolUseResult": {"interrupted": false, "stdout": "FAILED"},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "Exit code 101"}]}
        }),
        json!({
            "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:03Z",
            "message": {"content": [{"type": "tool_use", "id": "e1", "name": "Edit", "input": {"file_path": "src/lib.rs"}}]}
        }),
        json!({
            "type": "user", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:04Z",
            "toolUseResult": {"filePath": file.to_string_lossy()},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "e1", "is_error": false, "content": "ok"}]}
        }),
        json!({
            "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:05Z",
            "message": {"content": [{"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "cargo test"}}]}
        }),
        json!({
            "type": "user", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:06Z",
            "toolUseResult": {"interrupted": false, "stdout": "ok"},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "is_error": false, "content": "ok"}]}
        }),
        json!({
            "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-25T10:00:07Z",
            "message": {"content": [{"type": "tool_use", "id": "w1", "name": "WebFetch", "input": {"url": "https://example.com"}}]}
        }),
    );
    fs::write(&transcript, &lines).unwrap();

    let s = Settings {
        activity: true,
        every_turns: 99,
        every_steps: 99,
        ..settings()
    };
    let event = json!({
        "hook_event_name": "Stop",
        "session_id": "ev-fused",
        "cwd": repo.to_string_lossy(),
        "transcript_path": transcript.to_string_lossy(),
    });
    let mut st = Session {
        fix_capture: Some(capture),
        skill_watch: vec![crate::skill_outcomes::Watch {
            name: "demo".into(),
            dir: skill_dir.to_string_lossy().into_owned(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let out = with_ctx(&state, &s, &event, &mut st, &mut None, handle_stop)
        .unwrap()
        .expect("fix recovery ask");
    assert_eq!(out["decision"], "block");
    assert!(
        out["reason"].as_str().unwrap().contains("src/lib.rs"),
        "expected fix recovery for src/lib.rs: {out}"
    );
    assert_eq!(st.steps, 3);
    assert_eq!(st.touched, vec!["src/lib.rs".to_string()]);
    assert!(
        st.skill_watch[0].read,
        "watched skill read must be recorded"
    );
    assert_eq!(st.scan_from, lines.len() as u64);
    #[cfg(feature = "library")]
    {
        assert_eq!(st.taint_scan_from, lines.len() as u64);
        assert_eq!(
            crate::agent_skills::session_untrusted_source(&state, "ev-fused").as_deref(),
            Some("WebFetch")
        );
    }
}

#[test]
fn a_stated_rule_in_a_short_session_is_asked_for_once() {
    let (t, state, repo) = fixture();
    let s = settings();
    let transcript = t.path().join("transcript.jsonl");
    fs::write(&transcript, "").unwrap();
    let event = |name: &str, prompt: &str| {
        json!({
            "hook_event_name": name,
            "session_id": "ev-signal",
            "cwd": repo.to_string_lossy(),
            "prompt": prompt,
            "transcript_path": transcript.to_string_lossy(),
        })
    };
    let dir = state.join("memory-hook");
    let path = session_path(&dir, "ev-signal");
    let prompt = |text: &str| {
        let mut st = load_session(&path);
        let mut sync = Some(SharedDeliverySync::deferred("ev-signal"));
        let ev = event("UserPromptSubmit", text);
        with_ctx(&state, &s, &ev, &mut st, &mut sync, handle_prompt_submit).unwrap();
        load_session(&path)
    };
    let stop = |st: &mut Session| {
        let ev = event("Stop", "");
        with_ctx(&state, &s, &ev, st, &mut None, handle_stop).unwrap()
    };

    let mut st = prompt("Rename the helper in lib.rs.");
    assert_eq!(st.save_signal, None);
    assert!(stop(&mut st).is_none());

    let mut st = prompt("From now on, never push on Fridays.");
    assert_eq!(st.save_signal, Some(0), "the signal is persisted");
    let out = stop(&mut st).expect("save request");
    assert_eq!(out["decision"], "block");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("Footnote memory: the user stated"),
        "{reason}"
    );
    assert!(reason.contains("\"events-repo\""), "{reason}");
    assert_eq!(st.save_signal, None);
    assert!(stop(&mut st).is_none(), "one request per signal");

    // Already saved during the turn.
    let mut st = prompt("Remember that staging is read-only.");
    fs::write(
        &transcript,
        "{\"name\":\"mcp__footnote-memory__footnote_remember\",\"input\":{}}\n",
    )
    .unwrap();
    assert!(stop(&mut st).is_none());
    assert_eq!(st.save_signal, None);

    // `/remember` is the save itself.
    let mut st = prompt("Decision: we keep SQLite.");
    st.embed = true;
    assert!(stop(&mut st).is_none());
    assert_eq!(st.save_signal, None);
}

#[test]
fn a_stated_rule_respects_the_stop_guards() {
    let (t, state, repo) = fixture();
    let s = settings();
    let transcript = t.path().join("transcript.jsonl");
    let event = json!({
        "hook_event_name": "Stop",
        "session_id": "ev-guard",
        "cwd": repo.to_string_lossy(),
        "transcript_path": transcript.to_string_lossy(),
    });
    let pending = || Session {
        turns: 1,
        save_signal: Some(0),
        ..Default::default()
    };
    let run = |event: &Value, st: &mut Session| {
        with_ctx(&state, &s, event, st, &mut None, handle_stop).unwrap()
    };
    let write_tokens = |tokens: u64| {
        let row = json!({"type": "assistant", "message": {"usage": {"input_tokens": tokens}}});
        fs::write(&transcript, format!("{row}\n")).unwrap();
    };

    write_tokens(1_000);
    let mut st = Session {
        subagent: true,
        ..pending()
    };
    assert!(run(&event, &mut st).is_none(), "disposable subagent");

    let mut continuing = event.clone();
    continuing["stop_hook_active"] = json!(true);
    let mut st = pending();
    assert!(run(&continuing, &mut st).is_none(), "continuation");
    assert_eq!(st.save_signal, Some(0));

    write_tokens(85_000);
    let mut st = pending();
    assert!(run(&event, &mut st).is_none(), "high context defers");
    assert_eq!(st.save_signal, Some(0));

    write_tokens(150_000);
    let mut st = pending();
    let out = run(&event, &mut st).expect("handoff");
    assert!(out["reason"].as_str().unwrap().contains("handoff"), "{out}");
    assert_eq!(st.save_signal, Some(0), "the signal waits for a later Stop");

    write_tokens(1_000);
    let out = run(&event, &mut st).expect("deferred signal save");
    assert!(
        out["reason"].as_str().unwrap().contains("lasting decision"),
        "{out}"
    );
}
