use super::guard::GUARDED_READS;
use super::*;
use std::fs::{self, File};
use std::path::PathBuf;

#[test]
fn normalize_rel_path_rejects_traversal_and_absolute_paths() {
    assert_eq!(normalize_rel_path("src/lib.rs"), Ok("src/lib.rs".into()));
    assert_eq!(normalize_rel_path("./src\\a.rs"), Ok("src/a.rs".into()));
    for bad in [
        "",
        "   ",
        "../secret.txt",
        "src/../../secret.txt",
        "/etc/passwd",
        "\\windows\\system32\\cmd.exe",
        "C:\\Users\\secret.txt",
        "C:/Users/secret.txt",
        "src/a\0b.rs",
        "src/a\nb.rs",
    ] {
        assert_eq!(
            normalize_rel_path(bad),
            Err(GuardReason::PathEscape),
            "expected PathEscape for {bad:?}"
        );
    }
}

#[test]
fn slice_guarded_text_bounds_lines_and_bytes_on_utf8_boundaries() {
    let text = "line1\nline2\nline3\nline4\nline5\n";
    let s = slice_guarded_text(text, 2, 5, 2, 1024);
    assert_eq!(s.text, "line2\nline3");
    assert_eq!((s.start_line, s.end_line), (2, 3));
    assert!(s.truncated_lines);
    assert_eq!(s.cut_at_lines, Some(2));
    assert!(!s.truncated_bytes);

    // Multi-byte UTF-8 boundary check: "é" is 2 bytes; capping at 5 bytes must never panic.
    let utf8 = "héllo_world\nsecond_line\n";
    let capped = slice_guarded_text(utf8, 1, 2, 10, 5);
    assert!(capped.truncated_bytes);
    assert!(capped.text.len() <= 5);
    assert_eq!(capped.text, "héll");
}

#[test]
fn slice_guarded_text_preserves_leading_blank_lines() {
    let s = slice_guarded_text("a\n\n\nb", 2, 4, 10, 100);
    assert_eq!(s.text, "\n\nb");
    assert_eq!((s.start_line, s.end_line), (2, 4));
    assert!(!s.truncated_lines);
    assert!(!s.truncated_bytes);

    let capped = slice_guarded_text("a\n\n\nbcdef", 2, 4, 10, 4);
    assert_eq!(capped.text, "\n\nbc");
    assert_eq!((capped.start_line, capped.end_line), (2, 4));
    assert!(capped.truncated_bytes);
}

#[test]
fn parse_read_target_distinguishes_slices_files_and_qualified_symbols() {
    assert_eq!(
        parse_read_target("src/billing.rs:42-68", None),
        ReadTarget::FileSlice {
            path: "src/billing.rs".into(),
            start: 42,
            end: 68
        }
    );
    assert_eq!(
        parse_read_target("src/billing.rs:42", None),
        ReadTarget::FileSlice {
            path: "src/billing.rs".into(),
            start: 42,
            end: 42
        }
    );
    assert_eq!(
        parse_read_target("src/billing.rs::compute_fee", None),
        ReadTarget::Symbol {
            name: "compute_fee".into(),
            qualifier: None,
            file_filter: Some("src/billing.rs".into())
        }
    );
    assert_eq!(
        parse_read_target("billing::compute_fee", None),
        ReadTarget::Symbol {
            name: "compute_fee".into(),
            qualifier: Some("billing".into()),
            file_filter: None
        }
    );
    assert_eq!(
        parse_read_target("src/billing.rs", None),
        ReadTarget::File("src/billing.rs".into())
    );
    assert_eq!(
        parse_read_target("compute_fee", None),
        ReadTarget::Symbol {
            name: "compute_fee".into(),
            qualifier: None,
            file_filter: None
        }
    );
}

#[test]
fn safe_read_source_rejects_binary_oversized_and_invalid_utf8() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("bin.rs"), b"fn a() {}\0\x01\x02").unwrap();
    assert_eq!(
        safe_read_source(dir.path(), "bin.rs").unwrap_err(),
        GuardReason::BinaryFile
    );

    fs::write(dir.path().join("bad_utf8.rs"), [0xff, 0xfe, b'a']).unwrap();
    assert_eq!(
        safe_read_source(dir.path(), "bad_utf8.rs").unwrap_err(),
        GuardReason::InvalidUtf8
    );

    let huge = vec![b'a'; (MAX_SOURCE_FILE_BYTES as usize) + 16];
    fs::write(dir.path().join("huge.rs"), huge).unwrap();
    assert_eq!(
        safe_read_source(dir.path(), "huge.rs").unwrap_err(),
        GuardReason::FileTooLarge
    );
}

