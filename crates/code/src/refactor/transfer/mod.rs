//! Move and dissolve refactor planning, validation, and orchestration.

mod rewrite;
mod rust_mods;

pub(super) use rewrite::{node_text_edit, quoted_js_text_edit};

use self::rewrite::{
    prepare_dissolved_body, remove_self_dissolved_js_refs, remove_self_dissolved_python_refs,
    remove_self_dissolved_rust_refs, rewrite_moved_file_contents, rewrite_moved_tree_contents,
};
use self::rust_mods::{
    check_rust_cross_boundary_visibility, has_rust_child_modules, plan_rust_mod_updates_on_move,
    remove_dissolved_rust_mod_decls,
};
use super::cycle::check_import_cycle_after_rewrite_with_guard;
use super::decls::has_non_import_def;
use super::graph::{read_live_file_with_guard, validate_repo_path_with_guard};
use super::imports::rewrite_workspace_imports_with_guard;
use super::rust_mod::{
    RustCrate, RustModPath, discover_rust_crates_with_guard, rust_crate_for_file, rust_module_path,
};
use super::{
    BTreeMap, CodeLang, Context, FileAction, FilePlan, GraphData, HashMap, LiveFile, PlanFileCache,
    PyWorkspaceCtx, REFACTOR_PLAN_VERSION, RefactorConflict, RefactorKind, RefactorPlan, Result,
    TextEdit, Tree, TsConfigMap, blocked_plan, collect_file_declarations,
    load_tsconfigs_with_guard, validate_non_overlapping_edits,
};
use std::path::Path;
use std::rc::Rc;

pub(super) struct TransferContext {
    pub(super) crates: Vec<RustCrate>,
    pub(super) old_mod: Option<RustModPath>,
    pub(super) new_mod: Option<RustModPath>,
    pub(super) tsconfigs: TsConfigMap,
    pub(super) py_ctx: PyWorkspaceCtx,
    pub(super) plan_cache: PlanFileCache,
}

