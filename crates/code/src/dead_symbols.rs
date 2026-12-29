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

use crate::dead_heuristics::{self, SourceCache};
use crate::origin;
use crate::query::{edges_rule, impact_in, impact_target, is_test_caller};
use anyhow::{Result, bail};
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
    /// Python signature marks this symbol as a method (`(method)` prefix or leading `cls` receiver).
    py_method_sig: bool,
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

/// Whether a Python symbol signature indicates a method (`(method)` prefix or first param `cls`).
fn is_python_method_signature(path: &str, signature: &str) -> bool {
    if !path.ends_with(".py") {
        return false;
    }
    let trimmed = signature.trim_start();
    if trimmed.starts_with("(method)") {
        return true;
    }
    let Some(open) = trimmed.find('(') else {
        return false;
    };
    let after = &trimmed[open + 1..];
    let first = after.split(',').next().unwrap_or(after);
    let first = first.split(')').next().unwrap_or(first);
    first.split(':').next().unwrap_or(first).trim() == "cls"
}

/// Whether a Python definition is plausibly a method rather than a module-level free function.
fn is_python_method(d: &Def, cache: &mut SourceCache<'_>) -> bool {
    if d.kind == "method" || d.method || d.py_method_sig {
        return true;
    }
    if d.kind != "function" {
        return false;
    }
    cache
        .get(&d.path)
        .is_some_and(|file| dead_heuristics::is_in_python_class(file, d.line))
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
                py_method_sig: is_python_method_signature(&path, &signature),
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
    "__post_init__",
    "__new__",
    "__del__",
    "__dir__",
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

/// Whether source-level framework/attribute/export heuristics promote a definition to a production root.
fn promote_source_root(d: &Def, cache: &mut SourceCache<'_>) -> bool {
    if d.path.ends_with(".rs") && d.kind == "function" {
        let Some(file) = cache.get(&d.path) else {
            return false;
        };
        return dead_heuristics::has_pyo3_fn_attr(file, d.line)
            || dead_heuristics::is_in_pymethods_impl(file, d.line)
            || file.wrap_pyfunction_names().contains(&d.name)
            || file.serde_clap_callbacks().contains(&d.name);
    }
    if dead_heuristics::is_js_ts_path(&d.path) {
        let Some(file) = cache.get(&d.path) else {
            return false;
        };
        if dead_heuristics::source_line_has_export(file, d.line) {
            return true;
        }
        if !dead_heuristics::is_nextjs_app_router_file(&d.path) {
            return false;
        }
        return dead_heuristics::file_default_exports(file, &d.name)
            || (dead_heuristics::APP_ROUTER_CONVENTIONS.contains(&d.name.as_str())
                && dead_heuristics::file_exports_convention(file, &d.name));
    }
    if d.path.ends_with(".py") && d.kind == "function" {
        let Some(file) = cache.get(&d.path) else {
            return false;
        };
        return dead_heuristics::has_pydantic_decorator(file, d.line);
    }
    false
}

/// Extra source- and graph-based `perhaps` reasons beyond [`possible_use`] (#1164, #1169).
fn heuristic_reasons(
    d: &Def,
    live_siblings: &HashSet<(&str, &str, &str, bool)>,
    py_refs: &dead_heuristics::PythonImplicitRefs,
    cache: &mut SourceCache<'_>,
) -> Vec<String> {
    let mut extra = Vec::new();
    if live_siblings.contains(&(d.path.as_str(), d.name.as_str(), d.kind.as_str(), d.method)) {
        extra.push("active sibling definition with same name is live".to_string());
    }
    if d.path.ends_with(".py") {
        if py_refs.mock_patched.contains(&d.name) {
            extra.push("referenced as a string in unittest.mock.patch".to_string());
        }
        if d.kind == "function" && py_refs.callback_targets.contains(&d.name) {
            extra.push("passed as a target= callback in Python".to_string());
        }
        if (d.kind == "function" || d.kind == "method")
            && py_refs.self_method_calls.contains(&d.name)
            && is_python_method(d, cache)
        {
            extra.push("called via self/cls.<method>() in Python source".to_string());
        }
    }
    if dead_heuristics::is_js_ts_path(&d.path)
        && d.kind == "value"
        && let Some(file) = cache.get(&d.path)
        && file.is_next_font_decl(d.line, &d.name)
    {
        extra.push("next/font declaration (used via .className/.variable)".to_string());
    }
    if d.path.ends_with(".rs")
        && let Some(file) = cache.get(&d.path)
    {
        if dead_heuristics::has_cfg_attr(file, d.line) {
            extra.push("gated by #[cfg(...)]".to_string());
        }
        if d.kind == "function" && dead_heuristics::is_in_trait_impl(file, d.line) {
            extra.push("implements a Rust trait".to_string());
        }
        if d.kind == "value"
            && d.scip.contains('#')
            && let Some(derived) = dead_heuristics::enclosing_derived_field_trait(file, d.line)
        {
            extra.push(format!("field or variant of #[derive({derived})] type"));
        }
    }
    extra
}

/// Filters and pagination for [`dead_symbols_with`].
#[derive(Debug, Clone)]
pub struct DeadSymbolsOptions {
    /// Repo-relative path prefix filter (`\` normalized to `/`, leading `./` stripped).
    pub path: Option<String>,
    /// Confidence filter: `"likely"` or `"perhaps"`.
    pub confidence: Option<String>,
    /// Status filter: `"unreferenced"`, `"unreachable"`, or `"test-only"`.
    pub status: Option<String>,
    /// Maximum number of findings returned.
    pub limit: usize,
    /// Number of ranked findings skipped before taking `limit`.
    pub offset: usize,
}

impl Default for DeadSymbolsOptions {
    fn default() -> Self {
        Self {
            path: None,
            confidence: None,
            status: None,
            limit: 200,
            offset: 0,
        }
    }
}

/// Normalize a repo-relative path prefix for dead-symbol filtering: converts `\` to `/`,
/// strips leading `./` segments, and records whether a trailing `/` requires a directory match.
fn normalize_path_prefix(raw: &str) -> Option<(String, bool)> {
    let norm = raw.trim().replace('\\', "/");
    let mut s = norm.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    if s.is_empty() || s == "." {
        return None;
    }
    let dir_only = s.ends_with('/');
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some((trimmed.to_string(), dir_only))
}

fn path_matches_prefix(file_path: &str, prefix: &str, dir_only: bool) -> bool {
    if dir_only {
        file_path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
    } else {
        file_path == prefix
            || file_path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Definitions no production root reaches, with the test-only and unreferenced split and a confidence per finding.
/// `limit` caps the list; the counts cover all of it.
pub fn dead_symbols(c: &Connection, limit: usize) -> Result<Value> {
    dead_symbols_with(
        c,
        &DeadSymbolsOptions {
            limit,
            ..DeadSymbolsOptions::default()
        },
    )
}

/// Filtered and paginated variant of [`dead_symbols`]. Filters are applied before `offset`/`limit`,
/// and `counts` covers every finding that matches the filters.
pub fn dead_symbols_with(c: &Connection, opts: &DeadSymbolsOptions) -> Result<Value> {
    let conf_filter = match opts
        .confidence
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some("likely") => Some("likely"),
        Some("perhaps") => Some("perhaps"),
        Some(other) => {
            bail!("invalid `confidence` filter {other:?}: expected \"likely\" or \"perhaps\"")
        }
    };
    let status_filter = match opts
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some("unreferenced") => Some("unreferenced"),
        Some("unreachable") => Some("unreachable"),
        Some("test-only") => Some("test-only"),
        Some(other) => bail!(
            "invalid `status` filter {other:?}: expected \"unreferenced\", \"unreachable\", or \"test-only\""
        ),
    };
    let path_filter = opts.path.as_deref().and_then(normalize_path_prefix);

    let defs = load_defs(c)?;
    let links = load_links(c, &defs)?;
    let (name_only, guessed) = name_only_evidence(c)?;
    let root_buf = dead_heuristics::load_root(c);
    let mut cache = SourceCache::new(root_buf.as_deref());
    let mut prod_roots: HashSet<i64> = defs
        .iter()
        .filter(|(id, d)| {
            !d.test && (is_entry_point(d) || is_implicit_hook(d) || links.module_prod.contains(*id))
        })
        .map(|(id, _)| *id)
        .collect();
    let mut live = reach(prod_roots.iter().copied(), &links.calls);

    if cache.has_root() {
        let mut promoted = false;
        let mut maybe_roots: Vec<i64> = defs
            .iter()
            .filter(|(id, d)| !d.test && !live.contains(id) && !is_scip_noise(d))
            .map(|(id, _)| *id)
            .collect();
        maybe_roots
            .sort_unstable_by(|a, b| (defs[a].path.as_str(), a).cmp(&(defs[b].path.as_str(), b)));
        for id in maybe_roots {
            if promote_source_root(&defs[&id], &mut cache) {
                prod_roots.insert(id);
                promoted = true;
            }
        }
        if promoted {
            live = reach(prod_roots.iter().copied(), &links.calls);
        }
    }

    let test_roots = defs
        .iter()
        .filter(|(id, d)| d.test || links.module_test.contains(*id))
        .map(|(id, _)| *id);
    let test_reach = reach(test_roots, &links.calls);

    let mut ids: Vec<i64> = defs
        .iter()
        .filter(|(id, d)| !d.test && !live.contains(id) && !is_scip_noise(d))
        .map(|(id, _)| *id)
        .collect();
    ids.sort_unstable_by(|a, b| (defs[a].path.as_str(), a).cmp(&(defs[b].path.as_str(), b)));

    let live_siblings: HashSet<(&str, &str, &str, bool)> = live
        .iter()
        .filter_map(|id| defs.get(id))
        .filter(|d| !d.test)
        .map(|d| (d.path.as_str(), d.name.as_str(), d.kind.as_str(), d.method))
        .collect();
    let py_refs = if cache.has_root() && ids.iter().any(|id| defs[id].path.ends_with(".py")) {
        dead_heuristics::scan_python_implicit_refs(c, &cache)
    } else {
        dead_heuristics::PythonImplicitRefs::default()
    };

    let mut why_map: HashMap<i64, Vec<String>> = HashMap::with_capacity(ids.len());
    for &id in &ids {
        let d = &defs[&id];
        let mut why = possible_use(d, &name_only, guessed.contains(&id));
        why.extend(heuristic_reasons(d, &live_siblings, &py_refs, &mut cache));
        why_map.insert(id, why);
    }

    // Propagate `perhaps` from callers to `unreachable` callees so private helpers/constants
    // used only by possibly-live code (trait methods, #[cfg] items, mocked functions) are not
    // reported as `likely` dead.
    let mut perhaps_queue: VecDeque<i64> = ids
        .iter()
        .copied()
        .filter(|id| !why_map[id].is_empty())
        .collect();
    let mut perhaps_seen: HashSet<i64> = perhaps_queue.iter().copied().collect();
    while let Some(caller) = perhaps_queue.pop_front() {
        for &callee in links.calls.get(&caller).into_iter().flatten() {
            if !why_map.contains_key(&callee) || !links.referenced.contains(&callee) {
                continue;
            }
            if let Some(why) = why_map.get_mut(&callee)
                && perhaps_seen.insert(callee)
            {
                why.push("called only from possibly-live code".to_string());
                perhaps_queue.push_back(callee);
            }
        }
    }

    let (mut likely, mut perhaps, mut unreferenced, mut unreachable, mut test_only) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut dedup: HashMap<(&str, i64, &str, &str, &str), Vec<String>> = HashMap::new();
    for id in &ids {
        let d = &defs[id];
        if let Some((ref prefix, dir_only)) = path_filter
            && !path_matches_prefix(&d.path, prefix, dir_only)
        {
            continue;
        }
        let status = if test_reach.contains(id) {
            "test-only"
        } else if links.referenced.contains(id) {
            "unreachable"
        } else {
            "unreferenced"
        };
        if let Some(want) = status_filter
            && status != want
        {
            continue;
        }
        let why = why_map.remove(id).unwrap_or_default();
        let entry = dedup
            .entry((
                d.path.as_str(),
                d.line,
                d.name.as_str(),
                d.kind.as_str(),
                status,
            ))
            .or_default();
        for w in why {
            if !entry.contains(&w) {
                entry.push(w);
            }
        }
    }
    let mut ranked = Vec::with_capacity(dedup.len());
    for ((path, line, name, kind, status), why) in dedup {
        let is_likely = why.is_empty();
        let conf = if is_likely { "likely" } else { "perhaps" };
        if let Some(want) = conf_filter
            && conf != want
        {
            continue;
        }
        if is_likely {
            likely += 1;
        } else {
            perhaps += 1;
        }
        match status {
            "test-only" => test_only += 1,
            "unreachable" => unreachable += 1,
            _ => unreferenced += 1,
        }
        let key = (
            u8::from(!is_likely),
            status_rank(status),
            u8::from(kind != "function"),
            kind,
            path,
            line,
            name,
        );
        let f = json!({
            "name": name,
            "kind": kind,
            "path": path,
            "line": line,
            "status": status,
            "confidence": if is_likely { "likely" } else { "perhaps" },
            "why": why,
        });
        ranked.push((key, f));
    }
    let filtered_total = ranked.len();
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    let findings: Vec<Value> = ranked
        .into_iter()
        .skip(opts.offset)
        .take(opts.limit)
        .map(|(_, f)| f)
        .collect();
    let truncated = opts.offset.saturating_add(findings.len()) < filtered_total;
    Ok(json!({
        "origin": origin(c)?,
        "findings": findings,
        "counts": {
            "found": filtered_total, "likely": likely, "perhaps": perhaps,
            "unreferenced": unreferenced, "unreachable": unreachable, "test_only": test_only,
        },
        "offset": opts.offset,
        "limit": opts.limit,
        "truncated": truncated,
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
        .query_map(
            params![sym_name, i64::try_from(limit).unwrap_or(i64::MAX)],
            |r| {
                Ok(json!({
                    "name": r.get::<_, String>(2)?,
                    "path": r.get::<_, String>(0)?.replace('\\', "/"),
                    "line": r.get::<_, i64>(1)?,
                    "confidence": "perhaps",
                    "why": format!("unresolved call named `{sym_name}`"),
                }))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    for &id in &seeds {
        for mut guess in edges_rule(c, id, limit) {
            guess["confidence"] = json!("likely");
            guess["why"] = json!("name-only guess in the graph");
            possible.push(guess);
        }
    }
    possible.truncate(limit);

    // Walk callees of the cut to find the maximal closed orphan set (handles visit order and cycles).
    let seeds_set: HashSet<i64> = seeds.iter().copied().collect();
    let mut candidate: HashSet<i64> = HashSet::new();
    let mut via_map: HashMap<i64, i64> = HashMap::new();
    let mut callees_of: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut queue: VecDeque<i64> = seeds.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
        let callees: Vec<i64> = c
            .prepare_cached(
                "SELECT DISTINCT symbol_id FROM refs WHERE caller_id = ?1 AND symbol_id != ?1",
            )?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut next_callees = Vec::new();
        for d_id in callees {
            let Some(d) = defs.get(&d_id) else { continue };
            // Skip seeds, SCIP metadata noise, roots (public/exported, `main`, test definitions),
            // and implicit lifecycle hooks so they are neither reported as orphaned nor cascaded into their callees.
            if seeds_set.contains(&d_id)
                || is_scip_noise(d)
                || d.test
                || is_entry_point(d)
                || is_implicit_hook(d)
            {
                continue;
            }
            next_callees.push(d_id);
            if candidate.insert(d_id) {
                via_map.insert(d_id, id);
                queue.push_back(d_id);
            }
        }
        callees_of.insert(id, next_callees);
    }

    // Any candidate with a file-level use or a caller outside `seeds ∪ candidate` stays alive,
    // along with every candidate reachable from it.
    let mut kept: HashSet<i64> = HashSet::new();
    let mut kept_queue: VecDeque<i64> = VecDeque::new();
    for &d_id in &candidate {
        let callers: Vec<Option<i64>> = c
            .prepare_cached("SELECT DISTINCT caller_id FROM refs WHERE symbol_id = ?1")?
            .query_map([d_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let has_external = callers.iter().any(|caller| {
            !matches!(caller, Some(x) if *x == d_id || seeds_set.contains(x) || candidate.contains(x))
        });
        if has_external && kept.insert(d_id) {
            kept_queue.push_back(d_id);
        }
    }
    while let Some(id) = kept_queue.pop_front() {
        for &d_id in callees_of.get(&id).into_iter().flatten() {
            if kept.insert(d_id) {
                kept_queue.push_back(d_id);
            }
        }
    }

    let mut seen_orphans: HashSet<(&str, i64, &str, &str)> = HashSet::new();
    let mut orphaned = Vec::new();
    let mut orphan_ids: Vec<i64> = candidate.difference(&kept).copied().collect();
    orphan_ids.sort_unstable();
    for d_id in orphan_ids {
        let Some(d) = defs.get(&d_id) else { continue };
        if seen_orphans.insert((d.path.as_str(), d.line, d.name.as_str(), d.kind.as_str())) {
            let why = possible_use(d, &name_only, guessed.contains(&d_id));
            let mut item = finding(d, "orphaned", &why);
            if let Some(via_id) = via_map.get(&d_id)
                && let Some(via_def) = defs.get(via_id)
            {
                item["via"] = json!(via_def.name);
            }
            orphaned.push((d.path.clone(), d.line, item));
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
        // `dead_b` is unreachable and called only by `dead_a`, so `perhaps` propagates to it too (#1164).
        let dead_b = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "dead_b")
            .unwrap();
        assert_eq!(dead_b["confidence"], "perhaps", "{v}");
        assert!(
            has_why(dead_b, "called only from possibly-live code"),
            "{v}"
        );
        assert_eq!(v["counts"]["perhaps"], 2, "{v}");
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

    #[test]
    fn trace_cut_skips_scip_noise_and_does_not_cascade_through_it() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES (1, 'pkg/__init__.py', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'scip-python python pkg 0.1 pkg/mod.entry().', 'entry', 'function', 'def entry():', 1, 10, 12),
                (2, 'scip-python python pkg 0.1 pkg/mod.entry().(self)', '', 'other', '', 1, 10, 10),
                (3, 'scip-python python pkg 0.1 pkg/__init__:', '', 'other', '', 1, 1, 1),
                (4, 'scip-python python pkg 0.1 pkg/mod.behind_noise().', '_behind_noise', 'function', 'def _behind_noise():', 1, 20, 22),
                (5, 'scip-python python pkg 0.1 pkg/mod._real_orphan().', '_real_orphan', 'function', 'def _real_orphan():', 1, 30, 32);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 11, 1, 'resolved'),
                (3, 1, 11, 1, 'resolved'),
                (4, 1, 1, 3, 'resolved'),
                (5, 1, 12, 1, 'resolved');
            ",
        )
        .unwrap();

        let v = trace_cut(&c, Path::new("unused.db"), "entry", 3, 50).unwrap();
        let names: Vec<&str> = v["orphaned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["_real_orphan"], "{v}");
        assert_eq!(v["counts"]["orphaned"], 1, "{v}");
    }

    #[test]
    fn duplicate_symbol_rows_are_deduped_in_dead_symbols_and_trace_cut() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/app.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_live', 'live', 'function', 'pub fn live()', 1, 1, 5),
                (2, 's_dead_1', 'dup_dead', 'function', 'fn dup_dead()', 1, 10, 12),
                (3, 's_dead_2', 'dup_dead', 'function', 'fn dup_dead()', 1, 10, 12),
                (4, 's_orph_1', 'dup_orphan', 'function', 'fn dup_orphan()', 1, 20, 22),
                (5, 's_orph_2', 'dup_orphan', 'function', 'fn dup_orphan()', 1, 20, 22);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (4, 1, 2, 1, 'resolved'),
                (5, 1, 2, 1, 'resolved');
            ",
        )
        .unwrap();

        let dead = dead_symbols(&c, 50).unwrap();
        let dead_names: Vec<&str> = dead["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert_eq!(dead_names, vec!["dup_dead"], "{dead}");
        assert_eq!(dead["counts"]["found"], 1, "{dead}");
        assert_eq!(dead["counts"]["likely"], 1, "{dead}");
        assert_eq!(dead["counts"]["unreferenced"], 1, "{dead}");

        let cut = trace_cut(&c, Path::new("unused.db"), "live", 3, 50).unwrap();
        let orphan_names: Vec<&str> = cut["orphaned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["name"].as_str().unwrap())
            .collect();
        assert_eq!(orphan_names, vec!["dup_orphan"], "{cut}");
        assert_eq!(cut["counts"]["orphaned"], 1, "{cut}");
    }

    fn db_with_root(root: &Path) -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute("INSERT INTO meta VALUES ('origin', 'resolved')", [])
            .unwrap();
        c.execute(
            "INSERT INTO meta VALUES ('root', ?1)",
            [root.to_string_lossy().as_ref()],
        )
        .unwrap();
        c
    }

    fn finding_by<'a>(v: &'a Value, name: &str, line: i64) -> Option<&'a Value> {
        v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name && f["line"] == line)
    }

    fn has_why(f: &Value, needle: &str) -> bool {
        f["why"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains(needle)))
    }

    #[test]
    fn perhaps_propagates_transitively_to_unreachable_callees() {
        // No `meta root`: pure graph propagation.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/bot.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_hook', 'default', 'function', 'fn default() -> Self', 1, 1, 3),
                (2, 's_helper', 'sub_args_for_job', 'function', 'fn sub_args_for_job()', 1, 5, 7),
                (3, 's_const', 'TELEGRAM_MAX_MESSAGE_CHARS', 'value', 'const TELEGRAM_MAX_MESSAGE_CHARS: usize', 1, 9, 9),
                (4, 's_dead_root', 'truly_dead', 'function', 'fn truly_dead()', 1, 11, 13),
                (5, 's_dead_leaf', 'truly_dead_leaf', 'function', 'fn truly_dead_leaf()', 1, 15, 17);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 2, 1, 'resolved'),
                (3, 1, 6, 2, 'resolved'),
                (5, 1, 12, 4, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        for (name, line) in [("sub_args_for_job", 5), ("TELEGRAM_MAX_MESSAGE_CHARS", 9)] {
            let f = finding_by(&v, name, line).unwrap_or_else(|| panic!("missing {name}: {v}"));
            assert_eq!(f["status"], "unreachable", "{v}");
            assert_eq!(f["confidence"], "perhaps", "{v}");
            assert!(has_why(f, "called only from possibly-live code"), "{v}");
        }
        // Negative: callees of a `likely` dead caller stay `likely`.
        let leaf = finding_by(&v, "truly_dead_leaf", 15).unwrap();
        assert_eq!(leaf["status"], "unreachable", "{v}");
        assert_eq!(leaf["confidence"], "likely", "{v}");
    }

    #[test]
    fn cfg_sibling_live_and_cfg_attr_downgrade_to_perhaps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/plat.rs"),
            "fn main() { os_call(); }
#[cfg(unix)]
fn os_call() {}
#[cfg(windows)]
fn os_call() {}
#[cfg(feature = \"extra\")]
fn gated_only() {}
fn plain_dead() {}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/plat.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_main', 'main', 'function', 'fn main()', 1, 1, 1),
                (2, 's_os_u', 'os_call', 'function', 'fn os_call()', 1, 3, 3),
                (3, 's_os_w', 'os_call', 'function', 'fn os_call()', 1, 5, 5),
                (4, 's_gated', 'gated_only', 'function', 'fn gated_only()', 1, 7, 7),
                (5, 's_plain', 'plain_dead', 'function', 'fn plain_dead()', 1, 8, 8);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 1, 1, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        let win_os = finding_by(&v, "os_call", 5).expect("inactive cfg sibling");
        assert_eq!(win_os["confidence"], "perhaps", "{v}");
        assert!(has_why(win_os, "active sibling definition"), "{v}");
        assert!(has_why(win_os, "gated by #[cfg(...)]"), "{v}");

        let gated = finding_by(&v, "gated_only", 7).expect("gated_only");
        assert_eq!(gated["confidence"], "perhaps", "{v}");
        assert!(has_why(gated, "gated by #[cfg(...)]"), "{v}");

        let plain = finding_by(&v, "plain_dead", 8).expect("plain_dead");
        assert_eq!(plain["confidence"], "likely", "{v}");
    }

    #[test]
    fn rust_trait_impl_methods_and_callees_are_perhaps_while_inherent_impl_stays_likely() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/traits.rs"),
            "struct S;
trait MyTrait { fn run(); }
impl MyTrait for S {
    fn run() {
        trait_helper();
    }
}
fn trait_helper() {}
impl<T: for<'a> Fn(&'a u8)> Generic<T> {
    fn inherent_hrtb() {}
}
fn free_after_trait() {}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/traits.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_run', 'run', 'function', 'fn run()', 1, 4, 6),
                (2, 's_th', 'trait_helper', 'function', 'fn trait_helper()', 1, 8, 8),
                (3, 's_hrtb', 'inherent_hrtb', 'function', 'fn inherent_hrtb()', 1, 10, 10),
                (4, 's_free', 'free_after_trait', 'function', 'fn free_after_trait()', 1, 12, 12);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 5, 1, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        let run = finding_by(&v, "run", 4).unwrap();
        assert_eq!(run["confidence"], "perhaps", "{v}");
        assert!(has_why(run, "implements a Rust trait"), "{v}");

        let helper = finding_by(&v, "trait_helper", 8).unwrap();
        assert_eq!(helper["confidence"], "perhaps", "{v}");
        assert!(
            has_why(helper, "called only from possibly-live code"),
            "{v}"
        );

        // Negative: HRTB `for<'a>` inside generic params is an inherent impl, not a trait impl.
        assert_eq!(
            finding_by(&v, "inherent_hrtb", 10).unwrap()["confidence"],
            "likely",
            "{v}"
        );
        assert_eq!(
            finding_by(&v, "free_after_trait", 12).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn rust_serde_clap_derives_and_callbacks_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/cfg.rs"),
            "#[derive(
    Debug,
    Deserialize,
)]
struct Config {
    #[serde(default = \"default_port\")]
    port: u16,
}
#[derive(Debug, Clone)]
struct Plain {
    unused_field: u8,
}
fn default_port() -> u16 {
    port_helper()
}
fn port_helper() -> u16 { 8080 }
#[derive(Parser)]
struct Cli {
    #[arg(long, value_parser = parse_mode)]
    mode: String,
}
fn parse_mode(s: &str) -> Result<String, String> { Ok(s.into()) }
// #[serde(default = \"commented_cb\")]
fn commented_cb() {}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/cfg.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer cargo p 0.1 cfg/Config#port.', 'port', 'value', 'port: u16', 1, 7, 7),
                (2, 'rust-analyzer cargo p 0.1 cfg/Plain#unused_field.', 'unused_field', 'value', 'unused_field: u8', 1, 11, 11),
                (3, 's_dp', 'default_port', 'function', 'fn default_port() -> u16', 1, 13, 15),
                (4, 's_ph', 'port_helper', 'function', 'fn port_helper() -> u16', 1, 16, 16),
                (5, 'rust-analyzer cargo p 0.1 cfg/Cli#mode.', 'mode', 'value', 'mode: String', 1, 20, 20),
                (6, 's_pm', 'parse_mode', 'function', 'fn parse_mode(s: &str)', 1, 22, 22),
                (7, 's_cc', 'commented_cb', 'function', 'fn commented_cb()', 1, 24, 24);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (4, 1, 14, 3, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        let port = finding_by(&v, "port", 7).unwrap();
        assert_eq!(port["confidence"], "perhaps", "{v}");
        assert!(has_why(port, "Deserialize"), "{v}");

        let mode = finding_by(&v, "mode", 20).unwrap();
        assert_eq!(mode["confidence"], "perhaps", "{v}");
        assert!(has_why(mode, "Parser"), "{v}");

        // Negative: `#[derive(Debug, Clone)]` does not downgrade struct fields.
        assert_eq!(
            finding_by(&v, "unused_field", 11).unwrap()["confidence"],
            "likely",
            "{v}"
        );

        // Promoted to prod_roots: `default_port`, its callee `port_helper`, and `parse_mode` are live.
        assert!(finding_by(&v, "default_port", 13).is_none(), "{v}");
        assert!(finding_by(&v, "port_helper", 16).is_none(), "{v}");
        assert!(finding_by(&v, "parse_mode", 22).is_none(), "{v}");

        // Negative: callback mentioned only inside a `//` comment is NOT promoted.
        assert_eq!(
            finding_by(&v, "commented_cb", 24).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn pyo3_roots_keep_functions_methods_and_helpers_live() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/py.rs"),
            "#[pymodule]
fn my_mod() {
    m.add_function(wrap_pyfunction!(wrapped_fn, m));
}
#[pyfunction]
fn py_fn() { py_helper(); }
fn py_helper() {}
fn wrapped_fn() {}
#[pymethods]
impl PyObj {
    fn exposed(&self) {}
}
fn not_pyo3() {}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/py.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_mod', 'my_mod', 'function', 'fn my_mod()', 1, 2, 4),
                (2, 's_fn', 'py_fn', 'function', 'fn py_fn()', 1, 6, 6),
                (3, 's_help', 'py_helper', 'function', 'fn py_helper()', 1, 7, 7),
                (4, 's_wrap', 'wrapped_fn', 'function', 'fn wrapped_fn()', 1, 8, 8),
                (5, 's_exp', 'exposed', 'function', 'fn exposed(&self)', 1, 11, 11),
                (6, 's_dead', 'not_pyo3', 'function', 'fn not_pyo3()', 1, 13, 13);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (3, 1, 6, 2, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        for (name, line) in [
            ("my_mod", 2),
            ("py_fn", 6),
            ("py_helper", 7),
            ("wrapped_fn", 8),
            ("exposed", 11),
        ] {
            assert!(
                finding_by(&v, name, line).is_none(),
                "{name} should be live: {v}"
            );
        }
        assert_eq!(
            finding_by(&v, "not_pyo3", 13).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn nextjs_app_router_exports_and_missing_export_signature_are_promoted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("app/api/items")).unwrap();
        std::fs::write(
            dir.path().join("app/api/items/route.ts"),
            "export async function GET() { return formatResp(); }
function formatResp() { return 1; }
function POST() { return 2; }
async function DELETE() { return 3; }
export { DELETE };
function unusedRouteHelper() { return 4; }
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'app/api/items/route.ts', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_get', 'GET', 'function', 'function GET()', 1, 1, 1),
                (2, 's_fmt', 'formatResp', 'function', 'function formatResp()', 1, 2, 2),
                (3, 's_post', 'POST', 'function', 'function POST()', 1, 3, 3),
                (4, 's_del', 'DELETE', 'function', 'function DELETE()', 1, 4, 4),
                (5, 's_dead', 'unusedRouteHelper', 'function', 'function unusedRouteHelper()', 1, 6, 6);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 1, 1, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        assert!(finding_by(&v, "GET", 1).is_none(), "{v}");
        assert!(finding_by(&v, "formatResp", 2).is_none(), "{v}");
        assert!(finding_by(&v, "DELETE", 4).is_none(), "{v}");
        // Negative: unexported `POST` and uncalled helper remain `likely` dead.
        assert_eq!(
            finding_by(&v, "POST", 3).unwrap()["confidence"],
            "likely",
            "{v}"
        );
        assert_eq!(
            finding_by(&v, "unusedRouteHelper", 6).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn pydantic_validators_are_roots_and_plain_methods_stay_candidates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/models.py"),
            "class User:
    @field_validator(
        'email',
    )
    @classmethod
    def _check_email(cls, v):
        return _norm(v)
    def _norm(v):
        return v
    @computed_field
    @property
    def _full(self):
        return ''
    @property
    def _plain(self):
        return ''
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/models.py', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_chk', '_check_email', 'function', 'def _check_email(cls, v):', 1, 6, 7),
                (2, 's_norm', '_norm', 'function', 'def _norm(v):', 1, 8, 9),
                (3, 's_full', '_full', 'function', 'def _full(self):', 1, 12, 13),
                (4, 's_plain', '_plain', 'function', 'def _plain(self):', 1, 16, 17);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 7, 1, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        assert!(finding_by(&v, "_check_email", 6).is_none(), "{v}");
        assert!(finding_by(&v, "_norm", 8).is_none(), "{v}");
        assert!(finding_by(&v, "_full", 12).is_none(), "{v}");
        // Negative: plain `@property` without `@computed_field` is not promoted.
        assert!(finding_by(&v, "_plain", 16).is_some(), "{v}");
    }

    #[test]
    fn unittest_mock_patch_targets_downgrade_python_candidates_and_propagate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        std::fs::write(
            dir.path().join("src/svc.py"),
            "def _patched_fn():
    return _patched_helper()
def _patched_helper():
    return 1
def _obj_patched():
    return 2
def _unpatched():
    return 3
",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("tests/test_svc.py"),
            "from unittest.mock import patch
# patch('src.svc._unpatched')
with patch('src.svc._patched_fn'), patch.object(svc, '_obj_patched'):
    pass
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/svc.py', 'h1'),
                (2, 'tests/test_svc.py', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_p', '_patched_fn', 'function', 'def _patched_fn():', 1, 1, 2),
                (2, 's_ph', '_patched_helper', 'function', 'def _patched_helper():', 1, 3, 4),
                (3, 's_obj', '_obj_patched', 'function', 'def _obj_patched():', 1, 5, 6),
                (4, 's_u', '_unpatched', 'function', 'def _unpatched():', 1, 7, 8);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 2, 1, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        for (name, line) in [("_patched_fn", 1), ("_obj_patched", 5)] {
            let f = finding_by(&v, name, line).unwrap();
            assert_eq!(f["confidence"], "perhaps", "{v}");
            assert!(has_why(f, "unittest.mock.patch"), "{v}");
        }
        let ph = finding_by(&v, "_patched_helper", 3).unwrap();
        assert_eq!(ph["confidence"], "perhaps", "{v}");
        assert!(has_why(ph, "called only from possibly-live code"), "{v}");
        // Negative: only mentioned in a comment -> stays `likely`.
        assert_eq!(
            finding_by(&v, "_unpatched", 7).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn dead_symbols_with_filters_and_paginates_before_slicing() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/mcp/a.rs', 'h1'),
                (2, 'src/mcp_shared.rs', 'h2'),
                (3, 'tests/t.rs', 'h3'),
                (4, 'src/mcp/sub/b.py', 'h4');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's1', 'dead_mcp_1', 'function', 'fn dead_mcp_1()', 1, 1, 3),
                (2, 's2', 'dead_mcp_2', 'function', 'fn dead_mcp_2()', 1, 5, 7),
                (3, 's3', 'unreach_mcp', 'function', 'fn unreach_mcp()', 1, 9, 11),
                (4, 's4', 'only_test_mcp', 'function', 'fn only_test_mcp()', 1, 13, 15),
                (5, 's5', 'shared_dead', 'function', 'fn shared_dead()', 2, 1, 3),
                (6, 's6', 't_fn', 'function', 'fn t_fn()', 3, 1, 3),
                (7, 's7', 'py_helper', 'function', 'def py_helper():', 4, 1, 3);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (3, 1, 2, 1, 'resolved'),
                (4, 3, 2, 6, 'resolved');
            ",
        )
        .unwrap();

        fn names(v: &Value) -> Vec<&str> {
            v["findings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["name"].as_str().unwrap())
                .collect()
        }

        // Boundary-aware path prefix: `./src\mcp` matches `src/mcp/...` and NOT `src/mcp_shared.rs`.
        let by_path = dead_symbols_with(
            &c,
            &DeadSymbolsOptions {
                path: Some(r"./src\mcp".into()),
                ..DeadSymbolsOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            names(&by_path),
            vec![
                "dead_mcp_1",
                "dead_mcp_2",
                "unreach_mcp",
                "only_test_mcp",
                "py_helper"
            ],
            "{by_path}"
        );
        assert_eq!(by_path["counts"]["found"], 5);
        assert_eq!(by_path["counts"]["likely"], 4);
        assert_eq!(by_path["counts"]["perhaps"], 1);
        assert_eq!(by_path["counts"]["unreferenced"], 3);
        assert_eq!(by_path["counts"]["unreachable"], 1);
        assert_eq!(by_path["counts"]["test_only"], 1);
        assert_eq!(by_path["offset"], 0);
        assert_eq!(by_path["limit"], 200);
        assert_eq!(by_path["truncated"], false);

        // Trailing slash normalizes cleanly to directory prefix.
        let by_dir = dead_symbols_with(
            &c,
            &DeadSymbolsOptions {
                path: Some("src/mcp/".into()),
                confidence: Some("likely".into()),
                status: Some("unreferenced".into()),
                limit: 1,
                offset: 1,
            },
        )
        .unwrap();
        assert_eq!(names(&by_dir), vec!["dead_mcp_2"], "{by_dir}");
        assert_eq!(by_dir["counts"]["found"], 2);
        assert_eq!(by_dir["counts"]["likely"], 2);
        assert_eq!(by_dir["counts"]["perhaps"], 0);
        assert_eq!(by_dir["offset"], 1);
        assert_eq!(by_dir["limit"], 1);
        assert_eq!(by_dir["truncated"], false);

        let page1 = dead_symbols_with(
            &c,
            &DeadSymbolsOptions {
                path: Some("src/mcp".into()),
                limit: 2,
                offset: 0,
                ..DeadSymbolsOptions::default()
            },
        )
        .unwrap();
        assert_eq!(names(&page1), vec!["dead_mcp_1", "dead_mcp_2"]);
        assert_eq!(page1["counts"]["found"], 5);
        assert_eq!(page1["truncated"], true);

        let page2 = dead_symbols_with(
            &c,
            &DeadSymbolsOptions {
                path: Some("src/mcp".into()),
                limit: 2,
                offset: 2,
                ..DeadSymbolsOptions::default()
            },
        )
        .unwrap();
        assert_eq!(names(&page2), vec!["unreach_mcp", "only_test_mcp"]);
        assert_eq!(page2["truncated"], true);

        let page3 = dead_symbols_with(
            &c,
            &DeadSymbolsOptions {
                path: Some("src/mcp".into()),
                limit: 2,
                offset: 4,
                ..DeadSymbolsOptions::default()
            },
        )
        .unwrap();
        assert_eq!(names(&page3), vec!["py_helper"]);
        assert_eq!(page3["truncated"], false);

        let past_end = dead_symbols_with(
            &c,
            &DeadSymbolsOptions {
                path: Some("src/mcp".into()),
                limit: 2,
                offset: 10,
                ..DeadSymbolsOptions::default()
            },
        )
        .unwrap();
        assert!(past_end["findings"].as_array().unwrap().is_empty());
        assert_eq!(past_end["counts"]["found"], 5);
        assert_eq!(past_end["truncated"], false);

        // Exact file path matches only that file.
        let by_file = dead_symbols_with(
            &c,
            &DeadSymbolsOptions {
                path: Some("src/mcp_shared.rs".into()),
                ..DeadSymbolsOptions::default()
            },
        )
        .unwrap();
        assert_eq!(names(&by_file), vec!["shared_dead"]);

        // Invalid confidence or status values return clear errors.
        assert!(
            dead_symbols_with(
                &c,
                &DeadSymbolsOptions {
                    confidence: Some("maybe".into()),
                    ..DeadSymbolsOptions::default()
                },
            )
            .unwrap_err()
            .to_string()
            .contains("confidence")
        );
        assert!(
            dead_symbols_with(
                &c,
                &DeadSymbolsOptions {
                    status: Some("dead".into()),
                    ..DeadSymbolsOptions::default()
                },
            )
            .unwrap_err()
            .to_string()
            .contains("status")
        );
    }

    #[test]
    fn quote_char_literal_does_not_desync_serde_attr_scan() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/cfg.rs"),
            "fn quote_char() -> char {
    let q = '\"';
    let _b = b'\"';
    q
}
struct Opts {
    #[arg(value_delimiter = '\"')]
    #[serde(default = \"my_fn\")]
    items: String,
}
fn my_fn() -> String {
    String::new()
}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/cfg.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_my', 'my_fn', 'function', 'fn my_fn() -> String', 1, 11, 13);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        assert!(finding_by(&v, "my_fn", 11).is_none(), "{v}");
    }

    #[test]
    fn trait_impl_header_handles_where_hrtb_and_arrow_in_generics() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/impls.rs"),
            "struct Foo<A, B = ()>(A, B);
trait MyTrait { fn live(&self); }
impl<F> Foo<F> where F: for<'a> Fn(&'a str) {
    fn dead_where(&self) {}
}
impl<A: Fn() -> i32, B: for<'a> Fn(&'a str)> Foo<A, B> {
    fn dead_arrow(&self) {}
}
impl<T: Fn() -> i32> MyTrait for Foo<T> {
    fn live(&self) {}
}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/impls.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_w', 'dead_where', 'function', 'fn dead_where()', 1, 4, 4),
                (2, 's_a', 'dead_arrow', 'function', 'fn dead_arrow()', 1, 7, 7),
                (3, 's_l', 'live', 'function', 'fn live()', 1, 10, 10);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        for (name, line) in [("dead_where", 4), ("dead_arrow", 7)] {
            let f = finding_by(&v, name, line).unwrap();
            assert_eq!(f["confidence"], "likely", "{name} should be likely: {v}");
        }
        let live = finding_by(&v, "live", 10).unwrap();
        assert_eq!(live["confidence"], "perhaps", "{v}");
        assert!(has_why(live, "implements a Rust trait"), "{v}");
    }

    #[test]
    fn nextjs_app_router_default_export_and_multiline_named_exports() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("app/api/x")).unwrap();
        std::fs::write(
            dir.path().join("app/page.tsx"),
            "function HomePage() { return null; }
export default HomePage;
function UnusedPageHelper() { return null; }
",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("app/api/x/route.ts"),
            "function GET() { return 1; }
function POST() { return 2; }
function DELETE() { return 3; }
export {
  GET,
  POST,
};
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'app/page.tsx', 'h1'),
                (2, 'app/api/x/route.ts', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_home', 'HomePage', 'function', 'function HomePage()', 1, 1, 1),
                (2, 's_helper', 'UnusedPageHelper', 'function', 'function UnusedPageHelper()', 1, 3, 3),
                (3, 's_get', 'GET', 'function', 'function GET()', 2, 1, 1),
                (4, 's_post', 'POST', 'function', 'function POST()', 2, 2, 2),
                (5, 's_del', 'DELETE', 'function', 'function DELETE()', 2, 3, 3);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        assert!(finding_by(&v, "HomePage", 1).is_none(), "{v}");
        assert!(finding_by(&v, "UnusedPageHelper", 3).is_some(), "{v}");
        assert!(finding_by(&v, "GET", 1).is_none(), "{v}");
        assert!(finding_by(&v, "POST", 2).is_none(), "{v}");
        assert_eq!(
            finding_by(&v, "DELETE", 3).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn wrap_pyfunction_inside_string_literal_does_not_promote() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/py.rs"),
            "fn demo() -> &'static str {
    \"wrap_pyfunction!(fake)\"
}
fn fake() {}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/py.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_fake', 'fake', 'function', 'fn fake()', 1, 4, 4);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        assert_eq!(
            finding_by(&v, "fake", 4).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn python_post_init_dir_callbacks_and_mixin_self_calls_reduce_likely_fps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/worker.py"),
            "import threading

class Item:
    def __post_init__(self):
        self._after_init()
    def __dir__(self):
        return ['a']
    def _after_init(self):
        pass

def _worker():
    _worker_helper()

def _worker_helper():
    pass

def _factory():
    pass

def _commented():
    pass

def _docstring():
    pass

def _eq():
    pass

class Mixin:
    def _mixin_step():
        _mixin_leaf()
    def _mixin_leaf():
        pass
    def _cls_step(cls):
        pass
    def _attr_only():
        pass
    def _never_called():
        pass

def _start(obj):
    threading.Thread(target=_worker).start()
    threading.Thread(target=_factory()).start()
    # threading.Thread(target=_commented)
    \"\"\"
    threading.Thread(target=_docstring)
    \"\"\"
    if target == _eq:
        pass
    obj._attr_only = 1
    self._mixin_step()
    cls._cls_step()
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/worker.py', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_pi', '__post_init__', 'function', 'def __post_init__(self):', 1, 4, 5),
                (2, 's_dir', '__dir__', 'function', 'def __dir__(self):', 1, 6, 7),
                (3, 's_ai', '_after_init', 'function', 'def _after_init(self):', 1, 8, 9),
                (4, 's_w', '_worker', 'function', 'def _worker():', 1, 11, 12),
                (5, 's_wh', '_worker_helper', 'function', 'def _worker_helper():', 1, 14, 15),
                (6, 's_fac', '_factory', 'function', 'def _factory():', 1, 17, 18),
                (7, 's_com', '_commented', 'function', 'def _commented():', 1, 20, 21),
                (8, 's_doc', '_docstring', 'function', 'def _docstring():', 1, 23, 24),
                (9, 's_eq', '_eq', 'function', 'def _eq():', 1, 26, 27),
                (10, 's_ms', '_mixin_step', 'function', '(method) def _mixin_step()', 1, 30, 31),
                (11, 's_ml', '_mixin_leaf', 'function', 'def _mixin_leaf():', 1, 32, 33),
                (12, 's_cs', '_cls_step', 'function', 'def _cls_step(cls):', 1, 34, 35),
                (13, 's_ao', '_attr_only', 'function', 'def _attr_only():', 1, 36, 37),
                (14, 's_nc', '_never_called', 'function', 'def _never_called():', 1, 38, 39);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (3, 1, 5, 1, 'resolved'),
                (5, 1, 12, 4, 'resolved'),
                (11, 1, 31, 10, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        // Implicit hook roots (and their callees) are live and absent.
        for (name, line) in [("__post_init__", 4), ("__dir__", 6), ("_after_init", 8)] {
            assert!(
                finding_by(&v, name, line).is_none(),
                "{name} should be live: {v}"
            );
        }
        // `target=` callback and its callee downgrade to `perhaps`.
        let w = finding_by(&v, "_worker", 11).unwrap();
        assert_eq!(w["confidence"], "perhaps", "{v}");
        assert!(has_why(w, "target="), "{v}");
        assert_eq!(
            finding_by(&v, "_worker_helper", 14).unwrap()["confidence"],
            "perhaps",
            "{v}"
        );
        // `self.<method>()` / `cls.<method>()` and callee downgrade to `perhaps`.
        let ms = finding_by(&v, "_mixin_step", 30).unwrap();
        assert_eq!(ms["confidence"], "perhaps", "{v}");
        assert!(has_why(ms, "self/cls.<method>()"), "{v}");
        assert_eq!(
            finding_by(&v, "_mixin_leaf", 32).unwrap()["confidence"],
            "perhaps",
            "{v}"
        );
        let cs = finding_by(&v, "_cls_step", 34).unwrap();
        assert_eq!(cs["confidence"], "perhaps", "{v}");
        assert!(has_why(cs, "self/cls.<method>()"), "{v}");
        // Negative cases stay `likely`.
        for (name, line) in [
            ("_factory", 17),
            ("_commented", 20),
            ("_docstring", 23),
            ("_eq", 26),
            ("_attr_only", 36),
            ("_never_called", 38),
        ] {
            let f = finding_by(&v, name, line).unwrap();
            assert_eq!(f["confidence"], "likely", "{name} should stay likely: {v}");
        }
    }

    #[test]
    fn next_font_declarations_downgrade_to_perhaps_and_serde_skip_if_and_pymodule_init_promote() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dashboard/app")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("dashboard/app/layout.tsx"),
            "import { Inter, Roboto_Mono as MonoFont } from \"next/font/google\";
