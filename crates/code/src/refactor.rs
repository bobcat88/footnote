//! Atomic workspace refactor planner (read-only) and conflict/precondition-verified executor (#53).
//!
//! Planning (`plan_refactor`) never modifies workspace files or the code graph database: it emits a
//! deterministic [`RefactorPlan`] JSON payload with exact byte spans, live SHA-256 preconditions,
//! and conflict diagnostics (syntax, ambiguity, collisions, visibility boundaries, import cycles,
//! path containment, and symlink/reparse-point checks). Execution (`apply_plan`) verifies every
//! conflict and live SHA-256 precondition upfront before touching disk, snapshots original bytes in
//! memory, rolls back all changes if any step fails mid-apply, and updates an existing code graph DB
//! on success.

use crate::read::{
    GuardedFile, MAX_SOURCE_FILE_BYTES, guard_canonical_not_excluded, guard_not_excluded,
    normalize_rel_path, parse_symbol_query, safe_read_source,
};
use crate::scip;
use crate::ts::{dir_of, normalize_repo_path, resolve_relative_js_import, strip_js_ext};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser, Tree};

/// Schema version for [`RefactorPlan`] JSON documents.
pub const REFACTOR_PLAN_VERSION: u32 = 1;

/// Supported atomic workspace refactor operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefactorKind {
    Rename,
    Move,
    Dissolve,
}

impl RefactorKind {
    /// Canonical lowercase JSON/CLI identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::Move => "move",
            Self::Dissolve => "dissolve",
        }
    }

    /// Parse `"rename"`, `"move"`, or `"dissolve"`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "rename" => Ok(Self::Rename),
            "move" => Ok(Self::Move),
            "dissolve" => Ok(Self::Dissolve),
            other => bail!("invalid refactor kind {other:?}: expected rename, move, or dissolve"),
        }
    }
}

/// Filesystem action planned for a single repo-relative path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileAction {
    Edit,
    Create,
    Delete,
}

impl FileAction {
    /// Canonical lowercase action string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Create => "create",
            Self::Delete => "delete",
        }
    }

    /// Parse `"edit"`, `"create"`, or `"delete"`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "edit" => Ok(Self::Edit),
            "create" => Ok(Self::Create),
            "delete" => Ok(Self::Delete),
            other => bail!("invalid file action {other:?}: expected edit, create, or delete"),
        }
    }
}

/// Single exact UTF-8 byte replacement inside an edited file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start_byte: usize,
    pub end_byte: usize,
    pub line: usize,
    pub old_text: String,
    pub new_text: String,
}

impl TextEdit {
    fn to_json(&self) -> Value {
        json!({
            "start_byte": self.start_byte,
            "end_byte": self.end_byte,
            "line": self.line,
            "old_text": self.old_text,
            "new_text": self.new_text,
        })
    }

    fn from_json(v: &Value) -> Result<Self> {
        let obj = v.as_object().context("edit entry must be an object")?;
        let start_byte = json_usize(obj.get("start_byte"), "start_byte")?;
        let end_byte = json_usize(obj.get("end_byte"), "end_byte")?;
        ensure!(
            start_byte <= end_byte,
            "edit start_byte ({start_byte}) exceeds end_byte ({end_byte})"
        );
        let line = json_usize(obj.get("line"), "line")?;
        let old_text = json_string(obj.get("old_text"), "old_text")?;
        let new_text = json_string(obj.get("new_text"), "new_text")?;
        Ok(Self {
            start_byte,
            end_byte,
            line,
            old_text,
            new_text,
        })
    }
}

/// Planned change and live SHA-256 precondition for one repo-relative file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePlan {
    pub path: String,
    pub sha256: String,
    pub action: FileAction,
    pub edits: Vec<TextEdit>,
    pub content: Option<String>,
}

impl FilePlan {
    fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("path".into(), json!(self.path));
        obj.insert("sha256".into(), json!(self.sha256));
        obj.insert("action".into(), json!(self.action.as_str()));
        obj.insert(
            "edits".into(),
            Value::Array(self.edits.iter().map(TextEdit::to_json).collect()),
        );
        if let Some(content) = &self.content {
            obj.insert("content".into(), json!(content));
        }
        Value::Object(obj)
    }

    fn from_json(v: &Value) -> Result<Self> {
        let obj = v.as_object().context("file plan entry must be an object")?;
        let raw_path = json_string(obj.get("path"), "path")?;
        let path = normalize_rel_path(&raw_path)
            .map_err(|r| anyhow::anyhow!("invalid file path {raw_path:?}: {}", r.message()))?;
        let sha256 = json_string(obj.get("sha256"), "sha256")?;
        let action = FileAction::parse(&json_string(obj.get("action"), "action")?)?;
        let edits_val = obj
            .get("edits")
            .and_then(Value::as_array)
            .context("file plan `edits` must be an array")?;
        let mut edits = Vec::with_capacity(edits_val.len());
        for ev in edits_val {
            edits.push(TextEdit::from_json(ev)?);
        }
        validate_non_overlapping_edits(&path, &edits)?;
        let content = match obj.get("content") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => bail!("file plan `content` must be a string"),
        };
        match action {
            FileAction::Create => {
                ensure!(
                    content.is_some(),
                    "create plan for `{path}` requires `content`"
                );
                ensure!(
                    edits.is_empty(),
                    "create plan for `{path}` must not include `edits`"
                );
            }
            FileAction::Edit => {
                ensure!(
                    !sha256.is_empty(),
                    "edit plan for `{path}` requires non-empty `sha256`"
                );
                ensure!(
                    content.is_none(),
                    "edit plan for `{path}` must not include `content`"
                );
            }
            FileAction::Delete => {
                ensure!(
                    !sha256.is_empty(),
                    "delete plan for `{path}` requires non-empty `sha256`"
                );
                ensure!(
                    edits.is_empty(),
                    "delete plan for `{path}` must not include `edits`"
                );
                ensure!(
                    content.is_none(),
                    "delete plan for `{path}` must not include `content`"
                );
            }
        }
        Ok(Self {
            path,
            sha256,
            action,
            edits,
            content,
        })
    }
}

/// Diagnostic explaining why a refactor plan is unsafe or blocked.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RefactorConflict {
    pub kind: String,
    pub path: Option<String>,
    pub line: Option<usize>,
    pub detail: String,
}

impl RefactorConflict {
    fn new(kind: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            path: None,
            line: None,
            detail: detail.into(),
        }
    }

    fn at(
        kind: impl Into<String>,
        path: impl Into<String>,
        line: Option<usize>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            path: Some(path.into()),
            line,
            detail: detail.into(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "path": self.path,
            "line": self.line,
            "detail": self.detail,
        })
    }

    fn from_json(v: &Value) -> Result<Self> {
        let obj = v.as_object().context("conflict entry must be an object")?;
        let kind = json_string(obj.get("kind"), "kind")?;
        let path = match obj.get("path") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => bail!("conflict `path` must be a string or null"),
        };
        let line = match obj.get("line") {
            None | Some(Value::Null) => None,
            Some(v) => Some(json_usize(Some(v), "line")?),
        };
        let detail = json_string(obj.get("detail"), "detail")?;
        Ok(Self {
            kind,
            path,
            line,
            detail,
        })
    }
}

/// Complete deterministic workspace refactor plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefactorPlan {
    pub version: u32,
    pub kind: RefactorKind,
    pub root: String,
    pub target: String,
    pub to: String,
    pub safe: bool,
    pub conflicts: Vec<RefactorConflict>,
    pub files: Vec<FilePlan>,
    pub summary: String,
}

impl RefactorPlan {
    /// Serialize the plan deterministically to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "version": self.version,
            "kind": self.kind.as_str(),
            "root": self.root,
            "target": self.target,
            "to": self.to,
            "safe": self.safe,
            "conflicts": self.conflicts.iter().map(RefactorConflict::to_json).collect::<Vec<_>>(),
            "files": self.files.iter().map(FilePlan::to_json).collect::<Vec<_>>(),
            "summary": self.summary,
        })
    }

    /// Deserialize and structurally validate a [`RefactorPlan`] from JSON.
    pub fn from_json(v: &Value) -> Result<Self> {
        let obj = v
            .as_object()
            .context("refactor plan must be a JSON object")?;
        let version_u64 = obj
            .get("version")
            .and_then(Value::as_u64)
            .context("refactor plan `version` must be an integer")?;
        let version = u32::try_from(version_u64).context("invalid refactor plan `version`")?;
        ensure!(
            version == REFACTOR_PLAN_VERSION,
            "unsupported refactor plan version {version} (expected {REFACTOR_PLAN_VERSION})"
        );
        let kind = RefactorKind::parse(&json_string(obj.get("kind"), "kind")?)?;
        let root = json_string(obj.get("root"), "root")?;
        let target = json_string(obj.get("target"), "target")?;
        let to = json_string(obj.get("to"), "to")?;
        let safe = obj
            .get("safe")
            .and_then(Value::as_bool)
            .context("refactor plan `safe` must be a boolean")?;
        let conflicts_val = obj
            .get("conflicts")
            .and_then(Value::as_array)
            .context("refactor plan `conflicts` must be an array")?;
        let mut conflicts = Vec::with_capacity(conflicts_val.len());
        for cv in conflicts_val {
            conflicts.push(RefactorConflict::from_json(cv)?);
        }
        let files_val = obj
            .get("files")
            .and_then(Value::as_array)
            .context("refactor plan `files` must be an array")?;
        let mut files = Vec::with_capacity(files_val.len());
        for fv in files_val {
            files.push(FilePlan::from_json(fv)?);
        }
        let summary = json_string(obj.get("summary"), "summary")?;
        Ok(Self {
            version,
            kind,
            root,
            target,
            to,
            safe,
            conflicts,
            files,
            summary,
        })
    }
}

/// Execution summary returned by [`apply_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub ok: bool,
    pub kind: RefactorKind,
    pub root: String,
    pub applied_files: usize,
    pub edited: Vec<String>,
    pub created: Vec<String>,
    pub deleted: Vec<String>,
    pub reindexed: bool,
}

impl ApplyReport {
    /// Serialize the execution report to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "kind": self.kind.as_str(),
            "root": self.root,
            "applied_files": self.applied_files,
            "edited": self.edited,
            "created": self.created,
            "deleted": self.deleted,
            "reindexed": self.reindexed,
        })
    }
}

fn json_string(v: Option<&Value>, field: &str) -> Result<String> {
    v.and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("refactor plan `{field}` must be a string"))
}

fn json_usize(v: Option<&Value>, field: &str) -> Result<usize> {
    let n = v
        .and_then(Value::as_u64)
        .with_context(|| format!("refactor plan `{field}` must be a non-negative integer"))?;
    usize::try_from(n).with_context(|| format!("refactor plan `{field}` overflows usize"))
}

fn validate_non_overlapping_edits(path: &str, edits: &[TextEdit]) -> Result<()> {
    let mut prev_end = 0usize;
    for (idx, edit) in edits.iter().enumerate() {
        ensure!(
            edit.start_byte >= prev_end,
            "overlapping or unsorted edits in `{path}` at index {idx}"
        );
        prev_end = edit.end_byte;
    }
    Ok(())
}

/// Supported source language family for AST parsing and import rewriting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CodeLang {
    Rust,
    Ts,
    Tsx,
    Js,
    Python,
    Java,
    Go,
}

impl CodeLang {
    fn from_path(path: &str) -> Option<Self> {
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

    fn same_family(self, other: Self) -> bool {
        match (self, other) {
            (Self::Ts | Self::Tsx | Self::Js, Self::Ts | Self::Tsx | Self::Js) => true,
            _ => self == other,
        }
    }

    fn ts_language(self) -> tree_sitter::Language {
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
const MAX_AST_DEPTH: usize = 512;

/// A source file nests deeper than [`MAX_AST_DEPTH`]; `plan_refactor` turns it into a
/// `parse_depth_exceeded` conflict.
#[derive(Debug)]
struct ParseDepthExceeded {
    path: String,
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
    fn conflict(&self) -> RefactorConflict {
        RefactorConflict::at("parse_depth_exceeded", &self.path, None, self.to_string())
    }
}

/// Parse `text` and refuse trees deeper than [`MAX_AST_DEPTH`] before any recursive walk sees them.
fn parse_tree(lang: CodeLang, path: &str, text: &str) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&lang.ts_language())
        .context("failed to configure tree-sitter language")?;
    parse_tree_with(&mut parser, path, text)
}

/// Like [`parse_tree`] but reuses a parser already configured for the file's language.
fn parse_tree_with(parser: &mut Parser, path: &str, text: &str) -> Result<Tree> {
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
fn ast_depth_exceeds(root: Node<'_>, limit: usize) -> bool {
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

fn validate_identifier(lang: CodeLang, ident: &str) -> std::result::Result<(), &'static str> {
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

/// Graph snapshot loaded read-only from SQLite or parsed in memory when unindexed.
#[derive(Debug, Default)]
struct GraphData {
    defs: Vec<DefEntry>,
    refs: Vec<RefEntry>,
    files: Vec<String>,
}

#[derive(Debug, Clone)]
struct DefEntry {
    id: i64,
    scip: String,
    name: String,
    kind: String,
    signature: String,
    path: String,
    line: usize,
    end_line: usize,
}

#[derive(Debug, Clone)]
struct RefEntry {
    symbol_id: i64,
    path: String,
    line: usize,
}

fn load_graph(db: Option<&Path>, root: &Path) -> Result<GraphData> {
    let mut workspace_files = crate::ts::candidates(root);
    workspace_files.sort();
    workspace_files.dedup();

    if let Some(db_path) = db.filter(|p| p.is_file()) {
        let c = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("failed to open code graph at {}", db_path.display()))?;
        let mut defs = Vec::new();
        {
            let mut q = c.prepare(
                "SELECT s.id, s.scip, s.name, s.kind, s.signature, f.path, s.line, s.end_line
                 FROM symbols s JOIN files f ON f.id = s.file_id
                 ORDER BY f.path, s.line, s.id",
            )?;
            let rows = q.query_map([], |r| {
                Ok(DefEntry {
                    id: r.get(0)?,
                    scip: r.get(1)?,
                    name: r.get(2)?,
                    kind: r.get(3)?,
                    signature: r.get(4)?,
                    path: normalize_rel_path(&r.get::<_, String>(5)?)
                        .unwrap_or_else(|_| String::new()),
                    line: r.get::<_, i64>(6)?.max(1) as usize,
                    end_line: r.get::<_, i64>(7)?.max(1) as usize,
                })
            })?;
            for row in rows {
                let d = row?;
                if !d.path.is_empty() {
                    defs.push(d);
                }
            }
        }
        let mut refs = Vec::new();
        {
            let mut q = c.prepare(
                "SELECT r.symbol_id, f.path, r.line
                 FROM refs r
                 JOIN files f ON f.id = r.file_id
                 ORDER BY f.path, r.line, r.symbol_id",
            )?;
            let rows = q.query_map([], |r| {
                let raw_path: String = r.get(1)?;
                Ok(RefEntry {
                    symbol_id: r.get(0)?,
                    path: normalize_rel_path(&raw_path).unwrap_or_default(),
                    line: r.get::<_, i64>(2)?.max(1) as usize,
                })
            })?;
            for row in rows {
                let rf = row?;
                if !rf.path.is_empty() {
                    refs.push(rf);
                }
            }
        }
        return Ok(GraphData {
            defs,
            refs,
            files: workspace_files,
        });
    }

    // Fallback: 100% read-only in-memory tree-sitter graph build when DB is absent.
    let project = root.file_name().map_or_else(
        || "project".into(),
        |n| n.to_string_lossy().replace(' ', "_"),
    );
    let (docs, _) = crate::ts::index(root, &project)?;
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
        defs,
        refs,
        files: workspace_files,
    })
}

fn scip_kind(symbol: &str) -> &'static str {
    if symbol.ends_with(").") {
        "function"
    } else if symbol.ends_with('#') {
        "type"
    } else if symbol.ends_with('/') {
        "module"
    } else if symbol.ends_with('.') {
        "value"
    } else {
        "other"
    }
}

fn scip_short_name(symbol: &str) -> String {
    let mut s = symbol.trim_end_matches(['.', '#', '/', ':']);
    if s.ends_with(')') {
        s = s.rfind('(').map_or(s, |i| &s[..i]);
    }
    s.rsplit(['/', '#', '.', ' ', ':'])
        .next()
        .unwrap_or(s)
        .trim_matches('`')
        .to_string()
}

/// Verify repo root directory itself is a valid, non-symlink directory and return display root + canon root.
fn check_root(root: &Path) -> Result<(String, PathBuf)> {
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
fn validate_repo_path(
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
                        norm.clone(),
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
                        norm.clone(),
                        None,
                        format!("parent segment `{seg}` in `{norm}` is not a directory"),
                    ));
                }
                if is_leaf && !must_exist {
                    return Err(RefactorConflict::at(
                        "destination_exists",
                        norm.clone(),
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
                        norm.clone(),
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
        RefactorConflict::at(
            "io_error",
            norm.clone(),
            None,
            format!("canonicalize failed: {e}"),
        )
    })?;
    if !canon_deepest.starts_with(canon_root) {
        return Err(RefactorConflict::at(
            "path_outside_root",
            norm,
            None,
            "path escapes repository root",
        ));
    }
    // Canonical spelling of the existing part: a case-variant of an excluded path must not slip through.
    guard_canonical_not_excluded(root, canon_root, &canon_deepest)
        .map_err(|r| RefactorConflict::at(r.code(), norm.clone(), None, r.message()))?;
    Ok(norm)
}

/// Read an existing repo-relative file strictly preserving raw bytes + SHA-256 + UTF-8 text.
struct LiveFile {
    guarded: GuardedFile,
}

impl LiveFile {
    /// Raw bytes of the guarded text, borrowed (no second copy of the file).
    fn bytes(&self) -> &[u8] {
        self.guarded.text.as_bytes()
    }
}

fn read_live_file(root: &Path, rel: &str) -> std::result::Result<LiveFile, RefactorConflict> {
    let guarded = safe_read_source(root, rel).map_err(|r| {
        RefactorConflict::at(r.code(), rel, None, format!("`{rel}`: {}", r.message()))
    })?;
    Ok(LiveFile { guarded })
}

/// Why a cached parse produced no tree; replayed to each pass exactly as a fresh `parse_tree` would fail.
enum ParseFailure {
    Depth(String),
    Other(String),
}

struct CachedFile {
    live: LiveFile,
    tree: std::result::Result<Tree, ParseFailure>,
}

/// Per-plan cache: each workspace file is read (guarded) and parsed at most once, filled lazily and
/// shared by the cycle check and the import rewrite. One `Parser` is kept per language.
#[derive(Default)]
struct PlanFileCache {
    files: HashMap<String, Option<CachedFile>>,
    parsers: HashMap<CodeLang, Parser>,
    reads: usize,
    parses: usize,
}

impl PlanFileCache {
    fn get(&mut self, root: &Path, rel: &str, lang: CodeLang) -> Option<&CachedFile> {
        if !self.files.contains_key(rel) {
            self.reads += 1;
            let entry = read_live_file(root, rel).ok().map(|live| {
                self.parses += 1;
                let tree = self.parse(lang, &live);
                CachedFile { live, tree }
            });
            self.files.insert(rel.to_string(), entry);
        }
        self.files.get(rel).and_then(Option::as_ref)
    }

    fn parse(
        &mut self,
        lang: CodeLang,
        live: &LiveFile,
    ) -> std::result::Result<Tree, ParseFailure> {
        let parser = match self.parsers.entry(lang) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let mut parser = Parser::new();
                parser.set_language(&lang.ts_language()).map_err(|e| {
                    ParseFailure::Other(format!("failed to configure tree-sitter language: {e}"))
                })?;
                v.insert(parser)
            }
        };
        parse_tree_with(parser, &live.guarded.rel_path, &live.guarded.text).map_err(|e| {
            match e.downcast_ref::<ParseDepthExceeded>() {
                Some(d) => ParseFailure::Depth(d.path.clone()),
                None => ParseFailure::Other(format!("{e:#}")),
            }
        })
    }
}

/// Build an unsafe conflict-only [`RefactorPlan`].
fn blocked_plan(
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

fn sort_dedup_conflicts(conflicts: &mut Vec<RefactorConflict>) {
    conflicts.sort();
    conflicts.dedup();
}

/// Compute a 100% read-only workspace refactor plan (`rename`, `move`, or `dissolve`).
pub fn plan_refactor(
    db: Option<&Path>,
    root: &Path,
    kind: RefactorKind,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let (root_str, canon_root) = check_root(root)?;
    let graph = load_graph(db, root)?;
    let plan = match kind {
        RefactorKind::Rename => plan_rename(root, &root_str, &canon_root, &graph, target, to),
        RefactorKind::Move => plan_move(root, &root_str, &canon_root, &graph, target, to),
        RefactorKind::Dissolve => plan_dissolve(root, &root_str, &canon_root, &graph, target, to),
    };
    plan.or_else(|e| match e.downcast_ref::<ParseDepthExceeded>() {
        Some(deep) => Ok(blocked_plan(
            kind,
            root_str,
            target,
            to,
            vec![deep.conflict()],
        )),
        None => Err(e),
    })
}

// ---------------------------------------------------------------------------
// Rename planner
// ---------------------------------------------------------------------------

fn plan_rename(
    root: &Path,
    root_str: &str,
    canon_root: &Path,
    graph: &GraphData,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let trimmed_target = target.trim();
    let trimmed_to = to.trim();
    if trimmed_target.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            vec![RefactorConflict::new(
                "invalid_identifier",
                "target symbol cannot be empty",
            )],
        ));
    }

    let (sym_name, qualifier, file_filter) = match parse_symbol_query(trimmed_target) {
        crate::read::ReadTarget::Symbol {
            name,
            qualifier,
            file_filter,
        } => (name, qualifier, file_filter),
        _ => {
            return Ok(blocked_plan(
                RefactorKind::Rename,
                root_str.to_string(),
                target,
                to,
                vec![RefactorConflict::new(
                    "invalid_identifier",
                    format!(
                        "`{trimmed_target}` is a path/slice; pass a symbol name (e.g. `helper` or `src/a.rs::helper`)"
                    ),
                )],
            ));
        }
    };

    // Match definitions in the code graph (prefer non-module items unless only module matches exist).
    let matching = find_matching_defs(
        graph,
        &sym_name,
        qualifier.as_deref(),
        file_filter.as_deref(),
    );
    if matching.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            vec![RefactorConflict::new(
                "symbol_not_found",
                format!("symbol `{trimmed_target}` was not found in the workspace code graph"),
            )],
        ));
    }
    if matching.len() > 1 {
        let locs: Vec<String> = matching
            .iter()
            .map(|d| format!("{}:{}", d.path, d.line))
            .collect();
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            vec![RefactorConflict::new(
                "ambiguous_symbol",
                format!(
                    "multiple definitions match `{trimmed_target}` ({}); qualify with `file::{sym_name}` or `Owner::{sym_name}`",
                    locs.join(", ")
                ),
            )],
        ));
    }

    let def = &matching[0];
    let Some(def_lang) = CodeLang::from_path(&def.path) else {
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            vec![RefactorConflict::at(
                "unsupported_language",
                &def.path,
                Some(def.line),
                format!("unsupported language for `{}`", def.path),
            )],
        ));
    };

    if trimmed_to == def.name {
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            vec![RefactorConflict::at(
                "invalid_identifier",
                &def.path,
                Some(def.line),
                format!("new name `{trimmed_to}` matches existing symbol name"),
            )],
        ));
    }
    if let Err(msg) = validate_identifier(def_lang, trimmed_to) {
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            vec![RefactorConflict::at(
                "invalid_identifier",
                &def.path,
                Some(def.line),
                format!("invalid replacement identifier `{trimmed_to}`: {msg}"),
            )],
        ));
    }

    let mut conflicts = Vec::new();
    if let Err(c) = validate_repo_path(root, canon_root, &def.path, true) {
        conflicts.push(c);
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }
    let def_live = match read_live_file(root, &def.path) {
        Ok(lf) => lf,
        Err(c) => {
            conflicts.push(c);
            return Ok(blocked_plan(
                RefactorKind::Rename,
                root_str.to_string(),
                target,
                to,
                conflicts,
            ));
        }
    };
    let def_tree = parse_tree(def_lang, &def_live.guarded.rel_path, &def_live.guarded.text)?;

    // Inspect definition AST node to determine whether it is a member and its export/visibility state.
    let def_info = inspect_definition_ast(def_lang, def_tree.root_node(), def_live.bytes(), def);

    let crates = discover_rust_crates(root, &graph.files);
    let def_mod = rust_module_path(&crates, &def.path);

    // Collect DB reference lines per file for this symbol_id (plus all symbols matching def.id).
    let mut ref_lines_by_file: HashMap<String, BTreeSet<usize>> = HashMap::new();
    for r in &graph.refs {
        if r.symbol_id == def.id {
            ref_lines_by_file
                .entry(r.path.clone())
                .or_default()
                .insert(r.line);
        }
    }

    let mut cross_file_ref_count = ref_lines_by_file.keys().filter(|p| *p != &def.path).count();

    // Check candidate files in the same language family.
    let mut candidate_files: BTreeSet<String> = BTreeSet::new();
    candidate_files.insert(def.path.clone());
    for p in ref_lines_by_file.keys() {
        candidate_files.insert(p.clone());
    }
    if def_info.is_pub || def_lang != CodeLang::Rust || !def_info.is_member {
        for p in &graph.files {
            if let Some(l) = CodeLang::from_path(p)
                && l.same_family(def_lang)
            {
                candidate_files.insert(p.clone());
            }
        }
    }

    let mut file_plans: Vec<FilePlan> = Vec::new();
    let mut live_cache: HashMap<String, (LiveFile, Tree, CodeLang)> = HashMap::new();

    for path in candidate_files {
        let Some(lang) = CodeLang::from_path(&path) else {
            continue;
        };
        if !lang.same_family(def_lang) {
            continue;
        }
        let (live, tree) = if path == def.path {
            let tree = parse_tree(lang, &def_live.guarded.rel_path, &def_live.guarded.text)?;
            let lf = LiveFile {
                guarded: def_live.guarded.clone(),
            };
            (lf, tree)
        } else {
            if let Err(c) = validate_repo_path(root, canon_root, &path, true) {
                if ref_lines_by_file.contains_key(&path) {
                    conflicts.push(c);
                }
                continue;
            }
            let Ok(lf) = read_live_file(root, &path) else {
                continue;
            };
            // Quick prefilter: if file has no occurrences of old symbol text, skip tree-sitter parse.
            if !lf.guarded.text.contains(&def.name) && !ref_lines_by_file.contains_key(&path) {
                continue;
            }
            let tree = parse_tree(lang, &lf.guarded.rel_path, &lf.guarded.text)?;
            (lf, tree)
        };

        let db_lines = ref_lines_by_file.get(&path);
        let edits = collect_rename_edits_in_file(
            &path,
            lang,
            &tree,
            live.bytes(),
            def,
            &def_info,
            def_mod.as_ref(),
            &crates,
            trimmed_to,
            db_lines,
            &mut conflicts,
        );

        if !edits.is_empty() {
            if path != def.path {
                cross_file_ref_count += 1;
            }
            validate_non_overlapping_edits(&path, &edits)?;
            let sha = live.guarded.sha256.clone();
            file_plans.push(FilePlan {
                path: path.clone(),
                sha256: sha,
                action: FileAction::Edit,
                edits,
                content: None,
            });
            live_cache.insert(path, (live, tree, lang));
        } else if path == def.path {
            // Definition site must be found on live file; otherwise index is stale against disk.
            conflicts.push(RefactorConflict::at(
                "symbol_not_found",
                &def.path,
                Some(def.line),
                format!(
                    "definition of `{}` not found at {}:{} on live disk (index may be stale)",
                    def.name, def.path, def.line
                ),
            ));
        }
    }

    // Rename visibility boundary checks (Python `_private`, Go lowercase unexported).
    if cross_file_ref_count > 0 {
        if def_lang == CodeLang::Python && !def.name.starts_with('_') && trimmed_to.starts_with('_')
        {
            conflicts.push(RefactorConflict::at(
                "visibility_conflict",
                &def.path,
                Some(def.line),
                format!(
                    "renaming `{}` to `{trimmed_to}` marks it module-private while referenced from other files",
                    def.name
                ),
            ));
        }
        if def_lang == CodeLang::Go
            && def.name.starts_with(|c: char| c.is_ascii_uppercase())
            && trimmed_to.starts_with(|c: char| c.is_ascii_lowercase())
            && cross_package_refs(&def.path, &file_plans)
        {
            conflicts.push(RefactorConflict::at(
                "visibility_conflict",
                &def.path,
                Some(def.line),
                format!(
                    "renaming exported Go symbol `{}` to unexported `{trimmed_to}` breaks cross-package references",
                    def.name
                ),
            ));
        }
    }

    file_plans.sort_by(|a, b| a.path.cmp(&b.path));
    sort_dedup_conflicts(&mut conflicts);

    let safe = conflicts.is_empty();
    let total_edits: usize = file_plans.iter().map(|f| f.edits.len()).sum();
    let summary = if safe {
        format!(
            "rename `{}` -> `{trimmed_to}` across {} file(s) ({total_edits} edit(s))",
            def.name,
            file_plans.len()
        )
    } else {
        format!("blocked: {} conflict(s)", conflicts.len())
    };

    Ok(RefactorPlan {
        version: REFACTOR_PLAN_VERSION,
        kind: RefactorKind::Rename,
        root: root_str.to_string(),
        target: target.to_string(),
        to: to.to_string(),
        safe,
        conflicts,
        files: if safe { file_plans } else { vec![] },
        summary,
    })
}

