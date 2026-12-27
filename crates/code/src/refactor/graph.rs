use super::*;
use std::rc::Rc;

/// Supported source language family for AST parsing and import rewriting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum CodeLang {
    Rust,
    Ts,
    Tsx,
    Js,
    Python,
    Java,
    Go,
}

impl CodeLang {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        Some(match path.rsplit('.').next()? {
            "rs" => Self::Rust,
            "ts" | "mts" | "cts" => Self::Ts,
            "tsx" => Self::Tsx,
            "js" | "jsx" | "mjs" | "cjs" => Self::Js,
            "py" => Self::Python,
            "java" => Self::Java,
            "go" => Self::Go,
            _ => return None,
        })
    }

    pub(super) fn same_family(self, other: Self) -> bool {
        match (self, other) {
            (Self::Ts | Self::Tsx | Self::Js, Self::Ts | Self::Tsx | Self::Js) => true,
            _ => self == other,
        }
    }

    pub(super) fn ts_language(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Ts => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Js => tree_sitter_javascript::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Java => tree_sitter_java::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }
}

/// Deepest AST the planner accepts. `walk_rename_ast`, `collect_pattern_idents`, the Rust `use`/path
/// helpers and their siblings recurse once per tree level, so a hostile file nested millions of
/// levels deep would overflow the thread stack and abort the process. Real source stays far below.
pub(super) const MAX_AST_DEPTH: usize = 512;

/// A source file nests deeper than [`MAX_AST_DEPTH`]; `plan_refactor` turns it into a
/// `parse_depth_exceeded` conflict.
#[derive(Debug)]
pub(super) struct ParseDepthExceeded {
    pub(super) path: String,
}

