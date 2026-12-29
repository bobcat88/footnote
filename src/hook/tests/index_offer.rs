use super::*;
use crate::hook::index_offer::{
    CodeGraphStatus, DEFAULT_LATER_TTL_SECS, OfferChoice, OfferOutcome, PREVIEW_MAX_DURATION,
    PREVIEW_MAX_FILES, canonical_root, evaluate_offer_from_status, pref_path,
    preview_index_with_limits, probe_code_graph_status, read_pref, revoke_pref, root_key,
    set_ignore, set_later,
};
use std::time::{Duration, Instant};

fn session_start(state: &Path, settings: &Settings, sid: &str, cwd: &Path) -> Option<Value> {
    if !state.join("code.json").exists() && !state.join("code").exists() {
        fs::create_dir_all(state.join("code")).unwrap();
    }
    handle(
        state,
        settings,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": sid,
            "cwd": cwd.to_string_lossy(),
        }),
    )
    .unwrap()
}

fn default_settings() -> Settings {
    Settings {
        resident: false,
        clean_days: 0,
        ..Default::default()
    }
}

#[test]
fn empty_repo_is_silent_and_unindexed_repo_offers_once_with_confirmation_guard() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let empty_dir = t.path().join("empty-dir");
    let empty_git = t.path().join("empty-git");
    let unindexed = t.path().join("unindexed-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    fs::create_dir_all(&empty_git).unwrap();
    init_git_repo(&empty_git);
    fs::create_dir_all(unindexed.join("src")).unwrap();
    fs::write(unindexed.join("src/lib.rs"), "pub fn hi() {}\n").unwrap();

    let settings = default_settings();

    // Empty dir and empty git repo (only .git / dotfiles) must stay silent.
    assert!(session_start(&state, &settings, "s-empty-1", &empty_dir).is_none());
    assert!(session_start(&state, &settings, "s-empty-2", &empty_git).is_none());

    // Unindexed non-empty repo emits a single suggestion requiring human confirmation.
    let first = session_start(&state, &settings, "s-once", &unindexed).expect("offer on unindexed");
    let ctx = hook_context(Some(first));
    assert!(ctx.contains("footnote code-index"), "{ctx}");
    assert!(
        ctx.to_ascii_lowercase()
            .contains("human confirmation required"),
        "{ctx}"
    );

    // Same session must not receive a second offer, even on a subsequent SessionStart.
    assert!(session_start(&state, &settings, "s-once", &unindexed).is_none());

    // A fresh session still receives the offer once.
    let other =
        session_start(&state, &settings, "s-other", &unindexed).expect("offer on new session");
    assert!(hook_context(Some(other)).contains("footnote code-index"));
}

