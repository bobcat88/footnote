//! Symbol rename planner: target resolution, visibility checks, and edit orchestration.

mod ast_info;
mod imports;
mod scopes;
mod walk;

pub(super) use imports::{ImportBinding, ImportMatchCtx, collect_rust_use_def_refs};
pub(super) use scopes::collect_file_declarations;

use self::ast_info::{
    DefAstInfo, ancestor_class_name, ancestor_python_class, find_def_ident_node,
    inspect_definition_ast,
};
use self::imports::{RenameFileCtx, collect_rename_edits_in_file};
use super::graph::{
    CachedFile, PlanFileCache, read_live_file_with_guard, validate_repo_path_with_guard,
};
use super::{
    BTreeSet, CodeLang, DefEntry, FileAction, FilePlan, GraphData, HashMap, HashSet, LiveFile,
    PyWorkspaceCtx, REFACTOR_PLAN_VERSION, RefactorConflict, RefactorKind, RefactorPlan, Result,
    Tree, TsConfigMap, blocked_plan, discover_rust_crates, load_tsconfigs_with_guard, node_text,
    normalize_rel_path, parse_symbol_query, rust_module_path, sort_dedup_conflicts,
    validate_identifier, validate_non_overlapping_edits,
};
use std::path::Path;
use std::rc::Rc;

struct ResolvedRenameTarget {
    def: DefEntry,
    def_lang: CodeLang,
    def_file: Rc<CachedFile>,
    def_info: DefAstInfo,
    overload_lines: BTreeSet<usize>,
}

