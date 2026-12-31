use super::*;
use std::collections::{HashMap, HashSet};

fn write_program_fixture(path: &Path) {
    std::fs::write(path, []).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn agent_commands_use_absolute_path_outside_the_working_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("cwd");
    let nested = cwd.join("bin");
    let trusted = tmp.path().join("trusted tools");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir(&trusted).unwrap();

    let excluded = [
        Path::new(""),
        Path::new("."),
        Path::new("bin"),
        &cwd,
        &nested,
    ];
    let rejected_path = std::env::join_paths(excluded).unwrap();
    let path = std::env::join_paths(excluded.into_iter().chain([trusted.as_path()])).unwrap();
    for agent in ["claude", "codex"] {
        let name = format!("{agent}{}", std::env::consts::EXE_SUFFIX);
        for dir in [&cwd, &nested, &trusted] {
            write_program_fixture(&dir.join(&name));
        }
        assert!(resolve_agent_on_path(agent, &rejected_path, None, &[&cwd]).is_none());
        let program = resolve_agent_on_path(agent, &path, None, &[&cwd]).unwrap();
        let child_dir = tmp.path();
        let cmd = if agent == "claude" {
            claude_command(&program, "haiku", child_dir)
        } else {
            codex_command(&program, "", child_dir, &child_dir.join("reply.txt"))
        };
        let launched = Path::new(cmd.get_program());
        assert!(launched.is_absolute());
        assert_eq!(launched, trusted.join(name).canonicalize().unwrap());
    }
}

#[cfg(windows)]
#[test]
fn agent_resolution_honors_windows_executable_and_shim_order() {
    let cwd = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let path = std::env::join_paths([tools.path()]).unwrap();
    let exe = tools.path().join("codex.exe");
    let shim = tools.path().join("codex.cmd");
    let shadow = tools.path().join("codex.cmd.exe");
    write_program_fixture(&exe);
    write_program_fixture(&shim);
    let resolve = |pathext| resolve_agent_on_path("codex", &path, pathext, &[cwd.path()]);
    assert_eq!(resolve(None), Some(exe.canonicalize().unwrap()));
    assert_eq!(
        resolve(Some(std::ffi::OsStr::new(""))),
        Some(exe.canonicalize().unwrap())
    );
    let shim_first = Some(std::ffi::OsStr::new(".CMD;.EXE"));
    assert_eq!(resolve(shim_first), Some(shim.canonicalize().unwrap()));
    write_program_fixture(&shadow);
    assert_eq!(resolve(shim_first), Some(exe.canonicalize().unwrap()));
}

#[cfg(unix)]
#[test]
fn agent_resolution_rejects_a_non_executable_file() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(root.path().join("claude"), []).unwrap();
    assert!(resolve_agent_on_path("claude", root.path().as_os_str(), None, &[&cwd]).is_none());
}

#[test]
fn agent_resolution_checks_both_link_source_and_target() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("cwd");
    let tools = root.path().join("tools");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&tools).unwrap();
    let name = format!("codex{}", std::env::consts::EXE_SUFFIX);
    write_program_fixture(&cwd.join(&name));
    write_program_fixture(&tools.join(&name));

    #[cfg(unix)]
    use std::os::unix::fs::symlink as link_dir;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_dir as link_dir;

    let linked_out = cwd.join("linked-tools");
    let linked_in = root.path().join("linked-cwd");
    let link = link_dir(&tools, &linked_out);
    #[cfg(windows)]
    if link
        .as_ref()
        .is_err_and(|err| err.raw_os_error() == Some(1314))
    {
        eprintln!("Skipping link assertions because Windows denied symlink creation");
        return;
    }
    link.unwrap();
    link_dir(&cwd, &linked_in).unwrap();
    for dir in [&linked_out, &linked_in] {
        assert!(resolve_agent_on_path("codex", dir.as_os_str(), None, &[&cwd]).is_none());
    }
}

#[test]
fn retirement_reply_rejects_reversed_json_braces() {
    assert!(parse_reply("} {", &HashSet::new()).is_err());
}

#[test]
fn merge_reply_rejects_reversed_json_braces() {
    assert!(parse_merge_reply("} {", &HashMap::new()).is_err());
}

const TTL: footnote_core::config::MemoryTtl = footnote_core::config::MemoryTtl {
    handoff_hours: 48,
    session_days: 14,
};

fn now_secs() -> i64 {
    footnote_memory::now_secs()
}

fn mem(id: i64, kind: &str, scope: &str, date: &str, text: &str) -> Memory {
    Memory {
        id,
        kind: kind.into(),
        scope: scope.into(),
        date: date.into(),
        text: text.into(),
        handoff: false,
        context: None,
        saved_at: None,
    }
}

fn handoff_mem(id: i64, scope: &str, date: &str, text: &str) -> Memory {
    Memory {
        id,
        kind: "session".into(),
        scope: scope.into(),
        date: date.into(),
        text: text.into(),
        handoff: true,
        context: None,
        saved_at: None,
    }
}

#[test]
fn the_model_can_only_retire_candidates_once_each() {
    let allowed = HashSet::from([3, 5]);
    let reply = r#"Sure. {"retire":[{"id":3,"reason":"merged"},{"id":99,"reason":"not a candidate"},{"id":3,"reason":"again"},{"id":5}]}"#;
    assert_eq!(
        parse_reply(reply, &allowed).unwrap(),
        vec![(3, "merged".into()), (5, "stale".into())]
    );
    assert!(parse_reply("no json here", &allowed).is_err());
}

#[test]
fn rules_retire_older_exact_duplicates_and_old_sessions_but_never_globals() {
    let recent = today().to_string();
    let live = [
        mem(1, "fact", "app", &recent, "Pool size is 64."),
        mem(2, "fact", "app", &recent, "pool size is 64"),
        mem(3, "fact", "other", &recent, "Pool size is 64."),
        mem(4, "session", "app", "2020-01-01", "Handoff: did things"),
        mem(5, "session", "global", "2020-01-01", "Handoff: did things"),
        mem(6, "fact", "global", &recent, "x"),
        mem(7, "fact", "global", &recent, "X"),
    ];
    let ids: Vec<i64> = deterministic(&live, &TTL, now_secs())
        .iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(ids, [1, 4]);
}

/// A temporary state folder with a memory database holding `items`; returns the folder, the database path and the ids saved.
fn fixture(items: Value) -> (tempfile::TempDir, std::path::PathBuf, Vec<i64>) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let mut c = crate::app::open(&db, true).unwrap();
    let report = crate::memory::remember(&mut c, &items, &[], "cli").unwrap();
    let ids = report["stored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    (dir, db, ids)
}

fn item(text: &str, scope: &str, kind: &str, tags: &[&str], code: &[&str]) -> Value {
    json!({"text": text, "kind": kind, "scope": scope, "observed_at": today().to_string(), "tags": tags, "code": code})
}

fn live_ids(db: &Path) -> Vec<i64> {
    live(&crate::app::open(db, false).unwrap())
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect()
}

const MERGE_ONLY: Passes = Passes {
    retire: false,
    merge: true,
};
const BOTH: Passes = Passes {
    retire: true,
    merge: true,
};

