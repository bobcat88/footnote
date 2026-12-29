use super::{is_all_caps_macro, text};
use crate::ts::{
    Base, Call, Def, FieldSpec, FileFacts, Link, Step, range, truncate_first_line_sig,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;
use tree_sitter::Node;

type Spec = (Base, Vec<Step>);
/// What the code around a node declares: the classes it sits in (the innermost last), the function it is in, and the
/// enclosing namespace segments.
#[derive(Default)]
struct Ctx {
    classes: Vec<String>,
    func: Option<Rc<Func>>,
    /// Inside an anonymous namespace: its functions are the file's own.
    anon: bool,
    ns: Vec<String>,
}

#[derive(Clone)]
struct Func {
    owner: Option<String>,
    /// The method is `const`: `this` is a `const` object, and a bare call reaches the `const` overload.
    konst: bool,
    /// Every name the function declares (parameters, locals), with its type spec when one name has one declaration and
    /// the type can be traced; `None` when unknown or declared twice differently.
    locals: FxHashMap<String, Option<Spec>>,
    /// Compact type strings of parameters and locals for overload disambiguation.
    raw_locals: FxHashMap<String, String>,
}

/// Wrappers that a pointer to a project class goes through: `p->f()` on a `unique_ptr<T>` is a call on a `T`.
const SMART: &[&str] = &[
    "unique_ptr",
    "shared_ptr",
    "scoped_ptr",
    "scoped_refptr",
    "intrusive_ptr",
    "auto_ptr",
    "ref_ptr",
];

/// The last name of a path or declarator: `a::B<T>::f` is `f`.
fn last_name<'t>(mut n: Node<'t>) -> Option<Node<'t>> {
    for _ in 0..=crate::ts::parse::MAX_AST_DEPTH {
        match n.kind() {
            "identifier" | "field_identifier" | "type_identifier" | "namespace_identifier" => {
                return Some(n);
            }
            "qualified_identifier" | "template_type" | "template_function" | "template_method" => {
                n = n.child_by_field_name("name")?;
            }
            _ => return None,
        }
    }
    None
}

/// A smart pointer type's name, unwrapped to what it points to and whether that inner type is `const`:
/// `p->f()` on a `unique_ptr<const T>` is a call on a `const T`.
fn smart_inner<'t>(n: Node<'t>, src: &[u8]) -> Option<(Node<'t>, bool)> {
    if n.kind() != "template_type" {
        return None;
    }
    let name = text(n.child_by_field_name("name")?, src);
    let name = name.rsplit("::").next().unwrap_or(name);
    if !SMART.contains(&name) {
        return None;
    }
    let first = n.child_by_field_name("arguments")?.named_child(0)?;
    if first.kind() == "type_descriptor" {
        let konst = has_word(first, src, &["type_qualifier"], "const");
        Some((first.child_by_field_name("type")?, konst))
    } else {
        Some((first, false))
    }
}

fn is_const_smart(mut n: Node, src: &[u8]) -> bool {
    for _ in 0..=crate::ts::parse::MAX_AST_DEPTH {
        if let Some((inner, k)) = smart_inner(n, src) {
            if k {
                return true;
            }
            n = inner;
        } else if n.kind() == "qualified_identifier"
            && let Some(name) = n.child_by_field_name("name")
        {
            n = name;
        } else {
            return false;
        }
    }
    false
}

/// The path a scope names (`a::b` of `a::b::f`): the names of its scopes, template arguments left out.
fn scope_path(n: Node, src: &[u8]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = Some(n);
    // `a::b::f` is a scope `a` over a name `b::f`: read the scope of each level.
    while let Some(q) = cur {
        match q.kind() {
            "qualified_identifier" => {
                if let Some(s) = q.child_by_field_name("scope") {
                    parts.push(scope_name(s, src)?);
                }
                cur = q.child_by_field_name("name");
            }
            _ => break,
        }
    }
    Some(parts.join("::"))
}

fn scope_name(s: Node, src: &[u8]) -> Option<String> {
    match s.kind() {
        "namespace_identifier" | "type_identifier" | "identifier" => Some(text(s, src).into()),
        "template_type" => Some(text(s.child_by_field_name("name")?, src).into()),
        _ => last_name(s).map(|n| text(n, src).into()),
    }
}

/// The class a type names, as written (`const a::Foo<T>*` is `a::Foo`); a smart pointer to one is the class it points to.
/// `None` for a builtin, `auto`, a decltype or a dependent name.
fn type_name(n: Node, src: &[u8]) -> Option<String> {
    type_name_depth(n, src, 0)
}

fn type_name_depth(n: Node, src: &[u8], depth: usize) -> Option<String> {
    if depth > crate::ts::parse::MAX_AST_DEPTH {
        return None;
    }
    if let Some((inner, _)) = smart_inner(n, src) {
        return type_name_depth(inner, src, depth + 1);
    }
    match n.kind() {
        "type_identifier" => Some(text(n, src).into()),
        "qualified_identifier" => {
            let name = n.child_by_field_name("name")?;
            if let Some((inner, _)) = smart_inner(name, src) {
                return type_name_depth(inner, src, depth + 1);
            }
            let tail = type_name_depth(name, src, depth + 1)?;
            Some(match n.child_by_field_name("scope") {
                Some(s) => format!("{}::{tail}", scope_name(s, src)?),
                None => tail,
            })
        }
        "template_type" => {
            let name = n.child_by_field_name("name")?;
            type_name_depth(name, src, depth + 1)
        }
        "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier" => {
            type_name_depth(n.child_by_field_name("name")?, src, depth + 1)
        }
        "type_descriptor" => type_name_depth(n.child_by_field_name("type")?, src, depth + 1),
        _ => None,
    }
}

/// The name a declarator declares, through pointers, references, arrays and an initialiser.
fn declared<'t>(mut d: Node<'t>) -> Option<Node<'t>> {
    for _ in 0..=crate::ts::parse::MAX_AST_DEPTH {
        match d.kind() {
            "identifier" | "field_identifier" => return Some(d),
            "init_declarator"
            | "pointer_declarator"
            | "reference_declarator"
            | "array_declarator"
            | "parenthesized_declarator"
            | "attributed_declarator" => {
                d = d
                    .child_by_field_name("declarator")
                    .or_else(|| d.named_child(0))?;
            }
            // `void (*cb)(int)` declares `cb`; `void f(int)` is a method/prototype, not a field or local.
            "function_declarator" => {
                d = d
                    .child_by_field_name("declarator")
                    .filter(|i| !matches!(i.kind(), "identifier" | "field_identifier"))?;
            }
            _ => return None,
        }
    }
    None
}

/// The function a declarator declares, through the pointer or reference of the return type.
fn function_declarator(mut d: Node) -> Option<Node> {
    for _ in 0..=crate::ts::parse::MAX_AST_DEPTH {
        match d.kind() {
            "function_declarator" => return Some(d),
            "pointer_declarator"
            | "reference_declarator"
            | "parenthesized_declarator"
            | "attributed_declarator" => {
                d = d
                    .child_by_field_name("declarator")
                    .or_else(|| d.named_child(0))?;
            }
            _ => return None,
        }
    }
    None
}

/// The name of a function and the scope its qualifier names: `A::~A` is (`~A`, `A`), `ns::A::f` is (`f`, `ns::A`).
fn head<'t>(fd: Node<'t>, src: &[u8]) -> Option<(Node<'t>, String, Option<String>)> {
    let mut cur = fd.child_by_field_name("declarator")?;
    let scope = scope_path(cur, src).filter(|s| !s.is_empty());
    loop {
        match cur.kind() {
            "identifier" | "field_identifier" => return Some((cur, text(cur, src).into(), scope)),
            "destructor_name" => {
                return Some((
                    cur,
                    format!("~{}", text(cur, src).trim_start_matches('~')),
                    scope,
                ));
            }
            "operator_name" | "operator_cast" => {
                return Some((cur, text(cur, src).split_whitespace().collect(), scope));
            }
            "template_function" | "template_method" => cur = cur.child_by_field_name("name")?,
            "qualified_identifier" => cur = cur.child_by_field_name("name")?,
            _ => return None,
        }
    }
}

