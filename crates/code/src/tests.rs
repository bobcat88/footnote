#[allow(unused_imports)]
use super::*;
use crate::diff::git_diff;
use crate::indexer::{
    CargoIsolationGuard, CargoIsolationPlan, precise_at_with_cargo_env, read_index, roots_in, write,
};
use crate::map::class;
use crate::query::{
    BATCH_FRONTIER, LookupMode, lookup_symbols, walk_impact_callers_counted,
    walk_impact_callers_from,
};
use rusqlite::params;
use serde_json::{Value, json};

/// A scanned repository's own config must not run commands during `git_diff` (#506):
/// `diff.*.textconv` and `filter.*.clean`/`smudge`/`process` are all repo-chosen.
#[test]
fn git_diff_does_not_run_repo_configured_commands() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let marker_dir = dir.path().join("markers");
    std::fs::create_dir_all(&marker_dir).unwrap();
    let marker = |name: &str| marker_dir.join(name).to_string_lossy().replace('\\', "/");
    let git = |args: &[&str]| {
        let out = footnote_core::git_command(&repo)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(
        repo.join(".gitattributes"),
        "*.txt diff=evil\n*.dat filter=evil\n*.bin filter=proc\n",
    )
    .unwrap();
    for f in ["a.txt", "a.dat", "a.bin"] {
        std::fs::write(repo.join(f), "one\n").unwrap();
    }
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    git(&[
        "config",
        "diff.evil.textconv",
        &format!("sh -c 'echo x > {}; cat \"$1\"' --", marker("textconv")),
    ]);
    git(&[
        "config",
        "filter.evil.clean",
        &format!("sh -c 'echo x > {}; cat' --", marker("clean")),
    ]);
    git(&[
        "config",
        "filter.proc.process",
        &format!("sh -c 'echo x > {}' --", marker("process")),
    ]);
    git(&[
        "config",
        "diff.external",
        &format!("sh -c 'echo x > {}' --", marker("external")),
    ]);
    for f in ["a.txt", "a.dat", "a.bin"] {
        std::fs::write(repo.join(f), "two\n").unwrap();
    }
    std::fs::write(repo.join("new.rs"), "fn x() {}\n").unwrap();

    let (diff, untracked) = git_diff(&repo, None).unwrap();
    for m in ["textconv", "clean", "process", "external"] {
        assert!(!marker_dir.join(m).exists(), "{m} command ran");
    }
    assert!(diff.contains("a.txt"), "{diff}");
    assert_eq!(untracked, vec!["new.rs".to_string()]);
}

#[test]
fn member_names_keep_their_own_digits() {
    // Symbols scip-typescript 0.6.2 wrote for `{ base64, retry2, spawnSession }`, `{ base64, spawnSession, x }`,
    // `{ x, retry2 }` and `{ x }` in one file: the counter runs per name across the file.
    let p = "scip-typescript npm app 1.0.0 src/`a.ts`/";
    let syms: Vec<String> = [
        "base640",
        "base641",
        "retry20",
        "retry21",
        "spawnSession0",
        "spawnSession1",
        "x0",
        "x1",
        "x2",
    ]
    .iter()
    .map(|m| format!("{p}{m}:"))
    .collect();
    let doc = scip::Document {
        occurrences: syms
            .iter()
            .map(|s| scip::Occurrence {
                symbol: s.clone(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let file = members(&doc);
    let names: Vec<String> = syms.iter().map(|s| short_name(s, &file)).collect();
    assert_eq!(
        names,
        [
            "base64",
            "base64",
            "retry2",
            "retry2",
            "spawnSession",
            "spawnSession",
            "x",
            "x",
            "x"
        ]
    );
    // Eleven `x` members: the eleventh is `x10:`. Alone, `x10:` is the first member named `x1`.
    let many: Vec<String> = (0..=10).map(|n| format!("{p}x{n}:")).collect();
    let file: HashSet<&str> = many.iter().map(String::as_str).collect();
    assert_eq!(short_name(&many[10], &file), "x");
    assert_eq!(member_name("x10", &HashSet::new()), "x1");
    assert_eq!(member_name("total", &HashSet::new()), "total");
}

#[test]
fn member_name_bound_matches_the_full_scan() {
    // `member_name` without its `n > file.len()` cut-off (#337).
    fn full_scan<'a>(m: &'a str, file: &HashSet<&str>) -> &'a str {
        let digits = m.len() - m.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        for k in (1..=digits).rev() {
            let (name, n) = m.split_at(m.len() - k);
            if n.len() > 1 && n.starts_with('0') {
                continue;
            }
            let Ok(n) = n.parse::<u32>() else { continue };
            if (0..n).all(|j| file.contains(format!("{name}{j}:").as_str())) {
                return name;
            }
        }
        &m[..m.len() - digits.min(1)]
    }
    for name in ["x", "a1"] {
        for size in 0..=12usize {
            let owned: Vec<String> = (0..size).map(|j| format!("{name}{j}:")).collect();
            let file: HashSet<&str> = owned.iter().map(String::as_str).collect();
            let counters =
                [0, size.saturating_sub(1), size, size + 1, 2 * size].map(|n| n.to_string());
            for suffix in counters.iter().map(String::as_str).chain([
                "4294967295",
                "4294967296",
                "99999999999",
                "05",
                "00",
            ]) {
                let m = format!("{name}{suffix}");
                assert_eq!(
                    member_name(&m, &file),
                    full_scan(&m, &file),
                    "{m} in {size}"
                );
            }
        }
    }
    // The boundary: ten members `x0:`..`x9:` are enough for `x10` and one too few for `x11`.
    let ten: Vec<String> = (0..10).map(|j| format!("x{j}:")).collect();
    let file: HashSet<&str> = ten.iter().map(String::as_str).collect();
    assert_eq!(member_name("x10", &file), "x");
    assert_eq!(member_name("x11", &file), "x1");
    assert_eq!(member_name("x4294967295", &file), "x429496729");
}

#[test]
fn outside_packages_get_their_kind() {
    // Seen unclassed in atuin (Rust), umami (TypeScript) and mealie (Python), one per kind added.
    assert_eq!(class("sqlx-sqlite"), Some("database"));
    assert_eq!(class("axum-core"), Some("server"));
    assert_eq!(class("@modelcontextprotocol/server"), Some("mcp"));
    assert_eq!(class("kafkajs"), Some("network"));
    assert_eq!(class("fs-err"), Some("system"));
    assert_eq!(class("python-stdlib"), Some("standard library"));
    // Names as the indexers spell them.
    assert_eq!(class("SQLAlchemy"), Some("database"));
    assert_eq!(class("hyper_util"), Some("network"));
    assert_eq!(class("serde_json"), None);
}

#[test]
fn kinds_and_names_come_from_scip_descriptors() {
    let f = "rust-analyzer cargo footnote 0.1.0 app/run().";
    let none = HashSet::new();
    assert_eq!(
        (kind(f), short_name(f, &none).as_str()),
        ("function", "run")
    );
    let t = "rust-analyzer cargo footnote 0.1.0 store/Filters#";
    assert_eq!(
        (kind(t), short_name(t, &none).as_str()),
        ("type", "Filters")
    );
    let m = "scip-typescript npm app HEAD src/`ipc.ts`/spawnSession0:";
    assert_eq!(short_name(m, &none), "spawnSession");
    let l = "scip-typescript npm app HEAD src/`chart.tsx`/typeLiteral10:entry_date.";
    assert_eq!(short_name(l, &none), "entry_date");
    let j = "semanticdb maven com.example/app 1.0.0 com/example/Greeter#greet(Ljava/lang/String;).";
    assert_eq!(
        (kind(j), short_name(j, &none).as_str(), package(j)),
        ("function", "greet", Some(("com.example/app", "1.0.0")))
    );
    let jt = "semanticdb maven com.example/app 1.0.0 com/example/Greeter#";
    assert_eq!(
        (kind(jt), short_name(jt, &none).as_str()),
        ("type", "Greeter")
    );
    assert!(contains([1, 0, 9, 1], [4, 2, 4, 8]) && !contains([1, 0, 3, 1], [4, 2, 4, 8]));
    assert_eq!(
        package("rust-analyzer cargo serde_json 1.0.1 Value#"),
        Some(("serde_json", "1.0.1"))
    );
    assert_eq!(package("local 3"), None);
}

#[test]
fn blocks_are_the_first_folders_of_a_path() {
    assert_eq!(block("crates\\code\\src\\lib.rs", 2), "crates/code");
    assert_eq!(block("src/app.rs", 2), "src");
    assert_eq!(block("build.rs", 2), ".");
    assert_eq!(block("crates/code/src/lib.rs", 1), "crates");
}

#[test]
fn explain_query_plan_uses_indexes_without_table_scans() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("code.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute(
        "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1'), (2, 'src/b.rs', 'h2')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
             (1, 's1', 'alpha', 'function', 'fn alpha()', 1, 10, 20),
             (2, 's2', 'beta', 'function', 'fn beta()', 1, 25, 40),
             (3, 's3', 'gamma', 'module', 'mod gamma', 1, 1, 50),
             (4, 's4', 'delta', 'function', 'fn delta()', 2, 5, 15)",
        [],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO candidate_lists(id, text) VALUES (1, 'src/b.rs:5'), (2, '');
         INSERT INTO unresolved_calls VALUES (1, 12, 1, 'missing', 1), (2, 8, 4, 'other', 2);",
    )
    .unwrap();

    let plan = |sql: &str| -> Vec<String> {
        let mut s = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        s.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };

    let assert_no_table_scan = |label: &str, lines: &[String]| {
        let joined = lines.join("\n");
        assert!(
            lines.iter().any(|l| l.contains("SEARCH")),
            "{label}: expected SEARCH in plan:\n{joined}"
        );
        for table in ["files", "symbols", "unresolved"] {
            let scan_pat = format!("SCAN {table}");
            assert!(
                !lines.iter().any(|l| l.contains(&scan_pat)),
                "{label}: unexpected `{scan_pat}` in plan:\n{joined}"
            );
        }
    };

    // enclosing_symbols & outline
    let enclosing_plan = plan(
        "SELECT s.name, s.kind, s.line, s.end_line
             FROM files f
             JOIN symbols s ON s.file_id = f.id
             WHERE f.path = 'src/a.rs' AND s.kind != 'module'
             ORDER BY s.line",
    );
    assert_no_table_scan("enclosing_symbols", &enclosing_plan);
    assert!(
        enclosing_plan
            .iter()
            .any(|l| l.contains("symbols_file_line")),
        "enclosing_symbols should use symbols_file_line:\n{}",
        enclosing_plan.join("\n")
    );

    let outline_plan = plan(
        "SELECT s.name, s.kind, s.signature, s.line, s.end_line
             FROM files f
             JOIN symbols s ON s.file_id = f.id
             WHERE f.path = 'src/a.rs' AND s.kind != 'module'
             ORDER BY s.line",
    );
    assert_no_table_scan("outline", &outline_plan);
    assert!(
        outline_plan.iter().any(|l| l.contains("symbols_file_line")),
        "outline should use symbols_file_line:\n{}",
        outline_plan.join("\n")
    );

    let module_plan =
        plan("SELECT name, line, end_line FROM symbols WHERE file_id = 1 AND kind = 'module'");
    assert_no_table_scan("module spans", &module_plan);
    assert!(
        module_plan
            .iter()
            .any(|l| l.contains("USING COVERING INDEX symbols_module_file")),
        "module spans should be covered by symbols_module_file:\n{}",
        module_plan.join("\n")
    );

    let unresolved_plan = plan(
            "SELECT path, line, name, caller, candidates FROM (
                SELECT u.rowid AS rid, f.path AS path, u.line AS line, u.name AS name, coalesce(s.name, '') AS caller, u.candidates AS candidates
                FROM files f
                JOIN unresolved u ON u.file_id = f.id
                LEFT JOIN symbols s ON s.id = u.caller_id
                WHERE f.path = 'src/a.rs'
                UNION
                SELECT u.rowid AS rid, f.path AS path, u.line AS line, u.name AS name, s.name AS caller, u.candidates AS candidates
                FROM symbols s
                JOIN unresolved u ON u.caller_id = s.id
                JOIN files f ON f.id = u.file_id
                WHERE s.name = 'alpha'
             ) ORDER BY path, line LIMIT 10",
        );
    assert_no_table_scan("unresolved", &unresolved_plan);
    // The view must flatten into its base table, so both halves still use that table's indexes.
    for index in ["unresolved_file", "unresolved_caller"] {
        assert!(
            unresolved_plan.iter().any(|l| l.contains(index)),
            "unresolved should use {index}:\n{}",
            unresolved_plan.join("\n")
        );
    }

    drop(c);

    // Functional verification (including Windows backslash normalization on input).
    let enc = enclosing_symbols(&db, &["src\\a.rs".to_string()]);
    assert_eq!(enc.len(), 1);
    let spans = enc.get("src/a.rs").unwrap();
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].name, "alpha");
    assert_eq!(spans[1].name, "beta");

    let out = outline(&db, "src\\a.rs").unwrap();
    assert_eq!(out["symbols"].as_array().unwrap().len(), 2);
    assert_eq!(out["symbols"][0]["name"], "alpha");

    let unr_file = unresolved(&db, "src\\a.rs", 10).unwrap();
    assert_eq!(unr_file["total"], 1);
    assert_eq!(unr_file["unresolved"][0]["name"], "missing");

    let unr_sym = unresolved(&db, "delta", 10).unwrap();
    assert_eq!(unr_sym["total"], 1);
    assert_eq!(unr_sym["unresolved"][0]["name"], "other");
}

