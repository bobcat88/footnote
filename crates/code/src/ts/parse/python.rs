use super::{Base, owner_name, receiver_dyn};
use crate::ts::{Def, range, truncate_sig};
use rustc_hash::FxHashSet;
use tree_sitter::Node;

pub(in crate::ts) fn py_super_name(node: Node, src: &[u8]) -> Option<String> {
    let mut cur = node.parent();
    while let Some(n) = cur {
        if n.kind() == "class_definition" {
            let sup = n.child_by_field_name("superclasses")?;
            let mut c = sup.walk();
            for k in sup.named_children(&mut c) {
                match k.kind() {
                    "identifier" | "attribute" => {
                        return k.utf8_text(src).ok().map(str::to_string);
                    }
                    "subscript" => {
                        return k
                            .child_by_field_name("value")
                            .and_then(|v| v.utf8_text(src).ok())
                            .map(str::to_string);
                    }
                    _ => {}
                }
            }
            return None;
        }
        cur = n.parent();
    }
    None
}

pub(in crate::ts) fn py_named_expr<'a>(node: Node<'a>, name: &str, src: &[u8]) -> Option<Node<'a>> {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "named_expression"
            && n.child_by_field_name("name")
                .and_then(|k| k.utf8_text(src).ok())
                == Some(name)
        {
            return n.child_by_field_name("value");
        }
        let mut c = n.walk();
        for k in n.named_children(&mut c) {
            stack.push(k);
        }
    }
    None
}

/// `with expr as name:` -> `expr`.
pub(in crate::ts) fn py_with_binding<'a>(
    stmt: Node<'a>,
    name: &str,
    src: &[u8],
) -> Option<Node<'a>> {
    let mut c = stmt.walk();
    for clause in stmt.named_children(&mut c) {
        if clause.kind() != "with_clause" {
            continue;
        }
        let mut ic = clause.walk();
        for item in clause.named_children(&mut ic) {
            if item.kind() != "with_item" {
                continue;
            }
            if let Some(pat) = item.named_child(0).filter(|k| k.kind() == "as_pattern")
                && pat
                    .child_by_field_name("alias")
                    .and_then(|a| a.utf8_text(src).ok())
                    .map(str::trim)
                    == Some(name)
            {
                return pat.named_child(0);
            }
        }
    }
    None
}

/// Extract Python class-body attribute assignments (`response_class = Response`, `jinja_environment = Environment`,
/// etc.) as callable methods on the enclosing class so `self.response_class()` and `app.request_class()` link.
pub(in crate::ts) fn py_callable_fields(root: Node, src: &[u8], defs: &mut Vec<Def>) {
    let existing: FxHashSet<(String, [i32; 4])> =
        defs.iter().map(|d| (d.name.clone(), d.range)).collect();
    let mut stack: Vec<Node> = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "class_definition" {
            let cls_name = owner_name(&n, src).filter(|s| !s.is_empty());
            if let Some(cls) = cls_name.as_deref()
                && let Some(body) = n.child_by_field_name("body")
            {
                let mut bc = body.walk();
                for stmt in body.named_children(&mut bc) {
                    if stmt.kind() == "expression_statement"
                        && let Some(assign) =
                            stmt.named_child(0).filter(|a| a.kind() == "assignment")
                        && let Some(left) = assign
                            .child_by_field_name("left")
                            .filter(|l| l.kind() == "identifier")
                        && let Ok(name) = left.utf8_text(src)
                        // Only a name bound to another name (`response_class = Response`) can be called through
                        // the class; `x = 1`, `names = []` or `n = f()` are data, and ALL_CAPS ones are constants.
                        && assign.child_by_field_name("right").is_some_and(|r| {
                            matches!(r.kind(), "identifier" | "attribute")
                                && r.utf8_text(src).is_ok_and(|t| {
                                    let last = t.rsplit('.').next().unwrap_or(t);
                                    !(last.len() > 1
                                        && last
                                            .chars()
                                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                                })
                        })
                        && !existing.contains(&(name.to_string(), range(&left)))
                    {
                        let sig = truncate_sig(
                            stmt.utf8_text(src)
                                .unwrap_or("")
                                .lines()
                                .next()
                                .unwrap_or("")
                                .trim(),
                        );
                        let mut def = Def::new(
                            name.to_string(),
                            "function",
                            range(&left),
                            range(&stmt),
                            sig,
                        );
                        def.owner = Some(cls.to_string());
                        defs.push(def);
                    }
                }
            }
            let mut c = n.walk();
            for k in n.named_children(&mut c) {
                stack.push(k);
            }
            continue;
        }
        let mut c = n.walk();
        for k in n.named_children(&mut c) {
            stack.push(k);
        }
    }
}

/// Extract module-level Python annotated/call-initialized globals (`current_app: FlaskProxy = ...`,
/// `g: _AppCtxGlobalsProxy = ...`, `app = Flask(...)`) as `value` definitions.
pub(in crate::ts) fn py_value_defs(root: Node, src: &[u8], defs: &mut Vec<Def>) {
    let existing: FxHashSet<(String, [i32; 4])> =
        defs.iter().map(|d| (d.name.clone(), d.range)).collect();
    let mut c = root.walk();
    for stmt in root.named_children(&mut c) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(assign) = stmt.named_child(0).filter(|a| a.kind() == "assignment") else {
            continue;
        };
        let Some(left) = assign
            .child_by_field_name("left")
            .filter(|l| l.kind() == "identifier")
        else {
            continue;
        };
        let Ok(name) = left.utf8_text(src) else {
            continue;
        };
        let r = range(&left);
        let ret = assign
            .child_by_field_name("type")
            .and_then(|t| t.utf8_text(src).ok())
            .map(|t| t.trim_start_matches(':').trim().to_string())
            .or_else(|| {
                let rhs = assign.child_by_field_name("right")?;
                match receiver_dyn(rhs, src, 0) {
                    Some((Base::Call(f), s)) if s.is_empty() => {
                        Some(f.rsplit('.').next().unwrap_or(&f).to_string())
                    }
                    Some((Base::Type(t), s)) if s.is_empty() => Some(t),
                    _ => None,
                }
            });
        if let Some(ret) = ret {
            if let Some(d) = defs.iter_mut().find(|d| {
                d.name == name
                    && d.range == r
                    && (d.kind == "type" || (d.kind == "value" && d.ret.is_none()))
            }) {
                d.kind = "value";
                d.ret = Some(ret);
                continue;
            }
            if existing.contains(&(name.to_string(), r)) {
                continue;
            }
            let sig = truncate_sig(
                stmt.utf8_text(src)
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim(),
            );
            let mut def = Def::new(name.to_string(), "value", r, range(&stmt), sig);
            def.ret = Some(ret);
            defs.push(def);
        }
    }
}
