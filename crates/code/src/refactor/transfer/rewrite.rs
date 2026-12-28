//! Moved and dissolved source-file body rewriting for Rust, JS/TS, and Python.

use super::super::imports::{
    PyModuleResolution, PyWorkspaceCtx, apply_raw_replacements, apply_text_edits,
    js_dynamic_import_sources, js_dynamic_opaque_arguments, js_import_sources,
    make_python_relative_import, make_relative_specifier, resolve_python_from,
    resolve_python_from_in_files, strip_quotes,
};
use super::super::rust_mod::{
    RustCrate, RustModPath, RustUseLeaf, RustUseScopeAction, flatten_rust_path_nodes,
    rebuild_rust_use_tree, resolve_rust_segs, resolved_in_or_under_mod, resolved_matches_mod,
    rust_crate_for_file,
};
use super::super::{
    CodeLang, HashSet, JsAliasResolution, Node, ParseDepthExceeded, RefactorConflict, Result,
    TextEdit, Tree, dir_of, node_text, normalize_repo_path, parse_tree, resolve_js_import,
    walk_ast,
};
use super::DissolveBodyCtx;
use super::rust_mods::expand_to_full_line;

pub(super) fn quote_js_specifier(raw_quoted: &str, spec: &str) -> String {
    let quote = if raw_quoted.starts_with('\'') {
        '\''
    } else {
        '"'
    };
    format!("{quote}{spec}{quote}")
}

pub(in crate::refactor) fn node_text_edit(
    node: Node<'_>,
    bytes: &[u8],
    new_text: String,
) -> TextEdit {
    TextEdit {
        start_byte: node.start_byte(),
        end_byte: node.end_byte(),
        line: node.start_position().row + 1,
        old_text: node_text(node, bytes).to_string(),
        new_text,
    }
}

pub(in crate::refactor) fn quoted_js_text_edit(
    src: Node<'_>,
    bytes: &[u8],
    new_spec: &str,
) -> TextEdit {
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

#[allow(clippy::too_many_arguments)]
pub(super) fn rewrite_moved_file_contents(
    lang: Option<CodeLang>,
    text: &str,
    from_norm: &str,
    to_norm: &str,
    old_mod: Option<&RustModPath>,
    new_mod: Option<&RustModPath>,
    py_ctx: Option<&PyWorkspaceCtx>,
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
    Ok(rewrite_moved_tree_contents(
        lang, &tree, text, from_norm, to_norm, old_mod, new_mod, py_ctx, conflicts,
    ))
}

/// [`rewrite_moved_file_contents`] for a file already parsed: `tree` must be the parse of `text`.
#[allow(clippy::too_many_arguments)]
pub(super) fn rewrite_moved_tree_contents(
    lang: CodeLang,
    tree: &Tree,
    text: &str,
    from_norm: &str,
    to_norm: &str,
    old_mod: Option<&RustModPath>,
    new_mod: Option<&RustModPath>,
    py_ctx: Option<&PyWorkspaceCtx>,
    conflicts: &mut Vec<RefactorConflict>,
) -> String {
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
        CodeLang::Python => {
            let from_dir = dir_of(from_norm);
            let to_dir = dir_of(to_norm);
            if from_dir != to_dir {
                collect_python_relative_import_edits(
                    tree.root_node(),
                    bytes,
                    from_dir,
                    to_dir,
                    from_norm,
                    to_norm,
                    py_ctx,
                    &mut edits,
                    conflicts,
                );
            }
        }
        CodeLang::Go | CodeLang::Java => {}
    }

    apply_text_edits(text, edits)
}

