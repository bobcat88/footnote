//! Deterministic, high-precision static cross-language bridges (#148):
//! - Rust PyO3 `#[pymodule]` / `#[pyfunction]` matched to Python imports
//! - Rust `#[tauri::command]` matched to JS/TS `invoke("...")` calls
//! - Producer/consumer matches across distinct blocks on static `io_map` HTTP routes and SQL tables
//!
//! Security & performance invariants:
//! - Strictly static analysis: zero code execution and zero network access.
//! - Every file read passes through `crate::read::safe_read_source` (containment, symlink refusal,
//!   file-size cap, binary/UTF-8 check).
//! - Bounded file count, per-file byte limit, per-bridge items/evidence caps, and fanout caps.
//! - Deterministic sorted output regardless of filesystem or map iteration order.

use crate::io_map::{extract_file_bridge_io, is_test_or_fixture_path};
use crate::read::{GuardCtx, is_ident};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

const MAX_BRIDGE_FILES: usize = 500;
const MAX_ANALYZED_FILE_BYTES: usize = 512 * 1024;
const MAX_BRIDGES: usize = 100;
const MAX_ITEMS_PER_BRIDGE: usize = 12;
const MAX_EVIDENCE_PER_SIDE: usize = 3;
const MAX_FANOUT_PER_KEY: usize = 12;

#[derive(Debug, Clone)]
struct PyModuleDef {
    name: String,
    block: String,
    cite: String,
}

#[derive(Debug, Clone)]
struct PyFuncDef {
    name: String,
    block: String,
    cite: String,
}

#[derive(Debug, Clone)]
struct PyImport {
    module: String,
    relative: bool,
    names: Vec<String>,
    block: String,
    path: String,
    cite: String,
}

#[derive(Debug, Clone)]
struct TauriCmdDef {
    name: String,
    block: String,
    cite: String,
}

#[derive(Debug, Clone)]
struct TauriInvoke {
    name: String,
    block: String,
    cite: String,
}

#[derive(Debug, Clone)]
struct HttpEndpoint {
    method: Option<String>,
    block: String,
    cite: String,
}

#[derive(Debug, Clone)]
struct SqlRef {
    block: String,
    cite: String,
}

#[derive(Default)]
struct BridgeAgg {
    items: BTreeSet<String>,
    from_evidence: BTreeSet<String>,
    to_evidence: BTreeSet<String>,
}

impl BridgeAgg {
    fn record(&mut self, item: String, from_cite: &str, to_cite: &str) {
        self.items.insert(item);
        self.from_evidence.insert(from_cite.to_string());
        self.to_evidence.insert(to_cite.to_string());
    }
}

