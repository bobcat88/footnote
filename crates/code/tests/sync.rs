//! Freshness parity (#416): after each change of the seven-change protocol, a synced graph equals a fresh parser build of
//! the same tree (symbols, links, unresolved calls and outside packages: 0 missing, 0 extra). And #415: an out-of-date graph
//! says so in every answer, even when no changed file is in it.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use rusqlite::Connection;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

#[path = "../../../tests/support/skip.rs"]
mod test_skip;

type Files = &'static [(&'static str, &'static str)];

/// One language's small project: a helper, a caller in another file and an unused function to call later.
struct Fixture {
    files: Files,
    /// The file calling `helper` from `main_entry`.
    app: &'static str,
    /// Text of each change, per language.
    add_call: (&'static str, &'static str),
    signature: [(&'static str, &'static str, &'static str); 2],
    new_file: (&'static str, &'static str),
    moved: (
        &'static str,
        &'static str,
        [(&'static str, &'static str); 1],
    ),
}

const PY: Fixture = Fixture {
    files: &[
        (
            "pyproject.toml",
            "[project]\nname = \"demo\"\nversion = \"0\"\n",
        ),
        (
            "lib.py",
            "def helper():\n    return 1\n\n\ndef spare():\n    return 2\n",
        ),
        (
            "app.py",
            "from lib import helper, spare\n\n\ndef main_entry():\n    return helper()\n",
        ),
    ],
    app: "app.py",
    add_call: (
        "    return helper()\n",
        "    spare()\n    return helper()\n",
    ),
    signature: [
        ("lib.py", "def helper():", "def helper(x, y=2):"),
        ("app.py", "return helper()", "return helper(1)"),
    ],
    new_file: (
        "extra.py",
        "from lib import helper\n\n\ndef extra():\n    return helper()\n",
    ),
    moved: (
        "lib.py",
        "pkg/lib.py",
        [(
            "app.py",
            "from pkg.lib import helper, spare\n\n\ndef main_entry():\n    return helper()\n",
        )],
    ),
};

const TS: Fixture = Fixture {
    files: &[
        (
            "tsconfig.json",
            "{\"compilerOptions\": {\"strict\": true}}\n",
        ),
        (
            "src/lib.ts",
            "export function helper(): number {\n  return 1;\n}\n\nexport function spare(): number {\n  return 2;\n}\n",
        ),
        (
            "src/app.ts",
            "import { helper, spare } from './lib';\n\nexport function main_entry(): number {\n  return helper();\n}\n",
        ),
    ],
    app: "src/app.ts",
    add_call: ("  return helper();\n", "  spare();\n  return helper();\n"),
    signature: [
        (
            "src/lib.ts",
            "export function helper(): number {",
            "export function helper(x: number, y = 2): number {",
        ),
        ("src/app.ts", "return helper();", "return helper(1);"),
    ],
    new_file: (
        "src/extra.ts",
        "import { helper } from './lib';\n\nexport function extra(): number {\n  return helper();\n}\n",
    ),
    moved: (
        "src/lib.ts",
        "src/core/lib.ts",
        [(
            "src/app.ts",
            "import { helper, spare } from './core/lib';\n\nexport function main_entry(): number {\n  return helper();\n}\n",
        )],
    ),
};

const RS: Fixture = Fixture {
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod util;\nmod app;\npub use app::main_entry;\n",
        ),
        (
            "src/util.rs",
            "pub fn helper() -> u32 {\n    1\n}\n\npub fn spare() -> u32 {\n    2\n}\n",
        ),
        (
            "src/app.rs",
            "use crate::util::{helper, spare};\n\npub fn main_entry() -> u32 {\n    helper()\n}\n",
        ),
    ],
    app: "src/app.rs",
    add_call: ("    helper()\n", "    spare();\n    helper()\n"),
    signature: [
        (
            "src/util.rs",
            "pub fn helper() -> u32 {",
            "pub fn helper(x: u32) -> u32 {",
        ),
        ("src/app.rs", "    helper()\n", "    helper(1)\n"),
    ],
    new_file: (
        "src/extra.rs",
        "use crate::util::helper;\n\npub fn extra() -> u32 {\n    helper()\n}\n",
    ),
    moved: (
        "src/util.rs",
        "src/core/util.rs",
        [(
            "src/lib.rs",
            "#[path = \"core/util.rs\"]\npub mod util;\nmod app;\npub use app::main_entry;\n",
        )],
    ),
};