pub(super) fn filter_rust_use_node(
    node: Node<'_>,
    prefix: &[String],
    bytes: &[u8],
    should_remove: &impl Fn(&[String]) -> bool,
) -> (Option<String>, bool) {
    let (kept, _, changed) = rebuild_rust_use_tree(
        node,
        prefix,
        bytes,
        &mut |_, _, _, segs| {
            if should_remove(segs) {
                RustUseScopeAction::Replace {
                    kept: None,
                    extracted: Vec::new(),
                    changed: true,
                }
            } else {
                RustUseScopeAction::Descend
            }
        },
        &mut |_, leaf| {
            let segs = match &leaf {
                RustUseLeaf::Plain { segs, .. }
                | RustUseLeaf::Alias { segs, .. }
                | RustUseLeaf::Glob { segs, .. } => segs,
            };
            should_remove(segs).then(|| (None, Vec::new()))
        },
    );
    (kept, changed)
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
    let from_dir = from_norm.rsplit_once('/').map_or("", |(d, _)| d);
    let to_dir = to_norm.rsplit_once('/').map_or("", |(d, _)| d);
    let crate_ref = rust_crate_for_file(crates, from_norm);
    let js_files: HashSet<&str> = ctx.files.iter().map(String::as_str).collect();

    if matches!(lang, CodeLang::Ts | CodeLang::Tsx | CodeLang::Js) {
        for src in js_import_sources(from_tree.root_node()) {
            let spec = strip_quotes(node_text(src, from_live.bytes()));
            if let JsAliasResolution::Resolved(hit) =
                resolve_js_import(ctx.tsconfigs, from_norm, spec, Some(to_norm), |c| {
                    c == to_norm || js_files.contains(c)
                })
                && hit.file == to_norm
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
                    && matches!(
                        ctx.py_ctx.resolve_module(
                            from_dir,
                            node_text(mnode, from_live.bytes()),
                            Some(to_norm),
                        ),
                        PyModuleResolution::Resolved { ref file, .. } if file == to_norm
                    )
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
            None,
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

#[allow(clippy::too_many_arguments)]
fn collect_python_relative_import_edits(
    root: Node<'_>,
    bytes: &[u8],
    from_dir: &str,
    to_dir: &str,
    from_norm: &str,
    to_norm: &str,
    py_ctx: Option<&PyWorkspaceCtx>,
    edits: &mut Vec<TextEdit>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    walk_ast(root, |node| {
        if node.kind() == "import_from_statement" {
            if let Some(mnode) = node.child_by_field_name("module_name") {
                let mtxt = node_text(mnode, bytes);
                if mtxt.starts_with('.') {
                    let resolved = match py_ctx {
                        Some(ctx) => {
                            resolve_python_from_in_files(from_dir, mtxt, |p| ctx.has_file(p))
                        }
                        None => resolve_python_from(from_dir, mtxt),
                    };
                    if let Some(target_py) = resolved {
                        if let Some(ctx) = py_ctx
                            && (ctx.top_package_dir(to_dir).is_none()
                                || !ctx.relative_stays_in_package(from_dir, to_norm)
                                || !ctx.relative_stays_in_package(to_dir, &target_py))
                        {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                from_norm,
                                Some(mnode.start_position().row + 1),
                                format!(
                                    "relative Python import `from {mtxt} import ...` cannot be rewritten for move `{from_norm}` -> `{to_norm}` outside its package"
                                ),
                            ));
                        } else {
                            let new_spec = make_python_relative_import(to_dir, &target_py);
                            edits.push(node_text_edit(mnode, bytes, new_spec));
                        }
                    } else if py_ctx.is_some() {
                        conflicts.push(RefactorConflict::at(
                            "unrewritable_import",
                            from_norm,
                            Some(mnode.start_position().row + 1),
                            format!(
                                "relative Python import `from {mtxt} import ...` cannot be resolved for move `{from_norm}` -> `{to_norm}`"
                            ),
                        ));
                    }
                }
            }
            return false;
        }
        true
    });
}

pub(super) fn rewrite_dissolved_python_relative_imports(
    text: &str,
    from_dir: &str,
    to_dir: &str,
) -> String {
    let Ok(tree) = parse_tree(CodeLang::Python, "dissolve.py", text) else {
        return text.to_string();
    };
    let mut edits = Vec::new();
    collect_python_relative_import_edits(
        tree.root_node(),
        text.as_bytes(),
        from_dir,
        to_dir,
        "",
        "",
        None,
        &mut edits,
        &mut Vec::new(),
    );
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