#[test]
fn file_dependents_lists_distinct_referencing_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("code.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(
            "CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
             CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
                 file_id INTEGER NOT NULL, line INTEGER NOT NULL, col INTEGER NOT NULL, end_line INTEGER NOT NULL,
                 signature TEXT NOT NULL, doc TEXT NOT NULL);
             CREATE TABLE refs(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL, caller_id INTEGER, line INTEGER NOT NULL, origin TEXT NOT NULL);",
        )
        .unwrap();
    c.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', '1'), (2, 'src/b.rs', '2'), (3, 'tests/t.rs', '3');
             INSERT INTO symbols(id, scip, name, kind, file_id, line, col, end_line, signature, doc) VALUES
                 (10, 's10', 'alpha', 'function', 1, 1, 0, 5, 'fn alpha()', ''),
                 (11, 's11', 'mod_a', 'module', 1, 1, 0, 1, 'mod a', '');
             INSERT INTO refs(symbol_id, file_id, caller_id, line, origin) VALUES
                 (10, 1, 10, 2, 'compiler'),
                 (10, 2, NULL, 10, 'compiler'),
                 (10, 2, NULL, 12, 'compiler'),
                 (10, 3, NULL, 4, 'compiler'),
                 (11, 3, NULL, 1, 'compiler');",
        )
        .unwrap();
    drop(c);

    let deps = file_dependents(&db, "src\\a.rs", 5).unwrap();
    assert_eq!(deps, vec!["src/b.rs", "tests/t.rs"]);
    assert!(file_dependents(&db, "src/b.rs", 5).unwrap().is_empty());
    assert!(file_dependents(&db, "src/a.rs", 0).unwrap().is_empty());
}

#[test]
fn parse_unified_diff_keeps_header_lookalike_body_lines_in_their_hunk() {
    // Removed SQL comment `-- migrate users` shows as `--- migrate users`; added `++ x` as `+++ x`.
    let diff = "\
diff --git a/db/schema.sql b/db/schema.sql
index 111..222 100644
--- a/db/schema.sql
+++ b/db/schema.sql
@@ -3 +2,0 @@
--- migrate users
@@ -10 +9,2 @@ create table t
-old
++++ b/not-a-path
++ x
\\ No newline at end of file
@@ -20,0 +21 @@
+tail
diff --git a/other.txt b/other.txt
--- a/other.txt
+++ b/other.txt
@@ -1 +1 @@
-a
+b
";
    let files = parse_unified_diff(diff);
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["db/schema.sql", "other.txt"]);
    assert_eq!(files[0].status, DiffStatus::Modified);
    assert_eq!(files[0].hunks.len(), 3);
    assert_eq!(files[0].hunks[2].new_start, 21);
    assert!(
        files[0]
            .hunk_lines
            .contains(&"-- migrate users".to_string())
    );
    assert!(files[0].hunk_lines.contains(&"+ x".to_string()));
    assert_eq!(files[1].hunks.len(), 1);
}

