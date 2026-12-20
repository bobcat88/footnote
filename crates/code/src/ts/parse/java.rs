use super::{assigns, has_word, head_dyn, is_null_literal, owner_name, swap_self_base};
use crate::ts::{Base, FieldSpec, Step};
use tree_sitter::Node;

pub(in crate::ts) fn receiver_java(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    if depth > 12 {
        return None;
    }
    let text = |n: Node| n.utf8_text(src).ok().map(str::to_string);
    let then = |inner: Node, step: Step| {
        let (b, mut s) = receiver_java(inner, src, depth + 1)?;
        s.push(step);
        Some((b, s))
    };
    let me = || (!in_anonymous(e)).then(|| Base::Type("Self".into()));
    match e.kind() {
        "this" => Some((me()?, vec![])),
        "identifier" => declared_java(e, src, depth),
        "field_access" => then(
            e.child_by_field_name("object")?,
            Step::Field(text(e.child_by_field_name("field")?)?),
        ),
        "method_invocation" => {
            let name = text(e.child_by_field_name("name")?)?;
            match e.child_by_field_name("object") {
                Some(o) => then(o, Step::Call(name)),
                None => Some((me()?, vec![Step::Call(name)])),
            }
        }
        "object_creation_expression" if e.child_by_field_name("body").is_none() => {
            let t = text(e.child_by_field_name("type")?)?;
            Some((Base::Type(head_dyn(&t)?), vec![]))
        }
        "cast_expression" => Some((Base::Type(text(e.child_by_field_name("type")?)?), vec![])),
        "parenthesized_expression" => receiver_java(e.named_child(0)?, src, depth + 1),
        _ => None,
    }
}

/// The named Java types around a node, innermost first.
pub(in crate::ts) fn enclosing_classes(n: Node, src: &[u8]) -> Vec<String> {
    std::iter::successors(n.parent(), |p| p.parent())
        .filter(|p| {
            matches!(
                p.kind(),
                "class_declaration"
                    | "interface_declaration"
                    | "record_declaration"
                    | "enum_declaration"
            )
        })
        .filter_map(|p| owner_name(&p, src))
        .collect()
}

/// Whether `n` sits in an anonymous class body, where `this` and bare names are no longer the enclosing named class's.
pub(in crate::ts) fn in_anonymous(n: Node) -> bool {
    let mut p = n.parent();
    while let Some(x) = p {
        if x.kind() == "class_body"
            && x.parent()
                .is_some_and(|c| matches!(c.kind(), "object_creation_expression" | "enum_constant"))
        {
            return true;
        }
        if matches!(
            x.kind(),
            "class_declaration" | "record_declaration" | "enum_declaration"
        ) {
            return false;
        }
        p = x.parent();
    }
    false
}

/// Where a Java name gets its type before `e`: a local declared in an enclosing block, a for-each variable, a parameter, or
/// a field of the enclosing class. Anything that may rebind it in between gives up.
pub(in crate::ts) fn declared_java(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    let name = e.utf8_text(src).ok()?;
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let typed = |t: Node, value: Option<Node>| {
        let ty = text(t).trim();
        if ty == "var" {
            receiver_java(value?, src, depth + 1)
        } else {
            Some((Base::Type(ty.to_string()), vec![]))
        }
    };
    let mut anon = false;
    let mut child = e;
    while let Some(p) = child.parent() {
        match p.kind() {
            "block" | "constructor_body" | "switch_block_statement_group" => {
                let mut c = p.walk();
                let before: Vec<Node> = p
                    .named_children(&mut c)
                    .filter(|k| {
                        k.kind() != "comment"
                            && !(k.kind() == "expression_statement"
                                && k.named_child(0).is_some_and(|x| x.kind() == "string"))
                    })
                    .take_while(|k| k.end_byte() <= child.start_byte())
                    .collect();
                for s in before.iter().rev() {
                    if s.kind() == "local_variable_declaration" {
                        let mut c = s.walk();
                        let d = s.named_children(&mut c).find(|d| {
                            d.kind() == "variable_declarator"
                                && d.child_by_field_name("name").map(text) == Some(name)
                        });
                        if let Some(d) = d {
                            return typed(
                                s.child_by_field_name("type")?,
                                d.child_by_field_name("value"),
                            );
                        }
                    }
                    let t = text(*s);
                    if (t.contains("instanceof") && has_word(t, name)) || assigns(t, name) {
                        return None;
                    }
                }
            }
            "method_declaration" | "constructor_declaration" => {
                if let Some(params) = p.child_by_field_name("parameters") {
                    let mut c = params.walk();
                    let found = params.named_children(&mut c).find(|k| {
                        matches!(k.kind(), "formal_parameter" | "spread_parameter")
                            && k.child_by_field_name("name").map(text) == Some(name)
                    });
                    if let Some(k) = found {
                        return typed(k.child_by_field_name("type")?, None)
                            .filter(|_| k.kind() == "formal_parameter");
                    }
                }
            }
            "lambda_expression"
                if p.child_by_field_name("parameters")
                    .is_some_and(|k| has_word(text(k), name)) =>
            {
                return None;
            }
            "enhanced_for_statement" if p.child_by_field_name("name").map(text) == Some(name) => {
                let in_body = p
                    .child_by_field_name("body")
                    .is_some_and(|b| b.id() == child.id());
                return in_body
                    .then(|| typed(p.child_by_field_name("type")?, None))
                    .flatten();
            }
            "for_statement" | "catch_clause" | "try_with_resources_statement"
                if has_word(
                    &String::from_utf8_lossy(&src[p.start_byte()..child.start_byte()]),
                    name,
                ) =>
            {
                return None;
            }
            "class_body"
                if p.parent().is_some_and(|c| {
                    matches!(c.kind(), "object_creation_expression" | "enum_constant")
                }) =>
            {
                anon = true;
            }
            "class_declaration"
            | "record_declaration"
            | "enum_declaration"
            | "interface_declaration" => {
                return (!anon).then(|| {
                    (
                        Base::Type("Self".into()),
                        vec![Step::Field(name.to_string())],
                    )
                });
            }
            _ => {}
        }
        child = p;
    }
    None
}

