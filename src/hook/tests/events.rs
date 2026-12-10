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
