use super::{
    binding, has_word, is_ident, is_ts_direct_rebind, owner_name, param_type, py_module_name,
    py_named_expr, py_super_name, py_with_binding, rebinds, swap_self_base, ts_array_binding,
    ts_getter_return_expr, ts_guard_instanceof, ts_pos_instanceof, ts_resolve_type_param,
    ts_super_name,
};
use crate::ts::{Base, FieldSpec, Step};
use tree_sitter::Node;

pub(in crate::ts) fn head_dyn(t: &str) -> Option<String> {
    let t = t
        .trim()
        .trim_start_matches(':')
        .trim()
        .trim_matches(['"', '\'']);
    let t = t
        .strip_prefix("Optional[")
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(t);
    let parts: Vec<&str> = t
        .split('|')
        .map(str::trim)
        .filter(|p| !["None", "null", "undefined"].contains(p))
        .collect();
    let [one] = parts[..] else { return None };
    let one = one
        .split('&')
        .map(str::trim)
        .find(|p| !matches!(*p, "object" | "unknown" | "any" | "Record<string, any>"))
        .unwrap_or(one);
    let name = one.split(['<', '[']).next()?.trim();
    (!one.contains("[]") && !name.is_empty() && name.chars().all(is_ident))
        .then(|| name.to_string())
}

pub(in crate::ts) fn is_null_literal(v: Node) -> bool {
    matches!(v.kind(), "none" | "null" | "undefined" | "null_literal")
}