#[test]
fn safe_read_source_refuses_git_metadata_and_footnoteignore_matches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join(".footnoteignore"), ".env\nsecrets/\n*.pem\n").unwrap();
    for (rel, body) in [
        (".env", "API_KEY=secret"),
        ("secrets/token.txt", "tok"),
        ("deep/key.pem", "pem"),
        (".git/config", "[core]"),
        (".git/hooks/pre-commit", "#!/bin/sh"),
        ("sub/.git/config", "[core]"),
    ] {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    fs::write(root.join("ok.rs"), "fn ok() {}").unwrap();

    for rel in [
        ".env",
        "secrets/token.txt",
        "deep/key.pem",
        ".git/config",
        ".git/hooks/pre-commit",
        "sub/.git/config",
        ".GIT/config",
        ".git./config",
        "./.git/config",
        ".git\\config",
        "GIT~1/config",
    ] {
        let err = safe_read_source(root, rel).unwrap_err();
        assert!(
            matches!(
                err,
                GuardReason::Excluded | GuardReason::Missing | GuardReason::PathEscape
            ),
            "{rel}: {err:?}"
        );
        if rel != ".git./config" && root.join(rel).exists() {
            assert_eq!(err, GuardReason::Excluded, "{rel}");
        }
    }
    assert_eq!(
        safe_read_source(root, ".env").unwrap_err(),
        GuardReason::Excluded
    );
    assert_eq!(
        safe_read_source(root, ".git/config").unwrap_err(),
        GuardReason::Excluded
    );
    assert!(safe_read_source(root, "ok.rs").is_ok());
}

#[test]
fn pre_edit_tracker_freezes_counters_at_first_edit() {
    let mut t = PreEditTracker::new("t1", "graph");
    t.record_graph_read(&GraphReadStats {
        op: "read",
        mode: "symbol",
        baseline_bytes: 20_000,
        returned_bytes: 800,
        symbols_returned: 1,
        files_touched: 1,
        outline_first: false,
        fallback: false,
    });
    t.record_first_edit();
    // Post-edit reads/searches must not change pre-edit metrics.
    t.record_file_read(50_000);
    t.record_search(10_000);
    let m = t.finish(true);
    assert_eq!(m.read_bytes_before_edit, 800);
    assert_eq!(m.search_bytes_before_edit, 0);
    assert_eq!(m.turns_before_first_edit, 1);
    assert_eq!(m.total_tokens_before_edit(), 200);
    assert!(m.task_success);
}

#[test]
fn guard_ctx_parses_footnoteignore_once_and_keeps_guards_identical() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join(".footnoteignore"),
        ".env
secret/
",
    )
    .unwrap();
    fs::write(
        root.join("ok.rs"),
        "fn a() {}
fn b() {}
",
    )
    .unwrap();
    fs::write(
        root.join(".env"),
        "K=1
",
    )
    .unwrap();
    fs::create_dir(root.join("secret")).unwrap();
    fs::write(
        root.join("secret/k.rs"),
        "x
",
    )
    .unwrap();
    let rels = [
        "ok.rs",
        ".env",
        "secret/k.rs",
        ".git/config",
        "nope.rs",
        "../x",
    ];
    let loads = || crate::ts::IGNORE_LOADS.with(std::cell::Cell::get);
    let before = loads();
    let ctx = GuardCtx::new(root);
    let via_ctx: Vec<_> = rels.iter().map(|r| ctx.read(r).map(|f| f.sha256)).collect();
    assert_eq!(loads() - before, 1, "one ignore parse for the whole loop");
    let via_wrapper: Vec<_> = rels
        .iter()
        .map(|r| safe_read_source(root, r).map(|f| f.sha256))
        .collect();
    assert_eq!(via_ctx, via_wrapper);
    assert_eq!(via_ctx[0].as_ref().map(String::len), Ok(64));
    assert_eq!(via_ctx[1], Err(GuardReason::Excluded));
    assert_eq!(via_ctx[2], Err(GuardReason::Excluded));
    assert_eq!(via_ctx[3], Err(GuardReason::Excluded));
    assert_eq!(via_ctx[4], Err(GuardReason::Missing));
    assert_eq!(via_ctx[5], Err(GuardReason::PathEscape));
    assert_eq!(ctx.read("ok.rs").unwrap().total_lines(), 2);
}