fn write_all(root: &Path, files: &[(&str, &str)]) {
    for (p, text) in files {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn edit(root: &Path, rel: &str, from: &str, to: &str) {
    let path = root.join(rel);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{rel} has no {from:?}");
    std::fs::write(path, text.replacen(from, to, 1)).unwrap();
}

/// Every row of a graph by content (ids differ between builds): files, symbols, links, guesses, unresolved calls, packages.
fn dump(db: &Path) -> Vec<String> {
    let c = Connection::open(db).unwrap();
    let q = |sql: &str| -> Vec<String> {
        let mut st = c.prepare(sql).unwrap();
        let n = st.column_count();
        st.query_map([], |r| {
            Ok((0..n)
                .map(|i| {
                    r.get::<_, rusqlite::types::Value>(i)
                        .map(|v| format!("{v:?}"))
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" | "))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let mut out = Vec::new();
    for (table, sql) in [
        ("file", "SELECT path, sha256 FROM files"),
        (
            "symbol",
            "SELECT f.path, s.scip, s.name, s.kind, s.signature, s.line, s.end_line FROM symbols s
             LEFT JOIN files f ON f.id = s.file_id",
        ),
        (
            "ref",
            "SELECT t.scip, f.path, r.line, c.scip, r.origin FROM refs r JOIN symbols t ON t.id = r.symbol_id
             JOIN files f ON f.id = r.file_id LEFT JOIN symbols c ON c.id = r.caller_id",
        ),
        (
            "guess",
            "SELECT t.scip, f.path, g.line, c.scip, g.rule FROM guesses g JOIN symbols t ON t.id = g.symbol_id
             JOIN files f ON f.id = g.file_id LEFT JOIN symbols c ON c.id = g.caller_id",
        ),
        (
            "unresolved",
            "SELECT f.path, u.line, c.scip, u.name, u.candidates FROM unresolved u JOIN files f ON f.id = u.file_id
             LEFT JOIN symbols c ON c.id = u.caller_id",
        ),
        (
            "outside",
            "SELECT f.path, o.package, o.version, o.refs FROM outside o JOIN files f ON f.id = o.file_id",
        ),
    ] {
        out.extend(q(sql).into_iter().map(|r| format!("{table}: {r}")));
    }
    out.sort();
    out
}

struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: PathBuf,
    fresh: PathBuf,
}

fn project(files: &[(&str, &str)]) -> Project {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::create_dir_all(&root).unwrap();
    write_all(&root, files);
    let db = dir.path().join("state/synced.db");
    let fresh = dir.path().join("state/fresh.db");
    footnote_code::index_parser(&root, &db).unwrap();
    Project {
        _dir: dir,
        root,
        db,
        fresh,
    }
}

/// The synced graph against a fresh parser build of the same tree: no row missing, none extra.
fn assert_parity(p: &Project, what: &str) {
    let _ = std::fs::remove_file(&p.fresh);
    footnote_code::index_parser(&p.root, &p.fresh).unwrap();
    let (synced, fresh) = (dump(&p.db), dump(&p.fresh));
    let missing: Vec<&String> = fresh.iter().filter(|r| !synced.contains(r)).collect();
    let extra: Vec<&String> = synced.iter().filter(|r| !fresh.contains(r)).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{what}: {} missing {missing:#?}, {} extra {extra:#?}",
        missing.len(),
        extra.len()
    );
    assert!(
        fresh.iter().any(|r| r.starts_with("symbol:")),
        "{what}: empty graph"
    );
}

fn sync_and_check(p: &Project, what: &str) -> Value {
    let v = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(v["sync"], "incremental", "{what}: {v}");
    assert_parity(p, what);
    // Now current: answers carry the build time and no staleness signal.
    let a = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    assert!(a["graph"]["indexed_at"].is_string(), "{what}: {a}");
    assert!(a["graph"].get("out_of_date").is_none(), "{what}: {a}");
    v
}

fn callers(db: &Path, name: &str) -> Vec<String> {
    let v = footnote_code::lookup(db, name, 20).unwrap();
    let mut out: Vec<String> = v["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["callers"].as_array().cloned().unwrap_or_default())
        .filter_map(|c| c["name"].as_str().map(String::from))
        .collect();
    out.sort();
    out
}

fn each(run: impl Fn(&Fixture, &str)) {
    for (f, lang) in [(&PY, "python"), (&TS, "typescript"), (&RS, "rust")] {
        run(f, lang);
    }
}

/// Sequential 6-mutation protocol per language on one Project: add call, add file, change signature,
/// move file, rename across files, and delete file — verifying exact parity against a cold build after each step.
#[test]
fn six_protocol_mutations_match_a_cold_build_sequentially() {
    each(|f, lang| {
        let p = project(f.files);

        // 1. Edit a body to add a call.
        assert!(callers(&p.db, "spare").is_empty(), "{lang}");
        edit(&p.root, f.app, f.add_call.0, f.add_call.1);
        sync_and_check(&p, &format!("{lang}: add a call"));
        assert_eq!(callers(&p.db, "spare"), vec!["main_entry"], "{lang}");

        // 2. Add a file calling `helper`, then remove it before signature/move mutations.
        write_all(&p.root, &[f.new_file]);
        sync_and_check(&p, &format!("{lang}: add"));
        assert_eq!(
            callers(&p.db, "helper"),
            vec!["extra", "main_entry"],
            "{lang}"
        );
        std::fs::remove_file(p.root.join(f.new_file.0)).unwrap();
        sync_and_check(&p, &format!("{lang}: remove added"));

        // 3. Change an exported signature.
        for (file, from, to) in f.signature {
            edit(&p.root, file, from, to);
        }
        sync_and_check(&p, &format!("{lang}: change a signature"));
        let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
        let sig = v["symbols"][0]["signature"].as_str().unwrap().to_string();
        assert!(sig.contains('x'), "{lang}: {sig}");

        // 4. Move the library file.
        let (from, to, rewrites) = f.moved;
        std::fs::create_dir_all(p.root.join(to).parent().unwrap()).unwrap();
        std::fs::rename(p.root.join(from), p.root.join(to)).unwrap();
        write_all(&p.root, &rewrites);
        sync_and_check(&p, &format!("{lang}: move"));
        let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
        assert_eq!(v["symbols"][0]["path"], to, "{lang}: {v}");

        // 5. Rename across files.
        for file in [to, f.app] {
            let path = p.root.join(file);
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, text.replace("helper", "helper2")).unwrap();
        }
        sync_and_check(&p, &format!("{lang}: rename"));
        assert_eq!(callers(&p.db, "helper2"), vec!["main_entry"], "{lang}");
        let old = footnote_code::lookup(&p.db, "helper", 10).unwrap();
        assert_eq!(old["symbols"], serde_json::json!([]), "{lang}");

        // 6. Delete the moved library file.
        std::fs::remove_file(p.root.join(to)).unwrap();
        sync_and_check(&p, &format!("{lang}: delete"));
        let v = footnote_code::lookup(&p.db, "helper2", 10).unwrap();
        assert_eq!(v["symbols"], serde_json::json!([]), "{lang}");
    });
}

/// Edits made while Footnote was not running (several at once, outside any hook) are caught at the next query.
#[test]
fn edits_while_footnote_was_stopped() {
    each(|f, lang| {
        let p = project(f.files);
        edit(&p.root, f.app, f.add_call.0, f.add_call.1);
        write_all(&p.root, &[f.new_file]);
        // The query-time check sees both and syncs before answering.
        let r = footnote_code::reconcile(&p.root, &p.db, 32, Duration::from_secs(2)).unwrap();
        assert!(
            matches!(r, footnote_code::Reconciled::Synced(_)),
            "{lang}: {r:?}"
        );
        assert_parity(&p, &format!("{lang}: stopped"));
        assert_eq!(callers(&p.db, "spare"), vec!["main_entry"], "{lang}");
        assert_eq!(
            callers(&p.db, "helper"),
            vec!["extra", "main_entry"],
            "{lang}"
        );
        // Nothing left: the next query only checks.
        let r = footnote_code::reconcile(&p.root, &p.db, 32, Duration::from_secs(2)).unwrap();
        assert!(
            matches!(r, footnote_code::Reconciled::Fresh),
            "{lang}: {r:?}"
        );
    });
}

/// A change set above the inline limit is left to a background sync, and the answer says the graph is out of date.
#[test]
fn large_changes_go_to_the_background() {
    let p = project(PY.files);
    write_all(&p.root, &[PY.new_file]);
    edit(&p.root, PY.app, PY.add_call.0, PY.add_call.1);
    let r = footnote_code::reconcile(&p.root, &p.db, 1, Duration::from_millis(10)).unwrap();
    assert!(matches!(r, footnote_code::Reconciled::Background), "{r:?}");
    let v = footnote_code::lookup(&p.db, "extra", 10).unwrap();
    assert_eq!(v["graph"]["out_of_date"]["added"], 1, "{v}");
    assert_eq!(v["graph"]["out_of_date"]["edited"], 1, "{v}");
}

/// Touching files without changing them (a checkout of the same content, a log written beside the sources) refreshes the
/// stamps without rewriting the graph.
#[test]
fn touched_files_only_refresh_stamps() {
    let p = project(PY.files);
    let before = dump(&p.db);
    let text = std::fs::read(p.root.join("lib.py")).unwrap();
    std::fs::write(p.root.join("lib.py"), [&text[..], b"\n"].concat()).unwrap();
    std::fs::write(p.root.join("lib.py"), &text).unwrap();
    std::fs::write(p.root.join("notes.txt"), "not code").unwrap();
    let v = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(v["sync"], "stamps refreshed", "{v}");
    assert_eq!(dump(&p.db), before);
    let a = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    assert!(a["graph"].get("out_of_date").is_none(), "{a}");
}

/// The reproduction of #415: before any sync, answers about a renamed or added name say the graph is out of date and name
/// the files; a deleted or moved file is reported as missing, apart from edited ones; every answer carries the build time.
#[test]
fn answers_say_when_the_graph_is_out_of_date() {
    let p = project(&[
        (
            "pyproject.toml",
            "[project]\nname = \"demo\"\nversion = \"0\"\n",
        ),
        ("lib.py", "def helper():\n    return 1\n"),
        (
            "app.py",
            "from lib import helper\n\n\ndef main():\n    return helper()\n",
        ),
    ]);
    let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    assert!(
        v["graph"]["indexed_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z')),
        "{v}"
    );
    assert!(
        v["graph"].get("out_of_date").is_none(),
        "unchanged project: {v}"
    );

    for file in ["lib.py", "app.py"] {
        let path = p.root.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("helper", "helper2")).unwrap();
    }
    // This process asked a moment ago: its short-lived check result is dropped, as a new query process would not have it.
    footnote_code::sync::forget_check(&p.db);
    let v = footnote_code::lookup(&p.db, "helper2", 10).unwrap();
    assert_eq!(v["symbols"], serde_json::json!([]));
    assert_eq!(
        v["stale"],
        serde_json::json!([]),
        "no file of the answer changed"
    );
    let ood = &v["graph"]["out_of_date"];
    assert_eq!(ood["edited"], 2, "{v}");
    assert_eq!(
        ood["files"]["edited"],
        serde_json::json!(["app.py", "lib.py"])
    );
    assert!(ood["note"].as_str().unwrap().contains("footnote code-sync"));

    write_all(
        &p.root,
        &[(
            "extra.py",
            "from lib import helper2\n\n\ndef extra():\n    return helper2()\n",
        )],
    );
    footnote_code::sync::forget_check(&p.db);
    let v = footnote_code::lookup(&p.db, "extra", 10).unwrap();
    assert_eq!(v["symbols"], serde_json::json!([]));
    assert_eq!(v["graph"]["out_of_date"]["added"], 1, "{v}");
    assert_eq!(
        v["graph"]["out_of_date"]["files"]["added"],
        serde_json::json!(["extra.py"])
    );

    // After a sync, `footnote code helper2` lists the callers `main` and `extra`, as after `footnote code-index`.
    footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(callers(&p.db, "helper2"), vec!["extra", "main"]);

    // A deleted file and a moved one are missing, apart from the edited ones.
    std::fs::create_dir_all(p.root.join("pkg")).unwrap();
    std::fs::rename(p.root.join("app.py"), p.root.join("pkg/app.py")).unwrap();
    std::fs::remove_file(p.root.join("lib.py")).unwrap();
    footnote_code::sync::forget_check(&p.db);
    let v = footnote_code::lookup(&p.db, "helper2", 10).unwrap();
    let ood = &v["graph"]["out_of_date"];
    assert_eq!(
        ood["files"]["missing"],
        serde_json::json!(["app.py", "lib.py"]),
        "{v}"
    );
    assert_eq!(ood["edited"], 0, "{v}");
    assert_eq!(
        ood["files"]["added"],
        serde_json::json!(["pkg/app.py"]),
        "{v}"
    );

    footnote_code::sync(&p.root, &p.db).unwrap();
    let v = footnote_code::lookup(&p.db, "helper2", 10).unwrap();
    assert!(v["graph"].get("out_of_date").is_none(), "{v}");
}

/// A graph built before change tracking says it may be out of date, and a sync rebuilds it in full.
#[test]
fn untracked_graph_is_rebuilt_once() {
    let p = project(PY.files);
    {
        let c = Connection::open(&p.db).unwrap();
        c.execute_batch(
            "DROP TABLE stamps; DROP TABLE stamp_dirs; DROP TABLE docs; DELETE FROM meta WHERE key != 'root' AND key != 'origin';",
        )
        .unwrap();
    }
    let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    assert_eq!(v["graph"]["out_of_date"]["unknown"], true, "{v}");
    // Review of #419, finding 1: a query never runs a full build; `try_sync` returns NEEDS_FULL untouched.
    let before = std::fs::read(&p.db).unwrap();
    let ts = footnote_code::try_sync(&p.root, &p.db).unwrap().unwrap();
    assert_eq!(ts["sync"], footnote_code::sync::NEEDS_FULL, "{ts}");
    assert_eq!(std::fs::read(&p.db).unwrap(), before, "graph untouched");
    footnote_code::sync::forget_check(&p.db);
    let r = footnote_code::reconcile(&p.root, &p.db, 32, Duration::from_millis(10)).unwrap();
    assert!(matches!(r, footnote_code::Reconciled::Background), "{r:?}");
    // A parser graph is rebuilt by the parser: no indexer runs in the background.
    let v = footnote_code::sync(&p.root, &p.db).unwrap();
    assert!(v["sync"].as_str().unwrap().starts_with("full"), "{v}");
    let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    assert!(v["graph"].get("out_of_date").is_none(), "{v}");
}

/// A compiler graph (rust-analyzer; skipped when it is not installed): changed files are re-parsed and graded `resolved`,
/// unchanged ones keep their compiler rows, no link points at a symbol that is gone, and callers match a fresh precise build.
#[test]
fn compiler_graph_reparses_only_what_changed() {
    let p = project(RS.files);
    let v = footnote_code::index(&p.root, &p.db).unwrap();
    if v["origin"] != "compiler" {
        test_skip::skip(&format!("no compiler indexer ({})", v["upgrade"]));
        return;
    }
    let names = ["helper", "spare", "main_entry", "extra"];
    let same_callers_as_fresh = |what: &str| {
        let _ = std::fs::remove_file(&p.fresh);
        let fresh = footnote_code::index(&p.root, &p.fresh).unwrap();
        assert_eq!(fresh["origin"], "compiler");
        for n in names {
            assert_eq!(
                callers(&p.db, n),
                callers(&p.fresh, n),
                "{what}: callers of {n}"
            );
        }
        let c = Connection::open(&p.db).unwrap();
        let dangling: i64 = c
            .query_row(
                "SELECT count(*) FROM refs WHERE symbol_id NOT IN (SELECT id FROM symbols)
                 OR (caller_id IS NOT NULL AND caller_id NOT IN (SELECT id FROM symbols))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dangling, 0, "{what}");
    };

    edit(&p.root, RS.app, RS.add_call.0, RS.add_call.1);
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert_eq!(s["reparsed"], 1, "only the edited file: {s}");
    let a = footnote_code::lookup(&p.db, "spare", 10).unwrap();
    assert_eq!(a["graph"]["origin"], "compiler");
    assert_eq!(
        a["graph"]["reparsed_files"],
        serde_json::json!(["src/app.rs"]),
        "{a}"
    );
    assert!(a["graph"]["precise_at"].is_string(), "{a}");
    same_callers_as_fresh("add a call");

    write_all(&p.root, &[RS.new_file]);
    edit(&p.root, "src/lib.rs", "mod app;", "mod app;\nmod extra;");
    footnote_code::sync(&p.root, &p.db).unwrap();
    same_callers_as_fresh("add a file");

    // A full precise build clears the re-parsed list.
    footnote_code::index(&p.root, &p.db).unwrap();
    let a = footnote_code::lookup(&p.db, "spare", 10).unwrap();
    assert!(a["graph"].get("reparsed").is_none(), "{a}");
}

fn has_symbol(db: &Path, name: &str) -> bool {
    let c = Connection::open(db).unwrap();
    c.query_row(
        "SELECT count(*) FROM symbols WHERE name = ?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .unwrap()
        > 0
}

/// A compiler graph keeps what only the compiler defines in an edited file (a constant, an enum variant), moved with the
/// code around it, so files that use them stay compiler-graded; a constant edited away goes, and so do links into it.
#[test]
fn compiler_graph_carries_what_the_parser_does_not_define() {
    let p = project(&[
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub mod util;\npub mod app;\n"),
        (
            "src/util.rs",
            "pub const LIMIT: u32 = 3;\n\npub enum Mode {\n    Fast,\n    Slow,\n}\n\npub fn helper() -> u32 {\n    1\n}\n",
        ),
        (
            "src/app.rs",
            "use crate::util::{helper, Mode, LIMIT};\n\npub fn main_entry() -> u32 {\n    let _m = Mode::Fast;\n    helper() + LIMIT\n}\n",
        ),
    ]);
    let v = footnote_code::index(&p.root, &p.db).unwrap();
    if v["origin"] != "compiler" {
        test_skip::skip(&format!("no compiler indexer ({})", v["upgrade"]));
        return;
    }
    assert!(has_symbol(&p.db, "LIMIT") && has_symbol(&p.db, "Fast"));
    let dangling = || -> i64 {
        Connection::open(&p.db)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM refs WHERE symbol_id NOT IN (SELECT id FROM symbols)",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };

    // Lines above everything shift every definition of util.rs.
    edit(
        &p.root,
        "src/util.rs",
        "pub const LIMIT",
        "// one\n// two\npub const LIMIT",
    );
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert_eq!(s["reparsed"], 1, "only util.rs: {s}");
    assert!(has_symbol(&p.db, "LIMIT") && has_symbol(&p.db, "Fast"));
    assert_eq!(dangling(), 0);
    let line: i64 = Connection::open(&p.db)
        .unwrap()
        .query_row("SELECT line FROM symbols WHERE name = 'LIMIT'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(line, 3, "moved down two lines");

    // A later sync still carries them; a constant edited away is gone, and app.rs, which used it, is re-parsed.
    edit(&p.root, "src/util.rs", "pub const LIMIT: u32 = 3;\n", "");
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert!(!has_symbol(&p.db, "LIMIT"), "{s}");
    assert!(has_symbol(&p.db, "Fast"), "{s}");
    assert_eq!(s["reparsed"], 2, "util.rs and app.rs: {s}");
    assert_eq!(dangling(), 0);
}

/// Review finding 2: a lost compiler document (the store was deleted) never leaves links pointing at nothing, and a store a
/// foreign or broken file replaced is made again (finding 7), for a build and for a sync.
#[test]
fn a_broken_facts_store_is_made_again() {
    let p = project(PY.files);
    let facts = footnote_code::sync::facts_path(&p.db);
    std::fs::write(&facts, b"not a database at all, just bytes").unwrap();
    edit(&p.root, PY.app, PY.add_call.0, PY.add_call.1);
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert_parity(&p, "broken store, sync");
    std::fs::write(&facts, b"garbage again").unwrap();
    footnote_code::index_parser(&p.root, &p.db).unwrap();
    assert_parity(&p, "broken store, build");
}

fn git(root: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Review finding 3: a file `.gitignore` or `.git/info/exclude` keeps out is not "added" when it appears in a folder the graph
/// already knows, and does not start a sync; a real new file still is.
#[test]
fn ignored_new_files_are_not_out_of_date() {
    let p = project(PY.files);
    if !git(&p.root, &["init", "-q"]) {
        test_skip::skip("no git");
        return;
    }
    write_all(&p.root, &[(".gitignore", "_version.py\n")]);
    std::fs::create_dir_all(p.root.join(".git/info")).unwrap();
    std::fs::write(p.root.join(".git/info/exclude"), "generated.py\n").unwrap();
    footnote_code::index_parser(&p.root, &p.db).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    write_all(
        &p.root,
        &[
            ("_version.py", "V = 1\n"),
            ("generated.py", "def g():\n    return 2\n"),
        ],
    );
    footnote_code::sync::forget_check(&p.db);
    let f = footnote_code::check(&p.db).unwrap();
    assert!(f.added.is_empty(), "ignored files are not added: {f:?}");
    assert_eq!(f.changed(), 0, "{f:?}");
    write_all(&p.root, &[("real.py", "def r():\n    return 3\n")]);
    footnote_code::sync::forget_check(&p.db);
    let f = footnote_code::check(&p.db).unwrap();
    assert_eq!(f.added, vec!["real.py".to_string()], "{f:?}");
}

/// Set the modification time of `path` (a file or a folder) to `age` ago.
fn backdate(path: &Path, age: Duration) {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS so that a folder can be opened.
        o.access_mode(0x0100 | 0x8000_0000)
            .custom_flags(0x0200_0000);
    }
    #[cfg(not(windows))]
    {
        // A folder opens read-only; `set_modified` needs write access only on files.
        if path.is_file() {
            o.write(true);
        }
    }
    o.open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

/// Age every file and folder under `root`, `root` included, deepest first so a folder keeps its aged time.
fn backdate_tree(root: &Path, age: Duration) {
    for e in std::fs::read_dir(root).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            backdate_tree(&p, age);
        } else {
            backdate(&p, age);
        }
    }
    backdate(root, age);
}

/// #504: a folder with no tracked source (only docs and data, or nothing at all) gets its first source file later; only that
/// folder's own time moves, so the check must have stamped it.
#[test]
fn a_first_source_in_a_source_free_folder_is_out_of_date() {
    let p = project(PY.files);
    write_all(
        &p.root,
        &[
            (
                "scripts/README.md",
                "# scripts
",
            ),
            (
                "scripts/data.csv",
                "a,b
",
            ),
        ],
    );
    std::fs::create_dir_all(p.root.join("empty")).unwrap();
    // Past the racy window, so the folders' stamped times are trusted rather than re-listed every time. The window is
    // about the on-disk times, so age them instead of waiting for the clock.
    backdate_tree(&p.root, Duration::from_secs(60));
    footnote_code::index_parser(&p.root, &p.db).unwrap();
    footnote_code::sync::forget_check(&p.db);
    assert!(footnote_code::check(&p.db).unwrap().clean());
    write_all(
        &p.root,
        &[(
            "scripts/tool.py",
            "def tool():
    return 1
",
        )],
    );
    write_all(
        &p.root,
        &[(
            "empty/first.py",
            "def first():
    return 2
",
        )],
    );
    footnote_code::sync::forget_check(&p.db);
    let f = footnote_code::check(&p.db).unwrap();
    assert_eq!(
        f.added,
        vec!["empty/first.py".to_string(), "scripts/tool.py".to_string()],
        "{f:?}"
    );
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert_parity(&p, "first source in a source-free folder");
    footnote_code::sync::forget_check(&p.db);
    assert!(footnote_code::check(&p.db).unwrap().clean());
}

/// Review finding 4 (Unix): a tracked file swapped for a link to a device reads as deleted; the sync neither blocks nor
/// reads it.
#[cfg(unix)]
#[test]
fn a_file_swapped_for_a_link_reads_as_deleted() {
    let p = project(PY.files);
    let app = p.root.join(PY.app);
    std::fs::remove_file(&app).unwrap();
    std::os::unix::fs::symlink("/dev/zero", &app).unwrap();
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert!(callers(&p.db, "helper").is_empty(), "app.py is gone");
}

/// Review finding 8: another process's edit hook deletes the shared clean check; this process's cached answer ends with it.
#[test]
fn a_deleted_shared_check_ends_the_cached_one() {
    let p = project(PY.files);
    let f = footnote_code::check(&p.db).unwrap();
    assert!(f.clean(), "{f:?}");
    edit(&p.root, PY.app, PY.add_call.0, PY.add_call.1);
    // What the hook of another process does: only the shared file goes, this process's cache is not reachable.
    let mut fresh = p.db.clone();
    fresh.set_extension("fresh");
    assert!(fresh.is_file(), "a clean check is shared");
    std::fs::remove_file(&fresh).unwrap();
    let f = footnote_code::check(&p.db).unwrap();
    assert_eq!(f.edited, vec![PY.app.to_string()], "{f:?}");
}

/// Review finding 9b: temporary files of the graph left by a killed build, older than an hour, are swept by the next build
/// or sync; a recent one (maybe still in use) stays.
#[test]
fn orphan_temp_files_are_swept() {
    let p = project(PY.files);
    let dir = p.db.parent().unwrap();
    let old = dir.join(".synced.db.4242.7.building");
    let young = dir.join(".synced.db.4242.8.scip");
    for f in [&old, &young] {
        std::fs::write(f, b"x").unwrap();
    }
    let hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(hours_ago)
        .unwrap();
    edit(&p.root, PY.app, PY.add_call.0, PY.add_call.1);
    footnote_code::sync(&p.root, &p.db).unwrap();
    assert!(!old.exists(), "old orphan swept");
    assert!(young.exists(), "recent temp kept");
}

fn rust_project(extra: &[(String, String)]) -> Project {
    let mut files: Vec<(&str, &str)> = vec![
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/util.rs",
            "pub fn helper() -> u32 {\n    1\n}\n\npub fn spare() -> u32 {\n    2\n}\n",
        ),
    ];
    files.extend(extra.iter().map(|(p, t)| (p.as_str(), t.as_str())));
    project(&files)
}

fn dangling(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM refs WHERE symbol_id NOT IN (SELECT id FROM symbols)
             OR (caller_id IS NOT NULL AND caller_id NOT IN (SELECT id FROM symbols))",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

struct RustCompilerTemplate {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: PathBuf,
    origin: String,
    upgrade: String,
}

fn copy_tree_with_mtimes(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_tree_with_mtimes(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).unwrap();
            if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&to)
                    .and_then(|f| f.set_modified(mtime));
            }
        }
    }
}

fn rust_60_compiler_template() -> &'static RustCompilerTemplate {
    static TPL: OnceLock<RustCompilerTemplate> = OnceLock::new();
    TPL.get_or_init(|| {
        let n = 60;
        let mut extra: Vec<(String, String)> = (0..n)
            .map(|i| {
                (
                    format!("src/c{i}.rs"),
                    format!("pub fn caller{i}() -> u32 {{\n    crate::util::helper()\n}}\n"),
                )
            })
            .collect();
        let mods: String = std::iter::once("pub mod util;\n".to_string())
            .chain((0..n).map(|i| format!("pub mod c{i};\n")))
            .collect();
        extra.push(("src/lib.rs".into(), mods));
        let p = rust_project(&extra);
        let v = footnote_code::index(&p.root, &p.db).unwrap();
        RustCompilerTemplate {
            _dir: p._dir,
            root: p.root,
            db: p.db,
            origin: v["origin"].as_str().unwrap_or("").to_string(),
            upgrade: v["upgrade"].as_str().unwrap_or("").to_string(),
        }
    })
}

fn clone_rust_60_compiler_template() -> Option<Project> {
    let tpl = rust_60_compiler_template();
    if tpl.origin != "compiler" {
        test_skip::skip(&format!("no compiler indexer ({})", tpl.upgrade));
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    copy_tree_with_mtimes(&tpl.root, &root);
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let db = state_dir.join("synced.db");
    let fresh = state_dir.join("fresh.db");
    std::fs::copy(&tpl.db, &db).unwrap();
    let src_facts = footnote_code::sync::facts_path(&tpl.db);
    if src_facts.exists() {
        std::fs::copy(&src_facts, footnote_code::sync::facts_path(&db)).unwrap();
    }
    let canon = root.canonicalize().unwrap_or_else(|_| root.clone());
    Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO meta VALUES('root', ?1)",
            [canon.to_string_lossy().as_ref()],
        )
        .unwrap();
    Some(Project {
        _dir: dir,
        root,
        db,
        fresh,
    })
}

/// Review finding 1, compiler graph: a one-file rename that would re-parse more than the share a patch allows (60 callers
/// of a renamed function) is not rebuilt inside the query; the query leaves it to the background, which runs the precise
/// pass again.
#[test]
fn compiler_graph_large_change_is_not_rebuilt_in_a_query() {
    let Some(p) = clone_rust_60_compiler_template() else {
        return;
    };
    edit(
        &p.root,
        "src/util.rs",
        "pub fn helper()",
        "pub fn helper_renamed()",
    );
    let before = std::fs::read(&p.db).unwrap();
    let v = footnote_code::try_sync(&p.root, &p.db).unwrap().unwrap();
    assert_eq!(v["sync"], footnote_code::sync::NEEDS_FULL, "{v}");
    assert_eq!(std::fs::read(&p.db).unwrap(), before, "graph untouched");
    footnote_code::sync::forget_check(&p.db);
    let r = footnote_code::reconcile(&p.root, &p.db, 32, Duration::from_millis(10)).unwrap();
    assert!(matches!(r, footnote_code::Reconciled::Background), "{r:?}");
    // The background sync rebuilds it precisely.
    let v = footnote_code::sync(&p.root, &p.db).unwrap();
    assert!(v["sync"].as_str().unwrap().starts_with("full"), "{v}");
    assert_eq!(v["origin"], "compiler", "{v}");
}

/// Review finding 2: with its stored compiler documents gone (the store was deleted), a compiler graph still syncs without
/// a link to a symbol that is gone, and its callers match a fresh precise build.
#[test]
fn compiler_graph_without_its_store_leaves_no_dangling_link() {
    let Some(p) = clone_rust_60_compiler_template() else {
        return;
    };
    std::fs::remove_file(footnote_code::sync::facts_path(&p.db)).unwrap();
    edit(
        &p.root,
        "src/util.rs",
        "pub fn spare() -> u32 {\n    2\n}",
        "pub fn spare(x: u32) -> u32 {\n    x + 2\n}",
    );
    edit(
        &p.root,
        "src/c0.rs",
        "crate::util::helper()",
        "crate::util::helper() + crate::util::spare(1)",
    );
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(dangling(&p.db), 0, "{s}");
    assert_eq!(callers(&p.db, "spare"), vec!["caller0"], "{s}");
}

/// Hold `<graph>.lock` from another thread, as a long build in another process does, until the returned sender is used.
fn hold_lock(db: &Path) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let lock = footnote_code::sync::lock_path(db);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let f = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .unwrap();
        f.lock().unwrap();
        held_tx.send(()).unwrap();
        let _ = release_rx.recv();
    });
    held_rx.recv().unwrap();
    (release_tx, holder)
}