/// TypeScript and Python field specs as (class, field, Option<FieldSpec>): explicit annotations (`attr: T`,
/// `constructor(private readonly r: R)`, `self.x: T`), constructor / class-level initializers, and non-constructor
/// reassignments (so conflicting reassignments are skipped, while still recording the field name).
pub(in crate::ts) fn class_fields(
    root: Node,
    src: &[u8],
) -> Vec<(String, String, Option<FieldSpec>)> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("").to_string();
    let clean_ty = |t: String| t.trim_start_matches(':').trim().to_string();
    let mut out = Vec::new();
    // Stack carries (node, enclosing class name, whether inside constructor/init directly, function nesting depth).
    let mut stack: Vec<(Node, Option<std::rc::Rc<str>>, bool, usize)> =
        vec![(root, None, false, 0)];
    while let Some((n, outer, in_ctor, fn_depth)) = stack.pop() {
        let (cls, next_ctor, next_depth) = match n.kind() {
            "class_definition"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration" => (
                owner_name(&n, src)
                    .filter(|s| !s.is_empty())
                    .map(std::rc::Rc::<str>::from),
                false,
                0,
            ),
            // Anonymous `class { ... }` expression or non-arrow JS/TS function gets its own `this`.
            "class" => (
                owner_name(&n, src)
                    .filter(|s| !s.is_empty())
                    .map(std::rc::Rc::<str>::from),
                false,
                0,
            ),
            "function_declaration" | "function_expression" | "function" => (None, false, 0),
            "function_definition" => {
                let name = n
                    .child_by_field_name("name")
                    .and_then(|k| k.utf8_text(src).ok())
                    .unwrap_or("");
                if fn_depth == 0
                    && let Some(cls_name) = outer.as_deref()
                    && !name.is_empty()
                    && n.parent().is_some_and(|p| {
                        p.kind() == "decorated_definition" && {
                            let mut dc = p.walk();
                            p.named_children(&mut dc).any(|d| {
                                d.kind() == "decorator"
                                    && d.utf8_text(src).is_ok_and(|t| t.trim() == "@property")
                            })
                        }
                    })
                    && let Some(ty) = n.child_by_field_name("return_type")
                {
                    out.push((
                        cls_name.to_string(),
                        name.to_string(),
                        Some(FieldSpec::Explicit(clean_ty(text(ty)))),
                    ));
                }
                let ctor = outer.is_some() && fn_depth == 0 && name == "__init__";
                (outer, ctor, fn_depth + 1)
            }
            "method_definition" => {
                let name = n
                    .child_by_field_name("name")
                    .and_then(|k| k.utf8_text(src).ok())
                    .unwrap_or("");
                let mut kc = n.walk();
                let is_getter = n
                    .children(&mut kc)
                    .any(|k| !k.is_named() && k.utf8_text(src).ok() == Some("get"));
                if is_getter
                    && fn_depth == 0
                    && let Some(cls_name) = outer.as_deref()
                    && !name.is_empty()
                {
                    let spec = if let Some(ty) = n.child_by_field_name("return_type") {
                        let raw = clean_ty(text(ty));
                        let resolved = ts_resolve_type_param(n, &raw, src).unwrap_or(raw);
                        Some(FieldSpec::Explicit(resolved))
                    } else {
                        ts_getter_return_expr(n).and_then(|expr| {
                            (!is_null_literal(expr)).then(|| {
                                FieldSpec::Init(receiver_dyn(expr, src, 0).and_then(|(b, s)| {
                                    Some((swap_self_base(b, Some(cls_name))?, s))
                                }))
                            })
                        })
                    };
                    if spec.is_some() {
                        out.push((cls_name.to_string(), name.to_string(), spec));
                    }
                }
                let ctor = outer.is_some() && fn_depth == 0 && name == "constructor";
                (outer, ctor, fn_depth + 1)
            }
            _ => (outer, in_ctor, fn_depth),
        };
        if let Some(cls_name) = cls.as_deref() {
            let assign_spec = |rhs: Node| -> Option<FieldSpec> {
                if is_null_literal(rhs) {
                    return None;
                }
                let resolved = receiver_dyn(rhs, src, 0)
                    .and_then(|(b, s)| Some((swap_self_base(b, Some(cls_name))?, s)));
                Some(if in_ctor {
                    FieldSpec::Init(resolved)
                } else {
                    FieldSpec::Reassign(resolved)
                })
            };
            match n.kind() {
                "assignment" | "assignment_expression" => {
                    if let Some(l) = n.child_by_field_name("left") {
                        let class_body_field = l.kind() == "identifier"
                            && n.parent()
                                .and_then(|p| p.parent())
                                .and_then(|b| b.parent())
                                .is_some_and(|c| c.kind() == "class_definition");
                        let self_attr = matches!(l.kind(), "attribute" | "member_expression")
                            && l.child_by_field_name("object")
                                .is_some_and(|o| matches!(text(o).as_str(), "self" | "this"));
                        let field_node = if self_attr {
                            l.child_by_field_name("attribute")
                                .or_else(|| l.child_by_field_name("property"))
                        } else if class_body_field {
                            Some(l)
                        } else {
                            None
                        };
                        if let Some(f) = field_node {
                            let spec = if let Some(t) = n.child_by_field_name("type") {
                                Some(FieldSpec::Explicit(clean_ty(text(t))))
                            } else if let Some(rhs) = n.child_by_field_name("right") {
                                if class_body_field {
                                    (!is_null_literal(rhs)).then(|| {
                                        FieldSpec::Init(receiver_dyn(rhs, src, 0).and_then(
                                            |(b, s)| Some((swap_self_base(b, Some(cls_name))?, s)),
                                        ))
                                    })
                                } else {
                                    assign_spec(rhs)
                                }
                            } else {
                                None
                            };
                            out.push((cls_name.to_string(), text(f), spec));
                        }
                    }
                }
                "public_field_definition" => {
                    if let Some(f) = n.child_by_field_name("name") {
                        let spec = if let Some(t) = n.child_by_field_name("type") {
                            let raw = clean_ty(text(t));
                            let resolved = ts_resolve_type_param(n, &raw, src).unwrap_or(raw);
                            Some(FieldSpec::Explicit(resolved))
                        } else if let Some(val) = n.child_by_field_name("value") {
                            (!is_null_literal(val)).then(|| {
                                FieldSpec::Init(receiver_dyn(val, src, 0).and_then(|(b, s)| {
                                    Some((swap_self_base(b, Some(cls_name))?, s))
                                }))
                            })
                        } else {
                            None
                        };
                        out.push((cls_name.to_string(), text(f), spec));
                    }
                }
                "property_signature"
                    if n.parent().is_some_and(|p| p.kind() == "interface_body") =>
                {
                    if let (Some(f), Some(t)) =
                        (n.child_by_field_name("name"), n.child_by_field_name("type"))
                    {
                        out.push((
                            cls_name.to_string(),
                            text(f),
                            Some(FieldSpec::Explicit(clean_ty(text(t)))),
                        ));
                    }
                }
                // `constructor(private store: Store)`
                "required_parameter" | "optional_parameter" if in_ctor => {
                    let mut c = n.walk();
                    let property = n
                        .children(&mut c)
                        .any(|k| k.kind() == "accessibility_modifier" || k.kind() == "readonly");
                    if property
                        && let (Some(pat), Some(ty)) = (
                            n.child_by_field_name("pattern"),
                            n.child_by_field_name("type"),
                        )
                    {
                        let raw = clean_ty(text(ty));
                        let resolved = ts_resolve_type_param(n, &raw, src).unwrap_or(raw);
                        out.push((
                            cls_name.to_string(),
                            text(pat),
                            Some(FieldSpec::Explicit(resolved)),
                        ));
                    }
                }
                _ => {}
            }
        }
        let mut c = n.walk();
        for k in n.children(&mut c) {
            stack.push((k, cls.clone(), next_ctor, next_depth));
        }
    }
    out
}

