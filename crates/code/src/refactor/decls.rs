//! Shared per-language top-level non-import declaration matching for rename and dissolve.

use super::{CodeLang, Node, node_text};

pub(super) fn is_top_decl_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "type_item"
            | "const_item"
            | "static_item"
            | "macro_definition"
            | "mod_item"
            | "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration"
            | "function_definition"
            | "class_definition"
    )
}

/// Visit identifier nodes bound by a top-level non-import declaration item.
pub(super) fn visit_top_non_import_defs<'a>(
    lang: CodeLang,
    node: Node<'a>,
    emit: &mut impl FnMut(Node<'a>),
) {
    match lang {
        CodeLang::Ts | CodeLang::Tsx | CodeLang::Js => {
            if node.kind() == "export_statement" {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    visit_top_non_import_defs(lang, ch, emit);
                }
                return;
            }
            if matches!(node.kind(), "lexical_declaration" | "variable_declaration") {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if ch.kind() == "variable_declarator"
                        && let Some(n) = ch.child_by_field_name("name")
                        && n.kind() == "identifier"
                    {
                        emit(n);
                    }
                }
                return;
            }
        }
        CodeLang::Python => {
            if node.kind() == "expression_statement" {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if ch.kind() == "assignment"
                        && let Some(left) = ch.child_by_field_name("left")
                        && left.kind() == "identifier"
                    {
                        emit(left);
                    }
                }
                return;
            }
            if node.kind() == "assignment" {
                if let Some(left) = node.child_by_field_name("left")
                    && left.kind() == "identifier"
                {
                    emit(left);
                }
                return;
            }
        }
        CodeLang::Go => {
            if matches!(
                node.kind(),
                "type_declaration" | "const_declaration" | "var_declaration"
            ) {
                let mut cur = node.walk();
                for ch in node.children(&mut cur) {
                    if let Some(name) = ch.child_by_field_name("name") {
                        emit(name);
                    }
                }
                return;
            }
        }
        CodeLang::Rust | CodeLang::Java => {}
    }

    if (is_top_decl_kind(node.kind()) || matches!(lang, CodeLang::Go | CodeLang::Java))
        && let Some(name) = node.child_by_field_name("name")
    {
        emit(name);
    }
}

pub(super) fn has_non_import_def(lang: CodeLang, root: Node<'_>, bytes: &[u8], name: &str) -> bool {
    let mut found = false;
    let mut cur = root.walk();
    for ch in root.children(&mut cur) {
        visit_top_non_import_defs(lang, ch, &mut |id| {
            if node_text(id, bytes) == name {
                found = true;
            }
        });
        if found {
            return true;
        }
    }
    false
}