/// 20 live memories (15% is 3): two near-duplicate pairs in `alpha` (ids 0 to 3 of the returned list), a pair in `beta`,
/// a global and a personal memory with the same words, 12 unrelated fillers and one exact duplicate of a filler.
fn merge_fixture() -> (tempfile::TempDir, std::path::PathBuf, Vec<i64>) {
    let mut items = vec![
        item(
            "The database connection pool size is 64 connections.",
            "alpha",
            "fact",
            &["db", "rust"],
            &["src/pool.rs"],
        ),
        item(
            "Database connection pool size: 64 connections, set in the pool config.",
            "alpha",
            "fact",
            &["db", "perf"],
            &["src/pool.rs", "Pool::new"],
        ),
        item(
            "Release builds need the Vulkan loader next to the engine binary.",
            "alpha",
            "fact",
            &["release"],
            &[],
        ),
        item(
            "Release builds need the Vulkan loader beside the engine binary file.",
            "alpha",
            "fact",
            &[],
            &["build.rs"],
        ),
        item(
            "The database connection pool size is 64 connections.",
            "beta",
            "fact",
            &[],
            &[],
        ),
        item(
            "Database connection pool size: 64 connections, set in the pool config.",
            "beta",
            "fact",
            &[],
            &[],
        ),
        item(
            "Database connection pool size is 64 connections everywhere.",
            "global",
            "preference",
            &[],
            &[],
        ),
        item(
            "Database connection pool size is 64 connections at home.",
            "personal",
            "fact",
            &[],
            &[],
        ),
    ];
    for i in 0..12 {
        items.push(item(
            &format!("Unrelated note number {i} about topic{i} only."),
            "alpha",
            "fact",
            &[],
            &[],
        ));
    }
    items.push(json!({
        "text": "Expired alpha session summary from earlier migration.",
        "kind": "session",
        "scope": "alpha",
        "observed_at": "2020-01-01",
        "tags": [],
        "code": []
    }));
    fixture(json!(items))
}

/// Scripted model: merges the pool-size pair and the Vulkan pair, whatever else it is shown; retires nothing.
fn script(ids: &[i64], prompt: &str) -> (String, Value) {
    let reply = if prompt.starts_with("You review") {
        json!({"retire": []})
    } else {
        json!({"merge": [
            {"ids": [ids[0], ids[1]], "text": "The database connection pool is 64 connections, set in the pool config.", "reason": "same fact"},
            {"ids": [ids[2], ids[3]], "text": "Release builds need the Vulkan loader beside the engine binary.", "reason": "same fact"}
        ]})
    };
    (reply.to_string(), json!({"input_tokens": 5}))
}

#[test]
fn merge_replies_are_checked_in_code() {
    let mems = [
        mem(1, "fact", "alpha", "2026-11-01", "a"),
        mem(2, "fact", "alpha", "2026-11-02", "b"),
        mem(3, "fact", "beta", "2026-11-03", "c"),
        mem(4, "session", "alpha", "2026-11-04", "d"),
        mem(5, "fact", "alpha", "2026-11-05", "e"),
        mem(6, "fact", "alpha", "2026-11-06", "f"),
    ];
    let sent: HashMap<i64, &Memory> = mems.iter().map(|m| (m.id, m)).collect();
    let g = |ids: Value, text: &str| json!({"ids": ids, "text": text});
    let check = |groups: Vec<Value>| {
        parse_merge_reply(&json!({"merge": groups}).to_string(), &sent).unwrap()
    };

    let (kept, rejected) = check(vec![g(json!([1, 2]), "ok"), g(json!([5, 6]), " also ok ")]);
    assert_eq!((kept.len(), rejected), (2, 0));
    assert_eq!(kept[1].text, "also ok");
    for (why, groups) in [
        ("fewer than two", vec![g(json!([1]), "t")]),
        ("not sent", vec![g(json!([1, 99]), "t")]),
        ("twice in a group", vec![g(json!([1, 1]), "t")]),
        ("two scopes", vec![g(json!([1, 3]), "t")]),
        ("two kinds", vec![g(json!([1, 4]), "t")]),
        ("not integers", vec![g(json!([1, "2"]), "t")]),
        ("no ids", vec![json!({"text": "t"})]),
        ("no text", vec![g(json!([1, 2]), "  ")]),
        (
            "too long",
            vec![g(json!([1, 2]), &"x".repeat(MERGE_MAX_CHARS + 1))],
        ),
        ("control character", vec![g(json!([1, 2]), "a\u{7}b")]),
    ] {
        let (kept, rejected) = check(groups);
        assert_eq!((kept.len(), rejected), (0, 1), "{why}");
    }
    // An id taken by a first group is refused in the next one.
    let (kept, rejected) = check(vec![g(json!([1, 2]), "t"), g(json!([2, 5]), "t")]);
    assert_eq!((kept.len(), rejected), (1, 1));
    assert!(parse_merge_reply("no json", &sent).is_err());
}

#[test]
fn clusters_hold_one_scope_and_kind_and_leave_out_globals_and_retired_memories() {
    let recent = today().to_string();
    let long = "Connection pool size is 64 connections. ".repeat(40);
    let live = [
        mem(
            1,
            "fact",
            "app",
            &recent,
            "Connection pool size is 64 connections.",
        ),
        mem(
            2,
            "fact",
            "app",
            &recent,
            "The connection pool size: 64 connections.",
        ),
        mem(
            3,
            "fact",
            "other",
            &recent,
            "Connection pool size is 64 connections.",
        ),
        mem(
            4,
            "session",
            "app",
            &recent,
            "Connection pool size is 64 connections.",
        ),
        mem(
            5,
            "fact",
            "global",
            &recent,
            "Connection pool size is 64 connections.",
        ),
        mem(
            6,
            "fact",
            "global",
            &recent,
            "The connection pool size: 64 connections.",
        ),
        mem(
            7,
            "fact",
            "app",
            &recent,
            "Something about deploys on Fridays only.",
        ),
        mem(8, "fact", "app", &recent, &long),
    ];
    assert_eq!(clusters(&live, &HashSet::new()), vec![vec![1, 2]]);
    assert!(clusters(&live, &HashSet::from([2])).is_empty());
}