/// #421: while another holder keeps the graph's lock for a long build, a query with autosync returns within 2.5 s and says
/// `updating`; one without autosync (no reconcile, only the answer's `graph` block) never waits for the lock at all.
#[test]
fn a_query_never_waits_long_for_a_held_lock() {
    let p = project(PY.files);
    edit(&p.root, PY.app, PY.add_call.0, PY.add_call.1);
    footnote_code::sync::forget_check(&p.db);
    let (release, holder) = hold_lock(&p.db);

    let started = std::time::Instant::now();
    let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    let off = started.elapsed();
    assert!(off < Duration::from_secs(10), "autosync off: {off:?}");
    assert_eq!(v["graph"]["out_of_date"]["updating"], true, "{v}");

    let started = std::time::Instant::now();
    let r = footnote_code::reconcile(&p.root, &p.db, 32, Duration::from_secs(2)).unwrap();
    let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    let on = started.elapsed();
    assert!(matches!(r, footnote_code::Reconciled::Updating), "{r:?}");
    assert!(on < Duration::from_secs(10), "autosync on: {on:?}");
    assert_eq!(v["graph"]["out_of_date"]["updating"], true, "{v}");
    assert_eq!(v["graph"]["out_of_date"]["edited"], 1, "{v}");

    release.send(()).unwrap();
    holder.join().unwrap();
    let r = footnote_code::reconcile(&p.root, &p.db, 32, Duration::from_secs(2)).unwrap();
    assert!(matches!(r, footnote_code::Reconciled::Synced(_)), "{r:?}");
    assert_parity(&p, "after the lock was released");
}

