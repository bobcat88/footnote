//! Rust cross-boundary visibility checks and parent mod declaration editing.

use super::super::decls::is_top_decl_kind;
use super::super::rust_mod::{
    RustCrate, RustModPath, find_rust_parent_files, flatten_rust_path_nodes, resolve_rust_segs,
    resolved_matches_mod, rust_crate_for_file, rust_module_path,
};
use super::super::{
    BTreeMap, CodeLang, GraphData, HashMap, HashSet, ImportBinding, ImportMatchCtx, LiveFile, Node,
    ParseDepthExceeded, ParseFailure, PlanFileCache, RefactorConflict, Result, TextEdit, bail,
    collect_rust_use_def_refs, node_text,
};
use super::TransferOutputs;
use std::path::Path;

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
        let Ok(parent) = plan_cache.load(guard, &parent_file, CodeLang::Rust) else {
            continue;
        };
        let (plive, ptree) = (&parent.live, parent.tree()?);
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
    let from_file = plan_cache
        .load(guard, &from_live.guarded.rel_path, CodeLang::Rust)
        .map_err(|c| anyhow::anyhow!(c.detail))?;
    let tree = from_file.tree()?;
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
                if vt.starts_with("pub(self)") {
                    private_items.push((item_name, line));
                } else if vt.starts_with("pub(super)") || vt.starts_with("pub(in ") {
                    pub_super_items.push((item_name, line));
                }
            }
        }
    }

    // Check DB refs from outside `from_live` pointing to `pub(super)` / private defs in `from_live`.
    let from_rel = &from_live.guarded.rel_path;
    let restricted: Vec<_> = graph
        .defs_in_file(from_rel)?
        .into_iter()
        .filter(|d| {
            pub_super_items
                .iter()
                .chain(&private_items)
                .any(|(n, l)| n == &d.name && *l == d.line)
        })
        .collect();
    let restricted_ids: Vec<i64> = restricted.iter().map(|d| d.id).collect();
    let refs = graph.refs_to(&restricted_ids)?;
    for d in &restricted {
        if let Some(ext_ref) = refs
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
            let Ok(parent) = plan_cache.load(guard, &pf, CodeLang::Rust) else {
                continue;
            };
            let (plive, ptree) = (&parent.live, parent.tree()?);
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
            let Ok(parent) = plan_cache.load(guard, pf, CodeLang::Rust) else {
                continue;
            };
            let (plive, ptree) = (&parent.live, parent.tree()?);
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
        let Ok(parent) = plan_cache.load(guard, &pf, CodeLang::Rust) else {
            continue;
        };
        let (plive, ptree) = (&parent.live, parent.tree()?);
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
        let Ok(parent) = plan_cache.load(guard, npf, CodeLang::Rust) else {
            conflicts.push(RefactorConflict::at(
                "io_error",
                npf,
                None,
                format!("cannot read parent module `{npf}`"),
            ));
            return Ok(());
        };
        let (nlive, ntree) = (&parent.live, parent.tree()?);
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

#[cfg(test)]
mod tests {
    use crate::refactor::tests::write_file;
    use crate::refactor::{RefactorKind, plan_refactor};
    use rusqlite::Connection;

    #[test]
    fn move_rust_mod_flags_pub_self_item_referenced_externally() {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(t.path(), "src/lib.rs", "mod a;\nmod b;\npub mod sub;\n");
        write_file(t.path(), "src/sub/mod.rs", "");
        write_file(
            t.path(),
            "src/a.rs",
            "pub(self) fn restricted_helper() {}\n",
        );
        write_file(
            t.path(),
            "src/b.rs",
            "pub fn caller() { crate::a::restricted_helper(); }\n",
        );
        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();
        // Ensure a cross-file ref row exists even if the linker skips invalid `pub(self)` access.
        {
            let c = Connection::open(&db).unwrap();
            let sym_id: i64 = c
                .query_row(
                    "SELECT id FROM symbols WHERE name = 'restricted_helper'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let b_file_id: i64 = c
                .query_row("SELECT id FROM files WHERE path = 'src/b.rs'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let has_ref: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM refs WHERE symbol_id = ?1 AND file_id = ?2",
                    rusqlite::params![sym_id, b_file_id],
                    |r| r.get(0),
                )
                .unwrap();
            if has_ref == 0 {
                c.execute(
                    "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, 1, NULL, 'resolved')",
                    rusqlite::params![sym_id, b_file_id],
                )
                .unwrap();
            }
        }

        let plan = plan_refactor(
            Some(&db),
            t.path(),
            RefactorKind::Move,
            "src/a.rs",
            "src/sub/a.rs",
        )
        .unwrap();
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.kind == "visibility_conflict"
                    && c.path.as_deref() == Some("src/a.rs")
                    && c.detail.contains("restricted_helper")),
            "expected visibility_conflict for pub(self) item: {:?}",
            plan.conflicts
        );
    }
}
