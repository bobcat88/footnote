use super::super::{budget::*, daemon::*, delivery::*, git::*, pre_tool::*, untrusted::*};
use super::*;
use crate::hook::untrusted::transcript_tail;
use std::process::Command;

#[allow(clippy::duplicate_mod)]
#[path = "../../../tests/support/skip.rs"]
mod test_skip;

/// A `git status` larger than the pipe's buffer used to block git until the 5-second timeout and come back empty: a
/// project with many changes showed "everything committed", and each Stop in it waited 5 s.
#[test]
fn git_output_past_the_pipe_buffer_is_read_in_full_and_fast() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success()
    );
    for i in 0..400 {
        fs::write(
            dir.path().join(format!("{i:04}-{}.txt", "x".repeat(60))),
            "x",
        )
        .unwrap();
    }
    // A generous timeout, not the hook's 5 s (#342): a loaded machine can take longer than that for 400 files. The
    // pipe-buffer bug blocked git until the timeout and came back empty whatever its length, so the line count
    // below still catches it.
    let (code, status) =
        git_run(&root, &["status", "--porcelain"], LOADED_MACHINE_TIMEOUT).unwrap();
    assert_eq!(code, Some(0));
    assert_eq!(status.lines().count(), 400, "{} bytes read", status.len());
    assert!(
        status.len() > 16 * 1024,
        "the test must overflow a pipe buffer"
    );
}

/// The hook reads a repository's layout and origin from its files instead of starting git. Wherever it does, the
/// answer must be git's, and wherever git could answer otherwise, git is asked.
#[test]
fn reading_the_repository_files_gives_the_answers_git_gives() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());
    let hooks = root.join("empty-hooks");
    fs::create_dir(&hooks).unwrap();
    let run = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .arg("-c")
            .arg(format!("core.hooksPath={}", hooks.display()))
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    let repo = |name: &str| {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("crates/core")).unwrap();
        run(&dir, &["init", "-q"]);
        run(
            &dir,
            &["commit", "--no-gpg-sign", "--allow-empty", "-qm", "init"],
        );
        dir
    };
    let path = |p: &Path| p.to_str().unwrap().to_owned();
    let same_as_git = |cwd: &str| {
        assert_eq!(project_of(cwd), project_from_git(cwd), "{cwd}");
        assert_eq!(
            fs::canonicalize(primary_root(cwd)).unwrap(),
            fs::canonicalize(primary_root_from_git(cwd)).unwrap(),
            "{cwd}"
        );
    };

    let with_origin = repo("Main-Repo");
    run(
        &with_origin,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:Org/Custom-App.git",
        ],
    );
    // `git remote get-url` prints the first of several.
    run(
        &with_origin,
        &[
            "config",
            "--add",
            "remote.origin.url",
            "https://example.invalid/second.git",
        ],
    );
    let linked_origin = root.join("linked-origin");
    run(
        &with_origin,
        &["worktree", "add", "-q", "--detach", &path(&linked_origin)],
    );
    let no_origin = repo("Plain Repo");
    let linked_plain = root.join("linked-plain");
    run(
        &no_origin,
        &["worktree", "add", "-q", "--detach", &path(&linked_plain)],
    );
    for (cwd, project) in [
        (with_origin.join("crates/core"), "custom-app"),
        (linked_origin, "custom-app"),
        (no_origin.join("crates"), "plain repo"),
        (linked_plain, "plain repo"),
    ] {
        let cwd = path(&cwd);
        assert!(matches!(read_repo(&cwd), Repo::Read(_)), "{cwd}");
        assert_eq!(project_of(&cwd), project, "{cwd}");
        same_as_git(&cwd);
    }

    // Outside any repository (unless the temporary folder itself is in one): no git needed either.
    let folder = root.join("Not-A-Repo/inner");
    fs::create_dir_all(&folder).unwrap();
    assert!(!matches!(read_repo(&path(&folder)), Repo::AskGit));
    same_as_git(&path(&folder));

    // Layouts and configs where the files alone could give another answer than git: git is asked.
    let included = repo("Included");
    fs::write(
        root.join("extra.cfg"),
        "[remote \"origin\"]\n\turl = https://example.invalid/from-include.git\n",
    )
    .unwrap();
    run(
        &included,
        &["config", "include.path", &path(&root.join("extra.cfg"))],
    );
    let rewritten = repo("Rewritten");
    run(
        &rewritten,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:Org/Custom-App.git",
        ],
    );
    run(
        &rewritten,
        &[
            "config",
            "url.https://example.invalid/other.git.insteadOf",
            "git@github.com:Org/Custom-App.git",
        ],
    );
    let moved = repo("Moved");
    run(&moved, &["config", "core.worktree", &path(&moved)]);
    let separate = root.join("Separate");
    run(
        &root,
        &[
            "init",
            "-q",
            "--separate-git-dir",
            &path(&root.join("separate.git")),
            &path(&separate),
        ],
    );
    for (cwd, project) in [
        (included, Some("from-include")),
        (rewritten, Some("other")),
        (moved, None),
        (separate, None),
    ] {
        let cwd = path(&cwd);
        assert!(matches!(read_repo(&cwd), Repo::AskGit), "{cwd}");
        if let Some(project) = project {
            assert_eq!(project_of(&cwd), project, "{cwd}");
        }
        same_as_git(&cwd);
    }
}

#[test]
fn the_config_reader_leaves_every_unusual_form_to_git() {
    let read = |text: &str| origin_in_config(text).map(|o| o.unwrap_or_default());
    assert_eq!(
        read(
            "[core]\n\tbare = false\n[Remote \"origin\"]\n\tURL = git@host:Org/App.git ; note\r\n"
        ),
        Some("git@host:Org/App.git".into())
    );
    assert_eq!(
        read("[remote \"upstream\"]\n\turl = x\n[remote \"Origin\"]\n\turl = y\n"),
        Some(String::new()),
        "subsection names are case-sensitive"
    );
    for unusual in [
        "[remote \"origin\"]\n\turl = \"quoted\"\n",
        "[remote \"origin\"]\n\turl = a\\\n b\n",
        "[remote.origin]\n\turl = x\n",
        "[remote \"origin\"] url = x\n",
        "[remote \"origin\"]\n\turl\n",
        "[includeIf \"gitdir:~/\"]\n\tpath = x\n",
        "[url \"a\"]\n\tinsteadOf = b\n",
        "[core]\n\tworktree = /elsewhere\n",
        "[core]\n\tbare\n",
        "[extensions]\n\tworktreeConfig = true\n",
    ] {
        assert_eq!(read(unusual), None, "{unusual:?}");
    }
}

