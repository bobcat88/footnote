use super::graph::{PlanFileCache, read_live_file_with_guard, validate_repo_path_with_guard};
use super::{
    BTreeSet, CodeLang, DefEntry, FileAction, FilePlan, GraphData, HashMap, HashSet, LiveFile,
    Node, REFACTOR_PLAN_VERSION, RefactorConflict, RefactorKind, RefactorPlan, Result, RustCrate,
    RustModPath, TextEdit, Tree, blocked_plan, discover_rust_crates, extend_rust_path_segs,
    flatten_rust_path_nodes, js_import_sources, node_text, normalize_rel_path, parse_symbol_query,
    python_module_name, resolve_python_from_in_files, resolve_relative_js_import,
    resolve_rust_segs, resolved_matches_mod, rust_crate_for_file, rust_module_path,
    sort_dedup_conflicts, strip_quotes, validate_identifier, validate_non_overlapping_edits,
    walk_ast,
};
use std::path::Path;

// ---------------------------------------------------------------------------
// Rename planner
// ---------------------------------------------------------------------------

pub(super) struct ResolvedRenameTarget {
    pub(super) def: DefEntry,
    pub(super) def_lang: CodeLang,
    pub(super) def_live: LiveFile,
    pub(super) def_tree: Tree,
    pub(super) def_info: DefAstInfo,
    pub(super) overload_lines: BTreeSet<usize>,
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
pub(super) fn resolve_rename_target(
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
    let matching = find_matching_defs(
        graph,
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
    let def_live = match read_live_file_with_guard(guard, &def.path) {
        Ok(lf) => lf,
        Err(c) => {
            conflicts.push(c);
            return Ok(None);
        }
    };
    let def_tree =
        plan_cache.parse_text(def_lang, &def_live.guarded.rel_path, &def_live.guarded.text)?;

    // Inspect definition AST node to determine whether it is a member and its export/visibility state.
    let def_info = inspect_definition_ast(def_lang, def_tree.root_node(), def_live.bytes(), &def);

    Ok(Some(ResolvedRenameTarget {
        def,
        def_lang,
        def_live,
        def_tree,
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
    let Ok(live) = read_live_file_with_guard(guard, first_path) else {
        return Ok(None);
    };
    let tree = plan_cache.parse_text(lang, &live.guarded.rel_path, &live.guarded.text)?;
    let bytes = live.bytes();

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
pub(super) fn collect_rename_file_plans(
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

    // Collect DB reference lines per file for this symbol_id.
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
            (&resolved.def_live, &resolved.def_tree)
        } else {
            if let Err(c) = validate_repo_path_with_guard(guard, root, canon_root, &path, true) {
                if ref_lines_by_file.contains_key(&path) {
                    conflicts.push(c);
                }
                continue;
            }
            let Ok(lf) = read_live_file_with_guard(guard, &path) else {
                continue;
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

    Ok((file_plans, cross_file_ref_count))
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

#[derive(Debug, Clone)]
pub(super) struct DefAstInfo {
    pub(super) is_member: bool,
    pub(super) owner: Option<String>,
    pub(super) is_pub: bool,
    pub(super) is_pub_super: bool,
}

pub(super) fn inspect_definition_ast(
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
            CodeLang::Go => {
                info.is_pub = def.name.starts_with(|c: char| c.is_ascii_uppercase());
                if decl.kind() == "method_declaration" {
                    info.is_member = true;
                }
            }
            CodeLang::Java => {}
        }
    }
    info
}

pub(super) fn is_inside_trait_or_impl_pub(decl: Node<'_>) -> bool {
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

pub(super) fn ancestor_rust_owner(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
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

pub(super) fn is_js_exported(node: Node<'_>) -> bool {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if matches!(n.kind(), "export_statement" | "export_specifier") {
            return true;
        }
        cur = n.parent();
    }
    false
}

pub(super) fn ancestor_class_name(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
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

pub(super) fn ancestor_python_class(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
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

pub(super) fn find_def_ident_node<'a>(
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

pub(super) fn is_ident_node(kind: &str) -> bool {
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

pub(super) fn is_comment_or_string(kind: &str) -> bool {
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

pub(super) fn is_decl_identifier(node: Node<'_>) -> bool {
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

pub(super) struct RenameFileCtx<'a> {
    pub(super) path: &'a str,
    pub(super) lang: CodeLang,
    pub(super) bytes: &'a [u8],
    pub(super) def: &'a DefEntry,
    pub(super) def_info: &'a DefAstInfo,
    pub(super) def_mod: Option<&'a RustModPath>,
    pub(super) crates: &'a [RustCrate],
    pub(super) new_name: &'a str,
    pub(super) db_lines: Option<&'a BTreeSet<usize>>,
    pub(super) overload_lines: &'a BTreeSet<usize>,
}

pub(super) struct RenameWalkCtx<'a> {
    pub(super) file: &'a RenameFileCtx<'a>,
    pub(super) file_mod: Option<&'a RustModPath>,
    pub(super) is_def_file: bool,
    pub(super) bare_bound: bool,
    pub(super) imp_binding: &'a ImportBinding,
}

#[derive(Default)]
pub(super) struct RenameWalkState {
    pub(super) shadow_stack: Vec<HashSet<String>>,
    pub(super) visited: HashSet<(usize, usize)>,
    pub(super) out_edits: Vec<(usize, usize, usize, String)>,
}

pub(super) struct ImportMatchCtx<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) def_mod: Option<&'a RustModPath>,
    pub(super) def_name: &'a str,
    pub(super) file_mod: Option<&'a RustModPath>,
    pub(super) importer_crate: Option<&'a RustCrate>,
}

pub(super) fn collect_rename_edits_in_file(
    ctx: &RenameFileCtx<'_>,
    tree: &Tree,
    conflicts: &mut Vec<RefactorConflict>,
) -> Vec<TextEdit> {
    let path = ctx.path;
    let lang = ctx.lang;
    let bytes = ctx.bytes;
    let def = ctx.def;
    let def_info = ctx.def_info;
    let new_name = ctx.new_name;
    let is_def_file = path == def.path;
    let file_mod = rust_module_path(ctx.crates, path);

    // Inspect imports in this file to see if `def.name` (or its module) is bound here.
    let imp_binding = analyze_file_import_of_def(
        lang,
        tree.root_node(),
        path,
        &def.path,
        &ImportMatchCtx {
            bytes,
            def_mod: ctx.def_mod,
            def_name: &def.name,
            file_mod: file_mod.as_ref(),
            importer_crate: rust_crate_for_file(ctx.crates, path),
        },
    );

    // Decide if bare unshadowed occurrences of `def.name` belong to this symbol in this file.
    let bare_bound = is_def_file || imp_binding.unaliased_import || imp_binding.glob_import;

    // Collect declaration names in top/container scopes to detect collisions with `new_name`.
    let scope_colls =
        collect_file_declarations(lang, tree.root_node(), bytes, def_info.owner.as_deref());

    let mut state = RenameWalkState::default();

    // 1. Add import specifier rewrites (covers both unaliased & `as alias` imports).
    for (sb, eb, line) in &imp_binding.import_ident_spans {
        if state.visited.insert((*sb, *eb)) {
            state
                .out_edits
                .push((*sb, *eb, *line, new_name.to_string()));
        }
    }

    for (sb, eb, line) in &imp_binding.reexport_unaliased_spans {
        if state.visited.insert((*sb, *eb)) {
            state
                .out_edits
                .push((*sb, *eb, *line, format!("{new_name} as {}", def.name)));
        }
    }

    // 2. Walk AST to find identifier occurrences + check lexical shadowing.
    let walk_ctx = RenameWalkCtx {
        file: ctx,
        file_mod: file_mod.as_ref(),
        is_def_file,
        bare_bound,
        imp_binding: &imp_binding,
    };
    walk_rename_ast(&walk_ctx, tree.root_node(), &mut state, conflicts);

    // 3. Check for collisions if this file actually contains edits or is the definition file.
    if is_def_file || !state.out_edits.is_empty() {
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

    let mut edits: Vec<TextEdit> = state
        .out_edits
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
pub(super) struct ImportBinding {
    /// True if `def.name` is imported into scope without an alias (`use crate::foo::bar;`).
    pub(super) unaliased_import: bool,
    /// True if `def`'s module is glob-imported (`use crate::foo::*;`).
    pub(super) glob_import: bool,
    /// Imported module local qualifiers pointing to `def`'s module (`use crate::foo;` -> `foo`).
    pub(super) module_aliases: HashSet<String>,
    /// Exact byte spans of `<def.name>` tokens inside import statements to rename.
    pub(super) import_ident_spans: Vec<(usize, usize, usize)>,
    /// Spans of `<def.name>` in an unaliased re-export (`export { foo } from "./a"`); renamed to `<new> as <def.name>`.
    pub(super) reexport_unaliased_spans: Vec<(usize, usize, usize)>,
}

pub(super) fn analyze_file_import_of_def(
    lang: CodeLang,
    root: Node<'_>,
    importer_path: &str,
    def_path: &str,
    ctx: &ImportMatchCtx<'_>,
) -> ImportBinding {
    let mut binding = ImportBinding::default();
    let bytes = ctx.bytes;
    let def_name = ctx.def_name;
    match lang {
        CodeLang::Rust => {
            if ctx.def_mod.is_none() {
                return binding;
            }
            walk_ast(root, |node| {
                if node.kind() == "use_declaration" {
                    if let Some(arg) = node.child_by_field_name("argument") {
                        collect_rust_use_def_refs(arg, &[], ctx, &mut binding);
                    }
                    return false;
                }
                true
            });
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
            walk_ast(root, |node| match node.kind() {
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
                    false
                }
                "import_from_statement" => {
                    if let Some(mod_node) = node.child_by_field_name("module_name")
                        && resolve_python_from_in_files(
                            importer_dir,
                            node_text(mod_node, bytes),
                            |c| c == def_path,
                        )
                        .as_deref()
                            == Some(def_path)
                    {
                        inspect_python_from_names(node, bytes, def_name, &mut binding);
                    }
                    false
                }
                _ => true,
            });
        }
        CodeLang::Go => {
            let imp_dir = importer_path.rsplit_once('/').map_or("", |(d, _)| d);
            let def_dir = def_path.rsplit_once('/').map_or("", |(d, _)| d);
            if imp_dir == def_dir {
                // Sibling `.go` files in the same directory share package scope unless `_test` external package.
                let pkg_name = go_package_name(root, bytes);
                if !pkg_name.as_deref().is_some_and(|p| p.ends_with("_test")) {
                    binding.unaliased_import = true;
                }
            } else if !def_dir.is_empty() {
                let def_pkg = def_dir.rsplit('/').next().unwrap_or(def_dir);
                walk_ast(root, |node| {
                    if node.kind() == "import_spec" {
                        if let Some(pnode) = node.child_by_field_name("path") {
                            let raw = strip_quotes(node_text(pnode, bytes));
                            if raw == def_dir || raw.ends_with(&format!("/{def_dir}")) {
                                let alias = node
                                    .child_by_field_name("name")
                                    .map(|n| node_text(n, bytes).to_string())
                                    .unwrap_or_else(|| def_pkg.to_string());
                                if alias == "." {
                                    binding.glob_import = true;
                                } else if alias != "_" {
                                    binding.module_aliases.insert(alias);
                                }
                            }
                        }
                        return false;
                    }
                    true
                });
            }
        }
        CodeLang::Java => {}
    }
    binding
}

pub(super) fn go_package_name(root: Node<'_>, bytes: &[u8]) -> Option<String> {
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        if ch.kind() == "package_clause" {
            let mut pc = ch.walk();
            for sub in ch.children(&mut pc) {
                if sub.kind() == "package_identifier" {
                    return Some(node_text(sub, bytes).to_string());
                }
            }
        }
    }
    None
}

pub(super) fn collect_rust_use_def_refs(
    node: Node<'_>,
    prefix: &[String],
    ctx: &ImportMatchCtx<'_>,
    binding: &mut ImportBinding,
) {
    let bytes = ctx.bytes;
    let Some(def_mod) = ctx.def_mod else {
        return;
    };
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
                        collect_rust_use_def_refs(ch, &segs, ctx, binding);
                    }
                }
            }
        }
        "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    collect_rust_use_def_refs(ch, prefix, ctx, binding);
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
            if resolved_matches_mod(
                resolve_rust_segs(&segs, ctx.file_mod, ctx.importer_crate).as_ref(),
                def_mod,
            ) {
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
            check_rust_use_leaf(path, &segs, alias.as_deref(), ctx, binding);
        }
        "scoped_identifier" | "identifier" | "self" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            check_rust_use_leaf(node, &segs, None, ctx, binding);
        }
        _ => {}
    }
}

pub(super) fn check_rust_use_leaf(
    leaf_node: Node<'_>,
    segs: &[String],
    alias: Option<&str>,
    ctx: &ImportMatchCtx<'_>,
    binding: &mut ImportBinding,
) {
    let Some(def_mod) = ctx.def_mod else {
        return;
    };
    if segs.is_empty() {
        return;
    }
    let resolved = resolve_rust_segs(segs, ctx.file_mod, ctx.importer_crate);
    if resolved_matches_mod(resolved.as_ref(), def_mod) {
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
    if segs.len() >= 2 && segs.last().is_some_and(|s| s == ctx.def_name) {
        let mod_part = &segs[..segs.len() - 1];
        if resolved_matches_mod(
            resolve_rust_segs(mod_part, ctx.file_mod, ctx.importer_crate).as_ref(),
            def_mod,
        ) && let Some(id) = rightmost_ident_node(leaf_node, ctx.bytes, ctx.def_name)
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

pub(super) fn rightmost_ident_node<'a>(
    node: Node<'a>,
    bytes: &[u8],
    name: &str,
) -> Option<Node<'a>> {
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

pub(super) fn inspect_js_import_clause(
    imp_node: Node<'_>,
    bytes: &[u8],
    def_name: &str,
    binding: &mut ImportBinding,
) {
    walk_ast(imp_node, |node| match node.kind() {
        "import_specifier" => {
            if let Some(name_node) = node.child_by_field_name("name")
                && node_text(name_node, bytes) == def_name
            {
                binding.import_ident_spans.push((
                    name_node.start_byte(),
                    name_node.end_byte(),
                    name_node.start_position().row + 1,
                ));
                if node.child_by_field_name("alias").is_none() {
                    binding.unaliased_import = true;
                }
            }
            false
        }
        "export_specifier" => {
            // `export { foo } from "./a"` / `export { foo as bar } from "./a"`: a re-export binds nothing here.
            if let Some(name_node) = node.child_by_field_name("name")
                && node_text(name_node, bytes) == def_name
            {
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
            false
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
            false
        }
        _ => true,
    });
}

pub(super) fn inspect_python_from_names(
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

pub(super) struct ScopeCollections {
    pub(super) top_level: HashMap<String, usize>,
    pub(super) owner_members: HashMap<String, HashMap<String, usize>>,
}

pub(super) fn collect_file_declarations(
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

pub(super) fn collect_decl_in_item(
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
            if lang == CodeLang::Go
                && matches!(
                    node.kind(),
                    "type_declaration" | "const_declaration" | "var_declaration"
                )
            {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if let Some(name) = ch.child_by_field_name("name") {
                        top_level
                            .entry(node_text(name, bytes).to_string())
                            .or_insert(name.start_position().row + 1);
                    }
                }
                return;
            }
            if let Some(name) = node.child_by_field_name("name") {
                top_level
                    .entry(node_text(name, bytes).to_string())
                    .or_insert(name.start_position().row + 1);
            }
        }
    }
}

pub(super) fn is_top_decl_kind(kind: &str) -> bool {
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

pub(super) fn collect_rust_use_bound_names(
    node: Node<'_>,
    bytes: &[u8],
    out: &mut HashMap<String, usize>,
) {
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

pub(super) fn walk_rename_ast(
    ctx: &RenameWalkCtx<'_>,
    node: Node<'_>,
    state: &mut RenameWalkState,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let f = ctx.file;
    let lang = f.lang;
    let bytes = f.bytes;
    let path = f.path;
    let def = f.def;
    let new_name = f.new_name;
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
            walk_rename_ast(ctx, body, state, conflicts);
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
            | "match_arm"
            | "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "statement_block"
            | "catch_clause"
            | "function_definition"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression"
            | "method_declaration"
            | "func_literal"
    );
    if creates_scope {
        let mut scope = HashSet::new();
        collect_scope_bindings(lang, node, bytes, &mut scope);
        // For the target function definition itself, its own parameter/name isn't shadowing an outer ref,
        // EXCEPT inside its own body if a local binding shadows `def.name`!
        let node_line = node.start_position().row + 1;
        if !(ctx.is_def_file && (node_line == def.line || f.overload_lines.contains(&node_line))) {
            // Keep collected local bindings.
        } else {
            scope.remove(&def.name);
        }
        state.shadow_stack.push(scope);
    }

    // Handle scoped / qualified expressions atomically before descending into children.
    if lang == CodeLang::Rust
        && matches!(kind, "scoped_identifier" | "scoped_type_identifier")
        && !node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
    {
        handle_rust_scoped_path(ctx, node, state, conflicts);
        if creates_scope {
            state.shadow_stack.pop();
        }
        return;
    }

    if is_ident_node(kind) && node_text(node, bytes) == def.name {
        let line = node.start_position().row + 1;
        let span = (node.start_byte(), node.end_byte());
        if !state.visited.contains(&span) && should_rename_ident(ctx, node, &state.shadow_stack) {
            if is_name_shadowed(&state.shadow_stack, new_name) {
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
            if state.visited.insert(span) {
                let replacement = if kind == "shorthand_property_identifier" {
                    format!("{}: {new_name}", def.name)
                } else {
                    new_name.to_string()
                };
                state.out_edits.push((span.0, span.1, line, replacement));
            }
        }
    }

    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        walk_rename_ast(ctx, ch, state, conflicts);
    }

    if creates_scope {
        state.shadow_stack.pop();
    }
}

pub(super) fn handle_rust_scoped_path(
    ctx: &RenameWalkCtx<'_>,
    node: Node<'_>,
    state: &mut RenameWalkState,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let f = ctx.file;
    let bytes = f.bytes;
    let path = f.path;
    let def = f.def;
    let new_name = f.new_name;
    let mut nodes = Vec::new();
    flatten_rust_path_nodes(node, &mut nodes);
    if nodes.is_empty() {
        return;
    }
    let segs: Vec<String> = nodes
        .iter()
        .map(|n| node_text(*n, bytes).to_string())
        .collect();
    let crate_ref = rust_crate_for_file(f.crates, path);
    let last_node = nodes[nodes.len() - 1];
    let last_name = segs[segs.len() - 1].as_str();
    let line = last_node.start_position().row + 1;

    // Descend into any non-leaf segment (e.g. `generic_type` `Vec::<Helper>` or `Helper::<u32>`)
    // so turbofish and generic type arguments are visited.
    for &n in &nodes {
        if n.child_count() > 0 {
            walk_rename_ast(ctx, n, state, conflicts);
        }
    }

    if last_name == def.name && segs.len() >= 2 {
        let prefix = &segs[..segs.len() - 1];
        let matched_module = f.def_mod.is_some_and(|dm| {
            resolved_matches_mod(
                resolve_rust_segs(prefix, ctx.file_mod, crate_ref).as_ref(),
                dm,
            )
        });
        let matched_module_alias =
            prefix.len() == 1 && ctx.imp_binding.module_aliases.contains(&prefix[0]);
        let matched_owner = f.def_info.is_member
            && f.def_info
                .owner
                .as_deref()
                .is_some_and(|o| prefix.last().is_some_and(|p| p == o || p == "Self"));
        let matched_db = f.db_lines.is_some_and(|ls| ls.contains(&line));

        if matched_module || matched_module_alias || matched_owner || matched_db {
            if is_name_shadowed(&state.shadow_stack, new_name) {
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
            if state.visited.insert(span) {
                state
                    .out_edits
                    .push((span.0, span.1, line, new_name.to_string()));
            }
        }
    }

    // Also check qualifier segments (`Helper::new()`, `crate::Helper::CONST`, `MyEnum::Variant`, `submod::f()`).
    for i in 0..nodes.len().saturating_sub(1) {
        let seg_node = nodes[i];
        if segs[i] != def.name || !is_ident_node(seg_node.kind()) {
            continue;
        }
        let seg_line = seg_node.start_position().row + 1;
        let matched = if i == 0 {
            should_rename_ident(ctx, seg_node, &state.shadow_stack)
                || ctx.imp_binding.module_aliases.contains(&segs[0])
                || (def.kind == "module"
                    && f.def_mod.is_some_and(|dm| {
                        resolved_matches_mod(
                            resolve_rust_segs(&segs[..=0], ctx.file_mod, crate_ref).as_ref(),
                            dm,
                        )
                    }))
        } else {
            let prefix = &segs[..i];
            let matched_module = f.def_mod.is_some_and(|dm| {
                resolved_matches_mod(
                    resolve_rust_segs(prefix, ctx.file_mod, crate_ref).as_ref(),
                    dm,
                )
            });
            let matched_mod_self = def.kind == "module"
                && f.def_mod.is_some_and(|dm| {
                    resolved_matches_mod(
                        resolve_rust_segs(&segs[..=i], ctx.file_mod, crate_ref).as_ref(),
                        dm,
                    )
                });
            let matched_module_alias =
                prefix.len() == 1 && ctx.imp_binding.module_aliases.contains(&prefix[0]);
            let matched_db = f.db_lines.is_some_and(|ls| ls.contains(&seg_line));
            matched_module || matched_mod_self || matched_module_alias || matched_db
        };
        if matched {
            if is_name_shadowed(&state.shadow_stack, new_name) {
                conflicts.push(RefactorConflict::at(
                    "name_collision",
                    path,
                    Some(seg_line),
                    format!(
                        "renaming `{}` to `{new_name}` conflicts with local `{new_name}`",
                        def.name
                    ),
                ));
            }
            let span = (seg_node.start_byte(), seg_node.end_byte());
            if state.visited.insert(span) {
                state
                    .out_edits
                    .push((span.0, span.1, seg_line, new_name.to_string()));
            }
        }
    }
}

pub(super) fn should_rename_ident(
    ctx: &RenameWalkCtx<'_>,
    node: Node<'_>,
    shadow_stack: &[HashSet<String>],
) -> bool {
    let f = ctx.file;
    let lang = f.lang;
    let bytes = f.bytes;
    let def = f.def;
    let def_info = f.def_info;
    let is_def_file = ctx.is_def_file;
    let bare_bound = ctx.bare_bound;
    let imp_binding = ctx.imp_binding;
    let db_lines = f.db_lines;
    let line = node.start_position().row + 1;
    let kind = node.kind();

    // Always match the exact definition identifier at def.line (or any overload line).
    if is_def_file
        && (line == def.line || f.overload_lines.contains(&line))
        && is_decl_identifier(node)
    {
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
    // Check `module_alias.symbol` in Python/JS/TS/Go (`mod.helper()`).
    if matches!(
        lang,
        CodeLang::Python | CodeLang::Ts | CodeLang::Tsx | CodeLang::Js | CodeLang::Go
    ) && let Some(p) = node.parent()
        && ((p.kind() == "member_expression" && p.child_by_field_name("property") == Some(node))
            || (p.kind() == "attribute" && p.child_by_field_name("attribute") == Some(node))
            || (p.kind() == "selector_expression" && p.child_by_field_name("field") == Some(node)))
    {
        return p
            .child_by_field_name("object")
            .or_else(|| p.child_by_field_name("operand"))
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

pub(super) fn ancestor_owner_any(lang: CodeLang, node: Node<'_>, bytes: &[u8]) -> Option<String> {
    match lang {
        CodeLang::Rust => ancestor_rust_owner(node, bytes),
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => ancestor_class_name(node, bytes),
        CodeLang::Python => ancestor_python_class(node, bytes),
        CodeLang::Go | CodeLang::Java => None,
    }
}

pub(super) fn is_name_shadowed(shadow_stack: &[HashSet<String>], name: &str) -> bool {
    shadow_stack.iter().any(|s| s.contains(name))
}

pub(super) fn collect_scope_bindings(
    lang: CodeLang,
    scope_node: Node<'_>,
    bytes: &[u8],
    out: &mut HashSet<String>,
) {
    // Collect parameters of this function/closure/catch_clause first.
    if let Some(params) = scope_node
        .child_by_field_name("parameters")
        .or_else(|| scope_node.child_by_field_name("parameter"))
    {
        collect_pattern_idents(params, bytes, out);
    }
    if scope_node.kind() == "match_arm" {
        if let Some(pat) = scope_node.child_by_field_name("pattern") {
            collect_pattern_idents(pat, bytes, out);
        }
        return;
    }
    if matches!(
        scope_node.kind(),
        "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression"
    ) {
        let mut cur = scope_node.walk();
        for ch in scope_node.children(&mut cur) {
            if ch.kind() == "for_in_clause"
                && let Some(left) = ch.child_by_field_name("left")
            {
                collect_pattern_idents(left, bytes, out);
            }
        }
        return;
    }
    if lang == CodeLang::Rust
        && scope_node.kind() == "block"
        && let Some(parent) = scope_node.parent()
    {
        if parent.kind() == "for_expression"
            && parent.child_by_field_name("body") == Some(scope_node)
            && let Some(pat) = parent.child_by_field_name("pattern")
        {
            collect_pattern_idents(pat, bytes, out);
        } else if matches!(parent.kind(), "if_expression" | "while_expression")
            && parent
                .child_by_field_name("consequence")
                .or_else(|| parent.child_by_field_name("body"))
                == Some(scope_node)
            && let Some(cond) = parent.child_by_field_name("condition")
        {
            walk_ast(cond, |cn| {
                if cn.kind() == "let_condition"
                    && let Some(pat) = cn.child_by_field_name("pattern")
                {
                    collect_pattern_idents(pat, bytes, out);
                }
                true
            });
        }
    }
    if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js)
        && scope_node.kind() == "statement_block"
        && let Some(parent) = scope_node.parent()
        && matches!(parent.kind(), "for_in_statement" | "for_statement")
        && parent.child_by_field_name("body") == Some(scope_node)
    {
        if let Some(left) = parent.child_by_field_name("left") {
            collect_pattern_idents(left, bytes, out);
        }
        if let Some(init) = parent.child_by_field_name("initializer")
            && init.kind() == "lexical_declaration"
        {
            collect_pattern_idents(init, bytes, out);
        }
    }

    let is_js_fn_scope = matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js)
        && matches!(
            scope_node.kind(),
            "function_declaration"
                | "function_expression"
                | "arrow_function"
                | "method_definition"
                | "generator_function_declaration"
        );

    // Walk immediate body statements without crossing into nested functions or inner blocks.
    let body = scope_node.child_by_field_name("body").unwrap_or(scope_node);
    walk_ast(body, |n| {
        let k = n.kind();
        if n != body
            && matches!(
                k,
                "function_item"
                    | "closure_expression"
                    | "function_declaration"
                    | "arrow_function"
                    | "function_expression"
                    | "method_definition"
                    | "function_definition"
                    | "method_declaration"
                    | "func_literal"
            )
        {
            if let Some(fn_name) = n.child_by_field_name("name") {
                out.insert(node_text(fn_name, bytes).to_string());
            }
            return false;
        }
        if n != body
            && matches!(
                k,
                "block"
                    | "match_arm"
                    | "list_comprehension"
                    | "dictionary_comprehension"
                    | "set_comprehension"
                    | "generator_expression"
                    | "catch_clause"
            )
        {
            return false;
        }
        if n != body && k == "statement_block" && !is_js_fn_scope {
            return false;
        }
        match lang {
            CodeLang::Rust => {
                if k == "let_declaration"
                    && let Some(pat) = n.child_by_field_name("pattern")
                {
                    collect_pattern_idents(pat, bytes, out);
                }
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
                if k == "lexical_declaration" && is_js_fn_scope && n.parent() != Some(body) {
                    return false;
                }
                if k == "variable_declarator"
                    && let Some(pat) = n.child_by_field_name("name")
                {
                    collect_pattern_idents(pat, bytes, out);
                } else if k == "for_in_statement"
                    && let Some(kind_tok) = n.child_by_field_name("kind")
                    && node_text(kind_tok, bytes) == "var"
                    && let Some(pat) = n.child_by_field_name("left")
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
            CodeLang::Go => {
                if k == "short_var_declaration"
                    && let Some(left) = n.child_by_field_name("left")
                {
                    collect_pattern_idents(left, bytes, out);
                } else if k == "var_spec"
                    && let Some(name) = n.child_by_field_name("name")
                {
                    collect_pattern_idents(name, bytes, out);
                }
            }
            CodeLang::Java => {}
        }
        true
    });
}

pub(super) fn collect_pattern_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    let k = node.kind();
    if matches!(
        k,
        "identifier" | "shorthand_property_identifier_pattern" | "shorthand_field_identifier"
    ) {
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
