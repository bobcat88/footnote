use super::graph::{read_live_file_with_guard, validate_repo_path_with_guard};
use super::{
    BTreeMap, BTreeSet, CodeLang, Context, FileAction, FilePlan, GraphData, HashMap, HashSet,
    ImportBinding, ImportMatchCtx, LiveFile, Node, ParseDepthExceeded, ParseFailure, PlanFileCache,
    REFACTOR_PLAN_VERSION, RefactorConflict, RefactorKind, RefactorPlan, Result, TextEdit, Tree,
    bail, blocked_plan, collect_file_declarations, collect_rust_use_def_refs, dir_of,
    is_top_decl_kind, node_text, normalize_repo_path, parse_tree, resolve_relative_js_import,
    strip_js_ext, validate_non_overlapping_edits, walk_ast,
};
use std::path::Path;

// ---------------------------------------------------------------------------
// Rust Crate / Module Layout & Import Resolution Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct RustCrate {
    /// Directory containing Cargo.toml (or "" for repo root), without trailing slash.
    pub(super) root_dir: String,
    /// `src` directory path relative to repo root (`"src"` or `"crates/foo/src"`).
    pub(super) src_dir: String,
    /// Crate identifier (package name with `-` replaced by `_`), if known from Cargo.toml.
    pub(super) pkg_ident: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RustModPath {
    pub(super) crate_src_dir: String,
    pub(super) pkg_ident: Option<String>,
    pub(super) segments: Vec<String>,
    pub(super) parent_file: Option<String>,
}

pub(super) fn discover_rust_crates(root: &Path, files: &[String]) -> Vec<RustCrate> {
    discover_rust_crates_with_guard(&crate::read::GuardCtx::new(root), files)
}

pub(super) fn discover_rust_crates_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    files: &[String],
) -> Vec<RustCrate> {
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
        let pkg_ident = guard
            .read(&manifest_rel)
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

pub(super) fn parse_cargo_pkg_name(toml_text: &str) -> Option<String> {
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

pub(super) fn rust_crate_for_file<'a>(crates: &'a [RustCrate], rel: &str) -> Option<&'a RustCrate> {
    crates.iter().find(|c| {
        if c.root_dir.is_empty() {
            true
        } else {
            rel == c.root_dir || rel.starts_with(&format!("{}/", c.root_dir))
        }
    })
}