fn cross_package_refs(def_path: &str, plans: &[FilePlan]) -> bool {
    let def_dir = def_path.rsplit_once('/').map_or("", |(d, _)| d);
    plans
        .iter()
        .any(|p| p.path != def_path && p.path.rsplit_once('/').map_or("", |(d, _)| d) != def_dir)
}

fn find_matching_defs(
    graph: &GraphData,
    name: &str,
    qualifier: Option<&str>,
    file_filter: Option<&str>,
) -> Vec<DefEntry> {
    let mut non_mod: Vec<DefEntry> = Vec::new();
    let mut mods: Vec<DefEntry> = Vec::new();
    let mut seen: HashSet<(String, usize, String)> = HashSet::new();

    for d in &graph.defs {
        if d.name != name {
            continue;
        }
        if let Some(ff) = file_filter {
            let norm_ff = normalize_rel_path(ff).unwrap_or_else(|_| ff.replace('\\', "/"));
            if d.path != norm_ff && !d.path.ends_with(&format!("/{norm_ff}")) {
                continue;
            }
        }
        if let Some(q) = qualifier
            && !def_matches_qualifier(d, q)
        {
            continue;
        }
        if !seen.insert((d.path.clone(), d.line, d.name.clone())) {
            continue;
        }
        if d.kind == "module" {
            mods.push(d.clone());
        } else {
            non_mod.push(d.clone());
        }
    }
    if !non_mod.is_empty() { non_mod } else { mods }
}

fn def_matches_qualifier(d: &DefEntry, qualifier: &str) -> bool {
    if d.scip.contains(&format!("{qualifier}/"))
        || d.scip.contains(&format!("{qualifier}#"))
        || d.scip.contains(&format!("{qualifier}."))
    {
        return true;
    }
    let stem = d
        .path
        .rsplit('/')
        .next()
        .unwrap_or(&d.path)
        .split('.')
        .next()
        .unwrap_or("");
    let mod_q = qualifier.replace("::", "/");
    stem == qualifier || d.path.contains(&mod_q) || d.signature.contains(qualifier)
}

#[derive(Debug, Clone)]
struct DefAstInfo {
    is_member: bool,
    owner: Option<String>,
    is_pub: bool,
    is_pub_super: bool,
}

fn inspect_definition_ast(
    lang: CodeLang,
    root: Node<'_>,
    bytes: &[u8],
    def: &DefEntry,
) -> DefAstInfo {
    let mut info = DefAstInfo {
        is_member: def.scip.contains('#') && !def.scip.ends_with('#'),
        owner: None,
        is_pub: lang != CodeLang::Rust,
        is_pub_super: false,
    };
    if let Some(id_node) = find_def_ident_node(root, bytes, &def.name, def.line, def.end_line)
        && let Some(decl) = id_node.parent()
    {
        match lang {
            CodeLang::Rust => {
                if let Some(vis) = decl
                    .children(&mut decl.walk())
                    .find(|c| c.kind() == "visibility_modifier")
                {
                    let vtxt = node_text(vis, bytes);
                    info.is_pub = true;
                    info.is_pub_super =
                        vtxt.starts_with("pub(super)") || vtxt.starts_with("pub(in ");
                } else if is_inside_trait_or_impl_pub(decl) {
                    info.is_pub = true;
                }
                if decl.kind() == "field_declaration" {
                    info.is_member = true;
                    info.owner = ancestor_rust_owner(decl, bytes);
                } else if let Some(owner) = ancestor_rust_owner(decl, bytes) {
                    info.is_member = true;
                    info.owner = Some(owner);
                }
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
                info.is_pub = is_js_exported(decl);
                if matches!(
                    decl.kind(),
                    "method_definition" | "public_field_definition" | "field_definition"
                ) {
                    info.is_member = true;
                    info.owner = ancestor_class_name(decl, bytes);
                }
            }
            CodeLang::Python => {
                if let Some(cls) = ancestor_python_class(decl, bytes) {
                    info.is_member = true;
                    info.owner = Some(cls);
                }
            }
            CodeLang::Go | CodeLang::Java => {}
        }
    }
    info
}

fn is_inside_trait_or_impl_pub(decl: Node<'_>) -> bool {
    let mut cur = decl.parent();
    while let Some(p) = cur {
        if p.kind() == "impl_item" && p.child_by_field_name("trait").is_some() {
            return true;
        }
        if p.kind() == "trait_item" {
            return true;
        }
        cur = p.parent();
    }
    false
}

fn ancestor_rust_owner(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
    while let Some(p) = node.parent() {
        match p.kind() {
            "impl_item" => {
                if let Some(ty) = p.child_by_field_name("type") {
                    let raw = node_text(ty, bytes);
                    let base = raw.split('<').next().unwrap_or(raw).trim();
                    let short = base.rsplit("::").next().unwrap_or(base).trim();
                    if !short.is_empty() {
                        return Some(short.to_string());
                    }
                }
            }
            "struct_item" | "enum_item" | "trait_item" => {
                if let Some(n) = p.child_by_field_name("name") {
                    return Some(node_text(n, bytes).to_string());
                }
            }
            _ => {}
        }
        node = p;
    }
    None
}

fn is_js_exported(node: Node<'_>) -> bool {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if matches!(n.kind(), "export_statement" | "export_specifier") {
            return true;
        }
        cur = n.parent();
    }
    false
}

fn ancestor_class_name(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
    while let Some(p) = node.parent() {
        if matches!(p.kind(), "class_declaration" | "class")
            && let Some(n) = p.child_by_field_name("name")
        {
            return Some(node_text(n, bytes).to_string());
        }
        node = p;
    }
    None
}

fn ancestor_python_class(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
    while let Some(p) = node.parent() {
        if p.kind() == "class_definition"
            && let Some(n) = p.child_by_field_name("name")
        {
            return Some(node_text(n, bytes).to_string());
        }
        node = p;
    }
    None
}

fn find_def_ident_node<'a>(
    root: Node<'a>,
    bytes: &[u8],
    name: &str,
    line: usize,
    end_line: usize,
) -> Option<Node<'a>> {
    let mut stack = vec![root];
    let mut fallback = None;
    while let Some(node) = stack.pop() {
        if is_ident_node(node.kind()) && node_text(node, bytes) == name {
            let nline = node.start_position().row + 1;
            if nline == line {
                if is_decl_identifier(node) {
                    return Some(node);
                }
                fallback = fallback.or(Some(node));
            } else if nline >= line
                && nline <= end_line
                && is_decl_identifier(node)
                && fallback.is_none()
            {
                fallback = Some(node);
            }
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for ch in children.into_iter().rev() {
            stack.push(ch);
        }
    }
    fallback
}

fn is_ident_node(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "shorthand_field_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
    )
}

fn is_comment_or_string(kind: &str) -> bool {
    matches!(
        kind,
        "line_comment"
            | "block_comment"
            | "comment"
            | "string_literal"
            | "raw_string_literal"
            | "byte_string_literal"
            | "char_literal"
            | "byte_literal"
            | "string"
            | "template_string"
            | "string_fragment"
            | "string_content"
            | "regex"
            | "interpreted_string_literal"
            | "raw_string_lit"
    )
}

fn is_decl_identifier(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if parent.child_by_field_name("name") == Some(node) {
        return matches!(
            parent.kind(),
            "function_item"
                | "function_signature_item"
                | "struct_item"
                | "enum_item"
                | "trait_item"
                | "type_item"
                | "const_item"
                | "static_item"
                | "macro_definition"
                | "mod_item"
                | "field_declaration"
                | "enum_variant"
                | "function_declaration"
                | "generator_function_declaration"
                | "class_declaration"
                | "interface_declaration"
                | "type_alias_declaration"
                | "method_definition"
                | "variable_declarator"
                | "function_definition"
                | "class_definition"
                | "method_declaration"
                | "type_spec"
        );
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn collect_rename_edits_in_file(
    path: &str,
    lang: CodeLang,
    tree: &Tree,
    bytes: &[u8],
    def: &DefEntry,
    def_info: &DefAstInfo,
    def_mod: Option<&RustModPath>,
    crates: &[RustCrate],
    new_name: &str,
    db_lines: Option<&BTreeSet<usize>>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Vec<TextEdit> {
    let is_def_file = path == def.path;
    let file_mod = rust_module_path(crates, path);

    // Inspect imports in this file to see if `def.name` (or its module) is bound here.
    let imp_binding = analyze_file_import_of_def(
        lang,
        tree.root_node(),
        bytes,
        path,
        &def.path,
        &def.name,
        def_mod,
        file_mod.as_ref(),
        crates,
    );

    // Decide if bare unshadowed occurrences of `def.name` belong to this symbol in this file.
    let bare_bound = is_def_file || imp_binding.unaliased_import || imp_binding.glob_import;

    // Collect declaration names in top/container scopes to detect collisions with `new_name`.
    let scope_colls =
        collect_file_declarations(lang, tree.root_node(), bytes, def_info.owner.as_deref());

    let mut raw_edits: Vec<(usize, usize, usize, String)> = Vec::new();
    let mut visited_ranges: HashSet<(usize, usize)> = HashSet::new();

    // 1. Add import specifier rewrites (covers both unaliased & `as alias` imports).
    for (sb, eb, line) in &imp_binding.import_ident_spans {
        if visited_ranges.insert((*sb, *eb)) {
            raw_edits.push((*sb, *eb, *line, new_name.to_string()));
        }
    }

    for (sb, eb, line) in &imp_binding.reexport_unaliased_spans {
        if visited_ranges.insert((*sb, *eb)) {
            raw_edits.push((*sb, *eb, *line, format!("{new_name} as {}", def.name)));
        }
    }

    // 2. Walk AST to find identifier occurrences + check lexical shadowing.
    let mut shadow_stack: Vec<HashSet<String>> = Vec::new();
    walk_rename_ast(
        lang,
        tree.root_node(),
        bytes,
        path,
        def,
        def_info,
        def_mod,
        file_mod.as_ref(),
        crates,
        new_name,
        is_def_file,
        bare_bound,
        &imp_binding,
        db_lines,
        &mut shadow_stack,
        &mut visited_ranges,
        &mut raw_edits,
        conflicts,
    );

    // 3. Check for collisions if this file actually contains edits or is the definition file.
    if is_def_file || !raw_edits.is_empty() {
        if !def_info.is_member {
            if let Some(coll_line) = scope_colls.top_level.get(new_name) {
                conflicts.push(RefactorConflict::at(
                    "name_collision",
                    path,
                    Some(*coll_line),
                    format!("`{new_name}` already exists in `{path}` at line {coll_line}"),
                ));
            }
        } else if let Some(owner) = &def_info.owner
            && let Some(members) = scope_colls.owner_members.get(owner)
            && let Some(coll_line) = members.get(new_name)
        {
            conflicts.push(RefactorConflict::at(
                "name_collision",
                path,
                Some(*coll_line),
                format!("`{owner}::{new_name}` already exists in `{path}` at line {coll_line}"),
            ));
        }
    }

    let mut edits: Vec<TextEdit> = raw_edits
        .into_iter()
        .filter_map(|(sb, eb, line, rep)| {
            let old = std::str::from_utf8(bytes.get(sb..eb)?).ok()?.to_string();
            if old == rep {
                return None;
            }
            Some(TextEdit {
                start_byte: sb,
                end_byte: eb,
                line,
                old_text: old,
                new_text: rep,
            })
        })
        .collect();
    edits.sort_by_key(|e| (e.start_byte, e.end_byte));
    edits
}

#[derive(Default)]
struct ImportBinding {
    /// True if `def.name` is imported into scope without an alias (`use crate::foo::bar;`).
    unaliased_import: bool,
    /// True if `def`'s module is glob-imported (`use crate::foo::*;`).
    glob_import: bool,
    /// Imported module local qualifiers pointing to `def`'s module (`use crate::foo;` -> `foo`).
    module_aliases: HashSet<String>,
    /// Exact byte spans of `<def.name>` tokens inside import statements to rename.
    import_ident_spans: Vec<(usize, usize, usize)>,
    /// Spans of `<def.name>` in an unaliased re-export (`export { foo } from "./a"`); renamed to `<new> as <def.name>`.
    reexport_unaliased_spans: Vec<(usize, usize, usize)>,
}

#[allow(clippy::too_many_arguments)]
fn analyze_file_import_of_def(
    lang: CodeLang,
    root: Node<'_>,
    bytes: &[u8],
    importer_path: &str,
    def_path: &str,
    def_name: &str,
    def_mod: Option<&RustModPath>,
    file_mod: Option<&RustModPath>,
    crates: &[RustCrate],
) -> ImportBinding {
    let mut binding = ImportBinding::default();
    match lang {
        CodeLang::Rust => {
            let Some(def_mod) = def_mod else {
                return binding;
            };
            let importer_crate = rust_crate_for_file(crates, importer_path);
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                if node.kind() == "use_declaration" {
                    if let Some(arg) = node.child_by_field_name("argument") {
                        collect_rust_use_def_refs(
                            arg,
                            bytes,
                            &[],
                            def_mod,
                            def_name,
                            file_mod,
                            importer_crate,
                            &mut binding,
                        );
                    }
                    continue;
                }
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    stack.push(ch);
                }
            }
        }
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
            for src in js_import_sources(root) {
                let raw = strip_quotes(node_text(src, bytes));
                if resolve_relative_js_import(importer_path, raw, |c| c == def_path).is_some()
                    && let Some(stmt) = src.parent()
                {
                    inspect_js_import_clause(stmt, bytes, def_name, &mut binding);
                }
            }
        }
        CodeLang::Python => {
            let importer_dir = importer_path.rsplit_once('/').map_or("", |(d, _)| d);
            let def_dotted = python_module_name(def_path);
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                match node.kind() {
                    "import_statement" => {
                        let mut cur = node.walk();
                        for ch in node.children(&mut cur) {
                            if ch.kind() == "dotted_name" && node_text(ch, bytes) == def_dotted {
                                let last = def_dotted.rsplit('.').next().unwrap_or(&def_dotted);
                                binding.module_aliases.insert(last.to_string());
                            } else if ch.kind() == "aliased_import"
                                && let Some(name) = ch.child_by_field_name("name")
                                && node_text(name, bytes) == def_dotted
                                && let Some(alias) = ch.child_by_field_name("alias")
                            {
                                binding
                                    .module_aliases
                                    .insert(node_text(alias, bytes).to_string());
                            }
                        }
                    }
                    "import_from_statement" => {
                        if let Some(mod_node) = node.child_by_field_name("module_name")
                            && resolve_python_from(importer_dir, node_text(mod_node, bytes))
                                .as_deref()
                                == Some(def_path)
                        {
                            inspect_python_from_names(node, bytes, def_name, &mut binding);
                        }
                    }
                    _ => {
                        let mut cur = node.walk();
                        for ch in node.children(&mut cur) {
                            stack.push(ch);
                        }
                    }
                }
            }
        }
        CodeLang::Go | CodeLang::Java => {}
    }
    binding
}

#[allow(clippy::too_many_arguments)]
fn collect_rust_use_def_refs(
    node: Node<'_>,
    bytes: &[u8],
    prefix: &[String],
    def_mod: &RustModPath,
    def_name: &str,
    file_mod: Option<&RustModPath>,
    importer_crate: Option<&RustCrate>,
    binding: &mut ImportBinding,
) {
    match node.kind() {
        "scoped_use_list" => {
            let mut segs = prefix.to_vec();
            if let Some(path) = node.child_by_field_name("path") {
                extend_rust_path_segs(path, bytes, &mut segs);
            }
            if let Some(list) = node.child_by_field_name("list") {
                let mut cur = list.walk();
                for ch in list.children(&mut cur) {
                    if !matches!(ch.kind(), "{" | "}" | ",") {
                        collect_rust_use_def_refs(
                            ch,
                            bytes,
                            &segs,
                            def_mod,
                            def_name,
                            file_mod,
                            importer_crate,
                            binding,
                        );
                    }
                }
            }
        }
        "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    collect_rust_use_def_refs(
                        ch,
                        bytes,
                        prefix,
                        def_mod,
                        def_name,
                        file_mod,
                        importer_crate,
                        binding,
                    );
                }
            }
        }
        "use_wildcard" => {
            let mut segs = prefix.to_vec();
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if matches!(
                    ch.kind(),
                    "scoped_identifier" | "identifier" | "crate" | "super" | "self"
                ) {
                    extend_rust_path_segs(ch, bytes, &mut segs);
                }
            }
            if resolve_rust_segs(&segs, file_mod, importer_crate).as_deref()
                == Some(def_mod.segments.as_slice())
            {
                binding.glob_import = true;
            }
        }
        "use_as_clause" => {
            let Some(path) = node.child_by_field_name("path") else {
                return;
            };
            let alias = node
                .child_by_field_name("alias")
                .map(|a| node_text(a, bytes).to_string());
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(path, bytes, &mut segs);
            check_rust_use_leaf(
                path,
                &segs,
                alias.as_deref(),
                bytes,
                def_mod,
                def_name,
                file_mod,
                importer_crate,
                binding,
            );
        }
        "scoped_identifier" | "identifier" | "self" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            check_rust_use_leaf(
                node,
                &segs,
                None,
                bytes,
                def_mod,
                def_name,
                file_mod,
                importer_crate,
                binding,
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn check_rust_use_leaf(
    leaf_node: Node<'_>,
    segs: &[String],
    alias: Option<&str>,
    bytes: &[u8],
    def_mod: &RustModPath,
    def_name: &str,
    file_mod: Option<&RustModPath>,
    importer_crate: Option<&RustCrate>,
    binding: &mut ImportBinding,
) {
    if segs.is_empty() {
        return;
    }
    let resolved = resolve_rust_segs(segs, file_mod, importer_crate);
    if resolved.as_deref() == Some(def_mod.segments.as_slice()) {
        // Imports the module itself (`use crate::foo;` or `use crate::foo::self;` or `as f`).
        let bound = alias.map(str::to_string).or_else(|| {
            let last = segs.last()?.as_str();
            if last == "self" && segs.len() >= 2 {
                Some(segs[segs.len() - 2].clone())
            } else {
                Some(last.to_string())
            }
        });
        if let Some(b) = bound {
            binding.module_aliases.insert(b);
        }
        return;
    }
    if segs.len() >= 2 && segs.last().is_some_and(|s| s == def_name) {
        let mod_part = &segs[..segs.len() - 1];
        if resolve_rust_segs(mod_part, file_mod, importer_crate).as_deref()
            == Some(def_mod.segments.as_slice())
            && let Some(id) = rightmost_ident_node(leaf_node, bytes, def_name)
        {
            binding.import_ident_spans.push((
                id.start_byte(),
                id.end_byte(),
                id.start_position().row + 1,
            ));
            if alias.is_none() {
                binding.unaliased_import = true;
            }
        }
    }
}

fn rightmost_ident_node<'a>(node: Node<'a>, bytes: &[u8], name: &str) -> Option<Node<'a>> {
    if is_ident_node(node.kind()) && node_text(node, bytes) == name {
        return Some(node);
    }
    if let Some(n) = node.child_by_field_name("name")
        && is_ident_node(n.kind())
        && node_text(n, bytes) == name
    {
        return Some(n);
    }
    None
}

fn inspect_js_import_clause(
    imp_node: Node<'_>,
    bytes: &[u8],
    def_name: &str,
    binding: &mut ImportBinding,
) {
    let mut stack = vec![imp_node];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_specifier" => {
                let Some(name_node) = node.child_by_field_name("name") else {
                    continue;
                };
                if node_text(name_node, bytes) == def_name {
                    binding.import_ident_spans.push((
                        name_node.start_byte(),
                        name_node.end_byte(),
                        name_node.start_position().row + 1,
                    ));
                    if node.child_by_field_name("alias").is_none() {
                        binding.unaliased_import = true;
                    }
                }
            }
            "export_specifier" => {
                // `export { foo } from "./a"` / `export { foo as bar } from "./a"`: a re-export binds nothing here.
                let Some(name_node) = node.child_by_field_name("name") else {
                    continue;
                };
                if node_text(name_node, bytes) == def_name {
                    let span = (
                        name_node.start_byte(),
                        name_node.end_byte(),
                        name_node.start_position().row + 1,
                    );
                    if node.child_by_field_name("alias").is_none() {
                        // Keep the barrel's public name: `export { new as foo }`.
                        binding.reexport_unaliased_spans.push(span);
                    } else {
                        binding.import_ident_spans.push(span);
                    }
                }
            }
            "namespace_import" => {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if ch.kind() == "identifier" {
                        binding
                            .module_aliases
                            .insert(node_text(ch, bytes).to_string());
                    }
                }
            }
            _ => {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    stack.push(ch);
                }
            }
        }
    }
}

fn inspect_python_from_names(
    from_node: Node<'_>,
    bytes: &[u8],
    def_name: &str,
    binding: &mut ImportBinding,
) {
    let mut cur = from_node.walk();
    for ch in from_node.children(&mut cur) {
        if ch.kind() == "wildcard_import" {
            binding.glob_import = true;
        } else if ch.kind() == "dotted_name"
            && ch != from_node.child_by_field_name("module_name").unwrap_or(ch)
        {
            if node_text(ch, bytes) == def_name {
                binding.import_ident_spans.push((
                    ch.start_byte(),
                    ch.end_byte(),
                    ch.start_position().row + 1,
                ));
                binding.unaliased_import = true;
            }
        } else if ch.kind() == "aliased_import"
            && let Some(name) = ch.child_by_field_name("name")
            && node_text(name, bytes) == def_name
        {
            binding.import_ident_spans.push((
                name.start_byte(),
                name.end_byte(),
                name.start_position().row + 1,
            ));
        }
    }
}

struct ScopeCollections {
    top_level: HashMap<String, usize>,
    owner_members: HashMap<String, HashMap<String, usize>>,
}