/// Detect deterministic cross-language bridges across blocks in `file_to_block`.
pub(crate) fn detect(root: &Path, file_to_block: &HashMap<String, String>) -> Vec<Value> {
    if !root.is_dir() || file_to_block.is_empty() {
        return Vec::new();
    }

    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    let mut all_paths: Vec<&String> = file_to_block.keys().collect();
    all_paths.sort();
    for p in all_paths {
        if is_test_or_fixture_path(p) {
            secondary.push(p.clone());
        } else {
            primary.push(p.clone());
        }
    }
    primary.extend(secondary);

    let known_files: HashSet<&str> = file_to_block.keys().map(String::as_str).collect();
    let mut py_modules: Vec<PyModuleDef> = Vec::new();
    let mut py_funcs: Vec<PyFuncDef> = Vec::new();
    let mut py_imports: Vec<PyImport> = Vec::new();
    let mut tauri_cmds: Vec<TauriCmdDef> = Vec::new();
    let mut tauri_invokes: Vec<TauriInvoke> = Vec::new();
    let mut http_servers: BTreeMap<String, Vec<HttpEndpoint>> = BTreeMap::new();
    let mut http_clients: BTreeMap<String, Vec<HttpEndpoint>> = BTreeMap::new();
    let mut sql_writers: BTreeMap<String, Vec<SqlRef>> = BTreeMap::new();
    let mut sql_readers: BTreeMap<String, Vec<SqlRef>> = BTreeMap::new();

    let guard = GuardCtx::new(root);
    for rel in primary.into_iter().take(MAX_BRIDGE_FILES) {
        let Some(block) = file_to_block.get(&rel) else {
            continue;
        };
        let Ok(guarded) = guard.read(&rel) else {
            continue;
        };
        if guarded.bytes > MAX_ANALYZED_FILE_BYTES {
            continue;
        }
        let ext = rel
            .rsplit_once('.')
            .map_or("", |(_, e)| e)
            .to_ascii_lowercase();
        match ext.as_str() {
            "rs" => extract_rust_bridges(
                &guarded.text,
                &rel,
                block,
                &mut py_modules,
                &mut py_funcs,
                &mut tauri_cmds,
            ),
            "py" => extract_python_imports(&guarded.text, &rel, block, &mut py_imports),
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => {
                extract_tauri_invokes(&guarded.text, &rel, block, &mut tauri_invokes);
            }
            _ => {}
        }

        let io = extract_file_bridge_io(&guarded.text, &rel);
        for r in io.routes {
            if !r.detail.starts_with("http") {
                continue;
            }
            if r.is_input
                && let Some((method, norm_path)) = normalize_route_ref(&r.name, false)
            {
                http_servers
                    .entry(norm_path)
                    .or_default()
                    .push(HttpEndpoint {
                        method,
                        block: block.clone(),
                        cite: format!("{rel}:{}", r.line),
                    });
            }
            if r.is_output
                && let Some((method, norm_path)) = normalize_route_ref(&r.name, true)
            {
                http_clients
                    .entry(norm_path)
                    .or_default()
                    .push(HttpEndpoint {
                        method,
                        block: block.clone(),
                        cite: format!("{rel}:{}", r.line),
                    });
            }
        }
        for t in io.tables {
            let table = t.name.to_ascii_lowercase();
            let cite = format!("{rel}:{}", t.line);
            if t.is_output {
                sql_writers.entry(table.clone()).or_default().push(SqlRef {
                    block: block.clone(),
                    cite: cite.clone(),
                });
            }
            if t.is_input {
                sql_readers.entry(table).or_default().push(SqlRef {
                    block: block.clone(),
                    cite,
                });
            }
        }
    }

    let mut agg: BTreeMap<(String, String, &'static str), BridgeAgg> = BTreeMap::new();

    // 1. PyO3: Python imports -> Rust #[pymodule] / #[pyfunction]
    let mut mods_by_name: HashMap<&str, Vec<&PyModuleDef>> = HashMap::new();
    for m in &py_modules {
        mods_by_name.entry(m.name.as_str()).or_default().push(m);
    }
    let mut funcs_by_block: HashMap<(&str, &str), Vec<&PyFuncDef>> = HashMap::new();
    for f in &py_funcs {
        funcs_by_block
            .entry((f.block.as_str(), f.name.as_str()))
            .or_default()
            .push(f);
    }
    for imp in &py_imports {
        let Some(targets) = mods_by_name.get(imp.module.as_str()) else {
            continue;
        };
        if imp.relative && has_sibling_python_module(&imp.path, &imp.module, &known_files) {
            continue;
        }
        for target in targets {
            if imp.block == target.block {
                continue;
            }
            let entry = agg
                .entry((imp.block.clone(), target.block.clone(), "pyo3"))
                .or_default();
            let mut matched_func = false;
            for fn_name in &imp.names {
                if let Some(defs) = funcs_by_block.get(&(target.block.as_str(), fn_name.as_str())) {
                    matched_func = true;
                    for def in defs {
                        entry.record(format!("{}.{}", imp.module, fn_name), &imp.cite, &def.cite);
                    }
                }
            }
            if !matched_func {
                entry.record(imp.module.clone(), &imp.cite, &target.cite);
            }
        }
    }

    // 2. Tauri IPC: JS/TS invoke("...") -> Rust #[tauri::command]
    let mut cmds_by_name: HashMap<&str, Vec<&TauriCmdDef>> = HashMap::new();
    for cmd in &tauri_cmds {
        cmds_by_name.entry(cmd.name.as_str()).or_default().push(cmd);
    }
    for inv in &tauri_invokes {
        let Some(defs) = cmds_by_name.get(inv.name.as_str()) else {
            continue;
        };
        for def in defs {
            if inv.block == def.block {
                continue;
            }
            agg.entry((inv.block.clone(), def.block.clone(), "tauri_ipc"))
                .or_default()
                .record(def.name.clone(), &inv.cite, &def.cite);
        }
    }

    // 3. Static HTTP routes: outbound client call -> inbound server handler
    for (route_path, clients) in &http_clients {
        let Some(servers) = http_servers.get(route_path) else {
            continue;
        };
        if distinct_blocks(clients.iter().map(|c| c.block.as_str())) > MAX_FANOUT_PER_KEY
            || distinct_blocks(servers.iter().map(|s| s.block.as_str())) > MAX_FANOUT_PER_KEY
        {
            continue;
        }
        for c in clients {
            for s in servers {
                if c.block == s.block {
                    continue;
                }
                if let (Some(cm), Some(sm)) = (&c.method, &s.method)
                    && cm != sm
                {
                    continue;
                }
                let item = match s.method.as_ref().or(c.method.as_ref()) {
                    Some(m) => format!("{m} {route_path}"),
                    None => route_path.clone(),
                };
                agg.entry((c.block.clone(), s.block.clone(), "http_route"))
                    .or_default()
                    .record(item, &c.cite, &s.cite);
            }
        }
    }

    // 4. Static SQL tables: writer (CREATE/INSERT/UPDATE/DELETE) -> reader (SELECT/JOIN)
    for (table, writers) in &sql_writers {
        let Some(readers) = sql_readers.get(table) else {
            continue;
        };
        if distinct_blocks(writers.iter().map(|w| w.block.as_str())) > MAX_FANOUT_PER_KEY
            || distinct_blocks(readers.iter().map(|r| r.block.as_str())) > MAX_FANOUT_PER_KEY
        {
            continue;
        }
        for w in writers {
            for r in readers {
                if w.block == r.block {
                    continue;
                }
                agg.entry((w.block.clone(), r.block.clone(), "sql_table"))
                    .or_default()
                    .record(table.clone(), &w.cite, &r.cite);
            }
        }
    }

    let mut rows: Vec<(usize, &'static str, String, String, BridgeAgg)> = agg
        .into_iter()
        .filter(|(_, v)| !v.items.is_empty())
        .map(|((from, to, kind), v)| (v.items.len(), kind, from, to, v))
        .collect();
    rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
    });

    rows.into_iter()
        .take(MAX_BRIDGES)
        .map(|(count, kind, from, to, v)| {
            let items: Vec<String> = v.items.into_iter().take(MAX_ITEMS_PER_BRIDGE).collect();
            let prefix = match kind {
                "pyo3" => "pyo3",
                "tauri_ipc" => "tauri",
                "http_route" => "http",
                "sql_table" => "sql",
                _ => kind,
            };
            let first = items.first().map_or("", String::as_str);
            let label = if count > 1 {
                format!("{prefix}: {first} +{}", count - 1)
            } else {
                format!("{prefix}: {first}")
            };
            let mut evidence: Vec<String> = v
                .from_evidence
                .into_iter()
                .take(MAX_EVIDENCE_PER_SIDE)
                .collect();
            evidence.extend(v.to_evidence.into_iter().take(MAX_EVIDENCE_PER_SIDE));
            json!({
                "from": from,
                "to": to,
                "kind": kind,
                "origin": "static_bridge",
                "label": label,
                "items": items,
                "count": count,
                "evidence": evidence,
            })
        })
        .collect()
}

