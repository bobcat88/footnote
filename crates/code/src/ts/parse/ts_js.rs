use super::{
    MAX_AST_DEPTH, has_word, head_dyn, impl_owner, owner_name, qualifier, receiver_dyn,
    swap_self_base,
};
use crate::ts::{Call, Def, range};
use rustc_hash::FxHashSet;
use tree_sitter::Node;

pub(in crate::ts) fn ts_decorated_span(node: &Node, name: &str, src: &[u8]) -> [i32; 4] {
    let matches_overload = |n: Node| -> bool {
        let sig = if n.kind() == "export_statement" {
            let mut c = n.walk();
            n.named_children(&mut c)
                .find(|k| k.kind() == "function_signature")
        } else {
            Some(n)
        };
        let Some(sig) = sig else {
            return false;
        };
        matches!(sig.kind(), "method_signature" | "function_signature")
            && sig
                .child_by_field_name("name")
                .and_then(|k| k.utf8_text(src).ok())
                == Some(name)
    };
    let mut first = if node.kind() == "function_declaration"
        && node
            .parent()
            .is_some_and(|p| p.kind() == "export_statement")
    {
        node.parent().unwrap_or(*node)
    } else {
        *node
    };
    while let Some(prev) = first.prev_named_sibling() {
        if prev.kind() == "decorator" || matches_overload(prev) {
            first = prev;
        } else {
            break;
        }
    }
    let a = first.start_position();
    let b = node.end_position();
    [a.row as i32, a.column as i32, b.row as i32, b.column as i32]
}

/// Resolve a bare generic type parameter name (`T`) to its `extends` constraint or default type from enclosing
/// function, method, class, or interface `type_parameters`.
pub(in crate::ts) fn ts_resolve_type_param(node: Node, ty: &str, src: &[u8]) -> Option<String> {
    let mut promise_depth = 0usize;
    let mut cur_ty = ty.trim();
    while let Some(inner) = cur_ty
        .strip_prefix("Promise<")
        .and_then(|s| s.strip_suffix('>'))
    {
        promise_depth += 1;
        if promise_depth > MAX_AST_DEPTH {
            return None;
        }
        cur_ty = inner.trim();
    }
    let name = head_dyn(cur_ty)?;
    let mut cur = Some(node);
    while let Some(n) = cur {
        if let Some(tp_list) = n.child_by_field_name("type_parameters") {
            let mut c = tp_list.walk();
            for tp in tp_list.named_children(&mut c) {
                if tp.kind() == "type_parameter"
                    && tp
                        .child_by_field_name("name")
                        .and_then(|k| k.utf8_text(src).ok())
                        == Some(name.as_str())
                {
                    if let Some(constraint) = tp
                        .child_by_field_name("constraint")
                        .or_else(|| tp.child_by_field_name("value"))
                        .and_then(|k| k.utf8_text(src).ok())
                    {
                        let cleaned = constraint
                            .trim()
                            .trim_start_matches("extends")
                            .trim_start_matches('=')
                            .trim();
                        if !cleaned.is_empty() {
                            let mut out = cleaned.to_string();
                            for _ in 0..promise_depth {
                                out = format!("Promise<{out}>");
                            }
                            return Some(out);
                        }
                    }
                    return None;
                }
            }
        }
        cur = n.parent();
    }
    None
}

/// If a getter `method_definition` has a single `return <expr>;` statement in its body, return `<expr>`.
pub(in crate::ts) fn ts_getter_return_expr<'a>(method: Node<'a>) -> Option<Node<'a>> {
    let body = method.child_by_field_name("body")?;
    let mut c = body.walk();
    let stmts: Vec<Node<'a>> = body.named_children(&mut c).collect();
    let [stmt] = stmts[..] else {
        return None;
    };
    (stmt.kind() == "return_statement")
        .then(|| stmt.named_child(0))
        .flatten()
}

