use super::super::{impact_memory::*, pre_tool::*};
use super::*;
use std::time::Instant;

#[cfg(feature = "code")]
fn a_b_c_fixture(t: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let state = t.join("state");
    let repo = t.join("alpha");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);

    let a_src = "// a\npub fn call_b() {\n    step_b();\n}\n";
    let b_src = "// b\npub fn step_b() {\n    leaf_c();\n}\n";
    let c_src = "// c\npub fn leaf_c() {\n    let z = 1;\n    let _ = z;\n}\n";
    fs::write(repo.join("src/a.rs"), a_src).unwrap();
    fs::write(repo.join("src/b.rs"), b_src).unwrap();
    fs::write(repo.join("src/c.rs"), c_src).unwrap();

    let mem_db = state.join("memory.db");
    drop(crate::app::open(&mem_db, true).unwrap());
    let code_db = crate::app::code_db_in(&state, &repo).unwrap();
    fs::create_dir_all(code_db.parent().unwrap()).unwrap();
    let cc = rusqlite::Connection::open(&code_db).unwrap();
    cc.execute_batch(
        "CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
         CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
           signature TEXT NOT NULL, file_id INTEGER, line INTEGER, end_line INTEGER);
         CREATE TABLE refs(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL, line INTEGER NOT NULL,
           caller_id INTEGER, origin TEXT NOT NULL);",
    )
    .unwrap();
    cc.execute(
        "INSERT INTO files(id, path, sha256) VALUES
           (1, 'src/a.rs', ?1),
           (2, 'src/b.rs', ?2),
           (3, 'src/c.rs', ?3)",
        rusqlite::params![
            footnote_core::hash(a_src.as_bytes()),
            footnote_core::hash(b_src.as_bytes()),
            footnote_core::hash(c_src.as_bytes()),
        ],
    )
    .unwrap();
    cc.execute_batch(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
           (1, 'sa', 'call_b', 'function', 'pub fn call_b()', 1, 2, 4),
           (2, 'sb', 'step_b', 'function', 'pub fn step_b()', 2, 2, 4),
           (3, 'sc', 'leaf_c', 'function', 'pub fn leaf_c()', 3, 2, 5);
         INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
           (2, 1, 3, 1, 'compiler'),
           (3, 2, 3, 2, 'compiler');",
    )
    .unwrap();

    (state, repo, mem_db, code_db)
}

fn seed_memories(mem_db: &Path, items: Value) {
    let mut c = crate::app::open(mem_db, true).unwrap();
    crate::memory::remember(&mut c, &items, &[], "cli").unwrap();
}

#[cfg(feature = "code")]
#[test]
fn abc_surfaces_direct_caller_on_b_and_never_propagates_to_c() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, mem_db, _) = a_b_c_fixture(t.path());
    seed_memories(
        &mem_db,
        json!([
            {
                "text": "call_b requires step_b to preserve monotonic ordering.",
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-12-15",
                "tags": ["decision", "locked"],
                "code": ["src/a.rs", "call_b"]
            }
        ]),
    );
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    // Editing B (`step_b`) surfaces A's decision with a `via direct caller` explanation.
    let edit_b = pre_edit(
        &repo,
        "s-edit-b",
        "Edit",
        json!({
            "file_path": repo.join("src/b.rs").to_string_lossy(),
            "old_string": "    leaf_c();\n",
            "new_string": "    leaf_c(); // updated\n"
        }),
    );
    let ctx_b = hook_context(handle(&state, &settings, &edit_b).unwrap());
    assert!(
        ctx_b.contains("call_b requires step_b to preserve monotonic ordering."),
        "{ctx_b}"
    );
    assert!(
        ctx_b.contains("via direct caller src/a.rs::call_b"),
        "{ctx_b}"
    );

    // Editing C (`leaf_c`): B is depth 1, A is depth 2 — A must NOT surface.
    let edit_c = pre_edit(
        &repo,
        "s-edit-c",
        "Edit",
        json!({
            "file_path": repo.join("src/c.rs").to_string_lossy(),
            "old_string": "    let z = 1;\n",
            "new_string": "    let z = 2;\n"
        }),
    );
    let ctx_c = hook_context(handle(&state, &settings, &edit_c).unwrap());
    assert!(
        !ctx_c.contains("call_b requires step_b"),
        "depth-2 caller A must not propagate to C: {ctx_c}"
    );

    // Editing outside a symbol in B falls back to file dependents and still surfaces A.
    let edit_b_top = pre_edit(
        &repo,
        "s-edit-b-top",
        "Edit",
        json!({
            "file_path": repo.join("src/b.rs").to_string_lossy(),
            "old_string": "// b\n",
            "new_string": "// b updated\n"
        }),
    );
    let ctx_b_top = hook_context(handle(&state, &settings, &edit_b_top).unwrap());
    assert!(
        ctx_b_top.contains("call_b requires step_b to preserve monotonic ordering."),
        "{ctx_b_top}"
    );
    assert!(
        ctx_b_top.contains("via direct dependent src/a.rs"),
        "{ctx_b_top}"
    );
}

