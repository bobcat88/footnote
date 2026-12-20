use super::{has_word, head, owner_name};
use crate::ts::{Base, Step};
use tree_sitter::Node;

pub(in crate::ts) fn is_rust_test_mod_name(name: &str) -> bool {
    matches!(name, "test" | "tests") || name.ends_with("_test") || name.ends_with("_tests")
}

/// Nesting limit for `all(...)` in a `#[cfg]`: deeper input is treated as not requiring `test` (fail closed).
pub(in crate::ts) const MAX_CFG_DEPTH: usize = 32;

pub(in crate::ts) fn cfg_expr_requires_test(expr: &str) -> bool {
    cfg_requires_test_at(expr, 0)
}

pub(in crate::ts) fn cfg_requires_test_at(expr: &str, level: usize) -> bool {
    if level > MAX_CFG_DEPTH {
        return false;
    }
    let s = expr.trim();
    if s == "test" {
        return true;
    }
    let Some(rest) = s.strip_prefix("all") else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(inner) = rest.strip_prefix('(').and_then(|x| x.strip_suffix(')')) else {
        return false;
    };
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                let Some(d) = depth.checked_sub(1) else {
                    return false;
                };
                depth = d;
            }
            ',' if depth == 0 => {
                args.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_str || depth != 0 {
        return false;
    }
    args.push(&inner[start..]);
    args.into_iter().any(|a| cfg_requires_test_at(a, level + 1))
}

pub(in crate::ts) fn rust_attr_is_cfg_test(attr: Node, src: &[u8]) -> bool {
    if attr.kind() != "attribute" {
        return false;
    }
    let Some(path_node) = attr.named_child(0) else {
        return false;
    };
    if !matches!(path_node.kind(), "identifier" | "scoped_identifier") {
        return false;
    }
    let Ok(path_text) = path_node.utf8_text(src) else {
        return false;
    };
    let path_text = path_text.trim();
    if path_text != "cfg" && !path_text.ends_with("::cfg") {
        return false;
    }
    let Some(args) = attr
        .child_by_field_name("arguments")
        .and_then(|n| n.utf8_text(src).ok())
    else {
        return false;
    };
    let Some(inner) = args
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    cfg_expr_requires_test(inner)
}

pub(in crate::ts) fn rust_attr_is_test_fn(attr: Node, src: &[u8]) -> bool {
    if rust_attr_is_cfg_test(attr, src) {
        return true;
    }
    if attr.kind() != "attribute" || attr.child_by_field_name("value").is_some() {
        return false;
    }
    let Some(path_node) = attr.named_child(0) else {
        return false;
    };
    if !matches!(path_node.kind(), "identifier" | "scoped_identifier") {
        return false;
    }
    let Ok(path_text) = path_node.utf8_text(src) else {
        return false;
    };
    let last = path_text.split("::").last().map(str::trim).unwrap_or("");
    matches!(last, "test" | "rstest" | "test_case" | "wasm_bindgen_test")
}