/// Extract module-level TS/JS `const`/`let`/`var` bindings initialized to callables (`export const Get = ...`) or
/// class instances (`export const NestFactory = new NestFactoryStatic()`) that `TAGS_QUERY` does not capture.
pub(in crate::ts) fn ts_const_defs(root: Node, src: &[u8], defs: &mut Vec<Def>) {
    let mut added: Vec<Def> = Vec::new();
    let existing: FxHashSet<(&str, [i32; 4])> =
        defs.iter().map(|d| (d.name.as_str(), d.range)).collect();
    let mut c = root.walk();
    for top in root.named_children(&mut c) {
        if top.kind() == "export_statement" {
            let mut ec = top.walk();
            if let Some(ta) = top
                .named_children(&mut ec)
                .find(|k| k.kind() == "type_alias_declaration")
            {
                if let Some(name_node) = ta.child_by_field_name("name")
                    && let Ok(name) = name_node.utf8_text(src)
                    && !existing.contains(&(name, range(&name_node)))
                {
                    let sig = super::first_line_sig(&src[ta.start_byte()..ta.end_byte()]);
                    added.push(Def::new(
                        name.to_string(),
                        "type",
                        range(&name_node),
                        range(&ta),
                        sig,
                    ));
                }
                continue;
            }
        }
        let decl = match top.kind() {
            "lexical_declaration" | "variable_declaration" => top,
            "export_statement" => {
                let mut ec = top.walk();
                let Some(inner) = top
                    .named_children(&mut ec)
                    .find(|k| matches!(k.kind(), "lexical_declaration" | "variable_declaration"))
                else {
                    continue;
                };
                inner
            }
            _ => continue,
        };
        let mut dc = decl.walk();
        for d in decl.named_children(&mut dc) {
            if d.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = d
                .child_by_field_name("name")
                .filter(|n| n.kind() == "identifier")
            else {
                continue;
            };
            let Ok(name) = name_node.utf8_text(src) else {
                continue;
            };
            let r = range(&name_node);
            if existing.contains(&(name, r)) {
                continue;
            }
            let Some(val) = d.child_by_field_name("value") else {
                continue;
            };
            let sig = super::first_line_sig(&src[decl.start_byte()..decl.end_byte()]);
            if val.kind() == "new_expression"
                && let Some(ctor) = val
                    .child_by_field_name("constructor")
                    .filter(|n| n.kind() == "identifier")
                && let Ok(cls) = ctor.utf8_text(src)
            {
                let mut def = Def::new(name.to_string(), "value", r, range(&d), sig);
                def.ret = Some(cls.to_string());
                added.push(def);
                continue;
            }
            if matches!(
                val.kind(),
                "call_expression"
                    | "identifier"
                    | "member_expression"
                    | "parenthesized_expression"
                    | "binary_expression"
                    | "ternary_expression"
                    | "as_expression"
                    | "satisfies_expression"
                    | "non_null_expression"
            ) {
                let mut def = Def::new(name.to_string(), "function", r, r, sig);
                def.ret = d
                    .child_by_field_name("type")
                    .and_then(|t| t.utf8_text(src).ok())
                    .map(|t| t.trim_start_matches(':').trim().to_string());
                added.push(def);
            }
        }
    }
    defs.extend(added);
}

/// Infer `ClassName` (or `Promise<ClassName>` for `async`) when a TS/JS function or method has no return type
/// annotation and its body is a single `return new ClassName(...)`.
pub(in crate::ts) fn ts_infer_new_return(node: Node, src: &[u8]) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let expr = if body.kind() == "statement_block" {
        let mut c = body.walk();
        let stmts: Vec<Node> = body.named_children(&mut c).collect();
        let [stmt] = stmts[..] else { return None };
        (stmt.kind() == "return_statement")
            .then(|| stmt.named_child(0))
            .flatten()?
    } else {
        body
    };
    if expr.kind() != "new_expression" {
        return None;
    }
    let cls = expr
        .child_by_field_name("constructor")
        .filter(|n| n.kind() == "identifier")
        .and_then(|n| n.utf8_text(src).ok())?;
    let mut kc = node.walk();
    let is_async = node
        .children(&mut kc)
        .any(|k| !k.is_named() && k.utf8_text(src).ok() == Some("async"));
    Some(if is_async {
        format!("Promise<{cls}>")
    } else {
        cls.to_string()
    })
}