#[test]
fn valid_graph_and_disabled_code_suppress_indexing_offer() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    let settings = default_settings();

    // Valid graph -> normal orientation, no indexing offer.
    write_test_code_db(&state, &repo, Some("compiler"), &["src/lib.rs"], 2);
    let out = session_start(&state, &settings, "s-valid", &repo).expect("normal orientation");
    let ctx = hook_context(Some(out));
    assert!(ctx.contains("Code Graph (compiler, 1 file"), "{ctx}");
    assert!(!ctx.contains("footnote code-index"), "{ctx}");

    // Code disabled -> silent even when graph is absent or corrupt.
    let unindexed = t.path().join("unindexed");
    fs::create_dir_all(unindexed.join("src")).unwrap();
    fs::write(unindexed.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(state.join("code.json"), r#"{"enabled":false}"#).unwrap();

    assert!(session_start(&state, &settings, "s-disabled-1", &unindexed).is_none());
    let code_db = crate::app::code_db_in(&state, &repo).unwrap();
    fs::write(&code_db, b"not sqlite").unwrap();
    assert!(session_start(&state, &settings, "s-disabled-2", &repo).is_none());
}

#[test]
fn inaccessible_corrupt_and_locked_graphs_emit_diagnostic_never_offer() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    let settings = default_settings();

    // 1. Corrupt code.db
    let code_db = crate::app::code_db_in(&state, &repo).unwrap();
    fs::create_dir_all(code_db.parent().unwrap()).unwrap();
    fs::write(&code_db, b"corrupt bytes").unwrap();
    let out = session_start(&state, &settings, "s-corrupt", &repo).expect("diagnostic on corrupt");
    let ctx = hook_context(Some(out));
    assert!(ctx.contains("corrupt or unreadable"), "{ctx}");
    assert!(ctx.contains("skipping indexing offer"), "{ctx}");
    assert!(!ctx.contains("not yet indexed"), "{ctx}");

    // 2. Inaccessible code.db (directory instead of file)
    fs::remove_file(&code_db).unwrap();
    fs::create_dir_all(&code_db).unwrap();
    let out_dir =
        session_start(&state, &settings, "s-inacc", &repo).expect("diagnostic on non-file");
    let ctx_dir = hook_context(Some(out_dir));
    assert!(ctx_dir.contains("inaccessible"), "{ctx_dir}");
    assert!(!ctx_dir.contains("not yet indexed"), "{ctx_dir}");
    fs::remove_dir(&code_db).unwrap();

    // 3. Locked code.db (exclusive transaction held by another connection)
    write_test_code_db(&state, &repo, Some("compiler"), &["src/lib.rs"], 1);
    let locker = rusqlite::Connection::open(&code_db).unwrap();
    locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let status = probe_code_graph_status(&state, &repo, &repo);
    match &status {
        CodeGraphStatus::Inaccessible(reason) => assert_eq!(reason, "locked"),
        _ => panic!("expected Inaccessible(locked)"),
    }
    let outcome = evaluate_offer_from_status(&state, &repo, &repo, &status, false, 1_700_000_000);
    match outcome {
        OfferOutcome::Diagnostic(msg) => {
            assert!(msg.contains("locked"), "{msg}");
            assert!(!msg.contains("not yet indexed"), "{msg}");
        }
        other => panic!("expected Diagnostic, got {other:?}"),
    }
    locker.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn later_suppresses_for_seven_days_and_expires_and_ignore_is_revocable() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn x() {}\n").unwrap();

    let now = 1_700_000_000_u64;
    let later_pref = set_later(&state, &repo, now, None).unwrap();
    assert_eq!(later_pref.choice, OfferChoice::Later);
    assert_eq!(
        later_pref.expires_at_unix,
        Some(now + DEFAULT_LATER_TTL_SECS)
    );

    let loaded = read_pref(&state, &repo).unwrap().expect("saved pref");
    assert_eq!(loaded, later_pref);

    let status = CodeGraphStatus::Absent;
    // Suppressed before 7-day expiry.
    assert_eq!(
        evaluate_offer_from_status(&state, &repo, &repo, &status, false, now + 6 * 86_400),
        OfferOutcome::Silent
    );
    // Re-enabled at/after 7-day expiry.
    match evaluate_offer_from_status(
        &state,
        &repo,
        &repo,
        &status,
        false,
        now + DEFAULT_LATER_TTL_SECS,
    ) {
        OfferOutcome::Suggest(msg) => assert!(msg.contains("footnote code-index"), "{msg}"),
        other => panic!("expected Suggest after expiry, got {other:?}"),
    }

    // "ignore" suppresses permanently until revoked.
    let ign = set_ignore(&state, &repo, now).unwrap();
    assert_eq!(ign.choice, OfferChoice::Ignore);
    assert_eq!(ign.expires_at_unix, None);
    assert_eq!(
        evaluate_offer_from_status(&state, &repo, &repo, &status, false, now + 3650 * 86_400),
        OfferOutcome::Silent
    );

    let settings = default_settings();
    assert!(session_start(&state, &settings, "s-ignored", &repo).is_none());

    // Revoke restores the offer.
    assert!(revoke_pref(&state, &repo).unwrap());
    assert!(!revoke_pref(&state, &repo).unwrap());
    assert!(read_pref(&state, &repo).unwrap().is_none());
    let after_revoke =
        session_start(&state, &settings, "s-revoked", &repo).expect("offer after revoke");
    assert!(hook_context(Some(after_revoke)).contains("footnote code-index"));
}

