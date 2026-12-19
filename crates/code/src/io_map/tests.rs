use super::*;
use std::borrow::Cow;
use std::fs;

#[test]
fn extracts_all_five_categories_with_citations_and_directions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join(".env.example"),
        "DATABASE_URL=postgres://user:secret@localhost/db\nAPI_TOKEN=change-me\n",
    )
    .unwrap();
    fs::write(root.join("config.toml"), "endpoint = \"${WEBHOOK_URL}\"\n").unwrap();
    fs::write(
        root.join("src/server.rs"),
        r#"
use std::env;
use std::fs;

#[derive(Subcommand)]
enum Cli {
    ExportCsv,
}

#[tauri::command]
fn sync_now() {}

pub fn run() {
    let url = env::var("DATABASE_URL").unwrap();
    env::set_var("APP_MODE", "prod");
    let raw = fs::read_to_string("data/input.csv").unwrap();
    fs::write("data/output.csv", raw).unwrap();
    let timeout = settings.get("http.timeout");
    let _q = "SELECT id FROM orders JOIN customers ON orders.cid = customers.id";
    let _w = "INSERT INTO audit_log (msg) VALUES ('ok')";
    let _v = "CREATE VIEW active_orders AS SELECT * FROM orders";
    let _r = router.route("/api/orders", post(create_order));
}
"#,
    )
    .unwrap();

    let res = io_map(None, root, IoMapOptions::default()).unwrap();
    assert_eq!(res["indexed"], false);

    let names = |key: &str| -> Vec<String> {
        res[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap().to_string())
            .collect()
    };

    assert_eq!(names("files"), vec!["data/input.csv", "data/output.csv"]);
    assert_eq!(res["files"][0]["direction"], "input");
    assert_eq!(res["files"][1]["direction"], "output");
    assert!(
        res["files"][0]["evidence"][0]["cite"]
            .as_str()
            .unwrap()
            .starts_with("src/server.rs:")
    );

    let cfg = names("config");
    assert!(cfg.contains(&"config.toml".to_string()), "{res}");
    assert!(cfg.contains(&"http.timeout".to_string()), "{res}");

    let envs = names("env_vars");
    assert!(envs.contains(&"DATABASE_URL".to_string()), "{res}");
    assert!(envs.contains(&"API_TOKEN".to_string()), "{res}");
    assert!(envs.contains(&"APP_MODE".to_string()), "{res}");
    assert!(envs.contains(&"WEBHOOK_URL".to_string()), "{res}");
    // Never leak secret values from .env.example.
    assert!(!res.to_string().contains("secret"), "{res}");
    assert!(!res.to_string().contains("change-me"), "{res}");

    let tables = names("tables");
    assert!(tables.contains(&"orders".to_string()), "{res}");
    assert!(tables.contains(&"customers".to_string()), "{res}");
    assert!(tables.contains(&"audit_log".to_string()), "{res}");
    assert!(tables.contains(&"active_orders".to_string()), "{res}");

    let routes = names("routes");
    assert!(routes.contains(&"POST /api/orders".to_string()), "{res}");
    assert!(routes.contains(&"cli:export-csv".to_string()), "{res}");
    assert!(routes.contains(&"tauri:sync_now".to_string()), "{res}");
}

#[test]
fn live_dotenv_never_exposes_values_or_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join(".env"), "TOP_SECRET_KEY=super_secret_value_123\n").unwrap();
    let res = io_map(None, root, IoMapOptions::default()).unwrap();
    let serialized = res.to_string();
    assert!(!serialized.contains("super_secret_value_123"));
    assert!(!serialized.contains("TOP_SECRET_KEY"));
    assert!(
        res["config"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == ".env")
    );
}

#[test]
fn footnoteignore_hides_live_dotenv_but_unignored_stays_cited() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join(".env"), "K=v\n").unwrap();
    let cited = |res: &Value| {
        res["config"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == ".env")
    };
    fs::write(root.join(".footnoteignore"), ".env\n").unwrap();
    let res = io_map(None, root, IoMapOptions::default()).unwrap();
    assert!(!cited(&res), "{res}");
    assert_eq!(res["guards"]["path_excluded"], 1, "{res}");
    fs::write(root.join(".footnoteignore"), "other\n").unwrap();
    let res = io_map(None, root, IoMapOptions::default()).unwrap();
    assert!(cited(&res), "{res}");
}