fn distinct_blocks<'a>(iter: impl Iterator<Item = &'a str>) -> usize {
    iter.collect::<HashSet<_>>().len()
}

fn has_sibling_python_module(py_path: &str, module: &str, known_files: &HashSet<&str>) -> bool {
    let dir = py_path.rsplit_once('/').map_or("", |(d, _)| d);
    let direct = if dir.is_empty() {
        format!("{module}.py")
    } else {
        format!("{dir}/{module}.py")
    };
    let pkg = if dir.is_empty() {
        format!("{module}/__init__.py")
    } else {
        format!("{dir}/{module}/__init__.py")
    };
    known_files.contains(direct.as_str()) || known_files.contains(pkg.as_str())
}

fn extract_rust_bridges(
    text: &str,
    path: &str,
    block: &str,
    py_modules: &mut Vec<PyModuleDef>,
    py_funcs: &mut Vec<PyFuncDef>,
    tauri_cmds: &mut Vec<TauriCmdDef>,
) {
    // Only these attributes arm a bridge; a file with none needs no comment strip.
    if !["pymodule", "pyfunction", "tauri::command"]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return;
    }
    let mut in_block = false;
    let stripped = strip_comments_with(
        text,
        CommentOptions {
            style: CommentStyle::C,
            preserve_lines: true,
            rust_char_literals: true,
        },
        &mut in_block,
    );
    let mut pending_pymodule = false;
    let mut pending_pyfunction = false;
    let mut pending_pyo3_name: Option<String> = None;
    let mut pending_tauri_cmd = false;
    let mut attr_depth: i32 = 0;

    for (idx, line) in stripped.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if attr_depth > 0 || trimmed.starts_with("#[") {
            if trimmed.contains("#[pymodule") || trimmed.contains("#[pyo3::pymodule") {
                pending_pymodule = true;
            }
            if trimmed.contains("#[pyfunction") || trimmed.contains("#[pyo3::pyfunction") {
                pending_pyfunction = true;
            }
            if trimmed.contains("#[tauri::command") {
                pending_tauri_cmd = true;
            }
            if (pending_pymodule || pending_pyfunction || trimmed.contains("#[pyo3("))
                && let Some(n) = extract_attr_name(trimmed)
            {
                pending_pyo3_name = Some(n);
            }
            attr_depth += bracket_delta(trimmed);
            if attr_depth < 0 {
                attr_depth = 0;
            }
            continue;
        }

        if !(pending_pymodule || pending_pyfunction || pending_tauri_cmd) {
            continue;
        }

        if let Some(fn_name) = parse_keyword_ident(trimmed, "fn") {
            let cite = format!("{path}:{line_no}");
            if pending_pymodule {
                py_modules.push(PyModuleDef {
                    name: pending_pyo3_name
                        .take()
                        .unwrap_or_else(|| fn_name.to_string()),
                    block: block.to_string(),
                    cite: cite.clone(),
                });
            }
            if pending_pyfunction {
                py_funcs.push(PyFuncDef {
                    name: pending_pyo3_name
                        .take()
                        .unwrap_or_else(|| fn_name.to_string()),
                    block: block.to_string(),
                    cite: cite.clone(),
                });
            }
            if pending_tauri_cmd {
                tauri_cmds.push(TauriCmdDef {
                    name: fn_name.to_string(),
                    block: block.to_string(),
                    cite,
                });
            }
            pending_pymodule = false;
            pending_pyfunction = false;
            pending_pyo3_name = None;
            pending_tauri_cmd = false;
        } else if pending_pymodule && let Some(mod_name) = parse_keyword_ident(trimmed, "mod") {
            py_modules.push(PyModuleDef {
                name: pending_pyo3_name
                    .take()
                    .unwrap_or_else(|| mod_name.to_string()),
                block: block.to_string(),
                cite: format!("{path}:{line_no}"),
            });
            pending_pymodule = false;
            pending_pyfunction = false;
            pending_pyo3_name = None;
            pending_tauri_cmd = false;
        } else if !is_rust_fn_prefix_line(trimmed) {
            pending_pymodule = false;
            pending_pyfunction = false;
            pending_pyo3_name = None;
            pending_tauri_cmd = false;
        }
    }
}

