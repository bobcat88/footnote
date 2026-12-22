//! Cross-workspace import rewriting and JS/Python specifier helpers.

use super::graph::validate_repo_path_with_guard;
use super::rust_mod::{
    RustCrate, RustModPath, extend_rust_path_segs, flatten_rust_path_nodes, resolve_rust_segs,
    resolved_matches_mod, rust_crate_for_file, rust_module_path,
};
use super::transfer::{
    RustModRewriteCtx, TransferOutputs, TransferSpec, node_text_edit, quoted_js_text_edit,
};
use super::{
    CodeLang, HashSet, LiveFile, Node, ParseDepthExceeded, ParseFailure, PlanFileCache,
    RefactorConflict, Result, TextEdit, Tree, bail, dir_of, node_text, resolve_relative_js_import,
    strip_js_ext, walk_ast,
};
use std::path::Path;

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
        let root_ident = from_dot.split('.').next().unwrap_or(from_dot);
        let mut scopes = vec![PyScope {
            kind: PyScopeKind::Lexical,
            shadows_root: false,
            is_global: false,
        }];
        walk_py_dotted_refs(
            root,
            bytes,
            from_dot,
            to_dot,
            root_ident,
            &mut scopes,
            &mut file_edits,
        );
    }
    file_edits
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PyScopeKind {
    Lexical,
    ClassBody,
}

#[derive(Clone, Copy)]
struct PyScope {
    kind: PyScopeKind,
    shadows_root: bool,
    is_global: bool,
}

fn py_root_is_shadowed(scopes: &[PyScope]) -> bool {
    let mut crossed_callable_or_comp = false;
    for (idx, scope) in scopes.iter().enumerate().rev() {
        if scope.kind == PyScopeKind::ClassBody {
            if crossed_callable_or_comp {
                continue;
            }
            if scope.shadows_root {
                return true;
            }
            continue;
        }
        if scope.is_global {
            return scopes.first().is_some_and(|m| m.shadows_root);
        }
        if scope.shadows_root {
            return true;
        }
        if idx > 0 {
            crossed_callable_or_comp = true;
        }
    }
    false
}

fn collect_py_target_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            out.insert(node_text(node, bytes).to_string());
        }
        "attribute" | "subscript" | "call" | "type" => {}
        "as_pattern" => {
            if let Some(alias) = node.child_by_field_name("alias") {
                collect_py_target_idents(alias, bytes, out);
            }
        }
        "as_pattern_target"
        | "pattern_list"
        | "tuple_pattern"
        | "list_pattern"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "splat_pattern"
        | "parenthesized_expression" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                collect_py_target_idents(ch, bytes, out);
            }
        }
        _ => {}
    }
}

fn collect_py_param_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            out.insert(node_text(node, bytes).to_string());
        }
        "default_parameter" | "typed_default_parameter" => {
            if let Some(name) = node.child_by_field_name("name") {
                collect_py_target_idents(name, bytes, out);
            }
        }
        "typed_parameter" => {
            let type_child = node.child_by_field_name("type");
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if Some(ch) == type_child {
                    continue;
                }
                collect_py_param_idents(ch, bytes, out);
            }
        }
        "parameters"
        | "lambda_parameters"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "tuple_pattern"
        | "list_pattern" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                collect_py_param_idents(ch, bytes, out);
            }
        }
        _ => {}
    }
}

fn collect_py_case_pattern_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            let txt = node_text(node, bytes);
            if txt != "_" {
                out.insert(txt.to_string());
            }
        }
        "dotted_name" | "attribute" | "integer" | "float" | "string" | "true" | "false"
        | "none" => {}
        "as_pattern" => {
            if let Some(alias) = node.child_by_field_name("alias") {
                collect_py_target_idents(alias, bytes, out);
            }
            if let Some(first) = node.named_child(0) {
                collect_py_case_pattern_idents(first, bytes, out);
            }
        }
        "class_pattern" => {
            let mut cur = node.walk();
            for (idx, ch) in node.named_children(&mut cur).enumerate() {
                // First child is the class name (value lookup), not a binding target.
                if idx == 0 {
                    continue;
                }
                collect_py_case_pattern_idents(ch, bytes, out);
            }
        }
        "keyword_pattern" => {
            if let Some(val) = node.named_child(1) {
                collect_py_case_pattern_idents(val, bytes, out);
            }
        }
        _ => {
            let mut cur = node.walk();
            for ch in node.named_children(&mut cur) {
                collect_py_case_pattern_idents(ch, bytes, out);
            }
        }
    }
}