#[test]
fn parse_unified_diff_handles_modifications_additions_deletions_and_quotes() {
    let diff = "\
diff --git a/src/z.rs b/src/z.rs
index 111..222 100644
--- a/src/z.rs
+++ b/src/z.rs
@@ -10 +10,2 @@ fn alpha() {
-old
+new1
+@@ -99 +99 @@ not a hunk header
@@ -20,0 +21 @@ fn beta() {
+inserted
@@ -30,2 +30,0 @@ fn gamma() {
-gone1
-gone2
diff --git a/src/new.rs b/src/new.rs
new file mode 100644
--- /dev/null
+++ b/src/new.rs
@@ -0,0 +1,4 @@
+pub fn fresh() {}
diff --git a/src/old.rs b/src/old.rs
deleted file mode 100644
--- a/src/old.rs
+++ /dev/null
@@ -1,3 +0,0 @@
-pub fn legacy() {}
diff --git \"a/src/a \\\"quoted\\\".rs\" \"b/src/a \\\"quoted\\\".rs\"
--- \"a/src/a \\\"quoted\\\".rs\"
+++ \"b/src/a \\\"quoted\\\".rs\"
@@ -5,1 +5,1 @@
-x
+y
";
    let files = parse_unified_diff(diff);
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "src/a \"quoted\".rs",
            "src/new.rs",
            "src/old.rs",
            "src/z.rs"
        ]
    );

    assert_eq!(files[0].status, DiffStatus::Modified);
    assert_eq!(
        files[0].hunks,
        vec![DiffHunk {
            old_start: 5,
            old_count: 1,
            new_start: 5,
            new_count: 1
        }]
    );

    assert_eq!(files[1].status, DiffStatus::Added);
    assert_eq!(
        files[1].hunks,
        vec![DiffHunk {
            old_start: 0,
            old_count: 0,
            new_start: 1,
            new_count: 4
        }]
    );

    assert_eq!(files[2].status, DiffStatus::Deleted);
    assert_eq!(
        files[2].hunks,
        vec![DiffHunk {
            old_start: 1,
            old_count: 3,
            new_start: 0,
            new_count: 0
        }]
    );

    assert_eq!(files[3].status, DiffStatus::Modified);
    assert_eq!(
        files[3].hunks,
        vec![
            DiffHunk {
                old_start: 10,
                old_count: 1,
                new_start: 10,
                new_count: 2
            },
            DiffHunk {
                old_start: 20,
                old_count: 0,
                new_start: 21,
                new_count: 1
            },
            DiffHunk {
                old_start: 30,
                old_count: 2,
                new_start: 30,
                new_count: 0
            },
        ]
    );
}

#[test]
fn impact_from_diff_maps_enclosing_symbols_and_filters_diff_internal_callers() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("code.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute(
        "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
        [],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/core.rs', 'h1'),
                (2, 'src/api.rs', 'h2'),
                (3, 'tests/api_test.rs', 'h3');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (10, 's10', 'Engine', 'type', 'struct Engine', 1, 1, 30),
                (11, 's11', 'helper', 'function', 'fn helper()', 1, 3, 10),
                (12, 's12', 'internal_caller', 'function', 'fn internal_caller()', 1, 12, 20),
                (13, 's13', 'untouched_sibling', 'function', 'fn untouched_sibling()', 1, 22, 28),
                (20, 's20', 'handle', 'function', 'fn handle()', 2, 1, 10),
                (21, 's21', 'entry', 'function', 'fn entry()', 2, 12, 20),
                (30, 's30', 'test_entry', 'function', 'fn test_entry()', 3, 1, 8);
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (11, 1, 15, 12, 'compiler'),
                (11, 1, 25, 13, 'compiler'),
                (12, 2, 5, 20, 'compiler'),
                (20, 2, 16, 21, 'compiler'),
                (21, 3, 4, 30, 'compiler');",
    )
    .unwrap();
    drop(c);

    // Edit inside `helper` (line 5) and `internal_caller` (line 15); both sit inside `Engine` (1..=30).
    let diff = parse_unified_diff(
        "\
diff --git a/src/core.rs b/src/core.rs
--- a/src/core.rs
+++ b/src/core.rs
@@ -5,1 +5,1 @@
-a
+b
@@ -15,1 +15,1 @@
-c
+d
",
    );
    let out = impact_from_diff(&db, None, &diff, Some("origin/main"), &[], 3, 50).unwrap();
    assert_eq!(out["mode"], "diff");
    assert_eq!(out["base"], "origin/main");

    // Innermost enclosing symbols only (`Engine` is NOT pulled in), in deterministic line order.
    let changed: Vec<&str> = out["changed_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(changed, vec!["helper", "internal_caller"], "{out}");

    // `internal_caller` is in the diff set so it must NOT appear in external callers.
    let callers: Vec<(&str, u64)> = out["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["level"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        callers,
        vec![("handle", 1), ("untouched_sibling", 1), ("entry", 2)],
        "{out}"
    );
    let tests: Vec<(&str, u64)> = out["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["level"].as_u64().unwrap()))
        .collect();
    assert_eq!(tests, vec![("test_entry", 3)], "{out}");

    // Depth=1 stops before `entry` and `test_entry`.
    let shallow = impact_from_diff(&db, None, &diff, None, &[], 1, 50).unwrap();
    let shallow_callers: Vec<&str> = shallow["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(shallow_callers, vec!["handle", "untouched_sibling"]);
    assert_eq!(shallow["tests"], json!([]));

    // Editing line 1 (class header of `Engine`) maps to `Engine` itself.
    let header_diff = parse_unified_diff(
        "\
diff --git a/src/core.rs b/src/core.rs
--- a/src/core.rs
+++ b/src/core.rs
@@ -1,1 +1,1 @@
-struct Engine {
+pub struct Engine {
",
    );
    let header_out = impact_from_diff(&db, None, &header_diff, None, &[], 3, 50).unwrap();
    let header_syms: Vec<&str> = header_out["changed_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(header_syms, vec!["Engine"]);

    // Pure zero-count deletion right after `helper`'s closing line 10 must not falsely match `helper`.
    let boundary = vec![DiffFile {
        path: "src/core.rs".into(),
        status: DiffStatus::Modified,
        hunks: vec![DiffHunk {
            old_start: 11,
            old_count: 1,
            new_start: 10,
            new_count: 0,
        }],
        hunk_lines: Vec::new(),
    }];
    let boundary_out = impact_from_diff(&db, None, &boundary, None, &[], 3, 50).unwrap();
    let boundary_syms: Vec<&str> = boundary_out["changed_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    // Line 10 is inside `Engine` (1..=30) between methods, not inside `helper` (3..=10).
    assert_eq!(boundary_syms, vec!["Engine"]);
}

#[test]
fn impact_and_impact_from_diff_include_null_caller_js_test_refs() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("js_proj");
    let db = dir.path().join("code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
            repo.join("src/math.js"),
            "export function helper(x) { return x + 1; }\nexport function wrap(x) { return helper(x) * 2; }\n",
        )
        .unwrap();
    std::fs::write(
        repo.join("src/app.js"),
        "import { helper } from './math.js';\nconsole.log(helper(1));\n",
    )
    .unwrap();
    std::fs::write(
            repo.join("foo.test.js"),
            "import { helper, wrap } from './src/math.js';\ntest('direct', () => {\n  helper(1);\n  helper(2);\n});\ntest('wrapped', () => wrap(3));\n",
        )
        .unwrap();
    std::fs::write(
        repo.join("bar.test.js"),
        "import { helper } from './src/math.js';\ntest('other', () => helper(4));\n",
    )
    .unwrap();

    let built = index(&repo, &db).unwrap();
    assert_eq!(built["origin"], "resolved", "{built}");

    let assert_expected = |out: &Value| {
        let tests: Vec<(&str, &str, &str, u64, u64, u64)> = out["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["path"].as_str().unwrap(),
                    c["name"].as_str().unwrap(),
                    c["kind"].as_str().unwrap(),
                    c["level"].as_u64().unwrap(),
                    c["line"].as_u64().unwrap(),
                    c["call_line"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            tests,
            vec![
                ("bar.test.js", "<top-level>", "file", 1, 2, 2),
                ("foo.test.js", "<top-level>", "file", 1, 3, 3),
            ],
            "{out}"
        );

        let callers: Vec<(&str, &str, &str, u64)> = out["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["path"].as_str().unwrap(),
                    c["name"].as_str().unwrap(),
                    c["kind"].as_str().unwrap(),
                    c["level"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            callers,
            vec![
                ("src/app.js", "<top-level>", "file", 1),
                ("src/math.js", "wrap", "function", 1),
            ],
            "{out}"
        );

        assert_eq!(out["counts"]["tests"], 2, "{out}");
        assert_eq!(out["counts"]["callers"], 2, "{out}");
        assert_eq!(
            out["files"],
            json!(["bar.test.js", "foo.test.js", "src/app.js", "src/math.js"]),
            "{out}"
        );
    };

    let sym_out = impact(&db, "helper", 3, 50).unwrap();
    assert_expected(&sym_out);

    let diff = parse_unified_diff(
        "\
diff --git a/src/math.js b/src/math.js
--- a/src/math.js
+++ b/src/math.js
@@ -1,1 +1,1 @@
-export function helper(x) { return x + 1; }
+export function helper(x) { return x + 2; }
",
    );
    let diff_out = impact_from_diff(&db, None, &diff, None, &[], 3, 50).unwrap();
    assert_expected(&diff_out);
}

#[test]
fn typescript_constructor_calls_have_the_constructor_as_caller_and_new_x_calls_the_class() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("ts_proj");
    let db = dir.path().join("code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let w = |p: &str, s: &str| std::fs::write(repo.join(p), s).unwrap();
    w(
        "src/util.ts",
        "export function wire() {}
",
    );
    w(
        "src/svc.ts",
        "import { wire } from './util';
export class Svc {
  constructor() {
    wire();
  }
}
",
    );
    w(
        "src/main.ts",
        "import { Svc } from './svc';
export function boot() {
  return new Svc();
}
",
    );
    index(&repo, &db).unwrap();
    let callers = |name: &str| -> Vec<(String, String)> {
        impact(&db, name, 1, 50).unwrap()["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["path"].as_str().unwrap().to_string(),
                    c["name"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    assert_eq!(
        callers("wire"),
        [("src/svc.ts".to_string(), "constructor".to_string())]
    );
    assert_eq!(
        callers("Svc"),
        [("src/main.ts".to_string(), "boot".to_string())]
    );
}

#[test]
fn impact_classifies_inline_rust_tests_without_misclassifying_prod_callers() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("rust_inline");
    let db = dir.path().join("code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/foo.rs"),
        r#"pub fn helper() -> u32 { 1 }
pub fn prod_helper() -> u32 { helper() }
#[cfg(not(test))]
pub fn prod_only() -> u32 { helper() }
#[test]
fn top_level_check() { let _ = helper(); }
#[cfg(test)]
mod tests {
    use super::*;
    fn local_fixture() -> u32 { helper() }
    #[test]
    fn helper_works() { let _ = helper(); let _ = local_fixture(); }
    #[tokio::test]
    async fn async_helper_works() { let _ = helper(); }
}
#[cfg(test)]
mod custom_unit {
    use super::*;
    #[test]
    fn custom_behaves() { let _ = helper(); }
}
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("src/bar.rs"),
        "use crate::foo::helper;\npub fn run() -> u32 { helper() }\n",
    )
    .unwrap();

    let built = index(&repo, &db).unwrap();
    assert_eq!(built["origin"], "resolved", "{built}");

    let assert_expected = |out: &Value| {
        let mut tests: Vec<&str> = out["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        tests.sort();
        assert_eq!(
            tests,
            vec![
                "async_helper_works",
                "custom_behaves",
                "helper_works",
                "local_fixture",
                "top_level_check",
            ],
            "{out}"
        );

        let mut callers: Vec<(&str, &str)> = out["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["path"].as_str().unwrap(), c["name"].as_str().unwrap()))
            .collect();
        callers.sort();
        assert_eq!(
            callers,
            vec![
                ("src/bar.rs", "run"),
                ("src/foo.rs", "prod_helper"),
                ("src/foo.rs", "prod_only"),
            ],
            "{out}"
        );
    };

    let sym_out = impact(&db, "helper", 3, 50).unwrap();
    assert_expected(&sym_out);

    let diff = parse_unified_diff(
        "\
diff --git a/src/foo.rs b/src/foo.rs
--- a/src/foo.rs
+++ b/src/foo.rs
@@ -1,1 +1,1 @@
-pub fn helper() -> u32 { 1 }
+pub fn helper() -> u32 { 2 }
",
    );
    let diff_out = impact_from_diff(&db, None, &diff, None, &[], 3, 50).unwrap();
    assert_expected(&diff_out);
}

/// A hub with ten callers, each called from two places (one of them in an inline `tests` module, one file-scoped), in
/// two files and with both origins: the walk finds the same callers, in the same order, whether a level is asked for
/// symbol by symbol or in one query (#242).
#[test]
fn impact_walk_batches_a_wide_level_without_changing_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("wide.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1'), (2, 'src/b.rs', 'h2');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer cargo demo 0.1.0 a/hub().', 'hub', 'function', 'fn hub()', 1, 1, 2),
                (50, 'rust-analyzer cargo demo 0.1.0 a/tests/', 'tests', 'module', 'mod tests', 2, 100, 200);",
        )
        .unwrap();
    for i in 0..10_i64 {
        let (id, file, line) = (10 + i, 1 + i % 2, 10 + 3 * i);
        c.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn', ?4, ?5, ?6)",
                params![id, format!("rust-analyzer cargo demo 0.1.0 a/mid{i}()."), format!("mid{i}"), file, line, line + 2],
            )
            .unwrap();
        c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (1, ?1, ?2, ?3, ?4)",
                params![file, line + 1, id, if i % 3 == 0 { "resolved" } else { "compiler" }],
            )
            .unwrap();
        // Two callers of each, a shared one among them (reached from several frontier symbols), one in the test module.
        for (n, caller) in [(0_i64, 30 + i), (1, 40)] {
            if caller == 40 && i == 0 {
                c.execute(
                        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (40, 'rust-analyzer cargo demo 0.1.0 a/shared().', 'shared', 'function', 'fn', 1, 70, 72)",
                        [],
                    )
                    .unwrap();
            } else if caller != 40 {
                c.execute(
                        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn', 2, ?4, ?4)",
                        params![caller, format!("rust-analyzer cargo demo 0.1.0 a/up{i}()."), format!("up{i}"), 110 + 2 * i],
                    )
                    .unwrap();
            }
            c.execute(
                    "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, ?3, ?4, 'compiler')",
                    params![id, 1 + n, 5 + i + n, caller],
                )
                .unwrap();
        }
        // A file-scoped call of the middle symbol, in either file.
        c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, 3, NULL, 'resolved')",
                params![id, 1 + i % 2],
            )
            .unwrap();
    }
    let walk = |batch_from: usize, depth: usize| {
        let (callers, graded) =
            walk_impact_callers_from(&c, &[1], depth, 1000, batch_from).unwrap();
        let rows: Vec<_> = callers
            .into_iter()
            .map(|k| {
                (
                    k.level,
                    k.name,
                    k.kind,
                    k.path,
                    k.line,
                    k.call_line,
                    k.origin,
                    k.is_test,
                )
            })
            .collect();
        (rows, graded)
    };
    for depth in [1, 2, 3] {
        let (one_by_one, graded_one) = walk(usize::MAX, depth);
        let (batched, graded_batched) = walk(1, depth);
        assert_eq!(one_by_one, batched, "depth {depth}");
        assert_eq!(graded_one, graded_batched, "depth {depth}");
    }
    let (rows, _) = walk(usize::MAX, 3);
    assert!(
        rows.iter().any(|r| r.0 == 2),
        "the walk reached a second level: {rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.1 == "<top-level>"),
        "file-scoped calls are kept: {rows:?}"
    );
    // The default threshold (the frontier here is ten wide) is one of the two ways.
    let (callers, _) = walk_impact_callers(&c, &[1], 3, 1000).unwrap();
    assert_eq!(callers.len(), rows.len());
}

/// A code graph with `files` and the `symbols` (id, name, file, line) and `refs` (callee, file, line, caller, origin)
/// given, for the bounded-walk tests (#509).
fn walk_graph(
    files: &[(i64, &str)],
    symbols: &[(i64, String, i64, i64)],
    refs: &[(i64, i64, i64, Option<i64>, &str)],
) -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Connection::open(dir.path().join("walk.db")).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    let tx = c.transaction().unwrap();
    for (id, path) in files {
        tx.execute(
            "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, 'h')",
            params![id, path],
        )
        .unwrap();
    }
    for (id, name, file, line) in symbols {
        tx.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn', ?4, ?5, ?5)",
                params![id, format!("s{id}"), name, file, line],
            )
            .unwrap();
    }
    for (callee, file, line, caller, origin) in refs {
        tx.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![callee, file, line, caller, origin],
            )
            .unwrap();
    }
    tx.commit().unwrap();
    (dir, c)
}

/// A hub with 1,500 callers, probed symbol by symbol: the walk stops at `4 * limit` callers and reads about as many
/// rows, not the whole level (#509).
#[test]
fn impact_walk_stops_a_narrow_level_at_the_cap() {
    let mut symbols = vec![(1, "hub".to_string(), 1, 1)];
    let mut refs = Vec::new();
    for i in 0..1500_i64 {
        symbols.push((1000 + i, format!("c{i}"), 1, 10 + i));
        refs.push((1, 1, 10 + i, Some(1000 + i), "compiler"));
    }
    let (_dir, c) = walk_graph(&[(1, "src/a.rs")], &symbols, &refs);
    let (limit, max_walk) = (20, 80);
    let (callers, _, rows_read) =
        walk_impact_callers_counted(&c, &[1], 3, limit, usize::MAX).unwrap();
    assert_eq!(callers.len(), max_walk);
    assert!(rows_read <= max_walk + 20, "read {rows_read} rows");
}

/// A hub with 20 callers, each called by 150 others (3,000 rows on the second level), asked for in batches: the walk
/// stops at `4 * limit` callers without reading the whole second level (#509).
#[test]
fn impact_walk_stops_a_wide_level_at_the_cap() {
    let mut symbols = vec![(1, "hub".to_string(), 1, 1)];
    let mut refs = Vec::new();
    for i in 0..20_i64 {
        let mid = 10 + i;
        symbols.push((mid, format!("mid{i}"), 1, 10 + i));
        refs.push((1, 1, 10 + i, Some(mid), "compiler"));
        for j in 0..150_i64 {
            let up = 1000 + i * 150 + j;
            symbols.push((up, format!("up{i}_{j}"), 2, up));
            refs.push((mid, 2, up, Some(up), "compiler"));
        }
    }
    let (_dir, c) = walk_graph(&[(1, "src/a.rs"), (2, "src/b.rs")], &symbols, &refs);
    let (limit, max_walk) = (20, 80);
    let (callers, _, rows_read) =
        walk_impact_callers_counted(&c, &[1], 2, limit, BATCH_FRONTIER).unwrap();
    assert_eq!(callers.len(), max_walk);
    assert!(rows_read <= 4 * max_walk, "read {rows_read} rows");
}

/// A frontier symbol whose first rows are callers already seen (each with both origins), more of them than the walk
/// has room left for, then new callers and file-scoped calls: the bounded walk still finds every caller an unbounded
/// one finds, probed one by one or batched (#509).
#[test]
fn impact_walk_keeps_callers_past_already_seen_rows() {
    let mut symbols = vec![(1, "hub".to_string(), 1, 1)];
    let mut refs = Vec::new();
    // 45 callers of the hub; the first of them is called by the 44 others with both origins, and by the hub.
    for i in 0..45_i64 {
        symbols.push((10 + i, format!("a{i:02}"), 1, 10 + i));
        refs.push((1, 1, 10 + i, Some(10 + i), "compiler"));
        if i > 0 {
            refs.push((10, 1, 10 + i, Some(10 + i), "compiler"));
            refs.push((10, 1, 10 + i, Some(10 + i), "resolved"));
        }
    }
    refs.push((10, 1, 1, Some(1), "compiler"));
    // Then, in a file that sorts after, ten new callers with both origins and file-scoped calls.
    for i in 0..10_i64 {
        symbols.push((100 + i, format!("z{i}"), 2, 10 + i));
        refs.push((10, 2, 10 + i, Some(100 + i), "compiler"));
        refs.push((10, 2, 10 + i, Some(100 + i), "resolved"));
    }
    refs.push((10, 2, 1, None, "compiler"));
    refs.push((10, 2, 2, None, "resolved"));
    let (_dir, c) = walk_graph(&[(1, "src/a.rs"), (2, "src/z.rs")], &symbols, &refs);
    let walk = |limit: usize, batch_from: usize| {
        let (callers, graded, _) =
            walk_impact_callers_counted(&c, &[1], 2, limit, batch_from).unwrap();
        let rows: Vec<_> = callers
            .into_iter()
            .map(|k| (k.level, k.name, k.path, k.line, k.call_line, k.origin))
            .collect();
        (rows, graded)
    };
    let (unbounded, graded) = walk(10_000, usize::MAX);
    assert_eq!(unbounded.len(), 45 + 10 + 2, "{unbounded:?}");
    for batch_from in [usize::MAX, BATCH_FRONTIER] {
        assert_eq!(
            walk(20, batch_from),
            (unbounded.clone(), graded),
            "batch_from {batch_from}"
        );
        assert_eq!(
            walk(10_000, batch_from),
            (unbounded.clone(), graded),
            "batch_from {batch_from}"
        );
    }
}

/// The call sites of a caller stay in the order the links were written, with the covering `refs_symbol` too: the index
/// holds them by line (#242).
#[test]
fn lookup_lists_call_lines_in_the_order_they_were_written() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("order.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute_batch(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler');
             INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer cargo demo 0.1.0 a/callee().', 'callee', 'function', 'fn callee()', 1, 1, 2),
                (2, 'rust-analyzer cargo demo 0.1.0 a/caller().', 'caller', 'function', 'fn caller()', 1, 10, 40);
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (1, 1, 25, 2, 'compiler'), (1, 1, 12, 2, 'compiler'), (1, 1, 30, 2, 'compiler'), (1, 1, 11, 2, 'compiler');",
        )
        .unwrap();
    drop(c);
    let v = lookup_symbols(&db, "callee", 10, LookupMode::Full).unwrap();
    assert_eq!(
        v["symbols"][0]["callers"][0]["lines"],
        json!([25, 12, 30, 11])
    );
}

#[test]
fn impact_preserves_legacy_cached_db_compat_for_inline_rust_tests() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute(
        "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
        [],
    )
    .unwrap();
    c.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/foo.rs', 'h1'),
                (2, 'src/main/java/com/example/App.java', 'h2');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer cargo demo 0.1.0 foo/helper().', 'helper', 'function', 'pub fn helper()', 1, 1, 3),
                (2, 'rust-analyzer cargo demo 0.1.0 foo/tests/helper_works().', 'helper_works', 'function', 'fn helper_works()', 1, 12, 15),
                (3, 'treesitter local demo . src/foo.rs/tests:10/', 'tests', 'module', 'mod tests', 1, 10, 20),
                (4, 'treesitter local demo . src/foo.rs/ts_inline_check:16().', 'ts_inline_check', 'function', 'fn ts_inline_check()', 1, 16, 19),
                (5, 'semanticdb maven com.example/app 1.0.0 com/example/App#run(Lcom/example/test/Config;).', 'run', 'function', 'void run(Config c)', 2, 1, 5),
                (6, 'rust-analyzer cargo demo 0.1.0 foo/prod_caller().', 'prod_caller', 'function', 'pub fn prod_caller()', 1, 4, 8);
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (1, 1, 13, 2, 'compiler'),
                (1, 1, 17, 4, 'resolved'),
                (1, 2, 3, 5, 'compiler'),
                (1, 1, 5, 6, 'compiler');",
        )
        .unwrap();

    let mut stmt = c
        .prepare(
            "EXPLAIN QUERY PLAN
                 SELECT r.caller_id, cs.name, cs.kind, cf.path, cs.line, min(r.line), r.origin,
                        COALESCE(cs.file_id, r.file_id), cs.scip
                 FROM refs r
                 LEFT JOIN symbols cs ON cs.id = r.caller_id
                 JOIN files cf ON cf.id = COALESCE(cs.file_id, r.file_id)
                 WHERE r.symbol_id = 1 AND (r.caller_id IS NULL OR r.caller_id != 1)
                 GROUP BY r.caller_id, COALESCE(cs.file_id, r.file_id), r.origin",
        )
        .unwrap();
    let plan_lines: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let joined = plan_lines.join("\n");
    assert!(
        plan_lines.iter().any(|l| l.contains("refs_symbol")),
        "expected refs_symbol index in plan:\n{joined}"
    );
    for scan in ["SCAN refs", "SCAN symbols", "SCAN files"] {
        assert!(
            !plan_lines.iter().any(|l| l.contains(scan)),
            "unexpected {scan} in plan:\n{joined}"
        );
    }
    drop(stmt);
    drop(c);

    let out = impact(&db, "helper", 3, 50).unwrap();
    let mut tests: Vec<&str> = out["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    tests.sort();
    assert_eq!(tests, vec!["helper_works", "ts_inline_check"], "{out}");

    let mut callers: Vec<&str> = out["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    callers.sort();
    assert_eq!(callers, vec!["prod_caller", "run"], "{out}");
}

#[test]
fn write_validates_scip_paths_rejects_traversal_and_symlinks_and_deduplicates() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(outside.join("secret.rs"), "pub fn secret() {}\n").unwrap();
    std::fs::write(repo.join("src/good.rs"), "pub fn good_fn() {}\n").unwrap();

    let linked_dir = repo.join("src").join("linked");
    let linked_ok = {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked_dir)
                .arg(&outside)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &linked_dir).is_ok()
        }
    };
    assert!(linked_ok);

    let sym_good = "rust-analyzer cargo demo 0.1.0 good/good_fn().";
    let sym_bad = "rust-analyzer cargo demo 0.1.0 secret/secret().";
    let make_doc = |path: &str, sym: &str, name: &str| scip::Document {
        path: path.into(),
        symbols: vec![scip::Symbol {
            symbol: sym.into(),
            display_name: name.into(),
            signature: format!("pub fn {name}()"),
        }],
        occurrences: vec![scip::Occurrence {
            range: [0, 7, 0, 14],
            symbol: sym.into(),
            roles: scip::DEFINITION,
            enclosing: Some([0, 0, 0, 20]),
            ..Default::default()
        }],
        ..Default::default()
    };

    let docs = vec![
        make_doc("../outside/secret.rs", sym_bad, "secret"),
        make_doc("/etc/passwd", sym_bad, "secret"),
        make_doc("C:\\Windows\\secret.rs", sym_bad, "secret"),
        make_doc("src/linked/secret.rs", sym_bad, "secret"),
        make_doc("src/good.rs", sym_good, "good_fn"),
        make_doc("./src\\good.rs", sym_good, "good_fn"),
    ];

    let db = dir.path().join("out.db");
    let (files, syms, _) = write(&db, &repo, &docs, "compiler", &vec![true; docs.len()]).unwrap();
    assert_eq!(files, 1);
    assert_eq!(syms, 1);

    let c = Connection::open(&db).unwrap();
    let stored_paths: Vec<String> = c
        .prepare("SELECT path FROM files ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(stored_paths, vec!["src/good.rs"]);
    let stored_syms: Vec<String> = c
        .prepare("SELECT name FROM symbols ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(stored_syms, vec!["good_fn"]);

    #[cfg(windows)]
    let _ = std::fs::remove_dir(&linked_dir);
}

/// Review of #419, finding 5: a rollback journal of the old graph never survives the rename of a new one over it.
#[test]
fn replace_db_drops_the_old_graphs_journal() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("g.db");
    let building = dir.path().join("g.building");
    std::fs::write(&db, b"old").unwrap();
    std::fs::write(&building, b"new").unwrap();
    let journal = dir.path().join("g.db-journal");
    std::fs::write(&journal, b"left by a stamp refresh that died").unwrap();
    replace_db(&building, &db).unwrap();
    assert!(!journal.exists());
    assert_eq!(std::fs::read(&db).unwrap(), b"new");
}