fn is_rust_fn_prefix_line(trimmed: &str) -> bool {
    let first = trimmed.split_whitespace().next().unwrap_or("");
    first.starts_with("pub(") || matches!(first, "pub" | "async" | "unsafe" | "const" | "extern")
}

fn parse_keyword_ident<'a>(trimmed: &'a str, kw: &str) -> Option<&'a str> {
    let mut rest = trimmed;
    let mut offset = 0;
    while let Some(pos) = rest.find(kw) {
        let abs = offset + pos;
        let before_ok = abs == 0 || trimmed.as_bytes()[abs - 1].is_ascii_whitespace();
        let after_idx = abs + kw.len();
        let after = &trimmed[after_idx..];
        if before_ok && after.chars().next().is_some_and(char::is_whitespace) {
            let ident_src = after.trim_start();
            let end = ident_src
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(ident_src.len());
            let name = &ident_src[..end];
            if is_ident(name) {
                return Some(name);
            }
            return None;
        }
        offset += pos + kw.len();
        rest = &trimmed[offset..];
    }
    None
}

fn bracket_delta(line: &str) -> i32 {
    let mut delta = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in line.chars() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else {
            match ch {
                '"' | '\'' => quote = Some(ch),
                '[' => delta += 1,
                ']' => delta -= 1,
                _ => {}
            }
        }
    }
    delta
}

