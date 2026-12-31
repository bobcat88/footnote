#![allow(clippy::wildcard_imports, unused_imports)]
use super::*;

use std::process::Command;
use std::time::Duration;

mod budget;

mod core;

mod delivery;

mod events;

mod impact_memory;

#[cfg(feature = "code")]
mod index_offer;

mod observer;

mod prose_lint;

mod tool;

/// For tests that run git under the hook's deadline: long enough to hold while other builds load the machine (#342).
pub(super) const LOADED_MACHINE_TIMEOUT: Duration = Duration::from_secs(60);

/// A repository `alpha` with `helper` (3 callers in 2 files, one a test) and `lonely` (no callers), indexed (#417).
#[cfg(feature = "code")]
pub(super) fn impact_fixture(t: &Path) -> (PathBuf, PathBuf, String) {
    let state = t.join("state");
    let repo = t.join("alpha");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();
    let mut lines = vec!["// lib", "", "pub fn helper() -> u32 {"];
    lines.extend(["    let x = 1;"; 5]);
    lines.extend([
        "    x",
        "}",
        "",
        "fn lonely() {",
        "    let y = 2;",
        "    y;",
        "}",
    ]);
    let lib = lines.join("\n") + "\n";
    fs::write(repo.join("src/lib.rs"), &lib).unwrap();
    drop(crate::app::open(&state.join("memory.db"), true).unwrap());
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
        "INSERT INTO files(id, path, sha256) VALUES (1, 'src/lib.rs', ?1), (2, 'src/api.rs', 'h2'),
           (3, 'tests/helper_test.rs', 'h3')",
        [footnote_core::hash(lib.as_bytes())],
    )
    .unwrap();
    cc.execute_batch(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
           (1, 's1', 'helper', 'function', 'pub fn helper() -> u32', 1, 3, 10),
           (2, 's2', 'lonely', 'function', 'fn lonely()', 1, 12, 15),
           (3, 's3', 'prod_a', 'function', 'pub fn prod_a()', 2, 1, 4),
           (4, 's4', 'prod_b', 'function', 'pub fn prod_b()', 2, 6, 9),
           (5, 's5', 'test_helper', 'function', 'fn test_helper()', 3, 1, 5);
         INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
           (1, 2, 2, 3, 'compiler'), (1, 2, 7, 4, 'compiler'), (1, 3, 3, 5, 'compiler');",
    )
    .unwrap();
    (state, repo, lib)
}

#[cfg(feature = "code")]
pub(super) fn pre_edit(repo: &Path, session: &str, tool: &str, input: Value) -> Value {
    json!({
        "hook_event_name": "PreToolUse",
        "session_id": session,
        "cwd": repo.to_string_lossy(),
        "tool_name": tool,
        "tool_input": input,
    })
}

#[cfg(feature = "code")]
pub(super) fn hook_context(out: Option<Value>) -> String {
    out.map(|v| {
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    })
    .unwrap_or_default()
}

#[cfg(feature = "code")]
pub(super) fn write_test_code_db(
    state: &Path,
    repo: &Path,
    origin: Option<&str>,
    files: &[&str],
    symbols: usize,
) -> PathBuf {
    let code_db = crate::app::code_db_in(state, repo).unwrap();
    fs::create_dir_all(code_db.parent().unwrap()).unwrap();
    let cc = rusqlite::Connection::open(&code_db).unwrap();
    cc.execute_batch(
        "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
         CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
             signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);",
    )
    .unwrap();
    if let Some(orig) = origin {
        cc.execute("INSERT INTO meta(key, value) VALUES ('origin', ?1)", [orig])
            .unwrap();
    }
    for (i, path) in files.iter().enumerate() {
        cc.execute(
            "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, ?3)",
            rusqlite::params![(i + 1) as i64, path, format!("sha{i}")],
        )
        .unwrap();
    }
    for i in 0..symbols {
        let file_id = ((i % files.len().max(1)) + 1) as i64;
        cc.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn f()', ?4, 1, 2)",
            rusqlite::params![(i + 1) as i64, format!("scip{i}"), format!("sym{i}"), file_id],
        )
        .unwrap();
    }
    // Module row must not inflate the non-module symbol count.
    if !files.is_empty() {
        cc.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, 'mod0', 'crate', 'module', '', 1, 1, 1)",
            rusqlite::params![(symbols + 1) as i64],
        )
        .unwrap();
    }
    code_db
}

#[cfg(all(feature = "code", feature = "library"))]
pub(super) fn write_test_doc_db(state: &Path, site: &str, version: &str, ready: bool) -> PathBuf {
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
    db
}

pub(super) fn init_git_repo(dir: &Path) {
    let hooks = dir.join(".no-hooks");
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(["init", "-q"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success());
}
