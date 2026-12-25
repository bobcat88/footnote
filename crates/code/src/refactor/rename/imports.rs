//! Per-file import binding analysis and rename edit orchestration.

use super::super::rust_mod::{RustUseLeaf, visit_rust_use_leaves};
use super::super::{
    BTreeSet, CodeLang, DefEntry, HashSet, JsAliasResolution, Node, PyModuleResolution,
    PyWorkspaceCtx, RefactorConflict, RustCrate, RustModPath, TextEdit, Tree, TsConfigMap,
    js_import_sources, node_text, resolve_js_import, resolve_rust_segs, resolved_matches_mod,
    rust_crate_for_file, rust_module_path, strip_quotes, walk_ast,
};
use super::ast_info::{DefAstInfo, is_ident_node};
use super::scopes::collect_file_declarations;
use super::walk::walk_rename_ast;

pub(super) struct RenameFileCtx<'a> {
    pub(super) path: &'a str,
    pub(super) lang: CodeLang,
    pub(super) bytes: &'a [u8],
    pub(super) def: &'a DefEntry,
    pub(super) def_info: &'a DefAstInfo,
    pub(super) def_mod: Option<&'a RustModPath>,
    pub(super) crates: &'a [RustCrate],
    pub(super) tsconfigs: &'a TsConfigMap,
    pub(super) js_files: &'a HashSet<&'a str>,
    pub(super) py_ctx: &'a PyWorkspaceCtx,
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

