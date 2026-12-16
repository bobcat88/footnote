//! C++: the parts of the tree-sitter base layer that are specific to the language (#298). Like C, a file is read by a walk of
//! its tree (the grammar's tags query has no calls for methods): classes and structs with their bases and fields, functions and
//! methods (in the class body or written `A::f` outside it), declarations, calls by name, through a qualifier (`A::f()`,
//! `ns::f()`), on a receiver (`obj.f()`, `p->f()`, `this->f()`) and `new T(..)`, with the receiver's type read from what
//! the code declares: a parameter, a local, a field of the class, `auto` initialised from a `new`, a constructor or a call
//! whose return type is declared. The linking itself is `Index::target`, which `parse` (`ts.rs`) runs once the project is read.
use super::resolve::Tables;
use super::{Base, Call, Def, FieldSpec, FileFacts, Lang, Link, Step, range};
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;
use tree_sitter::Node;

/// No tags query: the walk reads types too.
pub(super) const TYPES: &str = "";

type Spec = (Base, Vec<Step>);

fn text<'a>(n: Node, src: &'a [u8]) -> &'a str {
    n.utf8_text(src).unwrap_or("")
}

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

struct Func {
    owner: Option<String>,
    /// The method is `const`: `this` is a `const` object, and a bare call reaches the `const` overload.
    konst: bool,
    /// Every name the function declares (parameters, locals), with its type spec when one name has one declaration and
    /// the type can be traced; `None` when unknown or declared twice differently.
    locals: FxHashMap<String, Option<Spec>>,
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
fn last_name<'t>(n: Node<'t>) -> Option<Node<'t>> {
    match n.kind() {
        "identifier" | "field_identifier" | "type_identifier" | "namespace_identifier" => Some(n),
        "qualified_identifier" => n.child_by_field_name("name").and_then(last_name),
        "template_type" | "template_function" | "template_method" => {
            n.child_by_field_name("name").and_then(last_name)
        }
        _ => None,
    }
}

/// A smart pointer type's name, unwrapped to what it points to: `p->f()` on a `unique_ptr<T>` is a call on a `T`.
fn smart_inner<'t>(n: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    if n.kind() != "template_type" {
        return None;
    }
    let name = text(n.child_by_field_name("name")?, src);
    let name = name.rsplit("::").next().unwrap_or(name);
    if !SMART.contains(&name) {
        return None;
    }
    let first = n.child_by_field_name("arguments")?.named_child(0)?;
    Some(if first.kind() == "type_descriptor" {
        first.child_by_field_name("type")?
    } else {
        first
    })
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
    if let Some(inner) = smart_inner(n, src) {
        return type_name(inner, src);
    }
    match n.kind() {
        "type_identifier" => Some(text(n, src).into()),
        "qualified_identifier" => {
            let name = n.child_by_field_name("name")?;
            if let Some(inner) = smart_inner(name, src) {
                return type_name(inner, src);
            }
            let tail = type_name(name, src)?;
            Some(match n.child_by_field_name("scope") {
                Some(s) => format!("{}::{tail}", scope_name(s, src)?),
                None => tail,
            })
        }
        "template_type" => {
            let name = n.child_by_field_name("name")?;
            type_name(name, src)
        }
        "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier" => {
            type_name(n.child_by_field_name("name")?, src)
        }
        "type_descriptor" => type_name(n.child_by_field_name("type")?, src),
        _ => None,
    }
}

/// The name a declarator declares, through pointers, references, arrays and an initialiser.
fn declared<'t>(d: Node<'t>) -> Option<Node<'t>> {
    match d.kind() {
        "identifier" | "field_identifier" => Some(d),
        "init_declarator"
        | "pointer_declarator"
        | "reference_declarator"
        | "array_declarator"
        | "parenthesized_declarator"
        | "attributed_declarator" => d
            .child_by_field_name("declarator")
            .or_else(|| d.named_child(0))
            .and_then(declared),
        _ => None,
    }
}