import localFont from 'next/font/local';
const inter = Inter({ subsets: ['latin'] });
const mono = MonoFont({ subsets: ['latin'] });
const custom = localFont({ src: './c.woff2' });
const deadVal = notAFont();
",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/edge.rs"),
            "struct S {
    #[serde(skip_serializing_if = \"is_empty\")]
    items: Vec<u8>,
}
fn is_empty(v: &[u8]) -> bool { v.is_empty() }
#[pymodule_init]
fn init_mod() {}
fn truly_dead() {}
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'dashboard/app/layout.tsx', 'h1'),
                (2, 'src/edge.rs', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_inter', 'inter', 'value', 'const inter', 1, 3, 3),
                (2, 's_mono', 'mono', 'value', 'const mono', 1, 4, 4),
                (3, 's_custom', 'custom', 'value', 'const custom', 1, 5, 5),
                (4, 's_dead_v', 'deadVal', 'value', 'const deadVal', 1, 6, 6),
                (5, 's_empty', 'is_empty', 'function', 'fn is_empty(v: &[u8]) -> bool', 2, 5, 5),
                (6, 's_init', 'init_mod', 'function', 'fn init_mod()', 2, 7, 7),
                (7, 's_dead', 'truly_dead', 'function', 'fn truly_dead()', 2, 8, 8);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        for (name, line) in [("inter", 3), ("mono", 4), ("custom", 5)] {
            let f = finding_by(&v, name, line).unwrap();
            assert_eq!(f["confidence"], "perhaps", "{name}: {v}");
            assert!(has_why(f, "next/font"), "{name}: {v}");
        }
        assert_eq!(
            finding_by(&v, "deadVal", 6).unwrap()["confidence"],
            "likely",
            "{v}"
        );
        assert!(finding_by(&v, "is_empty", 5).is_none(), "{v}");
        assert!(finding_by(&v, "init_mod", 7).is_none(), "{v}");
        assert_eq!(
            finding_by(&v, "truly_dead", 8).unwrap()["confidence"],
            "likely",
            "{v}"
        );
    }

    #[test]
    fn python_self_call_and_target_assignment_do_not_downgrade_unrelated_free_functions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/mod.py"),
            "import threading