#[test]
fn linked_worktree_without_origin_uses_the_primary_project_name() {
    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path().join("Primary Project");
    let linked = dir.path().join("task-branch");
    let empty_hooks = dir.path().join("empty-hooks");
    fs::create_dir(&primary).unwrap();
    fs::create_dir(&empty_hooks).unwrap();

    let git = |args: &[&str]| {
        let output = footnote_core::git_command(&primary)
            .unwrap()
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={}", empty_hooks.display()))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "--no-gpg-sign", "--allow-empty", "-qm", "init"]);
    git(&["worktree", "add", "--detach", linked.to_str().unwrap()]);

    assert_eq!(project_of(primary.to_str().unwrap()), "primary project");
    assert_eq!(project_of(linked.to_str().unwrap()), "primary project");
}

#[test]
fn fix_commit_subjects_are_conventional_fix_commits() {
    for subject in ["fix: a", "fix(hook): a", "Fix(hook)!: a", "fix!: a"] {
        assert!(is_fix_subject(subject), "{subject}");
    }
    for subject in [
        "fixes: a",
        "fix a",
        "feat: fix a",
        "fix(): a",
        "fix(a: b",
        "prefix: a",
        "fi",
        "",
    ] {
        assert!(!is_fix_subject(subject), "{subject}");
    }
}

#[test]
fn the_save_request_offers_changed_files_as_anchors() {
    // As `git` returns it: trimmed, so the first line lost its leading space.
    let status = "M src/usage.rs\n M crates/code/src/lib.rs\nR  old.rs -> src/new.rs\n?? \"a b.md\"\n?? scratch/";
    let hint = changed_hint(status, &[]);
    assert!(
        hint.contains("src/usage.rs, crates/code/src/lib.rs, src/new.rs, a b.md."),
        "{hint}"
    );
    assert_eq!(changed_hint("", &[]), "");
    // Files the session edited stay on offer once committed, newest first, without repeating the working tree's.
    let touched = ["a.rs".to_string(), "src/usage.rs".to_string()];
    let hint = changed_hint(status, &touched);
    assert!(
        hint.contains(": src/usage.rs, a.rs, crates/code/src/lib.rs, src/new.rs, a b.md."),
        "{hint}"
    );
    assert!(changed_hint("", &touched).contains(": src/usage.rs, a.rs."));
}

/// A repository's own config must not start a program through Footnote's git queries (#392). Fsmonitor is off for every
/// query. `status` is skipped for a repository that defines its own filter driver.
#[cfg(unix)]
#[test]
fn git_queries_never_run_programs_named_by_the_repository() {
    use std::process::Stdio;
    let t = tempfile::tempdir().unwrap();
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
    let marker = t.path().join("ran");
    let program = format!("touch '{}' #", marker.display());
    run(&["config", "core.fsmonitor", &program]);
    let cwd = repo.to_str().unwrap();

    assert!(git(cwd, &["rev-parse", "--show-toplevel"]).ends_with("repo"));
    assert_eq!(git_status(cwd).as_deref(), Some(""));
    assert!(!marker.exists(), "the repository's core.fsmonitor ran");

    fs::write(repo.join(".gitattributes"), "* filter=evil\n").unwrap();
    run(&["config", "filter.evil.clean", &program]);
    fs::write(repo.join("a.txt"), "two\n").unwrap();
    assert_eq!(git_status(cwd), None, "status must be skipped");
    assert!(!marker.exists(), "the repository's filter driver ran");
}

#[test]
fn a_hook_failure_is_logged_without_the_text_that_caused_it() {
    let inner = anyhow::anyhow!("fts5: syntax error near \"my bank password reminder\"");
    let e = inner.context("recall").context("event handling");
    let line = log_line(&e);
    assert!(line.ends_with("hook failed: event handling"), "{line}");
    assert!(
        !line.contains("password") && !line.contains("bank"),
        "{line}"
    );
}

#[test]
fn grok_aliases_and_snake_case_precedence() {
    let e = Event::normalize(
        &json!({"hookEventName": "stop", "hook_event_name": "Stop", "sessionId": "g1", "workspaceRoot": "/w", "stopHookActive": true}),
    );
    assert_eq!(
        (
            e.name.as_str(),
            e.session.as_str(),
            e.cwd.as_str(),
            e.stop_active
        ),
        ("Stop", "g1", "/w", true)
    );
    let expected = format!(
        "____t__x-{}.json",
        &footnote_core::hash("../été:x".as_bytes())[..16]
    );
    assert_eq!(
        session_path(Path::new("state"), "../été:x"),
        Path::new("state").join(expected)
    );
}

#[test]
fn normalize_maps_windows_cwd_and_keeps_transcript_path_for_agent_detection() {
    let spec = r"C:\work\repos=/workspaces";
    let raw_transcript = r"C:\Users\me\.claude\projects\footnote\abc.jsonl";
    let e = Event::normalize_with(
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "s1",
            "cwd": r"C:\work\repos\footnote",
            "transcript_path": raw_transcript,
        }),
        |p| footnote_core::path_map::map_with_spec(p, spec),
    );
    assert_eq!(e.cwd, "/workspaces/footnote");
    assert_eq!(e.transcript, raw_transcript);
    assert!(
        e.transcript.contains(".claude"),
        "unchanged host transcript must keep `.claude`: {}",
        e.transcript
    );
    assert!(transcript_tail(Path::new(&e.transcript)).is_none());
}

#[test]
fn metrics_are_runtime_opt_in_and_report_errors() {
    use footnote_core::metrics::TimingMode;
    let t = tempfile::tempdir().unwrap();
    footnote_core::metrics::timed_in(t.path(), TimingMode::Disabled, "hook.test", || Ok(()))
        .unwrap();
    assert!(!t.path().join("metrics.jsonl").exists());
    let _: Result<()> =
        footnote_core::metrics::timed_in(t.path(), TimingMode::WithStart, "hook.test", || {
            anyhow::bail!("test")
        });
    let rows: Vec<Value> = fs::read_to_string(t.path().join("metrics.jsonl"))
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows[0]["start"], "hook.test");
    assert_eq!(
        (rows[1]["span"].as_str(), rows[1]["ok"].as_bool()),
        (Some("hook.test"), Some(false))
    );
}