#[test]
fn refuses_path_traversal_targets() {
    let dir = tempfile::tempdir().unwrap();
    for bad in ["../outside.rs", "/etc/passwd", "C:\\Windows\\win.ini"] {
        let err = io_map(
            None,
            dir.path(),
            IoMapOptions {
                target: Some(bad.to_string()),
                limit: 50,
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("escapes repository root"),
            "{bad}: {err}"
        );
    }
}

fn listings() -> usize {
    CANDIDATE_LISTINGS.with(std::cell::Cell::get)
}

fn narrow_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(
        root.join("src/a.rs"),
        "use std::env;
fn one() {
    env::var(\"A_VAR\").ok();
}
fn two() {
    env::var(\"B_VAR\").ok();
}
",
    )
    .unwrap();
    fs::write(
        root.join("src/b.rs"),
        "fn f() { std::env::var(\"C_VAR\").ok(); }
",
    )
    .unwrap();
    fs::write(
        root.join("tests/t.rs"),
        "fn t() { std::env::var(\"T_VAR\").ok(); }
",
    )
    .unwrap();
    dir
}

fn run_target(root: &Path, target: Option<&str>) -> Value {
    io_map(
        None,
        root,
        IoMapOptions {
            target: target.map(str::to_string),
            limit: 50,
        },
    )
    .unwrap()
}

fn env_names(res: &Value) -> Vec<String> {
    res["env_vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn file_and_range_targets_skip_the_whole_repo_listing() {
    let dir = narrow_fixture();
    let root = dir.path();
    let before = listings();
    let file = run_target(root, Some("src/a.rs"));
    assert_eq!(env_names(&file), ["A_VAR", "B_VAR"], "{file}");
    assert_eq!(file["files_total"], 1, "{file}");
    let range = run_target(root, Some("src/a.rs:3"));
    assert_eq!(env_names(&range), ["A_VAR"], "{range}");
    assert_eq!(listings(), before, "file targets must not list the repo");
}

#[test]
fn symbol_scope_selects_its_spans_without_listing_the_repo() {
    let dir = narrow_fixture();
    let scope = TargetScope::SymbolSpans {
        symbol: "one".into(),
        spans: BTreeMap::from([("src/a.rs".to_string(), vec![(2, 4)])]),
    };
    let before = listings();
    assert_eq!(select_files(None, dir.path(), &scope), ["src/a.rs"]);
    assert_eq!(listings(), before);
}

#[test]
fn prefix_and_repo_targets_still_list_and_keep_ordering() {
    let dir = narrow_fixture();
    let root = dir.path();
    let before = listings();
    let prefix = run_target(root, Some("src"));
    assert_eq!(env_names(&prefix), ["A_VAR", "B_VAR", "C_VAR"], "{prefix}");
    assert_eq!(prefix["files_total"], 2, "{prefix}");
    assert_eq!(listings(), before + 1);
    let all = run_target(root, None);
    assert_eq!(all["files_total"], 3, "{all}");
    assert_eq!(listings(), before + 2);
    // Tests and fixtures sort after source files.
    let order = select_files(None, root, &TargetScope::All);
    assert_eq!(order, ["src/a.rs", "src/b.rs", "tests/t.rs"]);
}

#[test]
fn file_target_keeps_the_ignore_guard_without_listing() {
    let dir = narrow_fixture();
    let root = dir.path();
    fs::write(
        root.join(".footnoteignore"),
        "src/b.rs
",
    )
    .unwrap();
    let before = listings();
    let res = run_target(root, Some("src/b.rs"));
    assert_eq!(res["guards"]["path_excluded"], 1, "{res}");
    assert!(env_names(&res).is_empty(), "{res}");
    assert_eq!(listings(), before);
}

#[test]
fn extracts_python_ts_and_go_patterns_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("app.py"),
        r#"
import os
db_url = os.getenv("PY_DB_URL")
@app.get("/health")
def health():
    with open("data/state.json", "r") as f:
        return f.read()
"#,
    )
    .unwrap();
    fs::write(
        root.join("api.ts"),
        r#"
const key = process.env.TS_API_KEY;
app.post("/v1/items", handler);
fetch("https://api.example.com/hook");
"#,
    )
    .unwrap();
    fs::write(
        root.join("main.go"),
        r#"
package main
func main() {
    _ = os.Getenv("GO_PORT")
    http.HandleFunc("/metrics", metricsHandler)
}
"#,
    )
    .unwrap();

    let a = io_map(None, root, IoMapOptions::default()).unwrap();
    let b = io_map(None, root, IoMapOptions::default()).unwrap();
    assert_eq!(a, b);
    let envs: Vec<&str> = a["env_vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert_eq!(envs, vec!["GO_PORT", "PY_DB_URL", "TS_API_KEY"]);
    let routes: Vec<&str> = a["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        routes,
        vec![
            "/metrics",
            "GET /health",
            "POST /v1/items",
            "https://api.example.com/hook",
        ]
    );
}

#[test]
fn sql_false_positives_in_english_comments_and_prose_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("notes.rs"),
        r#"
// SELECT something FROM comments_table
pub fn describe() -> &'static str {
    "read from disk and join the results together"
}
"#,
    )
    .unwrap();
    let res = io_map(None, root, IoMapOptions::default()).unwrap();
    assert_eq!(res["counts"]["tables"], 0, "{res}");
}