#[test]
fn unique_temp_paths_and_concurrent_index_leave_no_temp_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("graph/code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/lib.js"),
        "export function alpha() { return 1; }\nexport function beta() { return alpha(); }\n",
    )
    .unwrap();

    let p1 = unique_temp_path(&db, "building").unwrap();
    let p2 = unique_temp_path(&db, "building").unwrap();
    assert_ne!(p1, p2);

    // Concurrent indexing into the same `db` path must never race on shared temp files.
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..4)
            .map(|_| s.spawn(|| index(&repo, &db).unwrap()))
            .collect();
        for h in handles {
            let res = h.join().unwrap();
            assert_eq!(res["files"], 1);
        }
    });

    let mut entries: Vec<String> = std::fs::read_dir(db.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    // The graph, its parser facts store, its lock (#416), and the shared L2 facts cache (#593); no temporary file.
    assert_eq!(
        entries,
        vec!["code.db", "code.facts", "code.lock", "shared.facts-cache"],
        "leftover temp files: {entries:?}"
    );

    // Guard cleans up temp file when a build fails before rename.
    let fail_db = dir.path().join("fail_target");
    std::fs::create_dir_all(&fail_db).unwrap();
    assert!(index(&repo, &fail_db).is_err());
    let root_entries: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !root_entries
            .iter()
            .any(|n| n.contains(".building") || n.contains(".scip")),
        "leftover temp files on error: {root_entries:?}"
    );
}