pub(in crate::refactor) struct ImportMatchCtx<'a> {
    pub(in crate::refactor) bytes: &'a [u8],
    pub(in crate::refactor) def_mod: Option<&'a RustModPath>,
    pub(in crate::refactor) def_name: &'a str,
    pub(in crate::refactor) file_mod: Option<&'a RustModPath>,
    pub(in crate::refactor) importer_crate: Option<&'a RustCrate>,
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
        ctx.tsconfigs,
        ctx.js_files,
        ctx.py_ctx,
        conflicts,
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
pub(in crate::refactor) struct ImportBinding {
    /// True if `def.name` is imported into scope without an alias (`use crate::foo::bar;`).
    pub(in crate::refactor) unaliased_import: bool,
    /// True if `def`'s module is glob-imported (`use crate::foo::*;`).
    pub(in crate::refactor) glob_import: bool,
    /// Imported module local qualifiers pointing to `def`'s module (`use crate::foo;` -> `foo`).
    pub(in crate::refactor) module_aliases: HashSet<String>,
    /// Exact byte spans of `<def.name>` tokens inside import statements to rename.
    pub(in crate::refactor) import_ident_spans: Vec<(usize, usize, usize)>,
    /// Spans of `<def.name>` in an unaliased re-export (`export { foo } from "./a"`); renamed to `<new> as <def.name>`.
    pub(in crate::refactor) reexport_unaliased_spans: Vec<(usize, usize, usize)>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_file_import_of_def(
    lang: CodeLang,
    root: Node<'_>,
    importer_path: &str,
    def_path: &str,
    ctx: &ImportMatchCtx<'_>,
    tsconfigs: &TsConfigMap,
    js_files: &HashSet<&str>,
    py_ctx: &PyWorkspaceCtx,
    conflicts: &mut Vec<RefactorConflict>,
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
                let line = src.start_position().row + 1;
                match resolve_js_import(tsconfigs, importer_path, raw, Some(def_path), |c| {
                    c == def_path || js_files.contains(c)
                }) {
                    JsAliasResolution::Resolved(hit) if hit.file == def_path => {
                        if let Some(stmt) = src.parent() {
                            inspect_js_import_clause(stmt, bytes, def_name, &mut binding);
                        }
                    }
                    JsAliasResolution::Ambiguous(detail) => {
                        conflicts.push(RefactorConflict::at(
                            "ambiguous_import",
                            importer_path,
                            Some(line),
                            detail,
                        ));
                    }
                    JsAliasResolution::Resolved(_) | JsAliasResolution::None => {}
                }
            }
        }
        CodeLang::Python => {
            let importer_dir = importer_path.rsplit_once('/').map_or("", |(d, _)| d);
            walk_ast(root, |node| match node.kind() {
                "import_statement" => {
                    let mut cur = node.walk();
                    for ch in node.children(&mut cur) {
                        if ch.kind() == "dotted_name" {
                            let mtxt = node_text(ch, bytes);
                            match py_ctx.resolve_module(importer_dir, mtxt, Some(def_path)) {
                                PyModuleResolution::Resolved { file, .. } if file == def_path => {
                                    binding.module_aliases.insert(mtxt.to_string());
                                }
                                PyModuleResolution::Ambiguous(detail) => {
                                    conflicts.push(RefactorConflict::at(
                                        "ambiguous_import",
                                        importer_path,
                                        Some(ch.start_position().row + 1),
                                        detail,
                                    ));
                                }
                                _ => {}
                            }
                        } else if ch.kind() == "aliased_import"
                            && let Some(name) = ch.child_by_field_name("name")
                            && let Some(alias) = ch.child_by_field_name("alias")
                        {
                            let mtxt = node_text(name, bytes);
                            match py_ctx.resolve_module(importer_dir, mtxt, Some(def_path)) {
                                PyModuleResolution::Resolved { file, .. } if file == def_path => {
                                    binding
                                        .module_aliases
                                        .insert(node_text(alias, bytes).to_string());
                                }
                                PyModuleResolution::Ambiguous(detail) => {
                                    conflicts.push(RefactorConflict::at(
                                        "ambiguous_import",
                                        importer_path,
                                        Some(name.start_position().row + 1),
                                        detail,
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                    false
                }
                "import_from_statement" => {
                    if let Some(mod_node) = node.child_by_field_name("module_name") {
                        let mtxt = node_text(mod_node, bytes);
                        match py_ctx.resolve_module(importer_dir, mtxt, Some(def_path)) {
                            PyModuleResolution::Resolved { file, .. } if file == def_path => {
                                inspect_python_from_names(node, bytes, def_name, &mut binding);
                                return false;
                            }
                            PyModuleResolution::Ambiguous(detail) => {
                                conflicts.push(RefactorConflict::at(
                                    "ambiguous_import",
                                    importer_path,
                                    Some(mod_node.start_position().row + 1),
                                    detail,
                                ));
                                return false;
                            }
                            _ => {}
                        }
                        // Also bind `from pkg import old [as m]` / `from . import old [as m]` when `module_name + item`
                        // resolves to `def_path` so attribute calls `old.f()` / `m.f()` rename cleanly.
                        let mut cur = node.walk();
                        if cur.goto_first_child() {
                            loop {
                                if cur.field_name() == Some("name") {
                                    let ch = cur.node();
                                    let (orig_opt, bound_opt, line) = if ch.kind() == "dotted_name"
                                    {
                                        let n = node_text(ch, bytes);
                                        (Some(n), Some(n), ch.start_position().row + 1)
                                    } else if ch.kind() == "aliased_import" {
                                        let orig = ch
                                            .child_by_field_name("name")
                                            .map(|n| node_text(n, bytes));
                                        let alias = ch
                                            .child_by_field_name("alias")
                                            .map(|a| node_text(a, bytes));
                                        (orig, alias.or(orig), ch.start_position().row + 1)
                                    } else {
                                        (None, None, 0)
                                    };
                                    if let (Some(orig), Some(bound)) = (orig_opt, bound_opt) {
                                        let combined = if mtxt.ends_with('.') {
                                            format!("{mtxt}{orig}")
                                        } else {
                                            format!("{mtxt}.{orig}")
                                        };
                                        match py_ctx.resolve_module(
                                            importer_dir,
                                            &combined,
                                            Some(def_path),
                                        ) {
                                            PyModuleResolution::Resolved { file, .. }
                                                if file == def_path =>
                                            {
                                                binding.module_aliases.insert(bound.to_string());
                                            }
                                            PyModuleResolution::Ambiguous(detail) => {
                                                conflicts.push(RefactorConflict::at(
                                                    "ambiguous_import",
                                                    importer_path,
                                                    Some(line),
                                                    detail,
                                                ));
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                if !cur.goto_next_sibling() {
                                    break;
                                }
                            }
                        }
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

pub(in crate::refactor) fn collect_rust_use_def_refs(
    node: Node<'_>,
    prefix: &[String],
    ctx: &ImportMatchCtx<'_>,
    binding: &mut ImportBinding,
) {
    let Some(def_mod) = ctx.def_mod else {
        return;
    };
    visit_rust_use_leaves(node, prefix, ctx.bytes, |leaf| match leaf {
        RustUseLeaf::Glob { segs, .. } => {
            if resolved_matches_mod(
                resolve_rust_segs(&segs, ctx.file_mod, ctx.importer_crate).as_ref(),
                def_mod,
            ) {
                binding.glob_import = true;
            }
        }
        RustUseLeaf::Alias { path, segs, alias } => {
            let alias_txt = alias.map(|a| node_text(a, ctx.bytes));
            check_rust_use_leaf(path, &segs, alias_txt, ctx, binding);
        }
        RustUseLeaf::Plain { node, segs } => {
            check_rust_use_leaf(node, &segs, None, ctx, binding);
        }
    });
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