#[test]
fn a_merge_dry_run_lists_the_groups_changes_nothing_and_sends_no_global_or_personal_text() {
    let (dir, db, ids) = merge_fixture();
    let before = live_ids(&db);
    let prompts = std::cell::RefCell::new(Vec::new());
    let ask = |p: &str| {
        prompts.borrow_mut().push(p.to_string());
        Ok(script(&ids, p))
    };
    let report = clean_with(
        &db,
        dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    assert_eq!(live_ids(&db), before, "a dry run changes nothing");
    assert_eq!(prompts.borrow().len(), 1);
    let prompt = prompts.borrow()[0].clone();
    assert!(prompt.contains("pool config"), "project memories are sent");
    assert!(
        !prompt.contains("everywhere"),
        "a global memory is never sent"
    );
    assert!(
        !prompt.contains("at home"),
        "a personal memory is never sent"
    );
    let groups = report["merge"]["proposed"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["group"], 1);
    assert_eq!(groups[0]["scope"], "alpha");
    assert_eq!(groups[0]["source_ids"], json!([ids[0], ids[1]]));
    assert_eq!(groups[0]["tags"], json!(["db", "perf", "rust"]));
    assert_eq!(groups[0]["code"], json!(["Pool::new", "src/pool.rs"]));
    assert!(
        groups[0]["replacement"]
            .as_str()
            .unwrap()
            .contains("64 connections")
    );
    assert_eq!(groups[0]["sources"].as_array().unwrap().len(), 2);
    assert_eq!(report["retired"], json!([]));
    assert!(proposal_file(dir.path()).exists());
}

#[test]
fn approving_applies_only_the_chosen_groups_and_restore_undoes_a_merge_whole() {
    let (dir, db, ids) = merge_fixture();
    let before = live_ids(&db);
    let ask = |p: &str| Ok(script(&ids, p));
    clean_with(
        &db,
        dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    // Out of range, or not a number: nothing happens.
    assert!(review_merges(dir.path(), &db, &json!({}), &["3".into()]).is_err());
    assert!(review_merges(dir.path(), &db, &json!({}), &["x".into()]).is_err());
    assert_eq!(live_ids(&db), before);

    let report = review_merges(dir.path(), &db, &json!({}), &["2".into()]).unwrap();
    assert_eq!(report["merged"].as_array().unwrap().len(), 1);
    assert_eq!(report["over_cap"], false);
    let now = live_ids(&db);
    assert_eq!(now.len(), before.len() - 1, "two sources became one memory");
    assert!(
        now.contains(&ids[0]) && now.contains(&ids[1]),
        "group 1 was skipped"
    );
    assert!(!now.contains(&ids[2]) && !now.contains(&ids[3]));
    assert!(
        !proposal_file(dir.path()).exists(),
        "a proposal is used once"
    );
    assert!(review_merges(dir.path(), &db, &json!({}), &["all".into()]).is_err());

    // The merged memory keeps the union of tags and anchors.
    let merged = report["merged"][0]["merged"].as_i64().unwrap();
    {
        let c = crate::app::open(&db, false).unwrap();
        let col = |sql: &str| -> Vec<String> {
            c.prepare(sql)
                .unwrap()
                .query_map([merged], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            col(
                "SELECT tag FROM memory_tags t JOIN chunks c ON c.source_id=t.source_id WHERE c.id=?1 ORDER BY 1"
            ),
            ["release"]
        );
        assert_eq!(
            col(
                "SELECT anchor FROM memory_anchors t JOIN chunks c ON c.source_id=t.source_id WHERE c.id=?1 ORDER BY 1"
            ),
            ["build.rs"]
        );
    }
    // `memory-restore` of any source undoes the merge.
    let mut w = crate::app::open(&db, true).unwrap();
    let undone = crate::memory::restore(&mut w, ids[3]).unwrap();
    assert_eq!(undone["undid_merge"], json!([merged]));
    assert_eq!(live_ids(&db), before);
}

#[test]
fn partial_approval_saves_only_deferred_groups_and_spends_the_cap() {
    let (dir, db, ids) = merge_fixture();
    clean_with(
        &db,
        dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &|p| Ok(script(&ids, p)),
    )
    .unwrap();

    let approve = || review_merges(dir.path(), &db, &json!({}), &["all".into()]).unwrap();
    let first = approve();
    assert_eq!(first["merged"][0]["source_ids"], json!(ids[0..2]));
    let saved: Value =
        serde_json::from_slice(&std::fs::read(proposal_file(dir.path())).unwrap()).unwrap();
    assert_eq!(saved["remaining_cap"], first["cap"].as_u64().unwrap() - 2);
    assert_eq!(saved["groups"].as_array().unwrap().len(), 1);
    assert_eq!(saved["groups"][0]["ids"], json!(ids[2..4]));

    let after_first = live_ids(&db);
    let second = approve();
    assert_eq!(second["cap"], 1);
    assert_eq!(second["would_merge"][0]["source_ids"], json!(ids[2..4]));
    assert!(
        second["note"]
            .as_str()
            .is_some_and(|n| n.contains("--merge --dry-run")),
        "expected note naming --merge --dry-run, got {second}"
    );
    assert!(
        !merge::has_pending_proposal(dir.path()),
        "impossible remaining_cap must not block future runs"
    );
    assert_eq!(live_ids(&db), after_first);
}

#[test]
fn approving_a_merge_ignores_a_stale_model_path() {
    let (dir, db, ids) = merge_fixture();
    clean_with(
        &db,
        dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &|p| Ok(script(&ids, p)),
    )
    .unwrap();
    let settings = json!({"models": [dir.path().join("removed-model")]});
    let report = review_merges(dir.path(), &db, &settings, &["1".into()]).unwrap();
    assert_eq!(report["merged"][0]["source_ids"], json!(ids[0..2]));
    assert_eq!(report["failed"], json!([]));
}

#[test]
fn invalid_agent_and_dry_run_do_not_persist_clean_settings() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("missing.db");
    let config = |key, value| footnote_core::config::set_value(dir.path(), "memory", key, value);
    config("clean_agent", json!("claude")).unwrap();
    config("clean_model", json!("haiku")).unwrap();
    let settings = || footnote_core::config::product_settings(dir.path(), "memory").unwrap();
    let before = settings();
    let mut opts = Options {
        db: Some(&db),
        dry_run: false,
        agent: Some("invalid"),
        model: Some("new-model"),
        scheduled: false,
        merge: false,
        approve: &[],
        stale_anchors: false,
        root: None,
        project: None,
        code_db: None,
        reanchor: None,
        from: None,
        to: None,
        undo_reanchor: None,
        supersede: None,
        text: None,
        anchors: &[],
        archive: None,
        purge: &[],
        compact: false,
    };
    assert!(run_with_options_in(dir.path(), &opts).is_err());
    assert_eq!(settings(), before);

    opts.agent = Some("codex");
    opts.dry_run = true;
    run_with_options_in(dir.path(), &opts).unwrap();
    assert_eq!(settings(), before);
}

#[test]
fn a_candidate_rescoped_during_review_stays_indexed() {
    let (dir, db, ids) = merge_fixture();
    let ask = |p: &str| {
        assert!(p.contains("pool config"));
        let mut w = crate::app::open(&db, true)?;
        footnote_memory::rescope_ids(&mut w, &[ids[1]], "global")?;
        Ok((json!({"retire": [{"id": ids[1]}]}).to_string(), Value::Null))
    };
    let report = clean_with(
        &db,
        dir.path(),
        false,
        "claude",
        BOTH,
        None,
        None,
        None,
        &|p| {
            if p.starts_with("You review") {
                ask(p)
            } else {
                Ok((json!({"merge": []}).to_string(), Value::Null))
            }
        },
    )
    .unwrap();
    assert!(live_ids(&db).contains(&ids[1]));
    assert_eq!(report["retired"].as_array().unwrap().len(), 1); // The expired session.
    assert_eq!(report["would_retire"], json!([]));
}

#[test]
fn retirements_preserve_scheduler_state_written_during_review() {
    let (dir, db, _) = merge_fixture();
    let scheduler = json!({
        "next_due": "2026-12-29",
        "last_attempt": "2026-12-22",
        "last_success": "2026-12-20",
        "failures": 2,
        "warning": "scheduler warning",
        "report": {"retired": []},
    });
    let ask = |_: &str| {
        let _lock = lock_clean_state(dir.path())?;
        write_state(dir.path(), &scheduler)?;
        Ok((json!({"retire": []}).to_string(), Value::Null))
    };
    let retire_only = Passes {
        retire: true,
        merge: false,
    };
    let report = clean_with(
        &db,
        dir.path(),
        false,
        "claude",
        retire_only,
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    let saved = read_state(dir.path());
    for (field, value) in scheduler.as_object().unwrap() {
        assert_eq!(&saved[field], value, "{field}");
    }
    assert_eq!(saved["review_cursor"], report["review_cursor"]);
    assert!(saved["review_cursor"].as_i64().unwrap() > 0);
    assert_eq!(report["retired"].as_array().unwrap().len(), 1);
}

#[test]
fn an_active_clean_run_leaves_scheduler_state_available() {
    let dir = tempfile::tempdir().unwrap();
    let run_lock = try_lock_clean_run(dir.path()).unwrap().unwrap();
    assert!(try_lock_clean_run(dir.path()).unwrap().is_none());
    {
        let _state_lock = lock_clean_state(dir.path()).unwrap();
        write_state(dir.path(), &json!({"next_due": "2026-12-22"})).unwrap();
    }

    start_if_due(dir.path(), 7).unwrap();
    assert_eq!(read_state(dir.path())["next_due"], "2026-12-22");
    drop(run_lock);
    assert!(try_lock_clean_run(dir.path()).unwrap().is_some());
}

#[test]
fn retired_and_merged_memories_share_one_15_percent_cap() {
    // 20 live memories: the cap is 3.
    let (dir, db, ids) = merge_fixture();
    let before = live_ids(&db);
    assert_eq!(before.len(), 20);
    assert_eq!(before.len() * CAP_PERCENT / 100, 3);
    // Two groups are 4 sources, over the cap: nothing changes, and the groups are only listed.
    let ask = |p: &str| Ok(script(&ids, p));
    let report = clean_with(
        &db,
        dir.path(),
        false,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    assert_eq!(report["over_cap"], true);
    assert_eq!(report["merge"]["merged"], Value::Null);
    assert_eq!(report["merge"]["proposed"].as_array().unwrap().len(), 2);
    assert_eq!(live_ids(&db), before);
    // One group (2) plus one exact duplicate (1) fits. The scheduled pass only retires the duplicate.
    let one = |p: &str| {
        if p.starts_with("You review") {
            Ok((json!({"retire": []}).to_string(), Value::Null))
        } else {
            Ok((
                json!({"merge": [{"ids": [ids[0], ids[1]], "text": "Pool of 64.", "reason": "r"}]})
                    .to_string(),
                Value::Null,
            ))
        }
    };
    let report = clean_with(
        &db,
        dir.path(),
        false,
        "claude",
        BOTH,
        None,
        None,
        None,
        &one,
    )
    .unwrap();
    assert_eq!(report["over_cap"], false);
    assert_eq!(report["retired"].as_array().unwrap().len(), 1);
    assert_eq!(report["merge"]["pending_approval"], 1);
    assert_eq!(live_ids(&db).len(), before.len() - 1);
    let saved = review_merges(dir.path(), &db, &json!({}), &[]).unwrap();
    assert_eq!(saved["cap"], 2);
    assert_eq!(saved["proposed"].as_array().unwrap().len(), 1);
    assert_eq!(live_ids(&db).len(), before.len() - 1);
    let applied = review_merges(dir.path(), &db, &json!({}), &["1".into()]).unwrap();
    assert_eq!(applied["merged"].as_array().unwrap().len(), 1);
    assert_eq!(live_ids(&db).len(), before.len() - 2);
    // The same pair of passes with a second group is 5 sources (> cap 3):
    // the deterministic rule retirement fits in cap (1), leaving remaining_cap=2 for merges so over_cap=true only defers the 4-source merge (#223).
    let (dir, db, ids) = merge_fixture();
    let both = |p: &str| Ok(script(&ids, p));
    let report = clean_with(
        &db,
        dir.path(),
        false,
        "claude",
        BOTH,
        None,
        None,
        None,
        &both,
    )
    .unwrap();
    assert_eq!(report["over_cap"], true);
    assert_eq!(report["retired"].as_array().unwrap().len(), 1);
    assert_eq!(report["would_retire"], json!([]));
    assert_eq!(live_ids(&db).len(), before.len() - 1);
}

#[test]
fn the_merge_pass_never_touches_other_scopes_globals_or_personal_memories() {
    let (dir, db, ids) = merge_fixture();
    let (global, beta) = {
        let c = crate::app::open(&db, false).unwrap();
        let all = live(&c).unwrap();
        (
            all.iter().find(|m| m.scope == "global").unwrap().id,
            all.iter().find(|m| m.scope == "beta").unwrap().id,
        )
    };
    let personal: i64 = crate::app::open(&db, false)
        .unwrap()
        .query_row(
            "SELECT ch.id FROM chunks ch JOIN memories m ON m.source_id=ch.source_id WHERE m.scope='personal'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let before = live_ids(&db);
    assert!(
        !before.contains(&personal),
        "a personal memory is not live to the cleaner"
    );
    // A hostile or confused answer: cross-scope, global, personal, unknown ids.
    let ask = |_: &str| {
        Ok((
            json!({"merge": [
                {"ids": [ids[0], beta], "text": "cross scope", "reason": "x"},
                {"ids": [global, ids[1]], "text": "with a global", "reason": "x"},
                {"ids": [personal, ids[1]], "text": "with a personal", "reason": "x"},
                {"ids": [global, personal], "text": "both private", "reason": "x"},
                {"ids": [ids[0], 99999], "text": "unknown", "reason": "x"}
            ]})
            .to_string(),
            Value::Null,
        ))
    };
    let report = clean_with(
        &db,
        dir.path(),
        false,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    assert_eq!(report["merge"]["proposed"], json!([]));
    assert_eq!(report["merge"]["skipped"][0]["groups"], 5);
    assert_eq!(live_ids(&db), before);
    // Even a saved proposal that names a global or personal memory is refused when approved.
    std::fs::write(
        proposal_file(dir.path()),
        json!({"groups": [{"ids": [global, ids[1]], "text": "t"}, {"ids": [personal, ids[1]], "text": "t"}]}).to_string(),
    )
    .unwrap();
    let report = review_merges(dir.path(), &db, &json!({}), &["all".into()]).unwrap();
    assert_eq!(report["merged"], json!([]));
    assert_eq!(report["skipped"].as_array().unwrap().len(), 2);
    assert_eq!(live_ids(&db), before);
}

#[test]
fn the_agent_runs_without_tools_and_with_footnote_off() {
    let program = std::env::current_exe().unwrap();
    let cmd = claude_command(&program, "haiku", Path::new("."));
    let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into()).collect();
    let at = args.iter().position(|a| a == "--tools").unwrap();
    assert_eq!(args[at + 1], "", "an empty tool list");
    for flag in ["--strict-mcp-config", "--no-session-persistence", "-p"] {
        assert!(args.iter().any(|a| a == flag), "{flag}");
    }
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "FOOTNOTE_HOOK_OFF" && v == Some("1".as_ref()))
    );
}

#[test]
fn codex_runs_retire_and_merge_in_tool_free_read_only_mode() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let program = std::env::current_exe().unwrap();
    let cmd = codex_command(&program, "gpt-5", dir.path(), &out);
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(args.windows(2).any(|w| w == ["-a", "never"]), "{args:?}");
    assert!(
        args.windows(2).any(|w| w == ["--sandbox", "read-only"]),
        "{args:?}"
    );
    assert!(args.contains(&"--ephemeral".into()), "{args:?}");
    assert!(args.contains(&"--ignore-user-config".into()), "{args:?}");
    assert!(args.contains(&"--ignore-rules".into()), "{args:?}");
    assert!(
        args.windows(2).any(|w| w == ["--disable", "shell_tool"]),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|w| w == ["--disable", "memories"]),
        "{args:?}"
    );
    assert_eq!(args.last().map(String::as_str), Some("-"));

    let (dir, db, ids) = merge_fixture();
    let before = live_ids(&db);
    let ask = |p: &str| Ok(script(&ids, p));
    let report = clean_with(&db, dir.path(), true, "codex", BOTH, None, None, None, &ask).unwrap();
    assert_ne!(report["merge"]["review"], "skipped_no_tool_free_mode");
    assert_eq!(report["merge"]["proposed"].as_array().unwrap().len(), 2);
    assert_eq!(report["would_retire"].as_array().unwrap().len(), 1);
    assert_eq!(live_ids(&db), before);
}

#[test]
fn failures_retry_daily_then_wait_an_interval_with_a_warning() {
    let d = time::Date::from_calendar_date(2026, time::Month::November, 22).unwrap();
    let mut st = json!({});
    for n in 1..MAX_FAILURES {
        st = next_state(st, &Err(anyhow::anyhow!("`claude` failed")), d, 7);
        assert_eq!(st["failures"], n);
        assert_eq!(st["next_due"], "2026-11-23");
    }
    st = next_state(st, &Err(anyhow::anyhow!("`claude` failed")), d, 7);
    assert_eq!(st["failures"], 0);
    assert_eq!(st["next_due"], "2026-11-29");
    assert!(st["warning"].as_str().unwrap().contains("7 days in a row"));
    st = next_state(st, &Ok(json!({"retired": []})), d, 7);
    assert!(st["warning"].is_null());
    st = next_state(st, &Ok(json!({"over_cap": true})), d, 7);
    assert!(st["warning"].as_str().unwrap().contains("15%"));
}

#[test]
fn clean_with_surfaces_stale_anchors_from_registered_project_without_retiring_them() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let repo = state.join("demo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/live.rs"), "pub fn live_fn() {}\n").unwrap();
    std::fs::create_dir_all(state.join("projects")).unwrap();
    std::fs::write(
        state.join("projects/demo.json"),
        json!({"name": "demo", "path": repo.to_string_lossy()}).to_string(),
    )
    .unwrap();

    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember(
            &mut c,
            &json!([
                item(
                    "Stale note on src/deleted.rs.",
                    "demo",
                    "fact",
                    &[],
                    &["src/deleted.rs"]
                ),
                item(
                    "Live note on src/live.rs.",
                    "demo",
                    "fact",
                    &[],
                    &["src/live.rs"]
                ),
            ]),
            &[],
            "cli",
        )
        .unwrap();
    }
    let before = live_ids(&db);
    let ask = |_: &str| -> Result<(String, Value)> {
        Ok((json!({"retire": []}).to_string(), Value::Null))
    };
    let report = clean_with(
        &db,
        state,
        false,
        "codex",
        Passes {
            retire: true,
            merge: false,
        },
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    assert_eq!(
        report["stale_anchors"]["counts"]["stale_memories"], 1,
        "{report}"
    );
    assert_eq!(report["stale_anchors"]["changed"], false);
    assert_eq!(report["retired"], json!([]));
    assert_eq!(
        live_ids(&db),
        before,
        "stale anchors are never silently retired"
    );
}

