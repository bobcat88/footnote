//! Move and dissolve refactor planning, visibility checks, and Rust `mod` declaration edits.

use super::cycle::check_import_cycle_after_rewrite_with_guard;
use super::graph::{read_live_file_with_guard, validate_repo_path_with_guard};
use super::imports::{
    apply_raw_replacements, apply_text_edits, js_dynamic_import_sources,
    js_dynamic_opaque_arguments, js_import_sources, make_python_relative_import,
    make_relative_specifier, python_module_name, resolve_python_from,
    rewrite_workspace_imports_with_guard, strip_quotes,
};
use super::rust_mod::{
    RustCrate, RustModPath, discover_rust_crates_with_guard, extend_rust_path_segs,
    find_rust_parent_files, flatten_rust_path_nodes, resolve_rust_segs, resolved_in_or_under_mod,
    resolved_matches_mod, rust_crate_for_file, rust_module_path,
};
use super::{
    BTreeMap, CodeLang, Context, FileAction, FilePlan, GraphData, HashMap, HashSet, ImportBinding,
    ImportMatchCtx, LiveFile, Node, ParseDepthExceeded, ParseFailure, PlanFileCache,
    REFACTOR_PLAN_VERSION, RefactorConflict, RefactorKind, RefactorPlan, Result, TextEdit, Tree,
    bail, blocked_plan, collect_file_declarations, collect_rust_use_def_refs, dir_of,
    is_top_decl_kind, node_text, normalize_repo_path, parse_tree, resolve_relative_js_import,
    validate_non_overlapping_edits, walk_ast,
};
use std::path::Path;

// ---------------------------------------------------------------------------
// Move and Dissolve planners
// ---------------------------------------------------------------------------

pub(super) struct TransferContext {
    pub(super) crates: Vec<RustCrate>,
    pub(super) old_mod: Option<RustModPath>,
    pub(super) new_mod: Option<RustModPath>,
    pub(super) plan_cache: PlanFileCache,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_transfer_paths(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    canon_root: &Path,
    target: &str,
    to: &str,
    to_must_exist: bool,
    same_path_detail: &str,
    conflicts: &mut Vec<RefactorConflict>,
) -> Option<(String, String, LiveFile)> {
    let from_norm = match validate_repo_path_with_guard(guard, root, canon_root, target, true) {
        Ok(p) => p,
        Err(c) => {
            conflicts.push(c);
            String::new()
        }
    };
    let to_norm = match validate_repo_path_with_guard(guard, root, canon_root, to, to_must_exist) {
        Ok(p) => p,
        Err(mut c) => {
            if to_must_exist && c.kind == "source_missing" {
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
            same_path_detail,
        ));
    }
    if !conflicts.is_empty() {
        return None;
    }

    match read_live_file_with_guard(guard, &from_norm) {
        Ok(from_live) => Some((from_norm, to_norm, from_live)),
        Err(c) => {
            conflicts.push(c);
            None
        }
    }
}

pub(super) struct TransferValidateInput<'a> {
    pub(super) from_lang: Option<CodeLang>,
    pub(super) from_norm: &'a str,
    pub(super) to_norm: &'a str,
    pub(super) from_live: &'a LiveFile,
    pub(super) is_dissolve: bool,
}

pub(super) struct TransferPlanMeta<'a> {
    pub(super) kind: RefactorKind,
    pub(super) root_str: &'a str,
    pub(super) target: &'a str,
    pub(super) to: &'a str,
    pub(super) from_norm: &'a str,
    pub(super) from_sha256: &'a str,
    pub(super) summary_prefix: &'a str,
}

pub(super) struct TransferSpec<'a> {
    pub(super) from_norm: &'a str,
    pub(super) to_norm: &'a str,
    pub(super) old_mod: Option<&'a RustModPath>,
    pub(super) new_mod: Option<&'a RustModPath>,
    pub(super) crates: &'a [RustCrate],
    pub(super) is_dissolve: bool,
}

pub(super) struct TransferOutputs<'a> {
    pub(super) edits_by_file: &'a mut BTreeMap<String, Vec<TextEdit>>,
    pub(super) shas: &'a mut HashMap<String, String>,
    pub(super) conflicts: &'a mut Vec<RefactorConflict>,
}

pub(super) struct DissolveAstCtx<'a> {
    pub(super) lang: CodeLang,
    pub(super) from_norm: &'a str,
    pub(super) to_norm: &'a str,
    pub(super) from_tree: &'a Tree,
    pub(super) to_tree: &'a Tree,
    pub(super) from_bytes: &'a [u8],
    pub(super) to_bytes: &'a [u8],
}

pub(super) struct DissolveBodyCtx<'a> {
    pub(super) lang: CodeLang,
    pub(super) from_tree: &'a Tree,
    pub(super) from_live: &'a LiveFile,
    pub(super) from_norm: &'a str,
    pub(super) to_norm: &'a str,
    pub(super) old_mod: Option<&'a RustModPath>,
    pub(super) new_mod: Option<&'a RustModPath>,
    pub(super) crates: &'a [RustCrate],
}

pub(super) struct RustModRewriteCtx<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) old_mod: &'a RustModPath,
    pub(super) new_mod: &'a RustModPath,
    pub(super) file_mod: Option<&'a RustModPath>,
    pub(super) crate_ref: Option<&'a RustCrate>,
}

