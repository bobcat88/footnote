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

mod apply;
pub use apply::apply_plan;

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
            edit.start_byte <= edit.end_byte,
            "inverted edit span ({}..{}) in `{path}` at index {idx}",
            edit.start_byte,
            edit.end_byte
        );
        ensure!(
            edit.start_byte >= prev_end,
            "overlapping or unsorted edits in `{path}` at index {idx}"
        );
        prev_end = edit.end_byte;
    }
    Ok(())
}

mod cycle;
mod graph;
mod imports;
mod rename;
mod rust_mod;
#[cfg(test)]
mod tests;
mod transfer;

use graph::{
    CodeLang, DefEntry, GraphData, LiveFile, ParseDepthExceeded, ParseFailure, PlanFileCache,
    blocked_plan, check_root, load_graph, parse_tree, read_live_file, sort_dedup_conflicts,
    validate_identifier, validate_repo_path,
};
use imports::{js_import_sources, python_module_name, resolve_python_from_in_files, strip_quotes};
use rename::{
    ImportBinding, ImportMatchCtx, collect_file_declarations, collect_rust_use_def_refs,
    is_top_decl_kind, plan_rename,
};
use rust_mod::{
    RustCrate, RustModPath, discover_rust_crates, extend_rust_path_segs, flatten_rust_path_nodes,
    resolve_rust_segs, resolved_matches_mod, rust_crate_for_file, rust_module_path,
};
use transfer::{plan_dissolve, plan_move};

/// Compute a 100% read-only workspace refactor plan (`rename`, `move`, or `dissolve`).
pub fn plan_refactor(
    db: Option<&Path>,
    root: &Path,
    kind: RefactorKind,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let (root_str, canon_root) = check_root(root)?;
    let mut pre_conflicts = Vec::new();
    match kind {
        RefactorKind::Move | RefactorKind::Dissolve => {
            if let Err(c) = validate_repo_path(root, &canon_root, target, true) {
                pre_conflicts.push(c);
            }
            if let Err(c) =
                validate_repo_path(root, &canon_root, to, kind == RefactorKind::Dissolve)
            {
                pre_conflicts.push(c);
            }
        }
        RefactorKind::Rename => {
            if let crate::read::ReadTarget::Symbol {
                file_filter: Some(filter),
                ..
            } = parse_symbol_query(target)
                && let Err(c) = validate_repo_path(root, &canon_root, &filter, true)
            {
                pre_conflicts.push(c);
            }
        }
    }
    if !pre_conflicts.is_empty() {
        sort_dedup_conflicts(&mut pre_conflicts);
        return Ok(blocked_plan(kind, root_str, target, to, pre_conflicts));
    }

    let plan = (|| -> Result<RefactorPlan> {
        let graph = load_graph(db, root)?;
        match kind {
            RefactorKind::Rename => plan_rename(root, &root_str, &canon_root, &graph, target, to),
            RefactorKind::Move => plan_move(root, &root_str, &canon_root, &graph, target, to),
            RefactorKind::Dissolve => {
                plan_dissolve(root, &root_str, &canon_root, &graph, target, to)
            }
        }
    })();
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

fn node_text<'a>(node: Node<'_>, bytes: &'a [u8]) -> &'a str {
    node.utf8_text(bytes).unwrap_or("")
}

/// Depth-first pre-order AST traversal; `visit` returns `true` to descend into children.
pub(super) fn walk_ast<'a>(root: Node<'a>, mut visit: impl FnMut(Node<'a>) -> bool) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if !visit(node) {
            continue;
        }
        let mut cur = node.walk();
        for ch in node.children(&mut cur) {
            stack.push(ch);
        }
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn plan_refactor_validates_inputs_before_ts_index_and_enforces_ast_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let deep = format!(
            "fn deep() {{ let x = {}1{}; }}",
            "(".repeat(600),
            ")".repeat(600)
        );
        std::fs::write(root.join("src/deep.rs"), deep).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn foo() {}\n").unwrap();

        // Invalid path must be rejected before ts::index runs on `src/deep.rs`.
        let bad_move =
            plan_refactor(None, root, RefactorKind::Move, "../outside.rs", "src/b.rs").unwrap();
        assert!(!bad_move.safe, "expected blocked plan: {bad_move:?}");
        assert!(
            !bad_move.conflicts.is_empty()
                && bad_move
                    .conflicts
                    .iter()
                    .all(|c| c.kind != "parse_depth_exceeded"),
            "expected path validation conflict before AST depth check: {:?}",
            bad_move.conflicts
        );

        // Valid input on unindexed workspace with deep AST must return parse_depth_exceeded.
        let deep_rename = plan_refactor(None, root, RefactorKind::Rename, "foo", "bar").unwrap();
        assert!(
            deep_rename
                .conflicts
                .iter()
                .any(|c| c.kind == "parse_depth_exceeded"),
            "expected parse_depth_exceeded: {:?}",
            deep_rename.conflicts
        );
    }
}