#[test]
fn write_state_and_save_proposal_use_unique_atomic_tempfiles_without_tmp_leftovers() {
    let (fx_dir, db, ids) = merge_fixture();
    let conn = crate::app::open(&db, false).unwrap();
    let group = Group {
        proposal: Proposal {
            ids: vec![ids[0], ids[1]],
            text: "Merged pool fact.".into(),
            reason: "same fact".into(),
        },
        plan: footnote_memory::plan_merge(&conn, &[ids[0], ids[1]]).unwrap(),
    };
    drop(conn);
    drop(fx_dir);

    let dir = tempfile::tempdir().unwrap();
    let state_path = std::sync::Arc::new(dir.path().to_path_buf());
    let shared_group = std::sync::Arc::new(group);
    let mut handles = Vec::new();
    for t in 0..4 {
        let root = std::sync::Arc::clone(&state_path);
        let grp = std::sync::Arc::clone(&shared_group);
        handles.push(std::thread::spawn(move || {
            for iter in 0..5 {
                write_state(&root, &json!({"thread": t, "iter": iter})).unwrap();
                save_proposal(
                    &root,
                    &root.join("memory.db"),
                    std::slice::from_ref(&*grp),
                    t * 10 + iter,
                )
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let st: Value =
        serde_json::from_str(&std::fs::read_to_string(file(dir.path())).unwrap()).unwrap();
    assert!(st["thread"].is_i64() && st["iter"].is_i64(), "{st}");
    let prop: Value =
        serde_json::from_str(&std::fs::read_to_string(proposal_file(dir.path())).unwrap()).unwrap();
    assert_eq!(prop["groups"].as_array().unwrap().len(), 1, "{prop}");
    let leftovers: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[cfg(unix)]
#[test]
fn memory_clean_state_is_never_written_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    // A state folder that is a link: the write would land in the folder it points to.
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let linked = dir.path().join("linked");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    assert!(write_state(&linked, &json!({"next_due": "2026-01-01"})).is_err());
    assert!(!file(&real).exists());
    // A state file that is a link to a file elsewhere.
    let state = dir.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let outside = dir.path().join("outside.json");
    std::fs::write(&outside, "{}").unwrap();
    std::os::unix::fs::symlink(&outside, file(&state)).unwrap();
    assert!(write_state(&state, &json!({"next_due": "2026-01-01"})).is_err());
    assert!(
        std::fs::symlink_metadata(file(&state))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{}");
}

#[cfg(unix)]
#[test]
fn a_linked_state_folder_is_refused_before_the_model_or_the_database() {
    let (dir, db, ids) = merge_fixture();
    let before = live_ids(&db);
    let real = dir.path().join("real-state");
    std::fs::create_dir(&real).unwrap();
    let linked = dir.path().join("linked-state");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let asked = std::cell::Cell::new(0);
    let ask = |p: &str| {
        asked.set(asked.get() + 1);
        Ok(script(&ids, p))
    };
    // Not a dry run: the fixture's exact duplicate would be retired, and the agent asked, were the run let through.
    assert!(clean_with(&db, &linked, false, "claude", BOTH, None, None, None, &ask).is_err());
    assert_eq!(asked.get(), 0, "no model call");
    assert_eq!(live_ids(&db), before, "nothing retired");
    assert!(!file(&real).exists() && !proposal_file(&real).exists());
}

#[test]
fn deterministic_retires_48h_handoffs_14d_sessions_and_supersedes_old_scope_handoffs() {
    let now = today();
    let d2 = (now - time::Duration::days(2)).to_string();
    let d4 = (now - time::Duration::days(4)).to_string();
    let d10 = (now - time::Duration::days(10)).to_string();
    let d15 = (now - time::Duration::days(15)).to_string();

    let live_items = [
        handoff_mem(1, "alpha", &d2, "Old same-day/recent alpha handoff."),
        handoff_mem(2, "alpha", &now.to_string(), "Newest alpha handoff."),
        handoff_mem(3, "beta", &d4, "Expired beta handoff (4d)."),
        handoff_mem(4, "gamma", &d2, "Active gamma handoff (2d)."),
        mem(5, "session", "alpha", &d10, "Session 10d old (<14d)."),
        mem(6, "session", "alpha", &d15, "Session 15d old (>14d)."),
        handoff_mem(7, "global", &d15, "Global handoff never retired by rule."),
    ];
    let retired: HashMap<i64, String> = deterministic(&live_items, &TTL, now_secs())
        .into_iter()
        .map(|(id, why, _)| (id, why))
        .collect();
    assert!(
        retired.contains_key(&1),
        "older same-scope handoff: {retired:?}"
    );
    assert!(
        !retired.contains_key(&2),
        "newest active alpha handoff: {retired:?}"
    );
    assert!(
        retired.contains_key(&3),
        "4d > 48 h handoff TTL: {retired:?}"
    );
    assert!(
        !retired.contains_key(&4),
        "2d <= 48 h active gamma handoff: {retired:?}"
    );
    assert!(
        !retired.contains_key(&5),
        "10d <= 14d session TTL: {retired:?}"
    );
    assert!(
        retired.contains_key(&6),
        "15d > 14d session TTL: {retired:?}"
    );
    assert!(
        !retired.contains_key(&7),
        "global must not retire: {retired:?}"
    );

    // Also confirm live() populates the `handoff` bit from memory_tags.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let mut c = crate::app::open(&db, true).unwrap();
    crate::memory::remember(
        &mut c,
        &json!([{
            "text": "Tagged handoff row in clean::live.",
            "kind": "session",
            "scope": "alpha",
            "observed_at": now.to_string(),
            "tags": ["handoff"]
        }]),
        &[],
        "cli",
    )
    .unwrap();
    let rows = live(&c).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].handoff);
}

/// Two threads of one project each keep their newest handoff, even with the same words; only the older one of a thread goes.
#[test]
fn deterministic_keeps_the_newest_handoff_of_each_thread() {
    let now = today().to_string();
    let of = |id: i64, context: &str, text: &str| Memory {
        context: Some(context.into()),
        ..handoff_mem(id, "alpha", &now, text)
    };
    let live_items = [
        of(1, "thread-a", "Older note of thread A."),
        of(2, "thread-a", "Next step: run the gate."),
        of(3, "thread-b", "Next step: run the gate."),
        handoff_mem(4, "alpha", &now, "Handoff saved without a thread."),
    ];
    let ids: Vec<i64> = deterministic(&live_items, &TTL, now_secs())
        .iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(ids, [1]);
}

#[test]
fn clean_with_rotates_past_400_candidates_and_applies_bounded_top_k_under_cap() {
    const { assert!(MERGE_MAX_CHARS <= 500) };
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let db = state.join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        let mut batch = Vec::new();
        // Seed 80 old expired sessions (so deterministic > cap=75, exercising bounded top-K)
        // plus 420 enduring facts (> MAX_CANDIDATES=400, exercising cursor rotation across passes).
        for i in 0..80 {
            batch.push(json!({
                "text": format!("Expired legacy alpha session item #{i} with unique payload."),
                "kind": "session",
                "scope": "alpha",
                "observed_at": "2020-01-01"
            }));
        }
        for i in 0..420 {
            batch.push(json!({
                "text": format!("Distinct enduring architecture fact #{i} about subsystem s{i}."),
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-11-26"
            }));
        }
        for chunk in batch.chunks(50) {
            crate::memory::remember(&mut c, &json!(chunk), &[], "cli").unwrap();
        }
    }
    let before = live_ids(&db);
    assert_eq!(before.len(), 500);
    let cap = before.len() * CAP_PERCENT / 100; // 75
    let seen_ids: std::sync::Mutex<Vec<Vec<i64>>> = std::sync::Mutex::new(Vec::new());
    let ask = |p: &str| -> Result<(String, Value)> {
        let mut ids = Vec::new();
        for line in p.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line)
                && let Some(id) = v["id"].as_i64()
            {
                ids.push(id);
            }
        }
        seen_ids.lock().unwrap().push(ids);
        Ok((json!({"retire": []}).to_string(), Value::Null))
    };

    let r1 = clean_with(
        &db,
        state,
        false,
        "codex",
        Passes {
            retire: true,
            merge: false,
        },
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    assert_eq!(r1["over_cap"], true, "{r1}");
    assert_eq!(r1["retired"].as_array().unwrap().len(), cap);
    assert_eq!(r1["would_retire"].as_array().unwrap().len(), 80 - cap);
    assert_eq!(live_ids(&db).len(), before.len() - cap);

    // Pass 2 retires the remaining 5 expired sessions and rotates past the first 400 candidates
    // so the tail facts (> index 400) are visited on pass 2.
    let r2 = clean_with(
        &db,
        state,
        false,
        "codex",
        Passes {
            retire: true,
            merge: false,
        },
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    let after_second_cap = live_ids(&db);
    assert_eq!(after_second_cap.len(), before.len() - 80);
    assert_eq!(r2["retired"].as_array().unwrap().len(), 80 - cap);

    let all_seen: HashSet<i64> = seen_ids.lock().unwrap().iter().flatten().copied().collect();
    assert!(
        all_seen.contains(before.last().unwrap()),
        "tail memory beyond 400 must be reached across passes"
    );
}

#[test]
fn deterministic_keeps_symbols_in_dedup_key() {
    let now = today().to_string();
    let live_items = [
        mem(1, "decision", "alpha", &now, "Use C# for the plugin layer"),
        mem(2, "decision", "alpha", &now, "Use C++ for the plugin layer"),
        mem(3, "decision", "alpha", &now, "retries > 3"),
        mem(4, "decision", "alpha", &now, "retries < 3"),
        mem(5, "decision", "alpha", &now, "x != y"),
        mem(6, "decision", "alpha", &now, "x == y"),
        mem(7, "decision", "alpha", &now, "port 8080"),
        mem(8, "decision", "alpha", &now, "port 80-80"),
        mem(9, "decision", "alpha", &now, "--force"),
        mem(10, "decision", "alpha", &now, "force"),
        mem(
            11,
            "decision",
            "alpha",
            &now,
            "  Keep   C#\nfor the plugin layer. ",
        ),
        mem(
            12,
            "decision",
            "alpha",
            &now,
            "keep c# for the plugin layer",
        ),
    ];
    let retired: HashMap<i64, String> = deterministic(&live_items, &TTL, now_secs())
        .into_iter()
        .map(|(id, why, _)| (id, why))
        .collect();
    for id in 1..=10 {
        assert!(
            !retired.contains_key(&id),
            "symbol-distinct memory {id} must not be retired: {retired:?}"
        );
    }
    assert!(
        retired.contains_key(&11),
        "older case/whitespace/trailing-dot duplicate must be retired: {retired:?}"
    );
    assert!(
        !retired.contains_key(&12),
        "newest duplicate must stay: {retired:?}"
    );
}

// `\\?\UNC\...` is only an absolute verbatim path on Windows; on Unix `\` is a literal filename character.
#[cfg(windows)]
#[test]
fn find_code_db_handles_unc_key_and_rejects_symlinks() {
    let unc = super::norm_path_key(Path::new(r"\\?\UNC\server\share\repo"));
    assert!(
        !unc.contains("unc/") && unc.starts_with("//server/share/repo"),
        "UNC prefix must normalize to //server/share/repo, got {unc}"
    );
}

const TEST_STDOUT_BYTES: usize = 128 * 1024;
const TEST_PROMPT_BYTES: usize = 256 * 1024;

#[test]
fn run_prompt_cmd_test_child() {
    use std::io::{Read, Write};

    let Ok(mode) = std::env::var("FOOTNOTE_CLEAN_TEST_CHILD") else {
        return;
    };
    match mode.as_str() {
        "stdout_before_stdin" => {
            // Exit after a short window so a deadlocked parent fails fast instead of hanging.
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(3));
                std::process::exit(42);
            });
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(b"BEGIN:").unwrap();
            stdout.write_all(&vec![b'S'; TEST_STDOUT_BYTES]).unwrap();
            stdout.write_all(b":END").unwrap();
            stdout.flush().unwrap();

            let mut received = Vec::new();
            std::io::stdin().lock().read_to_end(&mut received).unwrap();
            if received.len() == TEST_PROMPT_BYTES && received.iter().all(|&b| b == b'P') {
                std::process::exit(0);
            }
            std::process::exit(43);
        }
        "oversize_stdout" => {
            let chunk = vec![b'X'; 64 * 1024];
            let target = agent::MAX_REPLY_BYTES + 1024 * 1024;
            let mut written = 0u64;
            let mut stdout = std::io::stdout().lock();
            while written < target {
                if stdout.write_all(&chunk).is_err() {
                    break;
                }
                written += chunk.len() as u64;
            }
            let _ = stdout.flush();
            std::process::exit(0);
        }
        other => panic!("unknown FOOTNOTE_CLEAN_TEST_CHILD mode: {other}"),
    }
}