/// Trace a TypeScript, JavaScript or Python receiver to a written type: `this`/`self`, an annotated or constructed local,
/// an annotated parameter, `new T()` or `T()`, followed by fields, method calls and `await`. Anything else gives up.
pub(in crate::ts) fn receiver_dyn(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    if depth > 12 {
        return None;
    }
    let text = |n: Node| n.utf8_text(src).ok().map(str::to_string);
    let then = |inner: Node, step: Step| {
        let (b, mut s) = receiver_dyn(inner, src, depth + 1)?;
        s.push(step);
        Some((b, s))
    };
    let member = |m: Node| {
        let name = m
            .child_by_field_name("property")
            .or_else(|| m.child_by_field_name("attribute"))?;
        text(name)
    };
    match e.kind() {
        "this" => Some((Base::Type("Self".into()), vec![])),
        "super" => ts_super_name(e, src).map(|s| (Base::Type(s), vec![])),
        "identifier" if text(e)? == "self" => Some((Base::Type("Self".into()), vec![])),
        "identifier" => declared_dyn(e, src, depth),
        "member_expression" | "attribute" => {
            let obj = e.child_by_field_name("object")?;
            let m = member(e)?;
            then(obj, Step::Field(m.clone())).or_else(|| {
                ((e.kind() == "member_expression"
                    && obj.kind() == "identifier"
                    && text(obj)?.starts_with(char::is_uppercase))
                    || (e.kind() == "attribute" && obj.kind() == "identifier"))
                    .then(|| Some((Base::Type(text(obj)?), vec![Step::Field(m)])))
                    .flatten()
            })
        }
        "call_expression" | "call" => {
            if e.kind() == "call_expression"
                && !e.parent().is_some_and(|p| p.kind() == "await_expression")
                && let Some(ta) = {
                    let mut kc = e.walk();
                    e.named_children(&mut kc)
                        .find(|k| k.kind() == "type_arguments")
                }
                && ta.named_child_count() == 1
                && let Some(arg) = ta.named_child(0)
                && let Some(ty_text) = text(arg)
                && let Some(name) = head_dyn(&ty_text)
                && !matches!(
                    name.as_str(),
                    "any"
                        | "unknown"
                        | "never"
                        | "object"
                        | "void"
                        | "string"
                        | "number"
                        | "boolean"
                        | "symbol"
                        | "bigint"
                )
            {
                return Some((Base::Type(name), vec![]));
            }
            let f = e.child_by_field_name("function")?;
            match f.kind() {
                "member_expression" | "attribute" => {
                    let obj = f.child_by_field_name("object")?;
                    let m = member(f)?;
                    then(obj, Step::Call(m.clone())).or_else(|| {
                        // Python `pkg.Store(..)`: a class (or function) reached through an imported module (#411).
                        if f.kind() == "attribute" {
                            if m == "ensure_object"
                                && let Some(args) = e.child_by_field_name("arguments")
                                && args.named_child_count() == 1
                                && let Some(arg) =
                                    args.named_child(0).filter(|a| a.kind() == "identifier")
                            {
                                return Some((Base::Type(text(arg)?), vec![]));
                            }
                            let module = py_module_name(obj, src)?;
                            return Some((Base::Call(format!("{module}.{m}")), vec![]));
                        }
                        // TS/JS `Test.createTestingModule(..)`, `NestFactory.create(..)`: static class or exported value call.
                        (obj.kind() == "identifier")
                            .then(|| Some((Base::Static(text(obj)?, m), vec![])))
                            .flatten()
                    })
                }
                // `Store(...)` is a constructor when `Store` is a project class, else `make(...)` returns its declared type.
                "identifier" if e.kind() == "call" && text(f).as_deref() == Some("super") => {
                    py_super_name(e, src).map(|s| (Base::Type(s), vec![]))
                }
                "identifier" => Some((Base::Call(text(f)?), vec![])),
                _ => None,
            }
        }
        "new_expression" => {
            let c = e
                .child_by_field_name("constructor")
                .filter(|c| c.kind() == "identifier")?;
            Some((Base::Type(text(c)?), vec![]))
        }
        "subscript" => {
            let val = e.child_by_field_name("value")?;
            then(val, Step::Call("index".into()))
        }
        "await_expression" => then(e.named_child(0)?, Step::Try),
        "await" | "parenthesized_expression" | "non_null_expression" => {
            receiver_dyn(e.named_child(0)?, src, depth + 1)
        }
        "as_expression" | "satisfies_expression" => {
            if e.kind() == "as_expression"
                && let Some(ty_node) = e.child_by_field_name("type").or_else(|| e.named_child(1))
                && let Some(ty_text) = text(ty_node)
                && let Some(name) = head_dyn(&ty_text)
                && !matches!(
                    name.as_str(),
                    "any"
                        | "unknown"
                        | "never"
                        | "object"
                        | "void"
                        | "string"
                        | "number"
                        | "boolean"
                        | "symbol"
                        | "bigint"
                )
            {
                return Some((Base::Type(name), vec![]));
            }
            receiver_dyn(e.named_child(0)?, src, depth + 1)
        }
        "binary_expression" => {
            let op = e
                .child_by_field_name("operator")
                .and_then(|o| o.utf8_text(src).ok())
                .unwrap_or("");
            if matches!(op, "||" | "??") {
                return e
                    .child_by_field_name("left")
                    .and_then(|l| receiver_dyn(l, src, depth + 1))
                    .or_else(|| {
                        e.child_by_field_name("right")
                            .and_then(|r| receiver_dyn(r, src, depth + 1))
                    });
            }
            None
        }
        _ => None,
    }
}