#[test]
fn linked_worktrees_and_path_variants_share_canonical_root_preference() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let main_repo = t.path().join("main-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(main_repo.join("src")).unwrap();
    fs::write(main_repo.join("src/lib.rs"), "pub fn w() {}\n").unwrap();
    init_git_repo(&main_repo);

    let git_ok = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(&main_repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&["add", "src/lib.rs"]);
    git_ok(&["commit", "-q", "-m", "init"]);

    let wt1 = t.path().join("wt-1");
    let wt2 = t.path().join("wt-2");
    git_ok(&["worktree", "add", "-q", "-b", "b1", wt1.to_str().unwrap()]);
    git_ok(&["worktree", "add", "-q", "-b", "b2", wt2.to_str().unwrap()]);

    // Path normalization variants resolve to the exact same canonical root & pref path.
    let v1 = canonical_root(&main_repo).unwrap();
    let v2 = canonical_root(&main_repo.join(".")).unwrap();
    let v3 = canonical_root(&main_repo.join("src").join("..")).unwrap();
    assert_eq!(v1, v2);
    assert_eq!(v1, v3);
    assert_eq!(root_key(&v1), root_key(&v3));
    assert_eq!(
        pref_path(&state, &main_repo).unwrap(),
        pref_path(&state, &main_repo.join("src").join("..")).unwrap()
    );

    // Setting "ignore" on the canonical root suppresses SessionStart on both linked worktrees.
    let settings = default_settings();
    let offered = session_start(&state, &settings, "s-wt1", &wt1).expect("offer on wt1");
    assert!(hook_context(Some(offered)).contains("footnote code-index"));

    set_ignore(&state, &main_repo, 1_700_000_000).unwrap();
    assert!(session_start(&state, &settings, "s-wt1-b", &wt1).is_none());
    assert!(session_start(&state, &settings, "s-wt2", &wt2).is_none());

    // Revoking restores the offer on wt2.
    assert!(revoke_pref(&state, &main_repo).unwrap());
    let offered_wt2 = session_start(&state, &settings, "s-wt2-b", &wt2).expect("offer on wt2");
    assert!(hook_context(Some(offered_wt2)).contains("footnote code-index"));
}

#[test]
fn warm_probe_latency_p95_is_under_five_milliseconds() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn fast() {}\n").unwrap();
    set_later(&state, &repo, 1_700_000_000, None).unwrap();

    // Warm-up
    for _ in 0..5 {
        let status = probe_code_graph_status(&state, &repo, &repo);
        let _ = evaluate_offer_from_status(&state, &repo, &repo, &status, false, 1_700_000_100);
    }

    let mut samples = Vec::with_capacity(100);
    for _ in 0..100 {
        let start = Instant::now();
        let status = probe_code_graph_status(&state, &repo, &repo);
        let outcome =
            evaluate_offer_from_status(&state, &repo, &repo, &status, false, 1_700_000_100);
        samples.push(start.elapsed());
        assert_eq!(outcome, OfferOutcome::Silent);
    }
    samples.sort_unstable();
    let p95 = samples[94];
    eprintln!("index_offer warm probe p95 = {p95:?}");
    // Wall-clock p95 < 5 ms is contended under parallel check.sh load (#673); enforce strictly
    // under FOOTNOTE_RUN_BENCHES=1 (idle machine) and keep a generous regression guard otherwise.
    let limit = if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_some_and(|v| v == "1") {
        Duration::from_millis(5)
    } else {
        Duration::from_millis(250)
    };
    assert!(
        p95 < limit,
        "warm p95 probe latency too high: {p95:?} (limit {limit:?})"
    );
}