fn spawn_prompt_cmd_child(mode: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "clean::tests::run_prompt_cmd_test_child",
        "--nocapture",
    ])
    .env("FOOTNOTE_CLEAN_TEST_CHILD", mode);
    cmd
}

#[test]
fn run_prompt_cmd_drains_stdout_concurrently_with_stdin_write() {
    let prompt = "P".repeat(TEST_PROMPT_BYTES);
    let expected = format!("BEGIN:{}:END", "S".repeat(TEST_STDOUT_BYTES));
    let out = agent::run_prompt_cmd(
        spawn_prompt_cmd_child("stdout_before_stdin"),
        "test-child",
        &prompt,
    )
    .expect("run_prompt_cmd must not deadlock when child writes stdout before draining stdin");
    assert!(
        out.contains(&expected),
        "expected full {} byte marker payload, got {} bytes",
        expected.len(),
        out.len()
    );
}

#[test]
fn run_prompt_cmd_rejects_oversized_stdout() {
    let err = agent::run_prompt_cmd(spawn_prompt_cmd_child("oversize_stdout"), "test-child", "")
        .expect_err("oversized stdout must fail cleanly");
    let msg = err.to_string();
    assert!(
        msg.contains("exceed") || msg.contains("limit") || msg.contains("large"),
        "expected clear size-limit error, got: {msg}"
    );
}