#[test]
fn idle_cache_expiry_triggers_handoff_and_respects_thresholds() {
    let t = tempfile::tempdir().unwrap();
    let transcript = t.path().join("session.jsonl");
    let now = time::OffsetDateTime::now_utc();
    let stale_ts = (now - time::Duration::minutes(75))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "timestamp": stale_ts,
                "message": {
                    "usage": {
                        "input_tokens": 500,
                        "cache_read_input_tokens": 80_000,
                        "cache_creation_input_tokens": 1_500
                    }
                }
            })
        ),
    )
    .unwrap();

    let tail = transcript_tail(&transcript).expect("parsed tail");
    assert_eq!(tail.tokens, 82_000);
    let s = Settings::default();
    assert_eq!(s.handoff_tokens, 140_000);
    assert_eq!(s.idle_handoff_minutes, 55);
    assert_eq!(s.idle_handoff_min_tokens, 60_000);
    assert!(idle_handoff_minutes_hit(&s, tail, now.unix_timestamp()).is_some_and(|m| m >= 74));

    // Disabled when idle_handoff_minutes == 0
    let disabled = Settings {
        idle_handoff_minutes: 0,
        ..Settings::default()
    };
    assert!(idle_handoff_minutes_hit(&disabled, tail, now.unix_timestamp()).is_none());

    // Skipped when context is below idle_handoff_min_tokens
    let small = TranscriptTail {
        tokens: 40_000,
        last_ts_unix: tail.last_ts_unix,
    };
    assert!(idle_handoff_minutes_hit(&s, small, now.unix_timestamp()).is_none());

    // End-to-end UserPromptSubmit -> Stop lifecycle: UserPromptSubmit flags idle expiry even if
    // the assistant writes a fresh timestamp before Stop runs.
    let state = t.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let prompt_event = json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "idle-s1",
        "cwd": t.path().to_string_lossy(),
        "prompt": "continue work",
        "transcript_path": transcript.to_string_lossy()
    });
    let p_out = handle(&state, &s, &prompt_event)
        .unwrap()
        .expect("advisory");
    let p_text = p_out.to_string();
    assert!(p_text.contains("prompt cache expired"), "{p_text}");

    // Overwrite transcript with a fresh timestamp (simulating the assistant's reply).
    let fresh_ts = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "timestamp": fresh_ts,
                "message": {
                    "usage": {
                        "input_tokens": 500,
                        "cache_read_input_tokens": 83_000,
                        "cache_creation_input_tokens": 500
                    }
                }
            })
        ),
    )
    .unwrap();

    let stop_event = json!({
        "hook_event_name": "Stop",
        "session_id": "idle-s1",
        "cwd": t.path().to_string_lossy(),
        "transcript_path": transcript.to_string_lossy()
    });
    let s_out = handle(&state, &s, &stop_event)
        .unwrap()
        .expect("idle handoff on stop");
    let s_text = s_out.to_string();
    assert!(s_text.contains("1h prompt cache expired"), "{s_text}");

    // Second Stop in same session must NOT ask again.
    assert!(handle(&state, &s, &stop_event).unwrap().is_none());
}

#[test]
fn antigravity_transcript_tail_reads_planner_response_tokens_and_timestamp() {
    let t = tempfile::tempdir().unwrap();
    let transcript = t.path().join("transcript.jsonl");
    let ts = "2026-11-21T10:00:00Z";
    fs::write(
        &transcript,
        format!(
            "{}\n{}\n{}\n",
            json!({"step_index": 0, "type": "USER_INPUT", "created_at": ts}),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": ts,
                "model": "gemini-4-neon-medium",
                "input_tokens": 12_000,
                "cache_read_tokens": 68_000,
                "output_tokens": 400
            }),
            json!({"step_index": 2, "type": "GENERIC", "created_at": ts, "content": "ok"}),
        ),
    )
    .unwrap();
    let tail = transcript_tail(&transcript).expect("antigravity tail");
    assert_eq!(tail.tokens, 80_000);
    let expected_ts =
        time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339)
            .unwrap()
            .unix_timestamp();
    assert_eq!(tail.last_ts_unix, Some(expected_ts));
    let s = Settings::default();
    assert_eq!(
        idle_handoff_minutes_hit(&s, tail, expected_ts + 70 * 60),
        Some(70)
    );
}

#[test]
fn dual_relevance_floors_filter_weak_hits_without_dropping_lexical_only() {
    let strong = json!({"id": 1, "score": 1.2, "dense_cosine": 0.72});
    let weak_cos = json!({"id": 2, "score": 1.5, "dense_cosine": 0.41});
    let weak_fuse = json!({"id": 3, "score": 0.2, "dense_cosine": 0.80});
    let lexical_only = json!({"id": 4, "score": null});
    assert!(passes_floors(&strong, Some(0.55), Some(0.5)));
    assert!(!passes_floors(&weak_cos, Some(0.55), Some(0.5)));
    assert!(!passes_floors(&weak_fuse, Some(0.55), Some(0.5)));
    assert!(passes_floors(&lexical_only, Some(0.55), Some(0.5)));
    assert!(passes_floors(&weak_cos, None, None));
}

#[test]
fn cos_floor_setting_parses_off_auto_fixed_and_resolves_per_model() {
    let t = tempfile::tempdir().unwrap();
    let bekko = t.path().join("models/bekko-a8m");
    let gte = t.path().join("models/gte-small");
    let jina = t.path().join("models/jina-v5-nano");
    for d in [&bekko, &gte, &jina] {
        fs::create_dir_all(d).unwrap();
    }
    let load_cfg = |mem: Value| -> anyhow::Result<Settings> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("memory.json"),
            serde_json::to_string(&mem).unwrap(),
        )
        .unwrap();
        Settings::load(dir.path())
    };

    // Omitted / null -> Off -> None
    let s = load_cfg(json!({})).unwrap();
    assert_eq!(s.cos_floor, CosFloorSetting::Off);
    assert_eq!(s.effective_cos_floor(), None);

    let s = load_cfg(json!({"cos_floor": null})).unwrap();
    assert_eq!(s.cos_floor, CosFloorSetting::Off);
    assert_eq!(s.effective_cos_floor(), None);

    // Fixed valid number -> Fixed(0.62)
    let s = load_cfg(json!({"cos_floor": 0.62})).unwrap();
    assert_eq!(s.cos_floor, CosFloorSetting::Fixed(0.62));
    assert_eq!(s.effective_cos_floor(), Some(0.62));

    // Auto with default pair -> 0.65
    let s = load_cfg(json!({"cos_floor": "auto", "models": [bekko, gte]})).unwrap();
    assert_eq!(s.cos_floor, CosFloorSetting::Auto);
    assert_eq!(s.effective_cos_floor(), Some(0.65));

    // Auto with jina-v5-nano -> 0.48
    let s = load_cfg(json!({"cos_floor": "auto", "models": [jina]})).unwrap();
    assert_eq!(s.cos_floor, CosFloorSetting::Auto);
    assert_eq!(s.effective_cos_floor(), Some(0.48));

    // Invalid string / out-of-range number rejected
    assert!(load_cfg(json!({"cos_floor": "bad"})).is_err());
    assert!(load_cfg(json!({"cos_floor": 2.0})).is_err());
}

#[test]
fn pointer_packing_keeps_top_k_full_and_packs_secondary_hits_inside_budget() {
    let long_a = "A".repeat(180);
    let long_b = "B".repeat(180);
    let long_c = "C".repeat(300);
    let long_d = "D".repeat(300);
    let v = json!({
        "memories": [
            {"id": 1, "kind": "fact", "observed_at": "2026-11-20", "text": long_a},
            {"id": 2, "kind": "fix", "observed_at": "2026-11-20", "text": long_b},
            {"id": 3, "kind": "fact", "observed_at": "2026-11-20", "text": long_c},
            {"id": 4, "kind": "fact", "observed_at": "2026-11-20", "text": long_d},
        ]
    });
    let turn = |secondary: MemoryFitPolicy| {
        let mut alloc = TurnAllocator::new(2_000);
        alloc.set_title(TurnSection::RecalledMemories, "Possibly relevant memories");
        for (idx, m) in v["memories"].as_array().unwrap().iter().enumerate() {
            let fit = if idx < 2 {
                MemoryFitPolicy::FullOrPointer
            } else {
                secondary
            };
            alloc.push_memory(
                TurnSection::RecalledMemories,
                1.0 - idx as f64 * 0.01,
                idx,
                m.clone(),
                MemoryLineStyle::ShortRecall,
                fit,
            );
        }
        alloc.allocate().text
    };
    let packed = turn(MemoryFitPolicy::PointerOnly);
    assert!(packed.contains(&long_a), "hit 1 keeps full body");
    assert!(packed.contains(&long_b), "hit 2 keeps full body");
    assert!(
        packed.contains("[id 3 · fact · 2026-11-20]"),
        "hit 3 packed as pointer"
    );
    assert!(
        packed.contains(&format!("{}…", "C".repeat(160))) && !packed.contains(&"C".repeat(161)),
        "hit 3 widened to 160-char pointer in spare room: {packed}"
    );
    assert!(
        packed.contains("footnote_get id=[3,4]"),
        "cut hits are fetched with one call: {packed}"
    );
    assert!(packed.len() <= 2_000, "inside budget: {}", packed.len());
    let flat = turn(MemoryFitPolicy::FullOnly);
    assert!(
        packed.len() < flat.len(),
        "packed ({}) < flat ({})",
        packed.len(),
        flat.len()
    );
}