pub(super) fn plan_rename(
    root: &Path,
    root_str: &str,
    canon_root: &Path,
    graph: &GraphData,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let trimmed_to = to.trim();
    let mut conflicts = Vec::new();
    let guard = crate::read::GuardCtx::new(root);
    let mut plan_cache = PlanFileCache::default();

    // Stage 1: Resolve target symbol and validate replacement identifier & live definition file.
    let Some(resolved) = resolve_rename_target(
        root,
        canon_root,
        &guard,
        &mut plan_cache,
        graph,
        target,
        trimmed_to,
        &mut conflicts,
    )?
    else {
        return Ok(blocked_plan(
            RefactorKind::Rename,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    };

    // Stage 2: Scan candidate files and collect per-file rename edits.
    let (mut file_plans, cross_file_ref_count) = collect_rename_file_plans(
        root,
        canon_root,
        &guard,
        &mut plan_cache,
        graph,
        &resolved,
        trimmed_to,
        &mut conflicts,
    )?;

    // Stage 3: Check visibility boundaries and finalize deterministic plan.
    check_rename_visibility_boundaries(
        &resolved.def,
        resolved.def_lang,
        trimmed_to,
        cross_file_ref_count,
        &file_plans,
        &mut conflicts,
    );

    file_plans.sort_by(|a, b| a.path.cmp(&b.path));
    sort_dedup_conflicts(&mut conflicts);

    let safe = conflicts.is_empty();
    let total_edits: usize = file_plans.iter().map(|f| f.edits.len()).sum();
    let summary = if safe {
        format!(
            "rename `{}` -> `{trimmed_to}` across {} file(s) ({total_edits} edit(s))",
            resolved.def.name,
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

#[allow(clippy::too_many_arguments)]
fn resolve_rename_target(
    root: &Path,
    canon_root: &Path,
    guard: &crate::read::GuardCtx<'_>,
    plan_cache: &mut PlanFileCache,
    graph: &GraphData,
    target: &str,
    trimmed_to: &str,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<Option<ResolvedRenameTarget>> {
    let trimmed_target = target.trim();
    if trimmed_target.is_empty() {
        conflicts.push(RefactorConflict::new(
            "invalid_identifier",
            "target symbol cannot be empty",
        ));
        return Ok(None);
    }

    let (sym_name, qualifier, file_filter) = match parse_symbol_query(trimmed_target) {
        crate::read::ReadTarget::Symbol {
            name,
            qualifier,
            file_filter,
        } => (name, qualifier, file_filter),
        _ => {
            conflicts.push(RefactorConflict::new(
                "invalid_identifier",
                format!(
                    "`{trimmed_target}` is a path/slice; pass a symbol name (e.g. `helper` or `src/a.rs::helper`)"
                ),
            ));
            return Ok(None);
        }
    };

    // Match definitions in the code graph (prefer non-module items unless only module matches exist).
    let named = graph.defs_named(&sym_name)?;
    let matching = find_matching_defs(
        &named,
        &sym_name,
        qualifier.as_deref(),
        file_filter.as_deref(),
    );
    if matching.is_empty() {
        conflicts.push(RefactorConflict::new(
            "symbol_not_found",
            format!("symbol `{trimmed_target}` was not found in the workspace code graph"),
        ));
        return Ok(None);
    }

    let (def, overload_lines) = if matching.len() > 1 {
        if let Some(ov) = resolve_overload_group(root, canon_root, guard, plan_cache, &matching)? {
            ov
        } else {
            let locs: Vec<String> = matching
                .iter()
                .map(|d| format!("{}:{}", d.path, d.line))
                .collect();
            conflicts.push(RefactorConflict::new(
                "ambiguous_symbol",
                format!(
                    "multiple definitions match `{trimmed_target}` ({}); qualify with `file::{sym_name}` or `Owner::{sym_name}`",
                    locs.join(", ")
                ),
            ));
            return Ok(None);
        }
    } else {
        (matching[0].clone(), BTreeSet::new())
    };
    let Some(def_lang) = CodeLang::from_path(&def.path) else {
        conflicts.push(RefactorConflict::at(
            "unsupported_language",
            &def.path,
            Some(def.line),
            format!("unsupported language for `{}`", def.path),
        ));
        return Ok(None);
    };

    if trimmed_to == def.name {
        conflicts.push(RefactorConflict::at(
            "invalid_identifier",
            &def.path,
            Some(def.line),
            format!("new name `{trimmed_to}` matches existing symbol name"),
        ));
        return Ok(None);
    }
    if let Err(msg) = validate_identifier(def_lang, trimmed_to) {
        conflicts.push(RefactorConflict::at(
            "invalid_identifier",
            &def.path,
            Some(def.line),
            format!("invalid replacement identifier `{trimmed_to}`: {msg}"),
        ));
        return Ok(None);
    }

    if let Err(c) = validate_repo_path_with_guard(guard, root, canon_root, &def.path, true) {
        conflicts.push(c);
        return Ok(None);
    }
    let def_file = match plan_cache.load(guard, &def.path, def_lang) {
        Ok(file) => file,
        Err(c) => {
            conflicts.push(c);
            return Ok(None);
        }
    };

    // Inspect definition AST node to determine whether it is a member and its export/visibility state.
    let def_info = inspect_definition_ast(
        def_lang,
        def_file.tree()?.root_node(),
        def_file.live.bytes(),
        &def,
    );

    Ok(Some(ResolvedRenameTarget {
        def,
        def_lang,
        def_file,
        def_info,
        overload_lines,
    }))
}

pub(super) fn resolve_overload_group(
    root: &Path,
    canon_root: &Path,
    guard: &crate::read::GuardCtx<'_>,
    plan_cache: &mut PlanFileCache,
    matching: &[DefEntry],
) -> Result<Option<(DefEntry, BTreeSet<usize>)>> {
    let first_path = &matching[0].path;
    if !matching.iter().all(|d| d.path == *first_path) {
        return Ok(None);
    }
    let Some(lang) = CodeLang::from_path(first_path) else {
        return Ok(None);
    };
    if !matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Python) {
        return Ok(None);
    }
    if validate_repo_path_with_guard(guard, root, canon_root, first_path, true).is_err() {
        return Ok(None);
    }
    let Ok(file) = plan_cache.load(guard, first_path, lang) else {
        return Ok(None);
    };
    let tree = file.tree()?;
    let bytes = file.live.bytes();

    let mut impl_def: Option<DefEntry> = None;
    let mut overload_count = 0usize;
    let mut lines = BTreeSet::new();
    let mut owners: HashSet<Option<String>> = HashSet::new();

    for d in matching {
        let Some(id_node) =
            find_def_ident_node(tree.root_node(), bytes, &d.name, d.line, d.end_line)
        else {
            return Ok(None);
        };
        let Some(decl) = id_node.parent() else {
            return Ok(None);
        };
        match lang {
            CodeLang::Ts | CodeLang::Tsx => {
                owners.insert(ancestor_class_name(decl, bytes));
                if matches!(
                    decl.kind(),
                    "function_signature" | "method_signature" | "abstract_method_signature"
                ) {
                    overload_count += 1;
                    lines.insert(d.line);
                } else if matches!(decl.kind(), "function_declaration" | "method_definition") {
                    impl_def = Some(d.clone());
                    lines.insert(d.line);
                } else {
                    return Ok(None);
                }
            }
            CodeLang::Python => {
                owners.insert(ancestor_python_class(decl, bytes));
                if decl.kind() != "function_definition" {
                    return Ok(None);
                }
                let is_overload = decl.parent().is_some_and(|p| {
                    p.kind() == "decorated_definition"
                        && p.children(&mut p.walk()).any(|c| {
                            c.kind() == "decorator"
                                && node_text(c, bytes)
                                    .trim_start_matches('@')
                                    .split('(')
                                    .next()
                                    .is_some_and(|name| {
                                        name.trim() == "overload"
                                            || name.trim().ends_with(".overload")
                                    })
                        })
                });
                if is_overload {
                    overload_count += 1;
                } else {
                    impl_def = Some(d.clone());
                }
                lines.insert(d.line);
            }
            _ => return Ok(None),
        }
    }

    if owners.len() > 1 || overload_count == 0 {
        return Ok(None);
    }
    let chosen = impl_def.unwrap_or_else(|| matching[matching.len() - 1].clone());
    Ok(Some((chosen, lines)))
}

#[allow(clippy::too_many_arguments)]
fn collect_rename_file_plans(
    root: &Path,
    canon_root: &Path,
    guard: &crate::read::GuardCtx<'_>,
    plan_cache: &mut PlanFileCache,
    graph: &GraphData,
    resolved: &ResolvedRenameTarget,
    trimmed_to: &str,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<(Vec<FilePlan>, usize)> {
    let def = &resolved.def;
    let crates = discover_rust_crates(root, &graph.files);
    let def_mod = rust_module_path(&crates, &def.path);
    let tsconfigs = if matches!(
        resolved.def_lang,
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js
    ) {
        load_tsconfigs_with_guard(guard, &graph.files)
    } else {
        TsConfigMap::default()
    };
    let js_files: HashSet<&str> = graph.files.iter().map(String::as_str).collect();
    let py_ctx = if resolved.def_lang == CodeLang::Python {
        PyWorkspaceCtx::with_extra(&graph.files, &def.path)
    } else {
        PyWorkspaceCtx::default()
    };

    // Collect DB reference lines per file for this symbol_id.
    let mut ref_lines_by_file: HashMap<String, BTreeSet<usize>> = HashMap::new();
    for r in graph.refs_to(&[def.id])? {
        ref_lines_by_file.entry(r.path).or_default().insert(r.line);
    }

    let mut cross_file_ref_count = ref_lines_by_file.keys().filter(|p| *p != &def.path).count();

    // Check candidate files in the same language family.
    let mut candidate_files: BTreeSet<String> = BTreeSet::new();
    candidate_files.insert(def.path.clone());
    for p in ref_lines_by_file.keys() {
        candidate_files.insert(p.clone());
    }
    if resolved.def_info.is_pub
        || resolved.def_lang != CodeLang::Rust
        || !resolved.def_info.is_member
    {
        for p in &graph.files {
            if let Some(l) = CodeLang::from_path(p)
                && l.same_family(resolved.def_lang)
            {
                candidate_files.insert(p.clone());
            }
        }
    }

    let mut file_plans: Vec<FilePlan> = Vec::new();
    for path in candidate_files {
        let Some(lang) = CodeLang::from_path(&path) else {
            continue;
        };
        if !lang.same_family(resolved.def_lang) {
            continue;
        }

        let mut owned_live_tree: Option<(LiveFile, Tree)> = None;
        let (live, tree) = if path == def.path {
            (&*resolved.def_file.live, resolved.def_file.tree()?)
        } else {
            if let Err(c) = validate_repo_path_with_guard(guard, root, canon_root, &path, true) {
                if ref_lines_by_file.contains_key(&path) {
                    conflicts.push(c);
                }
                continue;
            }
            let lf = match read_live_file_with_guard(guard, &path) {
                Ok(lf) => lf,
                Err(c) => {
                    if ref_lines_by_file.contains_key(&path) {
                        conflicts.push(c);
                    }
                    continue;
                }
            };
            // Quick prefilter: if file has no occurrences of old symbol text, skip tree-sitter parse.
            if !lf.guarded.text.contains(&def.name) && !ref_lines_by_file.contains_key(&path) {
                continue;
            }
            let parsed = plan_cache.parse_text(lang, &lf.guarded.rel_path, &lf.guarded.text)?;
            let (lf_ref, tree_ref) = owned_live_tree.insert((lf, parsed));
            (&*lf_ref, &*tree_ref)
        };

        let db_lines = ref_lines_by_file.get(&path);
        let edits = collect_rename_edits_in_file(
            &RenameFileCtx {
                path: &path,
                lang,
                bytes: live.bytes(),
                def,
                def_info: &resolved.def_info,
                def_mod: def_mod.as_ref(),
                crates: &crates,
                tsconfigs: &tsconfigs,
                js_files: &js_files,
                py_ctx: &py_ctx,
                new_name: trimmed_to,
                db_lines,
                overload_lines: &resolved.overload_lines,
            },
            tree,
            conflicts,
        );

        if !edits.is_empty() {
            if path != def.path {
                cross_file_ref_count += 1;
            }
            validate_non_overlapping_edits(&path, &edits)?;
            file_plans.push(FilePlan {
                path,
                sha256: live.guarded.sha256.clone(),
                action: FileAction::Edit,
                edits,
                content: None,
            });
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

    if resolved.def_info.is_member {
        flag_unlinked_member_calls(graph, resolved, &file_plans, conflicts)?;
    }

    Ok((file_plans, cross_file_ref_count))
}

/// A member call on a receiver the indexer could not type is recorded in `unresolved_calls`, so no ref or
/// `self.`/`this.` rule renames it. Each such call site not already edited blocks the plan.
fn flag_unlinked_member_calls(
    graph: &GraphData,
    resolved: &ResolvedRenameTarget,
    file_plans: &[FilePlan],
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<()> {
    let name = &resolved.def.name;
    for (path, line) in graph.unresolved_named(name)? {
        if !CodeLang::from_path(&path).is_some_and(|l| l.same_family(resolved.def_lang)) {
            continue;
        }
        let renamed = file_plans
            .iter()
            .any(|f| f.path == path && f.edits.iter().any(|e| e.line == line));
        if !renamed {
            conflicts.push(RefactorConflict::at(
                "unlinked_member_call",
                &path,
                Some(line),
                format!(
                    "call to `{name}` at {path}:{line} has an untyped receiver and was not linked to `{}`; \
                     it would be left unrenamed",
                    resolved.def.path
                ),
            ));
        }
    }
    Ok(())
}

pub(super) fn check_rename_visibility_boundaries(
    def: &DefEntry,
    def_lang: CodeLang,
    trimmed_to: &str,
    cross_file_ref_count: usize,
    file_plans: &[FilePlan],
    conflicts: &mut Vec<RefactorConflict>,
) {
    if cross_file_ref_count == 0 {
        return;
    }
    if def_lang == CodeLang::Python && !def.name.starts_with('_') && trimmed_to.starts_with('_') {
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
        && cross_package_refs(&def.path, file_plans)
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

pub(super) fn cross_package_refs(def_path: &str, plans: &[FilePlan]) -> bool {
    let def_dir = def_path.rsplit_once('/').map_or("", |(d, _)| d);
    plans
        .iter()
        .any(|p| p.path != def_path && p.path.rsplit_once('/').map_or("", |(d, _)| d) != def_dir)
}

pub(super) fn find_matching_defs(
    defs: &[DefEntry],
    name: &str,
    qualifier: Option<&str>,
    file_filter: Option<&str>,
) -> Vec<DefEntry> {
    let mut non_mod: Vec<DefEntry> = Vec::new();
    let mut mods: Vec<DefEntry> = Vec::new();
    let mut seen: HashSet<(String, usize, String)> = HashSet::new();

    for d in defs {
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

pub(super) fn def_matches_qualifier(d: &DefEntry, qualifier: &str) -> bool {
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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod unreadable_ref_tests {
    use crate::refactor::tests::write_file;
    use crate::refactor::{RefactorKind, plan_refactor};

    #[test]
    fn rename_reports_conflict_when_referencing_file_fails_live_read() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(t.path(), "src/lib.rs", "pub mod a;\npub mod b;\n");
        write_file(t.path(), "src/a.rs", "pub fn target_fn() {}\n");
        write_file(
            t.path(),
            "src/b.rs",
            "pub fn caller() { crate::a::target_fn(); }\n",
        );
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();
        // Make referencing file unreadable as text while keeping it a valid regular path.
        std::fs::write(t.path().join("src/b.rs"), b"\xff\xfe\x00binary").unwrap();

        let plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Rename,
            "target_fn",
            "renamed_fn",
        )
        .unwrap();
        assert!(!plan.safe, "plan must not be safe: {:?}", plan.conflicts);
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.path.as_deref() == Some("src/b.rs")),
            "expected conflict for unreadable referencing file src/b.rs: {:?}",
            plan.conflicts
        );
    }
}