/// Where a TypeScript or Python variable gets its type before `e`: the nearest declaration or assignment in an enclosing
/// block, or an annotated parameter. A rebinding in between, a loop, `with`, `except` or comprehension variable gives up.
pub(in crate::ts) fn declared_dyn(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    let name = e.utf8_text(src).ok()?;
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let mut child = e;
    while let Some(p) = child.parent() {
        match p.kind() {
            "block" | "module" | "statement_block" | "program" => {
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
                let mut saw_rebind = false;
                for s in before.iter().rev() {
                    if p.kind() == "statement_block"
                        && !saw_rebind
                        && let Some(ty) = ts_guard_instanceof(*s, name, src)
                    {
                        return Some((Base::Type(ty), vec![]));
                    }
                    if s.kind() == "with_statement" {
                        if let Some(val) = py_with_binding(*s, name, src) {
                            return receiver_dyn(val, src, depth + 1);
                        }
                        continue;
                    }
                    if let Some((ty, value)) = binding(*s, name, src) {
                        return match ty {
                            Some(t) => {
                                let resolved = if p.kind() == "statement_block" {
                                    ts_resolve_type_param(*s, &t, src).unwrap_or(t)
                                } else {
                                    t
                                };
                                Some((Base::Type(resolved), vec![]))
                            }
                            None if !saw_rebind => receiver_dyn(value?, src, depth + 1),
                            None => None,
                        };
                    }
                    if p.kind() == "statement_block"
                        && !saw_rebind
                        && let Some((idx, value)) = ts_array_binding(*s, name, src)
                        && let Some((b, mut steps)) = receiver_dyn(value, src, depth + 1)
                    {
                        steps.push(Step::Field(format!("#{idx}")));
                        return Some((b, steps));
                    }
                    if is_ts_direct_rebind(*s, name, src)
                        || (p.kind() != "statement_block" && rebinds(text(*s), name))
                    {
                        if p.kind() != "statement_block" {
                            return None;
                        }
                        saw_rebind = true;
                    }
                }
                if saw_rebind {
                    return None;
                }
            }
            "function_definition"
            | "function_declaration"
            | "function_expression"
            | "function"
            | "method_definition"
            | "arrow_function"
            | "lambda" => {
                let params = p
                    .child_by_field_name("parameters")
                    .or_else(|| p.child_by_field_name("parameter"));
                if params.is_some_and(|x| has_word(text(x), name)) {
                    let ty = param_type(params?, name, src)?;
                    let resolved = ts_resolve_type_param(p, &ty, src).unwrap_or(ty);
                    return Some((Base::Type(resolved), vec![]));
                }
                // Python: a name assigned anywhere in a function is that function's own, never an outer one.
                if p.kind() == "function_definition" && rebinds(text(p), name) {
                    return None;
                }
            }
            // Python comprehensions bind their variable after the expression that uses it.
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let mut c = p.walk();
                if p.named_children(&mut c)
                    .any(|k| k.kind() == "for_in_clause" && has_word(text(k), name))
                {
                    return None;
                }
            }
            "if_statement" => {
                if let Some(cond) = p.child_by_field_name("condition")
                    && p.child_by_field_name("consequence")
                        .is_some_and(|c| c.id() == child.id())
                {
                    if let Some(val) = py_named_expr(cond, name, src) {
                        return receiver_dyn(val, src, depth + 1);
                    }
                    if let Some(ty) = ts_pos_instanceof(cond, name, src) {
                        return Some((Base::Type(ty), vec![]));
                    }
                }
            }
            "binary_expression" => {
                if p.child_by_field_name("operator")
                    .and_then(|o| o.utf8_text(src).ok())
                    == Some("&&")
                    && p.child_by_field_name("right")
                        .is_some_and(|r| r.id() == child.id())
                    && let Some(left) = p.child_by_field_name("left")
                    && let Some(ty) = ts_pos_instanceof(left, name, src)
                {
                    return Some((Base::Type(ty), vec![]));
                }
            }
            "for_statement" => {
                if let Some(left) = p.child_by_field_name("left")
                    && left.kind() == "identifier"
                    && left.utf8_text(src).ok() == Some(name)
                    && let Some(right) = p.child_by_field_name("right")
                    && let Some((b, mut steps)) = receiver_dyn(right, src, depth + 1)
                {
                    steps.push(Step::Call("iter".into()));
                    return Some((b, steps));
                }
                if has_word(
                    &String::from_utf8_lossy(&src[p.start_byte()..child.start_byte()]),
                    name,
                ) {
                    return None;
                }
            }
            "for_in_statement" | "with_statement" | "except_clause" | "catch_clause"
                if has_word(
                    &String::from_utf8_lossy(&src[p.start_byte()..child.start_byte()]),
                    name,
                ) =>
            {
                return None;
            }
            _ => {}
        }
        child = p;
    }
    None
}