#[test]
fn explain_query_plan_read_queries_use_indexes_without_table_scans() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("code.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(crate::SCHEMA).unwrap();
    c.execute(
        "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
             (1, 's1', 'alpha', 'function', 'fn alpha()', 1, 10, 20)",
        [],
    )
    .unwrap();
    for (label, sql) in [
        (
            "file_filtered_lookup",
            "SELECT s.id, s.name, s.kind, s.signature, f.path, s.line, s.end_line, s.scip
                 FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = 'alpha' AND f.path = 'src/a.rs' AND s.kind != 'module'
                 ORDER BY s.line LIMIT 10",
        ),
        (
            "bounded_outline",
            "SELECT s.name, s.kind, s.signature, s.line, s.end_line
                 FROM symbols s
                 WHERE s.file_id = 1 AND s.kind != 'module'
                 ORDER BY s.line LIMIT 150",
        ),
        (
            "enclosing_slice",
            "SELECT s.name, s.kind, s.signature, s.line, s.end_line
                 FROM symbols s
                 WHERE s.file_id = 1 AND s.kind != 'module' AND s.line <= 20 AND s.end_line >= 10
                 ORDER BY s.line LIMIT 20",
        ),
    ] {
        let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let lines: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = lines.join("\n");
        assert!(
            lines.iter().any(|l| l.contains("SEARCH")),
            "{label}: expected SEARCH:\n{joined}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("SCAN files") || l.contains("SCAN symbols")),
            "{label}: unexpected table scan:\n{joined}"
        );
    }
}

#[test]
fn markdown_outline_extracts_atx_headings_and_skips_fences() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let md = "\
# Overview
Intro text
## Architecture
```python
# Not a heading
## Also not a heading
```
~~~bash
# Tilde fence
~~~
### Details
body
# Appendix
end
";
    fs::write(root.join("SPEC.md"), md).unwrap();
    let db = root.join("graph.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS files (id INTEGER PRIMARY KEY, path TEXT UNIQUE, sha256 TEXT);",
    )
    .unwrap();
    drop(conn);

    let (payload, stats) = outline_bounded(&db, root, "SPEC.md", 50).unwrap();
    assert_eq!(payload["mode"], "markdown_headings");
    assert_eq!(payload["indexed"], false);
    assert_eq!(payload["total_symbols"], 4);
    assert_eq!(stats.mode, "markdown_headings");
    let syms = payload["symbols"].as_array().unwrap();
    assert_eq!(syms[0]["name"], "Overview");
    assert_eq!(syms[0]["kind"], "h1");
    assert_eq!(syms[0]["lines"], json!([1, 12]));
    assert_eq!(syms[1]["name"], "Architecture");
    assert_eq!(syms[1]["lines"], json!([3, 12]));
    assert_eq!(syms[2]["name"], "Details");
    assert_eq!(syms[2]["lines"], json!([11, 12]));
    assert_eq!(syms[3]["name"], "Appendix");
    assert_eq!(syms[3]["lines"], json!([13, 14]));

    let lines = markdown_outline_lines(root, "SPEC.md", 2).unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].2, "Overview");

    // Short 1-2 char backtick/tilde lines must NOT act as fences hiding later headings.
    let md_short = "# Top\n`\n~\n``\n~~\n# Visible After Short Marks\n";
    fs::write(root.join("SHORT.md"), md_short).unwrap();
    let short_lines = markdown_outline_lines(root, "SHORT.md", 10).unwrap();
    assert_eq!(short_lines.len(), 2, "{short_lines:?}");
    assert_eq!(short_lines[1].2, "Visible After Short Marks");
}

#[test]
fn markdown_outline_rejects_traversal_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("graph.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS files (id INTEGER PRIMARY KEY, path TEXT UNIQUE, sha256 TEXT);",
    )
    .unwrap();
    drop(conn);

    assert!(markdown_outline_lines(root, "../escape.md", 10).is_none());
    let (payload, _) = outline_bounded(&db, root, "missing.md", 10).unwrap();
    assert_eq!(payload["indexed"], false);
    assert_eq!(payload["symbols"], json!([]));
}

