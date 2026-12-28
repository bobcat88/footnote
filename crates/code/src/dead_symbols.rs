//! Dead and test-only definitions from the graph, and what-if deletion (`trace --cut`), both read-only (#1153).
//!
//! The references say who calls whom, but not every use of a definition is in the graph: a call the linker could not
//! resolve, a name-only guess, a method reached through dynamic dispatch, a public definition used by another crate.
//! So nothing here is certain. A finding is `likely` when the graph shows no use and no name-only evidence, and `perhaps`
//! when a use is still possible; `why` says which evidence put it there.
//!
//! Roots are where a use can start: public or exported definitions, `main`, module-level references (a file calling a
//! definition outside any function) and test definitions. A definition is live when a root reaches it through the
//! references. Reached only from tests: `test-only`. Not reached at all: `unreferenced` (no reference), or `unreachable`
//! (referenced, but only from dead code).

use crate::origin;
use crate::query::{edges_rule, impact_in, impact_target, is_test_caller};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

/// One definition, as the analysis needs it.
struct Def {
    name: String,
    kind: String,
    path: String,
    line: i64,
    scip: String,
    test: bool,
    /// A signature that begins `pub`, `export` or `public`: an export, so a root (never listed).
    public: bool,
    /// Importable by convention (a Python module-level name without a leading underscore): a use is possible.
    importable: bool,
    /// The signature names `self` or `this`: dynamic dispatch can reach it without a call the graph shows.
    method: bool,
}

fn is_public(signature: &str) -> bool {
    matches!(signature.split_whitespace().next(), Some(w) if w == "pub" || w.starts_with("pub(") || w == "export" || w == "public")
}

/// Python has no export keyword: a module-level name without a leading underscore can be imported (a `perhaps`, not a root).
fn is_python_export(path: &str, name: &str, signature: &str) -> bool {
    path.ends_with(".py") && !name.starts_with('_') && !is_method(signature)
}

fn is_method(signature: &str) -> bool {
    signature
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .any(|w| w == "self" || w == "this")
}

fn load_defs(c: &Connection) -> Result<HashMap<i64, Def>> {
    let mut q = c.prepare(
        "SELECT s.id, s.name, s.kind, f.path, coalesce(s.line, 0), coalesce(s.signature, ''), s.scip
         FROM symbols s JOIN files f ON f.id = s.file_id WHERE s.kind != 'module'",
    )?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;
    let mut defs = HashMap::new();
    for row in rows {
        let (id, name, kind, path, line, signature, scip) = row?;
        let path = path.replace('\\', "/");
        let test = is_test_caller(&path, &name, &kind, Some(&scip));
        defs.insert(
            id,
            Def {
                public: is_public(&signature),
                importable: is_python_export(&path, &name, &signature),
                method: is_method(&signature),
                test,
                name,
                kind,
                path,
                line,
                scip,
            },
        );
    }
    Ok(defs)
}

