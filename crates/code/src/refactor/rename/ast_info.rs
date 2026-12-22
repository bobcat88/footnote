//! Definition AST inspection and identifier/owner classification helpers for rename.

use super::super::{CodeLang, DefEntry, Node, node_text};

#[derive(Debug, Clone)]
pub(super) struct DefAstInfo {
    pub(super) is_member: bool,
    pub(super) owner: Option<String>,
    pub(super) is_pub: bool,
    pub(super) is_pub_super: bool,
}

pub(super) fn inspect_definition_ast(
    lang: CodeLang,
    root: Node<'_>,
    bytes: &[u8],
    def: &DefEntry,
) -> DefAstInfo {
    let mut info = DefAstInfo {
        is_member: def.scip.contains('#') && !def.scip.ends_with('#'),
        owner: None,
        is_pub: lang != CodeLang::Rust,
        is_pub_super: false,
    };
    if let Some(id_node) = find_def_ident_node(root, bytes, &def.name, def.line, def.end_line)
        && let Some(decl) = id_node.parent()
    {
        match lang {
            CodeLang::Rust => {
                if let Some(vis) = decl
                    .children(&mut decl.walk())
                    .find(|c| c.kind() == "visibility_modifier")
                {
                    let vtxt = node_text(vis, bytes);
                    info.is_pub = true;
                    info.is_pub_super =
                        vtxt.starts_with("pub(super)") || vtxt.starts_with("pub(in ");
                } else if is_inside_trait_or_impl_pub(decl) {
                    info.is_pub = true;
                }
                if decl.kind() == "field_declaration" {
                    info.is_member = true;
                    info.owner = ancestor_rust_owner(decl, bytes);
                } else if let Some(owner) = ancestor_rust_owner(decl, bytes) {
                    info.is_member = true;
                    info.owner = Some(owner);
                }
            }
            CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
                info.is_pub = is_js_exported(decl);
                if matches!(
                    decl.kind(),
                    "method_definition" | "public_field_definition" | "field_definition"
                ) {
                    info.is_member = true;
                    info.owner = ancestor_class_name(decl, bytes);
                }
            }
            CodeLang::Python => {
                if let Some(cls) = ancestor_python_class(decl, bytes) {
                    info.is_member = true;
                    info.owner = Some(cls);
                }
            }
            CodeLang::Go => {
                info.is_pub = def.name.starts_with(|c: char| c.is_ascii_uppercase());
                if decl.kind() == "method_declaration" {
                    info.is_member = true;
                }
            }
            CodeLang::Java => {}
        }
    }
    info
}

pub(super) fn is_inside_trait_or_impl_pub(decl: Node<'_>) -> bool {
    let mut cur = decl.parent();
    while let Some(p) = cur {
        if p.kind() == "impl_item" && p.child_by_field_name("trait").is_some() {
            return true;
        }
        if p.kind() == "trait_item" {
            return true;
        }
        cur = p.parent();
    }
    false
}

pub(super) fn ancestor_rust_owner(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
    while let Some(p) = node.parent() {
        match p.kind() {
            "impl_item" => {
                if let Some(ty) = p.child_by_field_name("type") {
                    let raw = node_text(ty, bytes);
                    let base = raw.split('<').next().unwrap_or(raw).trim();
                    let short = base.rsplit("::").next().unwrap_or(base).trim();
                    if !short.is_empty() {
                        return Some(short.to_string());
                    }
                }
            }
            "struct_item" | "enum_item" | "trait_item" => {
                if let Some(n) = p.child_by_field_name("name") {
                    return Some(node_text(n, bytes).to_string());
                }
            }
            _ => {}
        }
        node = p;
    }
    None
}

pub(super) fn is_js_exported(node: Node<'_>) -> bool {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if matches!(n.kind(), "export_statement" | "export_specifier") {
            return true;
        }
        cur = n.parent();
    }
    false
}

pub(super) fn ancestor_class_name(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
    while let Some(p) = node.parent() {
        if matches!(p.kind(), "class_declaration" | "class")
            && let Some(n) = p.child_by_field_name("name")
        {
            return Some(node_text(n, bytes).to_string());
        }
        node = p;
    }
    None
}

pub(super) fn ancestor_python_class(mut node: Node<'_>, bytes: &[u8]) -> Option<String> {
    while let Some(p) = node.parent() {
        if p.kind() == "class_definition"
            && let Some(n) = p.child_by_field_name("name")
        {
            return Some(node_text(n, bytes).to_string());
        }
        node = p;
    }
    None
}

pub(super) fn find_def_ident_node<'a>(
    root: Node<'a>,
    bytes: &[u8],
    name: &str,
    line: usize,
    end_line: usize,
) -> Option<Node<'a>> {
    let mut stack = vec![root];
    let mut fallback = None;
    while let Some(node) = stack.pop() {
        if is_ident_node(node.kind()) && node_text(node, bytes) == name {
            let nline = node.start_position().row + 1;
            if nline == line {
                if is_decl_identifier(node) {
                    return Some(node);
                }
                fallback = fallback.or(Some(node));
            } else if nline >= line
                && nline <= end_line
                && is_decl_identifier(node)
                && fallback.is_none()
            {
                fallback = Some(node);
            }
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for ch in children.into_iter().rev() {
            stack.push(ch);
        }
    }
    fallback
}

pub(super) fn is_ident_node(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "shorthand_field_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
    )
}

pub(super) fn is_comment_or_string(kind: &str) -> bool {
    matches!(
        kind,
        "line_comment"
            | "block_comment"
            | "comment"
            | "string_literal"
            | "raw_string_literal"
            | "byte_string_literal"
            | "char_literal"
            | "byte_literal"
            | "string"
            | "template_string"
            | "string_fragment"
            | "string_content"
            | "regex"
            | "interpreted_string_literal"
            | "raw_string_lit"
    )
}

pub(super) fn is_decl_identifier(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if parent.child_by_field_name("name") == Some(node) {
        return matches!(
            parent.kind(),
            "function_item"
                | "function_signature_item"
                | "struct_item"
                | "enum_item"
                | "trait_item"
                | "type_item"
                | "const_item"
                | "static_item"
                | "macro_definition"
                | "mod_item"
                | "field_declaration"
                | "enum_variant"
                | "function_declaration"
                | "generator_function_declaration"
                | "class_declaration"
                | "interface_declaration"
                | "type_alias_declaration"
                | "method_definition"
                | "variable_declarator"
                | "function_definition"
                | "class_definition"
                | "method_declaration"
                | "type_spec"
        );
    }
    false
}