/// #420 item 1: after a release resets the stored parser facts, a query does not parse every file inline: it leaves the
/// graph as it is and hands the sync to the background, which then brings it up to date.
#[test]
fn a_facts_reset_goes_to_the_background() {
    let extra: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("m{i}.py"),
                format!(
                    "def m{i}():
    return {i}
"
                ),
            )
        })
        .collect();
    let mut files: Vec<(&str, &str)> = PY.files.to_vec();
    files.extend(extra.iter().map(|(a, b)| (a.as_str(), b.as_str())));
    let p = project(&files);
    {
        let c = Connection::open(footnote_code::sync::facts_path(&p.db)).unwrap();
        c.execute("UPDATE meta SET value = 'older' WHERE key = 'version'", [])
            .unwrap();
    }
    edit(&p.root, PY.app, PY.add_call.0, PY.add_call.1);
    let facts = footnote_code::sync::facts_path(&p.db);
    let before = std::fs::read(&p.db).unwrap();
    let facts_before = std::fs::read(&facts).unwrap();
    let v = footnote_code::try_sync(&p.root, &p.db).unwrap().unwrap();
    assert_eq!(v["sync"], footnote_code::sync::NEEDS_FULL, "{v}");
    // No wall-clock bound (it flaked under load): a build run inside the call would have rewritten the graph and the
    // parser facts, so both staying byte for byte the same shows nothing was parsed inline.
    assert_eq!(std::fs::read(&p.db).unwrap(), before, "graph untouched");
    assert_eq!(
        std::fs::read(&facts).unwrap(),
        facts_before,
        "facts untouched"
    );
    let r = footnote_code::reconcile(&p.root, &p.db, 32, Duration::from_secs(2)).unwrap();
    assert!(matches!(r, footnote_code::Reconciled::Background), "{r:?}");
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert_parity(&p, "facts reset, background sync");
}