/// Without the scope an agent cannot tell its project's notes from another's, and ignored its own (#60 benchmark).
#[test]
fn recall_line_names_the_memory_scope() {
    let m = json!({"id": 7, "kind": "fact", "scope": "footnote", "observed_at": "2026-12-01", "origin": "mcp",
                   "text": "Pool size is 64."});
    let mut alloc = TurnAllocator::new(PROMPT_TURN_BUDGET_BYTES);
    alloc.push_memory(
        TurnSection::RecalledMemories,
        0.9,
        0,
        m,
        MemoryLineStyle::ShortRecall,
        MemoryFitPolicy::FullOrPointer,
    );
    let text = alloc.allocate().text;
    assert!(
        text.contains("- [id 7 · fact · footnote · 2026-12-01 · mcp] Pool size is 64."),
        "{text}"
    );
}

/// A secondary hit cut at 60 characters could not be judged: the pointer keeps one sentence, inside the turn budget.
#[test]
fn recall_pointer_keeps_a_sentence_inside_the_turn_budget() {
    let sentence = "The SessionStart hook drops a handoff when the worktree was renamed after it was saved, \
                    so save it again from the new path.";
    assert!((100..=160).contains(&sentence.chars().count()));
    let text = format!("{sentence} {}", "Background detail. ".repeat(30));
    let mut alloc = TurnAllocator::new(PROMPT_TURN_BUDGET_BYTES);
    for id in 1..=4 {
        let body = if id == 4 { sentence } else { &text };
        alloc.push_memory(
            TurnSection::RecalledMemories,
            0.9 - f64::from(id) * 0.01,
            id as usize,
            json!({"id": id, "kind": "fix", "scope": "footnote", "observed_at": "2026-12-01", "origin": "mcp",
                   "text": body}),
            MemoryLineStyle::ShortRecall,
            MemoryFitPolicy::PointerOnly,
        );
    }
    let out = alloc.allocate();
    assert!(out.text.contains(sentence), "{}", out.text);
    assert!(
        out.text.contains(&format!(
            "[id 4 · fix · footnote · 2026-12-01 · mcp] {sentence}\n"
        )),
        "{}",
        out.text
    );
    assert!(out.text.len() <= PROMPT_TURN_BUDGET_BYTES);
    assert_eq!(out.memories.len(), 4, "the default recall limit still fits");
    assert!(out.text.contains("footnote_get id=[1,2,3]"), "{}", out.text);
}

/// Longer previews only use spare room: they never cost a later hit its place.
#[test]
fn longer_recall_pointers_never_drop_a_hit_behind_two_full_ones() {
    let text = "Background detail. ".repeat(30);
    let mut alloc = TurnAllocator::new(PROMPT_TURN_BUDGET_BYTES);
    alloc.set_title(TurnSection::RecalledMemories, "Possibly relevant memories");
    for id in 1..=4 {
        alloc.push_memory(
            TurnSection::RecalledMemories,
            0.9 - f64::from(id) * 0.01,
            id as usize,
            json!({"id": id, "kind": "fix", "scope": "footnote", "observed_at": "2026-12-01", "origin": "mcp",
                   "text": text}),
            MemoryLineStyle::ShortRecall,
            if id <= 2 {
                MemoryFitPolicy::FullOrPointer
            } else {
                MemoryFitPolicy::PointerOnly
            },
        );
    }
    let out = alloc.allocate();
    assert_eq!(out.memories.len(), 4, "{}", out.text);
    assert!(out.text.len() <= PROMPT_TURN_BUDGET_BYTES);
    assert!(
        out.text.contains("footnote_get id=[1,2,3,4]"),
        "{}",
        out.text
    );
}