impl std::fmt::Display for ParseDepthExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` nests deeper than {MAX_AST_DEPTH} syntax levels; refactor planning skipped it",
            self.path
        )
    }
}

impl std::error::Error for ParseDepthExceeded {}

impl ParseDepthExceeded {
    pub(super) fn conflict(&self) -> RefactorConflict {
        RefactorConflict::at("parse_depth_exceeded", &self.path, None, self.to_string())
    }
}

/// Parse `text` and refuse trees deeper than [`MAX_AST_DEPTH`] before any recursive walk sees them.
pub(super) fn parse_tree(lang: CodeLang, path: &str, text: &str) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&lang.ts_language())
        .context("failed to configure tree-sitter language")?;
    parse_tree_with(&mut parser, path, text)
}

/// Like [`parse_tree`] but reuses a parser already configured for the file's language.
pub(super) fn parse_tree_with(parser: &mut Parser, path: &str, text: &str) -> Result<Tree> {
    let tree = parser
        .parse(text, None)
        .context("tree-sitter failed to parse source file")?;
    if ast_depth_exceeds(tree.root_node(), MAX_AST_DEPTH) {
        return Err(ParseDepthExceeded {
            path: path.to_string(),
        }
        .into());
    }
    Ok(tree)
}

/// Iterative (heap-free, stack-safe) check that no node sits more than `limit` levels below `root`.
pub(super) fn ast_depth_exceeds(root: Node<'_>, limit: usize) -> bool {
    let mut cursor = root.walk();
    let mut depth = 0usize;
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            if depth > limit {
                return true;
            }
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
            depth -= 1;
        }
    }
}

pub(super) fn validate_identifier(
    lang: CodeLang,
    ident: &str,
) -> std::result::Result<(), &'static str> {
    if ident.is_empty() {
        return Err("identifier cannot be empty");
    }
    if ident == "_" {
        return Err("`_` is a wildcard, not a rename target");
    }
    if ident.len() > 128 {
        return Err("identifier exceeds 128 characters");
    }
    let bytes = ident.as_bytes();
    let allow_dollar = matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js);
    let first_ok =
        bytes[0].is_ascii_alphabetic() || bytes[0] == b'_' || (allow_dollar && bytes[0] == b'$');
    if !first_ok {
        return Err("identifier must start with an ASCII letter or underscore");
    }
    let rest_ok = bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || (allow_dollar && b == b'$'));
    if !rest_ok {
        return Err("identifier contains invalid characters");
    }
    let keyword = match lang {
        CodeLang::Rust => matches!(
            ident,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "Self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
                | "abstract"
                | "become"
                | "box"
                | "do"
                | "final"
                | "macro"
                | "override"
                | "priv"
                | "try"
                | "typeof"
                | "unsized"
                | "virtual"
                | "yield"
                | "gen"
        ),
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => matches!(
            ident,
            "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "debugger"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "function"
                | "if"
                | "import"
                | "in"
                | "instanceof"
                | "let"
                | "new"
                | "null"
                | "return"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "typeof"
                | "var"
                | "void"
                | "while"
                | "with"
                | "yield"
                | "await"
                | "implements"
                | "interface"
                | "package"
                | "private"
                | "protected"
                | "public"
                | "static"
        ),
        CodeLang::Python => matches!(
            ident,
            "False"
                | "None"
                | "True"
                | "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "try"
                | "while"
                | "with"
                | "yield"
                | "match"
                | "case"
        ),
        CodeLang::Go => matches!(
            ident,
            "break"
                | "default"
                | "func"
                | "interface"
                | "select"
                | "case"
                | "defer"
                | "go"
                | "map"
                | "struct"
                | "chan"
                | "else"
                | "goto"
                | "package"
                | "switch"
                | "const"
                | "fallthrough"
                | "if"
                | "range"
                | "type"
                | "continue"
                | "for"
                | "import"
                | "return"
                | "var"
        ),
        CodeLang::Java => matches!(
            ident,
            "abstract"
                | "assert"
                | "boolean"
                | "break"
                | "byte"
                | "case"
                | "catch"
                | "char"
                | "class"
                | "const"
                | "continue"
                | "default"
                | "do"
                | "double"
                | "else"
                | "enum"
                | "extends"
                | "final"
                | "finally"
                | "float"
                | "for"
                | "goto"
                | "if"
                | "implements"
                | "import"
                | "instanceof"
                | "int"
                | "interface"
                | "long"
                | "native"
                | "new"
                | "package"
                | "private"
                | "protected"
                | "public"
                | "return"
                | "short"
                | "static"
                | "strictfp"
                | "super"
                | "switch"
                | "synchronized"
                | "this"
                | "throw"
                | "throws"
                | "transient"
                | "try"
                | "void"
                | "volatile"
                | "while"
                | "true"
                | "false"
                | "null"
        ),
    };
    if keyword {
        return Err("identifier is a reserved language keyword");
    }
    Ok(())
}

/// The code graph of one plan: an open read-only SQLite graph, queried only for what the refactor kind needs, or the
/// in-memory parse of an unindexed project.
#[derive(Debug)]
pub(super) struct GraphData {
    source: GraphSource,
    pub(super) files: Vec<String>,
}

#[derive(Debug)]
enum GraphSource {
    Db(Connection),
    Memory {
        defs: Vec<DefEntry>,
        refs: Vec<RefEntry>,
    },
}

impl GraphData {
    /// Definitions called `name` (all a rename can target), by path, line and id.
    pub(super) fn defs_named(&self, name: &str) -> Result<Vec<DefEntry>> {
        match &self.source {
            GraphSource::Db(c) => query_defs(c, "s.name = ?1", name),
            GraphSource::Memory { defs, .. } => {
                Ok(defs.iter().filter(|d| d.name == name).cloned().collect())
            }
        }
    }

    /// Definitions in the file `path` (all a move or dissolve checks), by line and id.
    pub(super) fn defs_in_file(&self, path: &str) -> Result<Vec<DefEntry>> {
        match &self.source {
            GraphSource::Db(c) => query_defs(c, "f.path = ?1", path),
            GraphSource::Memory { defs, .. } => {
                Ok(defs.iter().filter(|d| d.path == path).cloned().collect())
            }
        }
    }

    /// Call sites the indexer could not resolve to a definition, whose called name is `name`, as `(path, line)`.
    /// An unindexed (in-memory) graph records none.
    pub(super) fn unresolved_named(&self, name: &str) -> Result<Vec<(String, usize)>> {
        let GraphSource::Db(c) = &self.source else {
            return Ok(Vec::new());
        };
        let mut q = c.prepare(
            "SELECT f.path, u.line FROM unresolved_calls u JOIN files f ON f.id = u.file_id
             WHERE u.name = ?1 ORDER BY f.path, u.line",
        )?;
        let rows = q.query_map([name], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(1) as usize))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (raw, line) = row?;
            if let Ok(path) = normalize_rel_path(&raw) {
                out.push((path, line));
            }
        }
        Ok(out)
    }

    /// References to any of `ids`, by path, line and symbol.
    pub(super) fn refs_to(&self, ids: &[i64]) -> Result<Vec<RefEntry>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        match &self.source {
            GraphSource::Db(c) => query_refs(c, ids),
            GraphSource::Memory { refs, .. } => Ok(refs
                .iter()
                .filter(|r| ids.contains(&r.symbol_id))
                .cloned()
                .collect()),
        }
    }
}

fn query_defs(c: &Connection, filter: &str, value: &str) -> Result<Vec<DefEntry>> {
    let mut q = c.prepare(&format!(
        "SELECT s.id, s.scip, s.name, s.kind, s.signature, f.path, s.line, s.end_line
         FROM symbols s JOIN files f ON f.id = s.file_id
         WHERE {filter}
         ORDER BY f.path, s.line, s.id"
    ))?;
    let rows = q.query_map([value], |r| {
        Ok(DefEntry {
            id: r.get(0)?,
            scip: r.get(1)?,
            name: r.get(2)?,
            kind: r.get(3)?,
            signature: r.get(4)?,
            path: normalize_rel_path(&r.get::<_, String>(5)?).unwrap_or_default(),
            line: r.get::<_, i64>(6)?.max(1) as usize,
            end_line: r.get::<_, i64>(7)?.max(1) as usize,
        })
    })?;
    let mut defs = Vec::new();
    for row in rows {
        let d = row?;
        if !d.path.is_empty() {
            defs.push(d);
        }
    }
    Ok(defs)
}

fn query_refs(c: &Connection, ids: &[i64]) -> Result<Vec<RefEntry>> {
    let mut q = c.prepare(
        "SELECT r.symbol_id, f.path, r.line
         FROM refs r
         JOIN files f ON f.id = r.file_id
         WHERE r.symbol_id IN (SELECT value FROM json_each(?1))
         ORDER BY f.path, r.line, r.symbol_id",
    )?;
    let rows = q.query_map([serde_json::to_string(ids)?], |r| {
        let raw_path: String = r.get(1)?;
        Ok(RefEntry {
            symbol_id: r.get(0)?,
            path: normalize_rel_path(&raw_path).unwrap_or_default(),
            line: r.get::<_, i64>(2)?.max(1) as usize,
        })
    })?;
    let mut refs = Vec::new();
    for row in rows {
        let rf = row?;
        if !rf.path.is_empty() {
            refs.push(rf);
        }
    }
    Ok(refs)
}

#[derive(Debug, Clone)]
pub(super) struct DefEntry {
    pub(super) id: i64,
    pub(super) scip: String,
    pub(super) name: String,
    pub(super) kind: String,
    pub(super) signature: String,
    pub(super) path: String,
    pub(super) line: usize,
    pub(super) end_line: usize,
}

#[derive(Debug, Clone)]
pub(super) struct RefEntry {
    pub(super) symbol_id: i64,
    pub(super) path: String,
    pub(super) line: usize,
}

pub(super) fn load_graph(db: Option<&Path>, root: &Path) -> Result<GraphData> {
    let mut workspace_files = crate::ts::candidates(root);
    workspace_files.sort();
    workspace_files.dedup();

    if let Some(db_path) = db.filter(|p| p.is_file()) {
        let c: Connection =
            crate::query::open_graph_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| format!("failed to open code graph at {}", db_path.display()))?;
        return Ok(GraphData {
            source: GraphSource::Db(c),
            files: workspace_files,
        });
    }

    // Fallback: 100% read-only in-memory tree-sitter graph build when DB is absent.
    let project = root.file_name().map_or_else(
        || "project".into(),
        |n| n.to_string_lossy().replace(' ', "_"),
    );
    let (docs, _) = crate::ts::index(root, &project)?;
    // `ts::index` enforces the same MAX_AST_DEPTH and yields nothing for a file over it, so a file with an occurrence
    // has passed. Only the others still need parsing here, to report a too-deep one.
    let passed: HashSet<&str> = docs
        .iter()
        .filter(|d| !d.occurrences.is_empty())
        .map(|d| d.path.as_str())
        .collect();
    let guard = crate::read::GuardCtx::new(root);
    let mut cache = PlanFileCache::default();
    for rel in &workspace_files {
        if passed.contains(rel.as_str()) {
            continue;
        }
        let Some(lang) = CodeLang::from_path(rel) else {
            continue;
        };
        if let Ok(live) = read_live_file_with_guard(&guard, rel) {
            cache.parse_text(lang, rel, &live.guarded.text)?;
        }
    }
    let mut symbol_ids: HashMap<String, i64> = HashMap::new();
    let mut defs = Vec::new();
    let mut next_id = 1i64;
    for d in &docs {
        let Ok(path) = normalize_rel_path(&d.path) else {
            continue;
        };
        for o in &d.occurrences {
            if o.roles & scip::DEFINITION == 0 {
                continue;
            }
            let info = d.symbols.iter().find(|s| s.symbol == o.symbol);
            let name = info
                .map(|s| s.display_name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| scip_short_name(&o.symbol));
            let kind = scip_kind(&o.symbol);
            let signature = info.map(|s| s.signature.clone()).unwrap_or_default();
            let id = *symbol_ids.entry(o.symbol.clone()).or_insert_with(|| {
                let id = next_id;
                next_id += 1;
                id
            });
            defs.push(DefEntry {
                id,
                scip: o.symbol.clone(),
                name,
                kind: kind.to_string(),
                signature,
                path: path.clone(),
                line: (o.range[0] + 1).max(1) as usize,
                end_line: (o.range[2] + 1).max(1) as usize,
            });
        }
    }
    let mut refs = Vec::new();
    for d in &docs {
        let Ok(path) = normalize_rel_path(&d.path) else {
            continue;
        };
        for o in &d.occurrences {
            if o.roles & scip::DEFINITION != 0 {
                continue;
            }
            if let Some(&symbol_id) = symbol_ids.get(&o.symbol) {
                refs.push(RefEntry {
                    symbol_id,
                    path: path.clone(),
                    line: (o.range[0] + 1).max(1) as usize,
                });
            }
        }
    }
    Ok(GraphData {
        source: GraphSource::Memory { defs, refs },
        files: workspace_files,
    })
}

pub(super) fn scip_kind(symbol: &str) -> &'static str {
    crate::kind(symbol)
}

pub(super) fn scip_short_name(symbol: &str) -> String {
    crate::short_name(symbol, &HashSet::new())
}

/// Verify repo root directory itself is a valid, non-symlink directory and return display root + canon root.
pub(super) fn check_root(root: &Path) -> Result<(String, PathBuf)> {
    let abs = std::path::absolute(root)
        .with_context(|| format!("invalid project root {}", root.display()))?;
    let meta = fs::symlink_metadata(&abs)
        .with_context(|| format!("project root {} does not exist", abs.display()))?;
    ensure!(
        !footnote_core::is_link(&abs) && !meta.file_type().is_symlink(),
        "project root {} cannot be a symlink or reparse point",
        abs.display()
    );
    ensure!(
        meta.is_dir(),
        "project root {} is not a directory",
        abs.display()
    );
    let canon = fs::canonicalize(&abs)
        .with_context(|| format!("failed to canonicalize {}", abs.display()))?;
    Ok((abs.to_string_lossy().into_owned(), canon))
}

/// Validate that `raw` stays inside `root` without symlinks/reparse points along any component.
/// If `must_exist` is false, checks existing ancestor directories and requires the destination not to exist.
pub(super) fn validate_repo_path(
    root: &Path,
    canon_root: &Path,
    raw: &str,
    must_exist: bool,
) -> std::result::Result<String, RefactorConflict> {
    let norm = normalize_rel_path(raw).map_err(|r| {
        RefactorConflict::new(r.code(), format!("path {raw:?} rejected: {}", r.message()))
    })?;
    guard_not_excluded(root, &norm)
        .map_err(|r| RefactorConflict::at(r.code(), norm.clone(), None, r.message()))?;
    let canon_deepest = validate_repo_path_components(root, canon_root, &norm, must_exist)?;
    guard_canonical_not_excluded(root, canon_root, &canon_deepest)
        .map_err(|r| RefactorConflict::at(r.code(), norm.clone(), None, r.message()))?;
    Ok(norm)
}

pub(super) fn validate_repo_path_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    canon_root: &Path,
    raw: &str,
    must_exist: bool,
) -> std::result::Result<String, RefactorConflict> {
    let norm = normalize_rel_path(raw).map_err(|r| {
        RefactorConflict::new(r.code(), format!("path {raw:?} rejected: {}", r.message()))
    })?;
    guard
        .not_excluded(&norm)
        .map_err(|r| RefactorConflict::at(r.code(), norm.clone(), None, r.message()))?;
    let canon_deepest = validate_repo_path_components(root, canon_root, &norm, must_exist)?;
    // Canonical spelling of the existing part: a case-variant of an excluded path must not slip through.
    guard
        .canonical_not_excluded(canon_root, &canon_deepest)
        .map_err(|r| RefactorConflict::at(r.code(), norm.clone(), None, r.message()))?;
    Ok(norm)
}

fn validate_repo_path_components(
    root: &Path,
    canon_root: &Path,
    norm: &str,
    must_exist: bool,
) -> std::result::Result<PathBuf, RefactorConflict> {
    let segs: Vec<&str> = norm.split('/').collect();
    let mut cur = root.to_path_buf();
    let mut deepest_existing = root.to_path_buf();
    for (idx, seg) in segs.iter().enumerate() {
        cur.push(seg);
        let is_leaf = idx + 1 == segs.len();
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if footnote_core::is_link(&cur) || meta.file_type().is_symlink() {
                    return Err(RefactorConflict::at(
                        "symlink_refused",
                        norm,
                        None,
                        format!(
                            "symlinks and reparse points are refused at `{}`",
                            cur.display()
                        ),
                    ));
                }
                if !is_leaf && !meta.is_dir() {
                    return Err(RefactorConflict::at(
                        "path_conflict",
                        norm,
                        None,
                        format!("parent segment `{seg}` in `{norm}` is not a directory"),
                    ));
                }
                if is_leaf && !must_exist {
                    return Err(RefactorConflict::at(
                        "destination_exists",
                        norm,
                        None,
                        format!("destination `{norm}` already exists"),
                    ));
                }
                deepest_existing = cur.clone();
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return Err(RefactorConflict::at(
                        "source_missing",
                        norm,
                        None,
                        format!("source file `{norm}` does not exist"),
                    ));
                }
                break;
            }
            Err(e) => {
                return Err(RefactorConflict::at(
                    "io_error",
                    norm,
                    None,
                    format!("failed to inspect path: {e}"),
                ));
            }
        }
    }
    let canon_deepest = fs::canonicalize(&deepest_existing).map_err(|e| {
        RefactorConflict::at("io_error", norm, None, format!("canonicalize failed: {e}"))
    })?;
    if !canon_deepest.starts_with(canon_root) {
        return Err(RefactorConflict::at(
            "path_outside_root",
            norm,
            None,
            "path escapes repository root",
        ));
    }
    Ok(canon_deepest)
}

/// Read an existing repo-relative file strictly preserving raw bytes + SHA-256 + UTF-8 text.
pub(super) struct LiveFile {
    pub(super) guarded: GuardedFile,
}

impl LiveFile {
    /// Raw bytes of the guarded text, borrowed (no second copy of the file).
    pub(super) fn bytes(&self) -> &[u8] {
        self.guarded.text.as_bytes()
    }
}

pub(super) fn read_live_file(
    root: &Path,
    rel: &str,
) -> std::result::Result<LiveFile, RefactorConflict> {
    let guarded = safe_read_source(root, rel).map_err(|r| {
        RefactorConflict::at(r.code(), rel, None, format!("`{rel}`: {}", r.message()))
    })?;
    Ok(LiveFile { guarded })
}

pub(super) fn read_live_file_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    rel: &str,
) -> std::result::Result<LiveFile, RefactorConflict> {
    let guarded = guard.read(rel).map_err(|r| {
        RefactorConflict::at(r.code(), rel, None, format!("`{rel}`: {}", r.message()))
    })?;
    Ok(LiveFile { guarded })
}

/// Why a cached parse produced no tree; replayed to each pass exactly as a fresh `parse_tree` would fail.
pub(super) enum ParseFailure {
    Depth(String),
    Other(String),
}

pub(super) struct CachedFile {
    pub(super) live: Rc<LiveFile>,
    pub(super) tree: std::result::Result<Tree, ParseFailure>,
}

impl CachedFile {
    /// The parsed tree, or the error a fresh `parse_tree` of this file would give.
    pub(super) fn tree(&self) -> Result<&Tree> {
        match &self.tree {
            Ok(tree) => Ok(tree),
            Err(ParseFailure::Depth(path)) => Err(ParseDepthExceeded { path: path.clone() }.into()),
            Err(ParseFailure::Other(msg)) => Err(anyhow::anyhow!("{msg}")),
        }
    }
}

/// Per-plan cache: each workspace file is read (guarded) and parsed at most once, filled lazily and
/// shared by the cycle check and the import rewrite. One `Parser` is kept per language.
#[derive(Default)]
pub(super) struct PlanFileCache {
    pub(super) files: HashMap<String, Option<Rc<CachedFile>>>,
    pub(super) parsers: HashMap<CodeLang, Parser>,
    pub(super) reads: usize,
    pub(super) parses: usize,
}

impl PlanFileCache {
    pub(super) fn get_with_guard(
        &mut self,
        guard: &crate::read::GuardCtx<'_>,
        rel: &str,
        lang: CodeLang,
    ) -> Option<&CachedFile> {
        if !self.files.contains_key(rel) {
            // An unreadable file is remembered as `None`.
            let _ = self.load(guard, rel, lang);
        }
        self.files.get(rel).and_then(Option::as_deref)
    }

    /// The cached file as a shared handle, read and parsed on first use; the guard's refusal when it cannot be read.
    pub(super) fn load(
        &mut self,
        guard: &crate::read::GuardCtx<'_>,
        rel: &str,
        lang: CodeLang,
    ) -> std::result::Result<Rc<CachedFile>, RefactorConflict> {
        if let Some(Some(hit)) = self.files.get(rel) {
            return Ok(Rc::clone(hit));
        }
        self.reads += 1;
        match read_live_file_with_guard(guard, rel) {
            Ok(live) => Ok(self.adopt(rel, lang, Rc::new(live))),
            Err(c) => {
                self.files.insert(rel.to_string(), None);
                Err(c)
            }
        }
    }

    /// Cache a file the caller has already read, so later passes neither read nor parse it again.
    pub(super) fn adopt(
        &mut self,
        rel: &str,
        lang: CodeLang,
        live: Rc<LiveFile>,
    ) -> Rc<CachedFile> {
        self.parses += 1;
        let tree = self.parse(lang, &live);
        let file = Rc::new(CachedFile { live, tree });
        self.files.insert(rel.to_string(), Some(Rc::clone(&file)));
        file
    }

    pub(super) fn parse_text(&mut self, lang: CodeLang, rel: &str, text: &str) -> Result<Tree> {
        let parser = match self.parsers.entry(lang) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let mut parser = Parser::new();
                parser
                    .set_language(&lang.ts_language())
                    .context("failed to configure tree-sitter language")?;
                v.insert(parser)
            }
        };
        parse_tree_with(parser, rel, text)
    }

    fn parse(
        &mut self,
        lang: CodeLang,
        live: &LiveFile,
    ) -> std::result::Result<Tree, ParseFailure> {
        self.parse_text(lang, &live.guarded.rel_path, &live.guarded.text)
            .map_err(|e| match e.downcast_ref::<ParseDepthExceeded>() {
                Some(d) => ParseFailure::Depth(d.path.clone()),
                None => ParseFailure::Other(format!("{e:#}")),
            })
    }
}

/// Build an unsafe conflict-only [`RefactorPlan`].
pub(super) fn blocked_plan(
    kind: RefactorKind,
    root_str: String,
    target: &str,
    to: &str,
    mut conflicts: Vec<RefactorConflict>,
) -> RefactorPlan {
    sort_dedup_conflicts(&mut conflicts);
    let summary = format!("blocked: {} conflict(s)", conflicts.len());
    RefactorPlan {
        version: REFACTOR_PLAN_VERSION,
        kind,
        root: root_str,
        target: target.to_string(),
        to: to.to_string(),
        safe: false,
        conflicts,
        files: vec![],
        summary,
    }
}

pub(super) fn sort_dedup_conflicts(conflicts: &mut Vec<RefactorConflict>) {
    conflicts.sort();
    conflicts.dedup();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_file_cache_get_with_guard_and_parse_text_reuse_parser() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.rs");
        let b = dir.path().join("b.rs");
        fs::write(&a, "pub fn a() -> i32 { 1 }\n").unwrap();
        fs::write(&b, "pub fn b() -> i32 { 2 }\n").unwrap();
        let (_, canon) = check_root(dir.path()).unwrap();
        let guard = crate::read::GuardCtx::new(dir.path());
        assert_eq!(
            validate_repo_path_with_guard(&guard, dir.path(), &canon, "a.rs", true).unwrap(),
            "a.rs"
        );
        let mut cache = PlanFileCache::default();
        assert!(
            cache
                .get_with_guard(&guard, "a.rs", CodeLang::Rust)
                .is_some()
        );
        assert!(
            cache
                .get_with_guard(&guard, "a.rs", CodeLang::Rust)
                .is_some()
        );
        assert!(
            cache
                .get_with_guard(&guard, "b.rs", CodeLang::Rust)
                .is_some()
        );
        assert_eq!(cache.reads, 2);
        assert_eq!(cache.parses, 2);
        assert_eq!(cache.parsers.len(), 1);
        let live_a = read_live_file_with_guard(&guard, "a.rs").unwrap();
        let tree = cache
            .parse_text(
                CodeLang::Rust,
                &live_a.guarded.rel_path,
                &live_a.guarded.text,
            )
            .unwrap();
        assert_eq!(tree.root_node().kind(), "source_file");
        assert_eq!(cache.parsers.len(), 1);
    }

    #[test]
    fn unindexed_fallback_reports_a_too_deep_file_in_every_language() {
        let nest = format!("{}1{}", "(".repeat(600), ")".repeat(600));
        for (name, body) in [
            ("deep.rs", format!("pub fn f() -> i32 {{ {nest} }}\n")),
            ("deep.py", format!("def f():\n    return {nest}\n")),
            ("deep.ts", format!("export const x = {nest};\n")),
            ("deep.tsx", format!("export const x = {nest};\n")),
            ("deep.js", format!("export const x = {nest};\n")),
            (
                "Deep.java",
                format!("class Deep {{ int f() {{ return {nest}; }} }}\n"),
            ),
            (
                "deep.go",
                format!("package p\nfunc f() int {{ return {nest} }}\n"),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(name), body).unwrap();
            let err = load_graph(None, dir.path()).unwrap_err();
            assert_eq!(
                err.downcast_ref::<ParseDepthExceeded>()
                    .map(|d| d.path.as_str()),
                Some(name),
                "{err:#}"
            );
        }
    }
}