pub(in crate::ts) fn class_supers(root: Node, src: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "type_alias_declaration"
            && let Some(alias) = n
                .child_by_field_name("name")
                .and_then(|k| k.utf8_text(src).ok())
            && let Some(val) = n.child_by_field_name("value")
            && let Some(base) = val
                .child_by_field_name("name")
                .or_else(|| (val.kind() == "type_identifier").then_some(val))
                .and_then(|k| k.utf8_text(src).ok())
                .filter(|b| !b.is_empty() && b.chars().all(is_ident))
        {
            out.push((alias.to_string(), base.to_string()));
        }
        if let Some(class) = owner_name(&n, src).filter(|_| n.kind() != "impl_item") {
            let mut c = n.walk();
            // Python names its bases by field (an argument list); the others by node kind.
            let kids = n
                .children(&mut c)
                .filter(|k| matches!(k.kind(), "class_heritage" | "extends_type_clause"));
            for k in n
                .child_by_field_name("superclasses")
                .into_iter()
                .chain(kids)
            {
                let mut ids = vec![k];
                while let Some(x) = ids.pop() {
                    match x.kind() {
                        "identifier"
                        | "type_identifier"
                        | "attribute"
                        | "member_expression"
                        | "nested_type_identifier" => {
                            if let Ok(t) = x.utf8_text(src) {
                                out.push((class.clone(), t.to_string()));
                            }
                        }
                        "type_arguments" | "arguments" | "keyword_argument" => {}
                        // `Generic[T]`: the base, not its parameters.
                        "subscript" => ids.extend(x.child_by_field_name("value")),
                        _ => {
                            let mut c = x.walk();
                            ids.extend(x.named_children(&mut c));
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