#[cfg(feature = "code")]
#[test]
fn caps_at_two_keeps_direct_priority_and_zero_duplicates() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, mem_db, _) = a_b_c_fixture(t.path());
    seed_memories(
        &mem_db,
        json!([
            {
                "text": "DIRECT-ONLY: step_b must stay pure and non-blocking.",
                "kind": "fix",
                "scope": "alpha",
                "observed_at": "2026-12-15",
                "code": ["src/b.rs"]
            },
            {
                "text": "SHARED-BOTH: invariant anchored to both B and A.",
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-12-14",
                "tags": ["locked"],
                "code": ["src/b.rs", "src/a.rs"]
            },
            {
                "text": "INDIRECT-1: fix on call_b retry loop.",
                "kind": "fix",
                "scope": "alpha",
                "observed_at": "2026-12-13",
                "code": ["call_b"]
            },
            {
                "text": "INDIRECT-2: locked decision on src/a.rs timeout.",
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-12-12",
                "tags": ["decision"],
                "code": ["src/a.rs"]
            },
            {
                "text": "INDIRECT-3: third caller fact that must be capped out.",
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-12-11",
                "code": ["src/a.rs"]
            },
            {
                "text": "INDIRECT-4: fourth caller fact that must be capped out.",
                "kind": "fact",
                "scope": "alpha",
                "observed_at": "2026-12-10",
                "code": ["src/a.rs"]
            }
        ]),
    );
    let settings = Settings {
        resident: false,
        ..Default::default()
    };
    let edit_b = pre_edit(
        &repo,
        "s-cap",
        "Edit",
        json!({
            "file_path": repo.join("src/b.rs").to_string_lossy(),
            "old_string": "    leaf_c();\n",
            "new_string": "    leaf_c(); // cap\n"
        }),
    );
    let ctx = hook_context(handle(&state, &settings, &edit_b).unwrap());

    assert!(ctx.contains("DIRECT-ONLY"), "{ctx}");
    assert_eq!(
        ctx.matches("SHARED-BOTH").count(),
        1,
        "shared memory must appear once without duplication: {ctx}"
    );
    assert!(
        ctx.find("DIRECT-ONLY").unwrap() < ctx.find("INDIRECT-1").unwrap(),
        "direct memories must precede indirect ones: {ctx}"
    );
    assert!(ctx.contains("INDIRECT-1"), "{ctx}");
    assert!(ctx.contains("INDIRECT-2"), "{ctx}");
    assert!(!ctx.contains("INDIRECT-3"), "must cap at 2 indirect: {ctx}");
    assert!(!ctx.contains("INDIRECT-4"), "must cap at 2 indirect: {ctx}");
    assert!(ctx.contains("via direct caller src/a.rs::call_b"), "{ctx}");

    // Tight budget keeps direct memory and drops indirect ones if needed.
    let tight = Settings {
        resident: false,
        turn_budget_chars: 260,
        ..Default::default()
    };
    let edit_b_tight = pre_edit(
        &repo,
        "s-cap-tight",
        "Edit",
        json!({
            "file_path": repo.join("src/b.rs").to_string_lossy(),
            "old_string": "    leaf_c();\n",
            "new_string": "    leaf_c(); // tight\n"
        }),
    );
    let tight_ctx = hook_context(handle(&state, &tight, &edit_b_tight).unwrap());
    assert!(tight_ctx.len() <= 260, "{tight_ctx}");
    assert!(tight_ctx.contains("DIRECT-ONLY"), "{tight_ctx}");
}