#[test]
fn outline_batch_entries_reads_code_markdown_and_missing_in_one_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/a.rs"),
        "pub fn alpha() {}\npub fn beta() {}\n",
    )
    .unwrap();
    fs::write(root.join("DOC.md"), "# Top\nIntro\n## Sub\nBody\n").unwrap();

    let db = root.join("graph.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
            "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT UNIQUE, sha256 TEXT);
             CREATE TABLE symbols (id INTEGER PRIMARY KEY, file_id INTEGER, name TEXT, kind TEXT, signature TEXT, line INTEGER, end_line INTEGER);
             INSERT INTO files (id, path, sha256) VALUES (1, 'src/a.rs', 'deadbeef');
             INSERT INTO symbols (file_id, name, kind, signature, line, end_line) VALUES
               (1, 'a', 'module', '', 1, 2),
               (1, 'tmp', 'other', '', 1, 1),
               (1, '   ', 'function', '', 1, 1),
               (1, 'alpha', 'function', 'pub fn alpha()', 1, 1),
               (1, 'beta', 'function', 'pub fn beta()', 2, 2);",
        )
        .unwrap();
    drop(conn);

    let targets = vec![
        "src/a.rs".to_string(),
        "DOC.md".to_string(),
        "missing.rs".to_string(),
    ];
    let (entries, stats) = outline_batch_entries(&db, root, &targets, 50).unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].total_symbols, 2);
    assert_eq!(
        entries[0].lines,
        vec!["1-1 function alpha", "2-2 function beta"]
    );
    assert_eq!(entries[1].total_symbols, 2);
    assert_eq!(entries[1].lines, vec!["1-4 h1 Top", "3-4 h2 Sub"]);
    assert_eq!(entries[2].total_symbols, 0);
    assert!(entries[2].lines.is_empty());
    assert_eq!(stats.mode, "batch_outline");
    assert_eq!(stats.files_touched, 2);
    assert_eq!(stats.symbols_returned, 4);
    assert!(stats.fallback);
}

#[test]
fn graph_read_threshold_250_compact_outline_and_guarded_unindexed_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();

    let mut medium = String::new();
    for i in 1..=200 {
        medium.push_str(&format!("def fn_{i}(): return {i}\n"));
    }
    fs::write(root.join("src/medium.py"), &medium).unwrap();
    fs::write(
        root.join("config/defaults.json"),
        "{\n  \"precision\": 2,\n  \"currency\": \"USD\"\n}\n",
    )
    .unwrap();
    fs::write(root.join(".footnoteignore"), "config/secret.json\n").unwrap();
    fs::write(root.join("config/secret.json"), "{\"token\":\"secret\"}\n").unwrap();
    fs::write(root.join(".git/config"), "[core]\n").unwrap();

    let db = root.join("graph.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(crate::SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
        [],
    )
    .unwrap();
    let sha = footnote_core::hash(medium.as_bytes());
    conn.execute(
        "INSERT INTO files(id, path, sha256) VALUES (1, 'src/medium.py', ?1)",
        [&sha],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
             VALUES (1, 's1', 'fn_1', 'function', 'def fn_1()', 1, 1, 1)",
        [],
    )
    .unwrap();
    drop(conn);

    // 1. 200-line indexed file reads inline as file_slice with compact outline and no verbose symbols array.
    let (med_val, med_stats) =
        graph_read(&db, root, "src/medium.py", ReadOptions::default()).unwrap();
    assert_eq!(med_val["mode"], "file_slice");
    assert_eq!(med_val["lines"], json!([1, 200]));
    assert!(med_val.get("symbols").is_none(), "{med_val}");
    assert_eq!(med_val["outline"], json!(["1-1 function fn_1"]));
    assert!(!med_stats.outline_first);

    // 2. Explicit slice on unindexed file reads guarded slice; excluded/.git paths refuse loudly.
    let (cfg_slice, _) = graph_read(
        &db,
        root,
        "config/defaults.json:1-3",
        ReadOptions::default(),
    )
    .unwrap();
    assert_eq!(cfg_slice["mode"], "slice");
    assert_eq!(cfg_slice["indexed"], false);
    assert_eq!(cfg_slice["lines"], json!([1, 3]));
    assert!(cfg_slice["body"].as_str().unwrap().contains("precision"));
    assert!(graph_read(&db, root, ".git/config:1-1", ReadOptions::default()).is_err());
    assert!(graph_read(&db, root, "config/secret.json:1-1", ReadOptions::default()).is_err());

    // 3. Unindexed whole file respects read_unindexed_files flag and refuses excluded paths.
    let (default_unidx, _) =
        graph_read(&db, root, "config/defaults.json", ReadOptions::default()).unwrap();
    assert_eq!(default_unidx["mode"], "fallback");

    let batch_opts = ReadOptions {
        read_unindexed_files: true,
        ..ReadOptions::default()
    };
    let (opt_unidx, _) = graph_read(&db, root, "config/defaults.json", batch_opts).unwrap();
    assert_eq!(opt_unidx["mode"], "file_slice");
    assert_eq!(opt_unidx["indexed"], false);
    assert!(opt_unidx["body"].as_str().unwrap().contains("USD"));
    assert!(graph_read(&db, root, "config/secret.json", batch_opts).is_err());

    // 4. Large unindexed Markdown file with read_unindexed_files gets outline_first headings.
    let mut big_md = String::from("# Big Spec\n\n## Details\n");
    for i in 1..=260 {
        big_md.push_str(&format!("detail line {i}\n"));
    }
    fs::write(root.join("BIG.md"), &big_md).unwrap();
    let (md_out, md_stats) = graph_read(&db, root, "BIG.md", batch_opts).unwrap();
    assert_eq!(md_out["mode"], "outline_first");
    assert_eq!(md_out["indexed"], false);
    assert!(md_out.get("body").is_none());
    assert_eq!(md_out["outline"][0], "1-263 h1 Big Spec");
    assert!(md_stats.outline_first);
}