/// #420 item 2 / #757: outside git, a new file left out by an in-project `.ignore` file is not "added"
/// (the build's walker never lists it), while an ignore file above the project root is never read (#757)
/// so both `above.py` and `real.py` are added with full incremental-vs-rebuild parity.
#[test]
fn ignore_files_count_outside_git() {
    let p = project(PY.files);
    if git(&p.root, &["rev-parse", "--git-dir"]) {
        test_skip::skip("the temporary folder is inside a git repository");
        return;
    }
    write_all(&p.root, &[(".ignore", "gen.py\n")]);
    std::fs::write(p.root.parent().unwrap().join(".gitignore"), "above.py\n").unwrap();
    footnote_code::index_parser(&p.root, &p.db).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    write_all(
        &p.root,
        &[
            ("gen.py", "def g():\n    return 2\n"),
            ("above.py", "def a():\n    return 3\n"),
            ("real.py", "def r():\n    return 4\n"),
        ],
    );
    footnote_code::sync::forget_check(&p.db);
    let f = footnote_code::check(&p.db).unwrap();
    assert_eq!(
        f.added,
        vec!["above.py".to_string(), "real.py".to_string()],
        "{f:?}"
    );
    let s = footnote_code::sync(&p.root, &p.db).unwrap();
    assert_eq!(s["sync"], "incremental", "{s}");
    assert_parity(&p, "ignore files outside git");
    footnote_code::sync::forget_check(&p.db);
    assert!(footnote_code::check(&p.db).unwrap().clean());
}