#[cfg(feature = "code")]
#[test]
fn zero_personal_or_cross_project_leakage() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, mem_db, _) = a_b_c_fixture(t.path());
    seed_memories(
        &mem_db,
        json!([
            {
                "text": "PERSONAL-SECRET: private salary note on call_b.",
                "kind": "fix",
                "scope": "personal",
                "observed_at": "2026-12-15",
                "code": ["src/a.rs", "call_b"]
            },
            {
                "text": "OTHER-PROJECT: rule from unrelated beta repo.",
                "kind": "fix",
                "scope": "other-proj",
                "observed_at": "2026-12-15",
                "code": ["src/a.rs", "call_b"]
            },
            {
                "text": "GLOBAL-RULE: shared invariant across repos.",
                "kind": "fact",
                "scope": "global",
                "observed_at": "2026-12-14",
                "tags": ["decision"],
                "code": ["src/a.rs"]
            },
            {
                "text": "ALPHA-RULE: project-scoped fix on call_b.",
                "kind": "fix",
                "scope": "alpha",
                "observed_at": "2026-12-15",
                "code": ["call_b"]
            }
        ]),
    );
    let settings = Settings {
        resident: false,
        ..Default::default()
    };
    let edit_b = pre_edit(
        &repo,
        "s-scope",
        "Edit",
        json!({
            "file_path": repo.join("src/b.rs").to_string_lossy(),
            "old_string": "    leaf_c();\n",
            "new_string": "    leaf_c(); // scope\n"
        }),
    );
    let ctx = hook_context(handle(&state, &settings, &edit_b).unwrap());
    assert!(!ctx.contains("PERSONAL-SECRET"), "{ctx}");
    assert!(!ctx.contains("OTHER-PROJECT"), "{ctx}");
    assert!(ctx.contains("ALPHA-RULE"), "{ctx}");
    assert!(ctx.contains("GLOBAL-RULE"), "{ctx}");
}

#[cfg(feature = "code")]
#[test]
fn missing_or_stale_code_graph_preserves_direct_recall() {
    let t = tempfile::tempdir().unwrap();
    let (state, repo, mem_db, code_db) = a_b_c_fixture(t.path());
    seed_memories(
        &mem_db,
        json!([
            {
                "text": "DIRECT-SURVIVES: memory anchored to src/b.rs.",
                "kind": "fix",
                "scope": "alpha",
                "observed_at": "2026-12-15",
                "code": ["src/b.rs"]
            },
            {
                "text": "INDIRECT-ONLY: memory anchored to src/a.rs.",
                "kind": "fix",
                "scope": "alpha",
                "observed_at": "2026-12-15",
                "code": ["src/a.rs"]
            }
        ]),
    );
    let settings = Settings {
        resident: false,
        ..Default::default()
    };

    // 1. Missing code.db still surfaces direct recall cleanly.
    fs::remove_file(&code_db).unwrap();
    let edit_b = pre_edit(
        &repo,
        "s-missing",
        "Edit",
        json!({
            "file_path": repo.join("src/b.rs").to_string_lossy(),
            "old_string": "    leaf_c();\n",
            "new_string": "    leaf_c(); // missing\n"
        }),
    );
    let ctx_missing = hook_context(handle(&state, &settings, &edit_b).unwrap());
    assert!(ctx_missing.contains("DIRECT-SURVIVES"), "{ctx_missing}");
    assert!(!ctx_missing.contains("INDIRECT-ONLY"), "{ctx_missing}");

    // 2. Corrupt/unavailable code.db also preserves direct recall without error.
    fs::write(&code_db, b"not a sqlite database").unwrap();
    let edit_b_corrupt = pre_edit(
        &repo,
        "s-corrupt",
        "Edit",
        json!({
            "file_path": repo.join("src/b.rs").to_string_lossy(),
            "old_string": "    leaf_c();\n",
            "new_string": "    leaf_c(); // corrupt\n"
        }),
    );
    let ctx_corrupt = hook_context(handle(&state, &settings, &edit_b_corrupt).unwrap());
    assert!(ctx_corrupt.contains("DIRECT-SURVIVES"), "{ctx_corrupt}");
    assert!(!ctx_corrupt.contains("INDIRECT-ONLY"), "{ctx_corrupt}");
}