/// (the most, the fewest) arguments a parameter list takes; `None` for `most` when variadic.
fn arity(fd: Node, src: &[u8]) -> (Option<usize>, Option<usize>) {
    let Some(params) = fd.child_by_field_name("parameters") else {
        return (None, None);
    };
    let mut c = params.walk();
    let variadic = params
        .children(&mut c)
        .any(|k| k.kind() == "..." || k.kind() == "variadic_parameter_declaration");
    let mut c = params.walk();
    let kids: Vec<Node> = params
        .named_children(&mut c)
        .filter(|k| k.kind() != "comment" && k.kind() != "variadic_parameter_declaration")
        .collect();
    if !variadic
        && let [one] = kids[..]
        && text(one, src).trim() == "void"
    {
        return (Some(0), Some(0));
    }
    if kids.iter().any(|k| {
        !matches!(
            k.kind(),
            "parameter_declaration" | "optional_parameter_declaration"
        )
    }) {
        return (None, None);
    }
    let min = kids
        .iter()
        .filter(|k| k.kind() == "parameter_declaration")
        .count();
    if variadic {
        (None, Some(min))
    } else {
        (Some(kids.len()), Some(min))
    }
}

/// Adjust a plain top-level array parameter declarator (`int[]`, `int[3]`, `decltype(x)[3]`) to a pointer
/// (`int*`, `decltype(x)*`, `[dcl.fct]/5`), preserving parenthesized reference/pointer-to-array bounds
/// such as `int(&)[3]` and `int(*)[3]`.
pub(super) fn is_paren_ptr_or_ref_before_array(prefix: &str) -> bool {
    let Some(body) = prefix.strip_suffix(')') else {
        return false;
    };
    let mut depth = 1usize;
    for (i, b) in body.bytes().enumerate().rev() {
        match b {
            b')' => depth += 1,
            b'(' => {
                depth -= 1;
                if depth == 0 {
                    let before = &body[..i];
                    if before.ends_with("decltype") || before.ends_with("typeof") {
                        return false;
                    }
                    let inner = &body[i + 1..];
                    return inner.starts_with('&')
                        || inner.starts_with('*')
                        || inner.contains("::*");
                }
            }
            _ => {}
        }
    }
    false
}

pub(super) fn strip_top_level_array_suffix(t: &str) -> Option<&str> {
    let open = t.rfind('[')?;
    let prefix = &t[..open];
    (t.ends_with(']')
        && !t[open + 1..t.len() - 1].contains('[')
        && !is_paren_ptr_or_ref_before_array(prefix))
    .then_some(prefix)
}

fn adjust_array_param(s: String) -> String {
    if let Some(prefix) = strip_top_level_array_suffix(&s) {
        return format!("{prefix}*");
    }
    s
}

/// Compact type string of a parameter or variable declaration (`const char* x` -> `"constchar*"`).
fn compact_param_type(p: Node, src: &[u8]) -> String {
    let mut end = p.end_byte();
    if let Some(d) = p.child_by_field_name("default_value") {
        end = d.start_byte();
    }
    let name = p.child_by_field_name("declarator").and_then(declared);
    let mut t = String::new();
    let mut at = p.start_byte();
    if let Some(nm) = name.filter(|n| n.start_byte() >= at && n.end_byte() <= end) {
        t.push_str(&String::from_utf8_lossy(&src[at..nm.start_byte()]));
        at = nm.end_byte();
    }
    t.push_str(&String::from_utf8_lossy(&src[at..end.max(at)]));
    let compact: String = t
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .collect();
    adjust_array_param(compact)
}

/// Compact type string of a declaration/field/parameter from its `type` node and declarator wrappers.
fn compact_decl_type(holder: Node, decl: Option<Node>, src: &[u8]) -> Option<String> {
    let ty = holder.child_by_field_name("type")?;
    let mut out = String::new();
    if has_word(holder, src, &["type_qualifier"], "const") {
        out.push_str("const");
    }
    for ch in text(ty, src).chars().filter(|c| !c.is_whitespace()) {
        out.push(ch);
    }
    let mut cur = decl;
    while let Some(d) = cur {
        match d.kind() {
            "pointer_declarator" => out.push('*'),
            "array_declarator" => out.push_str("[]"),
            "reference_declarator" => {
                if text(d, src).trim_start().starts_with("&&") {
                    out.push_str("&&");
                } else {
                    out.push('&');
                }
            }
            "identifier" | "field_identifier" => break,
            _ => {}
        }
        cur = d
            .child_by_field_name("declarator")
            .or_else(|| d.named_child(0));
    }
    (!out.is_empty()).then_some(out)
}

/// What tells one overload from another: the parameter types as written (names and defaults left out, spaces too), then
/// `const` for a `const` method.
fn template_prefix(fd: Node, src: &[u8]) -> Option<String> {
    let mut decl = fd;
    for _ in 0..=crate::ts::parse::MAX_AST_DEPTH {
        let p = decl.parent()?;
        if matches!(
            p.kind(),
            "function_definition" | "declaration" | "field_declaration"
        ) {
            decl = p;
            break;
        }
        decl = p;
    }
    let tpl = decl
        .parent()
        .filter(|p| p.kind() == "template_declaration")?;
    // For an out-of-line method of a class template (`template<class T> void C<T>::f()`),
    // the lone outer `template_declaration` belongs to `C`, not to `f`.
    let out_of_line_tpl = fd
        .child_by_field_name("declarator")
        .filter(|d| d.kind() == "qualified_identifier")
        .and_then(|q| q.child_by_field_name("scope"))
        .is_some_and(|s| s.kind() == "template_type");
    if out_of_line_tpl
        && !tpl
            .parent()
            .is_some_and(|p| p.kind() == "template_declaration")
    {
        return None;
    }
    let params = tpl.child_by_field_name("parameters")?;
    let mut out = String::from("template<");
    let mut c = params.walk();
    let mut first = true;
    for p in params
        .named_children(&mut c)
        .filter(|p| p.kind() != "comment")
    {
        if !first {
            out.push(',');
        }
        first = false;
        match p.kind() {
            "type_parameter_declaration" => out.push_str("typename"),
            "optional_type_parameter_declaration" => out.push_str("typename="),
            "variadic_type_parameter_declaration" => out.push_str("typename..."),
            "template_template_parameter_declaration" => out.push_str("template"),
            "variadic_parameter_declaration" => out.push_str("..."),
            _ => out.push_str(&compact_param_type(p, src)),
        }
    }
    out.push('>');
    Some(out)
}