/// Names the graph could not link (unresolved calls) and definitions a name-only guess points at.
fn name_only_evidence(c: &Connection) -> Result<(HashSet<String>, HashSet<i64>)> {
    let names = c
        .prepare("SELECT DISTINCT name FROM unresolved")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let guessed = c
        .prepare("SELECT DISTINCT symbol_id FROM guesses")
        .and_then(|mut q| {
            q.query_map([], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()
        })
        .unwrap_or_default();
    Ok((names, guessed))
}

/// Python data-model lifecycle hooks invoked implicitly by the runtime rather than by explicit calls.
const PYTHON_DUNDER_HOOKS: &[&str] = &[
    "__init__",
    "__new__",
    "__del__",
    "__str__",
    "__repr__",
    "__enter__",
    "__exit__",
    "__aenter__",
    "__aexit__",
    "__eq__",
    "__hash__",
    "__len__",
    "__iter__",
    "__next__",
    "__call__",
    "__getitem__",
    "__setitem__",
    "__getattr__",
    "__getattribute__",
];

/// Standard Rust trait methods often invoked via trait bounds, operators, or derives.
/// `symbols` has no owner/trait column in tree-sitter graphs, so these downgrade to `perhaps` rather than being hidden.
const RUST_TRAIT_METHODS: &[&str] = &["default", "fmt", "from", "try_from", "clone"];

/// Whether a definition is an unambiguous implicit lifecycle hook (a root, never reported as dead).
/// `symbols` has no owner/trait column in tree-sitter graphs, so Rust `drop` requires `self` in the signature
/// to avoid hiding a free function `fn drop(x)`.
fn is_implicit_hook(d: &Def) -> bool {
    if d.kind != "function" {
        return false;
    }
    if d.path.ends_with(".rs") && d.name == "drop" && d.method {
        return true;
    }
    d.path.ends_with(".py") && PYTHON_DUNDER_HOOKS.contains(&d.name.as_str())
}

/// Why a definition may still have a use the graph does not show; empty when none.
fn possible_use(d: &Def, name_only: &HashSet<String>, guessed: bool) -> Vec<String> {
    let mut why = Vec::new();
    if d.kind == "type" {
        why.push("type references are not tracked in the call graph".to_string());
    }
    if d.kind == "function"
        && d.path.ends_with(".rs")
        && RUST_TRAIT_METHODS.contains(&d.name.as_str())
    {
        why.push(
            "may implement a standard Rust trait (owner/trait is not tracked in symbols)"
                .to_string(),
        );
    }
    if d.kind == "function"
        && (d.path.ends_with(".jsx") || d.path.ends_with(".tsx"))
        && d.name.starts_with(|c: char| c.is_ascii_uppercase())
    {
        why.push("JSX component tags are not tracked as call edges".to_string());
    }
    if d.importable {
        why.push("module-level name, importable by convention".to_string());
    }
    if d.method {
        why.push("method: dynamic dispatch can reach it".to_string());
    }
    if name_only.contains(&d.name) {
        why.push(format!("unresolved call named `{}`", d.name));
    }
    if guessed {
        why.push("name-only guess points at it".to_string());
    }
    why
}

/// The graph's links: `calls` runs from caller to callee; `module_*` are uses from outside any definition.
#[derive(Default)]
struct Links {
    calls: HashMap<i64, Vec<i64>>,
    referenced: HashSet<i64>,
    module_prod: HashSet<i64>,
    module_test: HashSet<i64>,
}

fn load_links(c: &Connection, defs: &HashMap<i64, Def>) -> Result<Links> {
    let mut links = Links::default();
    let mut q = c.prepare("SELECT DISTINCT r.symbol_id, r.caller_id, f.path FROM refs r JOIN files f ON f.id = r.file_id")?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (target, caller, path) = row?;
        if !defs.contains_key(&target) {
            continue;
        }
        links.referenced.insert(target);
        match caller.filter(|id| defs.contains_key(id)) {
            Some(id) if id == target => {}
            Some(id) => links.calls.entry(id).or_default().push(target),
            None => {
                let path = path.replace('\\', "/");
                if is_test_caller(&path, "<top-level>", "file", None) {
                    links.module_test.insert(target);
                } else {
                    links.module_prod.insert(target);
                }
            }
        }
    }
    Ok(links)
}