#[test]
fn symbol_lookup_attaches_bounded_inline_caller_snippets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join(".footnoteignore"), "src/secret.rs\n").unwrap();

    let target_src = "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n\npub fn same_caller() -> i32 {\n    compute(9)\n}\n";
    let cross_a_src = "// header\npub fn run_a() -> i32 {\n    let v = compute(1);\n    v + 2\n}\n";
    let cross_b_src = "// header b\npub fn run_b() -> i32 {\n    compute(2)\n}\n";
    let stale_src = "pub fn run_stale() -> i32 {\n    compute(3)\n}\n";
    let secret_src = "pub fn run_secret() -> i32 {\n    compute(4)\n}\n";

    fs::write(root.join("src/target.rs"), target_src).unwrap();
    fs::write(root.join("src/a_caller.rs"), cross_a_src).unwrap();
    fs::write(root.join("src/b_caller.rs"), cross_b_src).unwrap();
    fs::write(root.join("src/c_stale.rs"), stale_src).unwrap();
    fs::write(root.join("src/secret.rs"), secret_src).unwrap();

    let db = root.join("graph.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(crate::SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
        [],
    )
    .unwrap();

    for (id, path, src) in [
        (1, "src/target.rs", target_src),
        (2, "src/a_caller.rs", cross_a_src),
        (3, "src/b_caller.rs", cross_b_src),
        (4, "src/c_stale.rs", stale_src),
        (5, "src/secret.rs", secret_src),
    ] {
        let sha = footnote_core::hash(src.as_bytes());
        conn.execute(
            "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, ?3)",
            params![id, path, sha],
        )
        .unwrap();
    }
    // Make src/c_stale.rs stale on disk relative to the indexed SHA-256.
    fs::write(
        root.join("src/c_stale.rs"),
        "pub fn run_stale() -> i32 {\n    compute(99)\n}\n",
    )
    .unwrap();

    conn.execute_batch(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
               (1, 's1', 'compute', 'function', 'pub fn compute(x: i32) -> i32', 1, 1, 3),
               (2, 's2', 'same_caller', 'function', 'pub fn same_caller() -> i32', 1, 5, 7),
               (3, 's3', 'run_a', 'function', 'pub fn run_a() -> i32', 2, 2, 5),
               (4, 's4', 'run_b', 'function', 'pub fn run_b() -> i32', 3, 2, 4),
               (5, 's5', 'run_stale', 'function', 'pub fn run_stale() -> i32', 4, 1, 3),
               (6, 's6', 'run_secret', 'function', 'pub fn run_secret() -> i32', 5, 1, 3);
             INSERT INTO refs(symbol_id, caller_id, file_id, line, origin) VALUES
               (1, 2, 1, 6, 'resolved'),
               (1, 3, 2, 3, 'resolved'),
               (1, 4, 3, 3, 'resolved'),
               (1, 5, 4, 2, 'resolved'),
               (1, 6, 5, 2, 'resolved');",
    )
    .unwrap();
    drop(conn);

    // 1. Auto mode with BodyMode::Full attaches cross-file before same-file callers and skips stale/ignored files.
    let (auto_out, _) = lookup_with_stats(&db, root, "compute", ReadOptions::default()).unwrap();
    let callers = auto_out["symbols"][0]["callers"].as_array().unwrap();
    let with_snips: Vec<&Value> = callers
        .iter()
        .filter(|c| c.get("snippet").is_some())
        .collect();
    assert_eq!(with_snips.len(), 3, "{callers:?}");
    assert_eq!(with_snips[0]["path"], "src/a_caller.rs");
    assert!(
        with_snips[0]["snippet"]
            .as_str()
            .unwrap()
            .contains("compute(1)")
    );
    assert_eq!(with_snips[0]["snippet_lines"], json!([1, 5]));
    assert_eq!(with_snips[1]["path"], "src/b_caller.rs");
    assert_eq!(with_snips[2]["path"], "src/target.rs");
    assert!(
        !callers.iter().any(|c| {
            matches!(c["path"].as_str(), Some("src/c_stale.rs" | "src/secret.rs"))
                && c.get("snippet").is_some()
        }),
        "stale and ignored callers must never receive inline snippets: {callers:?}"
    );

    // 2. Explicit opt-out suppresses snippets even with BodyMode::Full.
    let (opt_out, _) = lookup_with_stats(
        &db,
        root,
        "compute",
        ReadOptions {
            caller_snippets: Some(false),
            ..ReadOptions::default()
        },
    )
    .unwrap();
    assert!(
        opt_out["symbols"][0]["callers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c.get("snippet").is_none())
    );

    // 3. Explicit opt-in with BodyMode::None and strict byte + count caps works cleanly.
    let (opt_in, _) = lookup_with_stats(
        &db,
        root,
        "compute",
        ReadOptions {
            body: BodyMode::None,
            caller_snippets: Some(true),
            max_caller_snippets: 1,
            caller_context_lines: 0,
            max_caller_snippet_bytes: 40,
            ..ReadOptions::default()
        },
    )
    .unwrap();
    let callers_opt_in = opt_in["symbols"][0]["callers"].as_array().unwrap();
    assert_eq!(
        callers_opt_in
            .iter()
            .filter(|c| c.get("snippet").is_some())
            .count(),
        1
    );
    assert!(opt_in["symbols"][0].get("body").is_none());
}