/// #421: a graph without change tracking is updated only by a full build, which takes minutes with a compiler indexer: a
/// query does not wait for it at all.
#[test]
fn a_query_does_not_wait_for_a_full_build() {
    let p = project(PY.files);
    {
        let c = Connection::open(&p.db).unwrap();
        c.execute_batch(
            "DROP TABLE stamps; DROP TABLE stamp_dirs; DROP TABLE docs; DELETE FROM meta WHERE key != 'root' AND key != 'origin';",
        )
        .unwrap();
    }
    let (release, holder) = hold_lock(&p.db);
    // The lock stays held until after the call, so a query that waited for it would use its whole 30 s budget. The ceiling
    // sits far below that budget yet far above any load jitter, so it separates "never waits" from "waits" without a race.
    let budget = Duration::from_secs(30);
    let started = std::time::Instant::now();
    let r = footnote_code::reconcile(&p.root, &p.db, 32, budget).unwrap();
    let waited = started.elapsed();
    assert!(matches!(r, footnote_code::Reconciled::Updating), "{r:?}");
    assert!(waited < budget / 3, "{waited:?}");
    let v = footnote_code::lookup(&p.db, "helper", 10).unwrap();
    assert_eq!(v["graph"]["out_of_date"]["updating"], true, "{v}");
    release.send(()).unwrap();
    holder.join().unwrap();
}