fn collect_file_declarations(
    lang: CodeLang,
    root: Node<'_>,
    bytes: &[u8],
    target_owner: Option<&str>,
) -> ScopeCollections {
    let mut top_level = HashMap::new();
    let mut owner_members: HashMap<String, HashMap<String, usize>> = HashMap::new();

    let mut cur = root.walk();
    for child in root.children(&mut cur) {
        collect_decl_in_item(
            lang,
            child,
            bytes,
            target_owner,
            &mut top_level,
            &mut owner_members,
        );
    }
    ScopeCollections {
        top_level,
        owner_members,
    }
}

fn collect_decl_in_item(
    lang: CodeLang,
    node: Node<'_>,
    bytes: &[u8],
    target_owner: Option<&str>,
    top_level: &mut HashMap<String, usize>,
    owner_members: &mut HashMap<String, HashMap<String, usize>>,
) {
    match lang {
        CodeLang::Rust => {
            if node.kind() == "use_declaration" {
                if let Some(arg) = node.child_by_field_name("argument") {
                    collect_rust_use_bound_names(arg, bytes, top_level);
                }
                return;
            }
            if node.kind() == "impl_item" {
                let owner = node.child_by_field_name("type").map(|t| {
                    let s = node_text(t, bytes);
                    s.split('<')
                        .next()
                        .unwrap_or(s)
                        .rsplit("::")
                        .next()
                        .unwrap_or(s)
                        .trim()
                        .to_string()
                });
                if let (Some(owner), Some(body)) = (owner, node.child_by_field_name("body"))
                    && target_owner.is_none_or(|t| t == owner)
                {
                    let entry = owner_members.entry(owner).or_default();
                    let mut cur = body.walk();
                    for item in body.children(&mut cur) {
                        if let Some(name) = item.child_by_field_name("name") {
                            entry
                                .entry(node_text(name, bytes).to_string())
                                .or_insert(name.start_position().row + 1);
                        }
                    }
                }
                return;
            }
            if matches!(node.kind(), "struct_item" | "trait_item")
                && let Some(owner_node) = node.child_by_field_name("name")
            {
                let owner = node_text(owner_node, bytes).to_string();
                top_level
                    .entry(owner.clone())
                    .or_insert(owner_node.start_position().row + 1);
                if target_owner.is_none_or(|t| t == owner)
                    && let Some(body) = node.child_by_field_name("body")
                {
                    let entry = owner_members.entry(owner).or_default();
                    let mut cur = body.walk();
                    for item in body.children(&mut cur) {
                        if let Some(name) = item.child_by_field_name("name") {
                            entry
                                .entry(node_text(name, bytes).to_string())
                                .or_insert(name.start_position().row + 1);
                        }
                    }
                }
                return;
            }
            if is_top_decl_kind(node.kind())
                && let Some(name) = node.child_by_field_name("name")
            {
                top_level
                    .entry(node_text(name, bytes).to_string())
                    .or_insert(name.start_position().row + 1);
            }
        }
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
            if node.kind() == "export_statement" {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    collect_decl_in_item(lang, ch, bytes, target_owner, top_level, owner_members);
                }
                return;
            }
            if node.kind() == "import_statement" {
                let mut stack = vec![node];
                while let Some(n) = stack.pop() {
                    if n.kind() == "import_specifier" {
                        let bound = n
                            .child_by_field_name("alias")
                            .or_else(|| n.child_by_field_name("name"));
                        if let Some(b) = bound {
                            top_level
                                .entry(node_text(b, bytes).to_string())
                                .or_insert(b.start_position().row + 1);
                        }
                    } else {
                        let mut cur = n.walk();
                        for ch in n.children(&mut cur) {
                            stack.push(ch);
                        }
                    }
                }
                return;
            }
            if matches!(node.kind(), "lexical_declaration" | "variable_declaration") {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if ch.kind() == "variable_declarator"
                        && let Some(n) = ch.child_by_field_name("name")
                        && n.kind() == "identifier"
                    {
                        top_level
                            .entry(node_text(n, bytes).to_string())
                            .or_insert(n.start_position().row + 1);
                    }
                }
                return;
            }
            if node.kind() == "class_declaration"
                && let Some(cname) = node.child_by_field_name("name")
            {
                let owner = node_text(cname, bytes).to_string();
                top_level
                    .entry(owner.clone())
                    .or_insert(cname.start_position().row + 1);
                if target_owner.is_none_or(|t| t == owner)
                    && let Some(body) = node.child_by_field_name("body")
                {
                    let entry = owner_members.entry(owner).or_default();
                    let mut cur = body.walk();
                    for ch in body.children(&mut cur) {
                        if let Some(mname) = ch.child_by_field_name("name") {
                            entry
                                .entry(node_text(mname, bytes).to_string())
                                .or_insert(mname.start_position().row + 1);
                        }
                    }
                }
                return;
            }
            if is_top_decl_kind(node.kind())
                && let Some(name) = node.child_by_field_name("name")
            {
                top_level
                    .entry(node_text(name, bytes).to_string())
                    .or_insert(name.start_position().row + 1);
            }
        }
        CodeLang::Python => {
            if node.kind() == "expression_statement"
                && let Some(assign) = node.named_child(0)
                && assign.kind() == "assignment"
                && let Some(left) = assign.child_by_field_name("left")
                && left.kind() == "identifier"
            {
                top_level
                    .entry(node_text(left, bytes).to_string())
                    .or_insert(left.start_position().row + 1);
                return;
            }
            if node.kind() == "class_definition"
                && let Some(cname) = node.child_by_field_name("name")
            {
                let owner = node_text(cname, bytes).to_string();
                top_level
                    .entry(owner.clone())
                    .or_insert(cname.start_position().row + 1);
                if target_owner.is_none_or(|t| t == owner)
                    && let Some(body) = node.child_by_field_name("body")
                {
                    let entry = owner_members.entry(owner).or_default();
                    let mut cur = body.walk();
                    for ch in body.children(&mut cur) {
                        if ch.kind() == "function_definition"
                            && let Some(mname) = ch.child_by_field_name("name")
                        {
                            entry
                                .entry(node_text(mname, bytes).to_string())
                                .or_insert(mname.start_position().row + 1);
                        }
                    }
                }
                return;
            }
            if node.kind() == "import_from_statement" {
                let mod_node = node.child_by_field_name("module_name");
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if ch.kind() == "dotted_name" && Some(ch) != mod_node {
                        top_level
                            .entry(node_text(ch, bytes).to_string())
                            .or_insert(ch.start_position().row + 1);
                    } else if ch.kind() == "aliased_import"
                        && let Some(b) = ch
                            .child_by_field_name("alias")
                            .or_else(|| ch.child_by_field_name("name"))
                    {
                        top_level
                            .entry(node_text(b, bytes).to_string())
                            .or_insert(b.start_position().row + 1);
                    }
                }
                return;
            }
            if is_top_decl_kind(node.kind())
                && let Some(name) = node.child_by_field_name("name")
            {
                top_level
                    .entry(node_text(name, bytes).to_string())
                    .or_insert(name.start_position().row + 1);
            }
        }
        CodeLang::Go | CodeLang::Java => {
            if let Some(name) = node.child_by_field_name("name") {
                top_level
                    .entry(node_text(name, bytes).to_string())
                    .or_insert(name.start_position().row + 1);
            }
        }
    }
}

fn is_top_decl_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "type_item"
            | "const_item"
            | "static_item"
            | "macro_definition"
            | "mod_item"
            | "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration"
            | "function_definition"
            | "class_definition"
    )
}

fn collect_rust_use_bound_names(node: Node<'_>, bytes: &[u8], out: &mut HashMap<String, usize>) {
    match node.kind() {
        "scoped_use_list" | "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                collect_rust_use_bound_names(ch, bytes, out);
            }
        }
        "use_as_clause" => {
            if let Some(a) = node.child_by_field_name("alias") {
                out.entry(node_text(a, bytes).to_string())
                    .or_insert(a.start_position().row + 1);
            }
        }
        "scoped_identifier" => {
            if let Some(n) = node.child_by_field_name("name")
                && is_ident_node(n.kind())
            {
                out.entry(node_text(n, bytes).to_string())
                    .or_insert(n.start_position().row + 1);
            }
        }
        "identifier" => {
            out.entry(node_text(node, bytes).to_string())
                .or_insert(node.start_position().row + 1);
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_rename_ast(
    lang: CodeLang,
    node: Node<'_>,
    bytes: &[u8],
    path: &str,
    def: &DefEntry,
    def_info: &DefAstInfo,
    def_mod: Option<&RustModPath>,
    file_mod: Option<&RustModPath>,
    crates: &[RustCrate],
    new_name: &str,
    is_def_file: bool,
    bare_bound: bool,
    imp_binding: &ImportBinding,
    db_lines: Option<&BTreeSet<usize>>,
    shadow_stack: &mut Vec<HashSet<String>>,
    visited: &mut HashSet<(usize, usize)>,
    out_edits: &mut Vec<(usize, usize, usize, String)>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let kind = node.kind();
    if is_comment_or_string(kind) {
        return;
    }
    // Skip `use_declaration` bodies here because step 1 handled all import clauses accurately.
    if lang == CodeLang::Rust && (kind == "use_declaration" || kind == "mod_item") {
        // Note: if inline `mod foo { ... }`, recurse into its declaration_list body only.
        if kind == "mod_item"
            && let Some(body) = node.child_by_field_name("body")
        {
            walk_rename_ast(
                lang,
                body,
                bytes,
                path,
                def,
                def_info,
                def_mod,
                file_mod,
                crates,
                new_name,
                is_def_file,
                bare_bound,
                imp_binding,
                db_lines,
                shadow_stack,
                visited,
                out_edits,
                conflicts,
            );
        }
        return;
    }
    if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js) && kind == "import_statement" {
        return;
    }
    if lang == CodeLang::Python && matches!(kind, "import_statement" | "import_from_statement") {
        return;
    }

    // Push a lexical block scope for functions/blocks/closures and collect inner shadows on entry.
    let creates_scope = matches!(
        kind,
        "block"
            | "function_item"
            | "closure_expression"
            | "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "statement_block"
            | "function_definition"
    );
    if creates_scope {
        let mut scope = HashSet::new();
        collect_scope_bindings(lang, node, bytes, &mut scope);
        // For the target function definition itself, its own parameter/name isn't shadowing an outer ref,
        // EXCEPT inside its own body if a local binding shadows `def.name`!
        if !(is_def_file && node.start_position().row + 1 == def.line) {
            // Keep collected local bindings.
        } else {
            scope.remove(&def.name);
        }
        shadow_stack.push(scope);
    }

    // Handle scoped / qualified expressions atomically before descending into children.
    if lang == CodeLang::Rust
        && matches!(kind, "scoped_identifier" | "scoped_type_identifier")
        && !node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
    {
        handle_rust_scoped_path(
            node,
            bytes,
            path,
            def,
            def_info,
            def_mod,
            file_mod,
            crates,
            new_name,
            imp_binding,
            db_lines,
            shadow_stack,
            visited,
            out_edits,
            conflicts,
        );
        if creates_scope {
            shadow_stack.pop();
        }
        return;
    }

    if is_ident_node(kind) && node_text(node, bytes) == def.name {
        let line = node.start_position().row + 1;
        let span = (node.start_byte(), node.end_byte());
        if !visited.contains(&span)
            && should_rename_ident(
                lang,
                node,
                bytes,
                def,
                def_info,
                is_def_file,
                bare_bound,
                imp_binding,
                db_lines,
                shadow_stack,
            )
        {
            if is_name_shadowed(shadow_stack, new_name) {
                conflicts.push(RefactorConflict::at(
                    "name_collision",
                    path,
                    Some(line),
                    format!(
                        "renaming `{}` to `{new_name}` would be shadowed by a local `{new_name}` in scope",
                        def.name
                    ),
                ));
            }
            if visited.insert(span) {
                let replacement = if kind == "shorthand_property_identifier" {
                    format!("{}: {new_name}", def.name)
                } else {
                    new_name.to_string()
                };
                out_edits.push((span.0, span.1, line, replacement));
            }
        }
    }

    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        walk_rename_ast(
            lang,
            ch,
            bytes,
            path,
            def,
            def_info,
            def_mod,
            file_mod,
            crates,
            new_name,
            is_def_file,
            bare_bound,
            imp_binding,
            db_lines,
            shadow_stack,
            visited,
            out_edits,
            conflicts,
        );
    }

    if creates_scope {
        shadow_stack.pop();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_rust_scoped_path(
    node: Node<'_>,
    bytes: &[u8],
    path: &str,
    def: &DefEntry,
    def_info: &DefAstInfo,
    def_mod: Option<&RustModPath>,
    file_mod: Option<&RustModPath>,
    crates: &[RustCrate],
    new_name: &str,
    imp_binding: &ImportBinding,
    db_lines: Option<&BTreeSet<usize>>,
    shadow_stack: &[HashSet<String>],
    visited: &mut HashSet<(usize, usize)>,
    out_edits: &mut Vec<(usize, usize, usize, String)>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let mut nodes = Vec::new();
    flatten_rust_path_nodes(node, &mut nodes);
    if nodes.is_empty() {
        return;
    }
    let segs: Vec<String> = nodes
        .iter()
        .map(|n| node_text(*n, bytes).to_string())
        .collect();
    let crate_ref = rust_crate_for_file(crates, path);
    let last_node = nodes[nodes.len() - 1];
    let last_name = segs[segs.len() - 1].as_str();
    let line = last_node.start_position().row + 1;

    if last_name == def.name && segs.len() >= 2 {
        let prefix = &segs[..segs.len() - 1];
        let matched_module = def_mod.is_some_and(|dm| {
            resolve_rust_segs(prefix, file_mod, crate_ref).as_deref()
                == Some(dm.segments.as_slice())
        });
        let matched_module_alias =
            prefix.len() == 1 && imp_binding.module_aliases.contains(&prefix[0]);
        let matched_owner = def_info.is_member
            && def_info
                .owner
                .as_deref()
                .is_some_and(|o| prefix.last().is_some_and(|p| p == o || p == "Self"));
        let matched_db = db_lines.is_some_and(|ls| ls.contains(&line));

        if matched_module || matched_module_alias || matched_owner || matched_db {
            if is_name_shadowed(shadow_stack, new_name) {
                conflicts.push(RefactorConflict::at(
                    "name_collision",
                    path,
                    Some(line),
                    format!(
                        "renaming `{}` to `{new_name}` conflicts with local `{new_name}`",
                        def.name
                    ),
                ));
            }
            let span = (last_node.start_byte(), last_node.end_byte());
            if visited.insert(span) {
                out_edits.push((span.0, span.1, line, new_name.to_string()));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn should_rename_ident(
    lang: CodeLang,
    node: Node<'_>,
    bytes: &[u8],
    def: &DefEntry,
    def_info: &DefAstInfo,
    is_def_file: bool,
    bare_bound: bool,
    imp_binding: &ImportBinding,
    db_lines: Option<&BTreeSet<usize>>,
    shadow_stack: &[HashSet<String>],
) -> bool {
    let line = node.start_position().row + 1;
    let kind = node.kind();

    // Always match the exact definition identifier at def.line.
    if is_def_file && line == def.line && is_decl_identifier(node) {
        return true;
    }

    // Never rename a declaration binding inside a different file or unrelated declaration.
    if is_decl_identifier(node) && !is_def_file {
        return false;
    }

    if let Some(parent) = node.parent() {
        // Python keyword arguments (`f(name=1)`): `name` is parameter label, not variable/function ref.
        if lang == CodeLang::Python
            && parent.kind() == "keyword_argument"
            && parent.child_by_field_name("name") == Some(node)
        {
            return false;
        }
        // JS/TS object literal non-shorthand property keys (`{ name: 1 }`).
        if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js)
            && parent.kind() == "pair"
            && parent.child_by_field_name("key") == Some(node)
        {
            return false;
        }
        // Rust struct literal field names (`Foo { field: val }`): only rename if target is that field.
        if lang == CodeLang::Rust
            && parent.kind() == "field_initializer"
            && parent.child_by_field_name("field") == Some(node)
            && !def_info.is_member
        {
            return false;
        }
    }

    // Member symbol (method/field): require either DB ref on that line, matching owner impl/class scope,
    // or explicit receiver/member access matching owner/module alias.
    if def_info.is_member {
        if db_lines.is_some_and(|ls| ls.contains(&line)) {
            return matches!(
                kind,
                "field_identifier" | "property_identifier" | "identifier"
            );
        }
        if is_def_file
            && def_info.owner.as_deref() == ancestor_owner_any(lang, node, bytes).as_deref()
        {
            // `self.method()` / `Self::method()` / method definition inside the same class/impl.
            if let Some(p) = node.parent() {
                if (lang == CodeLang::Rust && p.kind() == "field_expression")
                    && p.child_by_field_name("value")
                        .is_some_and(|v| node_text(v, bytes) == "self")
                {
                    return true;
                }
                if (lang == CodeLang::Python && p.kind() == "attribute")
                    && p.child_by_field_name("object")
                        .is_some_and(|v| node_text(v, bytes) == "self")
                {
                    return true;
                }
                if (matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js)
                    && p.kind() == "member_expression")
                    && p.child_by_field_name("object")
                        .is_some_and(|v| node_text(v, bytes) == "this")
                {
                    return true;
                }
            }
        }
        return false;
    }

    // Non-member module/top-level symbol:
    // Check `module_alias.symbol` in Python/JS/TS (`mod.helper()`).
    if matches!(
        lang,
        CodeLang::Python | CodeLang::Ts | CodeLang::Tsx | CodeLang::Js
    ) && let Some(p) = node.parent()
        && ((p.kind() == "member_expression" && p.child_by_field_name("property") == Some(node))
            || (p.kind() == "attribute" && p.child_by_field_name("attribute") == Some(node)))
    {
        return p
            .child_by_field_name("object")
            .is_some_and(|o| imp_binding.module_aliases.contains(node_text(o, bytes)));
    }

    // Never match field/property nodes for top-level non-member symbols.
    if matches!(kind, "field_identifier" | "property_identifier") {
        return false;
    }

    // If bare symbol isn't bound in this file, require an explicit DB `refs` line match.
    if !bare_bound && !db_lines.is_some_and(|ls| ls.contains(&line)) {
        return false;
    }

    // Check if shadowed by a closer local variable/parameter with the old name.
    if is_name_shadowed(shadow_stack, &def.name) && !(is_def_file && line == def.line) {
        // Exception: explicit DB ref on this line wins if tree-sitter missed shadow or `refs` came from SCIP.
        if !db_lines.is_some_and(|ls| ls.contains(&line)) {
            return false;
        }
    }
    true
}

fn ancestor_owner_any(lang: CodeLang, node: Node<'_>, bytes: &[u8]) -> Option<String> {
    match lang {
        CodeLang::Rust => ancestor_rust_owner(node, bytes),
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => ancestor_class_name(node, bytes),
        CodeLang::Python => ancestor_python_class(node, bytes),
        CodeLang::Go | CodeLang::Java => None,
    }
}

fn is_name_shadowed(shadow_stack: &[HashSet<String>], name: &str) -> bool {
    shadow_stack.iter().any(|s| s.contains(name))
}

fn collect_scope_bindings(
    lang: CodeLang,
    scope_node: Node<'_>,
    bytes: &[u8],
    out: &mut HashSet<String>,
) {
    // Collect parameters of this function/closure first.
    if let Some(params) = scope_node.child_by_field_name("parameters") {
        collect_pattern_idents(params, bytes, out);
    }
    // Walk immediate body statements without crossing into nested functions.
    let body = scope_node.child_by_field_name("body").unwrap_or(scope_node);
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        let k = n.kind();
        if n != body
            && matches!(
                k,
                "function_item"
                    | "closure_expression"
                    | "function_declaration"
                    | "arrow_function"
                    | "function_expression"
                    | "function_definition"
            )
        {
            if let Some(fn_name) = n.child_by_field_name("name") {
                out.insert(node_text(fn_name, bytes).to_string());
            }
            continue;
        }
        match lang {
            CodeLang::Rust => {
                if k == "let_declaration"
                    && let Some(pat) = n.child_by_field_name("pattern")
                {
                    collect_pattern_idents(pat, bytes, out);
                } else if k == "for_expression"
                    && let Some(pat) = n.child_by_field_name("pattern")
                {
                    collect_pattern_idents(pat, bytes, out);
                }
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
                if matches!(k, "variable_declarator" | "for_in_statement")
                    && let Some(pat) = n
                        .child_by_field_name("name")
                        .or_else(|| n.child_by_field_name("left"))
                {
                    collect_pattern_idents(pat, bytes, out);
                }
            }
            CodeLang::Python => {
                if k == "assignment"
                    && let Some(left) = n.child_by_field_name("left")
                {
                    collect_pattern_idents(left, bytes, out);
                } else if k == "for_statement"
                    && let Some(left) = n.child_by_field_name("left")
                {
                    collect_pattern_idents(left, bytes, out);
                }
            }
            CodeLang::Go | CodeLang::Java => {}
        }
        let mut cur = n.walk();
        for ch in n.children(&mut cur) {
            stack.push(ch);
        }
    }
}

fn collect_pattern_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    let k = node.kind();
    if k == "identifier" {
        out.insert(node_text(node, bytes).to_string());
        return;
    }
    if matches!(
        k,
        "type_annotation"
            | "type_arguments"
            | "generic_type"
            | "scoped_identifier"
            | "type_identifier"
    ) {
        return;
    }
    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        if node.kind() == "parameter" && Some(ch) == node.child_by_field_name("type") {
            continue;
        }
        collect_pattern_idents(ch, bytes, out);
    }
}

// ---------------------------------------------------------------------------
// Rust Crate / Module Layout & Import Resolution Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RustCrate {
    /// Directory containing Cargo.toml (or "" for repo root), without trailing slash.
    root_dir: String,
    /// `src` directory path relative to repo root (`"src"` or `"crates/foo/src"`).
    src_dir: String,
    /// Crate identifier (package name with `-` replaced by `_`), if known from Cargo.toml.
    pkg_ident: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustModPath {
    crate_src_dir: String,
    pkg_ident: Option<String>,
    segments: Vec<String>,
    parent_file: Option<String>,
}

fn discover_rust_crates(root: &Path, files: &[String]) -> Vec<RustCrate> {
    let mut src_dirs: BTreeSet<String> = BTreeSet::new();
    for f in files {
        if f.ends_with("/src/lib.rs")
            || f.ends_with("/src/main.rs")
            || f == "src/lib.rs"
            || f == "src/main.rs"
        {
            let dir = f.rsplit_once('/').map_or("", |(d, _)| d).to_string();
            src_dirs.insert(dir);
        }
    }
    let mut crates = Vec::new();
    for src_dir in src_dirs {
        let root_dir = if src_dir == "src" {
            String::new()
        } else {
            src_dir.strip_suffix("/src").unwrap_or("").to_string()
        };
        let manifest_rel = if root_dir.is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{root_dir}/Cargo.toml")
        };
        let pkg_ident = safe_read_source(root, &manifest_rel)
            .ok()
            .and_then(|g| parse_cargo_pkg_name(&g.text));
        crates.push(RustCrate {
            root_dir,
            src_dir,
            pkg_ident,
        });
    }
    crates.sort_by_key(|c| std::cmp::Reverse(c.src_dir.len()));
    crates
}

fn parse_cargo_pkg_name(toml_text: &str) -> Option<String> {
    let mut in_package = false;
    for raw in toml_text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = line.strip_prefix("name")
            && let Some((_, val)) = rest.trim_start().split_once('=')
        {
            let name = val.trim().trim_matches('"').trim_matches('\'');
            if !name.is_empty() {
                return Some(name.replace('-', "_"));
            }
        }
    }
    None
}

fn rust_crate_for_file<'a>(crates: &'a [RustCrate], rel: &str) -> Option<&'a RustCrate> {
    crates.iter().find(|c| {
        if c.root_dir.is_empty() {
            true
        } else {
            rel == c.root_dir || rel.starts_with(&format!("{}/", c.root_dir))
        }
    })
}

fn rust_module_path(crates: &[RustCrate], rel: &str) -> Option<RustModPath> {
    if !rel.ends_with(".rs") {
        return None;
    }
    let cr = crates
        .iter()
        .find(|c| rel == c.src_dir || rel.starts_with(&format!("{}/", c.src_dir)))?;
    let inside = rel.strip_prefix(&format!("{}/", cr.src_dir))?;
    let segments = match inside {
        "lib.rs" | "main.rs" => vec![],
        _ => {
            let trimmed = inside.strip_suffix(".rs")?;
            let mut parts: Vec<String> = trimmed.split('/').map(str::to_string).collect();
            if parts.last().is_some_and(|s| s == "mod") {
                parts.pop();
            }
            parts
        }
    };
    Some(RustModPath {
        crate_src_dir: cr.src_dir.clone(),
        pkg_ident: cr.pkg_ident.clone(),
        segments,
        parent_file: None,
    })
}

fn find_rust_parent_files(
    root: &Path,
    crates: &[RustCrate],
    mod_path: &RustModPath,
    all_files: &[String],
) -> Vec<String> {
    let mut parents = Vec::new();
    let Some(cr) = crates.iter().find(|c| c.src_dir == mod_path.crate_src_dir) else {
        return parents;
    };
    if mod_path.segments.is_empty() {
        return parents;
    }
    if mod_path.segments.len() == 1 {
        for root_file in ["lib.rs", "main.rs"] {
            let cand = format!("{}/{root_file}", cr.src_dir);
            if all_files.iter().any(|f| f == &cand) || root.join(&cand).is_file() {
                parents.push(cand);
            }
        }
    } else {
        let parent_dir = mod_path.segments[..mod_path.segments.len() - 1].join("/");
        for cand in [
            format!("{}/{parent_dir}/mod.rs", cr.src_dir),
            format!("{}/{parent_dir}.rs", cr.src_dir),
        ] {
            if all_files.iter().any(|f| f == &cand) || root.join(&cand).is_file() {
                parents.push(cand);
            }
        }
    }
    parents
}