pub(in crate::ts) fn rust_preceding_attr_matches(
    node: Node,
    src: &[u8],
    pred: impl Fn(Node, &[u8]) -> bool,
) -> bool {
    let mut sib = node.prev_sibling();
    while let Some(cur) = sib {
        match cur.kind() {
            "attribute_item" => {
                if cur.named_child(0).is_some_and(|attr| pred(attr, src)) {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        sib = cur.prev_sibling();
    }
    false
}

pub(in crate::ts) fn rust_has_inner_cfg_test(container: Node, src: &[u8]) -> bool {
    let mut c = container.walk();
    container.named_children(&mut c).any(|k| {
        k.kind() == "inner_attribute_item"
            && k.named_child(0)
                .is_some_and(|attr| rust_attr_is_cfg_test(attr, src))
    })
}

pub(in crate::ts) fn rust_is_test_def(node: Node, src: &[u8]) -> bool {
    if rust_preceding_attr_matches(node, src, rust_attr_is_test_fn) {
        return true;
    }
    let mut p = node.parent();
    while let Some(x) = p {
        match x.kind() {
            "mod_item"
                if x.child_by_field_name("name")
                    .and_then(|n| n.utf8_text(src).ok())
                    .is_some_and(is_rust_test_mod_name)
                    || rust_preceding_attr_matches(x, src, rust_attr_is_cfg_test) =>
            {
                return true;
            }
            "impl_item" if rust_preceding_attr_matches(x, src, rust_attr_is_cfg_test) => {
                return true;
            }
            "function_item" if rust_preceding_attr_matches(x, src, rust_attr_is_test_fn) => {
                return true;
            }
            "declaration_list" | "source_file" if rust_has_inner_cfg_test(x, src) => {
                return true;
            }
            _ => {}
        }
        p = x.parent();
    }
    false
}

pub(in crate::ts) fn rust_trait_links(root: Node, src: &[u8]) -> Vec<(String, String)> {
    let text = |n: Node| n.utf8_text(src).ok().map(|t| t.trim().to_string());
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "impl_item" => {
                if let (Some(t), Some(tr)) = (
                    n.child_by_field_name("type").and_then(text),
                    n.child_by_field_name("trait").and_then(text),
                ) && !["Box<", "Arc<", "Rc<"]
                    .iter()
                    .any(|w| t.trim_start_matches(['&', ' ']).starts_with(w))
                {
                    out.push((t, tr));
                }
            }
            "trait_item" => {
                if let (Some(name), Some(bounds)) = (
                    n.child_by_field_name("name").and_then(text),
                    n.child_by_field_name("bounds"),
                ) {
                    let mut c = bounds.walk();
                    out.extend(bounds.named_children(&mut c).filter_map(|b| {
                        matches!(
                            b.kind(),
                            "type_identifier" | "generic_type" | "scoped_type_identifier"
                        )
                        .then(|| text(b))
                        .flatten()
                        .map(|b| (name.clone(), b))
                    }));
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out
}

/// Given a `use` text and an alias `bound`, return the original item name if `...Orig as bound` appears.
pub(in crate::ts) fn rust_use_orig_name<'a>(text: &'a str, bound: &str) -> Option<&'a str> {
    let needle = format!(" as {bound}");
    let idx = text.match_indices(&needle).find_map(|(i, _)| {
        let after = text[i + needle.len()..].chars().next();
        (!after.is_some_and(|c| c.is_alphanumeric() || c == '_')).then_some(i)
    })?;
    let before = text[..idx].trim_end();
    let orig = before
        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .filter(|s| !s.is_empty())?;
    (orig != bound).then_some(orig)
}

pub(in crate::ts) fn impl_names_a_path(item: &Node, src: &[u8]) -> bool {
    item.kind() == "impl_item"
        && item
            .child_by_field_name("type")
            .and_then(|t| t.utf8_text(src).ok())
            .is_some_and(|t| t.split('<').next().unwrap_or("").contains("::"))
}

pub(in crate::ts) fn impl_owner(n: &Node, src: &[u8]) -> Option<String> {
    let mut p = n.parent();
    while let Some(x) = p {
        if let Some(o) = owner_name(&x, src) {
            return Some(o);
        }
        p = x.parent();
    }
    None
}

pub(in crate::ts) fn receiver(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    if depth > 48 {
        return None;
    }
    let text = |n: Node| n.utf8_text(src).ok().map(str::to_string);
    let then = |inner: Node, step: Step| {
        let (b, mut s) = receiver(inner, src, depth + 1)?;
        s.push(step);
        Some((b, s))
    };
    match e.kind() {
        "self" => Some((Base::Type("Self".into()), vec![])),
        "identifier" => declared(e, src, depth),
        "field_expression" => then(
            e.child_by_field_name("value")?,
            Step::Field(text(e.child_by_field_name("field")?)?),
        ),
        "call_expression" => {
            let f = e.child_by_field_name("function")?;
            match f.kind() {
                "field_expression" => then(
                    f.child_by_field_name("value")?,
                    Step::Call(text(f.child_by_field_name("field")?)?),
                ),
                "scoped_identifier" => Some((
                    Base::Static(
                        text(f.child_by_field_name("path")?)?,
                        text(f.child_by_field_name("name")?)?,
                    ),
                    vec![],
                )),
                "identifier" => Some((Base::Call(text(f)?), vec![])),
                _ => None,
            }
        }
        "try_expression" => then(e.named_child(0)?, Step::Try),
        "reference_expression" => receiver(e.child_by_field_name("value")?, src, depth + 1),
        "parenthesized_expression" | "await_expression" => {
            receiver(e.named_child(0)?, src, depth + 1)
        }
        "struct_expression" => Some((Base::Type(text(e.child_by_field_name("name")?)?), vec![])),
        _ => None,
    }
}

/// Where a Rust variable is declared before `e`: the nearest `let` in an enclosing block (so shadowing holds) or a
/// parameter of the enclosing function. A closure argument, a loop, `if let` or match pattern with that name gives up.
pub(in crate::ts) fn declared(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    let name = e.utf8_text(src).ok()?;
    let mut child = e;
    while let Some(p) = child.parent() {
        match p.kind() {
            "block" => {
                let mut c = p.walk();
                let lets: Vec<Node> = p
                    .named_children(&mut c)
                    .take_while(|k| k.end_byte() <= child.start_byte())
                    .filter(|k| k.kind() == "let_declaration")
                    .collect();
                for l in lets.iter().rev() {
                    let pat = l.child_by_field_name("pattern")?.utf8_text(src).ok()?;
                    if strip_pat_binding(pat) == name {
                        if let Some(t) = l.child_by_field_name("type") {
                            return Some((Base::Type(t.utf8_text(src).ok()?.into()), vec![]));
                        }
                        return receiver(l.child_by_field_name("value")?, src, depth + 1);
                    }
                    if has_word(pat, name) {
                        return None; // bound inside a tuple or struct pattern
                    }
                }
            }
            "function_item" => {
                let params = p.child_by_field_name("parameters")?;
                let mut c = params.walk();
                let found = params
                    .named_children(&mut c)
                    .filter(|k| k.kind() == "parameter")
                    .find(|k| {
                        k.child_by_field_name("pattern")
                            .and_then(|x| x.utf8_text(src).ok())
                            .is_some_and(|x| strip_pat_binding(x) == name)
                    })?;
                let raw_ty = found.child_by_field_name("type")?.utf8_text(src).ok()?;
                let ty = rust_generic_bound(p, raw_ty, src).unwrap_or_else(|| raw_ty.into());
                return Some((Base::Type(ty), vec![]));
            }
            "closure_expression" | "for_expression" | "if_expression" | "while_expression"
            | "match_arm" => {
                // `|dir: Dir| dir.create()`: a closure parameter with a written type is that type (#413).
                if p.kind() == "closure_expression"
                    && let Some(ty) = closure_param_type(p, name, src)
                {
                    return Some((Base::Type(ty), vec![]));
                }
                if p.kind() == "for_expression"
                    && p.child_by_field_name("pattern")
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|x| strip_pat_binding(x) == name)
                    && let Some(val) = p.child_by_field_name("value")
                {
                    let (b, mut s) = receiver(val, src, depth + 1)?;
                    s.push(Step::Call("__iter__".into()));
                    return Some((b, s));
                }
                if matches!(p.kind(), "if_expression" | "while_expression")
                    && let Some(cond) = p.child_by_field_name("condition")
                    && cond.kind() == "let_condition"
                    && let (Some(pat), Some(val)) = (
                        cond.child_by_field_name("pattern"),
                        cond.child_by_field_name("value"),
                    )
                {
                    if rust_pattern_binds_unwrap(pat, name, src) {
                        let (b, mut s) = receiver(val, src, depth + 1)?;
                        s.push(Step::Try);
                        return Some((b, s));
                    }
                    if let Some(vkey) = rust_pattern_binds_tuple_var(pat, name, src) {
                        return Some((Base::Static("__vty__".into(), vkey), vec![]));
                    }
                }
                if p.kind() == "match_arm"
                    && let Some(pat) = p.child_by_field_name("pattern")
                {
                    if rust_pattern_binds_unwrap(pat, name, src)
                        && let Some(val) = p
                            .parent()
                            .and_then(|m| m.parent())
                            .filter(|m| m.kind() == "match_expression")
                            .and_then(|m| m.child_by_field_name("value"))
                    {
                        let (b, mut s) = receiver(val, src, depth + 1)?;
                        s.push(Step::Try);
                        return Some((b, s));
                    }
                    if let Some(vkey) = rust_pattern_binds_tuple_var(pat, name, src) {
                        return Some((Base::Static("__vty__".into(), vkey), vec![]));
                    }
                }
                let is_bound = match p.kind() {
                    "closure_expression" => p
                        .child_by_field_name("parameters")
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|t| has_word(t, name)),
                    "for_expression" | "match_arm" => p
                        .child_by_field_name("pattern")
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|t| has_word(t, name)),
                    "if_expression" | "while_expression" => p
                        .child_by_field_name("condition")
                        .filter(|c| c.kind() == "let_condition")
                        .and_then(|c| c.child_by_field_name("pattern"))
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|t| has_word(t, name)),
                    _ => false,
                };
                if is_bound {
                    return None;
                }
            }
            _ => {}
        }
        child = p;
    }
    None
}