#[test]
fn indirect_memories_feature_safe_unit_and_latency_bench() {
    let t = tempfile::tempdir().unwrap();
    let mem_db = t.path().join("memory.db");
    let mut items = Vec::new();
    for i in 0..20 {
        items.push(json!({
            "text": format!("Caller invariant #{i} for src/caller_{i}.rs"),
            "kind": if i % 2 == 0 { "fix" } else { "fact" },
            "scope": "alpha",
            "observed_at": "2026-12-15",
            "tags": ["decision"],
            "code": [format!("src/caller_{i}.rs"), format!("fn_{i}")]
        }));
    }
    items.push(json!({
        "text": "Personal note must stay hidden.",
        "kind": "fix",
        "scope": "personal",
        "observed_at": "2026-12-15",
        "code": ["src/caller_0.rs"]
    }));
    items.push(json!({
        "text": "Session handoff note must stay hidden.",
        "kind": "session",
        "scope": "alpha",
        "observed_at": "2026-12-15",
        "code": ["src/caller_0.rs"]
    }));
    seed_memories(&mem_db, Value::Array(items));

    let callers: Vec<DirectCallerRef> = (0..10)
        .map(|i| DirectCallerRef {
            path: format!("src/caller_{i}.rs"),
            name: format!("fn_{i}"),
            is_test: false,
        })
        .collect();

    // Warm up prepared statements & OS page cache, then measure p50/p95 over 50 iterations.
    let first =
        indirect_memories_for_edit(&mem_db, "alpha", "src/b.rs", &callers, &[], &[], &[]).unwrap();
    assert_eq!(first.len(), INDIRECT_MEMORY_LIMIT);
    assert!(first.iter().all(|m| {
        m["via"]
            .as_str()
            .is_some_and(|v| v.starts_with("via direct caller "))
    }));

    let mut samples_us = Vec::with_capacity(50);
    for _ in 0..50 {
        let start = Instant::now();
        let got = indirect_memories_for_edit(&mem_db, "alpha", "src/b.rs", &callers, &[], &[], &[])
            .unwrap();
        samples_us.push(start.elapsed().as_micros());
        assert_eq!(got.len(), INDIRECT_MEMORY_LIMIT);
    }
    samples_us.sort_unstable();
    let p50 = samples_us[samples_us.len() / 2];
    let p95 = samples_us[(samples_us.len() * 95) / 100];
    eprintln!(
        "impact_memory indirect_memories_for_edit (10 callers): p50={p50}us p95={p95}us, sql_queries=4 (1 has_anchors + 1 anchored_in_scope_with_anchor + 2 Hydrated::load)"
    );
    // Tight p95 budget under FOOTNOTE_RUN_BENCHES=1; generous regression guard under parallel nextest load.
    let limit_us = if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_some_and(|v| v == "1") {
        100_000
    } else {
        500_000
    };
    assert!(
        p95 < limit_us,
        "p95 latency too high: {p95}us (limit {limit_us}us)"
    );
}