fn extract_attr_name(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(pos) = rest.find("name") {
        let before_ok = pos == 0 || !is_ident_char(rest.as_bytes()[pos - 1]);
        let after = &rest[pos + 4..];
        let trimmed = after.trim_start();
        if before_ok
            && let Some(rhs) = trimmed.strip_prefix('=')
            && let Some(val) = first_quoted_literal(rhs)
            && is_ident(val)
        {
            return Some(val.to_string());
        }
        rest = &rest[pos + 4..];
    }
    None
}

fn extract_python_imports(text: &str, path: &str, block: &str, out: &mut Vec<PyImport>) {
    if !text.contains("import") {
        return;
    }
    let stripped = strip_comments_preserve_lines(text, CommentStyle::Python);
    let mut buf = String::new();
    let mut start_line = 1usize;
    let mut paren_depth: i32 = 0;

    let flush = |stmt: &str, line_no: usize, out: &mut Vec<PyImport>| {
        let stmt = stmt.trim();
        if let Some(rest) = stmt.strip_prefix("from ") {
            if let Some((mod_part, names_part)) = rest.split_once(" import ") {
                let mod_trimmed = mod_part.trim();
                let relative = mod_trimmed.starts_with('.');
                let clean_mod = mod_trimmed.trim_start_matches('.');
                let names: Vec<String> = names_part
                    .trim_matches(|c| c == '(' || c == ')' || c == ' ')
                    .split(',')
                    .filter_map(|item| {
                        let base = item.trim().split(" as ").next()?.trim();
                        (!base.is_empty() && base != "*" && is_ident(base))
                            .then(|| base.to_string())
                    })
                    .collect();
                if clean_mod.is_empty() && relative {
                    for name in names {
                        out.push(PyImport {
                            module: name,
                            relative: true,
                            names: Vec::new(),
                            block: block.to_string(),
                            path: path.to_string(),
                            cite: format!("{path}:{line_no}"),
                        });
                    }
                } else if let Some(top) = clean_mod.split('.').next().filter(|s| is_ident(s)) {
                    out.push(PyImport {
                        module: top.to_string(),
                        relative,
                        names,
                        block: block.to_string(),
                        path: path.to_string(),
                        cite: format!("{path}:{line_no}"),
                    });
                }
            }
        } else if let Some(rest) = stmt.strip_prefix("import ") {
            for item in rest.split(',') {
                let raw = item.trim().split(" as ").next().unwrap_or("").trim();
                if let Some(top) = raw.split('.').next().filter(|s| is_ident(s)) {
                    out.push(PyImport {
                        module: top.to_string(),
                        relative: false,
                        names: Vec::new(),
                        block: block.to_string(),
                        path: path.to_string(),
                        cite: format!("{path}:{line_no}"),
                    });
                }
            }
        }
    };

    for (idx, line) in stripped.lines().enumerate() {
        let line_no = idx + 1;
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if buf.is_empty() {
            if !(t.starts_with("import ") || t.starts_with("from ")) {
                continue;
            }
            start_line = line_no;
        } else {
            buf.push(' ');
        }
        buf.push_str(t);
        for ch in t.chars() {
            match ch {
                '(' => paren_depth += 1,
                ')' => paren_depth -= 1,
                _ => {}
            }
        }
        if paren_depth <= 0 && !t.ends_with('\\') {
            flush(&buf, start_line, out);
            buf.clear();
            paren_depth = 0;
        }
    }
    if !buf.is_empty() {
        flush(&buf, start_line, out);
    }
}