fn extend_rust_path_segs(node: Node<'_>, bytes: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            if let Some(p) = node.child_by_field_name("path") {
                extend_rust_path_segs(p, bytes, out);
            }
            if let Some(n) = node.child_by_field_name("name") {
                extend_rust_path_segs(n, bytes, out);
            }
        }
        _ => {
            let txt = node_text(node, bytes).trim();
            if !txt.is_empty() {
                for seg in txt.split("::") {
                    let s = seg.trim();
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                }
            }
        }
    }
}

fn flatten_rust_path_nodes<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            if let Some(p) = node.child_by_field_name("path") {
                flatten_rust_path_nodes(p, out);
            }
            if let Some(n) = node.child_by_field_name("name") {
                flatten_rust_path_nodes(n, out);
            }
        }
        _ => out.push(node),
    }
}

/// Resolve raw Rust path segments (`["crate", "foo", "bar"]` or `["super", "foo"]` or `["foo", "bar"]`)
/// to absolute crate module segments (`["foo", "bar"]`).
fn resolve_rust_segs(
    segs: &[String],
    file_mod: Option<&RustModPath>,
    importer_crate: Option<&RustCrate>,
) -> Option<Vec<String>> {
    if segs.is_empty() {
        return None;
    }
    let first = segs[0].as_str();
    if first == "crate" {
        return Some(segs[1..].to_vec());
    }
    if importer_crate
        .and_then(|c| c.pkg_ident.as_deref())
        .is_some_and(|p| p == first)
    {
        return Some(segs[1..].to_vec());
    }
    if first == "self" {
        let mut base = file_mod?.segments.clone();
        base.extend(segs[1..].iter().cloned());
        return Some(base);
    }
    if first == "super" {
        let mut base = file_mod?.segments.clone();
        let mut idx = 0;
        while idx < segs.len() && segs[idx] == "super" {
            if base.is_empty() {
                return None;
            }
            base.pop();
            idx += 1;
        }
        base.extend(segs[idx..].iter().cloned());
        return Some(base);
    }
    // Unqualified child path from crate root (`use foo::bar;` inside src/lib.rs or src/main.rs).
    if let Some(fm) = file_mod {
        let mut base = fm.segments.clone();
        base.extend(segs.iter().cloned());
        return Some(base);
    }
    None
}

// Helper to compare Option<Vec<String>> directly with Option<&[String]> cleanly:
fn opt_vec_eq_slice(a: Option<Vec<String>>, b: Option<&[String]>) -> bool {
    a.as_deref() == b
}

// ---------------------------------------------------------------------------
// Move and Dissolve planners
// ---------------------------------------------------------------------------

fn plan_move(
    root: &Path,
    root_str: &str,
    canon_root: &Path,
    graph: &GraphData,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let mut conflicts = Vec::new();
    let from_res = validate_repo_path(root, canon_root, target, true);
    let to_res = validate_repo_path(root, canon_root, to, false);

    let from_norm = match from_res {
        Ok(p) => p,
        Err(c) => {
            conflicts.push(c);
            String::new()
        }
    };
    let to_norm = match to_res {
        Ok(p) => p,
        Err(c) => {
            conflicts.push(c);
            String::new()
        }
    };
    if !from_norm.is_empty() && from_norm == to_norm {
        conflicts.push(RefactorConflict::at(
            "invalid_target",
            &from_norm,
            None,
            "source and destination paths are identical",
        ));
    }
    if !conflicts.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Move,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }

    let from_live = match read_live_file(root, &from_norm) {
        Ok(lf) => lf,
        Err(c) => {
            conflicts.push(c);
            return Ok(blocked_plan(
                RefactorKind::Move,
                root_str.to_string(),
                target,
                to,
                conflicts,
            ));
        }
    };

    let from_lang = CodeLang::from_path(&from_norm);
    let to_lang = CodeLang::from_path(&to_norm);
    if let (Some(fl), Some(tl)) = (from_lang, to_lang)
        && !fl.same_family(tl)
    {
        conflicts.push(RefactorConflict::at(
            "unsupported_language",
            &to_norm,
            None,
            format!("cannot move `{from_norm}` across incompatible language extension `{to_norm}`"),
        ));
    }

    // Check child modules conflict for Rust (`src/foo.rs` or `src/foo/mod.rs` owning `src/foo/*.rs`).
    if from_lang == Some(CodeLang::Rust) && has_rust_child_modules(&from_norm, &graph.files) {
        conflicts.push(RefactorConflict::at(
            "has_child_modules",
            &from_norm,
            None,
            format!("`{from_norm}` owns child module files; move or dissolve child modules first"),
        ));
    }

    let crates = discover_rust_crates(root, &graph.files);
    let old_mod = rust_module_path(&crates, &from_norm);
    let new_mod = rust_module_path(&crates, &to_norm);

    if let (Some(om), Some(nm)) = (&old_mod, &new_mod) {
        check_rust_cross_boundary_visibility(
            root,
            &from_live,
            om,
            nm,
            &crates,
            graph,
            &mut conflicts,
        )?;
    }

    // One read and one parse per workspace file, shared by the cycle check and the import rewrite.
    let mut plan_cache = PlanFileCache::default();
    check_import_cycle_after_rewrite(
        root,
        &mut plan_cache,
        &graph.files,
        &crates,
        &from_norm,
        &to_norm,
        false,
        &mut conflicts,
    );

    if !conflicts.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Move,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }

    // Build all FilePlans cleanly:
    // 1. Rewritten content for `to_norm` (updating internal relative imports/`super::` if dir/parent changed).
    let moved_content = rewrite_moved_file_contents(
        from_lang,
        &from_live.guarded.text,
        &from_norm,
        &to_norm,
        old_mod.as_ref(),
        new_mod.as_ref(),
        &mut conflicts,
    )?;

    let mut edits_by_file: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
    let mut shas: HashMap<String, String> = HashMap::new();
    let mut created_files: BTreeMap<String, String> = BTreeMap::new();
    created_files.insert(to_norm.clone(), moved_content);

    // 2. Rust `mod` declarations updates across parent files (and intermediate `mod.rs` creation if needed).
    if let (Some(om), Some(nm)) = (&old_mod, &new_mod) {
        plan_rust_mod_updates_on_move(
            root,
            &crates,
            &graph.files,
            om,
            nm,
            &mut edits_by_file,
            &mut shas,
            &mut created_files,
            &mut conflicts,
        )?;
    }

    // 3. Import / `use` / qualified path rewrites across other workspace files.
    rewrite_workspace_imports(
        root,
        &mut plan_cache,
        canon_root,
        &graph.files,
        &crates,
        &from_norm,
        &to_norm,
        old_mod.as_ref(),
        new_mod.as_ref(),
        false,
        &mut edits_by_file,
        &mut shas,
        &mut conflicts,
    )?;

    if !conflicts.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Move,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }

    let mut files = Vec::new();
    files.push(FilePlan {
        path: from_norm.clone(),
        sha256: from_live.guarded.sha256.clone(),
        action: FileAction::Delete,
        edits: vec![],
        content: None,
    });
    for (cpath, content) in created_files {
        files.push(FilePlan {
            path: cpath,
            sha256: String::new(),
            action: FileAction::Create,
            edits: vec![],
            content: Some(content),
        });
    }
    for (epath, mut edits) in edits_by_file {
        edits.sort_by_key(|e| (e.start_byte, e.end_byte));
        validate_non_overlapping_edits(&epath, &edits)?;
        if edits.is_empty() {
            continue;
        }
        let sha = shas
            .get(&epath)
            .cloned()
            .context("missing sha256 for edited file")?;
        files.push(FilePlan {
            path: epath,
            sha256: sha,
            action: FileAction::Edit,
            edits,
            content: None,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.action.cmp(&b.action)));

    let summary = format!(
        "move `{from_norm}` -> `{to_norm}` ({} file operation(s))",
        files.len()
    );
    Ok(RefactorPlan {
        version: REFACTOR_PLAN_VERSION,
        kind: RefactorKind::Move,
        root: root_str.to_string(),
        target: target.to_string(),
        to: to.to_string(),
        safe: true,
        conflicts: vec![],
        files,
        summary,
    })
}

fn plan_dissolve(
    root: &Path,
    root_str: &str,
    canon_root: &Path,
    graph: &GraphData,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let mut conflicts = Vec::new();
    let from_norm = match validate_repo_path(root, canon_root, target, true) {
        Ok(p) => p,
        Err(c) => {
            conflicts.push(c);
            String::new()
        }
    };
    let to_norm = match validate_repo_path(root, canon_root, to, true) {
        Ok(p) => p,
        Err(mut c) => {
            if c.kind == "source_missing" {
                c.kind = "destination_missing".into();
                c.detail = format!("dissolve target `{to}` does not exist");
            }
            conflicts.push(c);
            String::new()
        }
    };
    if !from_norm.is_empty() && from_norm == to_norm {
        conflicts.push(RefactorConflict::at(
            "invalid_target",
            &from_norm,
            None,
            "cannot dissolve a file into itself",
        ));
    }
    if !conflicts.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Dissolve,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }

    let from_live = match read_live_file(root, &from_norm) {
        Ok(lf) => lf,
        Err(c) => {
            conflicts.push(c);
            return Ok(blocked_plan(
                RefactorKind::Dissolve,
                root_str.to_string(),
                target,
                to,
                conflicts,
            ));
        }
    };
    let to_live = match read_live_file(root, &to_norm) {
        Ok(lf) => lf,
        Err(c) => {
            conflicts.push(c);
            return Ok(blocked_plan(
                RefactorKind::Dissolve,
                root_str.to_string(),
                target,
                to,
                conflicts,
            ));
        }
    };

    let lang = match (
        CodeLang::from_path(&from_norm),
        CodeLang::from_path(&to_norm),
    ) {
        (Some(fl), Some(tl)) if fl.same_family(tl) => fl,
        _ => {
            conflicts.push(RefactorConflict::at(
                "unsupported_language",
                &to_norm,
                None,
                format!("cannot dissolve `{from_norm}` into `{to_norm}` across languages"),
            ));
            return Ok(blocked_plan(
                RefactorKind::Dissolve,
                root_str.to_string(),
                target,
                to,
                conflicts,
            ));
        }
    };
    let from_tree = parse_tree(lang, &from_live.guarded.rel_path, &from_live.guarded.text)?;
    let to_tree = parse_tree(lang, &to_live.guarded.rel_path, &to_live.guarded.text)?;

    if lang == CodeLang::Rust && has_rust_child_modules(&from_norm, &graph.files) {
        conflicts.push(RefactorConflict::at(
            "has_child_modules",
            &from_norm,
            None,
            format!("`{from_norm}` owns child module files; dissolve child modules first"),
        ));
    }

    // Check top-level definition name collisions between `from` and `to`.
    let from_decls =
        collect_file_declarations(lang, from_tree.root_node(), from_live.bytes(), None);
    let to_decls = collect_file_declarations(lang, to_tree.root_node(), to_live.bytes(), None);
    for (name, to_line) in &to_decls.top_level {
        if let Some(from_line) = from_decls.top_level.get(name) {
            // Skip duplicate imports; focus on conflicting definitions (allow matching imports or check defs).
            // Flag true definition collisions (`from` and `to` both define the same symbol);
            // imports inside `to` pointing to `from` are removed during dissolve.
            if has_non_import_def(lang, from_tree.root_node(), from_live.bytes(), name)
                && has_non_import_def(lang, to_tree.root_node(), to_live.bytes(), name)
            {
                conflicts.push(RefactorConflict::at(
                    "name_collision",
                    &to_norm,
                    Some(*to_line),
                    format!(
                        "`{name}` is defined in both `{from_norm}:{from_line}` and `{to_norm}:{to_line}`"
                    ),
                ));
            }
        }
    }

    let crates = discover_rust_crates(root, &graph.files);
    let old_mod = rust_module_path(&crates, &from_norm);
    let new_mod = rust_module_path(&crates, &to_norm);

    if let (Some(om), Some(nm)) = (&old_mod, &new_mod) {
        check_rust_cross_boundary_visibility(
            root,
            &from_live,
            om,
            nm,
            &crates,
            graph,
            &mut conflicts,
        )?;
    }

    // One read and one parse per workspace file, shared by the cycle check and the import rewrite.
    let mut plan_cache = PlanFileCache::default();
    check_import_cycle_after_rewrite(
        root,
        &mut plan_cache,
        &graph.files,
        &crates,
        &from_norm,
        &to_norm,
        true,
        &mut conflicts,
    );

    if !conflicts.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Dissolve,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }

    let mut edits_by_file: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
    let mut shas: HashMap<String, String> = HashMap::new();
    shas.insert(to_norm.clone(), to_live.guarded.sha256.clone());

    // 1. Remove `mod <from_mod>;` in `from`'s parent module file(s).
    if let Some(om) = &old_mod {
        for parent_file in find_rust_parent_files(root, &crates, om, &graph.files) {
            let Ok(plive) = read_live_file(root, &parent_file) else {
                continue;
            };
            let ptree = parse_tree(CodeLang::Rust, &plive.guarded.rel_path, &plive.guarded.text)?;
            let old_name = om.segments.last().map(String::as_str).unwrap_or("");
            if let Some(RustModDecl { span, attrs, .. }) =
                find_rust_mod_decl(ptree.root_node(), plive.bytes(), old_name)
            {
                // The declaration is removed with its attributes, so a `#[cfg]` would be lost and
                // the body compiled everywhere. Doc comments are the only ones safe to drop.
                if let Some(attr) = attrs.iter().find(|a| a.starts_with('#')) {
                    conflicts.push(RefactorConflict::at(
                        "mod_attribute",
                        &parent_file,
                        Some(span.2),
                        format!(
                            "`mod {old_name};` has `{attr}`; dissolving would drop it. \
                             Remove the attribute or inline the module by hand"
                        ),
                    ));
                }
                let rm_span = expand_to_full_line(plive.bytes(), span.0, span.1);
                shas.insert(parent_file.clone(), plive.guarded.sha256.clone());
                edits_by_file
                    .entry(parent_file)
                    .or_default()
                    .push(TextEdit {
                        start_byte: rm_span.0,
                        end_byte: rm_span.1,
                        line: span.2,
                        old_text: std::str::from_utf8(&plive.bytes()[rm_span.0..rm_span.1])?
                            .to_string(),
                        new_text: String::new(),
                    });
            }
        }
    }

    // 2. Remove imports inside `to_norm` that imported from `from_norm` (and strip `old_mod::` prefix calls in `to_norm`).
    if let Some(om) = &old_mod
        && lang == CodeLang::Rust
    {
        remove_self_dissolved_rust_refs(
            &to_tree,
            to_live.bytes(),
            om,
            new_mod.as_ref(),
            rust_crate_for_file(&crates, &to_norm),
            edits_by_file.entry(to_norm.clone()).or_default(),
        );
    }

    // 3. Append dissolved content of `from_norm` onto EOF of `to_norm` (omitting redundant imports pointing back to `to_norm`).
    let eol = if to_live.guarded.text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let dissolved_body = prepare_dissolved_body(
        lang,
        &from_tree,
        &from_live,
        &from_norm,
        &to_norm,
        old_mod.as_ref(),
        new_mod.as_ref(),
        &crates,
    );
    let prefix = if to_live.guarded.text.ends_with('\n') {
        eol
    } else {
        &format!("{eol}{eol}")
    };
    let insert_pos = to_live.bytes().len();
    let end_line = to_live.guarded.text.lines().count().max(1);
    edits_by_file
        .entry(to_norm.clone())
        .or_default()
        .push(TextEdit {
            start_byte: insert_pos,
            end_byte: insert_pos,
            line: end_line,
            old_text: String::new(),
            new_text: format!("{prefix}{dissolved_body}"),
        });

    // 4. Rewrite imports in other workspace files pointing to `from_norm` -> `to_norm`.
    rewrite_workspace_imports(
        root,
        &mut plan_cache,
        canon_root,
        &graph.files,
        &crates,
        &from_norm,
        &to_norm,
        old_mod.as_ref(),
        new_mod.as_ref(),
        true,
        &mut edits_by_file,
        &mut shas,
        &mut conflicts,
    )?;

    if !conflicts.is_empty() {
        return Ok(blocked_plan(
            RefactorKind::Dissolve,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }

    let mut files = vec![FilePlan {
        path: from_norm.clone(),
        sha256: from_live.guarded.sha256.clone(),
        action: FileAction::Delete,
        edits: vec![],
        content: None,
    }];
    for (epath, mut edits) in edits_by_file {
        edits.sort_by_key(|e| (e.start_byte, e.end_byte));
        validate_non_overlapping_edits(&epath, &edits)?;
        if edits.is_empty() {
            continue;
        }
        let sha = shas
            .get(&epath)
            .cloned()
            .context("missing sha256 for edited file")?;
        files.push(FilePlan {
            path: epath,
            sha256: sha,
            action: FileAction::Edit,
            edits,
            content: None,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.action.cmp(&b.action)));

    let summary = format!(
        "dissolve `{from_norm}` into `{to_norm}` ({} file operation(s))",
        files.len()
    );
    Ok(RefactorPlan {
        version: REFACTOR_PLAN_VERSION,
        kind: RefactorKind::Dissolve,
        root: root_str.to_string(),
        target: target.to_string(),
        to: to.to_string(),
        safe: true,
        conflicts: vec![],
        files,
        summary,
    })
}

fn has_non_import_def(lang: CodeLang, root: Node<'_>, bytes: &[u8], name: &str) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if is_decl_identifier(node) && node_text(node, bytes) == name {
            return true;
        }
        if lang == CodeLang::Python
            && node.kind() == "assignment"
            && let Some(left) = node.child_by_field_name("left")
            && node_text(left, bytes) == name
        {
            return true;
        }
        if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js)
            && node.kind() == "variable_declarator"
            && let Some(n) = node.child_by_field_name("name")
            && node_text(n, bytes) == name
        {
            return true;
        }
        let mut cur = node.walk();
        for ch in node.children(&mut cur) {
            stack.push(ch);
        }
    }
    false
}

fn has_rust_child_modules(rel: &str, files: &[String]) -> bool {
    let dir_prefix = if let Some(stem) = rel.strip_suffix("/mod.rs") {
        format!("{stem}/")
    } else if let Some(stem) = rel.strip_suffix(".rs") {
        format!("{stem}/")
    } else {
        return false;
    };
    files.iter().any(|f| f != rel && f.starts_with(&dir_prefix))
}

fn check_rust_cross_boundary_visibility(
    root: &Path,
    from_live: &LiveFile,
    old_mod: &RustModPath,
    new_mod: &RustModPath,
    crates: &[RustCrate],
    graph: &GraphData,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<()> {
    let old_parent = if old_mod.segments.len() > 1 {
        &old_mod.segments[..old_mod.segments.len() - 1]
    } else {
        &[]
    };
    let new_parent = if new_mod.segments.len() > 1 {
        &new_mod.segments[..new_mod.segments.len() - 1]
    } else {
        &[]
    };
    let same_parent = old_mod.crate_src_dir == new_mod.crate_src_dir && old_parent == new_parent;
    if same_parent {
        return Ok(());
    }

    // 1. Check `pub(super)` or private items inside `from_live` referenced by other files.
    let tree = parse_tree(
        CodeLang::Rust,
        &from_live.guarded.rel_path,
        &from_live.guarded.text,
    )?;
    let mut pub_super_items: Vec<(String, usize)> = Vec::new();
    let mut private_items: Vec<(String, usize)> = Vec::new();
    let mut cur = tree.root_node().walk();
    for ch in tree.root_node().children(&mut cur) {
        if !is_top_decl_kind(ch.kind()) {
            continue;
        }
        let Some(name_node) = ch.child_by_field_name("name") else {
            continue;
        };
        let item_name = node_text(name_node, from_live.bytes()).to_string();
        let line = name_node.start_position().row + 1;
        let vis = ch
            .children(&mut ch.walk())
            .find(|c| c.kind() == "visibility_modifier");
        match vis {
            None => private_items.push((item_name, line)),
            Some(v) => {
                let vt = node_text(v, from_live.bytes());
                if vt.starts_with("pub(super)") || vt.starts_with("pub(in ") {
                    pub_super_items.push((item_name, line));
                }
            }
        }
    }

    // Check DB refs from outside `from_live` pointing to `pub(super)` / private defs in `from_live`.
    let from_rel = &from_live.guarded.rel_path;
    for d in graph.defs.iter().filter(|d| d.path == *from_rel) {
        let is_restricted = pub_super_items
            .iter()
            .any(|(n, l)| n == &d.name && *l == d.line)
            || private_items
                .iter()
                .any(|(n, l)| n == &d.name && *l == d.line);
        if !is_restricted {
            continue;
        }
        if let Some(ext_ref) = graph
            .refs
            .iter()
            .find(|r| r.symbol_id == d.id && r.path != *from_rel)
        {
            conflicts.push(RefactorConflict::at(
                "visibility_conflict",
                from_rel,
                Some(d.line),
                format!(
                    "`{}` uses restricted visibility while referenced from `{}:{}` across module boundary",
                    d.name, ext_ref.path, ext_ref.line
                ),
            ));
        }
    }

    // Also scan old-parent-family files AST/uses for references to any `pub(super)` item in `from_live`.
    if !pub_super_items.is_empty() {
        for other in &graph.files {
            if other == from_rel || !other.ends_with(".rs") {
                continue;
            }
            let Ok(olive) = read_live_file(root, other) else {
                continue;
            };
            for (item, line) in &pub_super_items {
                if olive.guarded.text.contains(item) {
                    // Verify AST actually references it via `use` or path.
                    let otree =
                        parse_tree(CodeLang::Rust, &olive.guarded.rel_path, &olive.guarded.text)?;
                    if rust_file_mentions_item_from_mod(
                        otree.root_node(),
                        olive.bytes(),
                        item,
                        old_mod,
                        rust_module_path(crates, other).as_ref(),
                        rust_crate_for_file(crates, other),
                    ) {
                        conflicts.push(RefactorConflict::at(
                            "visibility_conflict",
                            from_rel,
                            Some(*line),
                            format!(
                                "`pub(super)` item `{item}` in `{from_rel}:{line}` is referenced in `{other}` across module boundary"
                            ),
                        ));
                    }
                }
            }
        }
    }

    // 2. Check if `from_live` itself calls/imports `super::...` items that are `pub(super)` or private in old parent.
    for parent_file in find_rust_parent_files(root, crates, old_mod, &graph.files) {
        let Ok(plive) = read_live_file(root, &parent_file) else {
            continue;
        };
        let ptree = parse_tree(CodeLang::Rust, &plive.guarded.rel_path, &plive.guarded.text)?;
        let parent_private_or_super =
            collect_rust_non_public_items(ptree.root_node(), plive.bytes());
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "scoped_identifier" | "use_declaration") {
                let txt = node_text(node, from_live.bytes());
                if txt.contains("super::") {
                    for item in &parent_private_or_super {
                        if txt.ends_with(&format!("super::{item}"))
                            || txt.contains(&format!("super::{{{item}"))
                            || txt.contains(&format!(" {item}"))
                        {
                            conflicts.push(RefactorConflict::at(
                                "visibility_conflict",
                                from_rel,
                                Some(node.start_position().row + 1),
                                format!(
                                    "`{from_rel}` accesses non-public parent item `{item}` via `super::` across boundary"
                                ),
                            ));
                        }
                    }
                }
            }
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                stack.push(ch);
            }
        }
    }

    Ok(())
}

fn collect_rust_non_public_items(root: Node<'_>, bytes: &[u8]) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        if !is_top_decl_kind(ch.kind()) || ch.kind() == "mod_item" {
            continue;
        }
        let Some(name) = ch.child_by_field_name("name") else {
            continue;
        };
        let vis = ch
            .children(&mut ch.walk())
            .find(|c| c.kind() == "visibility_modifier");
        let restricted = match vis {
            None => true,
            Some(v) => {
                let vt = node_text(v, bytes);
                vt.starts_with("pub(super)") || vt.starts_with("pub(self)")
            }
        };
        if restricted {
            out.insert(node_text(name, bytes).to_string());
        }
    }
    out
}

fn rust_file_mentions_item_from_mod(
    root: Node<'_>,
    bytes: &[u8],
    item: &str,
    target_mod: &RustModPath,
    file_mod: Option<&RustModPath>,
    importer_crate: Option<&RustCrate>,
) -> bool {
    let mut b = ImportBinding::default();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "use_declaration"
            && let Some(arg) = node.child_by_field_name("argument")
        {
            collect_rust_use_def_refs(
                arg,
                bytes,
                &[],
                target_mod,
                item,
                file_mod,
                importer_crate,
                &mut b,
            );
            if !b.import_ident_spans.is_empty() || b.glob_import {
                return true;
            }
        }
        if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier") {
            let mut nodes = Vec::new();
            flatten_rust_path_nodes(node, &mut nodes);
            let segs: Vec<String> = nodes
                .iter()
                .map(|n| node_text(*n, bytes).to_string())
                .collect();
            if segs.len() >= 2
                && segs.last().is_some_and(|s| s == item)
                && resolve_rust_segs(&segs[..segs.len() - 1], file_mod, importer_crate).as_deref()
                    == Some(target_mod.segments.as_slice())
            {
                return true;
            }
        }
        let mut cur = node.walk();
        for ch in node.children(&mut cur) {
            stack.push(ch);
        }
    }
    false
}

