//! C and C++ module boundary analysis (#300).
//!
//! Identifies:
//! - Header-declared functions (`.h`/`.hpp`/`.hh`/`.hxx`) that are called across
//!   translation units (`.c`/`.cpp`/`.cc`/`.cxx` in a different file), distinguishing
//!   cross-TU exports from file-local (`static`) helpers.
//! - Migration boundary crossings between a set of `migrated_files` and unmigrated
//!   C/C++ files in the indexed code graph.

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

pub(crate) const HEADER_EXTS: &[&str] = &["h", "hpp", "hh", "hxx", "h++", "ipp", "inl", "tpp"];
pub(crate) const TU_EXTS: &[&str] = &["c", "cpp", "cc", "cxx", "c++"];

/// Returns `true` when `ext` (without leading dot) is a recognized C/C++ header or translation-unit extension.
pub(crate) fn is_c_cpp_ext(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("c")
        || ext.eq_ignore_ascii_case("h")
        || crate::ts::cpp_plugin::is_cpp_extension(ext)
}

/// Direction of a call crossing the migration boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryDirection {
    MigratedToUnmigrated,
    UnmigratedToMigrated,
}

/// A C/C++ function declared in a header and called from at least one other translation unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeaderExport {
    pub symbol_name: String,
    pub header_path: String,
    pub definition_path: String,
    /// 1-based line number of the definition.
    pub definition_line: usize,
    pub caller_tus: Vec<String>,
    pub call_count: usize,
}

/// A call edge crossing between `migrated_files` and unmigrated C/C++ files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryCall {
    pub direction: BoundaryDirection,
    pub caller_symbol: Option<String>,
    pub caller_file: String,
    /// 1-based line number of the call site.
    pub caller_line: usize,
    pub callee_symbol: String,
    pub callee_file: String,
    /// 1-based line number of the callee definition.
    pub callee_line: usize,
}

/// Report of C/C++ header exports and migration boundary crossings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleBoundaryReport {
    pub header_exports: Vec<HeaderExport>,
    pub boundary_calls: Vec<BoundaryCall>,
}

pub(crate) fn normalize_rel_path(raw: &str) -> String {
    crate::read::normalize_rel_path(raw).unwrap_or_else(|_| {
        let slash = raw.replace('\\', "/");
        slash
            .split('/')
            .filter(|seg| !matches!(*seg, "" | "."))
            .collect::<Vec<_>>()
            .join("/")
    })
}

fn ext_lower(path: &str) -> Option<String> {
    let (_, ext) = path.rsplit_once('.')?;
    Some(ext.to_ascii_lowercase())
}

fn is_header(path: &str) -> bool {
    ext_lower(path).is_some_and(|e| HEADER_EXTS.contains(&e.as_str()))
}

fn is_tu(path: &str) -> bool {
    ext_lower(path).is_some_and(|e| TU_EXTS.contains(&e.as_str()))
}

fn is_c_cpp_file(path: &str) -> bool {
    is_header(path) || is_tu(path)
}

fn to_line(val: i64) -> usize {
    usize::try_from(val.max(1)).unwrap_or(1)
}

struct SymbolDef {
    id: i64,
    name: String,
    def_path: String,
    def_line: usize,
}

struct RefEdge {
    ref_file: String,
    ref_line: usize,
    caller_name: Option<String>,
}

/// Analyze C/C++ header exports and migration boundary crossings from an indexed code graph.
pub fn c_module_boundaries(
    db_path: &Path,
    migrated_files: &[String],
) -> Result<ModuleBoundaryReport> {
    let conn = crate::open_reader(db_path)?;
    analyze_conn(&conn, migrated_files)
}