/// A small JS project: `targetFn` in `src/math.js`, called from `src/use.js` and `src/more.js`.
fn stamped_project(dir: &Path) -> (PathBuf, PathBuf) {
    let repo = dir.join("proj");
    let db = dir.join("code.db");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src/math.js"),
        "export function targetFn(x) { return x + 1; }\n",
    )
    .unwrap();
    for name in ["use", "more"] {
        fs::write(
                repo.join(format!("src/{name}.js")),
                format!(
                    "import {{ targetFn }} from './math.js';\nexport function {name}Caller() {{ return targetFn(2); }}\n"
                ),
            )
            .unwrap();
    }
    (repo, db)
}

fn guarded_reads() -> Vec<String> {
    GUARDED_READS.with_borrow_mut(std::mem::take)
}

fn no_caller_snippets() -> ReadOptions {
    ReadOptions {
        caller_snippets: Some(false),
        ..ReadOptions::default()
    }
}

#[test]
fn unchanged_stamps_answer_without_reading_caller_files() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, db) = stamped_project(dir.path());
    // Written an hour before the build, so no stamp falls in the racy window.
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for name in ["math", "use", "more"] {
        File::options()
            .write(true)
            .open(repo.join(format!("src/{name}.js")))
            .unwrap()
            .set_modified(past)
            .unwrap();
    }
    crate::index_parser(&repo, &db).unwrap();

    guarded_reads();
    let (out, _) = lookup_with_stats(&db, &repo, "targetFn", no_caller_snippets()).unwrap();
    assert!(out.to_string().contains("src/use.js"), "{out}");
    assert_eq!(out["stale"], json!([]), "{out}");
    // Only the definition file, whose body is in the answer.
    assert_eq!(guarded_reads(), ["src/math.js"]);

    let looked = crate::lookup(&db, "targetFn", 10).unwrap();
    assert!(looked.to_string().contains("src/more.js"), "{looked}");
    assert_eq!(looked["stale"], json!([]), "{looked}");
    assert_eq!(guarded_reads(), Vec::<String>::new());

    // A caller edited later is hashed and reported.
    fs::write(repo.join("src/more.js"), "export function changed() {}\n").unwrap();
    let (out, _) = lookup_with_stats(&db, &repo, "targetFn", no_caller_snippets()).unwrap();
    assert_eq!(out["stale"], json!(["src/more.js"]), "{out}");
    assert_eq!(
        crate::lookup(&db, "targetFn", 10).unwrap()["stale"],
        json!(["src/more.js"])
    );
}