pub(in crate::ts) fn java_supers(root: Node, src: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        let decl = matches!(
            n.kind(),
            "class_declaration"
                | "interface_declaration"
                | "record_declaration"
                | "enum_declaration"
        );
        {
            if let Some(class) = decl.then(|| owner_name(&n, src)).flatten() {
                let mut c = n.walk();
                for k in n.children(&mut c).filter(|k| {
                    matches!(
                        k.kind(),
                        "superclass" | "super_interfaces" | "extends_interfaces"
                    )
                }) {
                    let mut ids = vec![k];
                    while let Some(x) = ids.pop() {
                        match x.kind() {
                            "type_identifier" | "scoped_type_identifier" => {
                                if let Ok(t) = x.utf8_text(src) {
                                    out.push((class.clone(), t.to_string()));
                                }
                            }
                            "type_arguments" => {}
                            _ => {
                                let mut c = x.walk();
                                ids.extend(x.named_children(&mut c));
                            }
                        }
                    }
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out
}

pub(in crate::ts) fn java_fields(
    root: Node,
    src: &[u8],
) -> Vec<(String, String, Option<FieldSpec>)> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("").to_string();
    let mut out = Vec::new();
    let mut stack: Vec<(Node, Option<std::rc::Rc<str>>, bool)> = vec![(root, None, false)];
    while let Some((n, outer, in_ctor)) = stack.pop() {
        let (cls, next_ctor) = match n.kind() {
            "class_declaration"
            | "record_declaration"
            | "enum_declaration"
            | "interface_declaration" => (
                owner_name(&n, src)
                    .filter(|s| !s.is_empty())
                    .map(std::rc::Rc::<str>::from),
                false,
            ),
            "class_body"
                if n.parent().is_some_and(|c| {
                    matches!(c.kind(), "object_creation_expression" | "enum_constant")
                }) =>
            {
                (None, false)
            }
            "constructor_declaration" => {
                let ctor = outer.is_some();
                (outer, ctor)
            }
            "method_declaration" => (outer, false),
            _ => (outer, in_ctor),
        };
        if matches!(n.kind(), "class_declaration" | "record_declaration")
            && let Some(cls_name) = cls.as_deref()
        {
            if let Some(body) = n.child_by_field_name("body") {
                let mut c = body.walk();
                for f in body
                    .named_children(&mut c)
                    .filter(|f| f.kind() == "field_declaration")
                {
                    let Some(ty) = f.child_by_field_name("type") else {
                        continue;
                    };
                    let mut k = f.walk();
                    for d in f
                        .named_children(&mut k)
                        .filter(|d| d.kind() == "variable_declarator")
                    {
                        if let Some(name) = d.child_by_field_name("name") {
                            out.push((
                                cls_name.to_string(),
                                text(name),
                                Some(FieldSpec::Explicit(text(ty))),
                            ));
                        }
                    }
                }
            }
            if let Some(params) = n.child_by_field_name("parameters") {
                let mut c = params.walk();
                for p in params
                    .named_children(&mut c)
                    .filter(|p| p.kind() == "formal_parameter")
                {
                    if let (Some(name), Some(ty)) =
                        (p.child_by_field_name("name"), p.child_by_field_name("type"))
                    {
                        out.push((
                            cls_name.to_string(),
                            text(name),
                            Some(FieldSpec::Explicit(text(ty))),
                        ));
                    }
                }
            }
        } else if n.kind() == "assignment_expression"
            && let Some(cls_name) = cls.as_deref()
            && let (Some(left), Some(right)) = (
                n.child_by_field_name("left"),
                n.child_by_field_name("right"),
            )
            && left.kind() == "field_access"
            && left
                .child_by_field_name("object")
                .is_some_and(|o| o.kind() == "this")
            && let Some(field) = left.child_by_field_name("field")
        {
            let spec = (!is_null_literal(right)).then(|| {
                let resolved = receiver_java(right, src, 0)
                    .and_then(|(b, s)| Some((swap_self_base(b, Some(cls_name))?, s)));
                if next_ctor {
                    FieldSpec::Init(resolved)
                } else {
                    FieldSpec::Reassign(resolved)
                }
            });
            out.push((cls_name.to_string(), text(field), spec));
        }
        let mut c = n.walk();
        for k in n.children(&mut c) {
            stack.push((k, cls.clone(), next_ctor));
        }
    }
    out
}