/// Detect directed import cycles involving `to_norm` in the projected post-refactor import graph.
#[allow(clippy::too_many_arguments)]
fn check_import_cycle_after_rewrite(
    root: &Path,
    cache: &mut PlanFileCache,
    files: &[String],
    crates: &[RustCrate],
    from_norm: &str,
    to_norm: &str,
    is_dissolve: bool,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let mod_to_file: HashMap<Vec<String>, String> = files
        .iter()
        .filter_map(|f| rust_module_path(crates, f).map(|m| (m.segments, f.clone())))
        .collect();
    let js_set: HashSet<&str> = files.iter().map(String::as_str).collect();
    let py_to_file: HashMap<String, String> = files
        .iter()
        .filter(|f| f.ends_with(".py"))
        .map(|f| (python_module_name(f), f.clone()))
        .collect();

    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let remap = |p: String| -> String {
        if p == from_norm {
            to_norm.to_string()
        } else {
            p
        }
    };

    for f in files {
        let Some(lang) = CodeLang::from_path(f) else {
            continue;
        };
        let Some(cached) = cache.get(root, f, lang) else {
            continue;
        };
        let live = &cached.live;
        let tree = match &cached.tree {
            Ok(tree) => tree,
            Err(ParseFailure::Depth(path)) => {
                conflicts.push(ParseDepthExceeded { path: path.clone() }.conflict());
                continue;
            }
            Err(ParseFailure::Other(_)) => continue,
        };
        let src = remap(f.clone());
        let file_mod = rust_module_path(crates, f);
        let imp_crate = rust_crate_for_file(crates, f);
        let dir = f.rsplit_once('/').map_or("", |(d, _)| d);

        if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js) {
            for src_node in js_import_sources(tree.root_node()) {
                let spec = strip_quotes(node_text(src_node, live.bytes()));
                if let Some(tf) = resolve_relative_js_import(f, spec, |c| js_set.contains(c)) {
                    let dst = remap(tf.file);
                    if !(is_dissolve && dst == src) && dst != src {
                        edges.entry(src.clone()).or_default().insert(dst);
                    }
                }
            }
            continue;
        }

        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            match lang {
                CodeLang::Rust => {
                    if node.kind() == "use_declaration"
                        && let Some(arg) = node.child_by_field_name("argument")
                    {
                        for segs in extract_rust_use_targets(arg, live.bytes(), &[]) {
                            let resolved = resolve_rust_segs(&segs, file_mod.as_ref(), imp_crate);
                            if let Some(abs) = resolved {
                                // Check full path or parent module if path points to item inside module.
                                let target_file = mod_to_file.get(&abs).or_else(|| {
                                    (abs.len() >= 2)
                                        .then(|| &abs[..abs.len() - 1])
                                        .and_then(|p| mod_to_file.get(p))
                                });
                                if let Some(tf) = target_file {
                                    let dst = remap(tf.clone());
                                    if !(is_dissolve && dst == src) && dst != src {
                                        edges.entry(src.clone()).or_default().insert(dst);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                }
                CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {}
                CodeLang::Python => {
                    if node.kind() == "import_statement" {
                        let mut cur = node.walk();
                        for ch in node.children(&mut cur) {
                            let mod_txt = if ch.kind() == "dotted_name" {
                                Some(node_text(ch, live.bytes()))
                            } else if ch.kind() == "aliased_import" {
                                ch.child_by_field_name("name")
                                    .map(|n| node_text(n, live.bytes()))
                            } else {
                                None
                            };
                            if let Some(m) = mod_txt
                                && let Some(tf) = py_to_file.get(m)
                            {
                                let dst = remap(tf.clone());
                                if !(is_dissolve && dst == src) && dst != src {
                                    edges.entry(src.clone()).or_default().insert(dst);
                                }
                            }
                        }
                    } else if node.kind() == "import_from_statement"
                        && let Some(mnode) = node.child_by_field_name("module_name")
                    {
                        let mtxt = node_text(mnode, live.bytes());
                        let tf = resolve_python_from(dir, mtxt)
                            .or_else(|| py_to_file.get(mtxt).cloned());
                        if let Some(tf) = tf {
                            let dst = remap(tf);
                            if !(is_dissolve && dst == src) && dst != src {
                                edges.entry(src.clone()).or_default().insert(dst);
                            }
                        }
                    }
                }
                CodeLang::Go | CodeLang::Java => {}
            }
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                stack.push(ch);
            }
        }
    }

    // BFS/DFS from `to_norm` checking if `to_norm` reaches back to `to_norm`.
    if let Some(cycle_path) = find_cycle_from(&edges, to_norm) {
        conflicts.push(RefactorConflict::at(
            "import_cycle",
            to_norm,
            None,
            format!(
                "refactor introduces/participates in an import cycle: {}",
                cycle_path.join(" -> ")
            ),
        ));
    }
}

fn find_cycle_from(edges: &BTreeMap<String, BTreeSet<String>>, start: &str) -> Option<Vec<String>> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut parent: HashMap<String, String> = HashMap::new();
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let first_neighbors = edges.get(start)?;
    for n in first_neighbors {
        if n == start {
            return Some(vec![start.to_string(), start.to_string()]);
        }
        if visited.insert(n.clone()) {
            parent.insert(n.clone(), start.to_string());
            queue.push_back(n.clone());
        }
    }
    while let Some(cur) = queue.pop_front() {
        let Some(nexts) = edges.get(&cur) else {
            continue;
        };
        for nxt in nexts {
            if nxt == start {
                let mut rev = vec![start.to_string(), cur.clone()];
                let mut walk = cur.as_str();
                while let Some(p) = parent.get(walk) {
                    rev.push(p.clone());
                    if p == start {
                        break;
                    }
                    walk = p;
                }
                rev.reverse();
                return Some(rev);
            }
            if visited.insert(nxt.clone()) {
                parent.insert(nxt.clone(), cur.clone());
                queue.push_back(nxt.clone());
            }
        }
    }
    None
}

fn extract_rust_use_targets(node: Node<'_>, bytes: &[u8], prefix: &[String]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    match node.kind() {
        "scoped_use_list" => {
            let mut segs = prefix.to_vec();
            if let Some(p) = node.child_by_field_name("path") {
                extend_rust_path_segs(p, bytes, &mut segs);
            }
            if let Some(list) = node.child_by_field_name("list") {
                let mut cur = list.walk();
                for ch in list.children(&mut cur) {
                    if !matches!(ch.kind(), "{" | "}" | ",") {
                        out.extend(extract_rust_use_targets(ch, bytes, &segs));
                    }
                }
            }
        }
        "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    out.extend(extract_rust_use_targets(ch, bytes, prefix));
                }
            }
        }
        "use_as_clause" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut segs = prefix.to_vec();
                extend_rust_path_segs(p, bytes, &mut segs);
                out.push(segs);
            }
        }
        "use_wildcard" => {
            let mut segs = prefix.to_vec();
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if matches!(
                    ch.kind(),
                    "scoped_identifier" | "identifier" | "crate" | "super" | "self"
                ) {
                    extend_rust_path_segs(ch, bytes, &mut segs);
                }
            }
            out.push(segs);
        }
        "scoped_identifier" | "identifier" | "self" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            out.push(segs);
        }
        _ => {}
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn plan_rust_mod_updates_on_move(
    root: &Path,
    crates: &[RustCrate],
    files: &[String],
    old_mod: &RustModPath,
    new_mod: &RustModPath,
    edits_by_file: &mut BTreeMap<String, Vec<TextEdit>>,
    shas: &mut HashMap<String, String>,
    created_files: &mut BTreeMap<String, String>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<()> {
    if old_mod.segments.is_empty() || new_mod.segments.is_empty() {
        return Ok(());
    }
    let old_parent_segs = &old_mod.segments[..old_mod.segments.len() - 1];
    let new_parent_segs = &new_mod.segments[..new_mod.segments.len() - 1];
    let old_name = &old_mod.segments[old_mod.segments.len() - 1];
    let new_name = &new_mod.segments[new_mod.segments.len() - 1];

    let old_parents = find_rust_parent_files(root, crates, old_mod, files);
    let mut captured_vis = String::new();
    let mut captured_attrs: Vec<String> = Vec::new();

    if old_mod.crate_src_dir == new_mod.crate_src_dir && old_parent_segs == new_parent_segs {
        // Same parent module: simply rename `mod old_name;` -> `mod new_name;` in parent file(s).
        for pf in old_parents {
            let Ok(plive) = read_live_file(root, &pf) else {
                continue;
            };
            let ptree = parse_tree(CodeLang::Rust, &plive.guarded.rel_path, &plive.guarded.text)?;
            if let Some(((sb, eb, line), _vis)) =
                find_rust_mod_name_span(ptree.root_node(), plive.bytes(), old_name)
            {
                shas.insert(pf.clone(), plive.guarded.sha256.clone());
                edits_by_file.entry(pf).or_default().push(TextEdit {
                    start_byte: sb,
                    end_byte: eb,
                    line,
                    old_text: old_name.clone(),
                    new_text: new_name.clone(),
                });
            }
        }
        return Ok(());
    }

    // Different parent modules: inspect new parent file or create intermediate `mod.rs` if moving deeper.
    let new_parents = find_rust_parent_files(root, crates, new_mod, files);

    if new_parents.is_empty()
        && new_mod.segments.len() == 2
        && old_mod.crate_src_dir == new_mod.crate_src_dir
        && old_parent_segs.is_empty()
    {
        // Common move: `src/a.rs` -> `src/sub/b.rs` when `src/sub/mod.rs` does not exist yet.
        let sub_dir_mod = &new_mod.segments[0];
        let new_mod_rs = format!("{}/{sub_dir_mod}/mod.rs", new_mod.crate_src_dir);
        for pf in &old_parents {
            let Ok(plive) = read_live_file(root, pf) else {
                continue;
            };
            let ptree = parse_tree(CodeLang::Rust, &plive.guarded.rel_path, &plive.guarded.text)?;
            if let Some(((sb, eb, line), vis)) =
                find_rust_mod_name_span(ptree.root_node(), plive.bytes(), old_name)
            {
                if !vis.is_empty() {
                    captured_vis = vis;
                }
                shas.insert(pf.clone(), plive.guarded.sha256.clone());
                edits_by_file.entry(pf.clone()).or_default().push(TextEdit {
                    start_byte: sb,
                    end_byte: eb,
                    line,
                    old_text: old_name.clone(),
                    new_text: sub_dir_mod.clone(),
                });
            }
        }
        let mod_decl = if captured_vis.is_empty() {
            format!("pub mod {new_name};\n")
        } else {
            format!("{captured_vis} mod {new_name};\n")
        };
        created_files.insert(new_mod_rs, mod_decl);
        return Ok(());
    }

    // Remove `mod old_name;` from old parent files.
    for pf in old_parents {
        let Ok(plive) = read_live_file(root, &pf) else {
            continue;
        };
        let ptree = parse_tree(CodeLang::Rust, &plive.guarded.rel_path, &plive.guarded.text)?;
        if let Some(RustModDecl { span, vis, attrs }) =
            find_rust_mod_decl(ptree.root_node(), plive.bytes(), old_name)
        {
            if captured_vis.is_empty() && !vis.is_empty() {
                captured_vis = vis;
            }
            if attrs.iter().any(|a| a.starts_with("#[path")) {
                // A relative `#[path]` would point at the wrong file under the new parent.
                conflicts.push(RefactorConflict::at(
                    "path_attribute",
                    &pf,
                    Some(span.2),
                    format!("`mod {old_name};` has a `#[path]` attribute; move it by hand"),
                ));
            }
            if captured_attrs.is_empty() {
                captured_attrs = attrs;
            }
            let rm_span = expand_to_full_line(plive.bytes(), span.0, span.1);
            shas.insert(pf.clone(), plive.guarded.sha256.clone());
            edits_by_file.entry(pf).or_default().push(TextEdit {
                start_byte: rm_span.0,
                end_byte: rm_span.1,
                line: span.2,
                old_text: std::str::from_utf8(&plive.bytes()[rm_span.0..rm_span.1])?.to_string(),
                new_text: String::new(),
            });
        }
    }

    if let Some(npf) = new_parents.first() {
        let Ok(nlive) = read_live_file(root, npf) else {
            conflicts.push(RefactorConflict::at(
                "io_error",
                npf,
                None,
                format!("cannot read parent module `{npf}`"),
            ));
            return Ok(());
        };
        let ntree = parse_tree(CodeLang::Rust, &nlive.guarded.rel_path, &nlive.guarded.text)?;
        if find_rust_mod_decl(ntree.root_node(), nlive.bytes(), new_name).is_none() {
            let eol = if nlive.guarded.text.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let decl = format_moved_mod_decl(&captured_vis, &captured_attrs, new_name, eol);
            let insert_at = find_mod_insert_byte(ntree.root_node(), nlive.bytes());
            let line = nlive.bytes()[..insert_at]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1;
            shas.insert(npf.clone(), nlive.guarded.sha256.clone());
            edits_by_file
                .entry(npf.clone())
                .or_default()
                .push(TextEdit {
                    start_byte: insert_at,
                    end_byte: insert_at,
                    line,
                    old_text: String::new(),
                    new_text: decl,
                });
        }
    } else if new_mod.segments.len() >= 2 {
        conflicts.push(RefactorConflict::at(
            "missing_parent_module",
            format!("{}/{}", new_mod.crate_src_dir, new_parent_segs.join("/")),
            None,
            "destination parent module does not exist yet (create its `mod.rs` first)",
        ));
    }
    Ok(())
}

fn find_rust_mod_name_span(
    root: Node<'_>,
    bytes: &[u8],
    name: &str,
) -> Option<((usize, usize, usize), String)> {
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        if ch.kind() == "mod_item"
            && ch.child_by_field_name("body").is_none()
            && let Some(n) = ch.child_by_field_name("name")
            && node_text(n, bytes) == name
        {
            let vis = ch
                .children(&mut ch.walk())
                .find(|c| c.kind() == "visibility_modifier")
                .map(|v| node_text(v, bytes).to_string())
                .unwrap_or_default();
            return Some((
                (n.start_byte(), n.end_byte(), n.start_position().row + 1),
                vis,
            ));
        }
    }
    None
}

/// A `mod name;` declaration with the outer attributes and doc comments written above it.
struct RustModDecl {
    /// `(start_byte, end_byte, line)`; the span starts at the first attribute or doc comment.
    span: (usize, usize, usize),
    vis: String,
    /// Attribute and doc-comment texts above the `mod`, in source order.
    attrs: Vec<String>,
}

/// An outer doc comment (`///` or `/** */`), which attaches to the next item like an attribute.
fn is_outer_doc_comment(text: &str) -> bool {
    (text.starts_with("///") && !text.starts_with("////"))
        || (text.starts_with("/**") && !text.starts_with("/***") && text != "/**/")
}

fn find_rust_mod_decl(root: Node<'_>, bytes: &[u8], name: &str) -> Option<RustModDecl> {
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        if ch.kind() == "mod_item"
            && ch.child_by_field_name("body").is_none()
            && let Some(n) = ch.child_by_field_name("name")
            && node_text(n, bytes) == name
        {
            let vis = ch
                .children(&mut ch.walk())
                .find(|c| c.kind() == "visibility_modifier")
                .map(|v| node_text(v, bytes).to_string())
                .unwrap_or_default();
            // Outer attributes are siblings before the item, not children of it. Plain comments
            // between them are skipped; they only go with the declaration when an attribute or
            // doc comment lies above them.
            let (mut start, mut line) = (ch.start_byte(), ch.start_position().row + 1);
            let mut attrs = Vec::new();
            let mut prev = ch.prev_sibling();
            while let Some(p) = prev {
                let text = node_text(p, bytes).trim_end();
                let is_attr = p.kind() == "attribute_item"
                    || (matches!(p.kind(), "line_comment" | "block_comment")
                        && is_outer_doc_comment(text));
                if is_attr {
                    attrs.push(text.to_string());
                    start = p.start_byte();
                    line = p.start_position().row + 1;
                } else if !matches!(p.kind(), "line_comment" | "block_comment") {
                    break;
                }
                prev = p.prev_sibling();
            }
            attrs.reverse();
            return Some(RustModDecl {
                span: (start, ch.end_byte(), line),
                vis,
                attrs,
            });
        }
    }
    None
}

/// Where a new `mod x;` goes: after the last existing `mod`, otherwise after the BOM, `#![..]`
/// inner attributes and `//!` inner doc comments, which must stay first in the file.
fn find_mod_insert_byte(root: Node<'_>, bytes: &[u8]) -> usize {
    let mut last_mod_end = None;
    let mut after_inner = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        match ch.kind() {
            "mod_item" => {
                let (_, eb) = expand_to_full_line(bytes, ch.start_byte(), ch.end_byte());
                last_mod_end = Some(eb);
            }
            "inner_attribute_item" => {
                after_inner = expand_to_full_line(bytes, ch.start_byte(), ch.end_byte()).1;
            }
            "line_comment" | "block_comment" => {
                let text = node_text(ch, bytes);
                if text.starts_with("//!") || text.starts_with("/*!") {
                    after_inner = expand_to_full_line(bytes, ch.start_byte(), ch.end_byte()).1;
                }
            }
            _ => {}
        }
    }
    last_mod_end.unwrap_or(after_inner)
}

/// The `mod` line to write, with the carried attributes above it and `eol` after every line.
fn format_moved_mod_decl(vis: &str, attrs: &[String], name: &str, eol: &str) -> String {
    let mut out = String::new();
    for a in attrs {
        out.push_str(a);
        out.push_str(eol);
    }
    if vis.is_empty() {
        out.push_str(&format!("mod {name};{eol}"));
    } else {
        out.push_str(&format!("{vis} mod {name};{eol}"));
    }
    out
}

fn expand_to_full_line(bytes: &[u8], mut sb: usize, mut eb: usize) -> (usize, usize) {
    while sb > 0 && matches!(bytes[sb - 1], b' ' | b'\t') {
        sb -= 1;
    }
    while eb < bytes.len() && matches!(bytes[eb], b' ' | b'\t') {
        eb += 1;
    }
    if eb + 1 < bytes.len() && bytes[eb] == b'\r' && bytes[eb + 1] == b'\n' {
        eb += 2;
    } else if eb < bytes.len() && bytes[eb] == b'\n' {
        eb += 1;
    }
    (sb, eb)
}

fn rewrite_moved_file_contents(
    lang: Option<CodeLang>,
    text: &str,
    from_norm: &str,
    to_norm: &str,
    old_mod: Option<&RustModPath>,
    new_mod: Option<&RustModPath>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<String> {
    let Some(lang) = lang else {
        return Ok(text.to_string());
    };
    let tree = match parse_tree(lang, from_norm, text) {
        Ok(tree) => tree,
        Err(e) if e.is::<ParseDepthExceeded>() => return Err(e),
        Err(_) => return Ok(text.to_string()),
    };
    let bytes = text.as_bytes();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    match lang {
        CodeLang::Rust => {
            if let (Some(om), Some(nm)) = (old_mod, new_mod) {
                let old_parent = if om.segments.len() > 1 {
                    &om.segments[..om.segments.len() - 1]
                } else {
                    &[]
                };
                let new_parent = if nm.segments.len() > 1 {
                    &nm.segments[..nm.segments.len() - 1]
                } else {
                    &[]
                };
                if old_parent != new_parent {
                    let replacement = if old_parent.is_empty() {
                        "crate".to_string()
                    } else {
                        format!("crate::{}", old_parent.join("::"))
                    };
                    let mut stack = vec![tree.root_node()];
                    while let Some(n) = stack.pop() {
                        if n.kind() == "super"
                            && !n.parent().is_some_and(|p| p.kind() == "use_declaration")
                        {
                            // Inside `super::foo`, rewrite single leading `super` if parent module changed.
                            if let Some(p) = n.parent()
                                && node_text(p, bytes).starts_with("super::")
                            {
                                edits.push((n.start_byte(), n.end_byte(), replacement.clone()));
                                continue;
                            }
                        }
                        let mut cur = n.walk();
                        for ch in n.children(&mut cur) {
                            stack.push(ch);
                        }
                    }
                }
            }
        }
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
            let new_dir = dir_of(to_norm);
            for src in js_import_sources(tree.root_node()) {
                let raw = strip_quotes(node_text(src, bytes));
                // The specifier's target is joined as written (extension kept), whether or not the file exists.
                if raw.starts_with('.')
                    && let Some(resolved) = normalize_repo_path(dir_of(from_norm), raw)
                    && !resolved.is_empty()
                {
                    let updated = make_relative_specifier(new_dir, &resolved);
                    let quote = if node_text(src, bytes).starts_with('\'') {
                        '\''
                    } else {
                        '"'
                    };
                    edits.push((
                        src.start_byte(),
                        src.end_byte(),
                        format!("{quote}{updated}{quote}"),
                    ));
                }
            }
            // `import("./x")` / `require("./x")` in the body resolve against the file's folder too. Rewrite the plain
            // string literals; an argument that is not one (variable, template, concatenation) cannot be checked.
            if dir_of(from_norm) != new_dir {
                for src in js_dynamic_import_sources(tree.root_node(), bytes) {
                    let raw = strip_quotes(node_text(src, bytes));
                    if raw.starts_with('.')
                        && let Some(resolved) = normalize_repo_path(dir_of(from_norm), raw)
                        && !resolved.is_empty()
                    {
                        let updated = make_relative_specifier(new_dir, &resolved);
                        let quote = if node_text(src, bytes).starts_with('\'') {
                            '\''
                        } else {
                            '"'
                        };
                        edits.push((
                            src.start_byte(),
                            src.end_byte(),
                            format!("{quote}{updated}{quote}"),
                        ));
                    }
                }
                for arg in js_dynamic_opaque_arguments(tree.root_node(), bytes) {
                    conflicts.push(RefactorConflict::at(
                        "dynamic_import",
                        from_norm,
                        Some(arg.start_position().row + 1),
                        format!(
                            "dynamic import or require of `{}` in `{from_norm}` is not a plain string, so its path cannot be rewritten for the move to `{to_norm}`; update it by hand",
                            node_text(arg, bytes)
                        ),
                    ));
                }
            }
        }
        CodeLang::Python | CodeLang::Go | CodeLang::Java => {}
    }

    Ok(apply_raw_replacements(text, edits))
}

#[allow(clippy::too_many_arguments)]
fn prepare_dissolved_body(
    lang: CodeLang,
    from_tree: &Tree,
    from_live: &LiveFile,
    from_norm: &str,
    to_norm: &str,
    old_mod: Option<&RustModPath>,
    new_mod: Option<&RustModPath>,
    crates: &[RustCrate],
) -> String {
    let mut skip_spans: Vec<(usize, usize)> = Vec::new();
    let to_mod_dot = python_module_name(to_norm);
    let from_dir = from_norm.rsplit_once('/').map_or("", |(d, _)| d);
    let crate_ref = rust_crate_for_file(crates, from_norm);

    if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js) {
        for src in js_import_sources(from_tree.root_node()) {
            let spec = strip_quotes(node_text(src, from_live.bytes()));
            if resolve_relative_js_import(from_norm, spec, |c| c == to_norm).is_some()
                && let Some(stmt) = src.parent()
            {
                skip_spans.push(expand_to_full_line(
                    from_live.bytes(),
                    stmt.start_byte(),
                    stmt.end_byte(),
                ));
            }
        }
    }

    let mut cur = from_tree.root_node().walk();
    for ch in from_tree.root_node().children(&mut cur) {
        match lang {
            CodeLang::Rust => {
                if ch.kind() == "use_declaration"
                    && let Some(arg) = ch.child_by_field_name("argument")
                    && let Some(nm) = new_mod
                {
                    let targets = extract_rust_use_targets(arg, from_live.bytes(), &[]);
                    if !targets.is_empty()
                        && targets.iter().all(|segs| {
                            let res = resolve_rust_segs(segs, old_mod, crate_ref);
                            opt_vec_eq_slice(res.clone(), Some(nm.segments.as_slice()))
                                || (res.as_ref().is_some_and(|v| {
                                    v.len() >= 2 && v[..v.len() - 1] == nm.segments
                                }))
                        })
                    {
                        let sp =
                            expand_to_full_line(from_live.bytes(), ch.start_byte(), ch.end_byte());
                        skip_spans.push(sp);
                    }
                }
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {}
            CodeLang::Python => {
                if ch.kind() == "import_from_statement"
                    && let Some(mnode) = ch.child_by_field_name("module_name")
                    && (resolve_python_from(from_dir, node_text(mnode, from_live.bytes()))
                        .as_deref()
                        == Some(to_norm)
                        || node_text(mnode, from_live.bytes()) == to_mod_dot)
                {
                    let sp = expand_to_full_line(from_live.bytes(), ch.start_byte(), ch.end_byte());
                    skip_spans.push(sp);
                }
            }
            CodeLang::Go | CodeLang::Java => {}
        }
    }

    let replacements: Vec<(usize, usize, String)> = skip_spans
        .into_iter()
        .map(|(s, e)| (s, e, String::new()))
        .collect();
    let cleaned = apply_raw_replacements(&from_live.guarded.text, replacements);
    cleaned.trim_start_matches(['\r', '\n']).to_string()
}