fn extract_tauri_invokes(text: &str, path: &str, block: &str, out: &mut Vec<TauriInvoke>) {
    if !text.contains("invoke") {
        return;
    }
    let stripped = strip_comments_preserve_lines(text, CommentStyle::C);
    let bytes = stripped.as_bytes();
    let needle = "invoke";
    let mut pos = 0usize;

    while let Some(rel_idx) = stripped[pos..].find(needle) {
        let idx = pos + rel_idx;
        pos = idx + needle.len();

        let before_ok = idx == 0 || {
            let b = bytes[idx - 1];
            !is_ident_char(b) && b != b'$'
        };
        if !before_ok {
            continue;
        }

        let mut cur = idx + needle.len();
        cur = footnote_core::redact::skip_ascii_ws(bytes, cur);

        // Skip optional TypeScript generic type arguments `invoke<Resp>(...)`.
        if cur < bytes.len() && bytes[cur] == b'<' {
            let Some(after_gen) = skip_balanced_generics(bytes, cur) else {
                continue;
            };
            cur = footnote_core::redact::skip_ascii_ws(bytes, after_gen);
        }

        if cur >= bytes.len() || bytes[cur] != b'(' {
            continue;
        }
        let Some(cmd) = first_quoted_literal(&stripped[cur + 1..]) else {
            continue;
        };
        if !is_ident(cmd) {
            continue;
        }
        let line_no = 1 + bytes[..idx].iter().filter(|&&b| b == b'\n').count();
        out.push(TauriInvoke {
            name: cmd.to_string(),
            block: block.to_string(),
            cite: format!("{path}:{line_no}"),
        });
    }
}