#[test]
fn preview_index_honors_gitignore_and_caps() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(repo.join(".git/objects")).unwrap();
    fs::write(repo.join(".gitignore"), "*.log\nignored_dir/\n").unwrap();
    fs::create_dir_all(repo.join("ignored_dir")).unwrap();
    fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    fs::write(repo.join("debug.log"), "secret").unwrap();
    fs::write(repo.join("ignored_dir/skip.rs"), "fn skip() {}").unwrap();
    fs::write(
        repo.join("node_modules/pkg/index.js"),
        "module.exports = 1;",
    )
    .unwrap();
    fs::write(repo.join(".git/objects/abc"), "git").unwrap();

    let preview =
        preview_index_with_limits(&repo, PREVIEW_MAX_FILES, PREVIEW_MAX_DURATION).unwrap();
    assert!(!preview.truncated);
    assert_eq!(preview.truncated_reason, None);
    // .gitignore + src/main.rs + src/lib.rs = 3 files
    assert_eq!(preview.files, 3);
    assert!(preview.bytes > 0);
    assert!(!preview.large_repo);

    // File cap stops early and marks truncated.
    let capped = preview_index_with_limits(&repo, 2, PREVIEW_MAX_DURATION).unwrap();
    assert!(capped.truncated);
    assert_eq!(capped.truncated_reason, Some("file_cap"));
    assert_eq!(capped.files, 2);
    assert!(capped.large_repo);

    // Time cap stops early and marks truncated.
    let timed = preview_index_with_limits(&repo, PREVIEW_MAX_FILES, Duration::ZERO).unwrap();
    assert!(timed.truncated);
    assert_eq!(timed.truncated_reason, Some("time_cap"));
    assert!(timed.large_repo);
}

#[test]
fn preview_index_refuses_symlink_or_junction_root() {
    let t = tempfile::tempdir().unwrap();
    let real_dir = t.path().join("real");
    let link_dir = t.path().join("link");
    fs::create_dir_all(&real_dir).unwrap();
    fs::write(real_dir.join("a.rs"), "fn a() {}").unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(&real_dir, &link_dir).is_err() {
            // Unprivileged Windows without Developer Mode cannot create symlinks; skip safely.
            return;
        }
    }

    let err =
        preview_index_with_limits(&link_dir, PREVIEW_MAX_FILES, PREVIEW_MAX_DURATION).unwrap_err();
    assert!(
        err.to_string().contains("symlinks/reparse points"),
        "unexpected error: {err}"
    );
}