fn overload_of(fd: Node, src: &[u8]) -> String {
    let mut out = template_prefix(fd, src).unwrap_or_default();
    out.push('(');
    if let Some(params) = fd.child_by_field_name("parameters") {
        let mut c = params.walk();
        let mut first = true;
        for p in params
            .named_children(&mut c)
            .filter(|p| p.kind() != "comment")
        {
            let t = compact_param_type(p, src);
            if t == "void" {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(&t);
        }
    }
    out.push(')');
    if has_word(fd, src, &["type_qualifier"], "const") {
        out.push_str("const");
    }
    out
}

fn mk_def(
    name: Node,
    name_text: String,
    span: Node,
    src: &[u8],
    kind: &'static str,
    owner: Option<String>,
) -> Def {
    let mut def = Def::new(
        name_text,
        kind,
        range(&name),
        range(&span),
        truncate_first_line_sig(text(span, src)),
    );
    def.owner = owner;
    def.class = kind == "type";
    def
}

/// Trailing return type of a `function_declarator` (`auto f(...) -> RetType`), when present.
fn trailing_return_type(fd: Node, src: &[u8]) -> Option<String> {
    let mut c = fd.walk();
    let trt = fd
        .children(&mut c)
        .find(|k| k.kind() == "trailing_return_type")?;
    let mut cc = trt.walk();
    for k in trt.named_children(&mut cc) {
        if let Some(t) = type_name(k, src) {
            return Some(t);
        }
    }
    None
}

fn has_word(n: Node, src: &[u8], kinds: &[&str], word: &str) -> bool {
    let mut c = n.walk();
    n.children(&mut c)
        .any(|k| kinds.contains(&k.kind()) && text(k, src) == word)
}

/// The class a `class_specifier` defines: its name (preserving `Outer::Inner` and template
/// specialization arguments like `Box<int>`), `None` for an anonymous one or a forward declaration.
fn class_name(n: Node, src: &[u8]) -> Option<String> {
    n.child_by_field_name("body")?;
    let name = n.child_by_field_name("name")?;
    match name.kind() {
        "type_identifier" => Some(text(name, src).into()),
        "template_type" => {
            let compact: String = text(name, src)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            Some(compact)
        }
        "qualified_identifier" => {
            let scope = scope_path(name, src).unwrap_or_default();
            let tail = name.child_by_field_name("name")?;
            let tail_name = match tail.kind() {
                "template_type" => tail
                    .utf8_text(src)
                    .ok()?
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>(),
                _ => text(last_name(tail)?, src).to_string(),
            };
            Some(if scope.is_empty() {
                tail_name
            } else {
                format!("{scope}::{tail_name}")
            })
        }
        _ => last_name(name).map(|x| text(x, src).into()),
    }
}

/// The type of a declaration, parameter, field or cast (`holder` has a `type` field), with `const ` before it when the
/// declaration says so: which of two overloads, one `const`, a call on it reaches depends on that.
fn qual_type(holder: Node, src: &[u8]) -> Option<String> {
    let ty_node = holder.child_by_field_name("type")?;
    let ty = type_name(ty_node, src)?;
    let konst = has_word(holder, src, &["type_qualifier"], "const") || is_const_smart(ty_node, src);
    Some(if konst { format!("const {ty}") } else { ty })
}

/// The type of `this` in the function around: its class, `const` in a `const` method.
fn this_type(cx: &Ctx) -> Option<String> {
    let f = cx.func.as_ref()?;
    let o = f.owner.as_ref()?;
    Some(if f.konst {
        format!("const {o}")
    } else {
        o.clone()
    })
}

/// Where a receiver expression leads: its type, then steps through fields and call results.
fn spec_of(e: Node, src: &[u8], cx: &Ctx, depth: u8) -> Option<Spec> {
    if depth > 24 {
        return None;
    }
    let owner = cx.func.as_ref().and_then(|f| f.owner.clone());
    let again = |n: Node| spec_of(n, src, cx, depth + 1);
    match e.kind() {
        "this" => Some((Base::Type(this_type(cx)?), vec![])),
        "identifier" => {
            let name = text(e, src);
            if let Some(f) = cx.func.as_ref()
                && let Some(known) = f.locals.get(name)
            {
                return known.clone();
            }
            Some((Base::Type(owner?), vec![Step::Field(name.into())]))
        }
        "parenthesized_expression" | "pointer_expression" => again(
            e.child_by_field_name("argument")
                .or_else(|| e.named_child(0))?,
        ),
        "subscript_expression" => {
            let (b, s) = again(
                e.child_by_field_name("argument")
                    .or_else(|| e.named_child(0))?,
            )?;
            if s.is_empty()
                && let Base::Type(t) = &b
            {
                let q = super::strip_const(t).0.trim_start_matches("::");
                if q == "std" || q.starts_with("std::") {
                    return None;
                }
            }
            Some((b, s))
        }
        "unary_expression" => None,
        "field_expression" => {
            let (b, mut s) = again(e.child_by_field_name("argument")?)?;
            let f = last_name(e.child_by_field_name("field")?)?;
            s.push(Step::Field(text(f, src).into()));
            Some((b, s))
        }
        "new_expression" => Some((
            Base::Type(type_name(e.child_by_field_name("type")?, src)?),
            vec![],
        )),
        "cast_expression" => Some((
            Base::Type(qual_type(e.child_by_field_name("type")?, src)?),
            vec![],
        )),
        "call_expression" => {
            let mut f = e.child_by_field_name("function")?;
            while f.kind() == "parenthesized_expression" {
                f = f.named_child(0)?;
            }
            match f.kind() {
                "field_expression" => {
                    let (b, mut s) = again(f.child_by_field_name("argument")?)?;
                    let m = last_name(f.child_by_field_name("field")?)?;
                    s.push(Step::Call(text(m, src).into()));
                    Some((b, s))
                }
                "identifier" => {
                    let name = text(f, src);
                    if cx
                        .func
                        .as_ref()
                        .is_some_and(|x| x.locals.contains_key(name))
                    {
                        return None;
                    }
                    match this_type(cx) {
                        Some(o) => Some((Base::Type(o), vec![Step::Call(name.into())])),
                        None => Some((Base::Call(name.into()), vec![])),
                    }
                }
                "qualified_identifier" => {
                    let scope = scope_path(f, src).filter(|s| !s.is_empty())?;
                    let m = last_name(f)?;
                    Some((Base::Type(scope), vec![Step::Call(text(m, src).into())]))
                }
                "template_function" => {
                    let name = text(last_name(f)?, src);
                    let name = name.rsplit("::").next().unwrap_or(name);
                    let arg = f
                        .child_by_field_name("arguments")?
                        .named_child(0)
                        .filter(|a| a.kind() == "type_descriptor")
                        .and_then(|a| qual_type(a, src));
                    match (name, arg) {
                        (
                            "make_unique" | "make_shared" | "static_cast" | "dynamic_cast"
                            | "reinterpret_cast" | "const_cast",
                            Some(t),
                        ) => Some((Base::Type(t), vec![])),
                        _ => Some((Base::Call(name.into()), vec![])),
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// The name a declarator declares, through pointers, references, arrays, an initialiser, or a local
/// declaration misparsed as a `function_declarator` (`T x((arg));`).
fn declared_local<'t>(mut d: Node<'t>) -> Option<Node<'t>> {
    for _ in 0..=crate::ts::parse::MAX_AST_DEPTH {
        if d.kind() != "function_declarator" {
            return declared(d);
        }
        d = d.child_by_field_name("declarator")?;
    }
    None
}

/// Every name a function declares, in the order the code does: its parameters, then its locals, each with the type it can be
/// traced to. A name declared twice with different types has none.
fn locals(
    func: Node,
    src: &[u8],
    owner: &Option<String>,
    konst: bool,
) -> (FxHashMap<String, Option<Spec>>, FxHashMap<String, String>) {
    let mut out: FxHashMap<String, Option<Spec>> = FxHashMap::default();
    let mut raw: FxHashMap<String, String> = FxHashMap::default();
    let mut put = |name: &str, spec: Option<Spec>, raw_ty: Option<String>| {
        match out.get(name) {
            Some(old) if *old != spec => {
                out.insert(name.into(), None);
            }
            Some(_) => {}
            None => {
                out.insert(name.into(), spec);
            }
        }
        if let Some(rt) = raw_ty {
            raw.entry(name.into()).or_insert(rt);
        }
    };
    // The specs of `auto x = other.f()` read the locals declared before, so they are built as the walk goes.
    let mut seen = Rc::new(Func {
        owner: owner.clone(),
        konst,
        locals: FxHashMap::default(),
        raw_locals: FxHashMap::default(),
    });
    let mut stack = vec![func];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "parameter_declaration" | "optional_parameter_declaration" => {
                if let Some(name) = n.child_by_field_name("declarator").and_then(declared) {
                    let spec = qual_type(n, src).map(|t| (Base::Type(t), vec![]));
                    let raw_ty = Some(compact_param_type(n, src)).filter(|s| !s.is_empty());
                    Rc::make_mut(&mut seen)
                        .locals
                        .insert(text(name, src).into(), spec.clone());
                    put(text(name, src), spec, raw_ty);
                }
            }
            "declaration" | "for_range_loop" | "condition_declaration" => {
                let ty = qual_type(n, src);
                let mut c = n.walk();
                let ds: Vec<Node> = n.children_by_field_name("declarator", &mut c).collect();
                for d in ds {
                    // `auto [a, b] = ..` and the like declare names with no type to follow.
                    let Some(name) = declared_local(d) else {
                        continue;
                    };
                    let init = (d.kind() == "init_declarator")
                        .then(|| d.child_by_field_name("value"))
                        .flatten();
                    let spec = match &ty {
                        Some(t) => Some((Base::Type(t.clone()), vec![])),
                        None => {
                            let cx = Ctx {
                                classes: Vec::new(),
                                func: Some(Rc::clone(&seen)),
                                anon: false,
                                ns: Vec::new(),
                            };
                            init.and_then(|i| spec_of(i, src, &cx, 0))
                        }
                    };
                    let raw_ty = compact_decl_type(n, Some(d), src);
                    Rc::make_mut(&mut seen)
                        .locals
                        .insert(text(name, src).into(), spec.clone());
                    put(text(name, src), spec, raw_ty);
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        let kids: Vec<Node> = n.named_children(&mut c).collect();
        stack.extend(kids.into_iter().rev());
    }
    (out, raw)
}

fn call_at(name: Node, src: &[u8], qualifier: String, member: bool) -> Call {
    let mut call = Call::new(text(name, src).into(), qualifier, range(&name));
    call.member = member;
    call
}

/// The type a `new`, a declaration `T x(..)` or an initializer `T(..)` names, as the node that holds its name.
fn type_node(t: Node) -> Option<Node> {
    match t.kind() {
        "type_identifier" => Some(t),
        "qualified_identifier" | "template_type" => last_name(t),
        _ => None,
    }
}

/// The scope a written type carries (`log` of `log::Writer`).
fn type_scope(ty: Node, src: &[u8]) -> String {
    if ty.kind() == "qualified_identifier" {
        scope_path(ty, src).unwrap_or_default()
    } else {
        String::new()
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(in crate::ts) struct Facts {
    pub(super) macros: Vec<Macro>,
    pub(super) templates: FxHashSet<[i32; 4]>,
    pub(super) dependent: FxHashSet<[i32; 4]>,
    pub(super) nonzero_integer: FxHashSet<[i32; 4]>,
    pub(super) inline_ns: Vec<String>,
    pub(super) using_ns: Vec<(String, String)>,
    pub(super) using_sym: Vec<(String, String, String)>,
    pub(super) aliases: Vec<(String, String)>,
    pub(super) raw_fields: FxHashMap<(String, String), String>,
    pub(super) call_args: FxHashMap<[i32; 4], Vec<Option<String>>>,
}

/// The preprocessor leaves replacement lists opaque. Keep calls to other macros (including
/// callbacks passed as arguments), and assignments to a constructed temporary, e.g.
/// `#define LOG(msg) Logger(__FILE__) = msg`. No expansion or source execution.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Macro {
    pub(super) name: String,
    pub(super) refs: Vec<String>,
    pub(super) assign: Option<String>,
}

fn replacement(n: Node, src: &[u8]) -> Option<Macro> {
    let name = text(n.child_by_field_name("name")?, src);
    let value = text(n.child_by_field_name("value")?, src);
    let body = value.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut refs = Vec::new();
    let mut rest = body.as_str();
    while let Some(i) =
        rest.find(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '"' | '\'' | '/'))
    {
        rest = &rest[i..];
        if rest.starts_with("//") {
            break;
        }
        if rest.starts_with("/*") {
            rest = rest.split_once("*/").map_or("", |(_, tail)| tail);
            continue;
        }
        let ch = rest.as_bytes()[0];
        if ch == b'/' {
            rest = &rest[1..];
            continue;
        }
        if matches!(ch, b'"' | b'\'') {
            let mut escaped = false;
            let mut len = 1;
            for &b in &rest.as_bytes()[1..] {
                len += 1;
                if !escaped && b == ch {
                    break;
                }
                escaped = !escaped && b == b'\\';
            }
            rest = &rest[len..];
            continue;
        }
        let len = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        let word = &rest[..len];
        rest = &rest[len..];
        if rest.trim_start().starts_with('(') || is_all_caps_macro(word) {
            refs.push(word.to_string());
        }
    }
    let assign = body.split_once('(').and_then(|(ty, args)| {
        let ty = ty.trim().trim_start_matches("::");
        if !ty
            .split("::")
            .all(|part| !part.is_empty() && part.chars().all(crate::ts::is_ident))
        {
            return None;
        }
        let mut depth = 1usize;
        for (i, b) in args.bytes().enumerate() {
            match b {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => continue,
            }
            if depth == 0 {
                let tail = args[i + 1..].trim_start();
                return (tail.starts_with('=') && !tail.starts_with("==")).then(|| ty.to_string());
            }
        }
        None
    });
    Some(Macro {
        name: name.to_string(),
        refs,
        assign,
    })
}

fn in_template(mut node: Node) -> bool {
    while let Some(p) = node.parent() {
        if p.kind() == "template_declaration" {
            return true;
        }
        node = p;
    }
    false
}

/// Everything a C++ file defines or calls, into `out` (its imports come from the include query).
pub(in crate::ts) fn extract(
    root: Node,
    src: &[u8],
    out: &mut FileFacts,
    fields: &mut FxHashMap<(String, String), Vec<FieldSpec>>,
    field_names: &mut FxHashSet<(String, String)>,
    supers: &mut FxHashMap<String, Vec<String>>,
) {
    let facts = out.cpp.get_or_insert_with(Default::default);
    let mut stack: Vec<(Node, Rc<Ctx>)> = vec![(root, Rc::new(Ctx::default()))];
    while let Some((n, cx)) = stack.pop() {
        let mut next = cx.clone();
        match n.kind() {
            "preproc_function_def" | "preproc_def" => {
                if let Some(m) = replacement(n, src) {
                    facts.macros.push(m);
                }
            }
            "class_specifier" | "struct_specifier" | "union_specifier" => {
                if let Some(name) = class_name(n, src) {
                    let id = n.child_by_field_name("name").and_then(last_name);
                    // A class is known by its path through the classes it is nested in (`SkipList::Iterator`).
                    let key = match cx.classes.last() {
                        Some(p) => format!("{p}::{name}"),
                        None => name.clone(),
                    };
                    let ns_key = if cx.ns.is_empty() {
                        key.clone()
                    } else {
                        format!("{}::{key}", cx.ns.join("::"))
                    };
                    if let Some(id) = id {
                        let (owner, short_name) = match key.rsplit_once("::") {
                            Some((o, s)) => (Some(o.to_string()), s.to_string()),
                            None => (None, key.clone()),
                        };
                        let mut def = mk_def(id, short_name, n, src, "type", owner);
                        def.ns = cx.ns.join("::");
                        out.defs.push(def);
                    }
                    let mut bases = Vec::new();
                    let mut c = n.walk();
                    for k in n
                        .children(&mut c)
                        .filter(|k| k.kind() == "base_class_clause")
                    {
                        let mut cc = k.walk();
                        bases.extend(k.named_children(&mut cc).filter_map(|b| type_name(b, src)));
                    }
                    if !bases.is_empty() {
                        supers.entry(ns_key.clone()).or_default().extend(bases);
                    }
                    if let Some(body) = n.child_by_field_name("body") {
                        let mut c = body.walk();
                        for f in body
                            .named_children(&mut c)
                            .filter(|k| k.kind() == "field_declaration")
                        {
                            let ty = qual_type(f, src);
                            let mut cc = f.walk();
                            for d in f.children_by_field_name("declarator", &mut cc) {
                                if let Some(id) =
                                    declared(d).filter(|i| i.kind() == "field_identifier")
                                {
                                    let mut def = mk_def(
                                        id,
                                        text(id, src).into(),
                                        f,
                                        src,
                                        "value",
                                        Some(key.clone()),
                                    );
                                    def.ns = cx.ns.join("::");
                                    out.defs.push(def);
                                    let fkey = (ns_key.clone(), text(id, src).to_string());
                                    field_names.insert(fkey.clone());
                                    if let Some(rt) = compact_decl_type(f, Some(d), src) {
                                        facts.raw_fields.insert(fkey.clone(), rt);
                                    }
                                    if let Some(t) = &ty {
                                        fields
                                            .entry(fkey)
                                            .or_default()
                                            .push(FieldSpec::Explicit(t.clone()));
                                    }
                                }
                            }
                        }
                    }
                    let mut classes = cx.classes.clone();
                    classes.push(key);
                    next = Rc::new(Ctx {
                        classes,
                        func: cx.func.clone(),
                        anon: cx.anon,
                        ns: cx.ns.clone(),
                    });
                }
            }
            "namespace_definition" => match n.child_by_field_name("name") {
                Some(name) => {
                    let is_inline = has_word(n, src, &["inline"], "inline")
                        || text(n, src).trim_start().starts_with("inline ");
                    let mut ns = cx.ns.clone();
                    for seg in text(name, src).split("::").filter(|s| !s.is_empty()) {
                        ns.push(seg.to_string());
                        let full = ns.join("::");
                        if is_inline {
                            facts.inline_ns.push(full.clone());
                        }
                        out.namespaces.insert(seg.to_string());
                        out.namespaces.insert(full);
                    }
                    next = Rc::new(Ctx {
                        classes: cx.classes.clone(),
                        func: cx.func.clone(),
                        anon: cx.anon,
                        ns,
                    });
                }
                None => {
                    next = Rc::new(Ctx {
                        classes: cx.classes.clone(),
                        func: cx.func.clone(),
                        anon: true,
                        ns: cx.ns.clone(),
                    });
                }
            },
            "alias_declaration" => {
                if let Some(name) = n.child_by_field_name("name")
                    && let Some(ty) = n
                        .child_by_field_name("type")
                        .and_then(|t| type_name(t, src))
                {
                    let alias = text(name, src).trim();
                    if !alias.is_empty() {
                        let full = if cx.ns.is_empty() {
                            alias.to_string()
                        } else {
                            format!("{}::{alias}", cx.ns.join("::"))
                        };
                        facts.aliases.push((full, ty.clone()));
                        facts.aliases.push((alias.to_string(), ty.clone()));
                    }
                }
            }
            "type_definition" => {
                if let Some(ty) = n
                    .child_by_field_name("type")
                    .and_then(|t| type_name(t, src))
                {
                    let mut c = n.walk();
                    for d in n.children_by_field_name("declarator", &mut c) {
                        if let Some(id) = declared(d) {
                            let alias = text(id, src).trim();
                            if !alias.is_empty() {
                                facts.aliases.push((alias.to_string(), ty.clone()));
                            }
                        }
                    }
                }
            }
            "using_declaration" | "using_directive" => {
                let raw = text(n, src).trim();
                let rest = raw
                    .strip_prefix("using")
                    .unwrap_or(raw)
                    .trim()
                    .trim_end_matches(';')
                    .trim();
                let cur_ns = cx.ns.join("::");
                if let Some(target) = rest.strip_prefix("namespace").map(str::trim) {
                    let target = target.trim_start_matches("::");
                    if !target.is_empty() {
                        facts.using_ns.push((cur_ns, target.to_string()));
                    }
                } else if !rest.contains('=')
                    && let Some((prefix, sym)) = rest.rsplit_once("::")
                {
                    let prefix = prefix.trim().trim_start_matches("::");
                    let sym = sym.trim();
                    if !prefix.is_empty() && !sym.is_empty() {
                        facts
                            .using_sym
                            .push((cur_ns, sym.to_string(), prefix.to_string()));
                    }
                }
            }
            "function_definition" => {
                if let Some(fd) = n
                    .child_by_field_name("declarator")
                    .and_then(function_declarator)
                    && let Some((name, name_text, scope)) = head(fd, src)
                {
                    if is_deleted_decl(n, src) {
                        continue;
                    }
                    let owner = scope.or_else(|| cx.classes.last().cloned());
                    let (most, least) = arity(fd, src);
                    let mut d = mk_def(name, name_text.clone(), n, src, "function", owner.clone());
                    d.arity = most;
                    d.min_args = least;
                    d.ret = qual_type(n, src).or_else(|| trailing_return_type(fd, src));
                    d.ns = cx.ns.join("::");
                    let st = has_word(n, src, &["storage_class_specifier"], "static");
                    if cx.anon || (st && owner.is_none()) {
                        d.link = Link::Internal;
                    }
                    d.overload = overload_of(fd, src);
                    if in_template(n) {
                        facts.templates.insert(d.range);
                    }
                    out.defs.push(d);
                    let classes: Vec<String> = match (&owner, cx.classes.is_empty()) {
                        (Some(o), true) => vec![o.clone()],
                        _ => cx.classes.clone(),
                    };
                    let konst = has_word(fd, src, &["type_qualifier"], "const");
                    let (func_locals, raw_locals) = locals(n, src, &owner, konst);
                    if name_text.starts_with('~')
                        && let Some(own) = &owner
                    {
                        let mut dcall = call_at(name, src, String::new(), false);
                        dcall.name = super::last_segment(own).to_string();
                        dcall.is_new = true;
                        dcall.within = cx.classes.iter().rev().cloned().collect();
                        dcall.ns = cx.ns.join("::");
                        out.calls.push(dcall);
                    }
                    let func = Func {
                        locals: func_locals,
                        raw_locals,
                        owner,
                        konst,
                    };
                    next = Rc::new(Ctx {
                        classes,
                        func: Some(Rc::new(func)),
                        anon: cx.anon,
                        ns: cx.ns.clone(),
                    });
                }
            }
            // A prototype, or a method declared in its class: a reference to the definition from the declaring file.
            "declaration" | "field_declaration" if cx.func.is_none() => {
                let mut c = n.walk();
                let ds: Vec<Node> = n.children_by_field_name("declarator", &mut c).collect();
                for d in ds {
                    let Some(fd) = function_declarator(d) else {
                        continue;
                    };
                    if fd
                        .child_by_field_name("declarator")
                        .is_some_and(|x| x.kind() == "parenthesized_declarator")
                    {
                        continue; // a function pointer
                    }
                    let Some((name, name_text, scope)) = head(fd, src) else {
                        continue;
                    };
                    if is_all_caps_macro(&name_text) {
                        continue;
                    }
                    if has_word(
                        n,
                        src,
                        &["storage_class_specifier", "type_qualifier"],
                        "friend",
                    ) || n.kind() == "declaration"
                        && has_word(n, src, &["storage_class_specifier"], "typedef")
                    {
                        continue;
                    }
                    if is_deleted_decl(n, src) {
                        continue;
                    }
                    let owner = scope.or_else(|| cx.classes.last().cloned());
                    let (most, least) = arity(fd, src);
                    let mut def = mk_def(name, name_text, n, src, "function", owner.clone());
                    def.arity = most;
                    def.min_args = least;
                    def.decl = true;
                    def.overload = overload_of(fd, src);
                    def.ret = qual_type(n, src).or_else(|| trailing_return_type(fd, src));
                    def.ns = cx.ns.join("::");
                    if cx.anon
                        || has_word(n, src, &["storage_class_specifier"], "static")
                            && owner.is_none()
                    {
                        def.link = Link::Internal;
                    }
                    out.defs.push(def);
                    let mut call = call_at(name, src, overload_of(fd, src), false);
                    call.args = most;
                    call.within = owner.into_iter().collect();
                    call.decl = true;
                    call.ns = cx.ns.join("::");
                    if let Some(args_node) = n.child_by_field_name("arguments") {
                        record_call_args(facts, &call, args_node, src, &cx);
                    }
                    out.calls.push(call);
                }
            }
            "call_expression" => {
                if !in_assert(n, src)
                    && let Some(call) = call_of(n, src, &cx)
                {
                    if !call.member
                        && let Some(args) = n.child_by_field_name("arguments")
                        && args.named_child_count() == 1
                        && let Some(arg) = args.named_child(0)
                        && arg.kind() == "number_literal"
                        && text(arg, src).parse::<u64>().is_ok_and(|v| v != 0)
                    {
                        facts.nonzero_integer.insert(call.range);
                    }
                    if !call.member
                        && in_template(n)
                        && (n
                            .child_by_field_name("function")
                            .is_some_and(|f| text(f, src).contains('<'))
                            || n.child_by_field_name("arguments").is_some_and(|args| {
                                args.named_children(&mut args.walk()).any(|a| {
                                    !matches!(
                                        a.kind(),
                                        "number_literal"
                                            | "string_literal"
                                            | "char_literal"
                                            | "true"
                                            | "false"
                                            | "null"
                                            | "comment"
                                    )
                                })
                            }))
                    {
                        facts.dependent.insert(call.range);
                    }
                    if let Some(args_node) = n.child_by_field_name("arguments") {
                        record_call_args(facts, &call, args_node, src, &cx);
                    }
                    out.calls.push(call);
                }
            }
            "new_expression" => {
                if let Some(ty) = n.child_by_field_name("type")
                    && let Some(t) = type_node(ty)
                {
                    let mut call = call_at(t, src, type_scope(ty, src), false);
                    call.is_new = true;
                    call.args = n
                        .child_by_field_name("arguments")
                        .map(|a| a.named_child_count());
                    call.ns = cx.ns.join("::");
                    if let Some(args_node) = n.child_by_field_name("arguments") {
                        record_call_args(facts, &call, args_node, src, &cx);
                    }
                    out.calls.push(call);
                }
            }
            // `T x(args);` or `T x{args};` constructs a `T`.
            "init_declarator" => {
                if cx.func.is_some()
                    && let Some(val) = n.child_by_field_name("value")
                    && matches!(val.kind(), "argument_list" | "initializer_list")
                    && let Some(decl) = n.parent().filter(|p| p.kind() == "declaration")
                    && let Some(ty) = decl.child_by_field_name("type")
                    && let Some(t) = type_node(ty)
                {
                    let mut call = call_at(t, src, type_scope(ty, src), false);
                    call.is_new = true;
                    call.args = Some(val.named_child_count());
                    call.ns = cx.ns.join("::");
                    record_call_args(facts, &call, val, src, &cx);
                    out.calls.push(call);
                }
            }
            // `T{args}` constructs a `T`.
            "compound_literal_expression" => {
                if cx.func.is_some()
                    && let Some(ty) = n.child_by_field_name("type")
                    && let Some(t) = type_node(ty)
                    && let Some(val) = n.child_by_field_name("value")
                {
                    let mut call = call_at(t, src, type_scope(ty, src), false);
                    call.is_new = true;
                    call.args = Some(val.named_child_count());
                    call.ns = cx.ns.join("::");
                    record_call_args(facts, &call, val, src, &cx);
                    out.calls.push(call);
                }
            }
            // `A::A() : Base(x), field(y)`: a constructor of the base class, or of the field's class.
            "field_initializer" => {
                if let Some(name) = n.named_child(0).and_then(last_name)
                    && let Some(args) = n
                        .named_children(&mut n.walk())
                        .find(|k| matches!(k.kind(), "argument_list" | "initializer_list"))
                {
                    let mut call = call_at(name, src, String::new(), false);
                    call.is_new = true;
                    call.within = cx.classes.last().cloned().into_iter().collect();
                    call.module_alias = Some("init".into());
                    call.args = Some(args.named_child_count());
                    call.ns = cx.ns.join("::");
                    record_call_args(facts, &call, args, src, &cx);
                    out.calls.push(call);
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        let kids: Vec<Node> = n.named_children(&mut c).collect();
        stack.extend(kids.into_iter().rev().map(|k| (k, next.clone())));
    }
}

fn is_deleted_decl(n: Node<'_>, src: &[u8]) -> bool {
    let mut dc = n.walk();
    n.children(&mut dc)
        .any(|k| k.kind() == "delete_method_clause")
        || text(n, src)
            .trim_end()
            .trim_end_matches(';')
            .trim_end()
            .ends_with("= delete")
}

fn record_call_args(facts: &mut Facts, call: &Call, args_node: Node<'_>, src: &[u8], cx: &Ctx) {
    let mut ac = args_node.walk();
    let arg_types: Vec<Option<String>> = args_node
        .named_children(&mut ac)
        .filter(|a| a.kind() != "comment")
        .map(|a| arg_type(a, src, cx, &facts.raw_fields, 0))
        .collect();
    if arg_types.iter().any(Option::is_some) {
        facts.call_args.insert(call.range, arg_types);
    }
}

/// Strip `@lval:`/`@rval:` tags, returning `None` for symbolic deferred tags (`@field:`, `@addr:`, `@mcall:`).
fn qualify_const_member(t: &str, is_const: bool) -> String {
    if !is_const {
        return format!("@lval:{t}");
    }
    let arr_pos = t.find("[]").unwrap_or(t.len());
    let (elem, arr_suffix) = t.split_at(arr_pos);
    if elem.ends_with('*') {
        format!("@lval:{elem}const{arr_suffix}")
    } else if elem.ends_with("const") || elem.starts_with("const") {
        format!("@lval:{t}")
    } else {
        format!("@lval:const{t}")
    }
}

fn strip_deref_elem(t: &str) -> Option<&str> {
    t.strip_suffix("[]")
        .or_else(|| t.trim_end_matches("const").strip_suffix('*'))
}

fn plain_type(raw: &str) -> Option<&str> {
    let t = raw
        .strip_prefix("@lval:")
        .or_else(|| raw.strip_prefix("@rval:"))
        .unwrap_or(raw);
    (!t.starts_with('@')).then_some(t)
}

fn tag_cast_type(t: String) -> String {
    if t.ends_with('&') && !t.ends_with("&&") {
        format!("@lval:{t}")
    } else {
        format!("@rval:{t}")
    }
}

/// Compact type string for an argument expression, prefixed with `@lval:` or `@rval:` when known,
/// used to disambiguate overloaded calls.
fn arg_type(
    arg: Node,
    src: &[u8],
    cx: &Ctx,
    raw_fields: &FxHashMap<(String, String), String>,
    depth: u8,
) -> Option<String> {
    if depth > 8 {
        return None;
    }
    let owner_last = || {
        cx.func
            .as_ref()
            .and_then(|f| f.owner.as_deref())
            .map(super::last_segment)
    };
    match arg.kind() {
        "string_literal" | "concatenated_string" => Some("@rval:constchar*".into()),
        "char_literal" => Some("@rval:char".into()),
        "true" | "false" => Some("@rval:bool".into()),
        "null" => Some("@rval:nullptr".into()),
        "number_literal" => {
            let s = text(arg, src);
            let ty = if !s.starts_with("0x")
                && !s.starts_with("0X")
                && (s.contains('.') || s.contains('e') || s.contains('E'))
            {
                if s.ends_with('f') || s.ends_with('F') {
                    "float"
                } else {
                    "double"
                }
            } else if s.ends_with("ull")
                || s.ends_with("ULL")
                || s.ends_with("llu")
                || s.ends_with("LLU")
            {
                "uint64_t"
            } else if s.ends_with("ll") || s.ends_with("LL") {
                "int64_t"
            } else if s.ends_with('u') || s.ends_with('U') || s.ends_with("ul") || s.ends_with("UL")
            {
                "unsigned"
            } else {
                "int"
            };
            Some(format!("@rval:{ty}"))
        }
        "this" => owner_last().map(|o| {
            if cx.func.as_ref().is_some_and(|f| f.konst) {
                format!("@rval:const{o}*")
            } else {
                format!("@rval:{o}*")
            }
        }),
        "parenthesized_expression" => arg_type(arg.named_child(0)?, src, cx, raw_fields, depth + 1),
        "subscript_expression" => {
            let arr = arg.child_by_field_name("argument")?;
            let raw = arg_type(arr, src, cx, raw_fields, depth + 1)?;
            let elem = strip_deref_elem(plain_type(&raw)?)?;
            Some(format!("@lval:{elem}"))
        }
        "field_expression" => {
            let obj = arg.child_by_field_name("argument")?;
            let field = text(last_name(arg.child_by_field_name("field")?)?, src);
            let obj_raw = arg_type(obj, src, cx, raw_fields, depth + 1)?;
            let obj_inner = plain_type(&obj_raw)?;
            let obj_is_const = obj_inner.starts_with("const")
                || obj_inner
                    .trim_end_matches('*')
                    .trim_end_matches('&')
                    .ends_with("const");
            let obj_ty = obj_inner
                .trim_end_matches('*')
                .trim_end_matches('&')
                .trim_end_matches("const")
                .trim_start_matches("const");
            let key_o = if cx.ns.is_empty() {
                obj_ty.to_string()
            } else {
                format!("{}::{obj_ty}", cx.ns.join("::"))
            };
            raw_fields
                .get(&(key_o, field.to_string()))
                .or_else(|| raw_fields.get(&(obj_ty.to_string(), field.to_string())))
                .map(|t| qualify_const_member(t, obj_is_const))
        }
        "pointer_expression" => {
            let op = arg
                .child_by_field_name("operator")
                .map(|o| text(o, src))
                .unwrap_or("");
            let inner = arg
                .child_by_field_name("argument")
                .or_else(|| arg.named_child(0))?;
            if op == "*" {
                let raw = arg_type(inner, src, cx, raw_fields, depth + 1)?;
                strip_deref_elem(plain_type(&raw)?).map(|t| format!("@lval:{t}"))
            } else if op == "&" {
                if inner.kind() == "identifier" {
                    let name = text(inner, src);
                    if let Some(t) = cx.func.as_ref().and_then(|f| f.raw_locals.get(name)) {
                        return Some(format!("@rval:{t}*"));
                    }
                    if cx.func.as_ref().and_then(|f| f.owner.as_ref()).is_some() {
                        return Some(format!("@addr:{name}"));
                    }
                    return None;
                }
                let raw = arg_type(inner, src, cx, raw_fields, depth + 1)?;
                Some(format!("@rval:{}*", plain_type(&raw)?))
            } else {
                None
            }
        }
        "identifier" => {
            let name = text(arg, src);
            if let Some(t) = cx.func.as_ref().and_then(|f| f.raw_locals.get(name)) {
                return Some(format!("@lval:{t}"));
            }
            if let Some(o) = cx.func.as_ref().and_then(|f| f.owner.as_deref()) {
                let key_o = if cx.ns.is_empty() {
                    o.to_string()
                } else {
                    format!("{}::{o}", cx.ns.join("::"))
                };
                if let Some(t) = raw_fields.get(&(key_o, name.to_string())) {
                    return Some(qualify_const_member(
                        t,
                        cx.func.as_ref().is_some_and(|f| f.konst),
                    ));
                }
                return Some(format!("@field:{name}"));
            }
            None
        }
        "cast_expression" => {
            let t = compact_decl_type(arg.child_by_field_name("type")?, None, src)?;
            Some(tag_cast_type(t))
        }
        "call_expression" => {
            let f = arg.child_by_field_name("function")?;
            match f.kind() {
                "template_function" => {
                    let name = text(last_name(f)?, src);
                    if matches!(
                        name,
                        "static_cast" | "const_cast" | "reinterpret_cast" | "dynamic_cast"
                    ) {
                        let td = f
                            .child_by_field_name("arguments")?
                            .named_child(0)
                            .filter(|a| a.kind() == "type_descriptor")?;
                        let t = compact_decl_type(td, td.child_by_field_name("declarator"), src)?;
                        return Some(tag_cast_type(t));
                    }
                    None
                }
                "primitive_type" | "sized_type_specifier" => Some(format!(
                    "@rval:{}",
                    text(f, src)
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect::<String>()
                )),
                "identifier" | "type_identifier" => {
                    let t = text(f, src);
                    matches!(
                        t,
                        "int8_t"
                            | "uint8_t"
                            | "int16_t"
                            | "uint16_t"
                            | "int32_t"
                            | "uint32_t"
                            | "int64_t"
                            | "uint64_t"
                            | "size_t"
                    )
                    .then(|| format!("@rval:{t}"))
                }
                "field_expression" => {
                    let m = last_name(f.child_by_field_name("field")?)?;
                    Some(format!("@mcall:{}", text(m, src)))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Inside the arguments of `assert(..)` or a macro like it (`TIXMLASSERT`, `DCHECK`): a release build drops the whole
/// expression, so a compiler's index of that build has no call there.
fn in_assert(n: Node, src: &[u8]) -> bool {
    let mut p = n.parent();
    while let Some(x) = p {
        if x.kind() == "function_definition" {
            return false;
        }
        if x.kind() == "call_expression"
            && let Some(f) = x
                .child_by_field_name("function")
                .filter(|f| f.kind() == "identifier")
        {
            let name = text(f, src);
            let caps = name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            if name == "assert" || (caps && (name.ends_with("ASSERT") || name.ends_with("CHECK"))) {
                return true;
            }
        }
        p = x.parent();
    }
    false
}

/// The call a `call_expression` makes, `None` when it has no name to resolve (a call through a pointer, a lambda, a local).
fn call_of(n: Node, src: &[u8], cx: &Ctx) -> Option<Call> {
    let mut f = n.child_by_field_name("function")?;
    while f.kind() == "parenthesized_expression" {
        f = f.named_child(0)?;
    }
    let args = n
        .child_by_field_name("arguments")
        .map(|a| a.named_child_count());
    let func = cx.func.as_ref();
    let mut call = match f.kind() {
        "identifier" => {
            if func.is_some_and(|x| x.locals.contains_key(text(f, src))) {
                return None; // a lambda, a functor or a function pointer the function declares
            }
            call_at(f, src, String::new(), false)
        }
        "qualified_identifier" => {
            let name = last_name(f)?;
            let scope = scope_path(f, src)?;
            call_at(
                name,
                src,
                if scope.is_empty() { "::".into() } else { scope },
                false,
            )
        }
        "template_function" => {
            let inner = f.child_by_field_name("name")?;
            let name = last_name(inner)?;
            let qualifier = if inner.kind() == "qualified_identifier" {
                scope_path(inner, src).unwrap_or_default()
            } else {
                String::new()
            };
            if qualifier.is_empty() && func.is_some_and(|x| x.locals.contains_key(text(name, src)))
            {
                return None;
            }
            // `static_cast<T>(x)` and its kin are casts.
            if matches!(
                text(name, src),
                "static_cast" | "dynamic_cast" | "reinterpret_cast" | "const_cast"
            ) {
                return None;
            }
            call_at(name, src, qualifier, false)
        }
        "field_expression" => {
            let name = last_name(f.child_by_field_name("field")?)?;
            let mut call = call_at(name, src, String::new(), true);
            call.recv = f
                .child_by_field_name("argument")
                .and_then(|a| spec_of(a, src, cx, 0));
            call
        }
        _ => return None,
    };
    call.args = args;
    call.within = cx.classes.iter().rev().cloned().collect();
    call.ns = cx.ns.join("::");
    // A bare call is on `this`, which is `const` in a `const` method.
    if !call.member
        && let Some(t) = this_type(cx)
    {
        call.recv = Some((Base::Type(t), vec![]));
    }
    Some(call)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::Parser;

    #[test]
    fn deep_cpp_declarator_and_qualifier_do_not_overflow() {
        // Test deep AST helper bounds without needing the dynamic C++ grammar loaded.
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_c::LANGUAGE.into())
            .unwrap();
        let stars = "*".repeat(2500);
        let src = format!("int {stars}x;");
        let tree = parser.parse(src.as_bytes(), None).unwrap();
        let decl = tree
            .root_node()
            .named_child(0)
            .unwrap()
            .child_by_field_name("declarator")
            .unwrap();
        let _ = declared(decl);
        let _ = declared_local(decl);
        let _ = function_declarator(decl);
        let _ = last_name(decl);
        let _ = type_name(decl, src.as_bytes());
    }

    #[test]
    fn arg_type_tags_value_categories_for_locals_literals_deref_subscript_and_addr() {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_c::LANGUAGE.into())
            .unwrap();
        let src = "void g(int x, int *p, const int *cp) { f(x, 1, \"hi\", *p, *cp, p[0], &x, (x), (int)x); }";
        let tree = parser.parse(src.as_bytes(), None).unwrap();
        let body = tree
            .root_node()
            .named_child(0)
            .unwrap()
            .child_by_field_name("body")
            .unwrap();
        let call = body.named_child(0).unwrap().named_child(0).unwrap();
        let args = call.child_by_field_name("arguments").unwrap();
        let mut raw_locals = FxHashMap::default();
        raw_locals.insert("x".into(), "int".into());
        raw_locals.insert("p".into(), "int*".into());
        raw_locals.insert("cp".into(), "constint*".into());
        let cx = Ctx {
            classes: Vec::new(),
            func: Some(Rc::new(Func {
                owner: None,
                konst: false,
                locals: FxHashMap::default(),
                raw_locals,
            })),
            anon: false,
            ns: Vec::new(),
        };
        let raw_fields = FxHashMap::default();
        let mut ac = args.walk();
        let got: Vec<Option<String>> = args
            .named_children(&mut ac)
            .map(|a| arg_type(a, src.as_bytes(), &cx, &raw_fields, 0))
            .collect();
        assert_eq!(
            got,
            vec![
                Some("@lval:int".into()),
                Some("@rval:int".into()),
                Some("@rval:constchar*".into()),
                Some("@lval:int".into()),
                Some("@lval:constint".into()),
                Some("@lval:int".into()),
                Some("@rval:int*".into()),
                Some("@lval:int".into()),
                Some("@rval:int".into()),
            ]
        );
    }

    #[test]
    fn const_method_this_and_deref_this_select_const_ref_overload() {
        let Some(lang) = crate::ts::cpp_plugin::language() else {
            eprintln!("SKIP: lang-cpp plugin unavailable (set FOOTNOTE_LANG_CPP_PATH)");
            return;
        };
        let src = "\
void g(int& x) { (void)x; }
void g(const int& x) { (void)x; }
struct X {
    int value;
    int* p;
    int a[3];
    int* pa[3];
    void f() const {
        g(this->value);
        g((*this).value);
        g(value);
        g(*this->p);
        g(this->p[0]);
        g(*p);
        g(this->a[0]);
        g(a[0]);
        g(*this->pa[0]);
    }
    void m() {
        g(this->value);
        g((*this).value);
        g(value);
        g(a[0]);
    }
};
";
        let mut parser = Parser::new();
        parser.set_language(&lang).unwrap();
        let tree = parser.parse(src.as_bytes(), None).unwrap();
        let mut facts = FileFacts::default();
        let mut fields = FxHashMap::default();
        let mut field_names = FxHashSet::default();
        let mut supers = FxHashMap::default();
        extract(
            tree.root_node(),
            src.as_bytes(),
            &mut facts,
            &mut fields,
            &mut field_names,
            &mut supers,
        );
        let files = vec![("a.cpp".to_string(), crate::ts::Lang::Cpp, Vec::new())];
        for d in &mut facts.defs {
            d.file = 0;
        }
        let mut cpp = FxHashMap::default();
        if let Some(f) = facts.cpp.take() {
            cpp.insert(0, *f);
        }
        let calls = facts.calls;
        let loaded = crate::ts::Loaded {
            files,
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        };
        let mut x = crate::ts::Extracted {
            defs: facts.defs,
            calls: Vec::new(),
            imports: vec![FxHashMap::default()],
            top_imports: vec![FxHashSet::default()],
            conflicting: vec![FxHashSet::default()],
            reexports: vec![Vec::new()],
            cpp,
            namespaces: vec![FxHashSet::default()],
            py_imports: vec![Vec::new()],
            py_all: vec![Default::default()],
            raw_fields: FxHashMap::default(),
            field_names: field_names.into_iter().map(|(c, f)| (0, c, f)).collect(),
            supers: supers.into_iter().map(|(k, v)| ((0, k), v)).collect(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        super::super::finish(&mut x.defs, &loaded.files);
        let tables = crate::ts::resolve::Tables::new(&loaded, &x);
        let ix = super::super::Index::new(&tables);
        let seen = FxHashSet::default();
        let mut g_calls: Vec<(i32, String)> = calls
            .into_iter()
            .filter(|c| c.name == "g")
            .map(|mut c| {
                c.file = 0;
                let hit = ix.targets(&c, &seen);
                assert_eq!(
                    hit.len(),
                    1,
                    "call at line {} did not resolve uniquely",
                    c.range[0]
                );
                (c.range[0], x.defs[hit[0].0].overload.clone())
            })
            .collect();
        g_calls.sort_by_key(|(line, _)| *line);
        assert_eq!(
            g_calls,
            vec![
                (8, "(constint&)".into()),
                (9, "(constint&)".into()),
                (10, "(constint&)".into()),
                (11, "(int&)".into()),
                (12, "(int&)".into()),
                (13, "(int&)".into()),
                (14, "(constint&)".into()),
                (15, "(constint&)".into()),
                (16, "(int&)".into()),
                (19, "(int&)".into()),
                (20, "(int&)".into()),
                (21, "(int&)".into()),
                (22, "(int&)".into()),
            ]
        );
    }

    #[test]
    fn array_param_is_lvalue_ptr_and_sized_array_param_adjusts_end_to_end() {
        let Some(lang) = crate::ts::cpp_plugin::language() else {
            eprintln!("SKIP: lang-cpp plugin unavailable");
            return;
        };
        let src = "\
void f(int*&) {}
void f(int*&&) {}
void ref_arr(int (&a)[3]) {}
void ref_arr(int (&a)[4]) {}
void g(int[3]) {}
void g(const void*) {}
void h(int*) {}
void h(const void*) {}
void relay(int a[]) {
    f(a);
}
void local() {
    int a[3];
    const int ca[3] = {1, 2, 3};
    f(a);
    g(a);
    h(ca);
}
";
        let mut parser = Parser::new();
        parser.set_language(&lang).unwrap();
        let tree = parser.parse(src.as_bytes(), None).unwrap();
        let mut facts = FileFacts::default();
        let mut fields = FxHashMap::default();
        let mut field_names = FxHashSet::default();
        let mut supers = FxHashMap::default();
        extract(
            tree.root_node(),
            src.as_bytes(),
            &mut facts,
            &mut fields,
            &mut field_names,
            &mut supers,
        );
        let files = vec![("a.cpp".to_string(), crate::ts::Lang::Cpp, Vec::new())];
        for d in &mut facts.defs {
            d.file = 0;
        }
        let mut cpp = FxHashMap::default();
        if let Some(f) = facts.cpp.take() {
            cpp.insert(0, *f);
        }
        let calls = facts.calls;
        let loaded = crate::ts::Loaded {
            files,
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        };
        let mut x = crate::ts::Extracted {
            defs: facts.defs,
            calls: Vec::new(),
            imports: vec![FxHashMap::default()],
            top_imports: vec![FxHashSet::default()],
            conflicting: vec![FxHashSet::default()],
            reexports: vec![Vec::new()],
            cpp,
            namespaces: vec![FxHashSet::default()],
            py_imports: vec![Vec::new()],
            py_all: vec![Default::default()],
            raw_fields: FxHashMap::default(),
            field_names: field_names.into_iter().map(|(c, f)| (0, c, f)).collect(),
            supers: supers.into_iter().map(|(k, v)| ((0, k), v)).collect(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        super::super::finish(&mut x.defs, &loaded.files);
        let tables = crate::ts::resolve::Tables::new(&loaded, &x);
        let ix = super::super::Index::new(&tables);
        let seen = FxHashSet::default();
        let mut got: Vec<(i32, String, String)> = calls
            .into_iter()
            .filter(|c| matches!(c.name.as_str(), "f" | "g" | "h"))
            .map(|mut c| {
                c.file = 0;
                let hit = ix.targets(&c, &seen);
                assert_eq!(
                    hit.len(),
                    1,
                    "call {} at line {} did not resolve uniquely",
                    c.name,
                    c.range[0]
                );
                (c.range[0], c.name, x.defs[hit[0].0].overload.clone())
            })
            .collect();
        got.sort_by_key(|(line, _, _)| *line);
        let ref_arr_ovs: Vec<String> = x
            .defs
            .iter()
            .filter(|d| d.name == "ref_arr")
            .map(|d| d.overload.clone())
            .collect();
        assert_eq!(
            ref_arr_ovs,
            vec!["(int(&)[3])".to_string(), "(int(&)[4])".to_string()]
        );
        assert_eq!(adjust_array_param("decltype(x)[3]".into()), "decltype(x)*");
        assert_eq!(
            adjust_array_param("decltype(*p)[3]".into()),
            "decltype(*p)*"
        );
        assert_eq!(adjust_array_param("int(&)[3]".into()), "int(&)[3]");
        assert_eq!(adjust_array_param("int(*)[3]".into()), "int(*)[3]");
        assert_eq!(adjust_array_param("int(C::*)[3]".into()), "int(C::*)[3]");
        assert_eq!(
            adjust_array_param("int(ns::C::*)[4]".into()),
            "int(ns::C::*)[4]"
        );
        assert_eq!(
            got,
            vec![
                (9, "f".into(), "(int*&)".into()),
                (14, "f".into(), "(int*&&)".into()),
                (15, "g".into(), "(int*)".into()),
                (16, "h".into(), "(constvoid*)".into()),
            ]
        );
    }
}