fn remove_self_dissolved_rust_refs(
    to_tree: &Tree,
    bytes: &[u8],
    old_mod: &RustModPath,
    to_mod: Option<&RustModPath>,
    crate_ref: Option<&RustCrate>,
    out: &mut Vec<TextEdit>,
) {
    let mut stack = vec![to_tree.root_node()];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "mod_item" if node.child_by_field_name("body").is_none() => {
                // Handled once per parent file by `plan_dissolve` step 1.
                continue;
            }
            "use_declaration" => {
                if let Some(arg) = node.child_by_field_name("argument") {
                    let targets = extract_rust_use_targets(arg, bytes, &[]);
                    if !targets.is_empty()
                        && targets.iter().all(|segs| {
                            let res = resolve_rust_segs(segs, to_mod, crate_ref);
                            opt_vec_eq_slice(res.clone(), Some(old_mod.segments.as_slice()))
                                || res.as_ref().is_some_and(|v| {
                                    v.len() >= 2 && v[..v.len() - 1] == old_mod.segments
                                })
                        })
                    {
                        let (sb, eb) =
                            expand_to_full_line(bytes, node.start_byte(), node.end_byte());
                        out.push(TextEdit {
                            start_byte: sb,
                            end_byte: eb,
                            line: node.start_position().row + 1,
                            old_text: std::str::from_utf8(&bytes[sb..eb])
                                .unwrap_or("")
                                .to_string(),
                            new_text: String::new(),
                        });
                        continue;
                    }
                }
            }
            "scoped_identifier" | "scoped_type_identifier"
                if !node.parent().is_some_and(|p| {
                    matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier")
                }) =>
            {
                let mut nodes = Vec::new();
                flatten_rust_path_nodes(node, &mut nodes);
                let segs: Vec<String> = nodes
                    .iter()
                    .map(|n| node_text(*n, bytes).to_string())
                    .collect();
                if segs.len() > old_mod.segments.len() {
                    // Check if prefix resolves to `old_mod` -> strip qualifier down to trailing item!
                    for split in 1..segs.len() {
                        if opt_vec_eq_slice(
                            resolve_rust_segs(&segs[..split], to_mod, crate_ref),
                            Some(old_mod.segments.as_slice()),
                        ) {
                            let tail_start = nodes[split].start_byte();
                            let sb = node.start_byte();
                            out.push(TextEdit {
                                start_byte: sb,
                                end_byte: tail_start,
                                line: node.start_position().row + 1,
                                old_text: std::str::from_utf8(&bytes[sb..tail_start])
                                    .unwrap_or("")
                                    .to_string(),
                                new_text: String::new(),
                            });
                            break;
                        }
                    }
                }
                continue;
            }
            _ => {}
        }
        let mut cur = node.walk();
        for ch in node.children(&mut cur) {
            stack.push(ch);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rewrite_workspace_imports(
    root: &Path,
    cache: &mut PlanFileCache,
    canon_root: &Path,
    files: &[String],
    crates: &[RustCrate],
    from_norm: &str,
    to_norm: &str,
    old_mod: Option<&RustModPath>,
    new_mod: Option<&RustModPath>,
    is_dissolve: bool,
    edits_by_file: &mut BTreeMap<String, Vec<TextEdit>>,
    shas: &mut HashMap<String, String>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<()> {
    let from_dot = python_module_name(from_norm);
    let to_dot = python_module_name(to_norm);

    for f in files {
        if f == from_norm || (is_dissolve && f == to_norm) {
            continue;
        }
        let Some(lang) = CodeLang::from_path(f) else {
            continue;
        };
        if validate_repo_path(root, canon_root, f, true).is_err() {
            continue;
        }
        let Some(cached) = cache.get(root, f, lang) else {
            continue;
        };
        let live = &cached.live;
        let tree = match &cached.tree {
            Ok(tree) => tree,
            Err(ParseFailure::Depth(path)) => {
                return Err(ParseDepthExceeded { path: path.clone() }.into());
            }
            Err(ParseFailure::Other(msg)) => bail!("{msg}"),
        };
        let mut file_edits: Vec<TextEdit> = Vec::new();

        match lang {
            CodeLang::Rust => {
                if let (Some(om), Some(nm)) = (old_mod, new_mod) {
                    let file_mod = rust_module_path(crates, f);
                    let crate_ref = rust_crate_for_file(crates, f);
                    let mut module_aliases: HashSet<String> = HashSet::new();

                    // First pass: rewrite `use` statements and record any unaliased `use crate::old_mod;` bindings.
                    let mut stack = vec![tree.root_node()];
                    while let Some(node) = stack.pop() {
                        if node.kind() == "use_declaration"
                            && let Some(arg) = node.child_by_field_name("argument")
                        {
                            rewrite_rust_use_mod_prefix(
                                arg,
                                live.bytes(),
                                &[],
                                om,
                                nm,
                                file_mod.as_ref(),
                                crate_ref,
                                &mut module_aliases,
                                &mut file_edits,
                            );
                            continue;
                        }
                        if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
                            && !node.parent().is_some_and(|p| {
                                matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier")
                            })
                        {
                            rewrite_rust_path_mod_prefix(
                                node,
                                live.bytes(),
                                om,
                                nm,
                                file_mod.as_ref(),
                                crate_ref,
                                &module_aliases,
                                &mut file_edits,
                            );
                            continue;
                        }
                        let mut cur = node.walk();
                        for ch in node.children(&mut cur) {
                            stack.push(ch);
                        }
                    }

                    // If file imported whole module `use crate::old_mod;` unaliased AND last segment changed (`old_mod -> new_mod`),
                    // update qualified `old_mod::foo` calls across file too!
                    let old_last = om.segments.last();
                    let new_last = nm.segments.last();
                    if !module_aliases.is_empty()
                        && old_last != new_last
                        && let Some(nl) = new_last
                    {
                        let mut stack = vec![tree.root_node()];
                        while let Some(node) = stack.pop() {
                            if node.kind() == "use_declaration" {
                                continue;
                            }
                            if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
                                && !node.parent().is_some_and(|p| {
                                    matches!(
                                        p.kind(),
                                        "scoped_identifier" | "scoped_type_identifier"
                                    )
                                })
                            {
                                let mut nodes = Vec::new();
                                flatten_rust_path_nodes(node, &mut nodes);
                                if let Some(first) = nodes.first()
                                    && module_aliases.contains(node_text(*first, live.bytes()))
                                {
                                    let sb = first.start_byte();
                                    let eb = first.end_byte();
                                    if !file_edits
                                        .iter()
                                        .any(|e| e.start_byte == sb && e.end_byte == eb)
                                    {
                                        file_edits.push(TextEdit {
                                            start_byte: sb,
                                            end_byte: eb,
                                            line: first.start_position().row + 1,
                                            old_text: node_text(*first, live.bytes()).to_string(),
                                            new_text: nl.clone(),
                                        });
                                    }
                                }
                                continue;
                            }
                            let mut cur = node.walk();
                            for ch in node.children(&mut cur) {
                                stack.push(ch);
                            }
                        }
                    }
                }
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
                let imp_dir = dir_of(f);
                for src in js_import_sources(tree.root_node()) {
                    let raw_quoted = node_text(src, live.bytes());
                    let raw = strip_quotes(raw_quoted);
                    if let Some(hit) = resolve_relative_js_import(f, raw, |c| c == from_norm) {
                        let target = retarget_js_specifier(raw, hit.wrote_ext, from_norm, to_norm);
                        let rel_spec = make_relative_specifier(imp_dir, &target);
                        let quote = if raw_quoted.starts_with('\'') {
                            '\''
                        } else {
                            '"'
                        };
                        file_edits.push(TextEdit {
                            start_byte: src.start_byte(),
                            end_byte: src.end_byte(),
                            line: src.start_position().row + 1,
                            old_text: raw_quoted.to_string(),
                            new_text: format!("{quote}{rel_spec}{quote}"),
                        });
                    }
                }
                // `import("./a")` / `require("./a")` cannot be rewritten safely (the argument is an expression), so
                // report them rather than leave a broken reference.
                for src in js_dynamic_import_sources(tree.root_node(), live.bytes()) {
                    let raw = strip_quotes(node_text(src, live.bytes()));
                    if resolve_relative_js_import(f, raw, |c| c == from_norm).is_some() {
                        conflicts.push(RefactorConflict::at(
                            "dynamic_import",
                            f,
                            Some(src.start_position().row + 1),
                            format!(
                                "dynamic import or require of `{raw}` names `{from_norm}`, which this refactor moves; update it by hand"
                            ),
                        ));
                    }
                }
            }
            CodeLang::Python => {
                let imp_dir = f.rsplit_once('/').map_or("", |(d, _)| d);
                let mut stack = vec![tree.root_node()];
                while let Some(node) = stack.pop() {
                    match node.kind() {
                        "import_statement" => {
                            let mut cur = node.walk();
                            for ch in node.children(&mut cur) {
                                let name_node = if ch.kind() == "dotted_name" {
                                    Some(ch)
                                } else if ch.kind() == "aliased_import" {
                                    ch.child_by_field_name("name")
                                } else {
                                    None
                                };
                                if let Some(nn) = name_node
                                    && node_text(nn, live.bytes()) == from_dot
                                {
                                    file_edits.push(TextEdit {
                                        start_byte: nn.start_byte(),
                                        end_byte: nn.end_byte(),
                                        line: nn.start_position().row + 1,
                                        old_text: from_dot.clone(),
                                        new_text: to_dot.clone(),
                                    });
                                }
                            }
                        }
                        "import_from_statement" => {
                            if let Some(mnode) = node.child_by_field_name("module_name") {
                                let mtxt = node_text(mnode, live.bytes());
                                if mtxt == from_dot
                                    || resolve_python_from(imp_dir, mtxt).as_deref()
                                        == Some(from_norm)
                                {
                                    let new_mod_txt = if mtxt.starts_with('.') {
                                        make_python_relative_import(imp_dir, to_norm)
                                    } else {
                                        to_dot.clone()
                                    };
                                    file_edits.push(TextEdit {
                                        start_byte: mnode.start_byte(),
                                        end_byte: mnode.end_byte(),
                                        line: mnode.start_position().row + 1,
                                        old_text: mtxt.to_string(),
                                        new_text: new_mod_txt,
                                    });
                                }
                            }
                        }
                        _ => {
                            let mut cur = node.walk();
                            for ch in node.children(&mut cur) {
                                stack.push(ch);
                            }
                        }
                    }
                }
            }
            CodeLang::Go | CodeLang::Java => {}
        }

        if !file_edits.is_empty() {
            shas.insert(f.clone(), live.guarded.sha256.clone());
            edits_by_file
                .entry(f.clone())
                .or_default()
                .extend(file_edits);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn rewrite_rust_use_mod_prefix(
    node: Node<'_>,
    bytes: &[u8],
    prefix: &[String],
    old_mod: &RustModPath,
    new_mod: &RustModPath,
    file_mod: Option<&RustModPath>,
    crate_ref: Option<&RustCrate>,
    module_aliases: &mut HashSet<String>,
    out: &mut Vec<TextEdit>,
) {
    match node.kind() {
        "scoped_use_list" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut nodes = Vec::new();
                flatten_rust_path_nodes(p, &mut nodes);
                let mut segs = prefix.to_vec();
                extend_rust_path_segs(p, bytes, &mut segs);
                if try_rewrite_rust_nodes_prefix(
                    &nodes, prefix, bytes, old_mod, new_mod, file_mod, crate_ref, out,
                ) {
                    return;
                }
                if let Some(list) = node.child_by_field_name("list") {
                    let mut cur = list.walk();
                    for ch in list.children(&mut cur) {
                        if !matches!(ch.kind(), "{" | "}" | ",") {
                            rewrite_rust_use_mod_prefix(
                                ch,
                                bytes,
                                &segs,
                                old_mod,
                                new_mod,
                                file_mod,
                                crate_ref,
                                module_aliases,
                                out,
                            );
                        }
                    }
                }
            }
        }
        "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    rewrite_rust_use_mod_prefix(
                        ch,
                        bytes,
                        prefix,
                        old_mod,
                        new_mod,
                        file_mod,
                        crate_ref,
                        module_aliases,
                        out,
                    );
                }
            }
        }
        "use_as_clause" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut nodes = Vec::new();
                flatten_rust_path_nodes(p, &mut nodes);
                let _ = try_rewrite_rust_nodes_prefix(
                    &nodes, prefix, bytes, old_mod, new_mod, file_mod, crate_ref, out,
                );
            }
        }
        "use_wildcard" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if matches!(
                    ch.kind(),
                    "scoped_identifier" | "identifier" | "crate" | "super" | "self"
                ) {
                    let mut nodes = Vec::new();
                    flatten_rust_path_nodes(ch, &mut nodes);
                    let _ = try_rewrite_rust_nodes_prefix(
                        &nodes, prefix, bytes, old_mod, new_mod, file_mod, crate_ref, out,
                    );
                }
            }
        }
        "scoped_identifier" | "identifier" => {
            let mut nodes = Vec::new();
            flatten_rust_path_nodes(node, &mut nodes);
            let mut full_segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut full_segs);
            if opt_vec_eq_slice(
                resolve_rust_segs(&full_segs, file_mod, crate_ref),
                Some(old_mod.segments.as_slice()),
            ) && let Some(last) = full_segs.last()
            {
                module_aliases.insert(last.clone());
            }
            let _ = try_rewrite_rust_nodes_prefix(
                &nodes, prefix, bytes, old_mod, new_mod, file_mod, crate_ref, out,
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn rewrite_rust_path_mod_prefix(
    node: Node<'_>,
    bytes: &[u8],
    old_mod: &RustModPath,
    new_mod: &RustModPath,
    file_mod: Option<&RustModPath>,
    crate_ref: Option<&RustCrate>,
    _module_aliases: &HashSet<String>,
    out: &mut Vec<TextEdit>,
) {
    let mut nodes = Vec::new();
    flatten_rust_path_nodes(node, &mut nodes);
    let _ = try_rewrite_rust_nodes_prefix(
        &nodes,
        &[],
        bytes,
        old_mod,
        new_mod,
        file_mod,
        crate_ref,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn try_rewrite_rust_nodes_prefix(
    nodes: &[Node<'_>],
    outer_prefix: &[String],
    bytes: &[u8],
    old_mod: &RustModPath,
    new_mod: &RustModPath,
    file_mod: Option<&RustModPath>,
    crate_ref: Option<&RustCrate>,
    out: &mut Vec<TextEdit>,
) -> bool {
    if nodes.is_empty() {
        return false;
    }
    let local_segs: Vec<String> = nodes
        .iter()
        .map(|n| node_text(*n, bytes).to_string())
        .collect();
    for split in 1..=local_segs.len() {
        let mut combined = outer_prefix.to_vec();
        combined.extend(local_segs[..split].iter().cloned());
        if opt_vec_eq_slice(
            resolve_rust_segs(&combined, file_mod, crate_ref),
            Some(old_mod.segments.as_slice()),
        ) {
            // Determine replacement path matching the style of the original prefix (`crate::...`, `<pkg>::...`, or bare child inside parent).
            let sb = nodes[0].start_byte();
            let eb = nodes[split - 1].end_byte();
            let old_text = std::str::from_utf8(&bytes[sb..eb])
                .unwrap_or("")
                .to_string();
            let new_text = format_rust_mod_replacement(
                &local_segs[..split],
                outer_prefix,
                old_mod,
                new_mod,
                file_mod,
                crate_ref,
            );
            if old_text != new_text {
                out.push(TextEdit {
                    start_byte: sb,
                    end_byte: eb,
                    line: nodes[0].start_position().row + 1,
                    old_text,
                    new_text,
                });
            }
            return true;
        }
    }
    false
}

fn format_rust_mod_replacement(
    local_prefix: &[String],
    outer_prefix: &[String],
    _old_mod: &RustModPath,
    new_mod: &RustModPath,
    file_mod: Option<&RustModPath>,
    crate_ref: Option<&RustCrate>,
) -> String {
    if !outer_prefix.is_empty()
        && let Some(fm) = file_mod
        && resolve_rust_segs(outer_prefix, Some(fm), crate_ref).as_deref() == Some(&[][..])
    {
        return new_mod.segments.join("::");
    }
    if local_prefix.first().is_some_and(|s| s == "crate") {
        return format!("crate::{}", new_mod.segments.join("::"));
    }
    if let Some(pkg) = crate_ref.and_then(|c| c.pkg_ident.as_deref())
        && local_prefix.first().is_some_and(|s| s == pkg)
    {
        return format!("{pkg}::{}", new_mod.segments.join("::"));
    }
    if let Some(fm) = file_mod
        && new_mod.segments.len() > fm.segments.len()
        && new_mod.segments[..fm.segments.len()] == fm.segments[..]
    {
        return new_mod.segments[fm.segments.len()..].join("::");
    }
    format!("crate::{}", new_mod.segments.join("::"))
}

// ---------------------------------------------------------------------------
// JS / TS / Python Path Helpers
// ---------------------------------------------------------------------------

fn strip_quotes(s: &str) -> &str {
    s.trim().trim_matches('"').trim_matches('\'')
}

/// Every static module source of a JS/TS tree, in document order: the string of `import ... from 'x'`, `import 'x'` and of a
/// re-export `export ... from 'x'` / `export * from 'x'`. A plain `export const a = 1` has no `source`. Walks with a
/// `TreeCursor`, so depth costs no stack (`parse_tree` already bounds it, #518).
fn js_import_sources(root: Node<'_>) -> Vec<Node<'_>> {
    collect_js_module_strings(root, &[], JsModuleScan::Static)
}

/// The string nodes of dynamic `import("x")` and `require("x")` calls that name their module statically, in document order.
fn js_dynamic_import_sources<'t>(root: Node<'t>, bytes: &[u8]) -> Vec<Node<'t>> {
    collect_js_module_strings(root, bytes, JsModuleScan::Dynamic)
}

/// The first argument of dynamic `import(x)` / `require(x)` calls when it is not a plain string literal.
fn js_dynamic_opaque_arguments<'t>(root: Node<'t>, bytes: &[u8]) -> Vec<Node<'t>> {
    collect_js_module_strings(root, bytes, JsModuleScan::DynamicOpaque)
}

#[derive(Clone, Copy, PartialEq)]
enum JsModuleScan {
    Static,
    Dynamic,
    DynamicOpaque,
}

fn collect_js_module_strings<'t>(
    root: Node<'t>,
    bytes: &[u8],
    scan: JsModuleScan,
) -> Vec<Node<'t>> {
    let mut out = Vec::new();
    let mut cur = root.walk();
    'walk: loop {
        let node = cur.node();
        let mut descend = true;
        if scan == JsModuleScan::Static
            && matches!(node.kind(), "import_statement" | "export_statement")
        {
            if let Some(src) = node.child_by_field_name("source") {
                out.push(src);
                descend = false;
            }
        } else if scan != JsModuleScan::Static
            && node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
            && (f.kind() == "import"
                || (f.kind() == "identifier" && node_text(f, bytes) == "require"))
            && let Some(args) = node.child_by_field_name("arguments")
            && let Some(first) = args.named_child(0)
            && (first.kind() == "string") == (scan == JsModuleScan::Dynamic)
        {
            out.push(first);
        }
        if descend && cur.goto_first_child() {
            continue;
        }
        while !cur.goto_next_sibling() {
            if !cur.goto_parent() {
                break 'walk;
            }
        }
    }
    out
}

/// The specifier that points an importer at `to_file` after the file `spec` named has moved there. A specifier that wrote an
/// extension keeps the one it wrote (`./a.js` stays `.js` when `a.ts` moves), unless the file's own extension is the one written.
fn retarget_js_specifier(spec: &str, wrote_ext: bool, from_file: &str, to_file: &str) -> String {
    if !wrote_ext {
        return strip_js_ext(to_file).to_string();
    }
    let written = &spec[strip_js_ext(spec).len()..];
    if written == &from_file[strip_js_ext(from_file).len()..] {
        to_file.to_string()
    } else {
        format!("{}{written}", strip_js_ext(to_file))
    }
}

fn make_relative_specifier(from_dir: &str, target: &str) -> String {
    let from_parts: Vec<&str> = if from_dir.is_empty() {
        vec![]
    } else {
        from_dir.split('/').collect()
    };
    let to_parts: Vec<&str> = target.split('/').collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let ups = from_parts.len() - common;
    let mut out = Vec::new();
    if ups == 0 {
        out.push(".");
    } else {
        out.extend(std::iter::repeat_n("..", ups));
    }
    out.extend(to_parts[common..].iter().copied());
    out.join("/")
}

fn python_module_name(path: &str) -> String {
    let no_ext = path.strip_suffix(".py").unwrap_or(path);
    let trimmed = no_ext.strip_suffix("/__init__").unwrap_or(no_ext);
    trimmed.replace('/', ".")
}

fn resolve_python_from(dir: &str, spec: &str) -> Option<String> {
    if !spec.starts_with('.') {
        let base = spec.replace('.', "/");
        return Some(format!("{base}.py"));
    }
    let dots = spec.bytes().take_while(|&b| b == b'.').count();
    let mut parts: Vec<&str> = if dir.is_empty() {
        vec![]
    } else {
        dir.split('/').collect()
    };
    for _ in 1..dots {
        parts.pop()?;
    }
    let rest = &spec[dots..];
    if !rest.is_empty() {
        parts.extend(rest.split('.'));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("{}.py", parts.join("/")))
}

fn make_python_relative_import(from_dir: &str, target_py: &str) -> String {
    let from_parts: Vec<&str> = if from_dir.is_empty() {
        vec![]
    } else {
        from_dir.split('/').collect()
    };
    let stripped = target_py.strip_suffix(".py").unwrap_or(target_py);
    let to_parts: Vec<&str> = stripped.split('/').collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let ups = from_parts.len() - common + 1;
    let dots = ".".repeat(ups);
    let tail = to_parts[common..].join(".");
    format!("{dots}{tail}")
}

fn apply_raw_replacements(text: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    if edits.is_empty() {
        return text.to_string();
    }
    edits.sort_by_key(|(s, e, _)| (*s, *e));
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (s, e, rep) in edits {
        if s < cursor || e > text.len() {
            continue;
        }
        out.push_str(&text[cursor..s]);
        out.push_str(&rep);
        cursor = e;
    }
    out.push_str(&text[cursor..]);
    out
}

fn node_text<'a>(node: Node<'_>, bytes: &'a [u8]) -> &'a str {
    node.utf8_text(bytes).unwrap_or("")
}

// ---------------------------------------------------------------------------
// Atomic Executor & Rollback
// ---------------------------------------------------------------------------

struct PreparedEdit {
    rel_path: String,
    abs_path: PathBuf,
    orig_bytes: Vec<u8>,
    new_bytes: Vec<u8>,
}

struct PreparedCreate {
    rel_path: String,
    abs_path: PathBuf,
    bytes: Vec<u8>,
}

struct PreparedDelete {
    rel_path: String,
    abs_path: PathBuf,
    orig_bytes: Vec<u8>,
}

type ApplyStepHook<'a> = &'a mut dyn FnMut(&str) -> Result<()>;

/// Apply a [`RefactorPlan`] after rechecking conflicts, containment, symlinks, and SHA-256 preconditions.
///
/// On a filesystem error, restore original file bytes and remove entries created by the apply,
/// reporting any rollback failures. When `db` points to an existing code graph DB, it is re-indexed
/// after the filesystem update completes cleanly.
pub fn apply_plan(root: &Path, db: Option<&Path>, plan: &RefactorPlan) -> Result<ApplyReport> {
    apply_plan_inner(root, db, plan, None)
}