/// #1134: a scheduled run on an encrypted store sends nothing to an agent CLI and writes no memory text in plaintext.
#[cfg(all(feature = "encryption", windows))]
#[test]
fn an_encrypted_store_is_never_sent_to_an_agent_or_written_as_plaintext() {
    const CHILD: &str = "FOOTNOTE_TEST_SEALED_CLEAN_CHILD";
    // The child has the stub agent as its whole PATH.
    if let Some(state) = std::env::var_os(CHILD) {
        let state = std::path::PathBuf::from(state);
        let db = state.join("memory.db");
        let report = run_with_options_in(
            &state,
            &Options {
                db: Some(&db),
                dry_run: false,
                agent: Some("claude"),
                model: None,
                scheduled: true,
                merge: false,
                approve: &[],
                stale_anchors: false,
                root: None,
                project: None,
                code_db: None,
                reanchor: None,
                from: None,
                to: None,
                undo_reanchor: None,
                supersede: None,
                text: None,
                anchors: &[],
                archive: None,
                purge: &[],
                compact: false,
            },
        )
        .unwrap();
        assert_eq!(report["model_review"], "skipped_encrypted_store");
        assert_eq!(report["merge"]["review"], "skipped_encrypted_store");
        assert_eq!(report["stale_anchors"]["counts"]["stale_memories"], 1);
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    // The store is the state folder's own `memory.db`, so `--approve` reads it too.
    let store = crate::session_context::EncryptedStore::create(&state).unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(state.join("projects")).unwrap();
    std::fs::write(
        state.join("projects/alpha.json"),
        json!({"name": "alpha", "path": repo}).to_string(),
    )
    .unwrap();
    let items = json!([
        item(
            "Zebrafinch ingest connection pool size is sixty-four.",
            "alpha",
            "fact",
            &[],
            &["src/gone.rs"]
        ),
        item(
            "Zebrafinch ingest connection pool size stays sixty-four.",
            "alpha",
            "fact",
            &[],
            &[]
        ),
    ]);
    let mut c = crate::app::open(&store.db, true).unwrap();
    crate::memory::remember(&mut c, &items, &[], "cli").unwrap();
    drop(c);
    let ids = live_ids(&store.db);

    let stubs = root.path().join("stubs");
    std::fs::create_dir(&stubs).unwrap();
    std::fs::write(
        stubs.join("claude.cmd"),
        "@echo off\r\necho ran> \"%~dp0invoked.txt\"\r\ntype \"%~dp0reply.json\"\r\n",
    )
    .unwrap();
    let merge = json!({"retire": [], "merge": [{"ids": ids, "text": "Zebrafinch pool size is sixty-four.", "reason": "same"}]});
    std::fs::write(
        stubs.join("reply.json"),
        json!({"result": merge.to_string()}).to_string(),
    )
    .unwrap();

    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "clean::tests::an_encrypted_store_is_never_sent_to_an_agent_or_written_as_plaintext",
            "--nocapture",
        ])
        .env(CHILD, &state)
        .env("PATH", &stubs)
        .output()
        .unwrap();
    let invoked = stubs.join("invoked.txt").exists();
    let proposal = proposal_file(&state).exists();
    let saved = std::fs::read_to_string(file(&state)).unwrap_or_default();
    assert!(
        !invoked && !proposal && !saved.contains("Zebrafinch"),
        "agent invoked: {invoked}, plaintext proposal written: {proposal}, state: {saved}"
    );
    assert!(
        out.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // A proposal left by an earlier release is refused, not applied.
    let left = json!({"groups": [{"ids": ids, "text": "Merged.", "reason": "old"}]}).to_string();
    std::fs::write(proposal_file(&state), &left).unwrap();
    let err = review_merges(&state, &store.db, &json!({}), &["all".to_string()]).unwrap_err();
    assert!(err.to_string().contains("encrypted store"), "{err:#}");
    assert_eq!(live_ids(&store.db), ids);
}