/// Runs the allocation-free fast path and the full scan side by side: same text, same block-comment state.
fn assert_strip_matches_scan(line: &str, is_py: bool, is_sql: bool, in_block: bool) {
    let (mut fast_state, mut scan_state) = (in_block, in_block);
    let fast = strip_comments(line, is_py, is_sql, &mut fast_state);
    let scan = strip_comments_scan(line, is_py, is_sql, &mut scan_state);
    assert_eq!(
        (fast.as_ref(), fast_state),
        (scan.as_str(), scan_state),
        "line={line:?} py={is_py} sql={is_sql} in_block={in_block}"
    );
}

#[test]
fn strip_comments_borrows_lines_without_openers() {
    let mut in_block = false;
    for (line, py, sql) in [
        ("let x = 1;", false, false),
        ("", false, false),
        ("SELECT a / b FROM t -- not a // opener for C", false, true),
        ("a - b / c; x = 'é' + \"ü\"", false, false),
        ("x = 1 // c-style comment is no comment in sql", false, true),
        ("print('/* not a python comment */')", true, false),
    ] {
        let got = strip_comments(line, py, sql, &mut in_block);
        let expect_borrowed = !(py && line.contains('#')
            || line.contains("/*") && !py
            || !py && !sql && line.contains("//")
            || sql && line.contains("--"));
        assert_eq!(matches!(got, Cow::Borrowed(_)), expect_borrowed, "{line:?}");
        assert!(!in_block);
    }
    // Python never opens a block comment, so a `/* */` pair stays in place.
    let mut in_block = false;
    assert_eq!(
        strip_comments("s = '/* x */' # tail", true, false, &mut in_block),
        "s = '/* x */' "
    );
}

#[test]
fn strip_comments_edge_cases_match_the_full_scan() {
    let lines = [
        "",
        "plain",
        "a // c",
        "a /* c */ b",
        "a /* open",
        "still in block */ after",
        "*/ only a closer",
        "x = '// not a comment' // real",
        "x = \"/* nor this */\" /* real */ y",
        "s = `a // b` + c",
        "-- sql comment",
        "SELECT '--' -- c",
        "a # py comment",
        "s = '#' # c",
        "s = \"a\\\"#b\" # c",
        "é // ü",
        "'é' /* ü */ ß",
        "/**/",
        "/*/ x",
        "//",
        "#",
        "--",
    ];
    for line in lines {
        for in_block in [false, true] {
            for (py, sql) in [(false, false), (false, true), (true, false)] {
                assert_strip_matches_scan(line, py, sql, in_block);
            }
        }
    }
    // Multi-line block comment carried through the fast path, as in `analyze_source_file`.
    let mut in_block = false;
    let kept: Vec<String> = ["a /* x", "y // z", "w */ b", "c"]
        .iter()
        .map(|l| strip_comments(l, false, false, &mut in_block).into_owned())
        .collect();
    assert_eq!(kept, ["a ", "", " b", "c"]);
    assert!(!in_block);
}

#[test]
fn strip_comments_matches_the_full_scan_on_this_repos_sources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (mut lines, mut borrowed) = (0usize, 0usize);
    for entry in ignore::WalkBuilder::new(&root).build().flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(
            ext,
            "rs" | "py" | "js" | "mjs" | "jsx" | "ts" | "tsx" | "sql"
        ) {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for (py, sql) in [(ext == "py", ext == "sql"), (false, false), (true, false)] {
            let (mut fast_state, mut scan_state) = (false, false);
            for line in text.lines() {
                let fast = strip_comments(line, py, sql, &mut fast_state);
                let scan = strip_comments_scan(line, py, sql, &mut scan_state);
                assert_eq!(fast.as_ref(), scan, "{}: {line:?}", path.display());
                assert_eq!(fast_state, scan_state, "{}: {line:?}", path.display());
                lines += 1;
                borrowed += usize::from(matches!(fast, Cow::Borrowed(_)));
            }
        }
    }
    assert!(lines > 10_000, "corpus too small: {lines} lines");
    assert!(
        borrowed * 2 > lines,
        "fast path rarely taken: {borrowed}/{lines}"
    );
}