pub(super) fn rust_module_path(crates: &[RustCrate], rel: &str) -> Option<RustModPath> {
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

pub(super) fn find_rust_parent_files(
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

pub(super) fn extend_rust_path_segs(node: Node<'_>, bytes: &[u8], out: &mut Vec<String>) {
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

pub(super) fn flatten_rust_path_nodes<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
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
/// to `(crate_src_dir, absolute_module_segments)`.
pub(super) fn resolve_rust_segs(
    segs: &[String],
    file_mod: Option<&RustModPath>,
    importer_crate: Option<&RustCrate>,
) -> Option<(String, Vec<String>)> {
    if segs.is_empty() {
        return None;
    }
    let first = segs[0].as_str();
    if first == "crate" {
        let src_dir = file_mod
            .map(|fm| fm.crate_src_dir.clone())
            .or_else(|| importer_crate.map(|c| c.src_dir.clone()))?;
        return Some((src_dir, segs[1..].to_vec()));
    }
    if importer_crate
        .and_then(|c| c.pkg_ident.as_deref())
        .is_some_and(|p| p == first)
    {
        let src_dir = importer_crate?.src_dir.clone();
        return Some((src_dir, segs[1..].to_vec()));
    }
    if first == "self" {
        let fm = file_mod?;
        let mut base = fm.segments.clone();
        base.extend(segs[1..].iter().cloned());
        return Some((fm.crate_src_dir.clone(), base));
    }
    if first == "super" {
        let fm = file_mod?;
        let mut base = fm.segments.clone();
        let mut idx = 0;
        while idx < segs.len() && segs[idx] == "super" {
            if base.is_empty() {
                return None;
            }
            base.pop();
            idx += 1;
        }
        base.extend(segs[idx..].iter().cloned());
        return Some((fm.crate_src_dir.clone(), base));
    }
    // Unqualified child path from crate root (`use foo::bar;` inside src/lib.rs or src/main.rs).
    if let Some(fm) = file_mod {
        let mut base = fm.segments.clone();
        base.extend(segs.iter().cloned());
        return Some((fm.crate_src_dir.clone(), base));
    }
    None
}

pub(super) fn resolved_matches_mod(
    resolved: Option<&(String, Vec<String>)>,
    target: &RustModPath,
) -> bool {
    resolved.is_some_and(|(src, segs)| {
        src == &target.crate_src_dir && segs.as_slice() == target.segments.as_slice()
    })
}

pub(super) fn resolved_in_or_under_mod(
    resolved: Option<&(String, Vec<String>)>,
    target: &RustModPath,
) -> bool {
    resolved.is_some_and(|(src, segs)| {
        src == &target.crate_src_dir
            && (segs.as_slice() == target.segments.as_slice()
                || (segs.len() > target.segments.len()
                    && segs[..segs.len() - 1] == target.segments[..]))
    })
}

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

    // 2. Check if `from_live` itself calls/imports `super::...` items that are `pub(super)` or private in old parent.
    for parent_file in find_rust_parent_files(root, crates, old_mod, &graph.files) {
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

/// Detect directed import cycles involving `to_norm` in the projected post-refactor import graph.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn check_import_cycle_after_rewrite(
    root: &Path,
    cache: &mut PlanFileCache,
    files: &[String],
    spec: &TransferSpec<'_>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    check_import_cycle_after_rewrite_with_guard(
        &crate::read::GuardCtx::new(root),
        cache,
        files,
        spec,
        conflicts,
    );
}

pub(super) fn check_import_cycle_after_rewrite_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    cache: &mut PlanFileCache,
    files: &[String],
    spec: &TransferSpec<'_>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let crates = spec.crates;
    let from_norm = spec.from_norm;
    let to_norm = spec.to_norm;
    let is_dissolve = spec.is_dissolve;
    let mod_to_file: HashMap<(String, Vec<String>), String> = files
        .iter()
        .filter_map(|f| {
            rust_module_path(crates, f).map(|m| ((m.crate_src_dir, m.segments), f.clone()))
        })
        .collect();
    let js_set: HashSet<&str> = files.iter().map(String::as_str).collect();
    let py_set: HashSet<&str> = files
        .iter()
        .filter(|f| f.ends_with(".py"))
        .map(String::as_str)
        .collect();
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
        let Some(cached) = cache.get_with_guard(guard, f, lang) else {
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
                            if let Some((crate_src, abs)) =
                                resolve_rust_segs(&segs, file_mod.as_ref(), imp_crate)
                            {
                                // Check full path or parent module if path points to item inside module.
                                let target_file = mod_to_file
                                    .get(&(crate_src.clone(), abs.clone()))
                                    .or_else(|| {
                                        (abs.len() >= 2)
                                            .then(|| (crate_src, abs[..abs.len() - 1].to_vec()))
                                            .and_then(|k| mod_to_file.get(&k))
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
                        let tf = resolve_python_from_in_files(dir, mtxt, |c| py_set.contains(c))
                            .or_else(|| py_to_file.get(mtxt).cloned());
                        if let Some(tf) = tf {
                            let dst = remap(tf);
                            if !(is_dissolve && dst == src) && dst != src {
                                edges.entry(src.clone()).or_default().insert(dst);
                            }
                        }
                        // Also resolve `from . import mod` / `from pkg import submod` to submodule files.
                        let mut cur = node.walk();
                        for ch in node.children(&mut cur) {
                            if ch == mnode {
                                continue;
                            }
                            let imp_name = if ch.kind() == "dotted_name" {
                                Some(node_text(ch, live.bytes()))
                            } else if ch.kind() == "aliased_import" {
                                ch.child_by_field_name("name")
                                    .map(|n| node_text(n, live.bytes()))
                            } else {
                                None
                            };
                            if let Some(name) = imp_name {
                                let sub_spec = if mtxt.ends_with('.') {
                                    format!("{mtxt}{name}")
                                } else {
                                    format!("{mtxt}.{name}")
                                };
                                let sub_tf = resolve_python_from_in_files(dir, &sub_spec, |c| {
                                    py_set.contains(c)
                                })
                                .filter(|cand| py_set.contains(cand.as_str()))
                                .or_else(|| py_to_file.get(&sub_spec).cloned());
                                if let Some(tf) = sub_tf {
                                    let dst = remap(tf);
                                    if !(is_dissolve && dst == src) && dst != src {
                                        edges.entry(src.clone()).or_default().insert(dst);
                                    }
                                }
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

pub(super) fn find_cycle_from(
    edges: &BTreeMap<String, BTreeSet<String>>,
    start: &str,
) -> Option<Vec<String>> {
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

pub(super) fn extract_rust_use_targets(
    node: Node<'_>,
    bytes: &[u8],
    prefix: &[String],
) -> Vec<Vec<String>> {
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
                                edits.push(node_text_edit(n, bytes, replacement.clone()));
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

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn rewrite_workspace_imports(
    root: &Path,
    cache: &mut PlanFileCache,
    canon_root: &Path,
    files: &[String],
    spec: &TransferSpec<'_>,
    out: &mut TransferOutputs<'_>,
) -> Result<()> {
    let guard = crate::read::GuardCtx::new(root);
    rewrite_workspace_imports_with_guard(&guard, root, cache, canon_root, files, spec, out)
}

pub(super) fn rewrite_workspace_imports_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    cache: &mut PlanFileCache,
    canon_root: &Path,
    files: &[String],
    spec: &TransferSpec<'_>,
    out: &mut TransferOutputs<'_>,
) -> Result<()> {
    let crates = spec.crates;
    let from_norm = spec.from_norm;
    let to_norm = spec.to_norm;
    let old_mod = spec.old_mod;
    let new_mod = spec.new_mod;
    let is_dissolve = spec.is_dissolve;
    let edits_by_file = &mut *out.edits_by_file;
    let shas = &mut *out.shas;
    let conflicts = &mut *out.conflicts;
    let from_dot = python_module_name(from_norm);
    let to_dot = python_module_name(to_norm);

    for f in files {
        if f == from_norm || (is_dissolve && f == to_norm) {
            continue;
        }
        let Some(lang) = CodeLang::from_path(f) else {
            continue;
        };

        // Stage 1: Validate and load cached live file + parsed AST.
        let Some((live, tree)) =
            load_cached_file_for_rewrite(guard, root, canon_root, cache, f, lang)?
        else {
            continue;
        };

        // Stage 2: Dispatch per-language import rewriter.
        let file_edits = match lang {
            CodeLang::Rust => {
                rewrite_rust_imports(f, tree.root_node(), live.bytes(), crates, old_mod, new_mod)
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => rewrite_ts_imports(
                f,
                tree.root_node(),
                live.bytes(),
                from_norm,
                to_norm,
                conflicts,
            ),
            CodeLang::Python => rewrite_python_imports(
                f,
                tree.root_node(),
                live.bytes(),
                from_norm,
                to_norm,
                &from_dot,
                &to_dot,
            ),
            CodeLang::Go | CodeLang::Java => Vec::new(),
        };

        // Stage 3: Record file precondition SHA-256 and edits.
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

pub(super) fn load_cached_file_for_rewrite<'a>(
    guard: &crate::read::GuardCtx<'_>,
    root: &Path,
    canon_root: &Path,
    cache: &'a mut PlanFileCache,
    path: &str,
    lang: CodeLang,
) -> Result<Option<(&'a LiveFile, &'a Tree)>> {
    if validate_repo_path_with_guard(guard, root, canon_root, path, true).is_err() {
        return Ok(None);
    }
    let Some(cached) = cache.get_with_guard(guard, path, lang) else {
        return Ok(None);
    };
    let tree = match &cached.tree {
        Ok(tree) => tree,
        Err(ParseFailure::Depth(deep_path)) => {
            return Err(ParseDepthExceeded {
                path: deep_path.clone(),
            }
            .into());
        }
        Err(ParseFailure::Other(msg)) => bail!("{msg}"),
    };
    Ok(Some((&cached.live, tree)))
}

pub(super) fn rewrite_rust_imports(
    importer_path: &str,
    root: Node<'_>,
    bytes: &[u8],
    crates: &[RustCrate],
    old_mod: Option<&RustModPath>,
    new_mod: Option<&RustModPath>,
) -> Vec<TextEdit> {
    let (Some(om), Some(nm)) = (old_mod, new_mod) else {
        return Vec::new();
    };
    let mut file_edits = Vec::new();
    let file_mod = rust_module_path(crates, importer_path);
    let crate_ref = rust_crate_for_file(crates, importer_path);
    let mut module_aliases: HashSet<String> = HashSet::new();

    let rw_ctx = RustModRewriteCtx {
        bytes,
        old_mod: om,
        new_mod: nm,
        file_mod: file_mod.as_ref(),
        crate_ref,
    };

    // First pass: rewrite `use` statements and record any unaliased `use crate::old_mod;` bindings.
    walk_ast(root, |node| {
        if node.kind() == "use_declaration"
            && let Some(arg) = node.child_by_field_name("argument")
        {
            if !try_split_grouped_rust_use(node, arg, &rw_ctx, &mut module_aliases, &mut file_edits)
            {
                rewrite_rust_use_mod_prefix(
                    arg,
                    &[],
                    &rw_ctx,
                    &mut module_aliases,
                    &mut file_edits,
                );
            }
            return false;
        }
        if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
            && !node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
        {
            rewrite_rust_path_mod_prefix(node, &rw_ctx, &mut file_edits);
            return false;
        }
        true
    });

    // If file imported whole module `use crate::old_mod;` unaliased AND last segment changed (`old_mod -> new_mod`),
    // update qualified `old_mod::foo` calls across file too!
    if !module_aliases.is_empty()
        && om.segments.last() != nm.segments.last()
        && let Some(nl) = nm.segments.last()
    {
        rewrite_rust_module_alias_refs(root, bytes, &module_aliases, nl, &mut file_edits);
    }
    file_edits
}

pub(super) fn rewrite_rust_module_alias_refs(
    root: Node<'_>,
    bytes: &[u8],
    module_aliases: &HashSet<String>,
    new_last: &str,
    file_edits: &mut Vec<TextEdit>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "use_declaration" {
            continue;
        }
        if matches!(node.kind(), "scoped_identifier" | "scoped_type_identifier")
            && !node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"))
        {
            let mut nodes = Vec::new();
            flatten_rust_path_nodes(node, &mut nodes);
            if let Some(first) = nodes.first()
                && module_aliases.contains(node_text(*first, bytes))
            {
                let sb = first.start_byte();
                let eb = first.end_byte();
                if !file_edits
                    .iter()
                    .any(|e| e.start_byte == sb && e.end_byte == eb)
                {
                    file_edits.push(node_text_edit(*first, bytes, new_last.to_string()));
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

pub(super) fn rewrite_ts_imports(
    importer_path: &str,
    root: Node<'_>,
    bytes: &[u8],
    from_norm: &str,
    to_norm: &str,
    conflicts: &mut Vec<RefactorConflict>,
) -> Vec<TextEdit> {
    let mut file_edits = Vec::new();
    let imp_dir = dir_of(importer_path);
    for src in js_import_sources(root) {
        let raw = strip_quotes(node_text(src, bytes));
        if let Some(hit) = resolve_relative_js_import(importer_path, raw, |c| c == from_norm) {
            let target = retarget_js_specifier(raw, hit.wrote_ext, from_norm, to_norm);
            let rel_spec = make_relative_specifier(imp_dir, &target);
            file_edits.push(quoted_js_text_edit(src, bytes, &rel_spec));
        }
    }
    // `import("./a")` / `require("./a")` cannot be rewritten safely (the argument is an expression), so
    // report them rather than leave a broken reference.
    for src in js_dynamic_import_sources(root, bytes) {
        let raw = strip_quotes(node_text(src, bytes));
        if resolve_relative_js_import(importer_path, raw, |c| c == from_norm).is_some() {
            conflicts.push(RefactorConflict::at(
                "dynamic_import",
                importer_path,
                Some(src.start_position().row + 1),
                format!(
                    "dynamic import or require of `{raw}` names `{from_norm}`, which this refactor moves; update it by hand"
                ),
            ));
        }
    }
    file_edits
}

pub(super) fn rewrite_python_imports(
    importer_path: &str,
    root: Node<'_>,
    bytes: &[u8],
    from_norm: &str,
    to_norm: &str,
    from_dot: &str,
    to_dot: &str,
) -> Vec<TextEdit> {
    let mut file_edits = Vec::new();
    let imp_dir = importer_path.rsplit_once('/').map_or("", |(d, _)| d);
    let mut unaliased_dotted = false;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" => {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if ch.kind() == "dotted_name" && node_text(ch, bytes) == from_dot {
                        unaliased_dotted = true;
                        file_edits.push(node_text_edit(ch, bytes, to_dot.to_string()));
                    } else if ch.kind() == "aliased_import"
                        && let Some(nn) = ch.child_by_field_name("name")
                        && node_text(nn, bytes) == from_dot
                    {
                        file_edits.push(node_text_edit(nn, bytes, to_dot.to_string()));
                    }
                }
            }
            "import_from_statement" => {
                if let Some(mnode) = node.child_by_field_name("module_name") {
                    let mtxt = node_text(mnode, bytes);
                    let resolved = resolve_python_from_in_files(imp_dir, mtxt, |c| c == from_norm);
                    if mtxt == from_dot || resolved.as_deref() == Some(from_norm) {
                        let new_mod_txt = if mtxt.starts_with('.') {
                            make_python_relative_import(imp_dir, to_norm)
                        } else {
                            to_dot.to_string()
                        };
                        file_edits.push(node_text_edit(mnode, bytes, new_mod_txt));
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
    if unaliased_dotted && from_dot != to_dot {
        walk_ast(root, |node| {
            if matches!(node.kind(), "import_statement" | "import_from_statement") {
                return false;
            }
            if node.kind() == "attribute" && node_text(node, bytes) == from_dot {
                file_edits.push(node_text_edit(node, bytes, to_dot.to_string()));
                return false;
            }
            true
        });
    }
    file_edits
}

pub(super) fn try_split_grouped_rust_use(
    use_node: Node<'_>,
    arg: Node<'_>,
    ctx: &RustModRewriteCtx<'_>,
    module_aliases: &mut HashSet<String>,
    out: &mut Vec<TextEdit>,
) -> bool {
    if !matches!(arg.kind(), "scoped_use_list" | "use_list") {
        return false;
    }
    let bytes = ctx.bytes;
    let (kept, extracted) = split_rust_use_node(arg, &[], ctx, module_aliases);
    if extracted.is_empty() {
        return false;
    }
    let vis_prefix = use_node
        .children(&mut use_node.walk())
        .find(|c| c.kind() == "visibility_modifier")
        .map(|v| format!("{} ", node_text(v, bytes)))
        .unwrap_or_default();
    let line_start = bytes[..use_node.start_byte()]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |p| p + 1);
    let indent = std::str::from_utf8(&bytes[line_start..use_node.start_byte()])
        .unwrap_or("")
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect::<String>();
    let eol = if bytes.windows(2).any(|w| w == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = Vec::new();
    if let Some(k) = kept {
        lines.push(format!("{vis_prefix}use {k};"));
    }
    for ext in extracted {
        if lines.is_empty() {
            lines.push(format!("{vis_prefix}use {ext};"));
        } else {
            lines.push(format!("{indent}{vis_prefix}use {ext};"));
        }
    }
    out.push(node_text_edit(use_node, bytes, lines.join(eol)));
    true
}

pub(super) fn split_rust_use_node(
    node: Node<'_>,
    prefix: &[String],
    ctx: &RustModRewriteCtx<'_>,
    module_aliases: &mut HashSet<String>,
) -> (Option<String>, Vec<String>) {
    let bytes = ctx.bytes;
    let new_mod_path = || {
        format_rust_mod_replacement(
            &[String::from("crate")],
            &[],
            ctx.new_mod,
            ctx.file_mod,
            ctx.crate_ref,
        )
    };
    match node.kind() {
        "scoped_use_list" => {
            let Some(p) = node.child_by_field_name("path") else {
                return (Some(node_text(node, bytes).to_string()), vec![]);
            };
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(p, bytes, &mut segs);
            if resolved_matches_mod(
                resolve_rust_segs(&segs, ctx.file_mod, ctx.crate_ref).as_ref(),
                ctx.old_mod,
            ) {
                if prefix.is_empty() {
                    return (Some(node_text(node, bytes).to_string()), vec![]);
                }
                let list_txt = node
                    .child_by_field_name("list")
                    .map(|l| node_text(l, bytes))
                    .unwrap_or("{}");
                return (None, vec![format!("{}::{list_txt}", new_mod_path())]);
            }
            let Some(list) = node.child_by_field_name("list") else {
                return (Some(node_text(node, bytes).to_string()), vec![]);
            };
            let mut kept_items = Vec::new();
            let mut extracted = Vec::new();
            let mut cur = list.walk();
            for ch in list.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    let (k, ext) = split_rust_use_node(ch, &segs, ctx, module_aliases);
                    if let Some(s) = k {
                        kept_items.push(s);
                    }
                    extracted.extend(ext);
                }
            }
            if extracted.is_empty() {
                return (Some(node_text(node, bytes).to_string()), vec![]);
            }
            let kept = if kept_items.is_empty() {
                None
            } else {
                Some(format!(
                    "{}::{{{}}}",
                    node_text(p, bytes),
                    kept_items.join(", ")
                ))
            };
            (kept, extracted)
        }
        "use_list" => {
            let mut kept_items = Vec::new();
            let mut extracted = Vec::new();
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    let (k, ext) = split_rust_use_node(ch, prefix, ctx, module_aliases);
                    if let Some(s) = k {
                        kept_items.push(s);
                    }
                    extracted.extend(ext);
                }
            }
            if extracted.is_empty() {
                return (Some(node_text(node, bytes).to_string()), vec![]);
            }
            let kept = if kept_items.is_empty() {
                None
            } else {
                Some(format!("{{{}}}", kept_items.join(", ")))
            };
            (kept, extracted)
        }
        "use_as_clause" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut segs = prefix.to_vec();
                extend_rust_path_segs(p, bytes, &mut segs);
                for split in 1..=segs.len() {
                    if resolved_matches_mod(
                        resolve_rust_segs(&segs[..split], ctx.file_mod, ctx.crate_ref).as_ref(),
                        ctx.old_mod,
                    ) && !prefix.is_empty()
                    {
                        let alias = node
                            .child_by_field_name("alias")
                            .map(|a| node_text(a, bytes))
                            .unwrap_or("");
                        let base = new_mod_path();
                        let path_str = if split < segs.len() {
                            format!("{base}::{}", segs[split..].join("::"))
                        } else {
                            base
                        };
                        return (None, vec![format!("{path_str} as {alias}")]);
                    }
                }
            }
            (Some(node_text(node, bytes).to_string()), vec![])
        }
        "use_wildcard" => {
            if !prefix.is_empty() {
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
                for split in 1..=segs.len() {
                    if resolved_matches_mod(
                        resolve_rust_segs(&segs[..split], ctx.file_mod, ctx.crate_ref).as_ref(),
                        ctx.old_mod,
                    ) {
                        let base = new_mod_path();
                        let path_str = if split < segs.len() {
                            format!("{base}::{}::*", segs[split..].join("::"))
                        } else {
                            format!("{base}::*")
                        };
                        return (None, vec![path_str]);
                    }
                }
            }
            (Some(node_text(node, bytes).to_string()), vec![])
        }
        "scoped_identifier" | "identifier" => {
            let mut segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut segs);
            if !prefix.is_empty() {
                for split in 1..=segs.len() {
                    if resolved_matches_mod(
                        resolve_rust_segs(&segs[..split], ctx.file_mod, ctx.crate_ref).as_ref(),
                        ctx.old_mod,
                    ) {
                        if split == segs.len()
                            && let Some(last) = segs.last()
                        {
                            module_aliases.insert(last.clone());
                        }
                        let base = new_mod_path();
                        let path_str = if split < segs.len() {
                            format!("{base}::{}", segs[split..].join("::"))
                        } else {
                            base
                        };
                        return (None, vec![path_str]);
                    }
                }
            }
            (Some(node_text(node, bytes).to_string()), vec![])
        }
        _ => (Some(node_text(node, bytes).to_string()), vec![]),
    }
}

pub(super) fn rewrite_rust_use_mod_prefix(
    node: Node<'_>,
    prefix: &[String],
    ctx: &RustModRewriteCtx<'_>,
    module_aliases: &mut HashSet<String>,
    out: &mut Vec<TextEdit>,
) {
    let bytes = ctx.bytes;
    match node.kind() {
        "scoped_use_list" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut nodes = Vec::new();
                flatten_rust_path_nodes(p, &mut nodes);
                let mut segs = prefix.to_vec();
                extend_rust_path_segs(p, bytes, &mut segs);
                if try_rewrite_rust_nodes_prefix(&nodes, prefix, ctx, out) {
                    return;
                }
                if let Some(list) = node.child_by_field_name("list") {
                    let mut cur = list.walk();
                    for ch in list.children(&mut cur) {
                        if !matches!(ch.kind(), "{" | "}" | ",") {
                            rewrite_rust_use_mod_prefix(ch, &segs, ctx, module_aliases, out);
                        }
                    }
                }
            }
        }
        "use_list" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if !matches!(ch.kind(), "{" | "}" | ",") {
                    rewrite_rust_use_mod_prefix(ch, prefix, ctx, module_aliases, out);
                }
            }
        }
        "use_as_clause" => {
            if let Some(p) = node.child_by_field_name("path") {
                let mut nodes = Vec::new();
                flatten_rust_path_nodes(p, &mut nodes);
                let _ = try_rewrite_rust_nodes_prefix(&nodes, prefix, ctx, out);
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
                    let _ = try_rewrite_rust_nodes_prefix(&nodes, prefix, ctx, out);
                }
            }
        }
        "scoped_identifier" | "identifier" => {
            let mut nodes = Vec::new();
            flatten_rust_path_nodes(node, &mut nodes);
            let mut full_segs = prefix.to_vec();
            extend_rust_path_segs(node, bytes, &mut full_segs);
            if resolved_matches_mod(
                resolve_rust_segs(&full_segs, ctx.file_mod, ctx.crate_ref).as_ref(),
                ctx.old_mod,
            ) && let Some(last) = full_segs.last()
            {
                module_aliases.insert(last.clone());
            }
            let _ = try_rewrite_rust_nodes_prefix(&nodes, prefix, ctx, out);
        }
        _ => {}
    }
}

pub(super) fn rewrite_rust_path_mod_prefix(
    node: Node<'_>,
    ctx: &RustModRewriteCtx<'_>,
    out: &mut Vec<TextEdit>,
) {
    let mut nodes = Vec::new();
    flatten_rust_path_nodes(node, &mut nodes);
    let _ = try_rewrite_rust_nodes_prefix(&nodes, &[], ctx, out);
}

pub(super) fn try_rewrite_rust_nodes_prefix(
    nodes: &[Node<'_>],
    outer_prefix: &[String],
    ctx: &RustModRewriteCtx<'_>,
    out: &mut Vec<TextEdit>,
) -> bool {
    let bytes = ctx.bytes;
    let old_mod = ctx.old_mod;
    let new_mod = ctx.new_mod;
    let file_mod = ctx.file_mod;
    let crate_ref = ctx.crate_ref;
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
        if resolved_matches_mod(
            resolve_rust_segs(&combined, file_mod, crate_ref).as_ref(),
            old_mod,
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

pub(super) fn format_rust_mod_replacement(
    local_prefix: &[String],
    outer_prefix: &[String],
    new_mod: &RustModPath,
    file_mod: Option<&RustModPath>,
    crate_ref: Option<&RustCrate>,
) -> String {
    if !outer_prefix.is_empty()
        && let Some(fm) = file_mod
        && resolve_rust_segs(outer_prefix, Some(fm), crate_ref)
            .is_some_and(|(src, segs)| src == fm.crate_src_dir && segs.is_empty())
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

pub(super) fn strip_quotes(s: &str) -> &str {
    s.trim().trim_matches('"').trim_matches('\'')
}

/// Every static module source of a JS/TS tree, in document order: the string of `import ... from 'x'`, `import 'x'` and of a
/// re-export `export ... from 'x'` / `export * from 'x'`. A plain `export const a = 1` has no `source`. Walks with a
/// `TreeCursor`, so depth costs no stack (`parse_tree` already bounds it, #518).
pub(super) fn js_import_sources(root: Node<'_>) -> Vec<Node<'_>> {
    collect_js_module_strings(root, &[], JsModuleScan::Static)
}

/// The string nodes of dynamic `import("x")` and `require("x")` calls that name their module statically, in document order.
pub(super) fn js_dynamic_import_sources<'t>(root: Node<'t>, bytes: &[u8]) -> Vec<Node<'t>> {
    collect_js_module_strings(root, bytes, JsModuleScan::Dynamic)
}

/// The first argument of dynamic `import(x)` / `require(x)` calls when it is not a plain string literal.
pub(super) fn js_dynamic_opaque_arguments<'t>(root: Node<'t>, bytes: &[u8]) -> Vec<Node<'t>> {
    collect_js_module_strings(root, bytes, JsModuleScan::DynamicOpaque)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum JsModuleScan {
    Static,
    Dynamic,
    DynamicOpaque,
}

pub(super) fn collect_js_module_strings<'t>(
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
pub(super) fn retarget_js_specifier(
    spec: &str,
    wrote_ext: bool,
    from_file: &str,
    to_file: &str,
) -> String {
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

pub(super) fn make_relative_specifier(from_dir: &str, target: &str) -> String {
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

pub(super) fn python_module_name(path: &str) -> String {
    let no_ext = path.strip_suffix(".py").unwrap_or(path);
    let trimmed = no_ext.strip_suffix("/__init__").unwrap_or(no_ext);
    trimmed.replace('/', ".")
}

pub(super) fn resolve_python_from(dir: &str, spec: &str) -> Option<String> {
    resolve_python_from_in_files(dir, spec, |_| false)
}

pub(super) fn resolve_python_from_in_files(
    dir: &str,
    spec: &str,
    mut exists: impl FnMut(&str) -> bool,
) -> Option<String> {
    let base = if !spec.starts_with('.') {
        spec.replace('.', "/")
    } else {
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
        parts.join("/")
    };
    let cand_py = format!("{base}.py");
    let cand_init = format!("{base}/__init__.py");
    if exists(&cand_init) && !exists(&cand_py) {
        Some(cand_init)
    } else {
        Some(cand_py)
    }
}

pub(super) fn make_python_relative_import(from_dir: &str, target_py: &str) -> String {
    let from_parts: Vec<&str> = if from_dir.is_empty() {
        vec![]
    } else {
        from_dir.split('/').collect()
    };
    let stripped = target_py.strip_suffix(".py").unwrap_or(target_py);
    let stripped = stripped
        .strip_suffix("/__init__")
        .or_else(|| (stripped == "__init__").then_some(""))
        .unwrap_or(stripped);
    let to_parts: Vec<&str> = if stripped.is_empty() {
        vec![]
    } else {
        stripped.split('/').collect()
    };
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

pub(super) fn apply_text_edits(text: &str, edits: Vec<TextEdit>) -> String {
    let raw = edits
        .into_iter()
        .map(|e| (e.start_byte, e.end_byte, e.new_text))
        .collect();
    apply_raw_replacements(text, raw)
}

pub(super) fn apply_raw_replacements(text: &str, mut edits: Vec<(usize, usize, String)>) -> String {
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