/// Everything reachable from `roots` along the calls.
fn reach(roots: impl IntoIterator<Item = i64>, calls: &HashMap<i64, Vec<i64>>) -> HashSet<i64> {
    let mut seen: HashSet<i64> = roots.into_iter().collect();
    let mut queue: VecDeque<i64> = seen.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
        for &next in calls.get(&id).into_iter().flatten() {
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    seen
}

fn finding(d: &Def, status: &str, why: &[String]) -> Value {
    json!({
        "name": d.name,
        "kind": d.kind,
        "path": d.path,
        "line": d.line,
        "status": status,
        "confidence": if why.is_empty() { "likely" } else { "perhaps" },
        "why": why,
    })
}

/// Whether a definition is an entry point by signature or name (public/exported or `main`).
fn is_entry_point(d: &Def) -> bool {
    d.public || d.name == "main"
}

/// Whether a row is SCIP metadata noise (empty name, `kind == "other"`, parameter `).(` or module marker ending in `:`).
fn is_scip_noise(d: &Def) -> bool {
    d.name.trim().is_empty() || d.kind == "other" || d.scip.contains(").(") || d.scip.ends_with(':')
}

/// Sort priority for dead-symbol status: `unreferenced` first, then `unreachable`, then `test-only`.
fn status_rank(status: &str) -> u8 {
    match status {
        "unreferenced" => 0,
        "unreachable" => 1,
        "test-only" => 2,
        _ => 3,
    }
}

/// Definitions no production root reaches, with the test-only and unreferenced split and a confidence per finding.
/// `limit` caps the list; the counts cover all of it.
pub fn dead_symbols(c: &Connection, limit: usize) -> Result<Value> {
    let defs = load_defs(c)?;
    let links = load_links(c, &defs)?;
    let (name_only, guessed) = name_only_evidence(c)?;
    let prod_roots = defs.iter().filter(|(id, d)| {
        !d.test && (is_entry_point(d) || is_implicit_hook(d) || links.module_prod.contains(*id))
    });
    let live = reach(prod_roots.map(|(id, _)| *id), &links.calls);
    let test_roots = defs
        .iter()
        .filter(|(id, d)| d.test || links.module_test.contains(*id))
        .map(|(id, _)| *id);
    let test_reach = reach(test_roots, &links.calls);

    let ids: Vec<i64> = defs
        .iter()
        .filter(|(id, d)| !d.test && !live.contains(id) && !is_scip_noise(d))
        .map(|(id, _)| *id)
        .collect();
    let (mut likely, mut perhaps, mut unreferenced, mut unreachable, mut test_only) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut ranked = Vec::with_capacity(ids.len());
    for id in &ids {
        let d = &defs[id];
        let status = if test_reach.contains(id) {
            test_only += 1;
            "test-only"
        } else if links.referenced.contains(id) {
            unreachable += 1;
            "unreachable"
        } else {
            unreferenced += 1;
            "unreferenced"
        };
        let why = possible_use(d, &name_only, guessed.contains(id));
        let is_likely = why.is_empty();
        if is_likely {
            likely += 1;
        } else {
            perhaps += 1;
        }
        let key = (
            u8::from(!is_likely),
            status_rank(status),
            u8::from(d.kind != "function"),
            d.path.as_str(),
            d.line,
            d.name.as_str(),
        );
        ranked.push((key, finding(d, status, &why)));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    let findings: Vec<Value> = ranked.into_iter().take(limit).map(|(_, f)| f).collect();
    Ok(json!({
        "origin": origin(c)?,
        "findings": findings,
        "counts": {
            "found": ids.len(), "likely": likely, "perhaps": perhaps,
            "unreferenced": unreferenced, "unreachable": unreachable, "test_only": test_only,
        },
        "truncated": ids.len() > limit,
        "note": "Read-only. `likely`: no use in the graph and no name-only evidence. `perhaps`: a use is still possible; see `why`. Check before deleting.",
    }))
}

/// What deleting `name` would change, read-only (`trace --cut`). On top of the impact radius (`callers` and `tests`,
/// the links the graph shows), `possible_callers` lists name-only evidence, and `orphaned` lists definitions that only
/// `name` (or other orphans of it) reaches, which would be left with no caller once it is deleted.
pub fn trace_cut(
    c: &Connection,
    db: &Path,
    name: &str,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let mut v = impact_in(c, db, name, depth, limit)?;
    let (sym_name, seeds) = impact_target(c, name)?;
    let defs = load_defs(c)?;
    let (name_only, guessed) = name_only_evidence(c)?;

    let mut possible: Vec<Value> = c
        .prepare(
            "SELECT f.path, u.line, coalesce(s.name, '<top-level>') FROM unresolved u
             JOIN files f ON f.id = u.file_id LEFT JOIN symbols s ON s.id = u.caller_id
             WHERE u.name = ?1 ORDER BY f.path, u.line LIMIT ?2",
        )?
        .query_map(params![sym_name, limit as i64], |r| {
            Ok(json!({
                "name": r.get::<_, String>(2)?,
                "path": r.get::<_, String>(0)?.replace('\\', "/"),
                "line": r.get::<_, i64>(1)?,
                "confidence": "perhaps",
                "why": format!("unresolved call named `{sym_name}`"),
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for &id in &seeds {
        for mut guess in edges_rule(c, id, limit) {
            guess["confidence"] = json!("likely");
            guess["why"] = json!("name-only guess in the graph");
            possible.push(guess);
        }
    }
    possible.truncate(limit);

    // Walk the callees of what goes: a callee with no caller left once the removed set is gone is orphaned too.
    let mut removed: HashSet<i64> = seeds.iter().copied().collect();
    let mut queue: VecDeque<i64> = seeds.iter().copied().collect();
    let mut orphaned = Vec::new();
    while let Some(id) = queue.pop_front() {
        let callees: Vec<i64> = c
            .prepare_cached(
                "SELECT DISTINCT symbol_id FROM refs WHERE caller_id = ?1 AND symbol_id != ?1",
            )?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for d_id in callees {
            let Some(d) = defs.get(&d_id) else { continue };
            // Skip already-removed symbols, roots (public/exported, `main`, test definitions), and implicit lifecycle
            // hooks so they are neither reported as orphaned nor cascaded into their callees.
            if removed.contains(&d_id) || d.test || is_entry_point(d) || is_implicit_hook(d) {
                continue;
            }
            let callers: Vec<Option<i64>> = c
                .prepare_cached("SELECT DISTINCT caller_id FROM refs WHERE symbol_id = ?1")?
                .query_map([d_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            // A file-level use, or a caller that stays, keeps it.
            let only_removed = callers
                .iter()
                .all(|caller| matches!(caller, Some(x) if *x == d_id || removed.contains(x)));
            if !only_removed {
                continue;
            }
            let why = possible_use(d, &name_only, guessed.contains(&d_id));
            let mut item = finding(d, "orphaned", &why);
            item["via"] = json!(defs[&id].name);
            orphaned.push((d.path.clone(), d.line, item));
            removed.insert(d_id);
            queue.push_back(d_id);
        }
    }
    orphaned.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    let orphan_count = orphaned.len();
    let orphaned: Vec<Value> = orphaned.into_iter().map(|o| o.2).take(limit).collect();

    v["possible_callers"] = json!(possible);
    v["orphaned"] = json!(orphaned);
    v["counts"]["possible_callers"] = json!(possible.len());
    v["counts"]["orphaned"] = json!(orphan_count);
    v["cut"] = json!(true);
    let mut note = String::from(
        "Read-only: nothing was edited. `callers` and `tests` are links the graph shows; deleting breaks them. \
         `possible_callers` and `orphaned` marked `perhaps` rest on name-only, importable, or method-dispatch evidence: check before deleting.",
    );
    if seeds
        .iter()
        .any(|id| defs.get(id).is_some_and(|d| d.kind == "type"))
    {
        note.push_str(
            " Note: type references are not tracked in the call graph, so zero callers for a type seed does not mean it is unused.",
        );
    }
    v["note"] = json!(note);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small graph: `main` (prod) calls `live`; `live` calls `helper`; `helper` calls `leaf`; `dead_a` calls `dead_b`;
    /// `only_test` is called from a test file only; `tests::check` calls `only_test`.
    fn sample() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/app.rs', 'h1'), (2, 'tests/check.rs', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_main', 'main', 'function', 'fn main()', 1, 1, 3),
                (2, 's_live', 'live', 'function', 'fn live()', 1, 5, 7),
                (3, 's_helper', 'helper', 'function', 'fn helper()', 1, 9, 11),
                (4, 's_leaf', 'leaf', 'function', 'fn leaf()', 1, 13, 15),
                (5, 's_dead_a', 'dead_a', 'function', 'fn dead_a()', 1, 17, 19),
                (6, 's_dead_b', 'dead_b', 'function', 'fn dead_b()', 1, 21, 23),
                (7, 's_only_test', 'only_test', 'function', 'fn only_test()', 1, 25, 27),
                (8, 's_check', 'check', 'function', 'fn check()', 2, 1, 3),
                (9, 's_api', 'api', 'function', 'pub fn api()', 1, 29, 31);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 2, 1, 'resolved'),
                (3, 1, 6, 2, 'resolved'),
                (4, 1, 10, 3, 'resolved'),
                (6, 1, 18, 5, 'resolved'),
                (7, 2, 2, 8, 'resolved'),
                (7, 1, 26, 7, 'resolved');
            ",
        )
        .unwrap();
        c
    }

    #[test]
    fn dead_symbols_split_unreferenced_unreachable_and_test_only() {
        let c = sample();
        let v = dead_symbols(&c, 50).unwrap();
        let rows: Vec<(String, String, String)> = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["name"].as_str().unwrap().into(),
                    f["status"].as_str().unwrap().into(),
                    f["confidence"].as_str().unwrap().into(),
                )
            })
            .collect();
        // `api` is public, so it is live and never listed; `main` is a root; `check` is a test definition.
        let want = |n: &str, s: &str, conf: &str| (n.to_string(), s.to_string(), conf.to_string());
        assert_eq!(
            rows,
            vec![
                want("dead_a", "unreferenced", "likely"),
                want("dead_b", "unreachable", "likely"),
                want("only_test", "test-only", "likely"),
            ],
            "{v}"
        );
        assert_eq!(v["counts"]["found"], 3, "{v}");
        assert_eq!(v["counts"]["likely"], 3, "{v}");
    }

    #[test]
    fn name_only_evidence_downgrades_a_finding_to_perhaps() {
        let c = sample();
        c.execute_batch(
            "INSERT INTO candidate_lists(id, text) VALUES (1, 'dead_a');
             INSERT INTO unresolved_calls(file_id, line, caller_id, name, candidates_id)
                 VALUES (1, 40, NULL, 'dead_a', 1);",
        )
        .unwrap();
        let v = dead_symbols(&c, 50).unwrap();
        let dead_a = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "dead_a")
            .unwrap();
        assert_eq!(dead_a["confidence"], "perhaps", "{v}");
        assert!(
            dead_a["why"][0]
                .as_str()
                .unwrap()
                .contains("unresolved call"),
            "{v}"
        );
        assert_eq!(v["counts"]["perhaps"], 1, "{v}");
    }

    #[test]
    fn trace_cut_lists_the_callees_only_the_cut_keeps_alive() {
        let c = sample();
        let db = Path::new("unused.db");
        // Deleting `live` leaves `helper` (its only caller) and `leaf` (only called by `helper`) with no caller.
        let v = trace_cut(&c, db, "live", 3, 50).unwrap();
        let orphans: Vec<(String, String, String)> = v["orphaned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| {
                (
                    o["name"].as_str().unwrap().into(),
                    o["confidence"].as_str().unwrap().into(),
                    o["via"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(
            orphans,
            vec![
                ("helper".into(), "likely".into(), "live".into()),
                ("leaf".into(), "likely".into(), "helper".into()),
            ],
            "{v}"
        );
        assert_eq!(v["cut"], true);
        assert_eq!(v["counts"]["orphaned"], 2, "{v}");
    }

    #[test]
    fn trace_cut_keeps_a_callee_that_another_live_caller_still_uses() {
        let c = sample();
        // `leaf` is also called by `live` now: deleting `helper` must not orphan it.
        c.execute("INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (4, 1, 6, 2, 'resolved')", [])
            .unwrap();
        let v = trace_cut(&c, Path::new("unused.db"), "helper", 3, 50).unwrap();
        assert_eq!(v["counts"]["orphaned"], 0, "{v}");
    }

    #[test]
    fn trace_cut_does_not_orphan_public_roots_or_their_callees() {
        let c = sample();
        // `live` calls `pub fn api()` (id 9), which calls `helper()` (id 3); deleting `live` must orphan neither
        // `api` nor its callees (`helper`, `leaf`).
        c.execute_batch(
            "DELETE FROM refs WHERE symbol_id = 3 AND caller_id = 2;
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                 (9, 1, 6, 2, 'resolved'),
                 (3, 1, 30, 9, 'resolved');",
        )
        .unwrap();
        let v = trace_cut(&c, Path::new("unused.db"), "live", 3, 50).unwrap();
        assert_eq!(v["counts"]["orphaned"], 0, "{v}");
        assert_eq!(v["orphaned"], json!([]), "{v}");
    }

    #[test]
    fn trace_cut_tags_unresolved_name_matches_as_possible_callers() {
        let c = sample();
        c.execute_batch(
            "INSERT INTO candidate_lists(id, text) VALUES (1, 'live');
             INSERT INTO unresolved_calls(file_id, line, caller_id, name, candidates_id)
                 VALUES (2, 4, NULL, 'live', 1);",
        )
        .unwrap();
        let v = trace_cut(&c, Path::new("unused.db"), "live", 3, 50).unwrap();
        let possible = &v["possible_callers"][0];
        assert_eq!(possible["confidence"], "perhaps", "{v}");
        assert_eq!(possible["path"], "tests/check.rs", "{v}");
    }

    /// Real tree-sitter indexing of JS and Python fixtures: unused and test-only definitions come out with labels.
    #[test]
    fn dead_symbols_on_indexed_js_and_python_fixtures_are_labelled() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/app.js"),
            "export function main() { return helper(1); }
function helper(x) { return x + 1; }
function unused_js() { return 2; }
function only_in_test() { return 3; }
",
        )
        .unwrap();
        std::fs::write(
            repo.join("app.test.js"),
            "import { only_in_test } from './src/app.js';
test('t', () => only_in_test());
",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/tool.py"),
            "def used_py():
    return 1

def dead_py():
    return 2

def run():
    return used_py()
",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/util.ts"),
            "export function tsUsed(): number { return 1; }
function ts_unused(): number { return 2; }
console.log(tsUsed());
",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn api() -> u8 { inner() }
fn inner() -> u8 { 1 }
fn rs_unused() -> u8 { 2 }
",
        )
        .unwrap();
        crate::indexer::index(&repo, &db).unwrap();

        let c = Connection::open(&db).unwrap();
        let v = dead_symbols(&c, 100).unwrap();
        let findings: Vec<(String, String, String)> = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["name"].as_str().unwrap().into(),
                    f["status"].as_str().unwrap().into(),
                    f["confidence"].as_str().unwrap().into(),
                )
            })
            .collect();
        let has = |n: &str, s: &str| findings.iter().any(|(a, b, _)| a == n && b == s);
        assert!(has("unused_js", "unreferenced"), "{v}");
        assert!(has("ts_unused", "unreferenced"), "{v}");
        assert!(has("rs_unused", "unreferenced"), "{v}");
        assert!(
            !findings
                .iter()
                .any(|(n, _, _)| n == "inner" || n == "tsUsed" || n == "api"),
            "{v}"
        );
        assert!(has("only_in_test", "test-only"), "{v}");
        // `run` has no caller, so `used_py`, which only `run` calls, is dead by reachability.
        assert!(has("run", "unreferenced"), "{v}");
        assert!(has("used_py", "unreachable"), "{v}");
        assert!(
            !findings
                .iter()
                .any(|(n, _, _)| n == "helper" || n == "main"),
            "{v}"
        );
        // Python module-level names are importable, so `dead_py` and `run` are `perhaps`, never certain.
        let conf = |n: &str| {
            findings
                .iter()
                .find(|(a, _, _)| a == n)
                .map(|f| f.2.clone())
        };
        assert_eq!(conf("run").as_deref(), Some("perhaps"), "{v}");
        assert_eq!(conf("unused_js").as_deref(), Some("likely"), "{v}");

        let cut = trace_cut(&c, &db, "helper", 3, 50).unwrap();
        assert_eq!(cut["cut"], true, "{cut}");
        assert_eq!(cut["counts"]["callers"], 1, "{cut}");
    }

    #[test]
    fn types_and_trait_methods_are_perhaps_and_lifecycle_hooks_are_roots() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/daemon.rs', 'h1'), (2, 'src/model.py', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_pipe', 'PipeCancel', 'type', 'struct PipeCancel', 1, 10, 15),
                (2, 's_drop_m', 'drop', 'function', 'fn drop(&mut self)', 1, 20, 22),
                (3, 's_drop_f', 'drop', 'function', 'fn drop(x: u8)', 1, 25, 27),
                (4, 's_drop_helper', 'drop_helper', 'function', 'fn drop_helper()', 1, 29, 31),
                (5, 's_default', 'default', 'function', 'fn default() -> Self', 1, 33, 35),
                (6, 's_from', 'from', 'function', 'fn from(v: u8) -> Self', 1, 37, 39),
                (7, 's_init', '__init__', 'function', 'def __init__(self):', 2, 1, 3),
                (8, 's_new', '__new__', 'function', 'def __new__(cls):', 2, 5, 7);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (4, 1, 21, 2, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        let findings = v["findings"].as_array().unwrap();
        let by_key = |name: &str, path: &str, line: i64| {
            findings
                .iter()
                .find(|f| f["name"] == name && f["path"] == path && f["line"] == line)
        };

        // Type definitions with 0 refs are always `perhaps`, never `likely`.
        let pipe = by_key("PipeCancel", "src/daemon.rs", 10).expect("PipeCancel finding");
        assert_eq!(pipe["status"], "unreferenced", "{v}");
        assert_eq!(pipe["confidence"], "perhaps", "{v}");
        assert!(
            pipe["why"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap().contains("type references")),
            "{v}"
        );

        // `Drop::drop` (method) and Python `__init__` / `__new__` are roots: neither listed nor hiding callees' liveness.
        assert!(by_key("drop", "src/daemon.rs", 20).is_none(), "{v}");
        assert!(by_key("drop_helper", "src/daemon.rs", 29).is_none(), "{v}");
        assert!(by_key("__init__", "src/model.py", 1).is_none(), "{v}");
        assert!(by_key("__new__", "src/model.py", 5).is_none(), "{v}");

        // A standalone Rust free function named `drop` is still flagged as `likely` unreferenced.
        let free_drop = by_key("drop", "src/daemon.rs", 25).expect("free drop finding");
        assert_eq!(free_drop["status"], "unreferenced", "{v}");
        assert_eq!(free_drop["confidence"], "likely", "{v}");

        // Associated Rust trait method names (`default`, `from`) are downgraded to `perhaps`, not hidden.
        for (name, line) in [("default", 33), ("from", 37)] {
            let f = by_key(name, "src/daemon.rs", line).expect("trait method finding");
            assert_eq!(f["confidence"], "perhaps", "{v}");
            assert!(
                f["why"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|w| w.as_str().unwrap().contains("trait")),
                "{v}"
            );
        }

        // `trace_cut` on a type seed explains that type references are not tracked.
        let cut_type = trace_cut(&c, Path::new("unused.db"), "PipeCancel", 3, 50).unwrap();
        assert!(
            cut_type["note"]
                .as_str()
                .unwrap()
                .contains("type references are not tracked"),
            "{cut_type}"
        );
        // `trace_cut` on a non-type seed does not append the type-seed caveat.
        let cut_fn = trace_cut(&c, Path::new("unused.db"), "drop_helper", 3, 50).unwrap();
        assert!(
            !cut_fn["note"]
                .as_str()
                .unwrap()
                .contains("type references are not tracked"),
            "{cut_fn}"
        );
    }

    #[test]
    fn dead_symbols_handles_indexed_rust_type_drop_and_python_init() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/daemon.rs"),
            "struct PipeCancel { flag: bool }