fn skip_balanced_generics(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = start;
    let limit = (start + 240).min(bytes.len());
    while i < limit {
        match bytes[i] {
            b'<' => depth += 1,
            b'>' if i > 0 && bytes[i - 1] != b'=' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            b';' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn normalize_route_ref(raw: &str, is_output: bool) -> Option<(Option<String>, String)> {
    let mut s = raw.trim();
    let mut method = None;
    for m in ["GET ", "POST ", "PUT ", "DELETE ", "PATCH "] {
        if let Some(rest) = s.strip_prefix(m) {
            method = Some(m.trim().to_string());
            s = rest.trim();
            break;
        }
    }
    let path_part = if s.starts_with('/') {
        s
    } else if is_output {
        let after_scheme = s
            .strip_prefix("http://")
            .or_else(|| s.strip_prefix("https://"))?;
        let slash = after_scheme.find('/')?;
        let authority = &after_scheme[..slash];
        let host = if let Some(rest) = authority.strip_prefix('[') {
            rest.split(']').next()?
        } else {
            authority.split(':').next()?
        };
        if !matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0" | "::1") {
            return None;
        }
        &after_scheme[slash..]
    } else {
        return None;
    };

    let clean = path_part
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    if clean.is_empty() {
        return None;
    }
    Some((method, clean.to_string()))
}

#[derive(Clone, Copy)]
pub(crate) enum CommentStyle {
    C,
    Python,
    Sql,
}

#[derive(Clone, Copy)]
pub(crate) struct CommentOptions {
    pub(crate) style: CommentStyle,
    pub(crate) preserve_lines: bool,
    pub(crate) rust_char_literals: bool,
}

pub(crate) fn rust_char_literal_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    if bytes.get(start + 1) == Some(&b'\\') {
        let mut i = start + 2;
        let limit = (start + 16).min(bytes.len());
        while i < limit {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            if bytes[i] == b'\n' {
                return None;
            }
            i += 1;
        }
        return None;
    }
    let ch = s.get(start + 1..)?.chars().next()?;
    if ch == '\'' || ch == '\\' || ch == '\n' {
        return None;
    }
    let after = start + 1 + ch.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

pub(crate) fn strip_comments_with(text: &str, opts: CommentOptions, in_block: &mut bool) -> String {
    if matches!(opts.style, CommentStyle::Python) {
        let mut out = String::with_capacity(text.len());
        let mut quote: Option<char> = None;
        let mut escaped = false;
        let mut in_line_comment = false;
        for ch in text.chars() {
            if in_line_comment {
                if ch == '\n' {
                    in_line_comment = false;
                    out.push('\n');
                }
                continue;
            }
            if let Some(q) = quote {
                out.push(ch);
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            } else if ch == '#' {
                if opts.preserve_lines {
                    in_line_comment = true;
                } else {
                    break;
                }
            } else {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                }
                out.push(ch);
            }
        }
        return out;
    }

    let bytes = text.as_bytes();
    let line_opener = if matches!(opts.style, CommentStyle::Sql) {
        b"--"
    } else {
        b"//"
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut in_line_comment = false;
    while i < bytes.len() {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
                out.push('\n');
            }
            i += 1;
            continue;
        }
        if *in_block {
            if bytes[i] == b'\n' && opts.preserve_lines {
                out.push('\n');
                i += 1;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
                if opts.preserve_lines {
                    out.push(' ');
                }
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            if let Some(ch) = text[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if i + 1 < bytes.len() && &bytes[i..i + 2] == line_opener {
            if opts.preserve_lines {
                in_line_comment = true;
                i += 2;
                continue;
            }
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'"'
            || bytes[i] == b'`'
            || (bytes[i] == b'\''
                && (!opts.rust_char_literals || rust_char_literal_end(text, i).is_some()))
        {
            quote = Some(bytes[i]);
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn strip_comments_preserve_lines(text: &str, style: CommentStyle) -> String {
    let mut in_block = false;
    strip_comments_with(
        text,
        CommentOptions {
            style,
            preserve_lines: true,
            rust_char_literals: false,
        },
        &mut in_block,
    )
}

pub(crate) fn scan_first_string_literal(
    s: &str,
    allow_raw: bool,
    reject_interpolation: bool,
) -> Option<&str> {
    let trimmed = s.trim_start();
    let (quote, rest) = if allow_raw {
        trimmed.strip_prefix("r\"").map(|r| (b'"', r))
    } else {
        None
    }
    .or_else(|| trimmed.strip_prefix('"').map(|r| (b'"', r)))
    .or_else(|| trimmed.strip_prefix('\'').map(|r| (b'\'', r)))
    .or_else(|| trimmed.strip_prefix('`').map(|r| (b'`', r)))?;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            let val = &rest[..i];
            if quote == b'`' && reject_interpolation && val.contains("${") {
                return None;
            }
            return Some(val);
        }
        i += 1;
    }
    None
}

fn first_quoted_literal(s: &str) -> Option<&str> {
    scan_first_string_literal(s, false, true)
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn detects_pyo3_tauri_http_and_sql_bridges_precisely() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };

        write(
            "crates/pyext/src/lib.rs",
            r#"
#[pyfunction]
#[pyo3(name = "fast_hash")]
fn fast_hash_impl(x: &str) -> usize { x.len() }

#[pymodule]
fn pyext(_m: &Bound<'_, PyModule>) -> PyResult<()> { Ok(()) }
"#,
        );
        write(
            "crates/pymod/src/lib.rs",
            r#"
#[pymodule]
mod native_mod {
    #[pyfunction]
    fn crunch() {}
}
"#,
        );
        write(
            "pyapp/main.py",
            r#"
from pyext import fast_hash
import native_mod
from .local_helper import util
import requests

def run():
    requests.get("http://localhost:8080/v1/orders")
    requests.get("https://api.example.com/v1/orders")
    q = "SELECT id FROM orders"
"#,
        );
        write("pyapp/local_helper.py", "def util(): pass\n");

        write(
            "src-tauri/src/lib.rs",
            r#"
#[tauri::command]
pub async fn sync_now() -> Result<(), String> {
    let _sql = "INSERT INTO orders (id) VALUES (1)";
    let _r = router.route("/v1/orders", post(handle));
    Ok(())
}
"#,
        );
        write(
            "frontend/app.ts",
            r#"
// invoke("ignored_comment")
export async function sync() {
  reinvoke("sync_now");
  await invoke<void>("sync_now");
  await core.invoke(
    'sync_now'
  );
  await fetch("/v1/orders");
}
"#,
        );

        let mut files = HashMap::new();
        for (rel, blk) in [
            ("crates/pyext/src/lib.rs", "crates/pyext"),
            ("crates/pymod/src/lib.rs", "crates/pymod"),
            ("pyapp/main.py", "pyapp"),
            ("pyapp/local_helper.py", "pyapp"),
            ("src-tauri/src/lib.rs", "src-tauri"),
            ("frontend/app.ts", "frontend"),
        ] {
            files.insert(rel.to_string(), blk.to_string());
        }

        let bridges = detect(root, &files);
        let find = |from: &str, to: &str, kind: &str| {
            bridges
                .iter()
                .find(|b| b["from"] == from && b["to"] == to && b["kind"] == kind)
                .unwrap_or_else(|| panic!("missing bridge {from} -> {to} ({kind}): {bridges:#?}"))
        };

        let pyo3_fn = find("pyapp", "crates/pyext", "pyo3");
        assert_eq!(pyo3_fn["items"], json!(["pyext.fast_hash"]));
        assert_eq!(pyo3_fn["origin"], "static_bridge");
        assert!(
            pyo3_fn["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e.as_str().unwrap().starts_with("crates/pyext/src/lib.rs:")),
            "{pyo3_fn}"
        );

        let pyo3_mod = find("pyapp", "crates/pymod", "pyo3");
        assert_eq!(pyo3_mod["items"], json!(["native_mod"]));

        let tauri = find("frontend", "src-tauri", "tauri_ipc");
        assert_eq!(tauri["items"], json!(["sync_now"]));
        assert_eq!(tauri["label"], "tauri: sync_now");
        assert_eq!(
            tauri["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e.as_str().unwrap().starts_with("frontend/app.ts:"))
                .count(),
            2,
            "both real invoke lines (single-line and multiline) should be cited, not reinvoke/comment: {tauri}"
        );

        let http_ts = find("frontend", "src-tauri", "http_route");
        assert_eq!(http_ts["items"], json!(["POST /v1/orders"]));

        let sql = find("src-tauri", "pyapp", "sql_table");
        assert_eq!(sql["items"], json!(["orders"]));

        // `requests.get("http://localhost:8080/v1/orders")` has method GET while server is POST, so it must NOT match POST /v1/orders.
        assert!(
            !bridges
                .iter()
                .any(|b| b["from"] == "pyapp" && b["kind"] == "http_route"),
            "mismatched HTTP method or external URL should not bridge: {bridges:#?}"
        );

        // Determinism across repeated calls.
        assert_eq!(bridges, detect(root, &files));
    }

    #[test]
    fn rust_lifetimes_do_not_hide_commented_out_tauri_commands() {
        let rust = r#"
pub fn helper<'a>(state: State<'_, AppState>, x: &'a str) -> char {
    let _c = 'x';
    let _q = '"';
    let _esc = '\'';
    'a'
}

/*
#[tauri::command]
pub fn old_commented_cmd() {}
*/

#[tauri::command]
pub fn live_cmd(state: State<'_, AppState>) {
    let _s = "it's still live";
}
"#;
        let mut py_modules = Vec::new();
        let mut py_funcs = Vec::new();
        let mut tauri_cmds = Vec::new();
        extract_rust_bridges(
            rust,
            "src-tauri/src/lib.rs",
            "src-tauri",
            &mut py_modules,
            &mut py_funcs,
            &mut tauri_cmds,
        );
        let names: Vec<&str> = tauri_cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["live_cmd"]);
    }
}