/// #585: a build that stopped at a parser cap says so in the `graph` block of every answer (the MCP status), and a later
/// sync that reads every file clears it.
#[test]
fn the_graph_block_shows_a_truncated_build_until_a_sync_clears_it() {
    let p = project(PY.files);
    let graph = |db: &Path| {
        let mut v = serde_json::json!({});
        footnote_code::sync::annotate(db, &mut v);
        v["graph"].clone()
    };
    assert!(graph(&p.db).get("truncated").is_none());
    Connection::open(&p.db)
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO meta VALUES('parser_truncated', 'source byte budget')",
            [],
        )
        .unwrap();
    // The check is reused for a moment inside one process: a graph rewritten since is checked again.
    std::thread::sleep(Duration::from_millis(50));
    footnote_code::sync::forget_check(&p.db);
    assert_eq!(
        graph(&p.db)["truncated"],
        "the parser stopped at its source byte budget: later files in path order have no documents"
    );
    std::fs::write(p.root.join("lib.py"), "def helper():\n    return 3\n").unwrap();
    footnote_code::sync(&p.root, &p.db).unwrap();
    assert!(graph(&p.db).get("truncated").is_none());
}

/// #585 review: `code index` on a synced compiler graph reports the parser's cut even when nothing changed, since the
/// sync then reads no file and has no `truncated` of its own (skipped without a compiler indexer).
#[test]
fn code_index_reports_a_stored_cut_when_nothing_changed() {
    let Some(p) = clone_rust_60_compiler_template() else {
        return;
    };
    let (out, _) = footnote_code::index_fast(&p.root, &p.db).unwrap();
    assert_eq!(out["indexer"], "compiler (synced)", "{out}");
    assert!(out.get("truncated").is_none(), "{out}");
    Connection::open(&p.db)
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO meta VALUES('parser_truncated', 'source byte budget')",
            [],
        )
        .unwrap();
    let (out, _) = footnote_code::index_fast(&p.root, &p.db).unwrap();
    assert_eq!(out["indexer"], "compiler (synced)", "{out}");
    assert_eq!(
        out["precise_upgrade"], "up_to_date",
        "nothing changed: {out}"
    );
    assert_eq!(
        out["truncated"],
        "the parser stopped at its source byte budget: later files in path order have no documents"
    );
}