/// The function a declarator declares, through the pointer or reference of the return type.
fn function_declarator(d: Node) -> Option<Node> {
    match d.kind() {
        "function_declarator" => Some(d),
        "pointer_declarator"
        | "reference_declarator"
        | "parenthesized_declarator"
        | "attributed_declarator" => d
            .child_by_field_name("declarator")
            .or_else(|| d.named_child(0))
            .and_then(function_declarator),
        _ => None,
    }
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

/// (the most, the fewest) arguments a parameter list takes; `None` when it is variadic or cannot be read.
fn arity(fd: Node, src: &[u8]) -> (Option<usize>, Option<usize>) {
    let Some(params) = fd.child_by_field_name("parameters") else {
        return (None, None);
    };
    let mut c = params.walk();
    let kids: Vec<Node> = params
        .named_children(&mut c)
        .filter(|k| k.kind() != "comment")
        .collect();
    if let [one] = kids[..]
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
    (Some(kids.len()), Some(min))
}

/// What tells one overload from another: the parameter types as written (names and defaults left out, spaces too), then
/// `const` for a `const` method.
fn overload_of(fd: Node, src: &[u8]) -> String {
    let mut out = String::from("(");
    if let Some(params) = fd.child_by_field_name("parameters") {
        let mut c = params.walk();
        let mut first = true;
        for p in params
            .named_children(&mut c)
            .filter(|p| p.kind() != "comment")
        {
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
            let t: String = t
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '=')
                .collect();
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
    Def {
        name: name_text,
        kind,
        file: 0,
        range: range(&name),
        span: range(&span),
        signature: text(span, src)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(200)
            .collect(),
        owner,
        ret: None,
        arity: None,
        is_test: false,
        ctor: false,
        class: kind == "type",
        qualified_owner: false,
        variant: false,
        link: Link::External,
        decl: false,
        min_args: None,
        overload: String::new(),
        ns: String::new(),
    }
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

fn is_all_caps_macro(s: &str) -> bool {
    s.len() >= 4
        && s.contains('_')
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn has_word(n: Node, src: &[u8], kinds: &[&str], word: &str) -> bool {
    let mut c = n.walk();
    n.children(&mut c)
        .any(|k| kinds.contains(&k.kind()) && text(k, src) == word)
}

/// The class a `class_specifier` defines: its name, `None` for an anonymous one or a forward declaration.
fn class_name(n: Node, src: &[u8]) -> Option<String> {
    n.child_by_field_name("body")?;
    let name = n.child_by_field_name("name")?;
    match name.kind() {
        "type_identifier" => Some(text(name, src).into()),
        "template_type" => Some(text(name.child_by_field_name("name")?, src).into()),
        _ => last_name(name).map(|x| text(x, src).into()),
    }
}

/// The type a `type` field says, or `None` for `auto` and what is not a project-style class name.
fn declared_type(ty: Node, src: &[u8]) -> Option<String> {
    type_name(ty, src)
}

/// The type of a declaration, parameter, field or cast (`holder` has a `type` field), with `const ` before it when the
/// declaration says so: which of two overloads, one `const`, a call on it reaches depends on that.
fn qual_type(holder: Node, src: &[u8]) -> Option<String> {
    let ty = declared_type(holder.child_by_field_name("type")?, src)?;
    let mut c = holder.walk();
    let konst = holder
        .children(&mut c)
        .any(|k| k.kind() == "type_qualifier" && text(k, src) == "const");
    Some(if konst { format!("const {ty}") } else { ty })
}

/// `const Foo` is (`Foo`, true).
fn strip_const(t: &str) -> (&str, bool) {
    match t.strip_prefix("const ") {
        Some(r) => (r, true),
        None => (t, false),
    }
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
        "parenthesized_expression" | "pointer_expression" => again(e.named_child(0)?),
        "unary_expression" => None,
        "field_expression" => {
            let (b, mut s) = again(e.child_by_field_name("argument")?)?;
            let f = last_name(e.child_by_field_name("field")?)?;
            s.push(Step::Field(text(f, src).into()));
            Some((b, s))
        }
        "new_expression" => Some((
            Base::Type(declared_type(e.child_by_field_name("type")?, src)?),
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
fn declared_local<'t>(d: Node<'t>) -> Option<Node<'t>> {
    if d.kind() == "function_declarator" {
        return d.child_by_field_name("declarator").and_then(declared_local);
    }
    declared(d)
}

/// Every name a function declares, in the order the code does: its parameters, then its locals, each with the type it can be
/// traced to. A name declared twice with different types has none.
fn locals(
    func: Node,
    src: &[u8],
    owner: &Option<String>,
    konst: bool,
) -> FxHashMap<String, Option<Spec>> {
    let mut out: FxHashMap<String, Option<Spec>> = FxHashMap::default();
    let mut put = |name: &str, spec: Option<Spec>| match out.get(name) {
        Some(old) if *old != spec => {
            out.insert(name.into(), None);
        }
        Some(_) => {}
        None => {
            out.insert(name.into(), spec);
        }
    };
    // The specs of `auto x = other.f()` read the locals declared before, so they are built as the walk goes.
    let mut seen = Func {
        owner: owner.clone(),
        konst,
        locals: FxHashMap::default(),
    };
    let mut stack = vec![func];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "parameter_declaration" | "optional_parameter_declaration" => {
                if let Some(name) = n.child_by_field_name("declarator").and_then(declared) {
                    let spec = qual_type(n, src).map(|t| (Base::Type(t), vec![]));
                    seen.locals.insert(text(name, src).into(), spec.clone());
                    put(text(name, src), spec);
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
                                func: Some(Rc::new(Func {
                                    owner: owner.clone(),
                                    konst,
                                    locals: seen.locals.clone(),
                                })),
                                anon: false,
                                ns: Vec::new(),
                            };
                            init.and_then(|i| spec_of(i, src, &cx, 0))
                        }
                    };
                    seen.locals.insert(text(name, src).into(), spec.clone());
                    put(text(name, src), spec);
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        let kids: Vec<Node> = n.named_children(&mut c).collect();
        stack.extend(kids.into_iter().rev());
    }
    out
}

fn call_at(name: Node, src: &[u8], qualifier: String, member: bool) -> Call {
    Call {
        name: text(name, src).into(),
        qualifier,
        member,
        recv: None,
        args: None,
        within: Vec::new(),
        file: 0,
        range: range(&name),
        in_macro: false,
        is_new: false,
        module_alias: None,
        decl: false,
        ns: String::new(),
    }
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
pub(super) struct Facts {
    macros: Vec<Macro>,
    templates: FxHashSet<[i32; 4]>,
    dependent: FxHashSet<[i32; 4]>,
    nonzero_integer: FxHashSet<[i32; 4]>,
    inline_ns: Vec<String>,
    using_ns: Vec<(String, String)>,
    using_sym: Vec<(String, String, String)>,
    aliases: Vec<(String, String)>,
}

/// The preprocessor leaves replacement lists opaque. Keep calls to other macros (including
/// callbacks passed as arguments), and assignments to a constructed temporary, e.g.
/// `#define LOG(msg) Logger(__FILE__) = msg`. No expansion or source execution.
#[derive(serde::Serialize, serde::Deserialize)]
struct Macro {
    name: String,
    refs: Vec<String>,
    assign: Option<String>,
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
            .all(|part| !part.is_empty() && part.chars().all(super::is_ident))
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
pub(super) fn extract(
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
                    if let Some(id) = id {
                        let mut def =
                            mk_def(id, name.clone(), n, src, "type", cx.classes.last().cloned());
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
                        supers.entry(key.clone()).or_default().extend(bases);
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
                                    let key = (key.clone(), text(id, src).to_string());
                                    field_names.insert(key.clone());
                                    if let Some(t) = &ty {
                                        fields
                                            .entry(key)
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
                        if is_inline {
                            facts.inline_ns.push(seg.to_string());
                        }
                        ns.push(seg.to_string());
                        out.namespaces.insert(seg.to_string());
                        out.namespaces.insert(ns.join("::"));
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
                    let func = Func {
                        locals: locals(n, src, &owner, konst),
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

/// The project's classes by their path through the classes they are nested in (`SkipList::Iterator`; namespaces are not part
/// of it), and how a written name finds one.
struct Classes {
    keys: FxHashMap<String, Vec<usize>>,
    by_last: FxHashMap<String, Vec<String>>,
}

impl Classes {
    fn new(defs: &[Def], files: &[(String, Lang, Vec<u8>)]) -> Self {
        let mut keys: FxHashMap<String, Vec<usize>> = FxHashMap::default();
        for (i, d) in defs.iter().enumerate() {
            if d.kind == "type" && files[d.file].1 == Lang::Cpp {
                let k = match &d.owner {
                    Some(o) => format!("{o}::{}", d.name),
                    None => d.name.clone(),
                };
                keys.entry(k).or_default().push(i);
            }
        }
        let mut by_last: FxHashMap<String, Vec<String>> = FxHashMap::default();
        for k in keys.keys() {
            by_last
                .entry(last_segment(k).to_string())
                .or_default()
                .push(k.clone());
        }
        Classes { keys, by_last }
    }

    /// The class `path` names as written inside `scope` (a class key, or empty): the one nested in the classes around the
    /// call, innermost first, else a top-level one, else the longest tail of the path (a namespace we do not track) that is
    /// one, else the only class of that last name.
    fn resolve(&self, path: &str, scope: &str) -> Option<&str> {
        let path = path.trim_start_matches("::");
        if path == "std" || path.starts_with("std::") {
            return None;
        }
        let mut s = scope;
        loop {
            let cand = if s.is_empty() {
                path.to_string()
            } else {
                format!("{s}::{path}")
            };
            if let Some((k, _)) = self.keys.get_key_value(&cand) {
                return Some(k);
            }
            if s.is_empty() {
                break;
            }
            s = s.rsplit_once("::").map_or("", |x| x.0);
        }
        let segs: Vec<&str> = path.split("::").collect();
        for k in 1..segs.len() {
            if let Some((key, _)) = self.keys.get_key_value(&segs[k..].join("::")) {
                return Some(key);
            }
        }
        match self.by_last.get(*segs.last()?)?[..] {
            [ref one] => self.keys.get_key_value(one).map(|(k, _)| k.as_str()),
            _ => None,
        }
    }
}

fn last_segment(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// Gives each method and field the key of its class (an out-of-line `ns::A::f` is written with its namespaces; one whose
/// qualifier names no class of the project is a function in a namespace), then removes the declarations the project
/// defines elsewhere: the definition is the symbol, the declaration only a reference to it.
pub(super) fn finish(defs: &mut Vec<Def>, files: &[(String, Lang, Vec<u8>)]) {
    let classes = Classes::new(defs, files);
    let owners: Vec<Option<Option<String>>> = defs
        .iter()
        .map(|d| {
            (files[d.file].1 == Lang::Cpp && matches!(d.kind, "function" | "value")).then(|| {
                d.owner
                    .as_deref()
                    .and_then(|o| classes.resolve(o, ""))
                    .map(String::from)
            })
        })
        .collect();
    for (d, o) in defs.iter_mut().zip(owners) {
        if let Some(o) = o {
            if o.is_none()
                && let Some(scope) = &d.owner
            {
                if !d.ns.is_empty() {
                    d.ns.push_str("::");
                }
                d.ns.push_str(scope);
            }
            d.owner = o;
        }
    }
    let is_cpp = |d: &Def| files[d.file].1 == Lang::Cpp;
    let mut bodies: FxHashMap<(&str, Option<&str>, &str), Vec<&str>> = FxHashMap::default();
    for d in defs
        .iter()
        .filter(|d| is_cpp(d) && d.kind == "function" && !d.decl)
    {
        bodies
            .entry((d.ns.as_str(), d.owner.as_deref(), d.name.as_str()))
            .or_default()
            .push(d.overload.as_str());
    }
    let drop: Vec<bool> = defs
        .iter()
        .map(|d| {
            is_cpp(d)
                && d.decl
                && d.kind == "function"
                && bodies
                    .get(&(d.ns.as_str(), d.owner.as_deref(), d.name.as_str()))
                    .is_some_and(|v| v.contains(&d.overload.as_str()))
        })
        .collect();
    let mut keep = drop.into_iter().map(|x| !x);
    defs.retain(|_| keep.next().unwrap_or(true));
}

/// What `target` looks things up in: the project's classes, methods, free functions, fields and bases.
pub(super) struct Index<'a> {
    macros: FxHashMap<&'a str, Vec<(usize, &'a Macro)>>,
    facts: &'a FxHashMap<usize, Facts>,
    defs: &'a [Def],
    classes: Classes,
    /// Class key -> method name -> definitions (constructors are left out: a class stands for them).
    methods: FxHashMap<String, FxHashMap<&'a str, Vec<usize>>>,
    free: FxHashMap<&'a str, Vec<usize>>,
    by_method: FxHashMap<&'a str, Vec<usize>>,
    /// Class key -> the keys of its base classes.
    bases: FxHashMap<String, Vec<String>>,
    /// (class key, field) -> its declared type as written, `None` when the declarations disagree.
    fields: FxHashMap<(String, String), Option<String>>,
    namespaces: FxHashSet<&'a str>,
    inline_ns: FxHashSet<&'a str>,
    using_ns: Vec<Vec<(String, String)>>,
    using_sym: Vec<FxHashMap<(String, String), Vec<String>>>,
    type_aliases: FxHashMap<String, String>,
    headers: Vec<bool>,
    file_is_test: Vec<bool>,
    field_defs: FxHashMap<(String, &'a str), usize>,
}

fn is_test_path(p: &str) -> bool {
    p.starts_with("test/")
        || p.starts_with("tests/")
        || p.contains("/test/")
        || p.contains("/tests/")
        || p.ends_with("_test.cc")
        || p.ends_with("_test.cpp")
        || p.ends_with("_unittest.cc")
}

fn is_std_qual(q: &str) -> bool {
    let q = q.trim_start_matches("::");
    q == "std" || q.starts_with("std::")
}

impl<'a> Index<'a> {
    pub(super) fn new(t: &Tables<'a>) -> Self {
        let (defs, files, fields, supers) = (t.defs, t.files, t.raw_fields, t.supers);
        let mut ix = Index {
            macros: FxHashMap::default(),
            facts: t.cpp,
            defs,
            classes: Classes::new(defs, files),
            methods: FxHashMap::default(),
            free: FxHashMap::default(),
            by_method: FxHashMap::default(),
            bases: FxHashMap::default(),
            fields: FxHashMap::default(),
            namespaces: FxHashSet::default(),
            inline_ns: FxHashSet::default(),
            using_ns: vec![Vec::new(); files.len()],
            using_sym: vec![FxHashMap::default(); files.len()],
            type_aliases: FxHashMap::default(),
            headers: files
                .iter()
                .map(|f| {
                    f.0.rsplit_once('.').is_some_and(|(_, ext)| {
                        matches!(
                            ext,
                            "h" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "inl" | "tpp"
                        )
                    })
                })
                .collect(),
            file_is_test: files.iter().map(|f| is_test_path(&f.0)).collect(),
            field_defs: FxHashMap::default(),
        };
        for (i, d) in defs
            .iter()
            .enumerate()
            .filter(|(_, d)| files[d.file].1 == Lang::Cpp)
        {
            match (d.kind, d.owner.as_deref()) {
                // A constructor is reached as its class (the call `T(..)`, `new T(..)`, `T x(..)`).
                ("function", Some(o)) if d.name == last_segment(o) => {}
                ("function", Some(o)) => {
                    ix.methods
                        .entry(o.to_string())
                        .or_default()
                        .entry(d.name.as_str())
                        .or_default()
                        .push(i);
                    ix.by_method.entry(d.name.as_str()).or_default().push(i);
                }
                ("value", Some(o)) => {
                    ix.field_defs.insert((o.to_string(), d.name.as_str()), i);
                }
                ("function", None) => ix.free.entry(d.name.as_str()).or_default().push(i),
                _ => {}
            }
        }
        for ((f, class), list) in supers {
            if files[*f].1 != Lang::Cpp {
                continue;
            }
            let Some(key) = ix.classes.resolve(class, "").map(String::from) else {
                continue;
            };
            let resolved: Vec<String> = list
                .iter()
                .filter_map(|b| ix.classes.resolve(b, &key).map(String::from))
                .collect();
            ix.bases.entry(key).or_default().extend(resolved);
        }
        // A field's type is known when every declaration of it (one per file that holds the class) agrees.
        let mut seen: FxHashMap<(String, &str), Vec<&str>> = FxHashMap::default();
        for ((f, class, field), specs) in fields {
            if files[*f].1 != Lang::Cpp {
                continue;
            }
            let Some(key) = ix.classes.resolve(class, "") else {
                continue;
            };
            let e = seen.entry((key.to_string(), field.as_str())).or_default();
            for s in specs {
                match s {
                    FieldSpec::Explicit(t) => e.push(t.as_str()),
                    _ => e.push(""),
                }
            }
            if specs.is_empty() {
                e.push("");
            }
        }
        for ((class, field), mut types) in seen {
            types.sort_unstable();
            types.dedup();
            ix.fields.insert(
                (class, field.to_string()),
                match types[..] {
                    [one] if !one.is_empty() => Some(one.to_string()),
                    _ => None,
                },
            );
        }
        for (f, set) in t.namespaces.iter().enumerate() {
            let Some(facts) = t.cpp.get(&f) else { continue };
            for m in &facts.macros {
                ix.macros.entry(&m.name).or_default().push((f, m));
            }
            ix.namespaces.extend(set.iter().map(String::as_str));
            ix.inline_ns
                .extend(facts.inline_ns.iter().map(String::as_str));
            ix.using_ns[f].clone_from(&facts.using_ns);
            for (ns, sym, prefix) in &facts.using_sym {
                ix.using_sym[f]
                    .entry((ns.clone(), sym.clone()))
                    .or_default()
                    .push(prefix.clone());
            }
            for (alias, target) in &facts.aliases {
                ix.type_aliases
                    .entry(alias.clone())
                    .or_insert_with(|| target.clone());
            }
        }
        ix
    }

    /// The class and its bases, nearest first, one level at a time.
    fn levels(&self, ty: &str) -> Vec<Vec<&str>> {
        let Some((first, _)) = self.classes.keys.get_key_value(ty) else {
            return Vec::new();
        };
        let mut out: Vec<Vec<&str>> = Vec::new();
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        let mut level: Vec<&str> = vec![first.as_str()];
        for _ in 0..8 {
            level.retain(|t| seen.insert(t));
            if level.is_empty() {
                break;
            }
            let next: Vec<&str> = level
                .iter()
                .flat_map(|t| self.bases.get(*t).into_iter().flatten().map(String::as_str))
                .collect();
            out.push(std::mem::replace(&mut level, next));
        }
        out
    }

    /// The definitions of `cands` a call with `args` arguments can reach; of overloads that differ only in `const`, the
    /// ones a receiver of that constness reaches (`konst` is `None` when it is not known).
    fn fit(&self, cands: &[usize], args: Option<usize>, konst: Option<bool>) -> Vec<usize> {
        let mut v: Vec<usize> = match args {
            None => cands.to_vec(),
            Some(n) => cands
                .iter()
                .copied()
                .filter(|&d| {
                    let d = &self.defs[d];
                    match (d.arity, d.min_args) {
                        (Some(most), Some(least)) => (least..=most).contains(&n),
                        _ => true,
                    }
                })
                .collect(),
        };
        if let (Some(k), true) = (konst, v.len() > 1) {
            let same: Vec<usize> = v
                .iter()
                .copied()
                .filter(|&d| self.defs[d].overload.ends_with("const") == k)
                .collect();
            // Without a mutable overload a mutable receiver uses the `const` one.
            if !same.is_empty() {
                v = same;
            }
        }
        v
    }

    /// The methods `name` of class `ty` or of the nearest base that has one, narrowed as `fit` says.
    fn lookup(&self, ty: &str, name: &str, args: Option<usize>, konst: Option<bool>) -> Vec<usize> {
        for level in self.levels(ty) {
            let all: Vec<usize> = level
                .iter()
                .filter_map(|t| self.methods.get(*t)?.get(name))
                .flatten()
                .copied()
                .collect();
            let v = self.fit(&all, args, konst);
            if !v.is_empty() {
                return v;
            }
        }
        Vec::new()
    }

    /// The one method `lookup` finds: overloads of one arity (and constness) abstain.
    fn method(
        &self,
        ty: &str,
        name: &str,
        args: Option<usize>,
        konst: Option<bool>,
    ) -> Option<usize> {
        match self.lookup(ty, name, args, konst)[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    /// Does the class (or a base) have a field or method called `name`: it hides a free function of that name.
    fn has_member(&self, ty: &str, name: &str) -> bool {
        self.levels(ty).iter().flatten().any(|t| {
            self.methods.get(*t).is_some_and(|m| m.contains_key(name))
                || self.field_defs.contains_key(&(t.to_string(), name))
        })
    }

    /// A field's declared type as written, and the class (this one or a base) that declares it.
    fn field_type(&self, ty: &str, field: &str) -> Option<(&str, &str)> {
        for t in self.levels(ty).into_iter().flatten() {
            if let Some(f) = self.fields.get(&(t.to_string(), field.to_string())) {
                return f.as_deref().map(|f| (f, t));
            }
        }
        None
    }

    fn ns_strip_inline(&self, ns: &str) -> String {
        ns.split("::")
            .filter(|s| !s.is_empty() && !self.inline_ns.contains(s))
            .collect::<Vec<_>>()
            .join("::")
    }

    fn ns_matches(&self, def_ns: &str, target_ns: &str) -> bool {
        def_ns == target_ns || self.ns_strip_inline(def_ns) == self.ns_strip_inline(target_ns)
    }

    /// Same-file definitions take precedence, then included headers, then external bodies.
    /// For dependent calls the selected definition identifies the namespace of the overload set.
    fn pick_free(
        &self,
        pool: &[usize],
        c: &Call,
        seen: &FxHashSet<usize>,
        external_only: bool,
    ) -> Option<(usize, &'static str)> {
        let facts = self.facts.get(&c.file)?;
        let mut tiers = [Vec::new(), Vec::new(), Vec::new()];
        for idx in self.fit(pool, c.args, None) {
            let d = &self.defs[idx];
            if facts.nonzero_integer.contains(&c.range) && d.overload.ends_with("*)") {
                continue;
            }
            if d.file == c.file {
                if !external_only {
                    tiers[0].push(idx);
                }
            } else if d.link != Link::Internal {
                if seen.contains(&d.file)
                    && (self.file_is_test[c.file] || !self.file_is_test[d.file])
                {
                    tiers[1].push(idx);
                } else if !self.headers[d.file] && !self.file_is_test[d.file] {
                    tiers[2].push(idx);
                }
            }
        }
        let tier = tiers.iter().find(|t| !t.is_empty())?;
        let first = *tier.first()?;
        if tier.len() > 1
            && (!facts.dependent.contains(&c.range)
                || !tier
                    .iter()
                    .all(|&id| self.ns_matches(&self.defs[id].ns, &self.defs[first].ns)))
        {
            return None;
        }
        Some((
            first,
            if self.defs[first].file == c.file {
                "same_file"
            } else {
                "external"
            },
        ))
    }

    /// The free function visible through the enclosing namespaces, using declarations and includes.
    fn free_fn(&self, c: &Call, seen: &FxHashSet<usize>) -> Option<(usize, &'static str)> {
        let (name, file, call_ns, qualifier) =
            (c.name.as_str(), c.file, c.ns.as_str(), c.qualifier.as_str());
        let all = self.free.get(name)?;
        if !qualifier.is_empty() {
            let q = qualifier.trim_start_matches("::");
            let mut targets: Vec<String> = Vec::new();
            if qualifier == "::" {
                targets.push(String::new());
            } else {
                let mut p = call_ns;
                loop {
                    targets.push(if p.is_empty() {
                        q.to_string()
                    } else {
                        format!("{p}::{q}")
                    });
                    if p.is_empty() {
                        break;
                    }
                    p = p.rsplit_once("::").map_or("", |x| x.0);
                }
            }
            for tns in &targets {
                let pool: Vec<usize> = all
                    .iter()
                    .copied()
                    .filter(|&d| self.ns_matches(&self.defs[d].ns, tns))
                    .collect();
                if !pool.is_empty() {
                    return self.pick_free(&pool, c, seen, false);
                }
            }
            // An outer namespace from a macro (e.g. `LIB_BEGIN_NAMESPACE`) is invisible to the parser: strip unknown
            // leading segments on external definitions only (never matching a same-file helper in another namespace).
            let segs: Vec<&str> = q.split("::").collect();
            for k in 1..=segs.len() {
                if !self.namespaces.contains(segs[k - 1]) {
                    let tail = segs[k..].join("::");
                    let pool: Vec<usize> = all
                        .iter()
                        .copied()
                        .filter(|&d| self.ns_matches(&self.defs[d].ns, &tail))
                        .collect();
                    if !pool.is_empty() {
                        return self.pick_free(&pool, c, seen, true);
                    }
                } else {
                    break;
                }
            }
            return None;
        }
        // Bare call: enclosing namespaces (innermost first), then `using ns::sym`, then `using namespace`, then global.
        let mut tiers: Vec<String> = Vec::new();
        let mut prefix = call_ns.to_string();
        loop {
            if !prefix.is_empty() {
                tiers.push(prefix.clone());
            }
            if let Some(used) = self.using_sym[file].get(&(prefix.clone(), name.to_string())) {
                for u in used {
                    if !tiers.contains(u) {
                        tiers.push(u.clone());
                    }
                }
            }
            for (in_ns, target) in &self.using_ns[file] {
                if in_ns == &prefix && !tiers.contains(target) {
                    tiers.push(target.clone());
                }
            }
            if prefix.is_empty() {
                break;
            }
            prefix = prefix.rsplit_once("::").map_or("", |x| x.0).to_string();
        }
        tiers.push(String::new());
        for tns in &tiers {
            let pool: Vec<usize> = all
                .iter()
                .copied()
                .filter(|&d| self.ns_matches(&self.defs[d].ns, tns))
                .collect();
            if !pool.is_empty() {
                return self.pick_free(&pool, c, seen, false);
            }
        }
        self.pick_free(all, c, seen, false)
    }

    /// Resolve a class name, following `using A = B;` / `typedef B A;` aliases up to 4 hops.
    fn resolve_class(&self, path: &str, scope: &str) -> Option<&str> {
        if let Some(k) = self.classes.resolve(path, scope) {
            return Some(k);
        }
        if is_std_qual(path) {
            return None;
        }
        let mut cur = path.trim_start_matches("::");
        for _ in 0..4 {
            let next = self
                .type_aliases
                .get(cur)
                .or_else(|| self.type_aliases.get(last_segment(cur)))?;
            if let Some(k) = self.classes.resolve(next, scope) {
                return Some(k);
            }
            cur = next.as_str();
        }
        None
    }

    /// What `T(..)`, `new T(..)` and `T x(..)` reach: the class `T`, as a call to a class is in TypeScript. Which of its
    /// constructors runs is not decided. Template specializations in the same file share the class key.
    fn construct(&self, path: &str, scope: &str) -> Option<(usize, &'static str)> {
        let key = self.resolve_class(path, scope)?;
        let defs = self.classes.keys.get(key)?;
        match defs[..] {
            [one] => Some((one, "class")),
            [first, ..]
                if defs
                    .iter()
                    .all(|&d| self.defs[d].file == self.defs[first].file) =>
            {
                Some((first, "class"))
            }
            _ => None,
        }
    }

    /// The class a written type names and whether it is `const`, as the declaration of `owner` reads it.
    /// Follows type aliases (`string_view` -> `basic_string_view`) so member calls resolve on the underlying class.
    fn named(&self, written: &str, owner: &str) -> Option<(&str, bool)> {
        let (plain, konst) = strip_const(written);
        if is_std_qual(plain) {
            return None;
        }
        let mut cur = plain.trim_start_matches("::");
        for _ in 0..4 {
            if let Some(next) = self
                .type_aliases
                .get(cur)
                .or_else(|| self.type_aliases.get(last_segment(cur)))
            {
                cur = next.as_str();
            } else {
                break;
            }
        }
        Some((self.resolve_class(cur, owner)?, konst))
    }

    /// The class a receiver spec leads to and whether the receiver is `const`, `None` when a step has no single answer.
    fn follow(&self, spec: &(Base, Vec<Step>), scope: &str) -> Option<(&str, bool)> {
        let mut cur: (&str, bool) = match &spec.0 {
            Base::Type(t) => self.named(t, scope)?,
            Base::Call(f) => self.call_result(None, f, scope)?,
            Base::Static(..) => return None,
        };
        for step in &spec.1 {
            cur = match step {
                Step::Field(f) => {
                    let (written, owner) = self.field_type(cur.0, f)?;
                    self.named(written, owner)?
                }
                Step::Call(m) => self.call_result(Some(cur), m, scope)?,
                Step::Try => return None,
            };
        }
        Some(cur)
    }

    /// What `m` returns when called on a `ty` (a method, else a class named `m` for `T(..)`, else the one free function).
    fn call_result(&self, ty: Option<(&str, bool)>, m: &str, scope: &str) -> Option<(&str, bool)> {
        if let Some((ty, konst)) = ty {
            let found = self.lookup(ty, m, None, Some(konst));
            if !found.is_empty() {
                return self.one_ret(&found);
            }
        }
        if let Some(key) = self.resolve_class(m, scope) {
            return Some((key, false));
        }
        self.one_ret(self.free.get(m)?)
    }

    /// The class all of `found` return.
    fn one_ret(&self, found: &[usize]) -> Option<(&str, bool)> {
        let mut rets: Vec<(&str, &str)> = Vec::new();
        for &d in found {
            let d = &self.defs[d];
            rets.push((d.ret.as_deref()?, d.owner.as_deref().unwrap_or("")));
        }
        rets.sort_unstable();
        rets.dedup();
        match rets[..] {
            [(ret, owner)] => self.named(ret, owner),
            _ => None,
        }
    }

    /// Follow visible macro wrappers, keeping the invocation as the reference site.
    /// Ambiguous redefinitions and cycles cannot choose a target.
    fn macro_assignment(&self, c: &Call, seen: &FxHashSet<usize>) -> Option<usize> {
        if c.member
            || c.decl
            || !c.qualifier.is_empty()
            || !self.macros.contains_key(c.name.as_str())
        {
            return None;
        }
        let mut stack = vec![c.name.as_str()];
        let mut visited = FxHashSet::default();
        let mut target = None;
        while let Some(name) = stack.pop() {
            if !visited.insert(name) {
                continue;
            }
            if visited.len() > 128 {
                return None;
            }
            let Some(defs) = self.macros.get(name) else {
                continue;
            };
            let mut visible = defs
                .iter()
                .filter(|(f, _)| *f == c.file || seen.contains(f));
            let Some((_, m)) = visible.next() else {
                continue;
            };
            if visible.next().is_some() {
                continue;
            }
            if let Some(ty) = &m.assign {
                let owner = self.resolve_class(ty, "")?;
                let d = self.method(owner, "operator=", Some(1), None)?;
                if target.is_some_and(|prev| prev != d) {
                    return None;
                }
                target = Some(d);
            }
            stack.extend(
                m.refs
                    .iter()
                    .map(String::as_str)
                    .filter(|r| self.macros.contains_key(r)),
            );
        }
        target
    }

    /// Dependent lookup sees an overload set before template substitution.
    /// Keep distinct visible signatures in the selected namespace, up to the point of use.
    pub(super) fn targets(&self, c: &Call, seen: &FxHashSet<usize>) -> Vec<(usize, &'static str)> {
        if let Some(d) = self.macro_assignment(c, seen) {
            return vec![(d, "macro_operator")];
        }
        let Some((id, rule)) = self.target(c, seen) else {
            return Vec::new();
        };
        let single = || vec![(id, rule)];
        if !matches!(rule, "same_file" | "external")
            || !self
                .facts
                .get(&c.file)
                .is_some_and(|f| f.dependent.contains(&c.range))
        {
            return single();
        }
        let first = &self.defs[id];
        let mut sigs = FxHashSet::default();
        let mut out = Vec::new();
        for &idx in &self.free[c.name.as_str()] {
            let d = &self.defs[idx];
            if (if d.file == c.file {
                d.range >= c.range
            } else {
                !seen.contains(&d.file) || d.link == Link::Internal
            }) || !self.ns_matches(&d.ns, &first.ns)
                || !self
                    .facts
                    .get(&d.file)
                    .is_some_and(|f| f.templates.contains(&d.range))
                || !sigs.insert(&d.overload)
            {
                continue;
            }
            out.push((idx, "template_overload"));
        }
        if out.len() > 1 { out } else { single() }
    }

    /// The definition a C++ call reaches, with the rule that linked it, or `None` when it is not decided.
    ///
    /// A declaration's own name goes to the definition when one exists. `new T(..)`, `T x(..)` and a base or
    /// field initialiser go to the class `T`. `a.f()` goes to the method `f` of the class `a` is declared as (or of its
    /// nearest base: a virtual call lands on the declaration the type shows), narrowed by argument count and, between
    /// overloads that differ in `const`, by the receiver; overloads of one arity abstain. A bare `f()` goes to the method
    /// of the classes around the call, else the free function in the file, else the one external one.
    fn target(&self, c: &Call, seen: &FxHashSet<usize>) -> Option<(usize, &'static str)> {
        if !c.decl && is_std_qual(&c.qualifier) {
            return None;
        }
        let args = c.args;
        let within: Vec<&str> = c
            .within
            .iter()
            .filter_map(|w| self.classes.resolve(w, ""))
            .collect();
        let scope = within.first().copied().unwrap_or("");
        let written = if c.qualifier.is_empty() || c.qualifier == "::" || c.decl {
            c.name.clone()
        } else {
            format!("{}::{}", c.qualifier, c.name)
        };
        if c.decl {
            let own = within.first().copied();
            if own.is_some_and(|o| last_segment(o) == c.name) {
                return self.construct(&c.name, scope);
            }
            let cands: Vec<usize> = match own {
                Some(o) => self.methods.get(o)?.get(c.name.as_str())?.clone(),
                None => self.free.get(c.name.as_str())?.clone(),
            };
            // Never link a declaration to itself (self-loops are false positives); link only to an out-of-line definition.
            let same: Vec<usize> = cands
                .iter()
                .copied()
                .filter(|&d| {
                    !self.defs[d].decl
                        && self.defs[d].overload == c.qualifier
                        && (own.is_some() || self.ns_matches(&self.defs[d].ns, &c.ns))
                })
                .collect();
            return match same[..] {
                [one] => Some((one, "declaration")),
                _ => None,
            };
        }
        if c.is_new {
            // A base class or a field's class in a constructor's initialiser list.
            if c.module_alias.as_deref() == Some("init") {
                if let Some(own) = within.first()
                    && let Some(&f) = self.field_defs.get(&(own.to_string(), c.name.as_str()))
                {
                    return Some((f, "field_init"));
                }
                if let Some(own) = within.first()
                    && let Some((t, owner)) = self.field_type(own, &c.name)
                {
                    return self.construct(strip_const(t).0, owner);
                }
            }
            return self.construct(&written, scope);
        }
        if c.member {
            if let Some(spec) = &c.recv
                && let Some((t, konst)) = self.follow(spec, scope)
            {
                return self
                    .method(t, &c.name, args, Some(konst))
                    .map(|d| (d, "receiver_type"));
            }
            // A receiver nothing declares (or whose type cannot be traced): the one method of that name in the project.
            return self
                .unique_method(&c.name, args)
                .map(|d| (d, "unique_method"));
        }
        if !c.qualifier.is_empty() {
            if let Some(key) = self.resolve_class(&c.qualifier, scope) {
                return self
                    .method(key, &c.name, args, None)
                    .map(|d| (d, "class_path"));
            }
            return self.free_fn(c, seen);
        }
        // Bare: a method of the classes around the call (innermost first), else a free function, else a class.
        let konst = c.recv.as_ref().and_then(|(b, _)| match b {
            Base::Type(t) => Some(strip_const(t).1),
            _ => None,
        });
        for cl in &within {
            if let Some(d) = self.method(cl, &c.name, args, konst) {
                return Some((d, "this_method"));
            }
            if let Some(&f) = self.field_defs.get(&(cl.to_string(), c.name.as_str())) {
                return Some((f, "this_method"));
            }
            if self.has_member(cl, &c.name) {
                return None;
            }
        }
        if let Some(hit) = self.free_fn(c, seen) {
            return Some(hit);
        }
        if self.free.contains_key(c.name.as_str()) {
            return None;
        }
        self.construct(&c.name, scope)
    }

    /// The method of that name when the project has exactly one (all of its overloads agree on one definition).
    fn unique_method(&self, name: &str, args: Option<usize>) -> Option<usize> {
        let all = self.by_method.get(name)?;
        match self.fit(all, args, None)[..] {
            [one] => Some(one),
            _ => None,
        }
    }
}

/// Clang's thread-safety annotations (`int n GUARDED_BY(mu);`, `void f() EXCLUSIVE_LOCKS_REQUIRED(mu) {`) read as a function
/// named like the macro: they are blanked, with their arguments.
const ANNOTATIONS: &[&str] = &[
    "GUARDED_BY",
    "PT_GUARDED_BY",
    "ACQUIRED_AFTER",
    "ACQUIRED_BEFORE",
    "EXCLUSIVE_LOCKS_REQUIRED",
    "SHARED_LOCKS_REQUIRED",
    "LOCKS_EXCLUDED",
    "LOCK_RETURNED",
    "EXCLUSIVE_LOCK_FUNCTION",
    "SHARED_LOCK_FUNCTION",
    "UNLOCK_FUNCTION",
    "EXCLUSIVE_TRYLOCK_FUNCTION",
    "SHARED_TRYLOCK_FUNCTION",
    "ASSERT_EXCLUSIVE_LOCK",
    "ASSERT_SHARED_LOCK",
];

fn blank_annotations(src: &[u8], out: &mut Option<Vec<u8>>) {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < src.len() {
        if !(word(src[i]) && (i == 0 || !word(src[i - 1]))) {
            i += 1;
            continue;
        }
        let start = i;
        while i < src.len() && word(src[i]) {
            i += 1;
        }
        if !src[start..i]
            .iter()
            .all(|b| b.is_ascii_uppercase() || *b == b'_')
            || !ANNOTATIONS.iter().any(|a| a.as_bytes() == &src[start..i])
        {
            continue;
        }
        let mut j = i;
        while j < src.len() && src[j].is_ascii_whitespace() {
            j += 1;
        }
        if src.get(j) != Some(&b'(') {
            continue;
        }
        let mut depth = 0usize;
        let mut k = j;
        while k < src.len() {
            match src[k] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        if k < src.len() {
            let buf = out.get_or_insert_with(|| src.to_vec());
            for b in &mut buf[start..=k] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
            i = k + 1;
        }
    }
}

/// `class EXPORT_MACRO Name {` reads as a function named `Name`: blank the macro (same length, so every position holds).
/// A macro here is an ALL-CAPS word of two or more characters between `class`, `struct` or `union` and the name that is
/// followed by `{` or a base list.
fn mask_classes(src: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0;
    while i < src.len() {
        if !(word(src[i]) && (i == 0 || !word(src[i - 1]))) {
            i += 1;
            continue;
        }
        let start = i;
        while i < src.len() && word(src[i]) {
            i += 1;
        }
        if !matches!(&src[start..i], b"class" | b"struct" | b"union") {
            continue;
        }
        let skip = |mut j: usize| {
            while j < src.len() && src[j].is_ascii_whitespace() {
                j += 1;
            }
            j
        };
        let read = |j: usize| {
            let mut k = j;
            while k < src.len() && word(src[k]) {
                k += 1;
            }
            k
        };
        let a = skip(i);
        let a_end = read(a);
        let b = skip(a_end);
        let b_end = read(b);
        let c = skip(b_end);
        let caps = a_end - a >= 2
            && src[a..a_end]
                .iter()
                .all(|&x| x.is_ascii_uppercase() || x.is_ascii_digit() || x == b'_');
        let name_follows = b_end > b
            && !src[b].is_ascii_digit()
            && &src[b..b_end] != b"final"
            && (src.get(c) == Some(&b'{')
                || (src.get(c) == Some(&b':') && src.get(c + 1) != Some(&b':'))
                || src[c..].starts_with(b"final"));
        if caps && a_end < b && name_follows {
            out.get_or_insert_with(|| src.to_vec())[a..a_end].fill(b' ');
        }
    }
    out.map_or(std::borrow::Cow::Borrowed(src), std::borrow::Cow::Owned)
}

/// Blank standalone ALL-CAPS macro lines (`LIB_BEGIN_EXPORT`, `LIB_BEGIN_NAMESPACE`, etc.) so they do not turn the
/// following `template` or `class` declaration into an `ERROR` node.
fn blank_macro_lines(src: &[u8], out: &mut Option<Vec<u8>>) {
    let mut i = 0;
    while i < src.len() {
        let line_start = i;
        while i < src.len() && src[i] != b'\n' {
            i += 1;
        }
        let line_end = i;
        if i < src.len() && src[i] == b'\n' {
            i += 1;
        }
        let trimmed = std::str::from_utf8(&src[line_start..line_end])
            .unwrap_or("")
            .trim();
        if is_all_caps_macro(trimmed) {
            let buf = out.get_or_insert_with(|| src.to_vec());
            for b in &mut buf[line_start..line_end] {
                if *b != b'\r' {
                    *b = b' ';
                }
            }
        }
    }
}

/// Libraries commonly prefix export and attribute macros with a project name.
/// Only recognize declaration markers, leaving calls and ordinary constants alone.
fn declaration_marker(token: &str) -> bool {
    is_all_caps_macro(token)
        && [
            "_FUNC",
            "_API",
            "_EXPORT",
            "_INLINE",
            "_CONSTEXPR",
            "_CONSTEXPR_CHAR_TRAITS",
            "_NORETURN",
            "_NODISCARD",
            "_MUST_USE_RESULT",
        ]
        .iter()
        .any(|suffix| {
            token
                .trim_end_matches('_')
                .trim_end_matches(|c: char| c.is_ascii_digit())
                .ends_with(suffix)
        })
}

fn blank_decl_macros(src: &[u8], out: &mut Option<Vec<u8>>) {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < src.len() {
        if !(word(src[i]) && (i == 0 || !word(src[i - 1]))) {
            i += 1;
            continue;
        }
        let start = i;
        while i < src.len() && word(src[i]) {
            i += 1;
        }
        let tok = std::str::from_utf8(&src[start..i]).unwrap_or("");
        if declaration_marker(tok)
            && src[i..]
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            let buf = out.get_or_insert_with(|| src.to_vec());
            buf[start..i].fill(b' ');
        }
    }
}

/// The source as the grammar reads it: annotation macros, standalone macro lines, declaration-prefix macros and export
/// macros blanked, every position kept.
pub(super) fn mask(src: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let mut out: Option<Vec<u8>> = None;
    blank_annotations(src, &mut out);
    blank_macro_lines(src, &mut out);
    blank_decl_macros(src, &mut out);
    match out {
        Some(buf) => std::borrow::Cow::Owned(mask_classes(&buf).into_owned()),
        None => mask_classes(src),
    }
}