/// The preview length is not part of the push-or-pull price: a longer one must not push more hits in full.
#[test]
fn longer_recall_pointers_leave_the_push_or_pull_choice_alone() {
    let first_turn = PushOrPullContext::from_session(1, None);
    for p_need in [0.76, 0.64] {
        assert_eq!(
            first_turn.decide(p_need, FULL_RECALL_CHARS, POINTER_RECALL_CHARS),
            PushDecision::Pointer,
            "{p_need}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_background_arguments_preserve_spaces_quotes_and_trailing_slashes() {
    use std::ffi::OsStr;
    for (arg, expected) in [
        ("", "\"\""),
        ("a b", "\"a b\""),
        ("a\"b", "\"a\\\"b\""),
        ("a\\", "\"a\\\\\""),
        ("é", "\"é\""),
    ] {
        assert_eq!(
            String::from_utf16(&windows_arg(OsStr::new(arg))).unwrap(),
            expected
        );
    }
}

#[test]
fn task_signal_extraction_normalizes_paths_symbols_and_errors() {
    let prompt = "Check `src/audit.rs:42` and C:\\repo\\crates\\memory\\src\\lib.rs(12,4).\n\
                  Ignore https://example.com/foo/bar.rs and verify `crate::audit::verify_chain()`.\n\
                  Call TaskSignals::default() or parse_line(raw) and handle error: lock poisoned";
    let sig = extract_task_signals(prompt, "C:\\repo");
    assert!(sig.anchors.contains(&"src/audit.rs".to_string()), "{sig:?}");
    assert!(
        sig.anchors
            .contains(&"crates/memory/src/lib.rs".to_string()),
        "{sig:?}"
    );
    assert!(sig.anchors.contains(&"verify_chain".to_string()), "{sig:?}");
    assert!(sig.anchors.contains(&"TaskSignals".to_string()), "{sig:?}");
    assert!(sig.anchors.contains(&"parse_line".to_string()), "{sig:?}");
    assert!(
        !sig.anchors.iter().any(|a| a.contains("example.com")),
        "{sig:?}"
    );
    assert_eq!(sig.error_lines.len(), 1, "{sig:?}");
    assert!(
        sig.error_lines[0].contains("error: lock poisoned"),
        "{sig:?}"
    );

    // Short prompt stays verbatim; long prompt packs head + error lines + anchors <= 500 bytes.
    assert_eq!(build_recall_query("short prompt", &sig), "short prompt");
    let long_prompt = format!(
        "Investigate failure in `src/audit.rs:42`. {}\nerror: audit chain forked at seq 32",
        "word ".repeat(140)
    );
    let long_sig = extract_task_signals(&long_prompt, "");
    let built = build_recall_query(&long_prompt, &long_sig);
    assert!(built.len() <= 500, "len {}", built.len());
    assert!(
        built.contains("error: audit chain forked at seq 32"),
        "{built}"
    );
}

#[test]
fn read_repo_normalizes_worktree_separators_and_refuses_links() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());

    // Synthetic worktree with forward slashes and backslashes in gitdir/commondir.
    let main_repo = root.join("Main");
    let main_git = main_repo.join(".git");
    let wt_git = main_git.join("worktrees/wt1");
    fs::create_dir_all(main_git.join("objects")).unwrap();
    fs::create_dir_all(main_git.join("refs")).unwrap();
    fs::create_dir_all(&wt_git).unwrap();
    fs::write(main_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        main_git.join("config"),
        "[remote \"origin\"]\n\turl = https://example.invalid/org/Mixed-Sep.git\n",
    )
    .unwrap();
    fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat\n").unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();

    let wt_dir = root.join("wt1");
    fs::create_dir_all(&wt_dir).unwrap();
    let gitdir_value = wt_git.to_string_lossy().replace('\\', "/");
    fs::write(wt_dir.join(".git"), format!("gitdir: {gitdir_value}\n")).unwrap();
    fs::write(
        wt_git.join("gitdir"),
        format!(
            "{}\n",
            wt_dir.join(".git").to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    match read_repo(&wt_dir.to_string_lossy()) {
        Repo::Read(facts) => {
            assert_eq!(facts.main_root, main_repo);
            assert_eq!(
                facts.origin.as_deref(),
                Some("https://example.invalid/org/Mixed-Sep.git")
            );
        }
        Repo::Absent => panic!("expected Repo::Read, got Absent"),
        Repo::AskGit => panic!("expected Repo::Read, got AskGit"),
    }
    assert_eq!(project_of(&wt_dir.to_string_lossy()), "mixed-sep");

    // Symlink / reparse point rejection on `.git`.
    let linked_repo = root.join("LinkedGit");
    fs::create_dir_all(&linked_repo).unwrap();
    let target_git = main_git;
    let link_git = linked_repo.join(".git");
    #[cfg(windows)]
    let linked = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link_git.to_string_lossy(),
            &target_git.to_string_lossy(),
        ])
        .output()
        .is_ok_and(|o| o.status.success());
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&target_git, &link_git).is_ok();
    if linked {
        assert!(
            matches!(read_repo(&linked_repo.to_string_lossy()), Repo::AskGit),
            "reparse point / symlink .git must fall back to AskGit"
        );
    }

    // `open_no_follow` refuses file symlinks when symlink creation is permitted.
    let real_file = root.join("real.txt");
    let sym_file = root.join("sym.txt");
    fs::write(&real_file, "hello").unwrap();
    #[cfg(windows)]
    let file_linked = std::os::windows::fs::symlink_file(&real_file, &sym_file).is_ok();
    #[cfg(unix)]
    let file_linked = std::os::unix::fs::symlink(&real_file, &sym_file).is_ok();
    if file_linked {
        assert!(open_no_follow(&sym_file).is_none());
    }
    assert!(open_no_follow(&real_file).is_some());
}

#[test]
fn hook_embed_skips_model_load_and_write_lock_when_current() {
    let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
        .map(PathBuf::from)
        .filter(|p| p.join("manifest.json").is_file())
        .or_else(|| {
            let ci = Path::new(env!("CARGO_MANIFEST_DIR")).join("artifacts/models/minilm");
            ci.join("manifest.json").is_file().then_some(ci)
        })
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(|l| PathBuf::from(l).join("Footnote/models/bekko-a8m"))
                .filter(|p| p.join("manifest.json").is_file())
        });
    let Some(fixture) = fixture else {
        test_skip::skip(
            "embedding model fixture missing (FOOTNOTE_TEST_MODEL, minilm, or bekko-a8m)",
        );
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let model = tmp.path().join("model");
    let state = tmp.path().join("state");
    fs::create_dir_all(&model).unwrap();
    fs::create_dir_all(&state).unwrap();
    for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
        fs::copy(fixture.join(name), model.join(name)).unwrap();
    }

    let db_path = state.join("memory.db");
    {
        let mut c = crate::app::open(&db_path, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([{
                "text": "Lock-free hook.embed check on clean memory database.",
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-11-25"
            }]),
            &[],
            "cli",
        )
        .unwrap();
        crate::semantic::rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
    }
    crate::semantic::unload();

    // Poison model weights on disk; any zero-work call that attempts model load must fail loudly.
    fs::write(model.join("model.onnx"), b"not-a-valid-onnx-model").unwrap();
    let settings = Settings {
        models: vec![model],
        ..Default::default()
    };

    {
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        embed_in_background(&settings, &db_path).unwrap();
        run_hook_embed(&settings, &state).unwrap();
        writer.execute_batch("ROLLBACK").unwrap();
    }

    // Adding a new unembedded chunk invalidates the fast-path and reaches rebuild (which fails on fake ONNX bytes).
    {
        let mut c = crate::app::open(&db_path, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([{
                "text": "Dirty chunk forces hook.embed to attempt model rebuild.",
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-11-25"
            }]),
            &[],
            "cli",
        )
        .unwrap();
    }
    assert!(run_hook_embed(&settings, &state).is_err());
}

#[test]
fn tool_moment_file_edit_surfaces_anchored_and_dependents_and_dedups() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("alpha");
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
                    "text": "Keep alpha hook parser pure and deterministic.",
                    "kind": "fact",
                    "scope": "alpha",
                    "observed_at": "2026-11-25",
                    "code": ["src/hook.rs"]
                },
                {
                    "text": "Private personal note anchored to hook.rs.",
                    "kind": "fact",
                    "scope": "personal",
                    "observed_at": "2026-11-25",
                    "code": ["src/hook.rs"]
                }
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    #[cfg(feature = "code")]
    {
        let code_db = crate::app::code_db_in(&state, &repo).unwrap();
        fs::create_dir_all(code_db.parent().unwrap()).unwrap();
        let cc = rusqlite::Connection::open(&code_db).unwrap();
        cc.execute_batch(
            "CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
             CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
                 file_id INTEGER NOT NULL, line INTEGER NOT NULL, col INTEGER NOT NULL, end_line INTEGER NOT NULL,
                 signature TEXT NOT NULL, doc TEXT NOT NULL);
             CREATE TABLE refs(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL, caller_id INTEGER, line INTEGER NOT NULL, origin TEXT NOT NULL);
             INSERT INTO files(id, path, sha256) VALUES (1, 'src/hook.rs', '1'), (2, 'src/main.rs', '2');
             INSERT INTO symbols(id, scip, name, kind, file_id, line, col, end_line, signature, doc) VALUES
                 (10, 's10', 'handle', 'function', 1, 1, 0, 5, 'fn handle()', '');
             INSERT INTO refs(symbol_id, file_id, caller_id, line, origin) VALUES (10, 2, NULL, 9, 'compiler');",
        )
        .unwrap();
    }

    let settings = Settings {
        resident: false,
        activity: true,
        ..Default::default()
    };
    let edit_ev = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-edit-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": {"file_path": repo.join("src/hook.rs").to_string_lossy()}
    });
    let first = handle(&state, &settings, &edit_ev).unwrap().unwrap();
    let ctx = first["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("Keep alpha hook parser pure"));
    assert!(!ctx.contains("Private personal note"));
    #[cfg(feature = "code")]
    assert!(ctx.contains("src/main.rs"));

    // Second edit on the same file deduplicates both the already-shown memory and the dependents line.
    let second = handle(&state, &settings, &edit_ev).unwrap();
    assert!(second.is_none());

    // Unmatched file skips silently and logs tool_moment_skip.
    let miss_ev = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-edit-1",
        "cwd": repo.to_string_lossy(),
        "tool_name": "edit_file",
        "tool_input": {"path": "src/unmatched.rs"}
    });
    assert!(handle(&state, &settings, &miss_ev).unwrap().is_none());
    let log = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    assert!(log.contains("\"event\":\"tool_moment\""));
    assert!(log.contains("\"event\":\"tool_moment_skip\""));
}