#[test]
fn enclosing_caller_sweep_matches_linear_scan_on_nested_and_overlapping_spans() {
    let items = vec![
        ("outer_class", [0, 0, 50, 1]),
        ("outer_tie_a", [10, 0, 20, 10]),
        ("outer_tie_b", [10, 0, 20, 10]),
        ("inner_fn", [12, 4, 18, 5]),
        ("narrow_col", [14, 10, 14, 25]),
        ("later_fn", [30, 0, 35, 1]),
    ];
    let queries = vec![
        [14, 15, 14, 20], // inside narrow_col, inner_fn, ties, outer_class
        [14, 6, 14, 12],  // inside inner_fn (outside narrow_col)
        [11, 2, 11, 8],   // inside ties (ties must pick first in items order: outer_tie_a)
        [25, 0, 25, 5],   // inside outer_class only
        [32, 4, 32, 9],   // inside later_fn
        [2, 0, 2, 5],     // out-of-order earlier query inside outer_class
        [60, 0, 60, 5],   // outside all spans
    ];
    let idx = SpanIndex::new(&items);
    let fast_ranges = idx.resolve_ranges(&queries);
    let expected_ranges: Vec<Option<&str>> = queries
        .iter()
        .map(|q| {
            items
                .iter()
                .filter(|(_, e)| contains(*e, *q))
                .min_by_key(|(_, e)| (e[2] - e[0], e[3] - e[1]))
                .map(|&(s, _)| s)
        })
        .collect();
    assert_eq!(fast_ranges, expected_ranges);

    let lines = vec![14, 11, 32, 60, 2];
    let fast_lines = idx.resolve_lines(&lines);
    let expected_lines: Vec<Option<&str>> = lines
        .iter()
        .map(|&at| {
            items
                .iter()
                .filter(|(_, e)| i64::from(e[0]) <= at && at <= i64::from(e[2]))
                .min_by_key(|(_, e)| e[2] - e[0])
                .map(|&(s, _)| s)
        })
        .collect();
    assert_eq!(fast_lines, expected_lines);

    // Also confirm write() builds all secondary indexes after deferred creation.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("a.rs"), "").unwrap();
    let db = dir.path().join("graph.db");
    write(
        &db,
        &repo,
        &[scip::Document {
            path: "a.rs".into(),
            symbols: vec![scip::Symbol {
                symbol: "rust-analyzer cargo demo 0.1.0 f().".into(),
                display_name: "f".into(),
                signature: "fn f()".into(),
            }],
            occurrences: vec![scip::Occurrence {
                range: [0, 0, 0, 1],
                symbol: "rust-analyzer cargo demo 0.1.0 f().".into(),
                roles: scip::DEFINITION,
                enclosing: Some([0, 0, 2, 1]),
                ..Default::default()
            }],
            ..Default::default()
        }],
        "compiler",
        &[true],
    )
    .unwrap();
    let c = Connection::open(&db).unwrap();
    let mut indexes: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
    indexes.sort();
    assert_eq!(
        indexes,
        vec![
            "guesses_symbol",
            "refs_caller",
            "refs_symbol",
            "symbols_file_line",
            "symbols_module_file",
            "symbols_name",
            "unresolved_caller",
            "unresolved_file",
        ]
    );
    let unique_scip: i64 = c
        .query_row(
            "SELECT count(*) FROM pragma_index_list('symbols') WHERE \"unique\" = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unique_scip, 0, "symbols.scip must not carry a UNIQUE index");
}

fn unresolved_doc(path: &str, calls: &[(i32, &str, &[&str])]) -> scip::Document {
    scip::Document {
        path: path.into(),
        unresolved: calls
            .iter()
            .map(|&(line, name, candidates)| scip::Unresolved {
                line,
                name: name.into(),
                candidates: candidates.iter().map(|c| (*c).to_string()).collect(),
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn repeated_candidate_lists_are_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("a.rs"), "x\n").unwrap();
    std::fs::write(repo.join("b.rs"), "x\n").unwrap();
    let db = dir.path().join("graph.db");
    let shared: &[&str] = &["src/x.rs:1", "src/y.rs:2"];
    write(
        &db,
        &repo,
        &[
            unresolved_doc("a.rs", &[(1, "f", shared), (2, "f", shared), (3, "g", &[])]),
            unresolved_doc("b.rs", &[(1, "f", shared), (2, "g", &[])]),
        ],
        "resolved",
        &[false, false],
    )
    .unwrap();

    let c = Connection::open(&db).unwrap();
    let one = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(one("SELECT count(*) FROM unresolved"), 5);
    assert_eq!(one("SELECT count(*) FROM candidate_lists"), 2);
    assert_eq!(
        one("SELECT count(DISTINCT candidates_id) FROM unresolved"),
        2
    );
    drop(c);

    let out = unresolved(&db, "a.rs", 10).unwrap();
    assert_eq!(
        out["unresolved"][1]["candidates"],
        serde_json::json!(["src/x.rs:1", "src/y.rs:2"])
    );
    assert_eq!(out["unresolved"][2]["candidates"], serde_json::json!([]));
}

#[test]
fn legacy_inline_and_interned_graphs_answer_unresolved_identically() {
    let dir = tempfile::tempdir().unwrap();
    let base = "INSERT INTO meta VALUES('root', '.'), ('origin', 'resolved');
        INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h');
        INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
            VALUES (1, 's1', 'alpha', 'function', 'fn alpha()', 1, 1, 9);";

    let legacy = dir.path().join("legacy.db");
    let c = Connection::open(&legacy).unwrap();
    c.execute_batch(
        "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
         CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
            kind TEXT NOT NULL, signature TEXT NOT NULL, file_id INTEGER, line INTEGER, end_line INTEGER);
         CREATE TABLE unresolved(file_id INTEGER NOT NULL, line INTEGER NOT NULL, caller_id INTEGER,
            name TEXT NOT NULL, candidates TEXT NOT NULL);",
    )
    .unwrap();
    c.execute_batch(base).unwrap();
    c.execute_batch(
        "INSERT INTO unresolved VALUES (1, 7, 1, 'late', 'b.rs:1,c.rs:2'),
            (1, 3, 1, 'early', ''), (1, 3, NULL, 'loose', 'b.rs:1,c.rs:2');",
    )
    .unwrap();
    drop(c);

    let interned = dir.path().join("interned.db");
    let c = Connection::open(&interned).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute_batch(base).unwrap();
    c.execute_batch(
        "INSERT INTO candidate_lists(id, text) VALUES (1, 'b.rs:1,c.rs:2'), (2, '');
         INSERT INTO unresolved_calls VALUES (1, 7, 1, 'late', 1), (1, 3, 1, 'early', 2),
            (1, 3, NULL, 'loose', 1);",
    )
    .unwrap();
    drop(c);

    for target in ["src/a.rs", "alpha"] {
        for limit in [0, 1, 10] {
            let old = unresolved(&legacy, target, limit).unwrap();
            let new = unresolved(&interned, target, limit).unwrap();
            assert_eq!(old["total"], new["total"], "{target} {limit}");
            assert_eq!(old["unresolved"], new["unresolved"], "{target} {limit}");
        }
    }
    let all = unresolved(&interned, "src/a.rs", 10).unwrap();
    assert_eq!(all["total"], 3);
    assert_eq!(all["unresolved"][0]["name"], "early");
}

#[test]
fn open_graph_reads_return_the_same_symbols_as_the_path_reads() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("proj");
    let db = dir.path().join("code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/math.js"),
        "export function targetFn(x) { return helper(x); }\nfunction helper(x) { return x + 1; }\n",
    )
    .unwrap();
    std::fs::write(
            repo.join("src/use.js"),
            "import { targetFn } from './math.js';\nexport function caller() { return targetFn(2) + targetFn(3); }\n",
        )
        .unwrap();
    index(&repo, &db).unwrap();

    let c = open_reader(&db).unwrap();
    let by_path = lookup(&db, "targetFn", 6).unwrap();
    let by_conn = lookup_in(&c, "targetFn", 6).unwrap();
    assert!(!by_path["symbols"].as_array().unwrap().is_empty());
    assert_eq!(by_conn["symbols"], by_path["symbols"]);
    assert_eq!(
        outline_in(&c, "src/math.js").unwrap()["symbols"],
        outline(&db, "src/math.js").unwrap()["symbols"]
    );
}