fn analyze_conn(conn: &Connection, migrated_files: &[String]) -> Result<ModuleBoundaryReport> {
    let mut ext_clauses = Vec::with_capacity(HEADER_EXTS.len() + TU_EXTS.len());
    for ext in HEADER_EXTS.iter().chain(TU_EXTS.iter()) {
        ext_clauses.push(format!("lower(f.path) LIKE '%.{ext}'"));
    }
    let ext_filter = ext_clauses.join(" OR ");
    let sym_sql = format!(
        "SELECT s.id, s.name, f.path, COALESCE(s.line, 1)
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.kind IN ('function', 'method') AND ({ext_filter})"
    );
    let mut sym_stmt = conn
        .prepare(&sym_sql)
        .context("failed to query function symbols")?;

    let mut symbols: HashMap<i64, SymbolDef> = HashMap::new();
    let sym_rows = sym_stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for row in sym_rows {
        let (id, name, raw_path, line) = row?;
        let def_path = normalize_rel_path(&raw_path);
        if is_c_cpp_file(&def_path) {
            symbols.insert(
                id,
                SymbolDef {
                    id,
                    name,
                    def_path,
                    def_line: to_line(line),
                },
            );
        }
    }

    let mut ref_stmt = conn
        .prepare(
            "SELECT r.symbol_id, f.path, r.line, cs.name
             FROM refs r
             JOIN files f ON f.id = r.file_id
             LEFT JOIN symbols cs ON cs.id = r.caller_id",
        )
        .context("failed to query refs")?;

    let mut refs_by_symbol: HashMap<i64, Vec<RefEdge>> = HashMap::new();
    let ref_rows = ref_stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    for row in ref_rows {
        let (symbol_id, raw_file, line, caller_name) = row?;
        if !symbols.contains_key(&symbol_id) {
            continue;
        }
        let ref_file = normalize_rel_path(&raw_file);
        refs_by_symbol.entry(symbol_id).or_default().push(RefEdge {
            ref_file,
            ref_line: to_line(line),
            caller_name,
        });
    }

    let header_exports = collect_header_exports(&symbols, &refs_by_symbol);
    let boundary_calls = collect_boundary_calls(&symbols, &refs_by_symbol, migrated_files);

    Ok(ModuleBoundaryReport {
        header_exports,
        boundary_calls,
    })
}