fn collect_py_import_shadow_idents(node: Node<'_>, bytes: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "import_statement" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if ch.kind() == "aliased_import"
                    && let Some(alias) = ch.child_by_field_name("alias")
                {
                    out.insert(node_text(alias, bytes).to_string());
                }
            }
        }
        "import_from_statement" => {
            let mut cur = node.walk();
            if cur.goto_first_child() {
                loop {
                    if cur.field_name() == Some("name") {
                        let ch = cur.node();
                        if ch.kind() == "dotted_name" {
                            out.insert(node_text(ch, bytes).to_string());
                        } else if ch.kind() == "aliased_import"
                            && let Some(alias) = ch.child_by_field_name("alias")
                        {
                            out.insert(node_text(alias, bytes).to_string());
                        }
                    }
                    if !cur.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_py_scope_bindings(
    body: Node<'_>,
    bytes: &[u8],
    out: &mut HashSet<String>,
    globals: &mut HashSet<String>,
) {
    walk_ast(body, |n| {
        let k = n.kind();
        if n != body && matches!(k, "function_definition" | "class_definition") {
            if let Some(name) = n.child_by_field_name("name") {
                out.insert(node_text(name, bytes).to_string());
            }
            return false;
        }
        if n != body && k == "lambda" {
            return false;
        }
        if n != body
            && matches!(
                k,
                "list_comprehension"
                    | "dictionary_comprehension"
                    | "set_comprehension"
                    | "generator_expression"
            )
        {
            // Walrus `:=` targets inside a comprehension bind in the enclosing scope.
            walk_ast(n, |cn| {
                if matches!(
                    cn.kind(),
                    "function_definition" | "class_definition" | "lambda"
                ) {
                    return false;
                }
                if cn.kind() == "named_expression"
                    && let Some(name) = cn.child_by_field_name("name")
                {
                    collect_py_target_idents(name, bytes, out);
                }
                true
            });
            return false;
        }
        match k {
            "global_statement" => {
                let mut cur = n.walk();
                for ch in n.children(&mut cur) {
                    if ch.kind() == "identifier" {
                        globals.insert(node_text(ch, bytes).to_string());
                    }
                }
            }
            "assignment" | "augmented_assignment" => {
                if let Some(left) = n.child_by_field_name("left") {
                    collect_py_target_idents(left, bytes, out);
                }
            }
            "named_expression" => {
                if let Some(name) = n.child_by_field_name("name") {
                    collect_py_target_idents(name, bytes, out);
                }
            }
            "for_statement" => {
                if let Some(left) = n.child_by_field_name("left") {
                    collect_py_target_idents(left, bytes, out);
                }
            }
            "with_item" => {
                if let Some(pat) = n.named_child(0).filter(|c| c.kind() == "as_pattern") {
                    collect_py_target_idents(pat, bytes, out);
                }
            }
            "except_clause" => {
                let mut prev_was_as = false;
                let mut cur = n.walk();
                for ch in n.children(&mut cur) {
                    if ch.kind() == "as_pattern" {
                        collect_py_target_idents(ch, bytes, out);
                    } else if prev_was_as && ch.kind() == "identifier" {
                        out.insert(node_text(ch, bytes).to_string());
                    }
                    prev_was_as = ch.kind() == "as";
                }
            }
            "case_pattern" => {
                collect_py_case_pattern_idents(n, bytes, out);
                return false;
            }
            "import_statement" | "import_from_statement" => {
                collect_py_import_shadow_idents(n, bytes, out);
                return false;
            }
            _ => {}
        }
        true
    });
}

fn py_import_binds_target_module(node: Node<'_>, bytes: &[u8], from_dot: &str) -> bool {
    if node.kind() != "import_statement" {
        return false;
    }
    let mut cur = node.walk();
    node.children(&mut cur)
        .any(|ch| ch.kind() == "dotted_name" && node_text(ch, bytes) == from_dot)
}

fn py_stmt_shadows_root_at_module_level(stmt: Node<'_>, bytes: &[u8], root_ident: &str) -> bool {
    let mut bound = HashSet::new();
    match stmt.kind() {
        "expression_statement" => {
            if let Some(inner) = stmt.named_child(0)
                && matches!(inner.kind(), "assignment" | "augmented_assignment")
                && let Some(left) = inner.child_by_field_name("left")
            {
                collect_py_target_idents(left, bytes, &mut bound);
            }
        }
        "for_statement" => {
            if let Some(left) = stmt.child_by_field_name("left") {
                collect_py_target_idents(left, bytes, &mut bound);
            }
        }
        "function_definition" | "class_definition" => {
            if let Some(name) = stmt.child_by_field_name("name") {
                bound.insert(node_text(name, bytes).to_string());
            }
        }
        "decorated_definition" => {
            if let Some(def) = stmt.child_by_field_name("definition")
                && let Some(name) = def.child_by_field_name("name")
            {
                bound.insert(node_text(name, bytes).to_string());
            }
        }
        "import_statement" | "import_from_statement" => {
            collect_py_import_shadow_idents(stmt, bytes, &mut bound);
        }
        _ => {}
    }
    bound.contains(root_ident)
}

fn walk_py_dotted_refs(
    node: Node<'_>,
    bytes: &[u8],
    from_dot: &str,
    to_dot: &str,
    root_ident: &str,
    scopes: &mut Vec<PyScope>,
    file_edits: &mut Vec<TextEdit>,
) {
    match node.kind() {
        "import_statement" | "import_from_statement" => {}
        "attribute" if node_text(node, bytes) == from_dot => {
            if !py_root_is_shadowed(scopes) {
                file_edits.push(node_text_edit(node, bytes, to_dot.to_string()));
            }
        }
        "module" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if py_import_binds_target_module(ch, bytes, from_dot) {
                    scopes[0].shadows_root = false;
                    continue;
                }
                if ch.kind() == "for_statement" {
                    if let Some(right) = ch.child_by_field_name("right") {
                        walk_py_dotted_refs(
                            right, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    if py_stmt_shadows_root_at_module_level(ch, bytes, root_ident) {
                        scopes[0].shadows_root = true;
                    }
                    if let Some(body) = ch.child_by_field_name("body") {
                        walk_py_dotted_refs(
                            body, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    if let Some(alt) = ch.child_by_field_name("alternative") {
                        walk_py_dotted_refs(
                            alt, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    continue;
                }
                if ch.kind() == "with_statement" {
                    let body = ch.child_by_field_name("body");
                    let mut wcur = ch.walk();
                    for wch in ch.children(&mut wcur) {
                        if Some(wch) != body {
                            walk_py_dotted_refs(
                                wch, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                            );
                        }
                    }
                    let mut bound = HashSet::new();
                    walk_ast(ch, |wn| {
                        if Some(wn) == body {
                            return false;
                        }
                        if wn.kind() == "with_item"
                            && let Some(pat) =
                                wn.named_child(0).filter(|c| c.kind() == "as_pattern")
                        {
                            collect_py_target_idents(pat, bytes, &mut bound);
                        }
                        true
                    });
                    if bound.contains(root_ident) {
                        scopes[0].shadows_root = true;
                    }
                    if let Some(body_node) = body {
                        walk_py_dotted_refs(
                            body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
                if py_stmt_shadows_root_at_module_level(ch, bytes, root_ident) {
                    scopes[0].shadows_root = true;
                }
            }
        }
        "function_definition" => {
            let body = node.child_by_field_name("body");
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if Some(ch) == body {
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
            if let Some(body_node) = body {
                let mut bindings = HashSet::new();
                let mut globals = HashSet::new();
                if let Some(params) = node.child_by_field_name("parameters") {
                    collect_py_param_idents(params, bytes, &mut bindings);
                }
                collect_py_scope_bindings(body_node, bytes, &mut bindings, &mut globals);
                let is_global = globals.contains(root_ident);
                let shadows_root = !is_global && bindings.contains(root_ident);
                scopes.push(PyScope {
                    kind: PyScopeKind::Lexical,
                    shadows_root,
                    is_global,
                });
                walk_py_dotted_refs(
                    body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
                scopes.pop();
            }
        }
        "lambda" => {
            if let Some(params) = node.child_by_field_name("parameters") {
                walk_py_dotted_refs(
                    params, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
            }
            if let Some(body_node) = node.child_by_field_name("body") {
                let mut bindings = HashSet::new();
                if let Some(params) = node.child_by_field_name("parameters") {
                    collect_py_param_idents(params, bytes, &mut bindings);
                }
                scopes.push(PyScope {
                    kind: PyScopeKind::Lexical,
                    shadows_root: bindings.contains(root_ident),
                    is_global: false,
                });
                walk_py_dotted_refs(
                    body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
                scopes.pop();
            }
        }
        "class_definition" => {
            let body = node.child_by_field_name("body");
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if Some(ch) == body {
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
            if let Some(body_node) = body {
                let mut bindings = HashSet::new();
                let mut globals = HashSet::new();
                collect_py_scope_bindings(body_node, bytes, &mut bindings, &mut globals);
                let is_global = globals.contains(root_ident);
                let shadows_root = !is_global && bindings.contains(root_ident);
                scopes.push(PyScope {
                    kind: PyScopeKind::ClassBody,
                    shadows_root,
                    is_global,
                });
                walk_py_dotted_refs(
                    body_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
                scopes.pop();
            }
        }
        "list_comprehension"
        | "dictionary_comprehension"
        | "set_comprehension"
        | "generator_expression" => {
            let mut bindings = HashSet::new();
            let mut first_for_right: Option<Node<'_>> = None;
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if ch.kind() == "for_in_clause" {
                    if first_for_right.is_none() {
                        first_for_right = ch.child_by_field_name("right");
                    }
                    if let Some(left) = ch.child_by_field_name("left") {
                        collect_py_target_idents(left, bytes, &mut bindings);
                    }
                }
            }
            // The outermost iterable expression is evaluated in the enclosing scope.
            if let Some(iter_node) = first_for_right {
                walk_py_dotted_refs(
                    iter_node, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                );
            }
            scopes.push(PyScope {
                kind: PyScopeKind::Lexical,
                shadows_root: bindings.contains(root_ident),
                is_global: false,
            });
            let mut cur2 = node.walk();
            for ch in node.children(&mut cur2) {
                if ch.kind() == "for_in_clause" {
                    if let Some(right) = ch.child_by_field_name("right")
                        && Some(right) != first_for_right
                    {
                        walk_py_dotted_refs(
                            right, bytes, from_dot, to_dot, root_ident, scopes, file_edits,
                        );
                    }
                    continue;
                }
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
            scopes.pop();
        }
        _ => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                walk_py_dotted_refs(ch, bytes, from_dot, to_dot, root_ident, scopes, file_edits);
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refactor::parse_tree;

    fn rewrite_py(src: &str, from_norm: &str, to_norm: &str) -> String {
        let tree = parse_tree(CodeLang::Python, "app.py", src).unwrap();
        let from_dot = python_module_name(from_norm);
        let to_dot = python_module_name(to_norm);
        let edits = rewrite_python_imports(
            "app.py",
            tree.root_node(),
            src.as_bytes(),
            from_norm,
            to_norm,
            &from_dot,
            &to_dot,
        );
        apply_text_edits(src, edits)
    }

    #[test]
    fn rewrite_python_imports_skips_shadowed_root_and_rewrites_unshadowed() {
        let src = "\
import a.b

top = a.b.run()

def unshadowed():
    return a.b.run()

def shadowed_param(a):
    return a.b()

def sig_uses_outer(a: a.b.T = a.b.DEFAULT) -> a.b.R:
    return a.b()

def outer_shadow(a):
    def inner():
        return a.b()
    return inner()

def outer_global(a):
    def inner():
        global a
        return a.b()
    return inner()

def local_assign():
    a = make_obj()
    return a.b()

def attr_assign():
    a.b.flag = True
    return a.b.run()

f_shadow = lambda a: a.b()
f_default = lambda a=a.b(): a.b()
f_unshadowed = lambda x: a.b(x)

comp_shadow = [a.b() for a in a.b()]
comp_unshadowed = [a.b(x) for x in items]

class C(a.b.Base):
    a = make_obj()
    v = a.b()
    def m(self):
        return a.b()
";
        let got = rewrite_py(src, "a/b.py", "pkg/b.py");
        let expected = "\
import pkg.b

top = pkg.b.run()

def unshadowed():
    return pkg.b.run()

def shadowed_param(a):
    return a.b()

def sig_uses_outer(a: pkg.b.T = pkg.b.DEFAULT) -> pkg.b.R:
    return a.b()

def outer_shadow(a):
    def inner():
        return a.b()
    return inner()

def outer_global(a):
    def inner():
        global a
        return pkg.b()
    return inner()

def local_assign():
    a = make_obj()
    return a.b()

def attr_assign():
    pkg.b.flag = True
    return pkg.b.run()

f_shadow = lambda a: a.b()
f_default = lambda a=pkg.b(): a.b()
f_unshadowed = lambda x: pkg.b(x)

comp_shadow = [a.b() for a in pkg.b()]
comp_unshadowed = [pkg.b(x) for x in items]

class C(pkg.b.Base):
    a = make_obj()
    v = a.b()
    def m(self):
        return pkg.b()
";
        assert_eq!(got, expected);
    }

    #[test]
    fn rewrite_python_imports_handles_with_except_for_and_module_rebind() {
        let src = "\
import a.b

def with_shadow(ctx):
    with ctx() as a:
        return a.b()

def except_shadow():
    try:
        pass
    except Exception as a:
        return a.b()

def for_shadow(xs):
    for a in xs:
        a.b()

before_rebind = a.b.call()
a = a.b.wrap()
after_rebind = a.b()
";
        let got = rewrite_py(src, "a/b.py", "pkg/b.py");
        let expected = "\
import pkg.b

def with_shadow(ctx):
    with ctx() as a:
        return a.b()

def except_shadow():
    try:
        pass
    except Exception as a:
        return a.b()

def for_shadow(xs):
    for a in xs:
        a.b()

before_rebind = pkg.b.call()
a = pkg.b.wrap()
after_rebind = a.b()
";
        assert_eq!(got, expected);
    }
}