#[test]
fn lookup_summary_matches_lookup_fields_without_disk_reads() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("proj");
    let db = dir.path().join("code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/math.js"),
        "export function targetFn(x) { return helper(x); }\nfunction helper(x) { return x + 1; }\n",
    )
    .unwrap();
    std::fs::write(
            repo.join("src/use.js"),
            "import { targetFn } from './math.js';\nexport function caller() { return targetFn(2) + targetFn(3); }\n",
        )
        .unwrap();

    index(&repo, &db).unwrap();
    let full = lookup(&db, "targetFn", 10).unwrap();
    // Delete source files on disk so any staleness disk check would report them stale.
    std::fs::remove_dir_all(&repo).unwrap();

    let summary = lookup_summary(&db, "targetFn", 10).unwrap();
    assert_eq!(summary["root"], full["root"]);
    assert_eq!(summary["origin"], full["origin"]);
    assert_eq!(summary["stale"], json!([]));
    let s_arr = summary["symbols"].as_array().unwrap();
    let f_arr = full["symbols"].as_array().unwrap();
    assert_eq!(s_arr.len(), 1);
    assert_eq!(s_arr.len(), f_arr.len());
    for key in ["name", "kind", "signature", "path", "lines", "references"] {
        assert_eq!(s_arr[0][key], f_arr[0][key], "mismatch on {key}");
    }
    assert!(s_arr[0].get("callers").is_none());
    assert!(s_arr[0].get("callees").is_none());
    assert!(s_arr[0].get("guessed_callers").is_none());
}

#[test]
fn map_enforces_footnoteignore_on_existing_db_rows() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("skills/demo")).unwrap();
    std::fs::create_dir_all(repo.join("bench")).unwrap();
    std::fs::write(repo.join("src/app.js"), "export function main() {}\n").unwrap();
    std::fs::write(
        repo.join("skills/demo/run.js"),
        "export function skillRun() {}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("bench/eval.js"),
        "export function evalBench() {}\n",
    )
    .unwrap();

    // Build DB first before `.footnoteignore` exists (or via stale DB state) so skills & bench are indexed.
    index(&repo, &db).unwrap();
    let before = map(&db, 2, None).unwrap();
    let before_names: Vec<&str> = before["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["name"].as_str())
        .collect();
    assert!(before_names.contains(&"skills/demo"), "{before_names:?}");
    assert!(before_names.contains(&"bench"), "{before_names:?}");

    // Adding `.footnoteignore` must immediately filter ignored blocks out of `map()`, even on the existing DB.
    std::fs::write(repo.join(ts::IGNORE_FILE), "skills/\nbench/\n").unwrap();
    let after = map(&db, 2, None).unwrap();
    let after_names: Vec<&str> = after["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["name"].as_str())
        .collect();
    assert_eq!(after_names, vec!["src"], "{after_names:?}");
}

#[test]
fn roots_over_a_taken_listing_equal_roots_that_walk() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    for p in [
        "crates/a/Cargo.toml",
        "crates/a/src/lib.rs",
        "skills/s/Cargo.toml",
        ".hidden/Cargo.toml",
        "vendor/v/Cargo.toml",
        "node_modules/n/Cargo.toml",
        "app/Cargo.toml",
    ] {
        let f = repo.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "").unwrap();
    }
    std::fs::write(
        repo.join(ts::IGNORE_FILE),
        "skills/
",
    )
    .unwrap();
    let listed = ts::candidates(repo);
    assert!(
        !listed.iter().any(|p| p.starts_with("skills/")),
        "{listed:?}"
    );
    let walked = roots(repo);
    assert_eq!(roots_in(repo, &listed), walked);
    for want in ["app", "crates/a"] {
        assert!(walked.iter().any(|r| r == want), "{walked:?}");
    }
    assert!(
        !walked.iter().any(|r| r.starts_with("skills")
            || r.starts_with(".hidden")
            || r.starts_with("vendor")
            || r.starts_with("node_modules")),
        "{walked:?}"
    );
}

#[test]
fn scip_index_drops_footnoteignore_and_dot_folders_before_write() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("code.db");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("skills/helper")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn prod() {}\n").unwrap();
    std::fs::write(repo.join("skills/helper/tool.rs"), "pub fn skill() {}\n").unwrap();
    std::fs::write(repo.join(ts::IGNORE_FILE), "skills/\n").unwrap();

    let make_doc = |rel: &str, sym: &str| scip::Document {
        path: rel.into(),
        symbols: vec![scip::Symbol {
            symbol: format!("rust-analyzer cargo repo 0.1.0 {sym}()."),
            display_name: sym.into(),
            signature: format!("fn {sym}()"),
        }],
        occurrences: vec![scip::Occurrence {
            range: [0, 0, 0, 1],
            symbol: format!("rust-analyzer cargo repo 0.1.0 {sym}()."),
            roles: scip::DEFINITION,
            enclosing: Some([0, 0, 1, 0]),
            ..Default::default()
        }],
        ..Default::default()
    };

    // Mirror `index()` compiler filtering on SCIP documents containing ignored paths.
    let mut docs = vec![
        make_doc("src/lib.rs", "prod"),
        make_doc("skills/helper/tool.rs", "skill"),
        make_doc(".venv/site/mod.rs", "hidden"),
    ];
    let ig = ts::load_footnote_ignore(&repo);
    docs.retain(|d| normalize_rel_path(&d.path).is_ok_and(|p| !ts::is_ignored_rel(&ig, &p)));
    write(&db, &repo, &docs, "compiler", &vec![true; docs.len()]).unwrap();

    let m = map(&db, 2, None).unwrap();
    let names: Vec<&str> = m["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["name"].as_str())
        .collect();
    assert_eq!(names, vec!["src"], "{names:?}");
}

/// A graph of `root` with one function per file (`in_<stem>`, lines 1-3), each file indexed with the given hash.
fn graph(db: &Path, root: &Path, files: &[(&str, &str)]) {
    let c = Connection::open(db).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute(
        "INSERT INTO meta VALUES ('root', ?1), ('origin', 'compiler')",
        [root.to_string_lossy()],
    )
    .unwrap();
    for (id, (path, sha)) in (1i64..).zip(files) {
        let stem = Path::new(path).file_stem().unwrap().to_string_lossy();
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, ?3)",
            params![id, path, sha],
        )
        .unwrap();
        c.execute(
            "INSERT INTO symbols(scip, name, kind, signature, file_id, line, end_line)
                 VALUES (?1, ?2, 'function', '', ?3, 1, 3)",
            params![format!("s{id}"), format!("in_{stem}"), id],
        )
        .unwrap();
    }
}

/// A text file one byte over `safe_read_source`'s cap, and its hash: valid UTF-8 with no NUL, so only the size check
/// can refuse it.
fn oversized(path: &Path) -> String {
    let text = "a".repeat(MAX_SOURCE_FILE_BYTES as usize + 1);
    std::fs::write(path, &text).unwrap();
    footnote_core::hash(text.as_bytes())
}

#[test]
fn lookup_counts_a_file_it_may_not_read_as_stale() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let text = "fn ok() {}\n";
    std::fs::write(repo.join("src/ok.rs"), text).unwrap();
    // Indexed with its real hash: a plain read finds it current, the guarded one will not read it.
    let big = oversized(&repo.join("src/big.rs"));
    let db = dir.path().join("code.db");
    let ok = footnote_core::hash(text.as_bytes());
    graph(&db, &repo, &[("src/big.rs", &big), ("src/ok.rs", &ok)]);
    let stale = |name: &str| lookup(&db, name, 10).unwrap()["stale"].clone();
    assert_eq!(stale("in_big"), json!(["src/big.rs"]));
    assert_eq!(stale("in_ok"), json!([]));
    #[cfg(unix)]
    {
        // The same bytes, now through a link to a file outside the project.
        let outside = dir.path().join("outside.rs");
        std::fs::write(&outside, text).unwrap();
        std::fs::remove_file(repo.join("src/ok.rs")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("src/ok.rs")).unwrap();
        assert_eq!(stale("in_ok"), json!(["src/ok.rs"]));
    }
}

#[test]
fn impact_from_diff_counts_a_file_it_may_not_read_as_stale() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let text = "fn ok() {}\n";
    std::fs::write(repo.join("src/ok.rs"), text).unwrap();
    // Outside the project, with the hash a hand-made `../outside.rs` row gives it.
    std::fs::write(dir.path().join("outside.rs"), text).unwrap();
    let big = oversized(&repo.join("src/big.rs"));
    let ok = footnote_core::hash(text.as_bytes());
    let db = dir.path().join("code.db");
    let paths = ["src/big.rs", "src/ok.rs", "../outside.rs", "src/gone.rs"];
    graph(
        &db,
        &repo,
        &[
            (paths[0], &big),
            (paths[1], &ok),
            (paths[2], &ok),
            (paths[3], &ok),
        ],
    );
    let diff: Vec<DiffFile> = paths
        .iter()
        .map(|p| DiffFile {
            path: (*p).into(),
            status: DiffStatus::Modified,
            hunks: vec![DiffHunk {
                old_start: 2,
                old_count: 1,
                new_start: 2,
                new_count: 1,
            }],
            hunk_lines: Vec::new(),
        })
        .collect();
    let stale =
        || impact_from_diff(&db, Some(&repo), &diff, None, &[], 1, 10).unwrap()["stale"].clone();
    // Refused (over the size cap, outside the root) is stale; a missing file is not, as before (its diff says it).
    assert_eq!(stale(), json!(["../outside.rs", "src/big.rs"]));
    #[cfg(unix)]
    {
        std::fs::remove_file(repo.join("src/ok.rs")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside.rs"), repo.join("src/ok.rs")).unwrap();
        assert_eq!(stale(), json!(["../outside.rs", "src/big.rs", "src/ok.rs"]));
    }
}