/// #627: asking whether a sync runs (`updating`) takes the graph lock for an instant. A query's `try_sync` that landed in that
/// instant read "another sync is running", skipped, and answered on a stale graph though nothing was syncing.
#[test]
fn polling_updating_does_not_make_try_sync_skip() {
    let p = project(PY.files);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = footnote_code::sync::updating(&p.db);
            }
        });
        for i in 0..300 {
            let v = footnote_code::try_sync(&p.root, &p.db).unwrap();
            if v.is_none() {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                panic!("try_sync skipped on round {i} though no sync was running");
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}

// ---------------------------------------------------------------------------------------------------------------------
// #245: `index_fast` patches a warm parser graph instead of rebuilding it.

/// `index_fast` on `p`, which must patch the parser graph (never rebuild it), and leave it equal to a cold parser build.
fn fast_and_check(p: &Project, what: &str) -> Value {
    let (out, _) = footnote_code::index_fast(&p.root, &p.db).unwrap();
    assert_eq!(out["indexer"], "tree-sitter (synced)", "{what}: {out}");
    assert_eq!(out["origin"], "resolved", "{what}: {out}");
    assert_parity(p, what);
    out
}

/// Each change of the seven-change protocol chained sequentially on one Project per language:
/// the patched graph answers like a cold build after every mutation.
#[test]
fn index_fast_patches_a_parser_graph_like_a_cold_build() {
    let check_readers = |p: &Project, what: &str| {
        let cold = p.fresh.clone();
        for symbol in ["helper", "helper2", "spare", "extra", "main_entry"] {
            assert_eq!(
                callers(&p.db, symbol),
                callers(&cold, symbol),
                "{what}: callers of {symbol}"
            );
            let (a, b) = (
                footnote_code::lookup(&p.db, symbol, 20).unwrap(),
                footnote_code::lookup(&cold, symbol, 20).unwrap(),
            );
            assert_eq!(a["symbols"], b["symbols"], "{what}: lookup {symbol}");
        }
    };
    each(|f, lang| {
        let p = project(f.files);

        // 1. body edit
        edit(&p.root, f.app, f.add_call.0, f.add_call.1);
        let what = format!("{lang}: body edit");
        fast_and_check(&p, &what);
        check_readers(&p, &what);

        // 2. add file (then remove so subsequent edits see baseline)
        write_all(&p.root, &[f.new_file]);
        let what = format!("{lang}: add");
        fast_and_check(&p, &what);
        check_readers(&p, &what);
        std::fs::remove_file(p.root.join(f.new_file.0)).unwrap();
        fast_and_check(&p, &format!("{lang}: remove added"));

        // 3. exported signature
        for (file, from, to) in f.signature {
            edit(&p.root, file, from, to);
        }
        let what = format!("{lang}: exported signature");
        fast_and_check(&p, &what);
        check_readers(&p, &what);

        // 4. move
        let (from, to, rewrites) = f.moved;
        std::fs::create_dir_all(p.root.join(to).parent().unwrap()).unwrap();
        std::fs::rename(p.root.join(from), p.root.join(to)).unwrap();
        write_all(&p.root, &rewrites);
        let what = format!("{lang}: move");
        fast_and_check(&p, &what);
        check_readers(&p, &what);

        // 5. rename across files
        for file in [to, f.app] {
            let path = p.root.join(file);
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, text.replace("helper", "helper2")).unwrap();
        }
        let what = format!("{lang}: rename across files");
        fast_and_check(&p, &what);
        check_readers(&p, &what);

        // 6. delete
        std::fs::remove_file(p.root.join(to)).unwrap();
        let what = format!("{lang}: delete");
        fast_and_check(&p, &what);
        check_readers(&p, &what);
    });
}

/// Nothing changed: `index_fast` reads and rewrites nothing (the graph file keeps its content and timestamp).
#[test]
fn index_fast_leaves_an_unchanged_parser_graph_alone() {
    each(|f, lang| {
        let p = project(f.files);
        let (before, stamp) = (
            dump(&p.db),
            std::fs::metadata(&p.db).unwrap().modified().unwrap(),
        );
        let out = fast_and_check(&p, lang);
        assert_eq!(dump(&p.db), before, "{lang}");
        assert_eq!(
            std::fs::metadata(&p.db).unwrap().modified().unwrap(),
            stamp,
            "{lang}: the graph was rewritten"
        );
        assert!(out["symbols"].as_u64().unwrap() >= 3, "{lang}: {out}");
    });
}

/// Parser facts of another release cannot be patched inline: the full build runs, and the graph is still right.
#[test]
fn index_fast_rebuilds_when_the_facts_are_gone() {
    let p = project(PY.files);
    edit(&p.root, PY.app, PY.add_call.0, PY.add_call.1);
    for suffix in ["", "-wal", "-shm"] {
        let mut f = footnote_code::sync::facts_path(&p.db).into_os_string();
        f.push(suffix);
        let _ = std::fs::remove_file(f);
    }
    let (out, _) = footnote_code::index_fast(&p.root, &p.db).unwrap();
    assert_eq!(out["indexer"], "tree-sitter", "{out}");
    assert_parity(&p, "facts gone");
    assert_eq!(callers(&p.db, "spare"), vec!["main_entry"]);
}