pub(super) fn validate_transfer_module_graph(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    graph: &GraphData,
    input: &TransferValidateInput<'_>,
    mut plan_cache: PlanFileCache,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<TransferContext> {
    let from_lang = input.from_lang;
    let from_norm = input.from_norm;
    let to_norm = input.to_norm;
    let from_live = input.from_live;
    let is_dissolve = input.is_dissolve;
    // Check child modules conflict for Rust (`src/foo.rs` or `src/foo/mod.rs` owning `src/foo/*.rs`).
    if from_lang == Some(CodeLang::Rust) && has_rust_child_modules(from_norm, &graph.files) {
        let action_hint = if is_dissolve {
            "dissolve child modules first"
        } else {
            "move or dissolve child modules first"
        };
        conflicts.push(RefactorConflict::at(
            "has_child_modules",
            from_norm,
            None,
            format!("`{from_norm}` owns child module files; {action_hint}"),
        ));
    }

    let crates = discover_rust_crates_with_guard(guard, &graph.files);
    let old_mod = rust_module_path(&crates, from_norm);
    let new_mod = rust_module_path(&crates, to_norm);

    if let (Some(om), Some(nm)) = (&old_mod, &new_mod) {
        check_rust_cross_boundary_visibility(
            guard,
            &mut plan_cache,
            root,
            from_live,
            om,
            nm,
            &crates,
            graph,
            conflicts,
        )?;
    }

    // One read and one parse per workspace file, shared by visibility checks, cycle check, and import rewrite.
    check_import_cycle_after_rewrite_with_guard(
        guard,
        &mut plan_cache,
        &graph.files,
        &TransferSpec {
            from_norm,
            to_norm,
            old_mod: old_mod.as_ref(),
            new_mod: new_mod.as_ref(),
            crates: &crates,
            is_dissolve,
        },
        conflicts,
    );

    Ok(TransferContext {
        crates,
        old_mod,
        new_mod,
        plan_cache,
    })
}

pub(super) fn build_transfer_plan(
    meta: TransferPlanMeta<'_>,
    created_files: BTreeMap<String, String>,
    edits_by_file: BTreeMap<String, Vec<TextEdit>>,
    shas: &HashMap<String, String>,
) -> Result<RefactorPlan> {
    let mut files = vec![FilePlan {
        path: meta.from_norm.to_string(),
        sha256: meta.from_sha256.to_string(),
        action: FileAction::Delete,
        edits: vec![],
        content: None,
    }];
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
        "{} ({} file operation(s))",
        meta.summary_prefix,
        files.len()
    );
    Ok(RefactorPlan {
        version: REFACTOR_PLAN_VERSION,
        kind: meta.kind,
        root: meta.root_str.to_string(),
        target: meta.target.to_string(),
        to: meta.to.to_string(),
        safe: true,
        conflicts: vec![],
        files,
        summary,
    })
}