/// #1143: on an encrypted store, `memory-clean` needs no registered agent, and plaintext an earlier release left in the
/// state folder (a merge proposal, stale-anchor memory text in the saved report) is scrubbed, with counts kept.
#[cfg(all(feature = "encryption", windows))]
#[test]
fn an_encrypted_store_needs_no_agent_and_loses_legacy_plaintext_state() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let store = crate::session_context::EncryptedStore::create(&state).unwrap();
    let mut c = crate::app::open(&store.db, true).unwrap();
    crate::memory::remember(
        &mut c,
        &json!([item(
            "Zebrafinch pool size is sixty-four.",
            "alpha",
            "fact",
            &[],
            &[]
        )]),
        &[],
        "cli",
    )
    .unwrap();
    drop(c);
    let ids = live_ids(&store.db);
    std::fs::write(
        proposal_file(&state),
        json!({"groups": [{"ids": ids, "text": "Zebrafinch merged.", "reason": "old"}]})
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        file(&state),
        json!({"report": {"stale_anchors": {"counts": {"stale_memories": 1},
            "stale": [{"id": 1, "text": "Zebrafinch stale text"}]}}})
        .to_string(),
    )
    .unwrap();

    // An agent that is not registered anywhere is never picked.
    let report = clean(
        &store.db,
        &state,
        &json!({}),
        false,
        Some("claude"),
        None,
        Passes {
            retire: true,
            merge: false,
        },
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(report["model_review"], "skipped_encrypted_store");

    assert!(!proposal_file(&state).exists());
    let saved = std::fs::read_to_string(file(&state)).unwrap();
    assert!(!saved.contains("Zebrafinch"), "{saved}");
    assert!(saved.contains("\"stale_memories\": 1"), "{saved}");
}

/// #1143: `memory-clean` run on an encrypted store with no agent argument and no registration succeeds.
#[cfg(all(feature = "encryption", windows))]
#[test]
fn an_encrypted_store_is_cleaned_without_a_registered_agent() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let store = crate::session_context::EncryptedStore::create(&state).unwrap();
    let mut c = crate::app::open(&store.db, true).unwrap();
    crate::memory::remember(
        &mut c,
        &json!([item(
            "Zebrafinch pool size is sixty-four.",
            "alpha",
            "fact",
            &[],
            &[]
        )]),
        &[],
        "cli",
    )
    .unwrap();
    drop(c);
    let report = clean(
        &store.db,
        &state,
        &json!({}),
        false,
        None,
        None,
        Passes {
            retire: true,
            merge: false,
        },
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(report["model_review"], "skipped_encrypted_store");
}

