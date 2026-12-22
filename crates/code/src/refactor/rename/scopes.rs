//! File-level declaration collection and lexical scope shadow binding helpers.

use super::super::decls::visit_top_non_import_defs;
use super::super::rust_mod::{RustUseLeaf, visit_rust_use_leaves};
use super::super::{CodeLang, HashMap, HashSet, Node, node_text, walk_ast};
use super::ast_info::is_ident_node;

pub(in crate::refactor) struct ScopeCollections {
    pub(in crate::refactor) top_level: HashMap<String, usize>,
    pub(in crate::refactor) owner_members: HashMap<String, HashMap<String, usize>>,
}

pub(in crate::refactor) fn collect_file_declarations(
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

fn collect_body_member_names(
    body: Node<'_>,
    bytes: &[u8],
    only_kind: Option<&str>,
    entry: &mut HashMap<String, usize>,
) {
    let mut cur = body.walk();
    for item in body.children(&mut cur) {
        if only_kind.is_some_and(|k| item.kind() != k) {
            continue;
        }
        if let Some(name) = item.child_by_field_name("name") {
            entry
                .entry(node_text(name, bytes).to_string())
                .or_insert(name.start_position().row + 1);
        }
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
                    collect_body_member_names(
                        body,
                        bytes,
                        None,
                        owner_members.entry(owner).or_default(),
                    );
                }
                return;
            }
            if matches!(node.kind(), "struct_item" | "trait_item")
                && let Some(owner_node) = node.child_by_field_name("name")
            {
                let owner = node_text(owner_node, bytes).to_string();
                if target_owner.is_none_or(|t| t == owner)
                    && let Some(body) = node.child_by_field_name("body")
                {
                    collect_body_member_names(
                        body,
                        bytes,
                        None,
                        owner_members.entry(owner).or_default(),
                    );
                }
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
                walk_ast(node, |n| {
                    if n.kind() == "import_specifier" {
                        let bound = n
                            .child_by_field_name("alias")
                            .or_else(|| n.child_by_field_name("name"));
                        if let Some(b) = bound {
                            top_level
                                .entry(node_text(b, bytes).to_string())
                                .or_insert(b.start_position().row + 1);
                        }
                        return false;
                    }
                    true
                });
                return;
            }
            if node.kind() == "class_declaration"
                && let Some(cname) = node.child_by_field_name("name")
            {
                let owner = node_text(cname, bytes).to_string();
                if target_owner.is_none_or(|t| t == owner)
                    && let Some(body) = node.child_by_field_name("body")
                {
                    collect_body_member_names(
                        body,
                        bytes,
                        None,
                        owner_members.entry(owner).or_default(),
                    );
                }
            }
        }
        CodeLang::Python => {
            if node.kind() == "class_definition"
                && let Some(cname) = node.child_by_field_name("name")
            {
                let owner = node_text(cname, bytes).to_string();
                if target_owner.is_none_or(|t| t == owner)
                    && let Some(body) = node.child_by_field_name("body")
                {
                    collect_body_member_names(
                        body,
                        bytes,
                        Some("function_definition"),
                        owner_members.entry(owner).or_default(),
                    );
                }
            } else if node.kind() == "import_from_statement" {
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
        }
        CodeLang::Go | CodeLang::Java => {}
    }

    visit_top_non_import_defs(lang, node, &mut |name| {
        top_level
            .entry(node_text(name, bytes).to_string())
            .or_insert(name.start_position().row + 1);
    });
}

pub(super) fn collect_rust_use_bound_names(
    node: Node<'_>,
    bytes: &[u8],
    out: &mut HashMap<String, usize>,
) {
    visit_rust_use_leaves(node, &[], bytes, |leaf| match leaf {
        RustUseLeaf::Alias { alias: Some(a), .. } => {
            out.entry(node_text(a, bytes).to_string())
                .or_insert(a.start_position().row + 1);
        }
        RustUseLeaf::Plain { node, segs } => match node.kind() {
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
            "self" if segs.len() >= 2 => {
                out.entry(segs[segs.len() - 2].clone())
                    .or_insert(node.start_position().row + 1);
            }
            _ => {}
        },
        RustUseLeaf::Alias { alias: None, .. } | RustUseLeaf::Glob { .. } => {}
    });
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
