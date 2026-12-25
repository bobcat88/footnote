//! AST traversal and scope-aware identifier renaming.

use super::super::{
    CodeLang, HashSet, Node, RefactorConflict, flatten_rust_path_nodes, node_text,
    resolve_rust_segs, resolved_matches_mod, rust_crate_for_file,
};
use super::ast_info::{
    ancestor_class_name, ancestor_python_class, ancestor_rust_owner, is_comment_or_string,
    is_decl_identifier, is_ident_node,
};
use super::imports::{RenameWalkCtx, RenameWalkState};
use super::scopes::{collect_scope_bindings, is_name_shadowed};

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
            .is_some_and(|o| {
                let txt = node_text(o, bytes);
                let root = txt.split('.').next().unwrap_or(txt);
                imp_binding.module_aliases.contains(txt) && !is_name_shadowed(shadow_stack, root)
            });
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