/// #349: the memory hook's PreToolUse path takes Lean's decision, so a Windows agent's shell command that reaches
/// the Linux build is passed through untouched, while a Linux cwd still gets the `footnote run` rewrite.
#[cfg(unix)]
#[test]
fn memory_hook_never_rewrites_a_windows_agent_command() {
    let t = tempfile::tempdir().unwrap();
    let settings = Settings::default();
    let event = |tool: &str, cwd: &str| {
        json!({"hook_event_name": "PreToolUse", "session_id": "s349", "cwd": cwd,
            "tool_name": tool, "tool_input": {"command": "git status"}})
    };
    for (tool, cwd) in [
        ("Bash", r"\\wsl.localhost\Ubuntu\home\u\repo"),
        ("PowerShell", r"C:\work\repo"),
    ] {
        assert!(
            handle(t.path(), &settings, &event(tool, cwd))
                .unwrap()
                .is_none(),
            "{tool} {cwd}"
        );
    }
    let linux = handle(t.path(), &settings, &event("Bash", "/home/u/repo"))
        .unwrap()
        .expect("rewritten");
    let cmd = linux["hookSpecificOutput"]["updatedInput"]["command"]
        .as_str()
        .unwrap();
    assert!(
        cmd.contains(" run ") && cmd.ends_with("git status"),
        "{cmd}"
    );
}

#[test]
fn planned_edits_read_claude_antigravity_and_codex_inputs() {
    let cwd = "/work/alpha";
    let obj = |v: Value| v.as_object().unwrap().clone();
    let edit = planned_edits(
        &obj(json!({"file_path": "/work/alpha/src/lib.rs", "old_string": "a", "new_string": "b"})),
        cwd,
    );
    assert_eq!(
        edit,
        vec![PlannedEdit {
            anchor: "src/lib.rs".into(),
            change: Some(EditChange::Replace(vec![(
                "a".into(),
                Some("b".into()),
                false
            )])),
        }]
    );
    let multi = planned_edits(
        &obj(json!({"file_path": "src/lib.rs", "edits": [
            {"old_string": "a", "new_string": "b"},
            {"old_string": "c", "new_string": "d", "replace_all": true}
        ]})),
        cwd,
    );
    assert_eq!(
        multi[0].change,
        Some(EditChange::Replace(vec![
            ("a".into(), Some("b".into()), false),
            ("c".into(), Some("d".into()), true)
        ]))
    );
    let write = planned_edits(
        &obj(json!({"file_path": "src/lib.rs", "content": "x"})),
        cwd,
    );
    assert_eq!(write[0].change, Some(EditChange::Rewrite("x".into())));
    let agy = planned_edits(
        &obj(
            json!({"TargetFile": "/work/alpha/src/lib.rs", "ReplacementChunks": [
                {"TargetContent": "a", "ReplacementContent": "b", "AllowMultiple": false}
            ]}),
        ),
        cwd,
    );
    assert_eq!(agy[0].anchor, "src/lib.rs");
    assert_eq!(
        agy[0].change,
        Some(EditChange::Replace(vec![(
            "a".into(),
            Some("b".into()),
            false
        )]))
    );
    let agy_write = planned_edits(
        &obj(json!({"TargetFile": "src/lib.rs", "CodeContent": "x"})),
        cwd,
    );
    assert_eq!(agy_write[0].change, Some(EditChange::Rewrite("x".into())));
    // Antigravity's current `edit_file` and `write_file` arguments.
    let agy_edit = planned_edits(
        &obj(json!({"Path": "/work/alpha/src/lib.rs", "Target": "a", "Replacement": "b"})),
        cwd,
    );
    assert_eq!(
        agy_edit[0].change,
        Some(EditChange::Replace(vec![(
            "a".into(),
            Some("b".into()),
            false
        )]))
    );
    let agy_overwrite = planned_edits(
        &obj(json!({"Path": "src/lib.rs", "Content": "x", "Overwrite": "true"})),
        cwd,
    );
    assert_eq!(
        agy_overwrite[0].change,
        Some(EditChange::Rewrite("x".into()))
    );
    for append in [json!(true), json!("true")] {
        let agy_append = planned_edits(
            &obj(json!({"Path": "src/lib.rs", "Content": "x", "Append": append})),
            cwd,
        );
        assert_eq!(agy_append[0].change, None);
    }
    // A path alone keeps the anchor without a change.
    let bare = planned_edits(&obj(json!({"path": "src/lib.rs"})), cwd);
    assert_eq!(bare[0].change, None);

    let patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@ fn a\n fn a() {\n-    1\n+    2\n }\n@@\n-x\n+y\n*** Add File: src/new.rs\n+fn n() {}\n*** Update File: src/api.rs\n*** Move to: src/api2.rs\n@@\n+only_added\n*** Delete File: src/old.rs\n*** End Patch";
    let codex = planned_edits(&obj(json!({"command": patch})), cwd);
    assert_eq!(
        codex,
        vec![
            PlannedEdit {
                anchor: "src/lib.rs".into(),
                change: Some(EditChange::Replace(vec![
                    (
                        "fn a() {\n    1\n}".into(),
                        Some("fn a() {\n    2\n}".into()),
                        false
                    ),
                    ("x".into(), Some("y".into()), false)
                ])),
            },
            PlannedEdit {
                anchor: "src/api.rs".into(),
                change: None,
            }
        ]
    );
}

#[test]
fn diff_path_exclusion_and_numstat_counting() {
    assert!(is_excluded_diff_path("Cargo.lock"));
    assert!(is_excluded_diff_path("web\\package-lock.json"));
    assert!(is_excluded_diff_path("app/yarn.lock"));
    assert!(is_excluded_diff_path("static/bundle.min.js"));
    assert!(is_excluded_diff_path("assets/style.min.css"));
    assert!(is_excluded_diff_path("generated/schema.rs"));
    assert!(is_excluded_diff_path("packages/ui/dist/index.js"));
    assert!(is_excluded_diff_path("src/{old.rs => Cargo.lock}"));
    assert!(is_excluded_diff_path("old.rs => dist/out.js"));

    assert!(!is_excluded_diff_path("src/hook/mod.rs"));
    assert!(!is_excluded_diff_path("src/{a.rs => b.rs}"));

    let numstat = "\
120\t30\tsrc/hook/mod.rs
5000\t0\tCargo.lock
300\t50\tweb/package-lock.json
-\t-\tassets/logo.png
800\t200\tstatic/app.min.js
10\t5\tsrc/{old.rs => new.rs}
malformed_line
";
    assert_eq!(count_numstat_lines(numstat), 165);
}