class Runner:
    def _run(self):
        pass
    def start(self):
        self._run()

def _run():
    pass

def _assigned():
    pass

def _callback():
    pass

def _wire():
    target = _assigned
    threading.Thread(
        name='w',
        target=_callback,
    ).start()
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/mod.py', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_cls_run', '_run', 'function', 'def _run(self):', 1, 4, 5),
                (2, 's_free_run', '_run', 'function', 'def _run():', 1, 9, 10),
                (3, 's_assigned', '_assigned', 'function', 'def _assigned():', 1, 12, 13),
                (4, 's_callback', '_callback', 'function', 'def _callback():', 1, 15, 16);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        // Class method `_run` still downgrades on `self._run()`.
        let cls_run = finding_by(&v, "_run", 4).unwrap();
        assert_eq!(cls_run["confidence"], "perhaps", "{v}");
        assert!(has_why(cls_run, "self/cls.<method>()"), "{v}");
        // Unrelated module-level free function `_run` stays `likely`.
        let free_run = finding_by(&v, "_run", 9).unwrap();
        assert_eq!(free_run["confidence"], "likely", "{v}");
        // Ordinary assignment `target = _assigned` stays `likely`.
        let assigned = finding_by(&v, "_assigned", 12).unwrap();
        assert_eq!(assigned["confidence"], "likely", "{v}");
        // Call keyword arg `Thread(..., target=_callback)` downgrades to `perhaps`.
        let cb = finding_by(&v, "_callback", 15).unwrap();
        assert_eq!(cb["confidence"], "perhaps", "{v}");
        assert!(has_why(cb, "target="), "{v}");
    }

    #[test]
    fn next_font_multiline_import_and_same_line_declarations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("app")).unwrap();
        std::fs::write(
            dir.path().join("app/layout.tsx"),
            "import {
  Inter,
  Roboto_Mono as MonoFont,
} from \"next/font/google\";
const inter = Inter({ subsets: ['latin'] }), dead = other();
const secondDead = foo(), mono = MonoFont({ subsets: ['latin'] });
",
        )
        .unwrap();

        let c = db_with_root(dir.path());
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'app/layout.tsx', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_inter', 'inter', 'value', 'const inter', 1, 5, 5),
                (2, 's_dead', 'dead', 'value', 'const dead', 1, 5, 5),
                (3, 's_dead2', 'secondDead', 'value', 'const secondDead', 1, 6, 6),
                (4, 's_mono', 'mono', 'value', 'const mono', 1, 6, 6);
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        for (name, line) in [("inter", 5), ("mono", 6)] {
            let f = finding_by(&v, name, line).unwrap();
            assert_eq!(f["confidence"], "perhaps", "{name}: {v}");
            assert!(has_why(f, "next/font"), "{name}: {v}");
        }
        for (name, line) in [("dead", 5), ("secondDead", 6)] {
            let f = finding_by(&v, name, line).unwrap();
            assert_eq!(f["confidence"], "likely", "{name}: {v}");
        }
    }

    #[test]
    fn test_only_helper_called_by_possibly_live_prod_inherits_perhaps() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/app.py', 'h1'), (2, 'tests/test_app.py', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_prod', 'maybe_live', 'function', 'def maybe_live():', 1, 1, 2),
                (2, 's_shared', '_shared', 'function', 'def _shared():', 1, 4, 5),
                (3, 's_test', 'test_shared', 'function', 'def test_shared():', 2, 1, 2);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 2, 1, 'resolved'),
                (2, 2, 2, 3, 'resolved');
            ",
        )
        .unwrap();

        let v = dead_symbols(&c, 50).unwrap();
        let shared = finding_by(&v, "_shared", 4).unwrap();
        assert_eq!(shared["status"], "test-only", "{v}");
        assert_eq!(shared["confidence"], "perhaps", "{v}");
        assert!(
            has_why(shared, "called only from possibly-live code"),
            "{v}"
        );
    }

    #[test]
    fn trace_cut_finds_orphans_in_diamond_and_cycle_regardless_of_order() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta VALUES ('origin', 'resolved');
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/app.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_live', 'live', 'function', 'fn live()', 1, 1, 3),
                (2, 's_a', 'node_a', 'function', 'fn node_a()', 1, 5, 7),
                (3, 's_b', 'node_b', 'function', 'fn node_b()', 1, 9, 11),
                (4, 's_cyc_x', 'cyc_x', 'function', 'fn cyc_x()', 1, 13, 15),
                (5, 's_cyc_y', 'cyc_y', 'function', 'fn cyc_y()', 1, 17, 19),
                (6, 's_kept_x', 'kept_x', 'function', 'fn kept_x()', 1, 21, 23),
                (7, 's_kept_y', 'kept_y', 'function', 'fn kept_y()', 1, 25, 27),
                (8, 's_other', 'other', 'function', 'pub fn other()', 1, 29, 31);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                -- Diamond: live -> node_a, live -> node_b, node_b -> node_a
                (2, 1, 2, 1, 'resolved'),
                (3, 1, 3, 1, 'resolved'),
                (2, 1, 10, 3, 'resolved'),
                -- Cycle reachable only from live: live -> cyc_x <-> cyc_y <- live
                (4, 1, 2, 1, 'resolved'),
                (5, 1, 3, 1, 'resolved'),
                (5, 1, 14, 4, 'resolved'),
                (4, 1, 18, 5, 'resolved'),
                -- Cycle kept alive by external caller `other`: live -> kept_x <-> kept_y <- other
                (6, 1, 2, 1, 'resolved'),
                (7, 1, 22, 6, 'resolved'),
                (6, 1, 26, 7, 'resolved'),
                (7, 1, 30, 8, 'resolved');
            ",
        )
        .unwrap();

        let v = trace_cut(&c, Path::new("unused.db"), "live", 5, 50).unwrap();
        let names: Vec<&str> = v["orphaned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["node_a", "node_b", "cyc_x", "cyc_y"], "{v}");
        assert_eq!(v["counts"]["orphaned"], 4, "{v}");
    }
}