fn unsupported_transfer_lang_name(lang: CodeLang) -> Option<&'static str> {
    match lang {
        CodeLang::Go => Some("Go"),
        CodeLang::Java => Some("Java"),
        _ => None,
    }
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
    pub(super) tsconfigs: &'a TsConfigMap,
    pub(super) py_ctx: &'a PyWorkspaceCtx,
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
    pub(super) to_tree: &'a Tree,
    pub(super) to_bytes: &'a [u8],
    pub(super) from_norm: &'a str,
    pub(super) to_norm: &'a str,
    pub(super) old_mod: Option<&'a RustModPath>,
    pub(super) new_mod: Option<&'a RustModPath>,
    pub(super) crates: &'a [RustCrate],
    pub(super) tsconfigs: &'a TsConfigMap,
    pub(super) py_ctx: &'a PyWorkspaceCtx,
    pub(super) files: &'a [String],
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
    let tsconfigs = load_tsconfigs_with_guard(guard, &graph.files);
    let py_ctx = PyWorkspaceCtx::with_extra(&graph.files, from_norm);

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
            tsconfigs: &tsconfigs,
            py_ctx: &py_ctx,
            is_dissolve,
        },
        conflicts,
    );

    Ok(TransferContext {
        crates,
        old_mod,
        new_mod,
        tsconfigs,
        py_ctx,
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
    if let Some(lang_name) = from_lang
        .and_then(unsupported_transfer_lang_name)
        .or_else(|| to_lang.and_then(unsupported_transfer_lang_name))
    {
        conflicts.push(RefactorConflict::at(
            "unsupported_language",
            &from_norm,
            None,
            format!(
                "move is not supported for {lang_name} files (`{from_norm}`): package declarations, class names, and imports cannot be safely rewritten"
            ),
        ));
        return Ok(blocked_plan(
            RefactorKind::Move,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }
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

    // The source file is already read: cache it so the module checks below neither read nor parse it again.
    let from_live = Rc::new(from_live);
    let mut plan_cache = PlanFileCache::default();
    let from_file = from_lang.map(|lang| plan_cache.adopt(&from_norm, lang, Rc::clone(&from_live)));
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
        plan_cache,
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
    let parsed = from_file.as_ref().and_then(|f| f.tree.as_ref().ok());
    let moved_content = match (from_lang, parsed) {
        (Some(lang), Some(tree)) => rewrite_moved_tree_contents(
            lang,
            tree,
            &from_live.guarded.text,
            &from_norm,
            &to_norm,
            ctx.old_mod.as_ref(),
            ctx.new_mod.as_ref(),
            Some(&ctx.py_ctx),
            &mut conflicts,
        ),
        _ => rewrite_moved_file_contents(
            from_lang,
            &from_live.guarded.text,
            &from_norm,
            &to_norm,
            ctx.old_mod.as_ref(),
            ctx.new_mod.as_ref(),
            Some(&ctx.py_ctx),
            &mut conflicts,
        )?,
    };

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

    let summary_prefix = format!("move `{from_norm}` -> `{to_norm}`");
    finalize_transfer_plan(
        &guard,
        root,
        canon_root,
        &graph.files,
        &mut ctx,
        &to_norm,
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
        shas,
        conflicts,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_transfer_plan(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    canon_root: &Path,
    files: &[String],
    ctx: &mut TransferContext,
    to_norm: &str,
    meta: TransferPlanMeta<'_>,
    created_files: BTreeMap<String, String>,
    mut edits_by_file: BTreeMap<String, Vec<TextEdit>>,
    mut shas: HashMap<String, String>,
    mut conflicts: Vec<RefactorConflict>,
) -> Result<RefactorPlan> {
    rewrite_workspace_imports_with_guard(
        guard,
        root,
        &mut ctx.plan_cache,
        canon_root,
        files,
        &TransferSpec {
            from_norm: meta.from_norm,
            to_norm,
            old_mod: ctx.old_mod.as_ref(),
            new_mod: ctx.new_mod.as_ref(),
            crates: &ctx.crates,
            tsconfigs: &ctx.tsconfigs,
            py_ctx: &ctx.py_ctx,
            is_dissolve: meta.kind == RefactorKind::Dissolve,
        },
        &mut TransferOutputs {
            edits_by_file: &mut edits_by_file,
            shas: &mut shas,
            conflicts: &mut conflicts,
        },
    )?;

    if !conflicts.is_empty() {
        return Ok(blocked_plan(
            meta.kind,
            meta.root_str.to_string(),
            meta.target,
            meta.to,
            conflicts,
        ));
    }

    build_transfer_plan(meta, created_files, edits_by_file, &shas)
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

    let (lang, to_lang) = match (
        CodeLang::from_path(&from_norm),
        CodeLang::from_path(&to_norm),
    ) {
        (Some(fl), Some(tl)) if fl.same_family(tl) => (fl, tl),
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
    if let Some(lang_name) = unsupported_transfer_lang_name(lang) {
        conflicts.push(RefactorConflict::at(
            "unsupported_language",
            &from_norm,
            None,
            format!(
                "dissolve is not supported for {lang_name} files (`{from_norm}`): package declarations, class names, and imports cannot be safely rewritten"
            ),
        ));
        return Ok(blocked_plan(
            RefactorKind::Dissolve,
            root_str.to_string(),
            target,
            to,
            conflicts,
        ));
    }
    let from_live = Rc::new(from_live);
    let to_live = Rc::new(to_live);
    let from_file = plan_cache.adopt(&from_norm, lang, Rc::clone(&from_live));
    let to_file = plan_cache.adopt(&to_norm, to_lang, Rc::clone(&to_live));
    let from_tree = from_file.tree()?;
    // The dissolve reads the destination with the source's grammar; the cache keeps each file under its own.
    let reparsed = (to_lang != lang)
        .then(|| plan_cache.parse_text(lang, &to_live.guarded.rel_path, &to_live.guarded.text))
        .transpose()?;
    let to_tree = match &reparsed {
        Some(tree) => tree,
        None => to_file.tree()?,
    };

    // Stage 2: Check symbol collisions, child modules, Rust visibility, and import cycles.
    check_dissolve_name_collisions(
        &DissolveAstCtx {
            lang,
            from_norm: &from_norm,
            to_norm: &to_norm,
            from_tree,
            to_tree,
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

    match lang {
        CodeLang::Rust => {
            if let Some(om) = &ctx.old_mod {
                remove_self_dissolved_rust_refs(
                    to_tree,
                    to_live.bytes(),
                    om,
                    ctx.new_mod.as_ref(),
                    rust_crate_for_file(&ctx.crates, &to_norm),
                    edits_by_file.entry(to_norm.clone()).or_default(),
                );
            }
        }
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
            remove_self_dissolved_js_refs(
                &to_norm,
                &from_norm,
                to_tree,
                to_live.bytes(),
                from_tree,
                from_live.bytes(),
                &ctx.tsconfigs,
                &graph.files,
                edits_by_file.entry(to_norm.clone()).or_default(),
                &mut conflicts,
            );
        }
        CodeLang::Python => {
            remove_self_dissolved_python_refs(
                &to_norm,
                &from_norm,
                to_tree,
                to_live.bytes(),
                &ctx.py_ctx,
                edits_by_file.entry(to_norm.clone()).or_default(),
                &mut conflicts,
            );
        }
        CodeLang::Go | CodeLang::Java => {}
    }

    append_dissolved_body_edit(
        &DissolveBodyCtx {
            lang,
            from_tree,
            from_live: &from_live,
            to_tree,
            to_bytes: to_live.bytes(),
            from_norm: &from_norm,
            to_norm: &to_norm,
            old_mod: ctx.old_mod.as_ref(),
            new_mod: ctx.new_mod.as_ref(),
            crates: &ctx.crates,
            tsconfigs: &ctx.tsconfigs,
            py_ctx: &ctx.py_ctx,
            files: &graph.files,
        },
        &to_live,
        edits_by_file.entry(to_norm.clone()).or_default(),
        &mut conflicts,
    )?;

    let summary_prefix = format!("dissolve `{from_norm}` into `{to_norm}`");
    finalize_transfer_plan(
        &guard,
        root,
        canon_root,
        &graph.files,
        &mut ctx,
        &to_norm,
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
        shas,
        conflicts,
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

pub(super) fn append_dissolved_body_edit(
    ctx: &DissolveBodyCtx<'_>,
    to_live: &LiveFile,
    out: &mut Vec<TextEdit>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<()> {
    let eol = if to_live.guarded.text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let dissolved_body = prepare_dissolved_body(ctx, conflicts)?;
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
    Ok(())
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
            None,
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
            None,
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