#[test]
fn approval_applies_only_to_selected_db_and_refuses_mismatch() {
    let (state_dir, default_db, default_ids) = merge_fixture();
    let (other_dir, other_db, other_ids) = merge_fixture();
    let default_before = live_ids(&default_db);
    let other_before = live_ids(&other_db);

    clean_with(
        &other_db,
        state_dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &|p| Ok(script(&other_ids, p)),
    )
    .unwrap();

    // Proposal from X is refused against the default store.
    let err = review_merges(state_dir.path(), &default_db, &json!({}), &["all".into()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("saved merge proposal is for"), "{err}");
    assert_eq!(live_ids(&default_db), default_before);
    assert_eq!(live_ids(&other_db), other_before);

    // Approving with --db X changes only X.
    let approve = ["all".to_string()];
    let report = run_with_options_in(
        state_dir.path(),
        &Options {
            db: Some(&other_db),
            dry_run: false,
            agent: None,
            model: None,
            scheduled: false,
            merge: true,
            approve: &approve,
            stale_anchors: false,
            root: None,
            project: None,
            code_db: None,
            reanchor: None,
            from: None,
            to: None,
            undo_reanchor: None,
            supersede: None,
            text: None,
            anchors: &[],
            archive: None,
            purge: &[],
            compact: false,
        },
    )
    .unwrap();
    assert_eq!(report["merged"].as_array().unwrap().len(), 1);
    assert_eq!(live_ids(&default_db), default_before);
    assert_eq!(live_ids(&other_db).len(), other_before.len() - 1);

    // A legacy proposal without a `db` field means the default store, so X is refused.
    std::fs::write(
        proposal_file(state_dir.path()),
        json!({"groups": [{"ids": [default_ids[0], default_ids[1]], "text": "Merged."}]})
            .to_string(),
    )
    .unwrap();
    let err = review_merges(state_dir.path(), &other_db, &json!({}), &["all".into()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("saved merge proposal is for"), "{err}");
    drop(other_dir);
}

#[test]
fn exhausted_cap_does_not_block_next_merge_and_tiny_store_skips_model() {
    let (dir, db, ids) = merge_fixture();
    // 23 live memories -> cap = 3. Three expired sessions consume the full cap on retire.
    {
        let mut w = crate::app::open(&db, true).unwrap();
        let extra = json!([
            {"text": "Old session one.", "kind": "session", "scope": "alpha", "observed_at": "2020-01-01", "tags": [], "code": []},
            {"text": "Old session two.", "kind": "session", "scope": "alpha", "observed_at": "2020-01-01", "tags": [], "code": []}
        ]);
        crate::memory::remember(&mut w, &extra, &[], "cli").unwrap();
    }
    let report = clean_with(
        &db,
        dir.path(),
        false,
        "claude",
        BOTH,
        None,
        None,
        None,
        &|p| Ok(script(&ids, p)),
    )
    .unwrap();
    assert_eq!(report["retired"].as_array().unwrap().len(), 3);
    assert_eq!(report["merge"]["pending_approval"], 0);
    assert!(
        !proposal_file(dir.path()).exists(),
        "no stuck proposal should be written when remaining_cap is 0"
    );
    assert!(!merge::has_pending_proposal(dir.path()));

    // On a store where full_cap < 2, the merge model call is skipped.
    let (small_dir, small_db, _) = fixture(json!([
        item("Pool size is 64 connections.", "alpha", "fact", &[], &[]),
        item(
            "Pool size is 64 connections in config.",
            "alpha",
            "fact",
            &[],
            &[]
        )
    ]));
    let called = std::cell::Cell::new(false);
    let report = clean_with(
        &small_db,
        small_dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &|_| {
            called.set(true);
            Ok((json!({"merge": []}).to_string(), Value::Null))
        },
    )
    .unwrap();
    assert!(!called.get(), "merge model must be skipped when cap < 2");
    assert_eq!(report["merge"]["review"], "skipped_cap_too_small");
}

#[test]
fn manual_merge_persists_cursor_across_runs_over_400_memories() {
    let mut items = Vec::new();
    for i in 0..420 {
        items.push(item(
            &format!("Memory item {i} records distinct token alpha{i} beta{i}."),
            "alpha",
            "fact",
            &[],
            &[],
        ));
    }
    // Near-duplicate pair in the first window and another in the second window.
    items[0] = item(
        "The cache timeout is 30 seconds for worker requests.",
        "alpha",
        "fact",
        &[],
        &[],
    );
    items[1] = item(
        "Cache timeout is 30 seconds for worker requests in prod.",
        "alpha",
        "fact",
        &[],
        &[],
    );
    items[405] = item(
        "The retry budget is 5 attempts for queue jobs.",
        "alpha",
        "fact",
        &[],
        &[],
    );
    items[406] = item(
        "Retry budget is 5 attempts for queue jobs on failure.",
        "alpha",
        "fact",
        &[],
        &[],
    );
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    {
        let mut c = crate::app::open(&db, true).unwrap();
        for batch in items.chunks(50) {
            crate::memory::remember(&mut c, &json!(batch), &[], "cli").unwrap();
        }
    }

    let ask = |_: &str| Ok((json!({"merge": []}).to_string(), Value::Null));
    let first = clean_with(
        &db,
        dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    let first_cursor = first["merge_cursor"].as_i64().unwrap();
    assert_eq!(first["merge"]["review"], "completed");
    assert_eq!(
        read_state(dir.path())["merge_cursor"].as_i64(),
        Some(first_cursor)
    );
    let first_candidates: HashSet<i64> = first["merge"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g.as_array().unwrap().iter().filter_map(Value::as_i64))
        .collect();

    let second = clean_with(
        &db,
        dir.path(),
        true,
        "claude",
        MERGE_ONLY,
        None,
        None,
        None,
        &ask,
    )
    .unwrap();
    let second_cursor = second["merge_cursor"].as_i64().unwrap();
    assert_ne!(second_cursor, first_cursor);
    assert_eq!(
        read_state(dir.path())["merge_cursor"].as_i64(),
        Some(second_cursor)
    );
    let second_candidates: HashSet<i64> = second["merge"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g.as_array().unwrap().iter().filter_map(Value::as_i64))
        .collect();
    assert!(
        first_candidates.contains(&1) && first_candidates.contains(&2),
        "first window should include the pair at ids 1..=2: {first_candidates:?}"
    );
    assert!(
        !first_candidates.contains(&406) && !first_candidates.contains(&407),
        "first window should stop at 400 and exclude ids 406..=407: {first_candidates:?}"
    );
    assert!(
        second_candidates.contains(&406) && second_candidates.contains(&407),
        "second window should advance past 400 and include ids 406..=407: {second_candidates:?}"
    );
    assert_ne!(
        first_candidates, second_candidates,
        "expected distinct candidate windows: {first_candidates:?} vs {second_candidates:?}"
    );
}

#[test]
fn a_saved_merge_proposal_holds_no_credential() {
    let (dir, db, ids) = merge_fixture();
    let key = format!("sk-{}", "a1b2c3d4".repeat(3));
    let c = crate::app::open(&db, false).unwrap();
    let pair = [ids[0], ids[1]];
    let group = Group {
        proposal: Proposal {
            ids: pair.to_vec(),
            text: format!("Deploy with {key} from src/deploy.rs."),
            reason: format!("both quote {key}"),
        },
        plan: footnote_memory::plan_merge(&c, &pair).unwrap(),
    };
    save_proposal(dir.path(), &db, &[group], 3).unwrap();
    let saved = std::fs::read_to_string(proposal_file(dir.path())).unwrap();
    assert!(!saved.contains(&key), "{saved}");
    assert!(
        saved.contains("Deploy with ") && saved.contains(" from src/deploy.rs."),
        "{saved}"
    );
}