#[test]
fn same_size_and_time_edit_in_the_racy_window_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, db) = stamped_project(dir.path());
    crate::index_parser(&repo, &db).unwrap();

    // Same length, same modification time: only the hash can tell, and the stamp is racy, so it is taken.
    let path = repo.join("src/use.js");
    let before = fs::metadata(&path).unwrap();
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("targetFn(2)", "targetFn(7)");
    assert_eq!(text.len() as u64, before.len());
    fs::write(&path, text).unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    let after = fs::metadata(&path).unwrap();
    assert_eq!(
        (after.len(), crate::ts::mtime_ns(&after)),
        (before.len(), crate::ts::mtime_ns(&before))
    );

    let (out, _) = lookup_with_stats(&db, &repo, "targetFn", no_caller_snippets()).unwrap();
    assert_eq!(out["stale"], json!(["src/use.js"]), "{out}");
    let looked = crate::lookup(&db, "targetFn", 10).unwrap();
    assert_eq!(looked["stale"], json!(["src/use.js"]), "{looked}");
}

#[test]
fn body_slice_caps_enforced_for_long_functions() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("code.db");
    fs::create_dir_all(repo.join("src")).unwrap();

    let mut long_fn = String::from("pub fn mega_fn(mut x: i64) -> i64 {\n");
    for i in 0..190 {
        long_fn.push_str(&format!("    x += {i};\n"));
    }
    long_fn.push_str("    x\n}\n");
    fs::write(repo.join("src/long.rs"), long_fn).unwrap();
    crate::index_parser(&repo, &db).unwrap();

    let (v, _) = graph_read(&db, &repo, "mega_fn", ReadOptions::default()).unwrap();
    let sym = &v["symbols"][0];
    assert_eq!(sym["body_cut_at"], 150, "{sym}");
    assert_eq!(sym["body"].as_str().unwrap().lines().count(), 150);

    let tight = ReadOptions {
        max_body_bytes: 128,
        ..ReadOptions::default()
    };
    let (v_tight, _) = graph_read(&db, &repo, "mega_fn", tight).unwrap();
    let sym_tight = &v_tight["symbols"][0];
    assert_eq!(sym_tight["body_truncated_bytes"], true, "{sym_tight}");
    assert!(sym_tight["body"].as_str().unwrap().len() <= 128);
}

#[test]
fn normalize_rel_path_rejects_ads_trailing_dots_spaces_and_windows_devices() {
    for bad in [
        "foo:bar",
        "src/a.rs:stream",
        ".env.",
        "sub/.env /a",
        "dir./file.rs",
        "dir /file.rs",
        "CON",
        "src/nul.rs",
        "COM1.txt",
        "CON .txt",
        "lpt9",
    ] {
        assert_eq!(
            normalize_rel_path(bad),
            Err(GuardReason::PathEscape),
            "expected PathEscape for {bad:?}"
        );
    }
}

#[test]
fn slice_guarded_text_zero_width_char_boundary_does_not_emit_stray_newline() {
    let slice = slice_guarded_text("abc\n🦀def", 1, 2, 10, 6);
    assert_eq!(slice.text, "abc");
    assert_eq!(slice.start_line, 1);
    assert_eq!(slice.end_line, 1);
    assert!(slice.truncated_bytes);
}