#[test]
fn prefilters_keep_every_marker_and_case_insensitive_sql() {
    // Each line carries one marker of a prefiltered extractor; dropping a marker from its filter loses the hit.
    let res = |path: &str, text: &str| {
        let mut c = Collector::default();
        analyze_source_file(text, path, None, &mut c);
        let mut out: Vec<String> = Vec::new();
        for (cat, m) in [
            ("files", &c.files),
            ("config", &c.config),
            ("env", &c.env_vars),
            ("tables", &c.tables),
            ("routes", &c.routes),
        ] {
            out.extend(m.keys().map(|k| format!("{cat}:{k}")));
        }
        out
    };
    let rust = res(
        "a.rs",
        "let a = option_env!(\"OPT_ENV\"); let b = fs::read(\"data/in.bin\");
             let c = settings.get(\"ui.theme\"); let d = \"select * from Orders\";
             #[get(\"/ping\")] fn f() {} let e = reqwest::get(\"https://x.test/a\");",
    );
    for want in [
        "env:OPT_ENV",
        "files:data/in.bin",
        "config:ui.theme",
        "tables:Orders",
        "routes:GET /ping",
        "routes:https://x.test/a",
    ] {
        assert!(rust.iter().any(|r| r == want), "{want} missing in {rust:?}");
    }
    let py = res(
        "a.py",
        "x = os.environ['PY_ENV']
open('out.csv', 'w')
Create TABLE audit (id int)
",
    );
    for want in ["env:PY_ENV", "files:out.csv", "tables:audit"] {
        assert!(py.iter().any(|r| r == want), "{want} missing in {py:?}");
    }
    assert!(looks_like_sql_context("drop view v"));
    assert!(looks_like_sql_context("Alter Table t"));
    assert!(!looks_like_sql_context("selection of rows"));
}

#[test]
fn cobol_exec_cics_and_exec_sql_record_names_with_verbs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("app")).unwrap();
    fs::write(
        root.join("app/demo.cbl"),
        "       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
           EXEC CICS READ DATASET('KSDSCUST') INTO(WS-REC) END-EXEC.
           EXEC CICS REWRITE FILE('KSDSCUST') FROM(WS-REC) END-EXEC.
           EXEC CICS RECEIVE MAP('SSMAPP1') END-EXEC.
           EXEC CICS SEND MAP('SSMAPP1') END-EXEC.
           EXEC CICS WRITEQ TS QUEUE(STSQ-NAME) FROM(WS-Q) END-EXEC.
           EXEC CICS RETURN TRANSID('SSP1') END-EXEC.
           EXEC SQL INCLUDE SQLCA END-EXEC.
           EXEC SQL DECLARE C1 CURSOR WITH HOLD FOR
             SELECT A, B FROM POLICY, CUSTOMER
              WHERE POLICYNUMBER = :WS-NUM
           END-EXEC.
           EXEC SQL INSERT INTO CARDDEMO.AUTHFRDS (CARD_NUM)
             VALUES (:CARD-NUM)
           END-EXEC.
           EXEC SQL UPDATE POLICY SET LASTCHANGED = CURRENT DATE
             WHERE CURRENT OF C1
           END-EXEC.
           EXEC SQL DELETE FROM ENDOWMENT
             WHERE POLICYNUMBER = :WS-NUM
           END-EXEC.
           GOBACK.
",
    )
    .unwrap();

    let res = io_map(None, root, IoMapOptions::default()).unwrap();
    let find = |cat: &str, name: &str| {
        res[cat]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .cloned()
    };

    let file_hit = find("files", "KSDSCUST").unwrap_or_else(|| panic!("{res}"));
    assert_eq!(file_hit["direction"], "both");
    assert_eq!(file_hit["detail"], "cics:read, cics:rewrite");

    let map_hit = find("routes", "cics:map:SSMAPP1").unwrap_or_else(|| panic!("{res}"));
    assert_eq!(map_hit["direction"], "both");
    assert_eq!(map_hit["detail"], "cics:receive, cics:send");

    let q_hit = find("routes", "cics:queue:STSQ-NAME").unwrap_or_else(|| panic!("{res}"));
    assert_eq!(q_hit["direction"], "output");
    assert_eq!(q_hit["detail"], "cics:writeq");

    let tx_hit = find("routes", "cics:transid:SSP1").unwrap_or_else(|| panic!("{res}"));
    assert_eq!(tx_hit["direction"], "output");
    assert_eq!(tx_hit["detail"], "cics:return");

    let pol = find("tables", "POLICY").unwrap_or_else(|| panic!("{res}"));
    assert_eq!(pol["direction"], "both");
    assert_eq!(pol["detail"], "sql:select, sql:update");
    assert!(find("tables", "CUSTOMER").is_some(), "{res}");
    assert_eq!(
        find("tables", "CARDDEMO.AUTHFRDS").unwrap()["direction"],
        "output"
    );
    assert_eq!(find("tables", "ENDOWMENT").unwrap()["direction"], "output");
    assert!(find("tables", "OF").is_none(), "OF false positive: {res}");
    assert!(
        find("tables", "C1").is_none(),
        "cursor false positive: {res}"
    );
    assert!(
        find("tables", "SQLCA").is_none(),
        "INCLUDE is not a table: {res}"
    );
}