#[test]
fn quick_git_timeout_only_ever_rises() {
    use std::time::Duration;
    let ms = |v| Duration::from_millis(v);
    assert_eq!(git_timeout_from(None, 500), ms(500));
    assert_eq!(git_timeout_from(Some("30000"), 500), ms(30_000));
    assert_eq!(git_timeout_from(Some(" 2000 "), 500), ms(2000));
    // Lower, empty or malformed values never shorten the production budget.
    assert_eq!(git_timeout_from(Some("10"), 500), ms(500));
    assert_eq!(git_timeout_from(Some("fast"), 500), ms(500));
    assert_eq!(git_timeout_from(Some(""), 1500), ms(1500));
}

/// #530: trimming `activity.jsonl` raced with appenders. The trimmer read the old text, then rewrote the file, so a row
/// appended in between was lost, and several processes crossing the cap together each halved the file.
#[test]
fn concurrent_activity_appends_survive_one_trim_at_the_cap() {
    const FILLER: usize = 600;
    const WRITERS: usize = 8;
    const PER_WRITER: usize = 40;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity.jsonl");
    // 600 KB of filler lines: over the 512 KB cap, and one trim leaves 300 of them, well under the cap.
    let filler: String = (0..FILLER)
        .map(|i| format!("{{\"filler\":{i},\"pad\":\"{}\"}}\n", "x".repeat(1000)))
        .collect();
    fs::write(&path, filler).unwrap();

    let barrier = std::sync::Barrier::new(WRITERS);
    std::thread::scope(|scope| {
        for w in 0..WRITERS {
            let (barrier, dir) = (&barrier, dir.path());
            scope.spawn(move || {
                barrier.wait();
                for n in 0..PER_WRITER {
                    append_activity(dir, &json!({"w": w, "n": n}));
                }
            });
        }
    });

    let text = fs::read_to_string(&path).unwrap();
    let rows: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let appended = rows.iter().filter(|r| r.get("w").is_some()).count();
    let filler_left = rows.iter().filter(|r| r.get("filler").is_some()).count();
    assert_eq!(appended, WRITERS * PER_WRITER, "an appended row was lost");
    assert_eq!(
        filler_left,
        FILLER / 2,
        "the file was trimmed more than once"
    );
}

#[test]
fn embed_in_background_spawn_failure_is_logged_and_non_fatal() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let db_path = state.join("memory.db");
    {
        let mut c = crate::app::open(&db_path, true).unwrap();
        let _ = crate::memory::remember(
            &mut c,
            &json!([{"text": "embed test memory", "kind": "fact", "scope": "p", "observed_at": "2026-12-17"}]),
            &[],
            "test",
        )
        .unwrap();
    }
    let settings = Settings {
        models: vec!["missing-model".into()],
        ..Settings::default()
    };
    let err = daemon::embed_in_background_with_exe(&settings, &db_path, || {
        Ok(state.join("nonexistent-footnote-binary"))
    })
    .context("embed spawn")
    .unwrap_err();
    log_hook_error(state, &err);
    let log = fs::read_to_string(state.join("memory-hook/hook.log")).unwrap();
    assert!(log.contains("embed spawn"), "{log}");
}