/// The `extends` base class name of the enclosing TS/JS class around `super`.
pub(in crate::ts) fn ts_super_name(node: Node, src: &[u8]) -> Option<String> {
    let mut cur = node.parent();
    while let Some(n) = cur {
        if matches!(
            n.kind(),
            "class_declaration" | "abstract_class_declaration" | "class"
        ) {
            let mut c = n.walk();
            for k in n.children(&mut c) {
                if k.kind() == "class_heritage" {
                    let mut hc = k.walk();
                    for h in k.named_children(&mut hc) {
                        if h.kind() == "extends_clause"
                            && let Some(val) =
                                h.child_by_field_name("value").or_else(|| h.named_child(0))
                            && let Ok(t) = val.utf8_text(src)
                        {
                            return head_dyn(t);
                        }
                    }
                }
            }
            return None;
        }
        cur = n.parent();
    }
    None
}

/// Whether a TS/JS statement directly declares or assigns `name` (not a nested callback like `beforeEach(() => ...)`).
pub(in crate::ts) fn is_ts_direct_rebind(s: Node, name: &str, src: &[u8]) -> bool {
    let mut stack = vec![(s, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        match node.kind() {
            "lexical_declaration" | "variable_declaration" => {
                let mut c = node.walk();
                if node.named_children(&mut c).any(|d| {
                    d.kind() == "variable_declarator"
                        && d.child_by_field_name("name")
                            .is_some_and(|n| n.utf8_text(src).is_ok_and(|t| has_word(t, name)))
                }) {
                    return true;
                }
            }
            "expression_statement" => {
                if node
                    .named_child(0)
                    .filter(|a| {
                        matches!(
                            a.kind(),
                            "assignment_expression" | "augmented_assignment_expression"
                        )
                    })
                    .and_then(|a| a.child_by_field_name("left"))
                    .is_some_and(|l| l.utf8_text(src).is_ok_and(|t| t.trim() == name))
                {
                    return true;
                }
            }
            "if_statement" | "statement_block" | "else_clause" | "for_statement"
            | "for_in_statement" | "while_statement" | "do_statement" | "try_statement"
            | "catch_clause" | "finally_clause" | "switch_statement" | "switch_body"
            | "switch_case" | "switch_default"
                if depth < MAX_AST_DEPTH =>
            {
                let mut c = node.walk();
                stack.extend(node.named_children(&mut c).map(|k| (k, depth + 1)));
            }
            _ => {}
        }
    }
    false
}

/// Whether `node` is a JS/TS member assignment of an inline function to a standard DOM `on*` event handler
/// (e.g. `script.onload = () => ...`, `el.onerror = function() {}`), which is invoked by the runtime rather than callers.
pub(in crate::ts) fn is_dom_event_handler_assign(node: Node, name: &str) -> bool {
    if node.kind() != "assignment_expression" {
        return false;
    }
    if !node
        .child_by_field_name("left")
        .is_some_and(|l| l.kind() == "member_expression")
    {
        return false;
    }
    if !node
        .child_by_field_name("right")
        .is_some_and(|r| matches!(r.kind(), "arrow_function" | "function_expression"))
    {
        return false;
    }
    is_dom_event_handler_prop(name)
}

fn is_dom_event_handler_prop(name: &str) -> bool {
    matches!(
        name,
        "onabort"
            | "onanimationcancel"
            | "onanimationend"
            | "onanimationiteration"
            | "onanimationstart"
            | "onbeforeunload"
            | "onblur"
            | "oncancel"
            | "oncanplay"
            | "oncanplaythrough"
            | "onchange"
            | "onclick"
            | "onclose"
            | "oncontextmenu"
            | "oncopy"
            | "oncut"
            | "ondblclick"
            | "ondrag"
            | "ondragend"
            | "ondragenter"
            | "ondragleave"
            | "ondragover"
            | "ondragstart"
            | "ondrop"
            | "ondurationchange"
            | "onended"
            | "onerror"
            | "onfocus"
            | "onfocusin"
            | "onfocusout"
            | "onformdata"
            | "onhashchange"
            | "oninput"
            | "oninvalid"
            | "onkeydown"
            | "onkeypress"
            | "onkeyup"
            | "onlanguagechange"
            | "onload"
            | "onloadeddata"
            | "onloadedmetadata"
            | "onloadend"
            | "onloadstart"
            | "onmessage"
            | "onmessageerror"
            | "onmousedown"
            | "onmouseenter"
            | "onmouseleave"
            | "onmousemove"
            | "onmouseout"
            | "onmouseover"
            | "onmouseup"
            | "onoffline"
            | "ononline"
            | "onopen"
            | "onpagehide"
            | "onpageshow"
            | "onpaste"
            | "onpause"
            | "onplay"
            | "onplaying"
            | "onpointercancel"
            | "onpointerdown"
            | "onpointerenter"
            | "onpointerleave"
            | "onpointermove"
            | "onpointerout"
            | "onpointerover"
            | "onpointerup"
            | "onpopstate"
            | "onprogress"
            | "onratechange"
            | "onreadystatechange"
            | "onrejectionhandled"
            | "onreset"
            | "onresize"
            | "onscroll"
            | "onscrollend"
            | "onseeked"
            | "onseeking"
            | "onselect"
            | "onselectionchange"
            | "onstalled"
            | "onstorage"
            | "onsubmit"
            | "onsuspend"
            | "ontimeupdate"
            | "ontoggle"
            | "ontouchcancel"
            | "ontouchend"
            | "ontouchmove"
            | "ontouchstart"
            | "ontransitioncancel"
            | "ontransitionend"
            | "ontransitionrun"
            | "ontransitionstart"
            | "onunhandledrejection"
            | "onunload"
            | "onvolumechange"
            | "onwaiting"
            | "onwheel"
    )
}

/// Fused single-pass TS/JS AST walk extracting callable fields (`public_field_definition` / `property_signature`
/// typed with a `function_type`) and, for TypeScript/TSX, generic call expressions (`fn<T>(...)`).
pub(in crate::ts) fn ts_callable_and_generic(
    root: Node,
    src: &[u8],
    is_ts: bool,
    defs: &mut Vec<Def>,
    calls: &mut Vec<Call>,
) {
    let mut added_defs: Vec<Def> = Vec::new();
    let existing_defs: FxHashSet<(&str, [i32; 4])> =
        defs.iter().map(|d| (d.name.as_str(), d.range)).collect();
    let existing_calls: FxHashSet<[i32; 4]> = if is_ts {
        calls.iter().map(|c| c.range).collect()
    } else {
        FxHashSet::default()
    };
    let mut stack: Vec<(Node, Option<std::rc::Rc<str>>)> = vec![(root, None)];
    while let Some((n, outer)) = stack.pop() {
        let cls: Option<std::rc::Rc<str>> = match n.kind() {
            "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "class" => owner_name(&n, src)
                .filter(|s| !s.is_empty())
                .map(std::rc::Rc::from),
            _ => outer.clone(),
        };
        if let Some(cls_name) = cls.as_deref()
            && matches!(n.kind(), "public_field_definition" | "property_signature")
            && n.child_by_field_name("value").is_none()
            && let Some(name_node) = n.child_by_field_name("name")
            && let Some(ty_node) = n.child_by_field_name("type")
        {
            let mut tc = ty_node.walk();
            let has_fn_ty = ty_node.kind() == "function_type"
                || ty_node
                    .named_children(&mut tc)
                    .any(|k| k.kind() == "function_type");
            if has_fn_ty
                && let Ok(name) = name_node.utf8_text(src)
                && !existing_defs.contains(&(name, range(&name_node)))
            {
                let sig = super::first_line_sig(&src[n.start_byte()..n.end_byte()]);
                let mut def = Def::new(
                    name.to_string(),
                    "function",
                    range(&name_node),
                    range(&n),
                    sig,
                );
                def.owner = Some(cls_name.to_string());
                added_defs.push(def);
            }
        }
        if is_ts
            && n.kind() == "call_expression"
            && {
                let mut kc = n.walk();
                n.named_children(&mut kc)
                    .any(|k| k.kind() == "type_arguments")
            }
            && let Some(f) = n.child_by_field_name("function")
        {
            let name_node = match f.kind() {
                "identifier" => Some(f),
                "member_expression" => f.child_by_field_name("property"),
                _ => None,
            };
            if let Some(name_n) = name_node
                && let Ok(text) = name_n.utf8_text(src)
            {
                let r = range(&name_n);
                if !existing_calls.contains(&r) {
                    let (qualifier, member) = qualifier(&n, &name_n, src);
                    let recv = if member {
                        f.child_by_field_name("object")
                            .and_then(|o| receiver_dyn(o, src, 0))
                            .and_then(|(b, s)| {
                                let o = impl_owner(&n, src);
                                Some((swap_self_base(b, o.as_deref())?, s))
                            })
                    } else {
                        None
                    };
                    let mut call = Call::new(text.into(), qualifier, r);
                    call.member = member;
                    call.recv = recv;
                    calls.push(call);
                }
            }
        }
        let mut c = n.walk();
        for k in n.named_children(&mut c) {
            stack.push((k, cls.clone()));
        }
    }
    defs.extend(added_defs);
}

/// `name instanceof Type` (possibly inside `&&` chain), returning `Type`.
pub(in crate::ts) fn ts_pos_instanceof(n: Node, name: &str, src: &[u8]) -> Option<String> {
    let mut stack = vec![(n, 0usize)];
    while let Some((mut cur, depth)) = stack.pop() {
        if depth > MAX_AST_DEPTH {
            continue;
        }
        while cur.kind() == "parenthesized_expression" {
            let Some(inner) = cur.named_child(0) else {
                break;
            };
            cur = inner;
        }
        if cur.kind() == "binary_expression" {
            let op = cur
                .child_by_field_name("operator")
                .and_then(|o| o.utf8_text(src).ok())
                .unwrap_or("");
            if op == "instanceof" {
                let Some(left) = cur.child_by_field_name("left") else {
                    continue;
                };
                let Some(right) = cur.child_by_field_name("right") else {
                    continue;
                };
                if left.kind() == "identifier"
                    && left.utf8_text(src).ok() == Some(name)
                    && right.kind() == "identifier"
                {
                    return right.utf8_text(src).ok().map(str::to_string);
                }
            } else if op == "&&" && depth < MAX_AST_DEPTH {
                if let Some(right) = cur.child_by_field_name("right") {
                    stack.push((right, depth + 1));
                }
                if let Some(left) = cur.child_by_field_name("left") {
                    stack.push((left, depth + 1));
                }
            }
        }
    }
    None
}

/// `if (!(name instanceof Type)) { return ...; }` (or `throw`), returning `Type` for statements after the guard.
pub(in crate::ts) fn ts_guard_instanceof(stmt: Node, name: &str, src: &[u8]) -> Option<String> {
    if stmt.kind() != "if_statement" {
        return None;
    }
    let mut cond = stmt.child_by_field_name("condition")?;
    while cond.kind() == "parenthesized_expression" {
        cond = cond.named_child(0)?;
    }
    if cond.kind() != "unary_expression"
        || cond
            .child_by_field_name("operator")
            .and_then(|o| o.utf8_text(src).ok())
            != Some("!")
    {
        return None;
    }
    let inner = cond
        .child_by_field_name("argument")
        .or_else(|| cond.named_child(0))?;
    let ty = ts_pos_instanceof(inner, name, src)?;
    let cons = stmt.child_by_field_name("consequence")?;
    let mut c = cons.walk();
    let exits = matches!(cons.kind(), "return_statement" | "throw_statement")
        || cons
            .named_children(&mut c)
            .any(|k| matches!(k.kind(), "return_statement" | "throw_statement"));
    exits.then_some(ty)
}

/// `const [_, x] = expr` -> `(1, expr)`.
pub(in crate::ts) fn ts_array_binding<'a>(
    s: Node<'a>,
    name: &str,
    src: &[u8],
) -> Option<(usize, Node<'a>)> {
    if !matches!(s.kind(), "lexical_declaration" | "variable_declaration") {
        return None;
    }
    let mut c = s.walk();
    for d in s.named_children(&mut c) {
        if d.kind() != "variable_declarator" {
            continue;
        }
        let Some(pat) = d
            .child_by_field_name("name")
            .filter(|n| n.kind() == "array_pattern")
        else {
            continue;
        };
        let mut pc = pat.walk();
        for (idx, elem) in pat.named_children(&mut pc).enumerate() {
            if elem.kind() == "identifier" && elem.utf8_text(src).ok() == Some(name) {
                return Some((idx, d.child_by_field_name("value")?));
            }
        }
    }
    None
}

pub(in crate::ts) fn has_enclosing_ts_fn(mut node: Node) -> bool {
    while let Some(p) = node.parent() {
        if matches!(
            p.kind(),
            "function_declaration"
                | "method_definition"
                | "function_expression"
                | "function"
                | "arrow_function"
        ) {
            return true;
        }
        node = p;
    }
    false
}