#[test]
fn jcl_dd_datasets_record_files_and_directions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("app/jcl")).unwrap();
    fs::write(
        root.join("app/jcl/POSTTRAN.jcl"),
        "//POSTTRAN JOB 'POSTTRAN',CLASS=A
//* Comment line
//STEP15 EXEC PGM=CBTRN02C
//TRANFILE DD DISP=SHR,
//         DSN=AWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS
//DALYREJS DD DISP=(NEW,CATLG,DELETE),
//         DSNAME=AWS.M2.CARDDEMO.DALYREJS(+1)
",
    )
    .unwrap();

    let res = io_map(None, root, IoMapOptions::default()).unwrap();
    let find = |name: &str| {
        res["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .cloned()
    };
    let tran = find("AWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS").unwrap_or_else(|| panic!("{res}"));
    assert_eq!(tran["direction"], "input");
    assert_eq!(tran["detail"], "jcl:dd:TRANFILE");
    let rejs = find("AWS.M2.CARDDEMO.DALYREJS(+1)").unwrap_or_else(|| panic!("{res}"));
    assert_eq!(rejs["direction"], "output");
    assert_eq!(rejs["detail"], "jcl:dd:DALYREJS");
}

#[test]
fn is_live_dotenv_file_is_case_insensitive() {
    assert!(is_live_dotenv_file(".ENV"));
    assert!(is_live_dotenv_file(".ENV.toml"));
    assert!(is_live_dotenv_file("cfg/.Env.local"));
    assert!(!is_live_dotenv_file(".ENV.example"));
    assert!(!is_config_file(".ENV.toml"));
}

#[test]
fn resolve_target_rejects_symlink_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.rs"), "pub fn s() {}\n").unwrap();
    let link = root.join("sym_dir");
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(&outside, &link).is_ok();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
    if linked {
        let res = resolve_target(None, &root, Some("sym_dir/secret.rs"));
        assert!(res.is_err(), "symlink ancestor must be rejected: {res:?}");
    }
}

#[test]
fn single_line_512k_python_is_linear() {
    let mut line = String::with_capacity(524_288);
    for _ in 0..2_000 {
        line.push_str("open(\"a.txt\",\"r\");os.environ[\"FOO\"];");
    }
    while line.len() < 512_000 {
        line.push_str("x=1;");
    }
    let mut col = Collector::default();
    let start = std::time::Instant::now();
    analyze_source_file(&line, "min.py", None, &mut col);
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "512 KiB single-line Python took {elapsed:?}"
    );
}

#[test]
fn rust_lifetimes_do_not_break_comments_strings_or_subcommands() {
    let src = r#"
#[derive(Subcommand)]
enum Cmd<'a> {
    Run(&'a str),
}
fn query<'a>(x: &'a str) { // 'a
    db.execute("SELECT * FROM users");
}
"#;
    let mut col = Collector::default();
    analyze_source_file(src, "src/lib.rs", None, &mut col);
    assert!(
        col.tables.contains_key("users"),
        "expected users table: {:?}",
        col.tables.keys().collect::<Vec<_>>()
    );
    assert!(
        col.routes.contains_key("cli:run"),
        "expected cli:run: {:?}",
        col.routes.keys().collect::<Vec<_>>()
    );
}

