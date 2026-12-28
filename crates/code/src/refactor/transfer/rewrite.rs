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

fn js_dissolve_import_conflict_reason(stmt: Node<'_>) -> Option<&'static str> {
    let mut cur = stmt.walk();
    match stmt.kind() {
        "import_statement" => {
            for ch in stmt.children(&mut cur) {
                if ch.kind() == "import_clause" {
                    let mut icur = ch.walk();
                    for ic in ch.children(&mut icur) {
                        match ic.kind() {
                            "identifier" => return Some("default import"),
                            "namespace_import" => return Some("namespace import"),
                            "named_imports" => {
                                let mut ncur = ic.walk();
                                for spec in ic.children(&mut ncur) {
                                    if spec.kind() == "import_specifier"
                                        && spec.child_by_field_name("alias").is_some()
                                    {
                                        return Some("aliased import");
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            None
        }
        "export_statement" => {
            for ch in stmt.children(&mut cur) {
                match ch.kind() {
                    "namespace_export" => return Some("namespace re-export"),
                    "export_clause" => {
                        let mut ecur = ch.walk();
                        for spec in ch.children(&mut ecur) {
                            if spec.kind() == "export_specifier"
                                && spec.child_by_field_name("alias").is_some()
                            {
                                return Some("aliased re-export");
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

fn visit_js_local_top_level_decl<'a>(node: Node<'a>, emit: &mut impl FnMut(Node<'a>)) {
    match node.kind() {
        "export_statement" | "ambient_declaration" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                visit_js_local_top_level_decl(ch, emit);
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            let mut cur = node.walk();
            for ch in node.children(&mut cur) {
                if ch.kind() == "variable_declarator"
                    && let Some(n) = ch.child_by_field_name("name")
                    && n.kind() == "identifier"
                {
                    emit(n);
                }
            }
        }
        "function_declaration"
        | "generator_function_declaration"
        | "class_declaration"
        | "abstract_class_declaration"
        | "interface_declaration"
        | "type_alias_declaration"
        | "enum_declaration"
        | "internal_module" => {
            if let Some(name) = node.child_by_field_name("name") {
                emit(name);
            }
        }
        _ => {}
    }
}

fn has_js_local_top_level_decl(root: Node<'_>, bytes: &[u8], name: &str) -> bool {
    let mut has_local_decl = false;
    let mut has_exported_decl = false;
    let mut has_local_export_spec = false;
    let mut aliased_shadow = false;
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        if ch.kind() == "export_statement" {
            // Re-exports (`export { ... } from './c'` or `export * from './c'`)
            // are not local definitions.
            if ch.child_by_field_name("source").is_some() {
                continue;
            }
            let mut ecur = ch.walk();
            for ech in ch.children(&mut ecur) {
                match ech.kind() {
                    "export_clause" => {
                        let mut scur = ech.walk();
                        for spec in ech.children(&mut scur) {
                            if spec.kind() == "export_specifier"
                                && let Some(orig) = spec.child_by_field_name("name")
                            {
                                let alias = spec.child_by_field_name("alias");
                                let exported = alias.unwrap_or(orig);
                                if node_text(exported, bytes) == name {
                                    if alias.is_some() && node_text(orig, bytes) != name {
                                        aliased_shadow = true;
                                    } else {
                                        has_local_export_spec = true;
                                    }
                                }
                            }
                        }
                    }
                    "namespace_export" => {}
                    _ => {
                        visit_js_local_top_level_decl(ech, &mut |id| {
                            if node_text(id, bytes) == name {
                                has_exported_decl = true;
                                has_local_decl = true;
                            }
                        });
                    }
                }
            }
        } else {
            visit_js_local_top_level_decl(ch, &mut |id| {
                if node_text(id, bytes) == name {
                    has_local_decl = true;
                }
            });
        }
    }
    !aliased_shadow && (has_exported_decl || (has_local_export_spec && has_local_decl))
}

fn find_js_eager_top_level_use<'a>(
    root: Node<'a>,
    bytes: &'a [u8],
    bindings: &HashSet<&str>,
) -> Option<(&'a str, usize)> {
    if bindings.is_empty() {
        return None;
    }
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "identifier" | "shorthand_property_identifier" => {
                let text = node_text(node, bytes);
                if bindings.contains(text) {
                    return Some((text, node.start_position().row + 1));
                }
            }
            "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "arrow_function"
            | "type_annotation"
            | "type_arguments"
            | "type_parameters"
            | "type_alias_declaration"
            | "interface_declaration"
            | "implements_clause"
            | "ambient_declaration"
            | "import_statement"
            | "export_clause"
            | "export_specifier"
            | "namespace_export"
            | "comment"
            | "string"
            | "number"
            | "regex"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "this"
            | "super"
            | "shorthand_property_identifier_pattern"
            | "property_identifier"
            | "type_identifier" => {}
            "method_definition" => {
                let mut cur = node.walk();
                let mut next = Vec::new();
                for ch in node.children(&mut cur) {
                    if matches!(ch.kind(), "decorator" | "computed_property_name") {
                        next.push(ch);
                    } else if ch.kind() == "formal_parameters" {
                        let mut pcur = ch.walk();
                        for param in ch.children(&mut pcur) {
                            if param.kind() == "decorator" {
                                next.push(param);
                            } else {
                                let mut dcur = param.walk();
                                for pch in param.children(&mut dcur) {
                                    if pch.kind() == "decorator" {
                                        next.push(pch);
                                    }
                                }
                            }
                        }
                    }
                }
                stack.extend(next.into_iter().rev());
            }
            "class_declaration" | "abstract_class_declaration" | "class" => {
                let name_id = node.child_by_field_name("name").map(|n| n.id());
                let mut cur = node.walk();
                let mut next = Vec::new();
                for ch in node.children(&mut cur) {
                    if Some(ch.id()) != name_id && ch.kind() != "type_parameters" {
                        next.push(ch);
                    }
                }
                stack.extend(next.into_iter().rev());
            }
            "field_definition" | "public_field_definition" => {
                let mut is_static = false;
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if ch.kind() == "static" {
                        is_static = true;
                        break;
                    }
                }
                let val_id = node.child_by_field_name("value").map(|n| n.id());
                let mut cur = node.walk();
                let mut next = Vec::new();
                for ch in node.children(&mut cur) {
                    if matches!(ch.kind(), "decorator" | "computed_property_name")
                        || (is_static && Some(ch.id()) == val_id)
                    {
                        next.push(ch);
                    }
                }
                stack.extend(next.into_iter().rev());
            }
            "member_expression" => {
                if let Some(obj) = node.child_by_field_name("object") {
                    stack.push(obj);
                }
            }
            "pair" => {
                if let Some(val) = node.child_by_field_name("value") {
                    stack.push(val);
                }
                if let Some(key) = node.child_by_field_name("key")
                    && key.kind() == "computed_property_name"
                {
                    stack.push(key);
                }
            }
            "call_expression" => {
                if let Some(args) = node.child_by_field_name("arguments") {
                    stack.push(args);
                }
                if let Some(func) = node.child_by_field_name("function") {
                    if func.kind() == "parenthesized_expression"
                        && let Some(inner) = func.named_child(0)
                        && matches!(
                            inner.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        )
                    {
                        if let Some(body) = inner.child_by_field_name("body") {
                            stack.push(body);
                        }
                    } else {
                        stack.push(func);
                    }
                }
            }
            "variable_declarator" => {
                if let Some(val) = node.child_by_field_name("value") {
                    stack.push(val);
                }
                if let Some(name) = node.child_by_field_name("name")
                    && matches!(name.kind(), "object_pattern" | "array_pattern")
                {
                    let mut pstack = vec![name];
                    while let Some(pn) = pstack.pop() {
                        match pn.kind() {
                            "assignment_pattern" | "object_assignment_pattern" => {
                                if let Some(right) = pn.child_by_field_name("right") {
                                    stack.push(right);
                                }
                                if let Some(left) = pn.child_by_field_name("left")
                                    && matches!(left.kind(), "object_pattern" | "array_pattern")
                                {
                                    pstack.push(left);
                                }
                            }
                            "computed_property_name" => {
                                stack.push(pn);
                            }
                            _ => {
                                let mut pcur = pn.walk();
                                let children: Vec<_> = pn.children(&mut pcur).collect();
                                pstack.extend(children.into_iter().rev());
                            }
                        }
                    }
                }
            }
            "assignment_expression" => {
                if let Some(right) = node.child_by_field_name("right") {
                    stack.push(right);
                }
                if let Some(left) = node.child_by_field_name("left")
                    && left.kind() != "identifier"
                {
                    stack.push(left);
                }
            }
            "as_expression" | "satisfies_expression" => {
                if let Some(expr) = node
                    .child_by_field_name("expression")
                    .or_else(|| node.named_child(0))
                {
                    stack.push(expr);
                }
            }
            "type_assertion" => {
                if let Some(expr) = node
                    .child_by_field_name("expression")
                    .or_else(|| node.named_child(1))
                {
                    stack.push(expr);
                }
            }
            "labeled_statement" | "catch_clause" => {
                if let Some(body) = node.child_by_field_name("body") {
                    stack.push(body);
                }
            }
            "export_statement" => {
                if node.child_by_field_name("source").is_none() {
                    let mut cur = node.walk();
                    let mut next = Vec::new();
                    for ch in node.children(&mut cur) {
                        if ch.kind() != "export_clause" {
                            next.push(ch);
                        }
                    }
                    stack.extend(next.into_iter().rev());
                }
            }
            _ => {
                let mut cur = node.walk();
                let children: Vec<_> = node.children(&mut cur).collect();
                stack.extend(children.into_iter().rev());
            }
        }
    }
    None
}

fn js_dissolve_named_bindings<'a>(stmt: Node<'_>, bytes: &'a [u8]) -> Vec<&'a str> {
    let mut names = Vec::new();
    let mut cur = stmt.walk();
    match stmt.kind() {
        "import_statement" => {
            for ch in stmt.children(&mut cur) {
                if ch.kind() == "import_clause" {
                    let mut icur = ch.walk();
                    for ic in ch.children(&mut icur) {
                        if ic.kind() == "named_imports" {
                            let mut ncur = ic.walk();
                            for spec in ic.children(&mut ncur) {
                                if spec.kind() == "import_specifier"
                                    && let Some(name) = spec.child_by_field_name("name")
                                {
                                    names.push(node_text(name, bytes));
                                }
                            }
                        }
                    }
                }
            }
        }
        "export_statement" => {
            for ch in stmt.children(&mut cur) {
                if ch.kind() == "export_clause" {
                    let mut ecur = ch.walk();
                    for spec in ch.children(&mut ecur) {
                        if spec.kind() == "export_specifier"
                            && let Some(name) = spec.child_by_field_name("name")
                        {
                            names.push(node_text(name, bytes));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    names
}

#[allow(clippy::too_many_arguments)]
fn collect_js_dissolved_refs<'a>(
    file_path: &str,
    target_path: &str,
    tree: &Tree,
    bytes: &'a [u8],
    other_tree: &Tree,
    other_bytes: &[u8],
    tsconfigs: &super::super::TsConfigMap,
    js_files: &HashSet<&str>,
    conflicts: &mut Vec<RefactorConflict>,
) -> (Vec<(usize, usize, String)>, HashSet<&'a str>) {
    let mut replacements = Vec::new();
    let mut removed_bindings = HashSet::new();
    let is_file = |c: &str| c == target_path || js_files.contains(c);
    for src in js_import_sources(tree.root_node()) {
        let spec = strip_quotes(node_text(src, bytes));
        if let JsAliasResolution::Resolved(hit) =
            resolve_js_import(tsconfigs, file_path, spec, Some(target_path), is_file)
            && hit.file == target_path
            && let Some(stmt) = src.parent()
        {
            if let Some(reason) = js_dissolve_import_conflict_reason(stmt) {
                conflicts.push(RefactorConflict::at(
                    "unrewritable_import",
                    file_path,
                    Some(stmt.start_position().row + 1),
                    format!(
                        "{reason} of `{target_path}` in `{file_path}` cannot be safely removed during dissolve"
                    ),
                ));
            } else {
                let bindings = js_dissolve_named_bindings(stmt, bytes);
                if let Some(missing) = bindings.iter().copied().find(|name| {
                    !has_js_local_top_level_decl(other_tree.root_node(), other_bytes, name)
                }) {
                    conflicts.push(RefactorConflict::at(
                        "unrewritable_import",
                        file_path,
                        Some(stmt.start_position().row + 1),
                        format!(
                            "named binding `{missing}` imported/re-exported from `{target_path}` in `{file_path}` cannot be safely removed during dissolve because `{target_path}` does not directly export local binding `{missing}` at top level"
                        ),
                    ));
                } else {
                    if stmt.kind() == "import_statement" {
                        removed_bindings.extend(bindings);
                    }
                    let sp = expand_to_full_line(bytes, stmt.start_byte(), stmt.end_byte());
                    replacements.push((sp.0, sp.1, String::new()));
                }
            }
        }
    }
    for src in js_dynamic_import_sources(tree.root_node(), bytes) {
        let raw = strip_quotes(node_text(src, bytes));
        let line = src.start_position().row + 1;
        match resolve_js_import(tsconfigs, file_path, raw, Some(target_path), is_file) {
            JsAliasResolution::Resolved(hit) if hit.file == target_path => {
                conflicts.push(RefactorConflict::at(
                    "dynamic_import",
                    file_path,
                    Some(line),
                    format!(
                        "dynamic import or require of `{raw}` names `{target_path}`, which this dissolve removes; update it by hand"
                    ),
                ));
            }
            JsAliasResolution::Ambiguous(detail) => {
                conflicts.push(RefactorConflict::at(
                    "dynamic_import",
                    file_path,
                    Some(line),
                    detail,
                ));
            }
            JsAliasResolution::Resolved(_) | JsAliasResolution::None => {}
        }
    }
    (replacements, removed_bindings)
}

fn is_python_compound_line(node: Node<'_>) -> bool {
    let start_row = node.start_position().row;
    let end_row = node.end_position().row;
    if let Some(prev) = node.prev_sibling()
        && prev.end_position().row == start_row
        && prev.kind() != "comment"
    {
        return true;
    }
    if let Some(next) = node.next_sibling()
        && next.start_position().row == end_row
        && next.kind() != "comment"
    {
        return true;
    }
    false
}

fn find_python_eager_top_level_use<'a>(
    root: Node<'a>,
    bytes: &'a [u8],
    bindings: &HashSet<&str>,
) -> Option<(&'a str, usize)> {
    if bindings.is_empty() {
        return None;
    }
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "identifier" => {
                let text = node_text(node, bytes);
                if bindings.contains(text) {
                    return Some((text, node.start_position().row + 1));
                }
            }
            "import_statement"
            | "import_from_statement"
            | "global_statement"
            | "nonlocal_statement"
            | "type_alias_statement"
            | "parameter"
            | "comment"
            | "integer"
            | "float"
            | "true"
            | "false"
            | "none" => {}
            "function_definition" => {
                if let Some(ret) = node.child_by_field_name("return_type") {
                    stack.push(ret);
                }
                if let Some(params) = node.child_by_field_name("parameters") {
                    stack.push(params);
                }
            }
            "lambda" => {
                if let Some(params) = node.child_by_field_name("parameters") {
                    stack.push(params);
                }
            }
            "class_definition" => {
                if let Some(body) = node.child_by_field_name("body") {
                    stack.push(body);
                }
                if let Some(supers) = node.child_by_field_name("superclasses") {
                    stack.push(supers);
                }
            }
            "attribute" => {
                if let Some(obj) = node.child_by_field_name("object") {
                    stack.push(obj);
                }
            }
            "keyword_argument" => {
                if let Some(val) = node.child_by_field_name("value") {
                    stack.push(val);
                }
            }
            "assignment" => {
                if let Some(right) = node.child_by_field_name("right") {
                    stack.push(right);
                }
                if let Some(ty) = node.child_by_field_name("type") {
                    stack.push(ty);
                }
                if let Some(left) = node.child_by_field_name("left")
                    && left.kind() != "identifier"
                {
                    stack.push(left);
                }
            }
            "named_expression" => {
                if let Some(val) = node.child_by_field_name("value") {
                    stack.push(val);
                }
                if let Some(name) = node.child_by_field_name("name")
                    && name.kind() != "identifier"
                {
                    stack.push(name);
                }
            }
            "for_statement" => {
                if let Some(alt) = node.child_by_field_name("alternative") {
                    stack.push(alt);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    stack.push(body);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    stack.push(right);
                }
                if let Some(left) = node.child_by_field_name("left")
                    && left.kind() != "identifier"
                {
                    stack.push(left);
                }
            }
            "default_parameter" | "typed_default_parameter" => {
                if let Some(val) = node.child_by_field_name("value") {
                    stack.push(val);
                }
                if let Some(ty) = node.child_by_field_name("type") {
                    stack.push(ty);
                }
            }
            "typed_parameter" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    stack.push(ty);
                }
            }
            "as_pattern_target" => {
                if let Some(ch) = node.named_child(0)
                    && ch.kind() != "identifier"
                {
                    stack.push(ch);
                }
            }
            _ => {
                let mut cur = node.walk();
                let children: Vec<_> = node.children(&mut cur).collect();
                stack.extend(children.into_iter().rev());
            }
        }
    }
    None
}

fn collect_python_dissolved_refs<'a>(
    file_path: &str,
    target_path: &str,
    tree: &Tree,
    bytes: &'a [u8],
    py_ctx: &PyWorkspaceCtx,
    conflicts: &mut Vec<RefactorConflict>,
) -> (Vec<(usize, usize, String)>, HashSet<&'a str>) {
    let mut replacements = Vec::new();
    let mut removed_bindings = HashSet::new();
    let file_dir = dir_of(file_path);
    walk_ast(tree.root_node(), |node| {
        match node.kind() {
            "import_statement" => {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    let target_node = if ch.kind() == "dotted_name" {
                        ch
                    } else if ch.kind() == "aliased_import"
                        && let Some(nn) = ch.child_by_field_name("name")
                    {
                        nn
                    } else {
                        continue;
                    };
                    let mtxt = node_text(target_node, bytes);
                    let line = target_node.start_position().row + 1;
                    match py_ctx.resolve_module(file_dir, mtxt, Some(target_path)) {
                        PyModuleResolution::Resolved { ref file, .. } if file == target_path => {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                file_path,
                                Some(line),
                                format!(
                                    "Python import `import {mtxt}` referencing `{target_path}` in `{file_path}` cannot be safely removed during dissolve"
                                ),
                            ));
                        }
                        PyModuleResolution::Ambiguous(detail) => {
                            conflicts.push(RefactorConflict::at(
                                "ambiguous_import",
                                file_path,
                                Some(line),
                                detail,
                            ));
                        }
                        _ => {}
                    }
                }
                false
            }
            "import_from_statement" => {
                let Some(mnode) = node.child_by_field_name("module_name") else {
                    return false;
                };
                let mtxt = node_text(mnode, bytes);
                let line = mnode.start_position().row + 1;
                match py_ctx.resolve_module(file_dir, mtxt, Some(target_path)) {
                    PyModuleResolution::Resolved { ref file, .. } if file == target_path => {
                        let mut has_alias = false;
                        let mut has_wildcard = false;
                        let mut names = Vec::new();
                        let mut cur = node.walk();
                        if cur.goto_first_child() {
                            loop {
                                let ch = cur.node();
                                if ch.kind() == "wildcard_import" {
                                    has_wildcard = true;
                                    break;
                                }
                                if cur.field_name() == Some("name") {
                                    if ch.kind() == "aliased_import" {
                                        has_alias = true;
                                        break;
                                    } else if ch.kind() == "dotted_name" {
                                        names.push(node_text(ch, bytes));
                                    }
                                }
                                if !cur.goto_next_sibling() {
                                    break;
                                }
                            }
                        }
                        if has_wildcard {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                file_path,
                                Some(line),
                                format!(
                                    "wildcard Python import from `{target_path}` in `{file_path}` cannot be safely removed during dissolve"
                                ),
                            ));
                        } else if has_alias {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                file_path,
                                Some(line),
                                format!(
                                    "aliased Python import from `{target_path}` in `{file_path}` cannot be safely removed during dissolve"
                                ),
                            ));
                        } else if node.parent().is_none_or(|p| p.kind() != "module") {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                file_path,
                                Some(line),
                                format!(
                                    "nested Python import from `{target_path}` in `{file_path}` cannot be safely removed during dissolve"
                                ),
                            ));
                        } else if is_python_compound_line(node) {
                            conflicts.push(RefactorConflict::at(
                                "unrewritable_import",
                                file_path,
                                Some(line),
                                format!(
                                    "compound-line Python import from `{target_path}` in `{file_path}` cannot be safely removed during dissolve"
                                ),
                            ));
                        } else {
                            removed_bindings.extend(names);
                            let sp = expand_to_full_line(bytes, node.start_byte(), node.end_byte());
                            replacements.push((sp.0, sp.1, String::new()));
                        }
                        return false;
                    }
                    PyModuleResolution::Ambiguous(detail) => {
                        conflicts.push(RefactorConflict::at(
                            "ambiguous_import",
                            file_path,
                            Some(line),
                            detail,
                        ));
                        return false;
                    }
                    _ => {}
                }
                // Check `from pkg import target` / `from . import target` (plain or aliased).
                let mut cur = node.walk();
                if cur.goto_first_child() {
                    loop {
                        if cur.field_name() == Some("name") {
                            let ch = cur.node();
                            let name_node = if ch.kind() == "dotted_name" {
                                Some(ch)
                            } else if ch.kind() == "aliased_import" {
                                ch.child_by_field_name("name")
                            } else {
                                None
                            };
                            if let Some(nn) = name_node {
                                let orig_name = node_text(nn, bytes);
                                let combined = if mtxt.ends_with('.') {
                                    format!("{mtxt}{orig_name}")
                                } else {
                                    format!("{mtxt}.{orig_name}")
                                };
                                let item_line = nn.start_position().row + 1;
                                match py_ctx.resolve_module(file_dir, &combined, Some(target_path))
                                {
                                    PyModuleResolution::Resolved { ref file, .. }
                                        if file == target_path =>
                                    {
                                        conflicts.push(RefactorConflict::at(
                                            "unrewritable_import",
                                            file_path,
                                            Some(item_line),
                                            format!(
                                                "Python module import `from {mtxt} import {orig_name}` referencing `{target_path}` in `{file_path}` cannot be safely removed during dissolve"
                                            ),
                                        ));
                                    }
                                    PyModuleResolution::Ambiguous(detail) => {
                                        conflicts.push(RefactorConflict::at(
                                            "ambiguous_import",
                                            file_path,
                                            Some(item_line),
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
                false
            }
            _ => true,
        }
    });
    (replacements, removed_bindings)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn remove_self_dissolved_js_refs(
    to_norm: &str,
    from_norm: &str,
    to_tree: &Tree,
    bytes: &[u8],
    from_tree: &Tree,
    from_bytes: &[u8],
    tsconfigs: &super::super::TsConfigMap,
    files: &[String],
    out: &mut Vec<TextEdit>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let js_files: HashSet<&str> = files.iter().map(String::as_str).collect();
    let (replacements, removed_bindings) = collect_js_dissolved_refs(
        to_norm, from_norm, to_tree, bytes, from_tree, from_bytes, tsconfigs, &js_files, conflicts,
    );
    if let Some((name, line)) =
        find_js_eager_top_level_use(to_tree.root_node(), bytes, &removed_bindings)
    {
        conflicts.push(RefactorConflict::at(
            "unrewritable_import",
            to_norm,
            Some(line),
            format!(
                "eager top-level use of `{name}` imported from `{from_norm}` in `{to_norm}` cannot be safely dissolved because `{from_norm}` is appended at the end of `{to_norm}`"
            ),
        ));
    }
    for (sb, eb, new_text) in replacements {
        let line = bytes[..sb].iter().filter(|&&b| b == b'\n').count() + 1;
        out.push(TextEdit {
            start_byte: sb,
            end_byte: eb,
            line,
            old_text: std::str::from_utf8(&bytes[sb..eb])
                .unwrap_or("")
                .to_string(),
            new_text,
        });
    }
}

pub(super) fn remove_self_dissolved_python_refs(
    to_norm: &str,
    from_norm: &str,
    to_tree: &Tree,
    bytes: &[u8],
    py_ctx: &PyWorkspaceCtx,
    out: &mut Vec<TextEdit>,
    conflicts: &mut Vec<RefactorConflict>,
) {
    let (replacements, removed_bindings) =
        collect_python_dissolved_refs(to_norm, from_norm, to_tree, bytes, py_ctx, conflicts);
    if let Some((name, line)) =
        find_python_eager_top_level_use(to_tree.root_node(), bytes, &removed_bindings)
    {
        conflicts.push(RefactorConflict::at(
            "unrewritable_import",
            to_norm,
            Some(line),
            format!(
                "eager top-level use of `{name}` imported from `{from_norm}` in `{to_norm}` cannot be safely dissolved because `{from_norm}` is appended at the end of `{to_norm}`"
            ),
        ));
    }
    for (sb, eb, new_text) in replacements {
        let line = bytes[..sb].iter().filter(|&&b| b == b'\n').count() + 1;
        out.push(TextEdit {
            start_byte: sb,
            end_byte: eb,
            line,
            old_text: std::str::from_utf8(&bytes[sb..eb])
                .unwrap_or("")
                .to_string(),
            new_text,
        });
    }
}

fn orig_line_map(orig: &str, replacements: &[(usize, usize, String)]) -> Vec<usize> {
    let mut line_starts = vec![0usize];
    for (i, b) in orig.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(i + 1);
        }
    }
    let line_of = |byte: usize| -> usize { line_starts.partition_point(|&s| s <= byte).max(1) };
    let mut sorted: Vec<(usize, usize, &str)> = replacements
        .iter()
        .map(|(s, e, t)| (*s, *e, t.as_str()))
        .collect();
    sorted.sort_by_key(|(s, e, _)| (*s, *e));

    let bytes = orig.as_bytes();
    let mut map = Vec::new();
    let mut cursor = 0usize;
    let mut cur_orig_line = 1usize;
    for (sb, eb, rep) in sorted {
        let sb = sb.clamp(cursor, bytes.len());
        let eb = eb.clamp(sb, bytes.len());
        let kept = &bytes[cursor..sb];
        for (i, &b) in kept.iter().enumerate() {
            if map.is_empty() {
                map.push(cur_orig_line);
            }
            if b == b'\n' {
                cur_orig_line = line_of(cursor + i + 1);
                map.push(cur_orig_line);
            }
        }
        let rep_orig_line = line_of(sb);
        for &b in rep.as_bytes() {
            if map.is_empty() {
                map.push(rep_orig_line);
            }
            if b == b'\n' {
                map.push(rep_orig_line);
            }
        }
        cursor = eb;
        cur_orig_line = line_of(eb);
    }
    let tail = &bytes[cursor..];
    for (i, &b) in tail.iter().enumerate() {
        if map.is_empty() {
            map.push(cur_orig_line);
        }
        if b == b'\n' {
            cur_orig_line = line_of(cursor + i + 1);
            map.push(cur_orig_line);
        }
    }
    if map.is_empty() {
        map.push(1);
    }
    map
}

pub(super) fn prepare_dissolved_body(
    ctx: &DissolveBodyCtx<'_>,
    conflicts: &mut Vec<RefactorConflict>,
) -> Result<String> {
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

    match lang {
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
            replacements.extend(
                collect_js_dissolved_refs(
                    from_norm,
                    to_norm,
                    from_tree,
                    from_live.bytes(),
                    ctx.to_tree,
                    ctx.to_bytes,
                    ctx.tsconfigs,
                    &js_files,
                    conflicts,
                )
                .0,
            );
        }
        CodeLang::Python => {
            replacements.extend(
                collect_python_dissolved_refs(
                    from_norm,
                    to_norm,
                    from_tree,
                    from_live.bytes(),
                    ctx.py_ctx,
                    conflicts,
                )
                .0,
            );
        }
        CodeLang::Rust => {
            let mut cur = from_tree.root_node().walk();
            for ch in from_tree.root_node().children(&mut cur) {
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
        }
        CodeLang::Go | CodeLang::Java => {}
    }

    let line_map = orig_line_map(&from_live.guarded.text, &replacements);
    let cleaned = apply_raw_replacements(&from_live.guarded.text, replacements);
    let trimmed_str = cleaned
        .trim_start_matches('\u{feff}')
        .trim_start_matches(['\r', '\n']);
    let lead_bytes = cleaned.len() - trimmed_str.len();
    let skipped_lines = cleaned[..lead_bytes]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    let trimmed = trimmed_str.to_string();

    let mut body_conflicts = Vec::new();
    let rewritten = match lang {
        CodeLang::Rust => rewrite_moved_file_contents(
            Some(lang),
            &trimmed,
            from_norm,
            to_norm,
            old_mod,
            new_mod,
            None,
            &mut body_conflicts,
        )?,
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js if from_dir != to_dir => {
            rewrite_moved_file_contents(
                Some(lang),
                &trimmed,
                from_norm,
                to_norm,
                None,
                None,
                None,
                &mut body_conflicts,
            )?
        }
        CodeLang::Python if from_dir != to_dir => rewrite_moved_file_contents(
            Some(lang),
            &trimmed,
            from_norm,
            to_norm,
            None,
            None,
            Some(ctx.py_ctx),
            &mut body_conflicts,
        )?,
        _ => trimmed,
    };

    for mut c in body_conflicts {
        if let Some(l) = c.line
            && l >= 1
        {
            c.line = line_map.get(skipped_lines + l - 1).copied().or(Some(l));
        }
        conflicts.push(c);
    }

    Ok(rewritten)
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