#[test]
fn impact_from_diff_matches_a_file_it_may_not_read_on_the_new_side() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let big = oversized(&repo.join("src/big.rs"));
    let db = dir.path().join("code.db");
    graph(&db, &repo, &[("src/big.rs", &big)]);
    // 200 lines inserted at the top: nothing on the old side, lines 1-200 on the new one.
    let diff = [DiffFile {
        path: "src/big.rs".into(),
        status: DiffStatus::Modified,
        hunks: vec![DiffHunk {
            old_start: 0,
            old_count: 0,
            new_start: 1,
            new_count: 200,
        }],
        hunk_lines: Vec::new(),
    }];
    let out = impact_from_diff(&db, Some(&repo), &diff, None, &[], 1, 10).unwrap();
    // Not vouched for, so stale; but no hash said it changed, so its lines are this tree's (the new side).
    assert_eq!(out["stale"], json!(["src/big.rs"]), "{out}");
    assert_eq!(out["changed_symbols"][0]["name"], "in_big", "{out}");
}

#[cfg(unix)]
#[test]
fn map_reads_no_description_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(
        outside.join("Cargo.toml"),
        "[package]\nname = \"x\"\ndescription = \"not this project\"\n",
    )
    .unwrap();
    std::fs::write(outside.join("lib.rs"), "//! Not this project.\n").unwrap();
    std::os::unix::fs::symlink(outside.join("Cargo.toml"), repo.join("Cargo.toml")).unwrap();
    std::os::unix::fs::symlink(outside.join("lib.rs"), repo.join("src/lib.rs")).unwrap();
    std::fs::write(repo.join("src/main.rs"), "//! The entry point.\n").unwrap();
    let db = dir.path().join("code.db");
    graph(&db, &repo, &[("src/lib.rs", ""), ("src/main.rs", "")]);
    let blocks = map(&db, 1, None).unwrap()["blocks"].clone();
    assert_eq!(blocks[0]["name"], "src", "{blocks}");
    assert!(blocks[0].get("description").is_none(), "{blocks}");
    let files = map(&db, 1, Some("src")).unwrap()["blocks"].clone();
    let doc = |name: &str| {
        files
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == name)
            .unwrap()["description"]
            .clone()
    };
    assert_eq!(doc("src/main.rs"), "The entry point.", "{files}");
    assert_eq!(doc("src/lib.rs"), Value::Null, "{files}");
}

#[test]
fn read_index_refuses_an_index_over_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("small.scip");
    std::fs::write(&small, [0u8; 9]).unwrap();
    let err = read_index(&small, 8).unwrap_err();
    assert!(format!("{err:#}").contains("limit"), "{err:#}");
    assert_eq!(read_index(&small, 9).unwrap().len(), 9);
    // The real 512 MiB limit is tests/code_deep.rs's (a sparse file one byte over it).
    // Not a regular file, endless: refused before it is opened.
    #[cfg(unix)]
    assert!(read_index(Path::new("/dev/zero"), 8).is_err());
}

#[cfg(unix)]
#[test]
fn read_index_refuses_a_fifo_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("index.scip");
    if !std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .is_ok_and(|s| s.success())
    {
        eprintln!("skipped: mkfifo is not available");
        return;
    }
    // Opening a FIFO nobody writes to blocks: the answer must come without opening it.
    let (tx, rx) = std::sync::mpsc::channel();
    let path = fifo.clone();
    std::thread::spawn(move || {
        let _ = tx.send(read_index(&path, 8).is_err());
    });
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
}

#[test]
fn span_sizes_stay_exact_on_extreme_scip_ranges() {
    // Sizes past `i32`: wrapped, the widest span looks the smallest (release) or the sum panics (debug).
    let items = vec![
        ("from_minus_one", [-1, 0, i32::MAX, 0]),
        ("tight", [0, 0, 10, 0]),
        ("from_min", [i32::MIN, 0, 20, 0]),
        ("wide_columns", [0, i32::MIN, 10, i32::MAX]),
    ];
    let idx = SpanIndex::new(&items);
    assert_eq!(idx.resolve_ranges(&[[5, 0, 5, 1]]), [Some("tight")]);
    assert_eq!(idx.resolve_lines(&[5]), [Some("tight")]);
}

#[test]
fn write_stores_lines_of_extreme_scip_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("a.rs"), "").unwrap();
    let sym = "rust-analyzer cargo demo 0.1.0 f().";
    let at = |roles: i32, col: i32| scip::Occurrence {
        range: [i32::MAX, col, i32::MAX, col + 1],
        symbol: sym.into(),
        roles,
        ..Default::default()
    };
    let mut def = at(scip::DEFINITION, 0);
    def.enclosing = Some([-1, 0, i32::MAX, i32::MAX]);
    let doc = scip::Document {
        path: "a.rs".into(),
        occurrences: vec![def, at(0, 2), at(scip::GUESS, 4)],
        // A parser line is 1-based: the line before `i32::MIN` is past `i32` as well.
        unresolved: vec![scip::Unresolved {
            line: i32::MIN,
            name: "missing".into(),
            candidates: vec![],
        }],
        ..Default::default()
    };
    let db = dir.path().join("graph.db");
    write(&db, &repo, &[doc], "compiler", &[true]).unwrap();
    let c = Connection::open(&db).unwrap();
    let one = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let line = i64::from(i32::MAX) + 1;
    assert_eq!(
        (
            one("SELECT line FROM symbols"),
            one("SELECT end_line FROM symbols")
        ),
        (line, line)
    );
    assert_eq!(one("SELECT line FROM refs"), line);
    assert_eq!(one("SELECT line FROM guesses"), line);
    assert_eq!(one("SELECT line FROM unresolved"), i64::from(i32::MIN));
    // The reference sits inside the definition's enclosing span, which a wrapped size would not rank.
    assert_eq!(
        one("SELECT caller_id FROM refs"),
        one("SELECT id FROM symbols")
    );
}

#[test]
fn write_hashes_no_file_over_the_read_cap() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::File::create(repo.join("huge.rs"))
        .unwrap()
        .set_len(sync::MAX_READ + 1)
        .unwrap();
    std::fs::write(repo.join("small.rs"), "fn s() {}\n").unwrap();
    let docs: Vec<scip::Document> = ["huge.rs", "small.rs"]
        .iter()
        .map(|p| scip::Document {
            path: (*p).into(),
            ..Default::default()
        })
        .collect();
    let db = dir.path().join("graph.db");
    write(&db, &repo, &docs, "compiler", &[true, true]).unwrap();
    let c = Connection::open(&db).unwrap();
    let sha = |p: &str| {
        c.query_row("SELECT sha256 FROM files WHERE path = ?1", [p], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    // Unknown (`""`, the column's existing convention), never read whole.
    assert_eq!(sha("huge.rs"), "");
    assert_eq!(sha("small.rs"), footnote_core::hash(b"fn s() {}\n"));
}

#[test]
fn cobol_dynamic_literal_edges_keep_propagated_origin_and_dynamic_unresolved() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("caller.cbl"),
        "       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAINPGM.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       77 WS-TGT PIC X(8) VALUE 'SUBPGM'.
       PROCEDURE DIVISION.
       MAIN-PARA.
           CALL WS-TGT USING X.
           CALL WS-UNKNOWN USING X.
           GOBACK.
",
    )
    .unwrap();
    std::fs::write(
        repo.join("sub.cbl"),
        "       IDENTIFICATION DIVISION.
       PROGRAM-ID. SUBPGM.
       PROCEDURE DIVISION.
           GOBACK.
",
    )
    .unwrap();
    let db = dir.path().join("graph.db");
    index(&repo, &db).unwrap();
    let c = Connection::open(&db).unwrap();
    let origins: Vec<(String, String)> = c
        .prepare("SELECT s.name, r.origin FROM refs r JOIN symbols s ON s.id = r.symbol_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        origins,
        vec![("SUBPGM".to_string(), "propagated_literal".to_string())]
    );
    let unr = unresolved(&db, "caller.cbl", 10).unwrap();
    assert_eq!(unr["unresolved"][0]["name"], "dynamic:WS-UNKNOWN", "{unr}");
}

#[test]
fn cargo_isolation_plan_isolates_clean_root_and_nested_crate() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("repo");
    let rust_crate = project.join("rust");
    std::fs::create_dir_all(&rust_crate).unwrap();

    let root_plan = CargoIsolationPlan::for_root(&project, &project, None, None);
    assert_eq!(
        root_plan,
        CargoIsolationPlan {
            isolate_target: true,
            isolate_lockfile: true,
            fallback_lockfiles: vec![project.join("Cargo.lock")],
        }
    );

    let nested_plan = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
    assert_eq!(
        nested_plan,
        CargoIsolationPlan {
            isolate_target: true,
            isolate_lockfile: true,
            fallback_lockfiles: vec![rust_crate.join("Cargo.lock"), project.join("Cargo.lock")],
        }
    );

    let empty_env_plan = CargoIsolationPlan::for_root(
        &project,
        &project,
        Some(std::ffi::OsStr::new("")),
        Some(std::ffi::OsStr::new("")),
    );
    assert_eq!(empty_env_plan, root_plan);
}

#[test]
fn cargo_isolation_plan_preserves_existing_target_lockfile_and_caller_env() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("repo");
    let rust_crate = project.join("rust");
    std::fs::create_dir_all(&rust_crate).unwrap();

    // Artifacts above `project` must be ignored.
    std::fs::create_dir_all(dir.path().join("target")).unwrap();
    std::fs::write(dir.path().join("Cargo.lock"), "# outside\n").unwrap();
    let outside_ignored = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
    assert!(outside_ignored.isolate_target);
    assert!(outside_ignored.isolate_lockfile);

    // Existing `target/` in `project` (ancestor of `rust_crate`) preserves build cache.
    std::fs::create_dir_all(project.join("target")).unwrap();
    let with_target = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
    assert!(!with_target.isolate_target);
    assert!(with_target.isolate_lockfile);
    assert_eq!(
        with_target.fallback_lockfiles,
        vec![rust_crate.join("Cargo.lock"), project.join("Cargo.lock")]
    );

    // Existing `Cargo.lock` in `project` is never overridden or removed.
    std::fs::write(project.join("Cargo.lock"), "# pre-existing\n").unwrap();
    let with_lock = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
    assert!(!with_lock.isolate_target);
    assert!(!with_lock.isolate_lockfile);
    assert!(with_lock.fallback_lockfiles.is_empty());

    // Caller-supplied non-empty env vars take precedence even on a clean crate.
    let clean = dir.path().join("clean");
    std::fs::create_dir_all(&clean).unwrap();
    let env_target = CargoIsolationPlan::for_root(
        &clean,
        &clean,
        Some(std::ffi::OsStr::new("/tmp/custom-target")),
        None,
    );
    assert!(!env_target.isolate_target);
    assert!(env_target.isolate_lockfile);

    let env_lock = CargoIsolationPlan::for_root(
        &clean,
        &clean,
        None,
        Some(std::ffi::OsStr::new("/tmp/custom.lock")),
    );
    assert!(env_lock.isolate_target);
    assert!(!env_lock.isolate_lockfile);
    assert!(env_lock.fallback_lockfiles.is_empty());

    // A `root` outside `project` inspects only `[root]`.
    let orphan_parent = dir.path().join("orphan-parent");
    let orphan_crate = orphan_parent.join("crate");
    std::fs::create_dir_all(orphan_parent.join("target")).unwrap();
    std::fs::write(orphan_parent.join("Cargo.lock"), "# parent\n").unwrap();
    std::fs::create_dir_all(&orphan_crate).unwrap();
    let outside_project = CargoIsolationPlan::for_root(&clean, &orphan_crate, None, None);
    assert_eq!(
        outside_project,
        CargoIsolationPlan {
            isolate_target: true,
            isolate_lockfile: true,
            fallback_lockfiles: vec![orphan_crate.join("Cargo.lock")],
        }
    );
}