pub(super) fn plan_move(
    root: &Path,
    root_str: &str,
    canon_root: &Path,
    graph: &GraphData,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let mut conflicts = Vec::new();
    let guard = crate::read::GuardCtx::new(root);

    // Stage 1: Validate paths and read the source file.
    let Some((from_norm, to_norm, from_live)) = validate_transfer_paths(
        &guard,
        root,
        canon_root,
        target,
        to,
        false,
        "source and destination paths are identical",
        &mut conflicts,
    ) else {
        return Ok(blocked_plan(
            RefactorKind::Move,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    };

    // Stage 2: Check language compatibility, Rust module visibility, and projected import cycles.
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

    let mut ctx = validate_transfer_module_graph(
        &guard,
        root,
        graph,
        &TransferValidateInput {
            from_lang,
            from_norm: &from_norm,
            to_norm: &to_norm,
            from_live: &from_live,
            is_dissolve: false,
        },
        PlanFileCache::default(),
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

    // Stage 3: Rewrite moved file contents, parent Rust `mod` declarations, and workspace imports.
    let moved_content = rewrite_moved_file_contents(
        from_lang,
        &from_live.guarded.text,
        &from_norm,
        &to_norm,
        ctx.old_mod.as_ref(),
        ctx.new_mod.as_ref(),
        &mut conflicts,
    )?;

    let mut edits_by_file: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
    let mut shas: HashMap<String, String> = HashMap::new();
    let mut created_files: BTreeMap<String, String> = BTreeMap::new();
    created_files.insert(to_norm.clone(), moved_content);

    if let (Some(om), Some(nm)) = (&ctx.old_mod, &ctx.new_mod) {
        plan_rust_mod_updates_on_move(
            &guard,
            &mut ctx.plan_cache,
            root,
            &ctx.crates,
            &graph.files,
            om,
            nm,
            &mut created_files,
            &mut TransferOutputs {
                edits_by_file: &mut edits_by_file,
                shas: &mut shas,
                conflicts: &mut conflicts,
            },
        )?;
    }

    rewrite_workspace_imports_with_guard(
        &guard,
        root,
        &mut ctx.plan_cache,
        canon_root,
        &graph.files,
        &TransferSpec {
            from_norm: &from_norm,
            to_norm: &to_norm,
            old_mod: ctx.old_mod.as_ref(),
            new_mod: ctx.new_mod.as_ref(),
            crates: &ctx.crates,
            is_dissolve: false,
        },
        &mut TransferOutputs {
            edits_by_file: &mut edits_by_file,
            shas: &mut shas,
            conflicts: &mut conflicts,
        },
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

    // Stage 4: Assemble deterministic file plans.
    let summary_prefix = format!("move `{from_norm}` -> `{to_norm}`");
    build_transfer_plan(
        TransferPlanMeta {
            kind: RefactorKind::Move,
            root_str,
            target,
            to,
            from_norm: &from_norm,
            from_sha256: &from_live.guarded.sha256,
            summary_prefix: &summary_prefix,
        },
        created_files,
        edits_by_file,
        &shas,
    )
}

pub(super) fn plan_dissolve(
    root: &Path,
    root_str: &str,
    canon_root: &Path,
    graph: &GraphData,
    target: &str,
    to: &str,
) -> Result<RefactorPlan> {
    let mut conflicts = Vec::new();
    let guard = crate::read::GuardCtx::new(root);
    let mut plan_cache = PlanFileCache::default();

    // Stage 1: Validate paths, read source/destination, and parse both ASTs.
    let Some((from_norm, to_norm, from_live)) = validate_transfer_paths(
        &guard,
        root,
        canon_root,
        target,
        to,
        true,
        "cannot dissolve a file into itself",
        &mut conflicts,
    ) else {
        return Ok(blocked_plan(
            RefactorKind::Dissolve,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    };

    let to_live = match read_live_file_with_guard(&guard, &to_norm) {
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
    let from_tree =
        plan_cache.parse_text(lang, &from_live.guarded.rel_path, &from_live.guarded.text)?;
    let to_tree = plan_cache.parse_text(lang, &to_live.guarded.rel_path, &to_live.guarded.text)?;

    // Stage 2: Check symbol collisions, child modules, Rust visibility, and import cycles.
    check_dissolve_name_collisions(
        &DissolveAstCtx {
            lang,
            from_norm: &from_norm,
            to_norm: &to_norm,
            from_tree: &from_tree,
            to_tree: &to_tree,
            from_bytes: from_live.bytes(),
            to_bytes: to_live.bytes(),
        },
        &mut conflicts,
    );
    let mut ctx = validate_transfer_module_graph(
        &guard,
        root,
        graph,
        &TransferValidateInput {
            from_lang: Some(lang),
            from_norm: &from_norm,
            to_norm: &to_norm,
            from_live: &from_live,
            is_dissolve: true,
        },
        plan_cache,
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

    // Stage 3: Remove dissolved `mod`/self-imports, append dissolved body, and rewrite workspace imports.
    let mut edits_by_file: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
    let mut shas: HashMap<String, String> = HashMap::new();
    shas.insert(to_norm.clone(), to_live.guarded.sha256.clone());

    if let Some(om) = &ctx.old_mod {
        remove_dissolved_rust_mod_decls(
            &guard,
            &mut ctx.plan_cache,
            root,
            &ctx.crates,
            &graph.files,
            om,
            &mut edits_by_file,
            &mut shas,
            &mut conflicts,
        )?;
    }

    if let Some(om) = &ctx.old_mod
        && lang == CodeLang::Rust
    {
        remove_self_dissolved_rust_refs(
            &to_tree,
            to_live.bytes(),
            om,
            ctx.new_mod.as_ref(),
            rust_crate_for_file(&ctx.crates, &to_norm),
            edits_by_file.entry(to_norm.clone()).or_default(),
        );
    }

    append_dissolved_body_edit(
        &DissolveBodyCtx {
            lang,
            from_tree: &from_tree,
            from_live: &from_live,
            from_norm: &from_norm,
            to_norm: &to_norm,
            old_mod: ctx.old_mod.as_ref(),
            new_mod: ctx.new_mod.as_ref(),
            crates: &ctx.crates,
        },
        &to_live,
        edits_by_file.entry(to_norm.clone()).or_default(),
    );

    rewrite_workspace_imports_with_guard(
        &guard,
        root,
        &mut ctx.plan_cache,
        canon_root,
        &graph.files,
        &TransferSpec {
            from_norm: &from_norm,
            to_norm: &to_norm,
            old_mod: ctx.old_mod.as_ref(),
            new_mod: ctx.new_mod.as_ref(),
            crates: &ctx.crates,
            is_dissolve: true,
        },
        &mut TransferOutputs {
            edits_by_file: &mut edits_by_file,
            shas: &mut shas,
            conflicts: &mut conflicts,
        },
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

    // Stage 4: Assemble deterministic file plans.
    let summary_prefix = format!("dissolve `{from_norm}` into `{to_norm}`");
    build_transfer_plan(
        TransferPlanMeta {
            kind: RefactorKind::Dissolve,
            root_str,
            target,
            to,
            from_norm: &from_norm,
            from_sha256: &from_live.guarded.sha256,
            summary_prefix: &summary_prefix,
        },
        BTreeMap::new(),
        edits_by_file,
        &shas,
    )
}

pub(super) fn check_dissolve_name_collisions(
    ctx: &DissolveAstCtx<'_>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let lang = ctx.lang;
    let from_norm = ctx.from_norm;
    let to_norm = ctx.to_norm;
    let from_tree = ctx.from_tree;
    let to_tree = ctx.to_tree;
    let from_bytes = ctx.from_bytes;
    let to_bytes = ctx.to_bytes;
    let from_decls = collect_file_declarations(lang, from_tree.root_node(), from_bytes, None);
    let to_decls = collect_file_declarations(lang, to_tree.root_node(), to_bytes, None);
    for (name, to_line) in &to_decls.top_level {
        if let Some(from_line) = from_decls.top_level.get(name) {
            // Flag true definition collisions (`from` and `to` both define the same symbol);
            // imports inside `to` pointing to `from` are removed during dissolve.
            if has_non_import_def(lang, from_tree.root_node(), from_bytes, name)
                && has_non_import_def(lang, to_tree.root_node(), to_bytes, name)
            {
                conflicts.push(RefactorConflict::at(
                    "name_collision",
                    to_norm,
                    Some(*to_line),
                    format!(
                        "`{name}` is defined in both `{from_norm}:{from_line}` and `{to_norm}:{to_line}`"
                    ),
                ));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn remove_dissolved_rust_mod_decls(
    guard: &crate::read::GuardCtx<'_>,
    plan_cache: &mut PlanFileCache,
    root: &Path,
    crates: &[RustCrate],
    files: &[String],
    old_mod: &RustModPath,
    edits_by_file: &mut BTreeMap<String, Vec<TextEdit>>,
    shas: &mut HashMap<String, String>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<()> {
    for parent_file in find_rust_parent_files(root, crates, old_mod, files) {
        let Ok(plive) = read_live_file_with_guard(guard, &parent_file) else {
            continue;
        };
        let ptree =
            plan_cache.parse_text(CodeLang::Rust, &plive.guarded.rel_path, &plive.guarded.text)?;
        let old_name = old_mod.segments.last().map(String::as_str).unwrap_or("");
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
    Ok(())
}

pub(super) fn append_dissolved_body_edit(
    ctx: &DissolveBodyCtx<'_>,
    to_live: &LiveFile,
    out: &mut Vec<TextEdit>,
) {
    let eol = if to_live.guarded.text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let dissolved_body = prepare_dissolved_body(ctx);
    let normalized_body = dissolved_body.replace("\r\n", "\n");
    let dissolved_body = if eol == "\r\n" {
        normalized_body.replace('\n', "\r\n")
    } else {
        normalized_body
    };
    let prefix = if to_live.guarded.text.ends_with('\n') {
        eol.to_string()
    } else {
        format!("{eol}{eol}")
    };
    let insert_pos = to_live.bytes().len();
    let end_line = to_live.guarded.text.lines().count().max(1);
    out.push(TextEdit {
        start_byte: insert_pos,
        end_byte: insert_pos,
        line: end_line,
        old_text: String::new(),
        new_text: format!("{prefix}{dissolved_body}"),
    });
}

pub(super) fn has_non_import_def(lang: CodeLang, root: Node<'_>, bytes: &[u8], name: &str) -> bool {
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        if node_is_top_non_import_def(lang, ch, bytes, name) {
            return true;
        }
    }
    false
}

pub(super) fn node_is_top_non_import_def(
    lang: CodeLang,
    node: Node<'_>,
    bytes: &[u8],
    name: &str,
) -> bool {
    if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js)
        && node.kind() == "export_statement"
    {
        let mut cur = node.walk();
        return node
            .children(&mut cur)
            .any(|ch| node_is_top_non_import_def(lang, ch, bytes, name));
    }
    if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js)
        && matches!(node.kind(), "lexical_declaration" | "variable_declaration")
    {
        let mut cur = node.walk();
        return node.children(&mut cur).any(|ch| {
            ch.kind() == "variable_declarator"
                && ch
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, bytes) == name)
        });
    }
    if lang == CodeLang::Python && node.kind() == "expression_statement" {
        let mut cur = node.walk();
        return node.children(&mut cur).any(|ch| {
            ch.kind() == "assignment"
                && ch
                    .child_by_field_name("left")
                    .is_some_and(|left| node_text(left, bytes) == name)
        });
    }
    if lang == CodeLang::Python
        && node.kind() == "assignment"
        && node
            .child_by_field_name("left")
            .is_some_and(|left| node_text(left, bytes) == name)
    {
        return true;
    }
    if lang == CodeLang::Go
        && matches!(
            node.kind(),
            "type_declaration" | "const_declaration" | "var_declaration"
        )
    {
        let mut cur = node.walk();
        return node.children(&mut cur).any(|ch| {
            ch.child_by_field_name("name")
                .is_some_and(|n| node_text(n, bytes) == name)
        });
    }
    is_top_decl_kind(node.kind())
        && node
            .child_by_field_name("name")
            .is_some_and(|n| node_text(n, bytes) == name)
}

pub(super) fn has_rust_child_modules(rel: &str, files: &[String]) -> bool {
    let dir_prefix = if let Some(stem) = rel.strip_suffix("/mod.rs") {
        format!("{stem}/")
    } else if let Some(stem) = rel.strip_suffix(".rs") {
        format!("{stem}/")
    } else {
        return false;
    };
    files.iter().any(|f| f != rel && f.starts_with(&dir_prefix))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn check_rust_cross_boundary_visibility(
    guard: &crate::read::GuardCtx<'_>,
    plan_cache: &mut PlanFileCache,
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
    let tree = plan_cache.parse_text(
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
            let Some(cached) = plan_cache.get_with_guard(guard, other, CodeLang::Rust) else {
                continue;
            };
            let olive = &cached.live;
            let otree = match &cached.tree {
                Ok(t) => t,
                Err(ParseFailure::Depth(path)) => {
                    return Err(ParseDepthExceeded { path: path.clone() }.into());
                }
                Err(ParseFailure::Other(msg)) => bail!("{msg}"),
            };
            for (item, line) in &pub_super_items {
                if olive.guarded.text.contains(item)
                    && rust_file_mentions_item_from_mod(
                        otree.root_node(),
                        olive.bytes(),
                        item,
                        old_mod,
                        rust_module_path(crates, other).as_ref(),
                        rust_crate_for_file(crates, other),
                    )
                {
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

    // 2. Check if `from_live` itself calls/imports `super::...` (or `crate::<old_parent>::...`)
    // items that are `pub(super)` or private in old parent.
    let from_crate = rust_crate_for_file(crates, from_rel);
    let mut reported: HashSet<(String, usize)> = HashSet::new();
    for parent_file in find_rust_parent_files(root, crates, old_mod, &graph.files) {
        let Some(parent_mod) = rust_module_path(crates, &parent_file) else {
            continue;
        };
        let Some(cached) = plan_cache.get_with_guard(guard, &parent_file, CodeLang::Rust) else {
            continue;
        };
        let plive = &cached.live;
        let ptree = match &cached.tree {
            Ok(t) => t,
            Err(ParseFailure::Depth(path)) => {
                return Err(ParseDepthExceeded { path: path.clone() }.into());
            }
            Err(ParseFailure::Other(msg)) => bail!("{msg}"),
        };
        let parent_private_or_super =
            collect_rust_non_public_items(ptree.root_node(), plive.bytes());
        if parent_private_or_super.is_empty() {
            continue;
        }
        let mut sorted_items: Vec<String> = parent_private_or_super.iter().cloned().collect();
        sorted_items.sort();
        let mut current_mod = old_mod.clone();
        check_rust_parent_non_public_refs(
            tree.root_node(),
            from_live.bytes(),
            from_rel,
            &mut current_mod,
            from_crate,
            &parent_mod,
            &parent_private_or_super,
            &sorted_items,
            &mut reported,
            conflicts,
        );
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_rust_parent_non_public_refs(
    node: Node<'_>,
    bytes: &[u8],
    from_rel: &str,
    current_mod: &mut RustModPath,
    from_crate: Option<&RustCrate>,
    parent_mod: &RustModPath,
    non_public_set: &HashSet<String>,
    sorted_items: &[String],
    reported: &mut HashSet<(String, usize)>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    if node.kind() == "mod_item"
        && let Some(body) = node.child_by_field_name("body")
    {
        let mod_name = node
            .child_by_field_name("name")
            .map(|n| node_text(n, bytes).to_string())
            .unwrap_or_default();
        current_mod.segments.push(mod_name);
        check_rust_parent_non_public_refs(
            body,
            bytes,
            from_rel,
            current_mod,
            from_crate,
            parent_mod,
            non_public_set,
            sorted_items,
            reported,
            conflicts,
        );
        current_mod.segments.pop();
        return;
    }

    if node.kind() == "use_declaration" {
        if let Some(arg) = node.child_by_field_name("argument") {
            for item in sorted_items {
                let mut binding = ImportBinding::default();
                collect_rust_use_def_refs(
                    arg,
                    &[],
                    &ImportMatchCtx {
                        bytes,
                        def_mod: Some(parent_mod),
                        def_name: item,
                        file_mod: Some(current_mod),
                        importer_crate: from_crate,
                    },
                    &mut binding,
                );
                for &(_, _, line) in &binding.import_ident_spans {
                    if reported.insert((item.clone(), line)) {
                        conflicts.push(RefactorConflict::at(
                            "visibility_conflict",
                            from_rel,
                            Some(line),
                            format!(
                                "`{from_rel}` accesses non-public parent item `{item}` across module boundary"
                            ),
                        ));
                    }
                }
            }
        }
        return;
    }

    if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
        && !node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
    {
        let mut nodes = Vec::new();
        flatten_rust_path_nodes(node, &mut nodes);
        let segs: Vec<String> = nodes
            .iter()
            .map(|n| node_text(*n, bytes).to_string())
            .collect();
        for split in 1..segs.len() {
            let item = &segs[split];
            if non_public_set.contains(item)
                && resolved_matches_mod(
                    resolve_rust_segs(&segs[..split], Some(current_mod), from_crate).as_ref(),
                    parent_mod,
                )
            {
                let line = nodes[split].start_position().row + 1;
                if reported.insert((item.clone(), line)) {
                    conflicts.push(RefactorConflict::at(
                        "visibility_conflict",
                        from_rel,
                        Some(line),
                        format!(
                            "`{from_rel}` accesses non-public parent item `{item}` across module boundary"
                        ),
                    ));
                }
            }
        }
        if nodes.iter().all(|n| {
            matches!(
                n.kind(),
                "identifier" | "type_identifier" | "super" | "crate" | "self"
            )
        }) {
            return;
        }
    }

    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        check_rust_parent_non_public_refs(
            ch,
            bytes,
            from_rel,
            current_mod,
            from_crate,
            parent_mod,
            non_public_set,
            sorted_items,
            reported,
            conflicts,
        );
    }
}

pub(super) fn collect_rust_non_public_items(root: Node<'_>, bytes: &[u8]) -> HashSet<String> {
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

pub(super) fn rust_file_mentions_item_from_mod(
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
                &[],
                &ImportMatchCtx {
                    bytes,
                    def_mod: Some(target_mod),
                    def_name: item,
                    file_mod,
                    importer_crate,
                },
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
                && resolved_matches_mod(
                    resolve_rust_segs(&segs[..segs.len() - 1], file_mod, importer_crate).as_ref(),
                    target_mod,
                )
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

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_rust_mod_updates_on_move(
    guard: &crate::read::GuardCtx<'_>,
    plan_cache: &mut PlanFileCache,
    root: &Path,
    crates: &[RustCrate],
    files: &[String],
    old_mod: &RustModPath,
    new_mod: &RustModPath,
    created_files: &mut BTreeMap<String, String>,
    out: &mut TransferOutputs<'_>,
) -> Result<()> {
    let edits_by_file = &mut *out.edits_by_file;
    let shas = &mut *out.shas;
    let conflicts = &mut *out.conflicts;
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
            let Ok(plive) = read_live_file_with_guard(guard, &pf) else {
                continue;
            };
            let ptree = plan_cache.parse_text(
                CodeLang::Rust,
                &plive.guarded.rel_path,
                &plive.guarded.text,
            )?;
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
            let Ok(plive) = read_live_file_with_guard(guard, pf) else {
                continue;
            };
            let ptree = plan_cache.parse_text(
                CodeLang::Rust,
                &plive.guarded.rel_path,
                &plive.guarded.text,
            )?;
            if let Some(RustModDecl { span, vis, attrs }) =
                find_rust_mod_decl(ptree.root_node(), plive.bytes(), old_name)
                && let Some(((sb, eb, line), _)) =
                    find_rust_mod_name_span(ptree.root_node(), plive.bytes(), old_name)
            {
                if attrs.iter().any(|a| a.starts_with("#[path")) {
                    conflicts.push(RefactorConflict::at(
                        "path_attribute",
                        pf.as_str(),
                        Some(span.2),
                        format!("`mod {old_name};` has a `#[path]` attribute; move it by hand"),
                    ));
                }
                if captured_attrs.is_empty() {
                    captured_attrs = attrs;
                }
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
        let eol = "\n";
        let mod_decl = if captured_vis.is_empty() {
            format_moved_mod_decl("pub", &captured_attrs, new_name, eol)
        } else {
            format_moved_mod_decl(&captured_vis, &captured_attrs, new_name, eol)
        };
        created_files.insert(new_mod_rs, mod_decl);
        return Ok(());
    }

    // Remove `mod old_name;` from old parent files.
    for pf in old_parents {
        let Ok(plive) = read_live_file_with_guard(guard, &pf) else {
            continue;
        };
        let ptree =
            plan_cache.parse_text(CodeLang::Rust, &plive.guarded.rel_path, &plive.guarded.text)?;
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
        let Ok(nlive) = read_live_file_with_guard(guard, npf) else {
            conflicts.push(RefactorConflict::at(
                "io_error",
                npf,
                None,
                format!("cannot read parent module `{npf}`"),
            ));
            return Ok(());
        };
        let ntree =
            plan_cache.parse_text(CodeLang::Rust, &nlive.guarded.rel_path, &nlive.guarded.text)?;
        if let Some(inline_line) = has_inline_rust_mod(ntree.root_node(), nlive.bytes(), new_name) {
            conflicts.push(RefactorConflict::at(
                "name_collision",
                npf,
                Some(inline_line),
                format!("`{npf}` already defines an inline `mod {new_name} {{ ... }}` at line {inline_line}"),
            ));
        } else if find_rust_mod_decl(ntree.root_node(), nlive.bytes(), new_name).is_none() {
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

pub(super) fn has_inline_rust_mod(root: Node<'_>, bytes: &[u8], name: &str) -> Option<usize> {
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        if ch.kind() == "mod_item"
            && ch.child_by_field_name("body").is_some()
            && ch
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, bytes) == name)
        {
            return Some(ch.start_position().row + 1);
        }
    }
    None
}

pub(super) fn find_rust_mod_name_span(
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
pub(super) struct RustModDecl {
    /// `(start_byte, end_byte, line)`; the span starts at the first attribute or doc comment.
    pub(super) span: (usize, usize, usize),
    pub(super) vis: String,
    /// Attribute and doc-comment texts above the `mod`, in source order.
    pub(super) attrs: Vec<String>,
}

/// An outer doc comment (`///` or `/** */`), which attaches to the next item like an attribute.
pub(super) fn is_outer_doc_comment(text: &str) -> bool {
    (text.starts_with("///") && !text.starts_with("////"))
        || (text.starts_with("/**") && !text.starts_with("/***") && text != "/**/")
}

pub(super) fn find_rust_mod_decl(root: Node<'_>, bytes: &[u8], name: &str) -> Option<RustModDecl> {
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
pub(super) fn find_mod_insert_byte(root: Node<'_>, bytes: &[u8]) -> usize {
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
pub(super) fn format_moved_mod_decl(vis: &str, attrs: &[String], name: &str, eol: &str) -> String {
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

pub(super) fn expand_to_full_line(bytes: &[u8], mut sb: usize, mut eb: usize) -> (usize, usize) {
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

pub(super) fn quote_js_specifier(raw_quoted: &str, spec: &str) -> String {
    let quote = if raw_quoted.starts_with('\'') {
        '\''
    } else {
        '"'
    };
    format!("{quote}{spec}{quote}")
}

pub(super) fn node_text_edit(node: Node<'_>, bytes: &[u8], new_text: String) -> TextEdit {
    TextEdit {
        start_byte: node.start_byte(),
        end_byte: node.end_byte(),
        line: node.start_position().row + 1,
        old_text: node_text(node, bytes).to_string(),
        new_text,
    }
}

pub(super) fn quoted_js_text_edit(src: Node<'_>, bytes: &[u8], new_spec: &str) -> TextEdit {
    let raw_quoted = node_text(src, bytes);
    node_text_edit(src, bytes, quote_js_specifier(raw_quoted, new_spec))
}

pub(super) fn collect_moved_js_specifier_edits<'a>(
    sources: impl IntoIterator<Item = Node<'a>>,
    bytes: &[u8],
    from_dir: &str,
    new_dir: &str,
    edits: &mut Vec<TextEdit>,
) {
    for src in sources {
        let raw = strip_quotes(node_text(src, bytes));
        // The specifier's target is joined as written (extension kept), whether or not the file exists.
        if raw.starts_with('.')
            && let Some(resolved) = normalize_repo_path(from_dir, raw)
            && !resolved.is_empty()
        {
            let updated = make_relative_specifier(new_dir, &resolved);
            edits.push(quoted_js_text_edit(src, bytes, &updated));
        }
    }
}

pub(super) fn rewrite_moved_file_contents(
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
    let mut edits: Vec<TextEdit> = Vec::new();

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
                    collect_moved_rust_super_edits(
                        tree.root_node(),
                        0,
                        om,
                        from_norm,
                        bytes,
                        &mut edits,
                        conflicts,
                    );
                }
            }
        }
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
            let from_dir = dir_of(from_norm);
            let new_dir = dir_of(to_norm);
            collect_moved_js_specifier_edits(
                js_import_sources(tree.root_node()),
                bytes,
                from_dir,
                new_dir,
                &mut edits,
            );
            // `import("./x")` / `require("./x")` in the body resolve against the file's folder too. Rewrite the plain
            // string literals; an argument that is not one (variable, template, concatenation) cannot be checked.
            if from_dir != new_dir {
                collect_moved_js_specifier_edits(
                    js_dynamic_import_sources(tree.root_node(), bytes),
                    bytes,
                    from_dir,
                    new_dir,
                    &mut edits,
                );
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

    Ok(apply_text_edits(text, edits))
}

pub(super) fn filter_rust_use_node(
    node: Node<'_>,
    prefix: &[String],
    bytes: &[u8],
    should_remove: &impl Fn(&[String]) -> bool,
) -> (Option<String>, bool) {
    match node.kind() {
        "scoped_use_list" => {
            let Some(p) = node.child_by_field_name("path") else {
                return (Some(node_text(node, bytes).to_string()), false);
            };
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(p, bytes, &mut segs);
            if should_remove(&segs) {
                return (None, true);
            }
            let Some(list) = node.child_by_field_name("list") else {
                return (Some(node_text(node, bytes).to_string()), false);
            };
            let mut kept = Vec::new();
            let mut any_removed = false;
            let mut cur = list.walk();
            for ch in list.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    let (k, rem) = filter_rust_use_node(ch, &segs, bytes, should_remove);
                    any_removed |= rem;
                    if let Some(s) = k {
                        kept.push(s);
                    }
                }
            }
            if !any_removed {
                return (Some(node_text(node, bytes).to_string()), false);
            }
            if kept.is_empty() {
                (None, true)
            } else {
                (
                    Some(format!("{}::{{{}}}", node_text(p, bytes), kept.join(", "))),
                    true,
                )
            }
        }
        "use_list" => {
            let mut kept = Vec::new();
            let mut any_removed = false;
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    let (k, rem) = filter_rust_use_node(ch, prefix, bytes, should_remove);
                    any_removed |= rem;
                    if let Some(s) = k {
                        kept.push(s);
                    }
                }
            }
            if !any_removed {
                return (Some(node_text(node, bytes).to_string()), false);
            }
            if kept.is_empty() {
                (None, true)
            } else {
                (Some(format!("{{{}}}", kept.join(", "))), true)
            }
        }
        "use_as_clause" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut segs = prefix.to_vec();
                extend_rust_path_segs(p, bytes, &mut segs);
                if should_remove(&segs) {
                    return (None, true);
                }
            }
            (Some(node_text(node, bytes).to_string()), false)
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
            if should_remove(&segs) {
                (None, true)
            } else {
                (Some(node_text(node, bytes).to_string()), false)
            }
        }
        "scoped_identifier" | "identifier" | "self" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            if should_remove(&segs) {
                (None, true)
            } else {
                (Some(node_text(node, bytes).to_string()), false)
            }
        }
        _ => (Some(node_text(node, bytes).to_string()), false),
    }
}

pub(super) fn prepare_dissolved_body(ctx: &DissolveBodyCtx<'_>) -> String {
    let lang = ctx.lang;
    let from_tree = ctx.from_tree;
    let from_live = ctx.from_live;
    let from_norm = ctx.from_norm;
    let to_norm = ctx.to_norm;
    let old_mod = ctx.old_mod;
    let new_mod = ctx.new_mod;
    let crates = ctx.crates;
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let to_mod_dot = python_module_name(to_norm);
    let from_dir = from_norm.rsplit_once('/').map_or("", |(d, _)| d);
    let to_dir = to_norm.rsplit_once('/').map_or("", |(d, _)| d);
    let crate_ref = rust_crate_for_file(crates, from_norm);

    if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js) {
        for src in js_import_sources(from_tree.root_node()) {
            let spec = strip_quotes(node_text(src, from_live.bytes()));
            if resolve_relative_js_import(from_norm, spec, |c| c == to_norm).is_some()
                && let Some(stmt) = src.parent()
            {
                let sp = expand_to_full_line(from_live.bytes(), stmt.start_byte(), stmt.end_byte());
                replacements.push((sp.0, sp.1, String::new()));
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
                    let should_rm = |segs: &[String]| {
                        let res = resolve_rust_segs(segs, old_mod, crate_ref);
                        resolved_matches_mod(res.as_ref(), nm)
                            || (!nm.segments.is_empty()
                                && resolved_in_or_under_mod(res.as_ref(), nm))
                    };
                    let (kept, any_removed) =
                        filter_rust_use_node(arg, &[], from_live.bytes(), &should_rm);
                    if any_removed {
                        if let Some(kept_expr) = kept {
                            replacements.push((arg.start_byte(), arg.end_byte(), kept_expr));
                        } else {
                            let sp = expand_to_full_line(
                                from_live.bytes(),
                                ch.start_byte(),
                                ch.end_byte(),
                            );
                            replacements.push((sp.0, sp.1, String::new()));
                        }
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
                    replacements.push((sp.0, sp.1, String::new()));
                }
            }
            CodeLang::Go | CodeLang::Java => {}
        }
    }

    let cleaned = apply_raw_replacements(&from_live.guarded.text, replacements);
    let trimmed = cleaned
        .trim_start_matches('\u{feff}')
        .trim_start_matches(['\r', '\n'])
        .to_string();
    match lang {
        CodeLang::Rust => rewrite_moved_file_contents(
            Some(lang),
            &trimmed,
            from_norm,
            to_norm,
            old_mod,
            new_mod,
            &mut Vec::new(),
        )
        .unwrap_or(trimmed),
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js if from_dir != to_dir => {
            rewrite_moved_file_contents(
                Some(lang),
                &trimmed,
                from_norm,
                to_norm,
                None,
                None,
                &mut Vec::new(),
            )
            .unwrap_or(trimmed)
        }
        CodeLang::Python if from_dir != to_dir => {
            rewrite_dissolved_python_relative_imports(&trimmed, from_dir, to_dir)
        }
        _ => trimmed,
    }
}

pub(super) fn rewrite_dissolved_python_relative_imports(
    text: &str,
    from_dir: &str,
    to_dir: &str,
) -> String {
    let Ok(tree) = parse_tree(CodeLang::Python, "dissolve.py", text) else {
        return text.to_string();
    };
    let bytes = text.as_bytes();
    let mut edits = Vec::new();
    walk_ast(tree.root_node(), |node| {
        if node.kind() == "import_from_statement" {
            if let Some(mnode) = node.child_by_field_name("module_name") {
                let mtxt = node_text(mnode, bytes);
                if mtxt.starts_with('.')
                    && let Some(target_py) = resolve_python_from(from_dir, mtxt)
                {
                    let new_spec = make_python_relative_import(to_dir, &target_py);
                    edits.push(node_text_edit(mnode, bytes, new_spec));
                }
            }
            return false;
        }
        true
    });
    apply_text_edits(text, edits)
}

pub(super) fn remove_self_dissolved_rust_refs(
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
                    let should_rm = |segs: &[String]| {
                        let res = resolve_rust_segs(segs, to_mod, crate_ref);
                        resolved_in_or_under_mod(res.as_ref(), old_mod)
                    };
                    let (kept, any_removed) = filter_rust_use_node(arg, &[], bytes, &should_rm);
                    if any_removed {
                        if let Some(kept_expr) = kept {
                            out.push(node_text_edit(arg, bytes, kept_expr));
                        } else {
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
                        }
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
                        if resolved_matches_mod(
                            resolve_rust_segs(&segs[..split], to_mod, crate_ref).as_ref(),
                            old_mod,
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
fn rewrite_rust_super_prefix(
    start_byte: usize,
    end_byte: usize,
    line: usize,
    k: usize,
    inline_depth: usize,
    om: &RustModPath,
    from_norm: &str,
    bytes: &[u8],
    edits: &mut Vec<TextEdit>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    if k <= inline_depth {
        return;
    }
    let pops = k - inline_depth;
    if pops > om.segments.len() {
        let prefix_txt = std::str::from_utf8(&bytes[start_byte..end_byte]).unwrap_or("super");
        conflicts.push(RefactorConflict::at(
            "invalid_super_path",
            from_norm,
            Some(line),
            format!(
                "`{prefix_txt}` in `{from_norm}` pops {pops} module level(s), exceeding module depth {}",
                om.segments.len()
            ),
        ));
        return;
    }
    let remaining = &om.segments[..om.segments.len() - pops];
    let replacement = if remaining.is_empty() {
        "crate".to_string()
    } else {
        format!("crate::{}", remaining.join("::"))
    };
    edits.push(TextEdit {
        start_byte,
        end_byte,
        line,
        old_text: std::str::from_utf8(&bytes[start_byte..end_byte])
            .unwrap_or("")
            .to_string(),
        new_text: replacement,
    });
}

fn collect_moved_rust_super_edits(
    node: Node<'_>,
    inline_depth: usize,
    om: &RustModPath,
    from_norm: &str,
    bytes: &[u8],
    edits: &mut Vec<TextEdit>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    if node.kind() == "mod_item"
        && let Some(body) = node.child_by_field_name("body")
    {
        collect_moved_rust_super_edits(
            body,
            inline_depth + 1,
            om,
            from_norm,
            bytes,
            edits,
            conflicts,
        );
        return;
    }

    if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
        && !node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
    {
        let mut nodes = Vec::new();
        flatten_rust_path_nodes(node, &mut nodes);
        let k = nodes
            .iter()
            .take_while(|n| node_text(**n, bytes) == "super")
            .count();
        if k >= 1 {
            rewrite_rust_super_prefix(
                nodes[0].start_byte(),
                nodes[k - 1].end_byte(),
                nodes[0].start_position().row + 1,
                k,
                inline_depth,
                om,
                from_norm,
                bytes,
                edits,
                conflicts,
            );
            return;
        }
    } else if node.kind() == "super"
        && let Some(p) = node.parent()
        && ((p.kind() == "scoped_use_list" && p.child_by_field_name("path") == Some(node))
            || (p.kind() == "use_wildcard"
                && node_text(p, bytes).trim_start().starts_with("super")))
    {
        rewrite_rust_super_prefix(
            node.start_byte(),
            node.end_byte(),
            node.start_position().row + 1,
            1,
            inline_depth,
            om,
            from_norm,
            bytes,
            edits,
            conflicts,
        );
        return;
    }

    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        collect_moved_rust_super_edits(ch, inline_depth, om, from_norm, bytes, edits, conflicts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refactor::plan_refactor;
    use crate::refactor::tests::write_file;

    fn rust_mod(segments: &[&str]) -> RustModPath {
        RustModPath {
            crate_src_dir: "src".into(),
            pkg_ident: Some("demo".into()),
            segments: segments.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn rewrite_moved_file_contents_rewrites_chained_super_prefixes() {
        let src = "\
use super::sibling;
use super::super::bar;
use super::super::super::root_item;
use super::super::{baz, qux};
use super::super::*;

pub fn call() -> super::super::MyType {
    super::super::bar()
}

#[cfg(test)]
mod tests {
    use super::call;
    use super::super::sibling;
}
";
        let old_mod = rust_mod(&["a", "b", "c"]);
        let new_mod = rust_mod(&["x", "c"]);
        let mut conflicts = Vec::new();
        let rewritten = rewrite_moved_file_contents(
            Some(CodeLang::Rust),
            src,
            "src/a/b/c.rs",
            "src/x/c.rs",
            Some(&old_mod),
            Some(&new_mod),
            &mut conflicts,
        )
        .unwrap();
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert!(
            rewritten.contains("use crate::a::b::sibling;"),
            "{rewritten}"
        );
        assert!(rewritten.contains("use crate::a::bar;"), "{rewritten}");
        assert!(rewritten.contains("use crate::root_item;"), "{rewritten}");
        assert!(
            rewritten.contains("use crate::a::{baz, qux};"),
            "{rewritten}"
        );
        assert!(rewritten.contains("use crate::a::*;"), "{rewritten}");
        assert!(
            rewritten.contains("pub fn call() -> crate::a::MyType {\n    crate::a::bar()\n}"),
            "{rewritten}"
        );
        assert!(rewritten.contains("use super::call;"), "{rewritten}");
        assert!(
            rewritten.contains("    use crate::a::b::sibling;"),
            "{rewritten}"
        );
        assert!(
            !rewritten.contains("::super::"),
            "must never produce crate::<parent>::super::*: {rewritten}"
        );
    }

    #[test]
    fn rewrite_moved_file_contents_flags_super_depth_overflow() {
        let src = "use super::super::super::too_deep;\n";
        let old_mod = rust_mod(&["a", "b"]);
        let new_mod = rust_mod(&["x", "b"]);
        let mut conflicts = Vec::new();
        let rewritten = rewrite_moved_file_contents(
            Some(CodeLang::Rust),
            src,
            "src/a/b.rs",
            "src/x/b.rs",
            Some(&old_mod),
            Some(&new_mod),
            &mut conflicts,
        )
        .unwrap();
        assert_eq!(rewritten, src);
        assert!(
            conflicts.iter().any(|c| c.kind == "invalid_super_path"),
            "expected invalid_super_path conflict: {conflicts:?}"
        );
    }

    #[test]
    fn visibility_check_allows_identity_when_parent_has_private_id() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"vis_id\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write_file(t.path(), "src/lib.rs", "pub mod sub;\npub mod other;\n");
        write_file(
            t.path(),
            "src/sub/mod.rs",
            "pub mod child;\nfn id() -> u32 { 1 }\npub fn foo() {}\npub fn identity(x: u32) -> u32 { x + id() }\n",
        );
        write_file(
            t.path(),
            "src/sub/child.rs",
            "use super::{foo, identity};\npub fn run() -> u32 { foo(); identity(2) }\n",
        );
        write_file(t.path(), "src/other/mod.rs", "");

        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Move,
            "src/sub/child.rs",
            "src/other/child.rs",
        )
        .unwrap();
        assert!(
            plan.safe,
            "expected move with `use super::{{foo, identity}}` to succeed, got conflicts: {:?}",
            plan.conflicts
        );
    }

    #[test]
    fn visibility_check_blocks_private_id_via_ast_use_and_path() {
        for child_src in [
            "use super::{foo, id};\npub fn run() -> u32 { foo(); id() }\n",
            "use super::id as my_id;\npub fn run() -> u32 { my_id() }\n",
            "pub fn run() -> u32 { super::id() }\n",
        ] {
            let t = tempfile::tempdir().unwrap();
            write_file(
                t.path(),
                "Cargo.toml",
                "[package]\nname = \"vis_id_block\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            );
            write_file(t.path(), "src/lib.rs", "pub mod sub;\npub mod other;\n");
            write_file(
                t.path(),
                "src/sub/mod.rs",
                "pub mod child;\nfn id() -> u32 { 1 }\npub fn foo() {}\n",
            );
            write_file(t.path(), "src/sub/child.rs", child_src);
            write_file(t.path(), "src/other/mod.rs", "");

            let db = t.path().join("code.db");
            crate::index(t.path(), &db).unwrap();

            let plan = plan_refactor(
                Some(&db),
                t.path(),
                RefactorKind::Move,
                "src/sub/child.rs",
                "src/other/child.rs",
            )
            .unwrap();
            assert!(
                !plan.safe
                    && plan
                        .conflicts
                        .iter()
                        .any(|c| c.kind == "visibility_conflict"),
                "expected visibility_conflict for `{child_src}`, got: {:?}",
                plan.conflicts
            );
        }
    }
}