#[test]
fn embed_in_background_wakes_for_pending_async_queue_and_hook_embed_drains() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let db_path = state.join("memory.db");
    let fake_model = state.join("fake-model");
    fs::create_dir_all(&fake_model).unwrap();
    fs::write(
        fake_model.join("manifest.json"),
        json!({
            "runtime": "unsupported-test-runtime",
            "files": {},
            "pooling": "attention-mask-mean-l2",
            "query_prefix": "",
            "passage_prefix": "",
            "max_length": 512,
            "dimension": 384
        })
        .to_string(),
    )
    .unwrap();
    {
        let mut c = crate::app::open(&db_path, true).unwrap();
        let saved = crate::memory::remember_with_embed_mode(
            &mut c,
            &json!([{"text": "async hook drain probe", "kind": "fact", "scope": "p", "observed_at": "2026-12-21"}]),
            std::slice::from_ref(&fake_model),
            "mcp",
            Some("p"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        assert_eq!(saved["embeddings"]["mode"], "async");
        assert!(crate::memory::has_pending_async_embeds(&c).unwrap());
    }
    let settings = Settings {
        enabled: true,
        models: vec![fake_model.clone()],
        ..Settings::default()
    };
    let err = daemon::embed_in_background_with_exe(&settings, &db_path, || {
        Ok(state.join("nonexistent-footnote-binary"))
    })
    .unwrap_err();
    assert!(err.to_string().contains("nonexistent-footnote-binary") || !err.to_string().is_empty());

    let mut c = crate::app::open(&db_path, true).unwrap();
    let drained = crate::async_embed::drain_conn_bounded(&mut c, &[fake_model]).unwrap();
    assert_eq!(drained, 0);
    let last_error: Option<String> = c
        .query_row(
            "SELECT last_error FROM async_embed_queue LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        last_error
            .unwrap_or_default()
            .contains("unsupported embedding runtime: unsupported-test-runtime")
    );
}

#[test]
fn hook_embed_with_only_in_use_model_leaves_explicit_other_model_pending_untouched() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let db_path = state.join("memory.db");
    let write_model = |name: &str| {
        let dir = state.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            json!({
                "name": name,
                "runtime": "unsupported-test-runtime",
                "files": {},
                "pooling": "attention-mask-mean-l2",
                "query_prefix": "",
                "passage_prefix": "",
                "max_length": 512,
                "dimension": 384
            })
            .to_string(),
        )
        .unwrap();
        let (sha, _) = crate::semantic::identity(&dir).unwrap();
        (dir, sha)
    };
    let (model_a, id_a) = write_model("in-use-model-a");
    let (model_b, id_b) = write_model("explicit-model-b");
    assert_ne!(id_a, id_b);

    {
        let mut c = crate::app::open(&db_path, true).unwrap();
        let saved_a = crate::memory::remember_with_embed_mode(
            &mut c,
            &json!([{"text": "saved with in-use model a", "kind": "fact", "scope": "p", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&model_a),
            "mcp",
            Some("p"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let cid_a = saved_a["stored"][0]["id"].as_i64().unwrap();
        let saved_b = crate::memory::remember_with_embed_mode(
            &mut c,
            &json!([{"text": "saved with explicit model b", "kind": "fact", "scope": "p", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&model_b),
            "mcp",
            Some("p"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let cid_b = saved_b["stored"][0]["id"].as_i64().unwrap();

        let seed_vec = |conn: &rusqlite::Connection, mid: &str, cid: i64| -> anyhow::Result<()> {
            conn.execute(
                "INSERT OR IGNORE INTO embedding_models VALUES(?1,'{}','h',4)",
                [mid],
            )?;
            let (h, tx): (String, String) = conn.query_row(
                "SELECT heading, text FROM chunks WHERE id = ?1",
                [cid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let sig = crate::semantic::chunk_vector_signature(&h, &tx);
            let blob = crate::semantic::quantize_vector(&[1.0, 0.0, 0.0, 0.0]);
            conn.execute(
                "INSERT OR REPLACE INTO embeddings VALUES(?1, 'chunk', ?2, ?3, ?4)",
                rusqlite::params![mid, cid, sig, blob],
            )?;
            Ok(())
        };

        // Drain model A to completed with a synthetic embedder, leaving model B pending.
        let drained = crate::memory::drain_async_embed_queue_for_models(
            &mut c,
            Some(&[id_a.as_str()]),
            crate::memory::AsyncEmbedConfig::default(),
            1_000,
            |conn, cid, mid| {
                assert_eq!(mid, id_a);
                seed_vec(conn, mid, cid)
            },
        )
        .unwrap();
        assert_eq!(drained.completed, 1);

        // Seed model_a embedding for cid_b as well so needs_rebuild(&ro, &[model_a]) is false
        // and `run_hook_embed` exercises the scoped short-circuit with model_b still pending.
        seed_vec(&c, &id_a, cid_b).unwrap();
        let _ = cid_a;
    }

    // `run_hook_embed` with only `model_a` in Settings::models must not claim, requeue, or burn
    // `model_b`'s pending row (it only fails when `semantic::rebuild` hits model_a's fake runtime),
    // and `next_async_embed_wake_at_for_models` for `model_a` must be None.
    let settings = Settings {
        enabled: true,
        models: vec![model_a.clone()],
        ..Settings::default()
    };
    let err = super::run_hook_embed(&settings, state).unwrap_err();
    assert!(
        err.to_string()
            .contains("unsupported embedding runtime: unsupported-test-runtime"),
        "{err:#}"
    );

    let mut c = crate::app::open(&db_path, true).unwrap();
    assert_eq!(
        crate::async_embed::drain_conn_bounded(&mut c, std::slice::from_ref(&model_a)).unwrap(),
        0
    );
    assert_eq!(
        crate::memory::next_async_embed_wake_at_for_models(&c, &[id_a.as_str()], 300).unwrap(),
        None
    );

    let (st_a, att_a): (String, i64) = c
        .query_row(
            "SELECT status, attempts FROM async_embed_queue WHERE model_identity = ?1",
            [&id_a],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((st_a.as_str(), att_a), ("completed", 1));

    let (st_b, att_b, err_b): (String, i64, Option<String>) = c
        .query_row(
            "SELECT status, attempts, last_error FROM async_embed_queue WHERE model_identity = ?1",
            [&id_b],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((st_b.as_str(), att_b, err_b), ("pending", 0, None));
}

#[test]
fn edit_anchor_applies_path_map_and_path_within_root_handles_case() {
    let anchor = pre_tool::edit_anchor_with(
        r"C:\Users\dev\repos\my-app\src\lib.rs",
        "/workspaces/my-app",
        |raw| footnote_core::path_map::map_with_spec(raw, r"C:\Users\dev\repos=/workspaces"),
    );
    assert_eq!(anchor.as_deref(), Some("src/lib.rs"));

    #[cfg(feature = "code")]
    {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("MyRepo");
        fs::create_dir_all(repo.join("src")).unwrap();
        let file = repo.join("src/lib.rs");
        fs::write(&file, "pub fn hi() {}\n").unwrap();
        assert!(post_tool::path_within_root(&file, &repo));
        assert!(!post_tool::path_within_root(
            &t.path().join("MyRepoOther/src/lib.rs"),
            &repo
        ));
        #[cfg(windows)]
        {
            let lower_file = PathBuf::from(file.to_string_lossy().to_ascii_lowercase());
            let upper_root = PathBuf::from(repo.to_string_lossy().to_ascii_uppercase());
            assert!(post_tool::path_within_root(&lower_file, &upper_root));
        }
    }
}

#[cfg(feature = "code")]
#[test]
fn pre_tool_canonicalizes_cwd_for_code_db_lookup() {
    let t = tempfile::tempdir().unwrap();
    let root = strip_verbatim(fs::canonicalize(t.path()).unwrap());
    let (state, repo, _) = impact_fixture(&root);

    // Non-canonical cwd containing `src/..` should still resolve `code_db` and emit impact.
    let non_canon_cwd = repo.join("src").join("..");
    let settings = Settings {
        resident: false,
        ..Settings::default()
    };
    let ev = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "s-canon",
        "cwd": non_canon_cwd.to_string_lossy(),
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "src/lib.rs",
            "old_string": "    let x = 1;",
            "new_string": "    let x = 2;"
        }
    });
    let out = handle(&state, &settings, &ev).unwrap();
    let ctx = out
        .as_ref()
        .and_then(|v| v["hookSpecificOutput"]["additionalContext"].as_str())
        .unwrap_or("");
    assert!(
        ctx.contains("helper"),
        "expected code graph impact from canonicalized cwd, got: {out:?}"
    );
}

#[test]
fn keyword_only_notice_distinguishes_missing_and_outdated_runtime() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let model = state.join("models/jina-v5-nano");

    let missing = keyword_only_notice(state, &model);
    assert!(missing.contains("recall is keyword only"), "{missing}");
    assert!(
        missing.contains("footnote plugins install gguf-runtime --yes"),
        "{missing}"
    );
    assert!(missing.contains("automatically backfills"), "{missing}");

    let rt_dir = state.join("plugins/gguf-runtime");
    fs::create_dir_all(&rt_dir).unwrap();
    fs::write(rt_dir.join("installed.json"), "{}").unwrap();

    let outdated = keyword_only_notice(state, &model);
    assert!(outdated.contains("recall is keyword only"), "{outdated}");
    assert!(
        outdated.contains("footnote update --refresh-plugins"),
        "{outdated}"
    );
    assert!(outdated.contains("automatically backfills"), "{outdated}");
}

#[test]
fn oversized_clean_days_is_clamped_and_session_start_still_delivers_the_pack() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("clean-days-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    {
        let mut c = crate::app::open(&state.join("memory.db"), true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([{
                "text": "Binding guardrail: clamp clean_days before it reaches date arithmetic.",
                "kind": "preference",
                "scope": "global",
                "observed_at": "2026-11-25",
                "tags": ["binding"]
            }]),
            &[],
            "cli",
        )
        .unwrap();
    }
    for days in [json!(100_000_000u64), json!(u64::MAX)] {
        fs::write(
            state.join("memory.json"),
            serde_json::to_string(&json!({"clean_days": days, "resident": false})).unwrap(),
        )
        .unwrap();
        let s = Settings::load(&state).unwrap();
        assert_eq!(s.clean_days, 90, "clean_days {days} must clamp to 90");
        let start = handle(
            &state,
            &s,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": "sess-clean-days",
                "cwd": repo.to_string_lossy()
            }),
        )
        .unwrap()
        .expect("SessionStart output");
        let ctx = start["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("Binding guardrail"), "{ctx}");
    }
}