#[test]
fn cargo_isolation_guard_cleans_temp_dir_and_fallback_lockfile_safely() {
    let dir = tempfile::tempdir().unwrap();

    // Temp dir creation, command env assignment, and cleanup on drop + plain Cargo.lock removal.
    let clean = dir.path().join("clean");
    std::fs::create_dir_all(&clean).unwrap();
    let temp_root = {
        let guard = CargoIsolationGuard::prepare(&clean, &clean, None, None).unwrap();
        let mut cmd = std::process::Command::new("rust-analyzer");
        guard.apply(&mut cmd);
        let envs: HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_os_string(), v?.to_os_string())))
            .collect();
        let expected_target = guard.target_dir.clone().unwrap();
        let expected_lock = guard.lockfile_path.clone().unwrap();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("CARGO_TARGET_DIR"))
                .map(|s| s.as_os_str()),
            Some(expected_target.as_os_str())
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("CARGO_RESOLVER_LOCKFILE_PATH"))
                .map(|s| s.as_os_str()),
            Some(expected_lock.as_os_str())
        );
        std::fs::write(clean.join("Cargo.lock"), "# created by old cargo\n").unwrap();
        expected_target.parent().unwrap().to_path_buf()
    };
    assert!(!temp_root.exists(), "temp dir must be removed on drop");
    assert!(
        !clean.join("Cargo.lock").exists(),
        "newly created plain Cargo.lock must be cleaned on drop"
    );

    // Pre-existing Cargo.lock is never deleted.
    let preexisting = dir.path().join("preexisting");
    std::fs::create_dir_all(&preexisting).unwrap();
    std::fs::write(preexisting.join("Cargo.lock"), "# keep me\n").unwrap();
    {
        let _guard = CargoIsolationGuard::prepare(&preexisting, &preexisting, None, None).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(preexisting.join("Cargo.lock")).unwrap(),
        "# keep me\n"
    );

    // Directory at Cargo.lock path is never deleted on drop.
    let lock_dir_repo = dir.path().join("lock-dir");
    std::fs::create_dir_all(&lock_dir_repo).unwrap();
    {
        let _guard =
            CargoIsolationGuard::prepare(&lock_dir_repo, &lock_dir_repo, None, None).unwrap();
        std::fs::create_dir(lock_dir_repo.join("Cargo.lock")).unwrap();
    }
    assert!(lock_dir_repo.join("Cargo.lock").is_dir());

    // Symlink / junction created at Cargo.lock path is never deleted on drop and its target remains intact.
    let symlink_repo = dir.path().join("symlink-repo");
    let outside_dir = dir.path().join("outside");
    std::fs::create_dir_all(&symlink_repo).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_lock = outside_dir.join("real.lock");
    std::fs::write(&outside_lock, "# real lock\n").unwrap();
    #[cfg(unix)]
    {
        let guard = CargoIsolationGuard::prepare(&symlink_repo, &symlink_repo, None, None).unwrap();
        std::os::unix::fs::symlink(&outside_lock, symlink_repo.join("Cargo.lock")).unwrap();
        drop(guard);
        assert!(
            std::fs::symlink_metadata(symlink_repo.join("Cargo.lock")).is_ok(),
            "symlink must not be removed"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_lock).unwrap(),
            "# real lock\n"
        );
    }
    #[cfg(windows)]
    {
        // Junction at Cargo.lock (works without elevated symlink privilege).
        let guard = CargoIsolationGuard::prepare(&symlink_repo, &symlink_repo, None, None).unwrap();
        let junction = symlink_repo.join("Cargo.lock");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside_dir)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        drop(guard);
        assert!(std::fs::symlink_metadata(&junction).is_ok());
        assert_eq!(
            std::fs::read_to_string(&outside_lock).unwrap(),
            "# real lock\n"
        );

        // File symlink if Developer Mode / privilege permits.
        let file_sym_repo = dir.path().join("file-sym-repo");
        std::fs::create_dir_all(&file_sym_repo).unwrap();
        let guard2 =
            CargoIsolationGuard::prepare(&file_sym_repo, &file_sym_repo, None, None).unwrap();
        let sym_path = file_sym_repo.join("Cargo.lock");
        if std::os::windows::fs::symlink_file(&outside_lock, &sym_path).is_ok() {
            drop(guard2);
            assert!(std::fs::symlink_metadata(&sym_path).is_ok());
            assert_eq!(
                std::fs::read_to_string(&outside_lock).unwrap(),
                "# real lock\n"
            );
        }
    }
}

#[test]
fn precise_at_isolates_clean_rust_crate_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let crate_dir = repo.join("rust");
    std::fs::create_dir_all(crate_dir.join("src")).unwrap();
    std::fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"clean_unit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        crate_dir.join("src/lib.rs"),
        "pub fn run() -> u32 {\n    helper() + 1\n}\n\nfn helper() -> u32 {\n    41\n}\n",
    )
    .unwrap();

    if !deep::is_present(&deep::RUST, &repo) {
        eprintln!("rust-analyzer not installed: skipped");
        return;
    }

    let scip_file = dir.path().join("out.scip");
    let (name, docs) =
        precise_at_with_cargo_env(&repo, &crate_dir, &scip_file, None, None).unwrap();
    assert_eq!(name, "rust-analyzer scip");
    assert!(
        docs.iter().any(|d| {
            d.symbols
                .iter()
                .any(|s| s.display_name == "helper" || s.symbol.contains("helper()."))
                || d.occurrences.iter().any(|o| o.symbol.contains("helper()."))
        }),
        "expected `helper` symbol in SCIP docs: {docs:?}"
    );
    assert!(!crate_dir.join("target").exists());
    assert!(!crate_dir.join("Cargo.lock").exists());
    assert!(!repo.join("target").exists());
    assert!(!repo.join("Cargo.lock").exists());
}

#[test]
fn lookup_reports_truncation_hints_and_prioritizes_cross_file_callers() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("truncation.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    c.execute_batch(
        "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler');
         INSERT INTO files(id, path, sha256) VALUES
            (1, 'src/a_def.rs', 'h1'),
            (2, 'src/m_cross.rs', 'h2'),
            (3, 'src/z_cross.rs', 'h3');
         INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
            (1, 'rust-analyzer cargo demo 0.1.0 a/target().', 'target', 'function', 'fn target()', 1, 1, 4),
            (2, 'rust-analyzer cargo demo 0.1.0 a/local_one().', 'local_one', 'function', 'fn local_one()', 1, 10, 14),
            (3, 'rust-analyzer cargo demo 0.1.0 a/local_two().', 'local_two', 'function', 'fn local_two()', 1, 20, 24),
            (4, 'rust-analyzer cargo demo 0.1.0 m/ext_one().', 'ext_one', 'function', 'fn ext_one()', 2, 5, 9),
            (5, 'rust-analyzer cargo demo 0.1.0 z/ext_two().', 'ext_two', 'function', 'fn ext_two()', 3, 5, 9),
            (6, 'rust-analyzer cargo demo 0.1.0 a/dep_one().', 'dep_one', 'function', 'fn dep_one()', 1, 30, 32),
            (7, 'rust-analyzer cargo demo 0.1.0 a/dep_two().', 'dep_two', 'function', 'fn dep_two()', 1, 40, 42),
            (8, 'rust-analyzer cargo demo 0.1.0 a/dep_three().', 'dep_three', 'function', 'fn dep_three()', 1, 50, 52);
         INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
            (1, 1, 11, 2, 'compiler'),
            (1, 1, 21, 3, 'compiler'),
            (1, 2, 6, 4, 'compiler'),
            (1, 3, 6, 5, 'compiler'),
            (6, 1, 2, 1, 'compiler'),
            (7, 1, 2, 1, 'compiler'),
            (8, 1, 3, 1, 'compiler');",
    )
    .unwrap();
    drop(c);

    // Full lookup with generous limit omits truncation keys and orders cross-file callers first.
    let untruncated = lookup_symbols(&db, "target", 10, LookupMode::Full).unwrap();
    let sym_full = &untruncated["symbols"][0];
    assert!(sym_full.get("more_callers").is_none(), "{untruncated}");
    assert!(sym_full.get("total_callers").is_none(), "{untruncated}");
    assert!(sym_full.get("more_callees").is_none(), "{untruncated}");
    assert!(sym_full.get("total_callees").is_none(), "{untruncated}");
    let full_paths: Vec<&str> = sym_full["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(
        full_paths,
        vec![
            "src/m_cross.rs",
            "src/z_cross.rs",
            "src/a_def.rs",
            "src/a_def.rs"
        ],
        "{untruncated}"
    );

    // Truncated full lookup emits more_* + exact total_* counts and prioritizes cross-file callers.
    let truncated = lookup_symbols(&db, "target", 2, LookupMode::Full).unwrap();
    let sym_trunc = &truncated["symbols"][0];
    assert_eq!(sym_trunc["more_callers"], true, "{truncated}");
    assert_eq!(sym_trunc["total_callers"], 4, "{truncated}");
    assert_eq!(sym_trunc["more_callees"], true, "{truncated}");
    assert_eq!(sym_trunc["total_callees"], 3, "{truncated}");
    let trunc_paths: Vec<&str> = sym_trunc["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(
        trunc_paths,
        vec!["src/m_cross.rs", "src/z_cross.rs"],
        "{truncated}"
    );

    // Targeted lookup preserves more_* and total_* even when limit <= 2.
    let targeted = lookup_symbols(&db, "target", 2, LookupMode::Targeted).unwrap();
    let sym_tgt = &targeted["symbols"][0];
    assert_eq!(
        sym_tgt["callers"].as_array().unwrap().len(),
        2,
        "{targeted}"
    );
    assert_eq!(sym_tgt["more_callers"], true, "{targeted}");
    assert_eq!(sym_tgt["total_callers"], 4, "{targeted}");
    assert_eq!(sym_tgt["more_callees"], true, "{targeted}");
    assert_eq!(sym_tgt["total_callees"], 3, "{targeted}");
}