impl Drop for PipeCancel {
    fn drop(&mut self) {
        let _ = self.flag;
    }
}
fn main() {
    let _p = PipeCancel { flag: false };
}
",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/widget.py"),
            "class Widget:
    def __init__(self, x):
        self.x = x
",
        )
        .unwrap();
        crate::indexer::index(&repo, &db).unwrap();
        let c = Connection::open(&db).unwrap();
        let v = dead_symbols(&c, 100).unwrap();
        let findings = v["findings"].as_array().unwrap();
        assert!(
            !findings
                .iter()
                .any(|f| f["name"] == "drop" || f["name"] == "__init__"),
            "{v}"
        );
        for ty in ["PipeCancel", "Widget"] {
            if let Some(f) = findings.iter().find(|f| f["name"] == ty) {
                assert_eq!(f["confidence"], "perhaps", "{v}");
                assert!(
                    f["why"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|w| w.as_str().unwrap().contains("type references")),
                    "{v}"
                );
            }
        }
    }

    #[test]
    fn is_public_and_is_method_read_the_signature_words() {
        assert!(is_public("pub fn x()"));
        assert!(is_public("pub(crate) fn x()"));
        assert!(is_public("export function x()"));
        assert!(!is_public("fn x()"));
        assert!(is_method("fn get(&self) -> u8"));
        assert!(is_method("def get(self, key)"));
        assert!(!is_method("fn selfish()"));
    }

    #[test]
    fn dead_symbols_ranks_likely_functions_before_perhaps_types_and_truncates() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'apps/a.rs', 'h1'), (2, 'src/z.rs', 'h2'), (3, 'tests/t.rs', 'h3');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_type', 'EarlyType', 'type', 'struct EarlyType', 1, 1, 5),
                (2, 's_val', 'EARLY_VAL', 'value', 'const EARLY_VAL: u8', 1, 10, 10),
                (3, 's_fn_test', 'only_in_spec_fn', 'function', 'fn only_in_spec_fn()', 1, 15, 17),
                (4, 's_fn_unreach', 'unreach_fn', 'function', 'fn unreach_fn()', 1, 20, 22),
                (5, 's_fn_dead', 'likely_dead_fn', 'function', 'fn likely_dead_fn()', 2, 50, 55),
                (6, 's_test', 'check', 'function', 'fn check()', 3, 1, 3);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (4, 2, 51, 5, 'resolved'),
                (3, 3, 2, 6, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 2).unwrap();
        let names: Vec<&str> = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["likely_dead_fn", "EARLY_VAL"], "{v}");
        assert_eq!(v["truncated"], true, "{v}");
        // Counts reflect full untruncated totals.
        assert_eq!(v["counts"]["found"], 5, "{v}");
        assert_eq!(v["counts"]["likely"], 4, "{v}");
        assert_eq!(v["counts"]["perhaps"], 1, "{v}");
        assert_eq!(v["counts"]["unreferenced"], 3, "{v}");
        assert_eq!(v["counts"]["unreachable"], 1, "{v}");
        assert_eq!(v["counts"]["test_only"], 1, "{v}");

        // Full order check without truncation.
        let all = dead_symbols(&c, 10).unwrap();
        let all_names: Vec<&str> = all["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            all_names,
            vec![
                "likely_dead_fn",
                "EARLY_VAL",
                "unreach_fn",
                "only_in_spec_fn",
                "EarlyType",
            ],
            "{all}"
        );
    }

    #[test]
    fn dead_symbols_skips_scip_parameter_empty_name_and_module_marker_rows() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES (1, 'pkg/__init__.py', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'scip-python python pkg 0.1 pkg/mod.Cls#__init__().(self)', '', 'other', '', 1, 2, 2),
                (2, 'scip-python python pkg 0.1 pkg/mod.Cls#__init__().(data_path)', '', 'other', '', 1, 2, 2),
                (3, 'scip-python python pkg 0.1 pkg/__init__:', '', 'other', '', 1, 1, 1),
                (4, 'scip-python python pkg 0.1 pkg/mod.Cls#__init__().(param)', 'param', 'value', '', 1, 3, 3),
                (5, 'scip-python python pkg 0.1 pkg/mod.other_sym', 'other_sym', 'other', '', 1, 4, 4),
                (6, 'scip-python python pkg 0.1 pkg/mod.marker:', 'marker', 'value', '', 1, 5, 5),
                (7, 'scip-python python pkg 0.1 pkg/mod.ws', '   ', 'function', 'def ws():', 1, 6, 7),
                (8, 'scip-python python pkg 0.1 pkg/mod._real_dead().', '_real_dead', 'function', 'def _real_dead():', 1, 9, 10);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        let names: Vec<&str> = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["_real_dead"], "{v}");
        assert_eq!(v["counts"]["found"], 1, "{v}");
        assert_eq!(v["counts"]["unreferenced"], 1, "{v}");
        assert_eq!(v["counts"]["likely"], 1, "{v}");
        assert_eq!(v["counts"]["perhaps"], 0, "{v}");
    }

    #[test]
    fn jsx_and_tsx_pascal_case_components_are_perhaps_while_helpers_stay_likely() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'apps/launcher/src/DayCalendar.jsx', 'h1'),
                (2, 'apps/launcher/src/Panel.tsx', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_jsx_comp', 'DayCalendar', 'function', 'function DayCalendar()', 1, 1, 10),
                (2, 's_jsx_help', 'formatDay', 'function', 'function formatDay()', 1, 12, 16),
                (3, 's_tsx_comp', 'ActivityWeek', 'function', 'function ActivityWeek()', 2, 1, 10),
                (4, 's_tsx_help', 'rowKey', 'function', 'function rowKey()', 2, 12, 16);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        let findings = v["findings"].as_array().unwrap();
        let by_name = |name: &str| {
            findings
                .iter()
                .find(|f| f["name"] == name)
                .unwrap_or_else(|| panic!("missing finding for {name}: {v}"))
        };

        for comp in ["DayCalendar", "ActivityWeek"] {
            let f = by_name(comp);
            assert_eq!(f["confidence"], "perhaps", "{v}");
            assert!(
                f["why"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|w| w.as_str() == Some("JSX component tags are not tracked as call edges")),
                "{v}"
            );
        }
        for helper in ["formatDay", "rowKey"] {
            let f = by_name(helper);
            assert_eq!(f["confidence"], "likely", "{v}");
            assert!(f["why"].as_array().unwrap().is_empty(), "{v}");
        }
    }
}