#[test]
fn python_environ_no_double_count_and_open_encoding_not_write() {
    let src = r#"
k1 = os.environ.get("API_KEY")
k2 = os.environ["SECRET_KEY"]
f = open("a.csv", encoding="ascii")
"#;
    let mut col = Collector::default();
    analyze_source_file(src, "app.py", None, &mut col);
    let api_key = col.env_vars.get("API_KEY").unwrap();
    assert_eq!(api_key.occurrences, 1, "os.environ.get double-counted");
    let secret_key = col.env_vars.get("SECRET_KEY").unwrap();
    assert_eq!(secret_key.occurrences, 1, "os.environ[] double-counted");
    let file = col.files.get("a.csv").unwrap();
    assert_eq!(file.direction, Direction::Input);
}

#[test]
fn sql_handles_on_update_cascade_and_comma_joins() {
    let src = "
CREATE TABLE orders (id INT, user_id INT, FOREIGN KEY (user_id) REFERENCES users(id) ON UPDATE CASCADE);
SELECT * FROM users, items WHERE users.id = items.user_id;
";
    let mut col = Collector::default();
    analyze_source_file(src, "q.sql", None, &mut col);
    assert!(
        col.tables
            .get("CASCADE")
            .is_none_or(|a| a.direction != Direction::Output),
        "ON UPDATE CASCADE must not be a table write: {:?}",
        col.tables
    );
    assert!(
        col.tables
            .get("users")
            .is_some_and(|a| a.direction == Direction::Input),
        "expected users read: {:?}",
        col.tables
    );
    assert!(
        col.tables
            .get("items")
            .is_some_and(|a| a.direction == Direction::Input),
        "expected items read: {:?}",
        col.tables
    );
}

#[test]
fn bridge_mode_skips_env_files_config_and_jcl() {
    let py = r#"
k = os.environ["API_KEY"]
f = open("data.csv", "r")
cfg = load_config("app.toml")
@app.get("/users")
def users():
    return db.execute("SELECT * FROM users")
"#;
    let mut full = Collector::default();
    analyze_source_file(py, "app.py", None, &mut full);
    assert!(!full.env_vars.is_empty());
    assert!(!full.files.is_empty());

    let mut bridge = Collector::default();
    analyze_source_file_mode(py, "app.py", None, &mut bridge, true);
    assert!(bridge.env_vars.is_empty());
    assert!(bridge.files.is_empty());
    assert!(bridge.config.is_empty());
    assert_eq!(
        bridge.routes.keys().collect::<Vec<_>>(),
        full.routes.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        bridge.tables.keys().collect::<Vec<_>>(),
        full.tables.keys().collect::<Vec<_>>()
    );

    let jcl = "//STEP1 EXEC PGM=IEFBR14\n//INFILE DD DSN=PROD.INPUT.DATA,DISP=SHR\n";
    let jcl_bridge = extract_file_bridge_io(jcl, "job.jcl");
    assert!(jcl_bridge.routes.is_empty());
    assert!(jcl_bridge.tables.is_empty());
}

#[test]
fn sql_scan_handles_mixed_case_keywords_and_aliases() {
    let sql = "\
CrEaTe TeMpOrArY TaBlE iF nOt ExIsTs tmp_events (id INT);
AlTeR tAbLe accounts ADD COLUMN active INT;
dRoP vIeW iF eXiStS old_summary;
iNsErT oR iGnOrE iNtO audit_log VALUES (1);
uPdAtE users SET active = 1;
dElEtE fRoM stale_sessions;
sElEcT * fRoM users aS u, orders o jOiN items ON items.id = o.item_id;
";
    let mut col = Collector::default();
    analyze_source_file(sql, "mixed.sql", None, &mut col);
    for (tbl, dir) in [
        ("tmp_events", Direction::Output),
        ("accounts", Direction::Output),
        ("old_summary", Direction::Output),
        ("audit_log", Direction::Output),
        ("users", Direction::Both),
        ("stale_sessions", Direction::Output),
        ("orders", Direction::Input),
        ("items", Direction::Input),
    ] {
        let acc = col
            .tables
            .get(tbl)
            .unwrap_or_else(|| panic!("missing table {tbl} in {:?}", col.tables));
        assert_eq!(acc.direction, dir, "unexpected direction for {tbl}");
    }
}