fn apply_plan_inner(
    root: &Path,
    db: Option<&Path>,
    plan: &RefactorPlan,
    mut fail_hook: Option<ApplyStepHook<'_>>,
) -> Result<ApplyReport> {
    ensure!(
        plan.version == REFACTOR_PLAN_VERSION,
        "unsupported refactor plan version {} (expected {REFACTOR_PLAN_VERSION})",
        plan.version
    );
    ensure!(
        plan.safe && plan.conflicts.is_empty(),
        "refusing to apply unsafe refactor plan ({} conflict(s))",
        plan.conflicts.len()
    );

    let (root_str, canon_root) = check_root(root)?;
    let mut seen = HashSet::new();
    let mut prepared_edits: Vec<PreparedEdit> = Vec::new();
    let mut prepared_creates: Vec<PreparedCreate> = Vec::new();
    let mut prepared_deletes: Vec<PreparedDelete> = Vec::new();

    // Precondition verification pass (zero disk writes):
    for fp in &plan.files {
        let norm = normalize_rel_path(&fp.path)
            .map_err(|r| anyhow::anyhow!("invalid plan path {:?}: {}", fp.path, r.message()))?;
        ensure!(
            seen.insert(norm.to_lowercase()),
            "duplicate file entry `{norm}` in refactor plan"
        );
        let abs = root.join(&norm);

        match fp.action {
            FileAction::Create => {
                if let Err(c) = validate_repo_path(root, &canon_root, &norm, false) {
                    bail!("precondition failed for create `{norm}`: {}", c.detail);
                }
                let content = fp
                    .content
                    .as_ref()
                    .with_context(|| format!("create plan for `{norm}` missing `content`"))?;
                ensure!(
                    fp.edits.is_empty(),
                    "create plan for `{norm}` cannot carry `edits`"
                );
                ensure!(
                    content.len() as u64 <= MAX_SOURCE_FILE_BYTES,
                    "create plan for `{norm}` exceeds the {MAX_SOURCE_FILE_BYTES}-byte source file limit"
                );
                prepared_creates.push(PreparedCreate {
                    rel_path: norm,
                    abs_path: abs,
                    bytes: content.as_bytes().to_vec(),
                });
            }
            FileAction::Edit => {
                if let Err(c) = validate_repo_path(root, &canon_root, &norm, true) {
                    bail!("precondition failed for edit `{norm}`: {}", c.detail);
                }
                let live = read_live_file(root, &norm)
                    .map_err(|c| anyhow::anyhow!("failed to read `{norm}`: {}", c.detail))?;
                ensure!(
                    live.guarded.sha256 == fp.sha256,
                    "SHA-256 mismatch for `{norm}`: expected {}, live file is {} (re-run planner)",
                    fp.sha256,
                    live.guarded.sha256
                );
                validate_non_overlapping_edits(&norm, &fp.edits)?;
                let mut new_buf = Vec::with_capacity(live.bytes().len() + 128);
                let mut cursor = 0usize;
                let text = &live.guarded.text;
                for edit in &fp.edits {
                    ensure!(
                        edit.end_byte <= text.len(),
                        "edit byte range {}..{} out of bounds for `{norm}` (len {})",
                        edit.start_byte,
                        edit.end_byte,
                        text.len()
                    );
                    ensure!(
                        text.is_char_boundary(edit.start_byte)
                            && text.is_char_boundary(edit.end_byte),
                        "edit byte range {}..{} does not fall on UTF-8 boundaries in `{norm}`",
                        edit.start_byte,
                        edit.end_byte
                    );
                    let actual = &text[edit.start_byte..edit.end_byte];
                    ensure!(
                        actual == edit.old_text,
                        "stale edit span in `{norm}` at {}..{}: expected {:?}, found {:?}",
                        edit.start_byte,
                        edit.end_byte,
                        edit.old_text,
                        actual
                    );
                    new_buf.extend_from_slice(&live.bytes()[cursor..edit.start_byte]);
                    new_buf.extend_from_slice(edit.new_text.as_bytes());
                    cursor = edit.end_byte;
                }
                new_buf.extend_from_slice(&live.bytes()[cursor..]);
                std::str::from_utf8(&new_buf)
                    .with_context(|| format!("resulting bytes for `{norm}` are not valid UTF-8"))?;

                prepared_edits.push(PreparedEdit {
                    rel_path: norm,
                    abs_path: abs,
                    orig_bytes: live.bytes().to_vec(),
                    new_bytes: new_buf,
                });
            }
            FileAction::Delete => {
                if let Err(c) = validate_repo_path(root, &canon_root, &norm, true) {
                    bail!("precondition failed for delete `{norm}`: {}", c.detail);
                }
                let live = read_live_file(root, &norm)
                    .map_err(|c| anyhow::anyhow!("failed to read `{norm}`: {}", c.detail))?;
                ensure!(
                    live.guarded.sha256 == fp.sha256,
                    "SHA-256 mismatch for delete `{norm}`: expected {}, live file is {} (re-run planner)",
                    fp.sha256,
                    live.guarded.sha256
                );
                prepared_deletes.push(PreparedDelete {
                    rel_path: norm,
                    abs_path: abs,
                    orig_bytes: live.bytes().to_vec(),
                });
            }
        }
    }

    // Execution pass with deterministic rollback on any mid-apply error.
    let mut rollback = RollbackLog::default();
    let exec_res = (|| -> Result<()> {
        for pe in &prepared_edits {
            if let Some(hook) = fail_hook.as_mut() {
                hook(&format!("edit:{}", pe.rel_path))?;
            }
            validate_apply_path(root, &canon_root, &pe.abs_path, true)?;
            let parent = pe.abs_path.parent().context("edited path has no parent")?;
            let mut tmp = tempfile::Builder::new()
                .prefix(".footnote-refactor-")
                .suffix(".tmp")
                .tempfile_in(parent)
                .with_context(|| format!("failed to create temp file for `{}`", pe.rel_path))?;
            if let Ok(meta) = fs::metadata(&pe.abs_path) {
                let _ = tmp.as_file().set_permissions(meta.permissions());
            }
            tmp.write_all(&pe.new_bytes)
                .and_then(|()| tmp.flush())
                .and_then(|()| tmp.as_file().sync_all())
                .with_context(|| format!("failed to write edited file `{}`", pe.rel_path))?;
            if let Some(hook) = fail_hook.as_mut() {
                hook(&format!("write:{}", pe.rel_path))?;
            }
            persist_temp_file(tmp, &pe.abs_path)
                .with_context(|| format!("failed to replace edited file `{}`", pe.rel_path))?;
            rollback.edited_files.push(pe);
        }

        for pc in &prepared_creates {
            if let Some(hook) = fail_hook.as_mut() {
                hook(&format!("create:{}", pc.rel_path))?;
            }
            validate_apply_path(root, &canon_root, &pc.abs_path, false)?;
            let parent = pc.abs_path.parent().context("create path has no parent")?;
            create_dirs_tracked(root, &canon_root, parent, &mut rollback.created_dirs)?;
            validate_apply_path(root, &canon_root, &pc.abs_path, false)?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pc.abs_path)
                .with_context(|| format!("failed to create `{}`", pc.rel_path))?;
            rollback.created_files.push(&pc.abs_path);
            file.write_all(&pc.bytes)
                .and_then(|()| file.flush())
                .with_context(|| format!("failed writing created file `{}`", pc.rel_path))?;
        }

        for pd in &prepared_deletes {
            if let Some(hook) = fail_hook.as_mut() {
                hook(&format!("delete:{}", pd.rel_path))?;
            }
            validate_apply_path(root, &canon_root, &pd.abs_path, true)?;
            fs::remove_file(&pd.abs_path)
                .with_context(|| format!("failed to delete `{}`", pd.rel_path))?;
            rollback.deleted_files.push(pd);
        }
        Ok(())
    })();

    if let Err(err) = exec_res {
        let rb_errs = rollback.execute(root, &canon_root);
        if rb_errs.is_empty() {
            return Err(err);
        }
        bail!("{err:#} (rollback warnings: {})", rb_errs.join("; "));
    }

    // Best-effort cleanup of directories left empty by the deletions.
    for pd in &prepared_deletes {
        prune_empty_parents(root, &canon_root, pd.abs_path.parent());
    }

    let reindexed = if let Some(db_path) = db.filter(|p| p.is_file()) {
        match crate::sync::sync(root, db_path) {
            Ok(_) => true,
            Err(err) => {
                eprintln!(
                    "footnote: warning: refactor applied, but re-indexing `{}` failed: {err:#}",
                    db_path.display()
                );
                false
            }
        }
    } else {
        false
    };

    let edited: Vec<String> = prepared_edits.into_iter().map(|p| p.rel_path).collect();
    let created: Vec<String> = prepared_creates.into_iter().map(|p| p.rel_path).collect();
    let deleted: Vec<String> = prepared_deletes.into_iter().map(|p| p.rel_path).collect();
    let applied_files = edited.len() + created.len() + deleted.len();

    Ok(ApplyReport {
        ok: true,
        kind: plan.kind,
        root: root_str,
        applied_files,
        edited,
        created,
        deleted,
        reindexed,
    })
}

fn persist_temp_file(tmp: tempfile::NamedTempFile, target: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let mut temp_path = tmp.into_temp_path();
        let mut attempt = 0_u8;
        loop {
            match temp_path.persist(target) {
                Ok(()) => return Ok(()),
                Err(e)
                    if e.error.kind() == std::io::ErrorKind::PermissionDenied && attempt < 50 =>
                {
                    attempt += 1;
                    temp_path = e.path;
                    if attempt <= 5 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                Err(e) => {
                    return Err(e.error).with_context(|| format!("persist {}", target.display()));
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        tmp.into_temp_path()
            .persist(target)
            .map_err(|e| e.error)
            .with_context(|| format!("persist {}", target.display()))?;
        Ok(())
    }
}

#[derive(Default)]
struct RollbackLog<'a> {
    edited_files: Vec<&'a PreparedEdit>,
    created_files: Vec<&'a Path>,
    deleted_files: Vec<&'a PreparedDelete>,
    created_dirs: Vec<PathBuf>,
}

impl RollbackLog<'_> {
    fn execute(self, root: &Path, canon_root: &Path) -> Vec<String> {
        let mut errs = Vec::new();
        for file in self.deleted_files.into_iter().rev() {
            if let Err(e) = restore_file(root, canon_root, &file.abs_path, &file.orig_bytes, true) {
                errs.push(format!("restore {}: {e}", file.rel_path));
            }
        }
        for path in self.created_files.into_iter().rev() {
            if let Err(e) = validate_apply_path(root, canon_root, path, true)
                .and_then(|()| fs::remove_file(path).map_err(Into::into))
            {
                errs.push(format!("remove {}: {e}", path.display()));
            }
        }
        for file in self.edited_files.into_iter().rev() {
            if let Err(e) = restore_file(root, canon_root, &file.abs_path, &file.orig_bytes, false)
            {
                errs.push(format!("restore {}: {e}", file.rel_path));
            }
        }
        for dir in self.created_dirs.into_iter().rev() {
            if let Err(e) = validate_apply_path(root, canon_root, &dir, true)
                .and_then(|()| fs::remove_dir(&dir).map_err(Into::into))
            {
                errs.push(format!("rmdir {}: {e}", dir.display()));
            }
        }
        errs
    }
}

fn validate_apply_path(
    root: &Path,
    canon_root: &Path,
    path: &Path,
    must_exist: bool,
) -> Result<()> {
    let (_, current_root) = check_root(root)?;
    ensure!(
        current_root == canon_root,
        "repository root changed during apply"
    );
    let rel = path
        .strip_prefix(root)?
        .to_str()
        .context("invalid apply path")?;
    validate_repo_path(root, canon_root, rel, must_exist)
        .map_err(|conflict| anyhow::anyhow!("path `{rel}`: {}", conflict.detail))?;
    Ok(())
}

fn restore_file(
    root: &Path,
    canon_root: &Path,
    path: &Path,
    bytes: &[u8],
    deleted: bool,
) -> Result<()> {
    validate_apply_path(root, canon_root, path, !deleted)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(deleted)
        .truncate(!deleted)
        .open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

fn create_dirs_tracked(
    root: &Path,
    canon_root: &Path,
    dir: &Path,
    tracked: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut to_make = Vec::new();
    let mut cur = dir;
    while cur != root {
        match fs::symlink_metadata(cur) {
            Ok(meta) => ensure!(
                meta.is_dir() && !meta.file_type().is_symlink() && !footnote_core::is_link(cur),
                "expected a directory without symlinks or reparse points at `{}`",
                cur.display(),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => to_make.push(cur),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to inspect `{}`", cur.display()));
            }
        }
        cur = cur
            .parent()
            .context("directory is outside the repository")?;
    }
    for d in to_make.into_iter().rev() {
        validate_apply_path(root, canon_root, d, false)?;
        fs::create_dir(d)
            .with_context(|| format!("failed to create directory `{}`", d.display()))?;
        tracked.push(d.to_path_buf());
    }
    Ok(())
}

fn prune_empty_parents(root: &Path, canon_root: &Path, mut cur: Option<&Path>) {
    while let Some(dir) = cur {
        if dir == root || dir.file_name().is_some_and(|n| n == "src") {
            break;
        }
        if validate_apply_path(root, canon_root, dir, true).is_err() || fs::remove_dir(dir).is_err()
        {
            break;
        }
        cur = dir.parent();
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn write_file(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, text).unwrap();
    }

    fn fixture_plan(root: &Path, files: Vec<FilePlan>) -> RefactorPlan {
        RefactorPlan {
            version: REFACTOR_PLAN_VERSION,
            kind: RefactorKind::Move,
            root: root.display().to_string(),
            target: "old.rs".into(),
            to: "src/new.rs".into(),
            safe: true,
            conflicts: vec![],
            files,
            summary: "refactor apply fixture".into(),
        }
    }

    fn fixture_file(root: &Path, path: &str, action: FileAction) -> FilePlan {
        let original = "fn original() {}\r\n";
        let (sha256, content) = if action == FileAction::Create {
            (String::new(), Some(original.into()))
        } else {
            write_file(root, path, original);
            (read_live_file(root, path).unwrap().guarded.sha256, None)
        };
        let edits = if action == FileAction::Edit {
            vec![TextEdit {
                start_byte: 3,
                end_byte: 11,
                line: 1,
                old_text: "original".into(),
                new_text: "changed".into(),
            }]
        } else {
            vec![]
        };
        FilePlan {
            path: path.into(),
            sha256,
            action,
            edits,
            content,
        }
    }

    #[test]
    fn apply_restores_deleted_file_after_later_delete_fails() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let first = "src/first.rs";
        let second = "src/second.rs";
        let plan = fixture_plan(
            root,
            vec![
                fixture_file(root, "new/nested/file.rs", FileAction::Create),
                fixture_file(root, first, FileAction::Delete),
                fixture_file(root, second, FileAction::Delete),
            ],
        );
        let original = fs::read(root.join(first)).unwrap();
        let mut fail_second = |step: &str| {
            if step == "delete:src/second.rs" {
                assert!(!root.join(first).exists());
                assert!(root.join("new/nested/file.rs").is_file());
                bail!("injected delete failure");
            }
            Ok(())
        };

        let error = apply_plan_inner(root, None, &plan, Some(&mut fail_second)).unwrap_err();
        assert_eq!(error.to_string(), "injected delete failure");
        assert!(!root.join("new").exists());
        assert_eq!(fs::read(root.join(first)).unwrap(), original);
        assert_eq!(fs::read(root.join(second)).unwrap(), original);
    }

    #[test]
    fn apply_restores_edited_file_after_truncation_fails() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = "src/file.rs";
        let plan = fixture_plan(root, vec![fixture_file(root, path, FileAction::Edit)]);
        let original = fs::read(root.join(path)).unwrap();
        let mut fail_write = |step: &str| {
            if step == "write:src/file.rs" {
                assert_eq!(fs::read(root.join(path)).unwrap(), original);
                bail!("injected edit write failure");
            }
            Ok(())
        };

        let error = apply_plan_inner(root, None, &plan, Some(&mut fail_write)).unwrap_err();
        assert_eq!(error.to_string(), "injected edit write failure");
        assert_eq!(fs::read(root.join(path)).unwrap(), original);
    }

    #[test]
    fn apply_refuses_git_metadata_and_footnoteignore_paths_for_every_action() {
        for path in [
            ".git/hooks/pre-commit",
            ".git/config",
            ".GIT/config",
            "sub/.git/config",
            ".env",
            "secrets/key.rs",
        ] {
            for action in [FileAction::Create, FileAction::Edit, FileAction::Delete] {
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path();
                write_file(root, ".footnoteignore", ".env\nsecrets/\n");
                let original = "fn original() {}\r\n";
                let before = (action != FileAction::Create).then(|| {
                    write_file(root, path, original);
                    original.as_bytes().to_vec()
                });
                // Hash by hand: `read_live_file` itself now refuses these paths.
                let plan = fixture_plan(
                    root,
                    vec![FilePlan {
                        path: path.into(),
                        sha256: footnote_core::hash(original.as_bytes()),
                        action,
                        edits: if action == FileAction::Edit {
                            vec![TextEdit {
                                start_byte: 3,
                                end_byte: 11,
                                line: 1,
                                old_text: "original".into(),
                                new_text: "changed".into(),
                            }]
                        } else {
                            vec![]
                        },
                        content: (action == FileAction::Create).then(|| original.into()),
                    }],
                );

                let err = apply_plan(root, None, &plan).unwrap_err().to_string();
                assert!(
                    err.contains("path_excluded") || err.contains("excluded"),
                    "{action:?} {path}: {err}"
                );
                match before {
                    Some(bytes) => assert_eq!(fs::read(root.join(path)).unwrap(), bytes),
                    None => assert!(!root.join(path).exists(), "{path} was created"),
                }
            }
        }
    }

    #[test]
    fn apply_refuses_oversized_create_content() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut file = fixture_file(root, "src/big.rs", FileAction::Create);
        file.content = Some("a".repeat(crate::read::MAX_SOURCE_FILE_BYTES as usize + 1));
        let plan = fixture_plan(root, vec![file]);
        let err = apply_plan(root, None, &plan).unwrap_err().to_string();
        assert!(err.contains("exceeds"), "{err}");
        assert!(!root.join("src/big.rs").exists());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn apply_rechecks_linked_parent_for_each_action() {
        for action in [FileAction::Edit, FileAction::Create, FileAction::Delete] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("repo");
            let path = "src/sub/file.rs";
            fs::create_dir_all(root.join("src/sub")).unwrap();
            let plan = fixture_plan(&root, vec![fixture_file(&root, path, action)]);
            let outside = temp.path().join("fixture");
            fs::create_dir_all(outside.join("sub")).unwrap();
            let outside_file = outside.join("sub/file.rs");
            if action != FileAction::Create {
                fs::write(&outside_file, b"untouched").unwrap();
            }
            let before_action = match action {
                FileAction::Edit => "edit:src/sub/file.rs",
                FileAction::Create => "create:src/sub/file.rs",
                FileAction::Delete => "delete:src/sub/file.rs",
            };
            let mut link_parent = |step: &str| {
                if step != before_action {
                    return Ok(());
                }
                let link = root.join("src");
                fs::rename(&link, temp.path().join("parked")).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(&outside, &link).unwrap();
                #[cfg(windows)]
                {
                    let output = Command::new(footnote_core::windows_system_executable("cmd.exe")?)
                        .args(["/C", "mklink", "/J"])
                        .arg(&link)
                        .arg(&outside)
                        .output()?;
                    assert!(output.status.success(), "{output:?}");
                }
                Ok(())
            };

            let error = apply_plan_inner(&root, None, &plan, Some(&mut link_parent)).unwrap_err();
            assert!(
                error.to_string().contains("symlinks and reparse points"),
                "{error}"
            );
            if action == FileAction::Create {
                assert!(!outside_file.exists());
            } else {
                assert_eq!(fs::read(outside_file).unwrap(), b"untouched");
            }
        }
    }

    #[test]
    fn apply_rejects_case_variant_paths_before_writes() {
        let t = tempfile::tempdir().unwrap();
        let plan = RefactorPlan {
            version: REFACTOR_PLAN_VERSION,
            kind: RefactorKind::Move,
            root: t.path().display().to_string(),
            target: "old.rs".into(),
            to: "src/Foo.rs".into(),
            safe: true,
            conflicts: vec![],
            files: ["src/Foo.rs", "src/foo.rs"]
                .into_iter()
                .map(|path| FilePlan {
                    path: path.into(),
                    sha256: String::new(),
                    action: FileAction::Create,
                    edits: vec![],
                    content: Some("fn fixture() {}\n".into()),
                })
                .collect(),
            summary: "case-variant fixture".into(),
        };
        let mut writes = 0;
        let mut record_step = |_: &str| {
            writes += 1;
            Ok(())
        };
        let error = apply_plan_inner(t.path(), None, &plan, Some(&mut record_step)).unwrap_err();
        assert!(
            error.to_string().contains("duplicate file entry"),
            "{error}"
        );
        assert_eq!(writes, 0);
        assert!(!t.path().join("src").exists());
    }

    #[test]
    fn rename_rejects_invalid_identifiers_and_keywords() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/lib.rs", "pub fn helper() -> u32 { 1 }\n");
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        for bad in ["", "123abc", "foo-bar", "foo::bar", "fn", "match", "_"] {
            let plan =
                plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", bad).unwrap();
            assert!(!plan.safe, "expected `{bad}` to be rejected: {:?}", plan);
            assert!(
                plan.conflicts
                    .iter()
                    .any(|c| c.kind == "invalid_identifier"),
                "expected invalid_identifier conflict for `{bad}`: {:?}",
                plan.conflicts
            );
            assert!(plan.files.is_empty());
        }
    }

    #[test]
    fn rename_reports_deeply_nested_source_as_conflict() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/lib.js",
            "export function helper() { return 1; }\n",
        );
        let nested = |depth: usize| {
            format!(
                "import {{ helper }} from \"./lib.js\";\nexport const x = {}helper(){};\n",
                "(".repeat(depth),
                ")".repeat(depth)
            )
        };
        // Index a shallow copy (the indexer is not under test), then swap in the hostile file.
        write_file(t.path(), "src/evil.js", &nested(1));
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        // Just under the cap: the recursive walkers must finish on a default 2 MiB test thread.
        write_file(t.path(), "src/evil.js", &nested(MAX_AST_DEPTH - 8));
        let plan =
            plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", "calc").unwrap();
        assert!(
            plan.conflicts
                .iter()
                .all(|c| c.kind != "parse_depth_exceeded"),
            "{:?}",
            plan.conflicts
        );
        assert!(plan.files.iter().any(|f| f.path == "src/evil.js"));

        // Far over the cap: a blocked plan, not a stack overflow.
        write_file(t.path(), "src/evil.js", &nested(200_000));
        let plan =
            plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", "calc").unwrap();
        assert!(!plan.safe);
        assert!(plan.files.is_empty());
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.kind == "parse_depth_exceeded"
                    && c.path.as_deref() == Some("src/evil.js")),
            "{:?}",
            plan.conflicts
        );
    }

    #[test]
    fn ast_depth_check_counts_levels_iteratively() {
        let mut parser = Parser::new();
        parser.set_language(&CodeLang::Js.ts_language()).unwrap();
        // program > expression_statement > number
        let tree = parser.parse("1;", None).unwrap();
        assert!(!ast_depth_exceeds(tree.root_node(), 2));
        assert!(ast_depth_exceeds(tree.root_node(), 1));
    }

    #[test]
    fn rename_catches_top_level_and_local_scope_collisions() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/lib.rs",
            "pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { alpha() }\n",
        );
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let top_coll =
            plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "alpha", "beta").unwrap();
        assert!(!top_coll.safe);
        assert!(
            top_coll
                .conflicts
                .iter()
                .any(|c| c.kind == "name_collision")
        );

        // Local shadow capture inside caller:
        let t2 = tempfile::tempdir().unwrap();
        write_file(
            t2.path(),
            "src/lib.rs",
            "pub fn alpha() -> u32 { 1 }\npub fn run() -> u32 { let shadow = 2; alpha() + shadow }\n",
        );
        let db2 = t2.path().join("code.db");
        crate::index(t2.path(), &db2).unwrap();
        let shadow_coll = plan_refactor(
            Some(&db2),
            t2.path(),
            RefactorKind::Rename,
            "alpha",
            "shadow",
        )
        .unwrap();
        assert!(!shadow_coll.safe);
        assert!(
            shadow_coll
                .conflicts
                .iter()
                .any(|c| c.kind == "name_collision")
        );
    }

    #[test]
    fn rename_preserves_comments_strings_and_partial_identifiers() {
        let t = tempfile::tempdir().unwrap();
        let src = r#"// helper should stay in comments
pub fn helper() -> u32 { 42 }
pub fn helper_extended() -> u32 { helper() + 1 }
pub fn label() -> &'static str { "helper" }
"#;
        write_file(t.path(), "src/lib.rs", src);
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Rename,
            "helper",
            "compute",
        )
        .unwrap();
        assert!(plan.safe, "unexpected conflicts: {:?}", plan.conflicts);
        let report = apply_plan(t.path(), Some(&db), &plan).unwrap();
        assert!(report.reindexed);

        let after = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
        assert!(after.contains("// helper should stay in comments"));
        assert!(after.contains("pub fn compute() -> u32 { 42 }"));
        assert!(after.contains("pub fn helper_extended() -> u32 { compute() + 1 }"));
        assert!(after.contains("\"helper\""));
    }

    #[test]
    fn apply_plan_leaves_graph_synced_after_move() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/a.rs",
            "pub fn alpha() -> u32 { 1 }