fn collect_header_exports(
    symbols: &HashMap<i64, SymbolDef>,
    refs_by_symbol: &HashMap<i64, Vec<RefEdge>>,
) -> Vec<HeaderExport> {
    let mut exports = Vec::new();

    for sym in symbols.values() {
        let refs = refs_by_symbol
            .get(&sym.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        // Determine the declaring header: either the definition itself lives in a header,
        // or a header file holds a prototype reference to this symbol.
        let header_path = if is_header(&sym.def_path) {
            Some(sym.def_path.clone())
        } else {
            let mut decl_headers: BTreeSet<&str> = BTreeSet::new();
            for r in refs {
                if is_header(&r.ref_file) {
                    decl_headers.insert(r.ref_file.as_str());
                }
            }
            decl_headers.into_iter().next().map(str::to_string)
        };

        let Some(header_path) = header_path else {
            continue;
        };

        let mut caller_tus: BTreeSet<String> = BTreeSet::new();
        let mut call_count = 0usize;
        for r in refs {
            if r.caller_name.is_some() && is_tu(&r.ref_file) && r.ref_file != sym.def_path {
                caller_tus.insert(r.ref_file.clone());
                call_count += 1;
            }
        }

        if caller_tus.is_empty() {
            continue;
        }

        exports.push(HeaderExport {
            symbol_name: sym.name.clone(),
            header_path,
            definition_path: sym.def_path.clone(),
            definition_line: sym.def_line,
            caller_tus: caller_tus.into_iter().collect(),
            call_count,
        });
    }

    exports.sort_by(|a, b| {
        a.definition_path
            .cmp(&b.definition_path)
            .then(a.definition_line.cmp(&b.definition_line))
            .then(a.symbol_name.cmp(&b.symbol_name))
            .then(a.header_path.cmp(&b.header_path))
    });
    exports
}

fn collect_boundary_calls(
    symbols: &HashMap<i64, SymbolDef>,
    refs_by_symbol: &HashMap<i64, Vec<RefEdge>>,
    migrated_files: &[String],
) -> Vec<BoundaryCall> {
    if migrated_files.is_empty() {
        return Vec::new();
    }

    let migrated: HashSet<String> = migrated_files
        .iter()
        .map(|p| normalize_rel_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    if migrated.is_empty() {
        return Vec::new();
    }

    let mut calls = Vec::new();
    for sym in symbols.values() {
        let Some(refs) = refs_by_symbol.get(&sym.id) else {
            continue;
        };
        let callee_migrated = migrated.contains(&sym.def_path);

        for r in refs {
            // A file-scope prototype (in a header or TU) is a declaration, not a call edge.
            if r.caller_name.is_none() {
                continue;
            }
            let caller_migrated = migrated.contains(&r.ref_file);
            let direction = match (caller_migrated, callee_migrated) {
                (true, false) if is_c_cpp_file(&sym.def_path) => {
                    BoundaryDirection::MigratedToUnmigrated
                }
                (false, true) if is_c_cpp_file(&r.ref_file) => {
                    BoundaryDirection::UnmigratedToMigrated
                }
                _ => continue,
            };

            calls.push(BoundaryCall {
                direction,
                caller_symbol: r.caller_name.clone(),
                caller_file: r.ref_file.clone(),
                caller_line: r.ref_line,
                callee_symbol: sym.name.clone(),
                callee_file: sym.def_path.clone(),
                callee_line: sym.def_line,
            });
        }
    }

    calls.sort_by(|a, b| {
        a.caller_file
            .cmp(&b.caller_file)
            .then(a.caller_line.cmp(&b.caller_line))
            .then(a.callee_symbol.cmp(&b.callee_symbol))
            .then(a.callee_file.cmp(&b.callee_file))
            .then(a.callee_line.cmp(&b.callee_line))
            .then(a.caller_symbol.cmp(&b.caller_symbol))
    });
    calls.dedup();
    calls
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_fixture_workspace() -> TempDir {
        let dir = TempDir::new().expect("create temp workspace");
        let root = dir.path();

        fs::write(
            root.join("api.h"),
            r#"#ifndef API_H
#define API_H

int api_add(int a, int b);
int api_mul(int a, int b);

static inline int api_inc(int x) {
    return x + 1;
}

#endif
"#,
        )
        .expect("write api.h");

        fs::write(
            root.join("api.c"),
            r#"#include "api.h"

static int api_local_helper(int x) {
    return x * 2;
}

int api_add(int a, int b) {
    return api_local_helper(a) + b;
}

int api_mul(int a, int b) {
    return a * b;
}
"#,
        )
        .expect("write api.c");

        fs::write(
            root.join("client.c"),
            r#"#include "api.h"

static int client_local(int v) {
    return v + 10;
}

int run_client(int x) {
    int sum = api_add(x, 2);
    int again = api_add(sum, 3);
    int inc = api_inc(again);
    return client_local(inc);
}
"#,
        )
        .expect("write client.c");

        fs::write(
            root.join("internal.c"),
            r#"#include "api.h"

static int secret_compute(int x) {
    return x - 1;
}

int run_internal(int x) {
    int m = api_mul(x, 4);
    return secret_compute(m);
}
"#,
        )
        .expect("write internal.c");

        dir
    }

    #[test]
    fn header_exports_include_cross_tu_and_exclude_static_locals() {
        let dir = write_fixture_workspace();
        let db = dir.path().join(".footnote.db");
        crate::index_fast(dir.path(), &db).expect("index C workspace");

        let report = c_module_boundaries(&db, &[]).expect("compute boundaries");
        assert!(report.boundary_calls.is_empty());

        let names: Vec<&str> = report
            .header_exports
            .iter()
            .map(|e| e.symbol_name.as_str())
            .collect();
        assert_eq!(names, vec!["api_add", "api_mul", "api_inc"]);

        let add = &report.header_exports[0];
        assert_eq!(add.header_path, "api.h");
        assert_eq!(add.definition_path, "api.c");
        assert_eq!(add.caller_tus, vec!["client.c"]);
        assert_eq!(add.call_count, 2);

        let mul = &report.header_exports[1];
        assert_eq!(mul.header_path, "api.h");
        assert_eq!(mul.definition_path, "api.c");
        assert_eq!(mul.caller_tus, vec!["internal.c"]);
        assert_eq!(mul.call_count, 1);

        let inc = &report.header_exports[2];
        assert_eq!(inc.header_path, "api.h");
        assert_eq!(inc.definition_path, "api.h");
        assert_eq!(inc.caller_tus, vec!["client.c"]);
        assert_eq!(inc.call_count, 1);

        assert!(!names.contains(&"api_local_helper"));
        assert!(!names.contains(&"client_local"));
        assert!(!names.contains(&"secret_compute"));
    }

    #[test]
    fn boundary_calls_for_migrated_client_only_lists_crossings() {
        let dir = write_fixture_workspace();
        let db = dir.path().join(".footnote.db");
        crate::index_fast(dir.path(), &db).expect("index C workspace");

        let report =
            c_module_boundaries(&db, &["client.c".to_string()]).expect("compute boundaries");

        let edges: Vec<(&str, &str, &str, BoundaryDirection)> = report
            .boundary_calls
            .iter()
            .map(|c| {
                (
                    c.caller_file.as_str(),
                    c.callee_file.as_str(),
                    c.callee_symbol.as_str(),
                    c.direction,
                )
            })
            .collect();

        assert_eq!(
            edges,
            vec![
                (
                    "client.c",
                    "api.c",
                    "api_add",
                    BoundaryDirection::MigratedToUnmigrated,
                ),
                (
                    "client.c",
                    "api.c",
                    "api_add",
                    BoundaryDirection::MigratedToUnmigrated,
                ),
                (
                    "client.c",
                    "api.h",
                    "api_inc",
                    BoundaryDirection::MigratedToUnmigrated,
                ),
            ]
        );
        assert!(
            report
                .boundary_calls
                .iter()
                .all(|c| c.caller_symbol.as_deref() == Some("run_client"))
        );

        let json = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(
            json["boundary_calls"][0]["direction"],
            "migrated_to_unmigrated"
        );
    }

    #[test]
    fn boundary_calls_unmigrated_to_migrated_and_path_normalization() {
        let dir = write_fixture_workspace();
        let db = dir.path().join(".footnote.db");
        crate::index_fast(dir.path(), &db).expect("index C workspace");

        let report =
            c_module_boundaries(&db, &["./api.c".to_string()]).expect("compute boundaries");

        let edges: Vec<(&str, &str, &str, BoundaryDirection)> = report
            .boundary_calls
            .iter()
            .map(|c| {
                (
                    c.caller_file.as_str(),
                    c.callee_file.as_str(),
                    c.callee_symbol.as_str(),
                    c.direction,
                )
            })
            .collect();

        assert_eq!(
            edges,
            vec![
                (
                    "client.c",
                    "api.c",
                    "api_add",
                    BoundaryDirection::UnmigratedToMigrated,
                ),
                (
                    "client.c",
                    "api.c",
                    "api_add",
                    BoundaryDirection::UnmigratedToMigrated,
                ),
                (
                    "internal.c",
                    "api.c",
                    "api_mul",
                    BoundaryDirection::UnmigratedToMigrated,
                ),
            ]
        );
    }

    #[test]
    fn ignores_tu_forward_declarations_and_recognizes_extra_cpp_exts() {
        for ext in ["c++", "h++", "ipp", "inl", "tpp"] {
            assert!(is_c_cpp_ext(ext), "expected {ext} to be recognized");
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        std::fs::write(repo.join("api.h"), "int api_add(int a, int b);\n").unwrap();
        std::fs::write(
            repo.join("api.c"),
            "int api_add(int a, int b) { return a + b; }\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("client.c"),
            "int api_add(int a, int b);\nvoid unused(void) {}\n",
        )
        .unwrap();
        let db = repo.join(".footnote.db");
        crate::index_fast(repo, &db).unwrap();

        let report = c_module_boundaries(&db, &["client.c".to_string()]).unwrap();
        assert!(
            report.header_exports.is_empty(),
            "forward decl must not count as HeaderExport: {:?}",
            report.header_exports
        );
        assert!(
            report.boundary_calls.is_empty(),
            "forward decl must not count as BoundaryCall: {:?}",
            report.boundary_calls
        );
    }
}