/// The written type of the closure parameter `name` (`|dir: Dir, mut cmd: TestCommand|`); none for an untyped or destructured one.
pub(in crate::ts) fn closure_param_type(closure: Node, name: &str, src: &[u8]) -> Option<String> {
    let params = closure.child_by_field_name("parameters")?;
    let mut c = params.walk();
    let found = params
        .named_children(&mut c)
        .filter(|k| k.kind() == "parameter")
        .find(|k| {
            k.child_by_field_name("pattern")
                .and_then(|x| x.utf8_text(src).ok())
                .is_some_and(|x| x.trim_start_matches("mut ").trim() == name)
        })?;
    Some(
        found
            .child_by_field_name("type")?
            .utf8_text(src)
            .ok()?
            .into(),
    )
}

fn strip_pat_binding(pat: &str) -> &str {
    let mut s = pat.trim();
    loop {
        if let Some(rest) = s.strip_prefix("ref ").or_else(|| s.strip_prefix("mut ")) {
            s = rest.trim_start();
        } else {
            return s;
        }
    }
}

/// Whether `pat` is `Some(name)` or `Ok(name)` (with optional `ref`/`mut` and `Option::`/`Result::` prefix).
fn rust_pattern_binds_unwrap(pat: Node, name: &str, src: &[u8]) -> bool {
    let mut stack = vec![pat];
    while let Some(n) = stack.pop() {
        if n.kind() == "tuple_struct_pattern"
            && let Some(ty) = n.child_by_field_name("type").or_else(|| n.named_child(0))
            && let Ok(ty_txt) = ty.utf8_text(src)
            && matches!(ty_txt.rsplit("::").next(), Some("Some" | "Ok"))
        {
            let mut c = n.walk();
            for kid in n.named_children(&mut c).skip(1) {
                if kid
                    .utf8_text(src)
                    .ok()
                    .is_some_and(|t| strip_pat_binding(t) == name)
                {
                    return true;
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    false
}

/// If `pat` is `Enum::Variant(name)` (not `Some`/`Ok`), return `"Enum::Variant"`.
fn rust_pattern_binds_tuple_var(pat: Node, name: &str, src: &[u8]) -> Option<String> {
    let mut stack = vec![pat];
    while let Some(n) = stack.pop() {
        if n.kind() == "tuple_struct_pattern"
            && let Some(ty) = n.child_by_field_name("type").or_else(|| n.named_child(0))
            && let Ok(ty_txt) = ty.utf8_text(src)
            && let Some((enum_part, var_part)) = ty_txt.rsplit_once("::")
            && !matches!(var_part, "Some" | "Ok" | "Err")
        {
            let mut c = n.walk();
            for kid in n.named_children(&mut c).skip(1) {
                if kid
                    .utf8_text(src)
                    .ok()
                    .is_some_and(|t| strip_pat_binding(t) == name)
                {
                    let enum_name = enum_part.rsplit("::").next().unwrap_or(enum_part).trim();
                    return Some(format!("{enum_name}::{var_part}"));
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    None
}

/// Resolve a generic type parameter `T` (or `&T` / `&mut T`) to its trait bound on `func` or enclosing `impl_item`.
fn rust_generic_bound(func: Node, raw_ty: &str, src: &[u8]) -> Option<String> {
    let param_name = head(raw_ty);
    if param_name.is_empty() {
        return None;
    }
    let mut scopes = vec![func];
    if let Some(imp) = func
        .parent()
        .and_then(|p| p.parent())
        .filter(|p| p.kind() == "impl_item")
    {
        scopes.push(imp);
    }
    for scope in scopes {
        if let Some(tp) = scope.child_by_field_name("type_parameters") {
            let mut c = tp.walk();
            for child in tp.named_children(&mut c) {
                if child.kind() == "constrained_type_parameter"
                    && child
                        .child_by_field_name("left")
                        .and_then(|x| x.utf8_text(src).ok())
                        == Some(param_name.as_str())
                    && let Some(bounds) = child.child_by_field_name("bounds")
                    && let Some(first_bound) = bounds.named_child(0)
                    && let Ok(b) = first_bound.utf8_text(src)
                {
                    return Some(b.trim().to_string());
                }
            }
        }
        let mut c = scope.walk();
        for child in scope.named_children(&mut c) {
            if child.kind() == "where_clause" {
                let mut wc = child.walk();
                for pred in child.named_children(&mut wc) {
                    if pred.kind() == "where_predicate"
                        && pred
                            .child_by_field_name("left")
                            .and_then(|x| x.utf8_text(src).ok())
                            == Some(param_name.as_str())
                        && let Some(bounds) = pred.child_by_field_name("bounds")
                        && let Some(first_bound) = bounds.named_child(0)
                        && let Ok(b) = first_bound.utf8_text(src)
                    {
                        return Some(b.trim().to_string());
                    }
                }
            }
        }
    }
    None
}