#[test]
fn code_db_summary_meta_matches_full_scan_and_handles_edge_cases() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(state.join("code")).unwrap();

    let code_db = write_test_code_db(
        &state,
        &repo,
        Some("compiler"),
        &["src/lib.rs", "src/api/mod.rs", "tests/it.rs"],
        4,
    );
    let conn = rusqlite::Connection::open(&code_db).unwrap();
    // Add a 'module' symbol so the full scan must exclude it.
    conn.execute(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (99, 'scip-mod', 'm', 'module', 'mod m', 1, 1, 1)",
        [],
    )
    .unwrap();

    // 1. Fallback path (no summary_version in meta).
    let (fb_origin, fb_files, fb_blocks, fb_symbols) =
        match probe_code_graph_status(&state, &repo, &repo) {
            CodeGraphStatus::Present(s) => (s.origin, s.files, s.blocks, s.symbols),
            _ => panic!("expected Present from fallback scan"),
        };
    assert_eq!(fb_origin, "compiler");
    assert_eq!(fb_files, 3);
    assert_eq!(fb_blocks, 3);
    assert_eq!(fb_symbols, 4);

    // 2. Cached path (summary_version = '1' with exact matching counts).
    conn.execute_batch(
        "INSERT INTO meta(key, value) VALUES
            ('summary_version', '1'),
            ('summary_files', '3'),
            ('summary_blocks', '3'),
            ('summary_symbols', '4');",
    )
    .unwrap();
    let (c_origin, c_files, c_blocks, c_symbols) =
        match probe_code_graph_status(&state, &repo, &repo) {
            CodeGraphStatus::Present(s) => (s.origin, s.files, s.blocks, s.symbols),
            _ => panic!("expected Present from cached summary"),
        };
    assert_eq!(
        (c_origin, c_files, c_blocks, c_symbols),
        (fb_origin, fb_files, fb_blocks, fb_symbols)
    );

    // 3. Invalid/unrecognized summary_version falls back cleanly to full scan.
    conn.execute(
        "UPDATE meta SET value = '0' WHERE key = 'summary_version'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE meta SET value = '999' WHERE key = 'summary_files'",
        [],
    )
    .unwrap();
    match probe_code_graph_status(&state, &repo, &repo) {
        CodeGraphStatus::Present(s) => {
            assert_eq!(s.files, 3);
            assert_eq!(s.blocks, 3);
            assert_eq!(s.symbols, 4);
        }
        _ => panic!("expected fallback Present when summary_version != '1'"),
    }

    // 4. Cached path with summary_version = '1' does NOT scan `symbols`.
    conn.execute(
        "UPDATE meta SET value = '1' WHERE key = 'summary_version'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE meta SET value = '3' WHERE key = 'summary_files'",
        [],
    )
    .unwrap();
    conn.execute_batch("DROP TABLE symbols;").unwrap();
    match probe_code_graph_status(&state, &repo, &repo) {
        CodeGraphStatus::Present(s) => {
            assert_eq!(s.origin, "compiler");
            assert_eq!(s.files, 3);
            assert_eq!(s.blocks, 3);
            assert_eq!(s.symbols, 4);
        }
        _ => panic!("expected cached Present without reading symbols table"),
    }

    // 5. summary_files = '0' with rows still in `files` falls through to the full scan;
    //    once `files` is actually empty it returns Empty.
    conn.execute(
        "UPDATE meta SET value = '0' WHERE key = 'summary_files'",
        [],
    )
    .unwrap();
    conn.execute_batch(
        "CREATE TABLE symbols(id INTEGER PRIMARY KEY, kind TEXT);
         INSERT INTO symbols(id, kind) VALUES (1,'fn'),(2,'fn'),(3,'fn'),(4,'fn');",
    )
    .unwrap();
    match probe_code_graph_status(&state, &repo, &repo) {
        CodeGraphStatus::Present(s) => assert_eq!(s.files, 3),
        _ => panic!("expected full-scan Present on drifted summary_files=0"),
    }
    conn.execute_batch("DELETE FROM files;").unwrap();
    assert!(matches!(
        probe_code_graph_status(&state, &repo, &repo),
        CodeGraphStatus::Empty
    ));

    // 6. Missing/unreadable `files` table returns Inaccessible even with summary_version = '1'.
    conn.execute_batch("DROP TABLE files;").unwrap();
    assert!(matches!(
        probe_code_graph_status(&state, &repo, &repo),
        CodeGraphStatus::Inaccessible(_)
    ));
}

#[test]
fn preview_index_skips_sibling_linked_worktrees_but_not_a_direct_root() {
    let t = tempfile::tempdir().unwrap();
    let app = t.path().join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("main.rs"), "fn main() {}\n").unwrap();
    init_git_repo(&app);
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(&app)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["add", "main.rs"]);
    git(&["commit", "-q", "-m", "init"]);
    git(&["worktree", "add", "-q", "--detach", "../app-wip", "HEAD"]);

    let umbrella =
        preview_index_with_limits(t.path(), PREVIEW_MAX_FILES, PREVIEW_MAX_DURATION).unwrap();
    // Only `app/main.rs`: the worktree copy (`app-wip/main.rs`, `app-wip/.git`) is left out.
    assert_eq!(umbrella.files, 1, "{umbrella:?}");
    let direct = preview_index_with_limits(
        &t.path().join("app-wip"),
        PREVIEW_MAX_FILES,
        PREVIEW_MAX_DURATION,
    )
    .unwrap();
    assert_eq!(direct.files, 2, "main.rs + .git file: {direct:?}");
}