",
        );
        write_file(
            t.path(),
            "src/b.rs",
            "pub fn beta() -> u32 { 2 }
",
        );
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Move,
            "src/a.rs",
            "src/moved/a.rs",
        )
        .unwrap();
        assert!(plan.safe, "conflicts: {:?}", plan.conflicts);
        let report = apply_plan(t.path(), Some(&db), &plan).unwrap();
        assert!(report.reindexed);
        assert!(t.path().join("src/moved/a.rs").is_file());
        assert!(!t.path().join("src/a.rs").exists());

        // The sync inside apply_plan caught the created and deleted files: nothing is left to do.
        let again = crate::sync::sync(t.path(), &db).unwrap();
        // (`stamps refreshed`: only a file time moved within the same second; no content differs.)
        let state = again["sync"].as_str().unwrap_or_default();
        assert!(
            state == "nothing changed" || state == "stamps refreshed",
            "{again}"
        );
    }

    #[test]
    fn move_rejects_path_escape_and_destination_collision() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/a.rs", "pub fn f() {}\n");
        write_file(t.path(), "src/b.rs", "pub fn g() {}\n");

        for escape in [
            "../outside.rs",
            "/etc/passwd",
            "C:\\Windows\\foo.rs",
            "src/../../x.rs",
        ] {
            let plan =
                plan_refactor(None, t.path(), RefactorKind::Move, "src/a.rs", escape).unwrap();
            assert!(!plan.safe, "expected escape rejected: {escape}");
            assert!(
                plan.conflicts.iter().any(|c| c.kind == "path_outside_root"),
                "{:?}",
                plan.conflicts
            );
        }

        let exists =
            plan_refactor(None, t.path(), RefactorKind::Move, "src/a.rs", "src/b.rs").unwrap();
        assert!(!exists.safe);
        assert!(
            exists
                .conflicts
                .iter()
                .any(|c| c.kind == "destination_exists")
        );
    }

    #[test]
    fn move_detects_pub_super_visibility_boundary_conflict() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"vis_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write_file(t.path(), "src/lib.rs", "pub mod sub;\npub mod other;\n");
        write_file(
            t.path(),
            "src/sub/mod.rs",
            "pub mod secret;\npub fn call_secret() { secret::hidden(); }\n",
        );
        write_file(t.path(), "src/sub/secret.rs", "pub(super) fn hidden() {}\n");
        write_file(t.path(), "src/other/mod.rs", "");

        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Move,
            "src/sub/secret.rs",
            "src/other/secret.rs",
        )
        .unwrap();
        assert!(!plan.safe);
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.kind == "visibility_conflict"),
            "expected visibility conflict: {:?}",
            plan.conflicts
        );
    }

    #[test]
    fn cycle_check_and_import_rewrite_share_one_read_and_parse_per_file() {
        let t = tempfile::tempdir().unwrap();
        let files: Vec<String> = ["src/a.rs", "src/b.rs", "src/c.rs", "tools/x.py", "web/y.ts"]
            .iter()
            .map(|f| f.to_string())
            .collect();
        for f in &files {
            write_file(
                t.path(),
                f,
                "// fixture
",
            );
        }
        let canon_root = fs::canonicalize(t.path()).unwrap();
        let mut cache = PlanFileCache::default();
        let mut conflicts = Vec::new();
        check_import_cycle_after_rewrite(
            t.path(),
            &mut cache,
            &files,
            &[],
            "src/a.rs",
            "src/d.rs",
            false,
            &mut conflicts,
        );
        assert_eq!((cache.reads, cache.parses), (files.len(), files.len()));
        let mut edits = BTreeMap::new();
        let mut shas = HashMap::new();
        rewrite_workspace_imports(
            t.path(),
            &mut cache,
            &canon_root,
            &files,
            &[],
            "src/a.rs",
            "src/d.rs",
            None,
            None,
            false,
            &mut edits,
            &mut shas,
            &mut conflicts,
        )
        .unwrap();
        // The second pass hit the cache: no further read or parse, and one parser per language.
        assert_eq!((cache.reads, cache.parses), (files.len(), files.len()));
        assert_eq!(cache.parsers.len(), 3);
        assert!(conflicts.is_empty());
    }

    #[test]
    fn move_and_dissolve_detect_import_cycles() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "pkg/__init__.py", "");
        write_file(
            t.path(),
            "pkg/a.py",
            "from pkg.b import f\ndef g(): return f()\n",
        );
        write_file(
            t.path(),
            "pkg/b.py",
            "from pkg.a import g\ndef f(): return 1\n",
        );

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "pkg/a.py",
            "pkg/a_moved.py",
        )
        .unwrap();
        assert!(!plan.safe);
        assert!(
            plan.conflicts.iter().any(|c| c.kind == "import_cycle"),
            "expected import_cycle: {:?}",
            plan.conflicts
        );

        // 3-node cycle formed on dissolve: c -> a -> b -> c when dissolving c into b.
        let t2 = tempfile::tempdir().unwrap();
        write_file(t2.path(), "pkg/__init__.py", "");
        write_file(
            t2.path(),
            "pkg/a.py",
            "from pkg.b import fb\ndef fa(): return fb()\n",
        );
        write_file(t2.path(), "pkg/b.py", "def fb(): return 1\n");
        write_file(
            t2.path(),
            "pkg/c.py",
            "from pkg.a import fa\ndef fc(): return fa()\n",
        );
        let dis = plan_refactor(
            None,
            t2.path(),
            RefactorKind::Dissolve,
            "pkg/c.py",
            "pkg/b.py",
        )
        .unwrap();
        assert!(!dis.safe);
        assert!(
            dis.conflicts.iter().any(|c| c.kind == "import_cycle"),
            "expected import_cycle on dissolve: {:?}",
            dis.conflicts
        );
    }

    #[test]
    fn apply_rejects_stale_sha256_with_zero_disk_changes() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/lib.rs",
            "pub fn alpha() -> u32 { 1 }\npub fn use_it() -> u32 { alpha() }\n",
        );
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let plan =
            plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "alpha", "beta").unwrap();
        assert!(plan.safe);

        // Mutate file on disk after planning.
        let modified_disk = "pub fn alpha() -> u32 { 99 }\npub fn use_it() -> u32 { alpha() }\n";
        write_file(t.path(), "src/lib.rs", modified_disk);

        let err = apply_plan(t.path(), Some(&db), &plan).unwrap_err();
        assert!(
            err.to_string().contains("SHA-256 mismatch"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            fs::read_to_string(t.path().join("src/lib.rs")).unwrap(),
            modified_disk
        );
    }

    #[test]
    fn apply_rolls_back_all_touched_files_on_mid_apply_failure() {
        let t = tempfile::tempdir().unwrap();
        let orig_util = "pub fn helper() -> u32 { 7 }\n";
        let orig_lib = "pub mod util;\npub fn call() -> u32 { crate::util::helper() }\n";
        write_file(t.path(), "src/util.rs", orig_util);
        write_file(t.path(), "src/lib.rs", orig_lib);
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"rb\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );

        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let plan =
            plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", "calc").unwrap();
        assert!(plan.safe);
        assert!(plan.files.len() >= 2);

        // Inject failure on the second file edit after the first file has already been overwritten.
        let mut steps = 0usize;
        let mut hook = |step: &str| -> Result<()> {
            if step.starts_with("edit:") {
                steps += 1;
                if steps == 2 {
                    bail!("simulated mid-apply failure at {step}");
                }
            }
            Ok(())
        };
        let err = apply_plan_inner(t.path(), Some(&db), &plan, Some(&mut hook)).unwrap_err();
        assert!(err.to_string().contains("simulated mid-apply failure"));

        // Verify ALL files were restored byte-for-byte.
        assert_eq!(
            fs::read_to_string(t.path().join("src/util.rs")).unwrap(),
            orig_util
        );
        assert_eq!(
            fs::read_to_string(t.path().join("src/lib.rs")).unwrap(),
            orig_lib
        );
    }

    #[test]
    fn round_trip_rust_rename_and_module_move_passes_cargo_check() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"refactor_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write_file(
            t.path(),
            "src/lib.rs",
            "pub mod util;\nuse crate::util::helper;\npub fn run() -> u32 { helper() + crate::util::helper() }\n",
        );
        write_file(
            t.path(),
            "src/util.rs",
            "// helper doc\npub fn helper() -> u32 { 42 }\n",
        );
        write_file(
            t.path(),
            "src/main.rs",
            "fn main() { println!(\"{}\", refactor_demo::run()); }\n",
        );

        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        // 1. Rename symbol `helper` -> `compute_answer`.
        let rename_plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Rename,
            "helper",
            "compute_answer",
        )
        .unwrap();
        assert!(
            rename_plan.safe,
            "rename conflicts: {:?}",
            rename_plan.conflicts
        );
        let r1 = apply_plan(t.path(), Some(&db), &rename_plan).unwrap();
        assert!(r1.reindexed);

        let check1 = Command::new("cargo")
            .args(["check", "--offline"])
            .current_dir(t.path())
            .output()
            .unwrap();
        assert!(
            check1.status.success(),
            "cargo check after rename failed:\n{}",
            String::from_utf8_lossy(&check1.stderr)
        );

        // 2. Move module `src/util.rs` -> `src/core/calc.rs`.
        let move_plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Move,
            "src/util.rs",
            "src/core/calc.rs",
        )
        .unwrap();
        assert!(move_plan.safe, "move conflicts: {:?}", move_plan.conflicts);
        let r2 = apply_plan(t.path(), Some(&db), &move_plan).unwrap();
        assert!(r2.reindexed);
        assert!(!t.path().join("src/util.rs").exists());
        assert!(t.path().join("src/core/calc.rs").is_file());
        assert!(t.path().join("src/core/mod.rs").is_file());

        let check2 = Command::new("cargo")
            .args(["check", "--offline"])
            .current_dir(t.path())
            .output()
            .unwrap();
        assert!(
            check2.status.success(),
            "cargo check after move failed:\n{}",
            String::from_utf8_lossy(&check2.stderr)
        );
    }

    #[test]
    fn dissolve_merges_rust_module_into_target_and_detects_collisions() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"dissolve_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write_file(
            t.path(),
            "src/lib.rs",
            "pub mod extra;\nuse crate::extra::part;\npub fn base() -> u32 { part() + 1 }\n",
        );
        write_file(t.path(), "src/extra.rs", "pub fn part() -> u32 { 41 }\n");

        let dis = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/extra.rs",
            "src/lib.rs",
        )
        .unwrap();
        assert!(
            dis.safe,
            "unexpected dissolve conflicts: {:?}",
            dis.conflicts
        );
        let rep = apply_plan(t.path(), None, &dis).unwrap();
        assert_eq!(rep.deleted, vec!["src/extra.rs"]);
        assert!(!t.path().join("src/extra.rs").exists());

        let chk = Command::new("cargo")
            .args(["check", "--offline"])
            .current_dir(t.path())
            .output()
            .unwrap();
        assert!(
            chk.status.success(),
            "cargo check failed after dissolve:\n{}",
            String::from_utf8_lossy(&chk.stderr)
        );

        // Collision check when both files define `dup`:
        let t2 = tempfile::tempdir().unwrap();
        write_file(t2.path(), "src/lib.rs", "pub mod a;\npub fn dup() {}\n");
        write_file(t2.path(), "src/a.rs", "pub fn dup() {}\n");
        let coll = plan_refactor(
            None,
            t2.path(),
            RefactorKind::Dissolve,
            "src/a.rs",
            "src/lib.rs",
        )
        .unwrap();
        assert!(!coll.safe);
        assert!(coll.conflicts.iter().any(|c| c.kind == "name_collision"));
    }

    fn rust_move_fixture(lib: &str, sub_mod: &str) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"move_attrs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write_file(t.path(), "src/lib.rs", lib);
        write_file(t.path(), "src/fixtures.rs", "pub fn f() {}\n");
        write_file(t.path(), "src/other.rs", "pub fn o() {}\n");
        write_file(t.path(), "src/sub/mod.rs", sub_mod);
        t
    }

    #[test]
    fn rust_move_takes_outer_attributes_along_and_leaves_neighbours() {
        let t = rust_move_fixture(
            "pub mod sub;\n/// fixtures\n#[cfg(test)]\nmod fixtures;\npub mod other;\n",
            "pub mod x;\n",
        );
        write_file(t.path(), "src/sub/x.rs", "");
        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "src/fixtures.rs",
            "src/sub/fixtures.rs",
        )
        .unwrap();
        assert!(plan.safe, "{:?}", plan.conflicts);
        apply_plan(t.path(), None, &plan).unwrap();
        let lib = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
        assert_eq!(lib, "pub mod sub;\npub mod other;\n");
        let sub = fs::read_to_string(t.path().join("src/sub/mod.rs")).unwrap();
        assert_eq!(
            sub,
            "pub mod x;\n/// fixtures\n#[cfg(test)]\nmod fixtures;\n"
        );
    }

    #[test]
    fn rust_dissolve_removes_the_attributes_of_the_dissolved_mod() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"dissolve_attrs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write_file(
            t.path(),
            "src/lib.rs",
            "/// extra\nmod extra;\npub mod other;\n",
        );
        write_file(t.path(), "src/extra.rs", "pub fn part() {}\n");
        write_file(t.path(), "src/other.rs", "pub fn o() {}\n");
        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/extra.rs",
            "src/other.rs",
        )
        .unwrap();
        assert!(plan.safe, "{:?}", plan.conflicts);
        apply_plan(t.path(), None, &plan).unwrap();
        let lib = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
        assert_eq!(lib, "pub mod other;\n");
    }

    #[test]
    fn rust_dissolve_blocks_a_cfg_gated_mod() {
        for attr in [
            "#[cfg(test)]",
            "#[cfg(feature = \"y\")]",
            "#[allow(dead_code)]",
        ] {
            let t = tempfile::tempdir().unwrap();
            write_file(
                t.path(),
                "Cargo.toml",
                "[package]\nname = \"dissolve_cfg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            );
            let lib = format!("/// docs\n{attr}\nmod extra;\npub mod other;\n");
            write_file(t.path(), "src/lib.rs", &lib);
            write_file(t.path(), "src/extra.rs", "pub fn part() {}\n");
            write_file(t.path(), "src/other.rs", "pub fn o() {}\n");
            let plan = plan_refactor(
                None,
                t.path(),
                RefactorKind::Dissolve,
                "src/extra.rs",
                "src/other.rs",
            )
            .unwrap();
            assert!(!plan.safe, "{attr} must block the dissolve");
            let c = plan
                .conflicts
                .iter()
                .find(|c| c.kind == "mod_attribute")
                .unwrap_or_else(|| panic!("{attr}: {:?}", plan.conflicts));
            assert!(c.detail.contains(attr), "{}", c.detail);
            assert_eq!(c.path.as_deref(), Some("src/lib.rs"));
            assert!(plan.files.is_empty());
        }
    }

    #[test]
    fn rust_move_blocks_a_path_attribute() {
        let t = rust_move_fixture(
            "pub mod sub;\n#[path = \"fixtures.rs\"]\nmod fixtures;\npub mod other;\n",
            "pub mod x;\n",
        );
        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "src/fixtures.rs",
            "src/sub/fixtures.rs",
        )
        .unwrap();
        assert!(!plan.safe);
        assert!(plan.conflicts.iter().any(|c| c.kind == "path_attribute"));
    }

    #[test]
    fn rust_move_inserts_mod_after_inner_attributes_and_bom() {
        for (head, bom) in [
            ("//! docs\n#![forbid(unsafe_code)]\n", ""),
            ("//! docs\n#![forbid(unsafe_code)]\n", "\u{feff}"),
            ("", "\u{feff}"),
        ] {
            let t = rust_move_fixture(
                "pub mod sub;\nmod fixtures;\n",
                &format!("{bom}{head}pub fn g() {{}}\n"),
            );
            let plan = plan_refactor(
                None,
                t.path(),
                RefactorKind::Move,
                "src/fixtures.rs",
                "src/sub/fixtures.rs",
            )
            .unwrap();
            assert!(plan.safe, "{:?}", plan.conflicts);
            apply_plan(t.path(), None, &plan).unwrap();
            let sub = fs::read_to_string(t.path().join("src/sub/mod.rs")).unwrap();
            assert_eq!(
                sub,
                format!("{bom}{head}mod fixtures;\npub fn g() {{}}\n"),
                "head {head:?} bom {bom:?}"
            );
        }
    }

    #[test]
    fn typescript_rename_and_move_rewrites_imports_and_skips_strings() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/helper.ts",
            "// keep formatId in comment\nexport function formatId(id: string): string { return id; }\nexport const note = \"formatId\";\n",
        );
        write_file(
            t.path(),
            "src/app.ts",
            "import { formatId } from './helper';\nexport function run(x: string): string { return formatId(x); }\n",
        );

        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let rename = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Rename,
            "formatId",
            "normalizeId",
        )
        .unwrap();
        assert!(rename.safe, "{:?}", rename.conflicts);
        apply_plan(t.path(), Some(&db), &rename).unwrap();

        let h = fs::read_to_string(t.path().join("src/helper.ts")).unwrap();
        let a = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
        assert!(h.contains("// keep formatId in comment"));
        assert!(h.contains("export function normalizeId("));
        assert!(h.contains("\"formatId\""));
        assert!(a.contains("import { normalizeId } from './helper';"));
        assert!(a.contains("return normalizeId(x);"));

        let mv = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Move,
            "src/helper.ts",
            "src/shared/id.ts",
        )
        .unwrap();
        assert!(mv.safe, "{:?}", mv.conflicts);
        apply_plan(t.path(), Some(&db), &mv).unwrap();
        assert!(!t.path().join("src/helper.ts").exists());
        assert!(t.path().join("src/shared/id.ts").is_file());
        let a2 = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
        assert!(
            a2.contains("from './shared/id'"),
            "expected rewritten relative import in app.ts:\n{a2}"
        );
    }

    #[test]
    fn typescript_move_rewrites_reexports_in_importers_and_moved_file() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/lib/util.ts",
            "export * from './base';\nexport function util(): number { return 1; }\n",
        );
        write_file(t.path(), "src/lib/base.ts", "export const base = 1;\n");
        write_file(
            t.path(),
            "src/index.ts",
            "export * from './lib/util';\nexport { util as u } from \"./lib/util\";\nexport const note = \"./lib/util\";\n",
        );

        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let mv = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Move,
            "src/lib/util.ts",
            "src/core/util.ts",
        )
        .unwrap();
        assert!(mv.safe, "{:?}", mv.conflicts);
        apply_plan(t.path(), Some(&db), &mv).unwrap();

        let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
        assert!(idx.contains("export * from './core/util';"), "{idx}");
        assert!(
            idx.contains("export { util as u } from \"./core/util\";"),
            "{idx}"
        );
        assert!(idx.contains("export const note = \"./lib/util\";"), "{idx}");
        let moved = fs::read_to_string(t.path().join("src/core/util.ts")).unwrap();
        assert!(moved.contains("export * from '../lib/base';"), "{moved}");
    }

    #[test]
    fn typescript_dissolve_rewrites_and_drops_reexports() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/a.ts",
            "export * from './b';\nexport const a = 1;\n",
        );
        write_file(t.path(), "src/b.ts", "export const b = 2;\n");
        write_file(t.path(), "src/index.ts", "export * from './a';\n");

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/a.ts",
            "src/b.ts",
        )
        .unwrap();
        assert!(plan.safe, "{:?}", plan.conflicts);
        apply_plan(t.path(), None, &plan).unwrap();

        let b = fs::read_to_string(t.path().join("src/b.ts")).unwrap();
        assert!(!b.contains("from './b'"), "self re-export kept:\n{b}");
        assert!(b.contains("export const a = 1;"), "{b}");
        let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
        assert!(idx.contains("export * from './b';"), "{idx}");
    }

    #[test]
    fn typescript_move_matches_js_extension_specifiers_and_keeps_them() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/a.ts", "export const foo = 1;\n");
        write_file(
            t.path(),
            "src/app.ts",
            "import { foo } from \"./a.js\";\nimport { foo as f2 } from './a.ts';\nimport { foo as f3 } from './a';\nexport const all = [foo, f2, f3];\n",
        );
        write_file(
            t.path(),
            "src/index.ts",
            "export * from \"./a\";\nexport * from './a.js';\nexport { foo } from \"./a\";\nexport { foo as g } from './a.js';\nexport * as ns from \"./a.js\";\nexport const note = \"./a.js\";\n",
        );

        let mv = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "src/a.ts",
            "src/lib/a.ts",
        )
        .unwrap();
        assert!(mv.safe, "{:?}", mv.conflicts);
        apply_plan(t.path(), None, &mv).unwrap();

        let app = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
        assert!(app.contains("import { foo } from \"./lib/a.js\";"), "{app}");
        assert!(
            app.contains("import { foo as f2 } from './lib/a.ts';"),
            "{app}"
        );
        assert!(
            app.contains("import { foo as f3 } from './lib/a';"),
            "{app}"
        );
        let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
        assert!(idx.contains("export * from \"./lib/a\";"), "{idx}");
        assert!(idx.contains("export * from './lib/a.js';"), "{idx}");
        assert!(idx.contains("export { foo } from \"./lib/a\";"), "{idx}");
        assert!(
            idx.contains("export { foo as g } from './lib/a.js';"),
            "{idx}"
        );
        assert!(idx.contains("export * as ns from \"./lib/a.js\";"), "{idx}");
        assert!(idx.contains("export const note = \"./a.js\";"), "{idx}");
    }

    #[test]
    fn typescript_dissolve_rewrites_js_extension_importers() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/a.ts", "export const a = 1;\n");
        write_file(t.path(), "src/b.ts", "export const b = 2;\n");
        write_file(
            t.path(),
            "src/index.ts",
            "export * from \"./a.js\";\nexport { a } from './a';\n",
        );

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/a.ts",
            "src/b.ts",
        )
        .unwrap();
        assert!(plan.safe, "{:?}", plan.conflicts);
        apply_plan(t.path(), None, &plan).unwrap();

        let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
        assert!(idx.contains("export * from \"./b.js\";"), "{idx}");
        assert!(idx.contains("export { a } from './b';"), "{idx}");
    }

    #[test]
    fn typescript_rename_updates_js_extension_import_of_symbol() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/helper.ts",
            "export function formatId(id: string): string { return id; }\n",
        );
        write_file(
            t.path(),
            "src/app.ts",
            "import { formatId } from './helper.js';\nexport const run = (x: string): string => formatId(x);\n",
        );
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let rename = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Rename,
            "formatId",
            "normalizeId",
        )
        .unwrap();
        assert!(rename.safe, "{:?}", rename.conflicts);
        apply_plan(t.path(), Some(&db), &rename).unwrap();
        let app = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
        assert!(
            app.contains("import { normalizeId } from './helper.js';"),
            "{app}"
        );
        assert!(app.contains("=> normalizeId(x)"), "{app}");
    }

    #[test]
    fn typescript_move_and_dissolve_report_dynamic_imports_of_the_file() {
        for kind in [RefactorKind::Move, RefactorKind::Dissolve] {
            let t = tempfile::tempdir().unwrap();
            write_file(t.path(), "src/a.ts", "export const a = 1;\n");
            write_file(t.path(), "src/b.ts", "export const b = 2;\n");
            write_file(
                t.path(),
                "src/lazy.ts",
                "export const load = () => import(\"./a\");\nexport const cjs = () => require('./a.js');\nexport const other = () => import('./b');\n",
            );
            write_file(
                t.path(),
                "src/fine.ts",
                "export const ok = () => import(`./${name}`);\nexport const n = () => import('./c');\n",
            );
            let to = if kind == RefactorKind::Move {
                "src/lib/a.ts"
            } else {
                "src/b.ts"
            };
            let plan = plan_refactor(None, t.path(), kind, "src/a.ts", to).unwrap();
            assert!(!plan.safe, "{kind:?}: {:?}", plan.files);
            let dynamic: Vec<&RefactorConflict> = plan
                .conflicts
                .iter()
                .filter(|c| c.kind == "dynamic_import")
                .collect();
            assert_eq!(dynamic.len(), 2, "{kind:?}: {:?}", plan.conflicts);
            assert!(
                dynamic
                    .iter()
                    .all(|c| c.path.as_deref() == Some("src/lazy.ts"))
            );
            assert!(t.path().join("src/a.ts").is_file());
        }
    }

    #[test]
    fn typescript_move_rewrites_literal_dynamic_imports_in_the_moved_file() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/lib/x.ts", "export const x = 1;\n");
        write_file(
            t.path(),
            "src/lib/a.ts",
            "export const load = () => import(\"./x\");\nexport const cjs = () => require('./x.js');\nexport const note = \"./x\";\n",
        );
        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "src/lib/a.ts",
            "src/core/a.ts",
        )
        .unwrap();
        assert!(plan.safe, "{:?}", plan.conflicts);
        apply_plan(t.path(), None, &plan).unwrap();
        let moved = fs::read_to_string(t.path().join("src/core/a.ts")).unwrap();
        assert!(moved.contains("import(\"../lib/x\")"), "{moved}");
        assert!(moved.contains("require('../lib/x.js')"), "{moved}");
        assert!(moved.contains("note = \"./x\""), "{moved}");
    }

    #[test]
    fn typescript_move_reports_non_literal_dynamic_imports_in_the_moved_file() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/lib/a.ts",
            "export const a = (n: string) => import(`./${n}`);\nexport const b = (p: string) => require(p);\n",
        );
        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "src/lib/a.ts",
            "src/core/a.ts",
        )
        .unwrap();
        assert!(!plan.safe);
        let dynamic: Vec<&RefactorConflict> = plan
            .conflicts
            .iter()
            .filter(|c| c.kind == "dynamic_import")
            .collect();
        assert_eq!(dynamic.len(), 2, "{:?}", plan.conflicts);
        assert!(
            dynamic
                .iter()
                .all(|c| c.path.as_deref() == Some("src/lib/a.ts"))
        );
        assert!(t.path().join("src/lib/a.ts").is_file());

        // Staying in the same folder leaves the specifiers valid, so nothing is reported.
        let same_dir = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "src/lib/a.ts",
            "src/lib/b.ts",
        )
        .unwrap();
        assert!(same_dir.safe, "{:?}", same_dir.conflicts);
    }

    #[test]
    fn typescript_rename_updates_reexports_and_keeps_the_public_name() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "src/a.ts",
            "export function foo() { return 1; }\n",
        );
        write_file(
            t.path(),
            "src/barrel.ts",
            "export { foo } from \"./a\";\nexport * from \"./a\";\n",
        );
        write_file(
            t.path(),
            "src/aliased.ts",
            "export { foo as bar } from './a';\n",
        );
        let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "foo", "renamed").unwrap();
        assert!(plan.safe, "{:?}", plan.conflicts);
        apply_plan(t.path(), None, &plan).unwrap();
        let a = fs::read_to_string(t.path().join("src/a.ts")).unwrap();
        assert!(a.contains("function renamed()"), "{a}");
        let barrel = fs::read_to_string(t.path().join("src/barrel.ts")).unwrap();
        assert_eq!(
            barrel,
            "export { renamed as foo } from \"./a\";\nexport * from \"./a\";\n"
        );
        let aliased = fs::read_to_string(t.path().join("src/aliased.ts")).unwrap();
        assert_eq!(aliased, "export { renamed as bar } from './a';\n");
    }

    #[test]
    fn round_trip_json_preserves_plan() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/lib.rs", "pub fn alpha() -> u32 { 1 }\n");
        let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "alpha", "omega").unwrap();
        assert!(plan.safe);
        let json_val = plan.to_json();
        let parsed = RefactorPlan::from_json(&json_val).unwrap();
        assert_eq!(plan, parsed);
    }

    #[test]
    fn apply_plan_write_failure_leaves_original_file_intact() {
        let t = tempfile::tempdir().unwrap();
        let original = "pub fn alpha() -> u32 { 1 }\n";
        write_file(t.path(), "src/lib.rs", original);
        let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "alpha", "omega").unwrap();
        assert!(plan.safe);

        let mut hook = |step: &str| -> Result<()> {
            if step.starts_with("write:") {
                anyhow::bail!("injected write failure");
            }
            Ok(())
        };
        let err = apply_plan_inner(t.path(), None, &plan, Some(&mut hook)).unwrap_err();
        assert!(
            err.to_string().contains("injected write failure"),
            "{err:#}"
        );

        let on_disk = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
        assert_eq!(on_disk, original);
    }

    #[test]
    fn apply_plan_reindex_failure_reports_reindexed_false() {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/lib.rs", "pub fn alpha() -> u32 { 1 }\n");
        let bad_db = t.path().join("not-a-sqlite-db.db");
        fs::write(&bad_db, b"corrupt database header").unwrap();
        let mut perms = fs::metadata(&bad_db).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&bad_db, perms).unwrap();

        let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "alpha", "omega").unwrap();
        assert!(plan.safe);

        let report = apply_plan(t.path(), Some(&bad_db), &plan).unwrap();
        assert!(report.ok);
        assert!(!report.reindexed);
        assert_eq!(report.applied_files, 1);

        let on_disk = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
        assert!(on_disk.contains("pub fn omega()"), "{on_disk}");
    }
}