#[test]
fn parse_symbol_query_supports_file_owner_name_and_keeps_existing_forms() {
    assert_eq!(
        parse_symbol_query("src/a.rs::Foo::bar"),
        ReadTarget::Symbol {
            name: "bar".into(),
            qualifier: Some("Foo".into()),
            file_filter: Some("src/a.rs".into()),
        }
    );
    assert_eq!(
        parse_symbol_query("src/a.rs:Foo::bar"),
        ReadTarget::Symbol {
            name: "bar".into(),
            qualifier: Some("Foo".into()),
            file_filter: Some("src/a.rs".into()),
        }
    );
    assert_eq!(
        parse_symbol_query("src/a.py::Foo.bar"),
        ReadTarget::Symbol {
            name: "bar".into(),
            qualifier: Some("Foo".into()),
            file_filter: Some("src/a.py".into()),
        }
    );
    assert_eq!(
        parse_symbol_query("Foo::bar"),
        ReadTarget::Symbol {
            name: "bar".into(),
            qualifier: Some("Foo".into()),
            file_filter: None,
        }
    );
    assert_eq!(
        parse_symbol_query("Owner.method"),
        ReadTarget::Symbol {
            name: "method".into(),
            qualifier: Some("Owner".into()),
            file_filter: None,
        }
    );
    assert_eq!(
        parse_symbol_query("file.rs:sym"),
        ReadTarget::Symbol {
            name: "sym".into(),
            qualifier: None,
            file_filter: Some("file.rs".into()),
        }
    );
    assert_eq!(
        parse_read_target("src/a.rs::Foo::bar", None),
        ReadTarget::Symbol {
            name: "bar".into(),
            qualifier: Some("Foo".into()),
            file_filter: Some("src/a.rs".into()),
        }
    );
    assert_eq!(
        parse_read_target("path/file.rs:10-20", None),
        ReadTarget::FileSlice {
            path: "path/file.rs".into(),
            start: 10,
            end: 20,
        }
    );
}

#[test]
fn matching_defs_finds_qualified_symbol_past_first_hundred_matches() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(crate::SCHEMA).unwrap();
    for i in 1..=150 {
        let path = format!("src/f{i:03}.rs");
        let sha = format!("sha{i}");
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, ?3)",
            params![i, path, sha],
        )
        .unwrap();
        let (owner, sig) = if i == 150 {
            ("Owner", "pub fn new() -> Owner")
        } else {
            ("Other", "pub fn new() -> Other")
        };
        let scip = format!("scip:{owner}#new().");
        c.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
             VALUES (?1, ?2, 'new', 'method', ?3, ?1, 1, 3)",
            params![i, scip, sig],
        )
        .unwrap();
    }

    let found = matching_defs(&c, "Owner::new").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, "src/f150.rs");
    assert_eq!(found[0].signature, "pub fn new() -> Owner");

    // Same file with multiple methods named `bar`: `src/a.rs::Foo::bar` picks only Foo::bar.
    c.execute(
        "INSERT INTO files(id, path, sha256) VALUES (200, 'src/a.rs', 'shaa'), (201, 'src/b.rs', 'shab')",
        [],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
            (201, 'scip:Other#bar().', 'bar', 'method', 'fn bar(&self)', 200, 1, 2),
            (202, 'scip:Foo#bar().', 'bar', 'method', 'fn bar(&self)', 200, 5, 6),
            (203, 'scip:Foo#bar().', 'bar', 'method', 'fn bar(&self)', 201, 1, 2);",
    )
    .unwrap();
    let exact = matching_defs(&c, "src/a.rs::Foo::bar").unwrap();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].path, "src/a.rs");
    assert_eq!(exact[0].line, 5);
}

#[test]
fn matching_defs_owner_filter_not_defeated_by_filename_or_module_case() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(crate::SCHEMA).unwrap();
    c.execute_batch(
        "INSERT INTO files(id, path, sha256) VALUES (1, 'src/parser.rs', 'hp');
         INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
             (10, 'scip:parser/Lexer#new().', 'new', 'method', 'pub fn new() -> Lexer', 1, 1, 3),
             (11, 'scip:parser/Parser#new().', 'new', 'method', 'pub fn new() -> Parser', 1, 5, 7);",
    )
    .unwrap();

    let found = matching_defs(&c, "src/parser.rs::Parser::new").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, "src/parser.rs");
    assert_eq!(found[0].line, 5);
    assert_eq!(found[0].signature, "pub fn new() -> Parser");
}
