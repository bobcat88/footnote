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
use crate::ts::{
    JsAliasResolution, JsImportKind, TsConfigMap, dir_of, load_tsconfigs_with_guard,
    normalize_repo_path, resolve_js_import, rewrite_js_alias_specifier, strip_js_ext,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub start_byte: usize,
    pub end_byte: usize,
    pub line: usize,
    pub old_text: String,
    pub new_text: String,
}

/// Planned change and live SHA-256 precondition for one repo-relative file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePlan {
    pub path: String,
    pub sha256: String,
    pub action: FileAction,
    pub edits: Vec<TextEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

impl FilePlan {
    fn validate(&self) -> Result<()> {
        let normalized = normalize_rel_path(&self.path)
            .map_err(|r| anyhow::anyhow!("invalid file path {:?}: {}", self.path, r.message()))?;
        ensure!(
            normalized == self.path,
            "file plan path {:?} is not normalized (expected {:?})",
            self.path,
            normalized
        );
        validate_non_overlapping_edits(&self.path, &self.edits)?;
        match self.action {
            FileAction::Create => {
                ensure!(
                    self.content.is_some(),
                    "create plan for `{}` requires `content`",
                    self.path
                );
                ensure!(
                    self.edits.is_empty(),
                    "create plan for `{}` must not include `edits`",
                    self.path
                );
            }
            FileAction::Edit => {
                ensure!(
                    !self.sha256.is_empty(),
                    "edit plan for `{}` requires non-empty `sha256`",
                    self.path
                );
                ensure!(
                    self.content.is_none(),
                    "edit plan for `{}` must not include `content`",
                    self.path
                );
            }
            FileAction::Delete => {
                ensure!(
                    !self.sha256.is_empty(),
                    "delete plan for `{}` requires non-empty `sha256`",
                    self.path
                );
                ensure!(
                    self.edits.is_empty(),
                    "delete plan for `{}` must not include `edits`",
                    self.path
                );
                ensure!(
                    self.content.is_none(),
                    "delete plan for `{}` must not include `content`",
                    self.path
                );
            }
        }
        Ok(())
    }
}

/// Diagnostic explaining why a refactor plan is unsafe or blocked.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RefactorConflict {
    pub kind: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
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
}

/// Complete deterministic workspace refactor plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Validate version, file paths, non-overlapping edits, and file-action invariants.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == REFACTOR_PLAN_VERSION,
            "unsupported refactor plan version {} (expected {REFACTOR_PLAN_VERSION})",
            self.version
        );
        for file in &self.files {
            file.validate()?;
        }
        Ok(())
    }

    /// Deserialize and structurally validate a [`RefactorPlan`] from JSON.
    pub fn from_json(v: &Value) -> Result<Self> {
        let mut plan: Self =
            serde_json::from_value(v.clone()).context("invalid refactor plan JSON")?;
        for file in &mut plan.files {
            file.path = normalize_rel_path(&file.path).map_err(|r| {
                anyhow::anyhow!("invalid file path {:?}: {}", file.path, r.message())
            })?;
        }
        plan.validate()?;
        Ok(plan)
    }
}

/// Execution summary returned by [`apply_plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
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
pub(crate) use cycle::{find_cycle_from, import_edges};
mod decls;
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
use imports::{PyModuleResolution, PyWorkspaceCtx, js_import_sources, strip_quotes};
use rename::{
    ImportBinding, ImportMatchCtx, collect_file_declarations, collect_rust_use_def_refs,
    plan_rename,
};
use rust_mod::{
    RustCrate, RustModPath, discover_rust_crates, flatten_rust_path_nodes, resolve_rust_segs,
    resolved_matches_mod, rust_crate_for_file, rust_module_path,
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

    #[test]
    fn refactor_plan_json_preserves_null_conflict_fields_and_omits_none_content() {
        let plan = RefactorPlan {
            version: REFACTOR_PLAN_VERSION,
            kind: RefactorKind::Move,
            root: "/repo".into(),
            target: "src/a.rs".into(),
            to: "src/b.rs".into(),
            safe: false,
            conflicts: vec![RefactorConflict::new("blocked", "cannot move")],
            files: vec![
                FilePlan {
                    path: "src/a.rs".into(),
                    sha256: "abc".into(),
                    action: FileAction::Delete,
                    edits: vec![],
                    content: None,
                },
                FilePlan {
                    path: "src/b.rs".into(),
                    sha256: String::new(),
                    action: FileAction::Create,
                    edits: vec![],
                    content: Some("pub fn x() {}\n".into()),
                },
            ],
            summary: "blocked".into(),
        };
        let val = plan.to_json();
        let conflict = val["conflicts"][0].as_object().unwrap();
        assert_eq!(conflict.get("path"), Some(&Value::Null));
        assert_eq!(conflict.get("line"), Some(&Value::Null));
        let del = val["files"][0].as_object().unwrap();
        assert!(!del.contains_key("content"));
        let cre = val["files"][1].as_object().unwrap();
        assert_eq!(cre["content"], Value::String("pub fn x() {}\n".into()));
        let roundtrip = RefactorPlan::from_json(&val).unwrap();
        assert_eq!(roundtrip, plan);
    }
}
