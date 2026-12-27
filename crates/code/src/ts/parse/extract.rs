#[cfg(test)]
use super::Compiled;
use super::{
    LangQueries, MacroFn, Query, Worker, class_fields, class_supers, enclosing_classes,
    has_enclosing_ts_fn, head, impl_names_a_path, impl_owner, in_anonymous,
    is_dom_event_handler_assign, java_fields, java_supers, py_callable_fields, py_value_defs,
    receiver, receiver_dyn, receiver_java, rust_extra_and_trait_links, rust_is_test_def,
    rust_macro_closures, rust_tuple_variants, rust_use_orig_name, ts_callable_and_generic,
    ts_const_defs, ts_decorated_span, ts_infer_new_return, ts_resolve_type_param,
};
use crate::ts::{
    Base, Call, Def, FieldSpec, FileFacts, Lang, bindings, c, cpp, macro_calls, py_module_name,
    python_all, python_imports, qualifier, range, reexport_of, truncate_sig,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use streaming_iterator::StreamingIterator;
use tree_sitter::Node;

pub(in crate::ts) const MAX_AST_DEPTH: usize = 512;

/// Iterative (heap-free, stack-safe) check that no node sits more than `limit` levels below `root`.
pub(in crate::ts) fn ast_depth_exceeds(root: Node<'_>, limit: usize) -> bool {
    let mut cursor = root.walk();
    let mut depth = 0usize;
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            if depth > limit {
                return true;
            }
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
            depth -= 1;
        }
    }
}

/// Extract and truncate the first line of `bytes` without UTF-8 validating the entire body.
pub(in crate::ts) fn first_line_sig(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(bytes.len());
    let line = bytes[..end].strip_suffix(b"\r").unwrap_or(&bytes[..end]);
    std::str::from_utf8(line)
        .ok()
        .map_or_else(String::new, |s| truncate_sig(s.trim()))
}

/// Check `has_word` on raw bytes without allocating on valid UTF-8.
pub(in crate::ts) fn bytes_has_word(bytes: &[u8], name: &str) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(s) => has_word(s, name),
        Err(_) => has_word(&String::from_utf8_lossy(bytes), name),
    }
}

fn contains_star_as(text: &str, bound: &str) -> bool {
    text.match_indices("* as ")
        .any(|(i, _)| text[i + 5..].starts_with(bound))
}

/// What the parser reads from one file alone, before any link across files is made. It depends only on the file's bytes
/// (and, for Rust, on the project's closure-taking macros), so `sync` keeps it per file and content hash (#416).
#[cfg(test)]
pub(in crate::ts) fn extract(
    l: &Lang,
    src: &[u8],
    w: &mut Worker,
    compiled: &Compiled,
    rust_fields: Option<&Query>,
    closure_macros: &FxHashMap<String, bool>,
) -> FileFacts {
    extract_with_queries(l, src, w, compiled.get(l), rust_fields, closure_macros)
}

#[cfg(test)]
pub(in crate::ts) fn extract_with_queries(
    l: &Lang,
    src: &[u8],
    w: &mut Worker,
    queries: Option<&LangQueries>,
    rust_fields: Option<&Query>,
    closure_macros: &FxHashMap<String, bool>,
) -> FileFacts {
    extract_with_tree(l, src, None, w, queries, rust_fields, closure_macros)
}

pub(in crate::ts) fn extract_with_tree(
    l: &Lang,
    src: &[u8],
    pre_tree: Option<tree_sitter::Tree>,
    w: &mut Worker,
    queries: Option<&LangQueries>,
    rust_fields: Option<&Query>,
    closure_macros: &FxHashMap<String, bool>,
) -> FileFacts {
    let mut out = FileFacts::default();
    // Per-class fields, (class, field) -> declarations/assignments: one step of a receiver chain (`self.store.save()`).
    let mut raw_fields: FxHashMap<(String, String), Vec<FieldSpec>> = FxHashMap::default();
    // Every field name declared or assigned on a class, including untyped ones, so it hides an inherited method.
    let mut field_names: FxHashSet<(String, String)> = FxHashSet::default();
    // Inheritance: class -> the types a class or interface extends or implements.
    let mut supers: FxHashMap<String, Vec<String>> = FxHashMap::default();
    let Some((lang, tags, imp, reexp)) = queries else {
        return out;
    };
    if !w.load(*l, lang) {
        return out;
    }
    // C++: an export macro between `class` and its name hides the class from the grammar.
    let masked = (*l == Lang::Cpp).then(|| cpp::mask(src));
    let src = masked.as_deref().unwrap_or(src);
    let Some(tree) = pre_tree.or_else(|| w.parser.parse(src, None)) else {
        return out;
    };
    if ast_depth_exceeds(tree.root_node(), MAX_AST_DEPTH) {
        return out;
    }
    // A closure-taking test macro's invocations, parsed as the Rust they stand for (#413).
    let mut tree = tree;
    let mut macro_fns: Vec<MacroFn> = Vec::new();
    let rewritten: Vec<u8>;
    let src = match rust_macro_closures(&mut w.parser, *l, &tree, src, closure_macros) {
        Some((t, buf, f)) => {
            if ast_depth_exceeds(t.root_node(), MAX_AST_DEPTH) {
                return out;
            }
            (tree, rewritten, macro_fns) = (t, buf, f);
            rewritten.as_slice()
        }
        None => src,
    };
    // `m!(name, |..| body)` defines the function `name`, where a compiler's index defines it too.
    for m in &macro_fns {
        let mut def = Def::new(
            m.name.clone(),
            "function",
            m.name_range,
            m.span,
            format!("fn {}()", m.name),
        );
        def.is_test = m.is_test;
        out.defs.push(def);
    }
    if *l == Lang::Rust {
        for (variant, owner) in rust_tuple_variants(tree.root_node(), src) {
            let Some(name) = variant.child_by_field_name("name") else {
                continue;
            };
            let text = name.utf8_text(src).unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            let mut def = Def::new(
                text.into(),
                "type",
                range(&name),
                range(&variant),
                truncate_sig(variant.utf8_text(src).unwrap_or("").trim()),
            );
            def.owner = Some(owner);
            def.variant = true;
            out.defs.push(def);
        }
    }
    let names = tags.capture_names();
    let mut seen = FxHashSet::default();
    let mut it = w.cursor.matches(tags, tree.root_node(), src);
    while let Some(m) = it.next() {
        let mut name = None;
        let mut role = None;
        for c in m.captures() {
            let cap = names[c.index as usize];
            if cap == "name" {
                name = Some(c.node);
            } else if cap.starts_with("definition.")
                || cap.starts_with("reference.call")
                // Java tags its `new` too, and keeps ignoring it.
                || (cap == "reference.class" && matches!(l, Lang::Ts | Lang::Tsx | Lang::Js))
            {
                role = Some((cap, c.node));
            }
        }
        let (Some(n), Some((cap, node))) = (name, role) else {
            continue;
        };
        let Ok(text) = n.utf8_text(src) else { continue };
        if text.trim().is_empty() {
            continue;
        }
        if cap.starts_with("definition.") {
            if !seen.insert(node.id()) {
                continue; // Rust methods match both `definition.method` and `definition.function`
            }
            if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js)
                && (has_enclosing_ts_fn(node) || is_dom_event_handler_assign(node, text))
            {
                continue;
            }
            let kind = match cap {
                "definition.function" | "definition.method" | "definition.constructor" => {
                    "function"
                }
                // `mod store;`: a module is a path step, never the owner of `Type::f()`.
                "definition.module" => "module",
                "definition.constant" => "value",
                _ => "type",
            };
            let signature = first_line_sig(&src[node.start_byte()..node.end_byte()]);
            let mut qualified_owner = false;
            let (owner, ret) = if kind == "function" && *l != Lang::Go {
                // The `impl`, trait or class whose body holds this function (a Python decorator wraps it once).
                let owner = node
                    .parent()
                    .and_then(|p| match p.kind() {
                        "decorated_definition" => p.parent(),
                        _ => Some(p),
                    })
                    .filter(|p| {
                        matches!(
                            p.kind(),
                            "declaration_list"
                                | "block"
                                | "class_body"
                                | "interface_body"
                                | "object_type"
                        )
                    })
                    .and_then(|p| p.parent())
                    .inspect(|p| qualified_owner = *l == Lang::Rust && impl_names_a_path(p, src))
                    .and_then(|p| owner_name(&p, src))
                    // `{ getPath: () => .. }` and `Deno.upgradeWebSocket = () => ..` bind no name: a member of no
                    // known type, so a bare call never reaches them (hono, 18 Nov 2026).
                    .or_else(|| {
                        let member = node.kind() == "pair"
                            || node
                                .child_by_field_name("left")
                                .is_some_and(|x| x.kind() == "member_expression");
                        member.then(String::new)
                    });
                let ret = node
                    .child_by_field_name(if *l == Lang::Java {
                        "type"
                    } else {
                        "return_type"
                    })
                    .and_then(|r| r.utf8_text(src).ok())
                    .map(|r| r.trim_start_matches(':').trim())
                    .map(|r| {
                        let resolved = if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) {
                            let r = if r == "this" { "Self" } else { r };
                            ts_resolve_type_param(node, r, src).unwrap_or_else(|| r.to_string())
                        } else if *l == Lang::Python && (r == "Self" || r.ends_with(".Self")) {
                            "Self".to_string()
                        } else {
                            r.to_string()
                        };
                        owner
                            .as_deref()
                            .map_or(resolved.clone(), |o| swap_self(&resolved, o))
                    })
                    .or_else(|| {
                        matches!(l, Lang::Ts | Lang::Tsx | Lang::Js)
                            .then(|| ts_infer_new_return(node, src))
                            .flatten()
                    });
                (owner, ret)
            } else {
                (None, None)
            };
            let span = if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js)
                && matches!(node.kind(), "method_definition" | "function_declaration")
            {
                ts_decorated_span(&node, text, src)
            } else {
                range(
                    &node
                        .parent()
                        .filter(|p| *l == Lang::Python && p.kind() == "decorated_definition")
                        .unwrap_or(node),
                )
            };
            let mut def = Def::new(
                text.into(),
                kind,
                range(&n),
                // A decorated Python or TS definition holds its decorators, as a compiler's index does: `@app.route("/")` /
                // `@Get('cookies')` is a call the decorated function makes, not one of the code around it (#411).
                span,
                signature,
            );
            def.owner = owner;
            def.ret = ret;
            def.arity = java_arity(node, *l);
            def.is_test = *l == Lang::Rust && kind == "function" && rust_is_test_def(node, src);
            def.ctor = cap == "definition.constructor";
            def.class = if *l == Lang::Rust {
                node.kind() == "struct_item"
                    && node
                        .child_by_field_name("body")
                        .is_some_and(|b| b.kind() == "ordered_field_declaration_list")
            } else {
                cap == "definition.class"
            };
            def.qualified_owner = qualified_owner;
            out.defs.push(def);
        } else if cap == "reference.class" {
            // `new X(..)` is a call to the class `X` (#405). The TypeScript and JavaScript queries both tag it; only a plain
            // name counts (`new ns.X()` has a qualifier to resolve), and it is read once.
            if n.kind() == "identifier" && seen.insert(n.id()) {
                let mut call = Call::new(text.into(), String::new(), range(&n));
                call.is_new = true;
                out.calls.push(call);
            }
        } else if macro_fns.iter().any(|m| m.macro_at == n.start_byte()) {
            // The macro's own name, now a call of the closure's function: not a call of a function `m`.
        } else if node.kind() != "macro_invocation" {
            // The JavaScript query tags `obj.f(x)` on its arguments; the call is their parent.
            let node = if matches!(node.kind(), "arguments" | "argument_list") {
                node.parent().unwrap_or(node)
            } else {
                node
            };
            // A Rust macro (`env!`, `write!`) is not a call to a function of that name.
            let (qualifier, member) = qualifier(&node, &n, src);
            let f = node.child_by_field_name("function");
            let recv = if member || (*l == Lang::Java && qualifier.is_empty()) {
                match l {
                    Lang::Rust => f
                        .and_then(|f| f.child_by_field_name("value"))
                        .and_then(|v| receiver(v, src, 0)),
                    Lang::Python | Lang::Ts | Lang::Tsx | Lang::Js => f
                        .and_then(|f| f.child_by_field_name("object"))
                        .and_then(|v| receiver_dyn(v, src, 0)),
                    Lang::Java => node
                        .child_by_field_name("object")
                        .and_then(|v| receiver_java(v, src, 0))
                        // A bare call is a call on `this`.
                        .or_else(|| {
                            (!member && !in_anonymous(node))
                                .then(|| (Base::Type("Self".into()), vec![]))
                        }),
                    _ => None,
                }
                .and_then(|(b, s)| {
                    // `Self` and `self` mean the impl the call sits in.
                    let o = impl_owner(&node, src);
                    Some((swap_self_base(b, o.as_deref())?, s))
                })
            } else {
                None
            };
            let qualifier_is_empty = qualifier.is_empty();
            let mut call = Call::new(text.into(), qualifier.clone(), range(&n));
            call.member = member;
            call.recv = recv;
            call.args = (*l == Lang::Java)
                .then(|| {
                    node.child_by_field_name("arguments")
                        .map(|a| a.named_child_count())
                })
                .flatten();
            if *l == Lang::Java && !member && qualifier_is_empty {
                call.within = enclosing_classes(node, src);
            } else if *l == Lang::Rust {
                if ["self", "Self"].contains(&qualifier.as_str())
                    && let Some(o) = impl_owner(&node, src)
                {
                    call.within = vec![o];
                }
                if !member
                    && let Some(path_node) = f.and_then(|x| x.child_by_field_name("path"))
                    && let Ok(p) = path_node.utf8_text(src)
                    && p.contains("::")
                {
                    call.module_alias = Some(p.to_string());
                }
            }
            if *l == Lang::Python && member {
                call.module_alias = f
                    .and_then(|f| f.child_by_field_name("object"))
                    .and_then(|o| py_module_name(o, src));
            }
            out.calls.push(call);
        } else if *l == Lang::Rust {
            // A macro's arguments are an unparsed token tree: `f(..)` and `a::f(..)` inside them are calls (#197).
            for (name, qualifier) in macro_calls(node, src) {
                let mut call = Call::new(
                    name.utf8_text(src).unwrap_or_default().into(),
                    qualifier,
                    range(&name),
                );
                call.in_macro = true;
                out.calls.push(call);
            }
        }
    }
    if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) {
        ts_const_defs(tree.root_node(), src, &mut out.defs);
        ts_callable_and_generic(
            tree.root_node(),
            src,
            matches!(l, Lang::Ts | Lang::Tsx),
            &mut out.defs,
            &mut out.calls,
        );
    }
    if *l == Lang::Python {
        py_callable_fields(tree.root_node(), src, &mut out.defs);
        py_value_defs(tree.root_node(), src, &mut out.defs);
    }
    if *l == Lang::Rust {
        rust_extra_and_trait_links(tree.root_node(), src, &mut out);
    }
    if *l == Lang::C {
        c::extract(tree.root_node(), src, &mut out);
    }
    if *l == Lang::Cpp {
        cpp::extract(
            tree.root_node(),
            src,
            &mut out,
            &mut raw_fields,
            &mut field_names,
            &mut supers,
        );
    }
    if let (Lang::Rust, Some(q)) = (l, rust_fields) {
        let mut it = w.cursor.matches(q, tree.root_node(), src);
        while let Some(m) = it.next() {
            let t: Vec<&str> = m
                .captures()
                .iter()
                .map(|c| c.node.utf8_text(src).unwrap_or(""))
                .collect();
            if let [s, f, ty] = t[..] {
                let key = (s.to_string(), f.to_string());
                field_names.insert(key.clone());
                raw_fields
                    .entry(key)
                    .or_default()
                    .push(FieldSpec::Explicit(swap_self(ty, s)));
            }
        }
    }
    if matches!(
        l,
        Lang::Python | Lang::Ts | Lang::Tsx | Lang::Js | Lang::Java
    ) {
        let found = if *l == Lang::Java {
            java_fields(tree.root_node(), src)
        } else {
            class_fields(tree.root_node(), src)
        };
        let sup = if *l == Lang::Java {
            java_supers(tree.root_node(), src)
        } else {
            class_supers(tree.root_node(), src)
        };
        for (class, s) in sup {
            supers.entry(class).or_default().push(s);
        }
        for (s, f, spec) in found {
            let key = (s, f);
            field_names.insert(key.clone());
            if let Some(spec) = spec {
                raw_fields.entry(key).or_default().push(spec);
            }
        }
    }
    if *l == Lang::Python {
        out.py_all = python_all(tree.root_node(), src);
    }
    let mut rust_aliases: FxHashMap<String, (String, bool)> = FxHashMap::default();
    let mut it = w.cursor.matches(imp, tree.root_node(), src);
    while let Some(m) = it.next() {
        for c in m.captures() {
            // At the top of the file: the import (or Rust's `use` around its argument) sits right under the root.
            let mut p = c.node.parent();
            while let Some(x) = p.filter(|x| x.kind() == "use_declaration") {
                p = x.parent();
            }
            let top = p.is_some_and(|x| x.parent().is_none());
            if *l == Lang::Python {
                out.py_imports.extend(python_imports(c.node, src));
            }
            if let Ok(text) = c.node.utf8_text(src) {
                for (bound, module) in bindings(*l, text) {
                    if top {
                        out.top_imports.insert(bound.clone());
                    }
                    if contains_star_as(text, &bound) {
                        out.namespaces.insert(bound.clone());
                    }
                    // One name imported from two modules (in different scopes of a file) has no single identity.
                    // An alias (`use a::Other as Builder`) records the original name in `rust_links` for Rust.
                    if *l == Lang::Rust {
                        let other_module = out.imports.get(&bound).is_some_and(|m| *m != module);
                        if let Some(orig) = rust_use_orig_name(text, &bound) {
                            let val = format!("{module}::{orig}");
                            let conflict = match rust_aliases.get_mut(&bound) {
                                Some((first, multi)) => {
                                    if *first != val {
                                        *multi = true;
                                    }
                                    *multi
                                }
                                None => {
                                    rust_aliases.insert(bound.clone(), (val.clone(), false));
                                    other_module
                                }
                            };
                            if conflict {
                                out.conflicting.insert(bound.clone());
                            }
                            out.rust_links.push((format!("\0alias\0{bound}"), val));
                        } else if other_module || rust_aliases.contains_key(&bound) {
                            out.conflicting.insert(bound.clone());
                        }
                    }
                    out.imports.insert(bound, module);
                }
            }
        }
    }
    if let Some(q) = reexp {
        let mut it = w.cursor.matches(q, tree.root_node(), src);
        while let Some(m) = it.next() {
            for c in m.captures() {
                out.reexports.extend(reexport_of(c.node, src));
            }
        }
    }
    out.defs.retain(|d| !d.name.trim().is_empty());
    out.raw_fields = raw_fields
        .into_iter()
        .map(|((class, field), specs)| (class, field, specs))
        .collect();
    out.field_names = field_names.into_iter().collect();
    out.supers = supers.into_iter().collect();
    out
}

pub(in crate::ts) type SmallIdx = SmallVec<[usize; 8]>;

/// Java overloads: of several definitions of one name, those taking as many parameters as the call has arguments. Abstains
/// (keeps them all) when the count is unknown or one of them is varargs, and leaves a single definition alone.
pub(in crate::ts) fn narrow(defs: &[Def], v: &[usize], args: Option<usize>) -> SmallIdx {
    match args {
        Some(n) if v.len() > 1 && v.iter().all(|&d| defs[d].arity.is_some()) => v
            .iter()
            .copied()
            .filter(|&d| defs[d].arity == Some(n))
            .collect(),
        _ => SmallIdx::from_slice(v),
    }
}

/// A Java method's parameter count (`None` when it is varargs or not Java).
pub(in crate::ts) fn java_arity(node: Node, l: Lang) -> Option<usize> {
    if l != Lang::Java {
        return None;
    }
    let params = node.child_by_field_name("parameters")?;
    let mut c = params.walk();
    let kinds: SmallVec<[&str; 8]> = params.named_children(&mut c).map(|p| p.kind()).collect();
    (!kinds.contains(&"spread_parameter"))
        .then(|| kinds.iter().filter(|k| **k == "formal_parameter").count())
}

/// Per-item pre-indexed local bindings for O(item_bytes + bare_calls) `binds_locally` queries.
pub(in crate::ts) struct LocalBindings {
    /// Earliest byte offset (`name_end + min_suf_len`) where each exact-delimited name is bound.
    by_name: FxHashMap<String, usize>,
    /// `(ident_start, end_after_suf)` pairs for ` := ` bindings, where the original rule allows suffix matches.
    walrus: Vec<(usize, usize)>,
}

impl LocalBindings {
    pub(in crate::ts) fn build(text: &str, from: usize, item_end: usize) -> Self {
        let mut by_name: FxHashMap<String, usize> = FxHashMap::default();
        let mut walrus: Vec<(usize, usize)> = Vec::new();
        let slice = &text[from..item_end];
        let mut record = |name: &str, end_pos: usize| {
            if name.is_empty() {
                return;
            }
            let abs_end = from + end_pos;
            by_name
                .entry(name.to_string())
                .and_modify(|e| {
                    if abs_end < *e {
                        *e = abs_end;
                    }
                })
                .or_insert(abs_end);
        };
        let bytes = slice.as_bytes();
        // Record `walrus` (` := `) sites.
        for (i, _) in slice.match_indices(" := ") {
            let mut s = i;
            while s > 0 && !matches!(bytes[s - 1], b' ' | b'\t' | b'\n' | b'\r' | b',' | b';') {
                s -= 1;
            }
            while s < i && !slice.is_char_boundary(s) {
                s += 1;
            }
            walrus.push((from + s, from + i + 4));
        }
        // Record `pre` keyword bindings: `let `, `let mut `, `const `, `var `.
        for kw in ["let mut ", "let ", "const ", "var "] {
            for (i, _) in slice.match_indices(kw) {
                let start = i + kw.len();
                let rest = &slice[start..];
                let end_rel = if kw == "let mut " {
                    rest.find(' ')
                } else {
                    rest.find([' ', '='])
                };
                if let Some(rel) = end_rel {
                    record(&rest[..rel], start + rel + 1);
                }
            }
        }
        // Record ` = ` bindings preceded by `' '` (exact word).
        for (i, _) in slice.match_indices(" = ") {
            let pre = &slice[..i];
            if let Some(ws) = pre.rfind(' ') {
                let name = &pre[ws + 1..];
                if !name.is_empty() {
                    record(name, i + 3);
                }
            }
        }
        // Record `(` and `, ` parameter bindings followed by `:`, `,`, or `)`.
        for (i, b) in bytes.iter().enumerate() {
            let (start, allow_arrow) = if *b == b'(' {
                (i + 1, true)
            } else if *b == b',' && bytes.get(i + 1) == Some(&b' ') {
                (i + 2, true)
            } else {
                continue;
            };
            let rest = &slice[start..];
            if let Some(rel) = rest.find([':', ',', ')', ' ', '\n', '(', ';']) {
                let ch = rest.as_bytes()[rel];
                if matches!(ch, b':' | b',' | b')') {
                    record(&rest[..rel], start + rel + 1);
                } else if allow_arrow && rest[rel..].starts_with(" =>") {
                    record(&rest[..rel], start + rel + 3);
                }
            }
        }
        // Record `async x =>` arrow bindings.
        for (i, _) in slice.match_indices("async ") {
            let start = i + 6;
            let rest = &slice[start..];
            let trimmed_start = rest.len() - rest.trim_start().len();
            let ns = start + trimmed_start;
            if let Some(rel) = slice[ns..].find(" =>") {
                let candidate = &slice[ns..ns + rel];
                if !candidate.contains([' ', '\t', '\n', '\r', '(', ')', '{', '}', ';', ',']) {
                    record(candidate, ns + rel + 3);
                }
            }
        }
        // Record `|x|` and `|x,` closure bindings.
        for (i, _) in slice.match_indices('|') {
            let start = i + 1;
            if let Some(rel) = slice[start..].find(['|', ',', ' ', '\n']) {
                let ch = slice.as_bytes()[start + rel];
                if matches!(ch, b'|' | b',') {
                    record(&slice[start..start + rel], start + rel + 1);
                }
            }
        }
        Self { by_name, walrus }
    }

    pub(in crate::ts) fn is_bound(&self, text: &str, name: &str, call_end: usize) -> bool {
        if self
            .by_name
            .get(name)
            .is_some_and(|&min_end| min_end <= call_end)
        {
            return true;
        }
        if !self.walrus.is_empty() {
            for &(ws, we) in &self.walrus {
                if we > call_end {
                    break;
                }
                if text[ws..we - 4].ends_with(name) {
                    return true;
                }
            }
        }
        false
    }
}

pub(in crate::ts) fn binds_locally(
    text: &str,
    starts: &[usize],
    defs: &[Def],
    mine: &[usize],
    c: &Call,
) -> bool {
    let Some(item) = mine
        .iter()
        .map(|&d| &defs[d])
        .filter(|d| d.span[0] <= c.range[0] && c.range[0] <= d.span[2])
        .min_by_key(|d| d.span[2] - d.span[0])
    else {
        return false;
    };
    let at = |line: i32| starts.get(line as usize).copied().unwrap_or(text.len());
    // Up to the call itself: a binding later on its line, or after it, does not bind the call.
    let mut end = (at(c.range[0]) + c.range[1].max(0) as usize).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let from = at(item.span[0]).min(end);
    let before = &text[from..end];
    let n = c.name.as_str();
    if n.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = before[start..].find(n) {
        let pos = start + rel;
        let pre = &before[..pos];
        let suf = &before[pos + n.len()..];
        let matched = suf.starts_with(" := ")
            || (pre.ends_with("let ") && (suf.starts_with(' ') || suf.starts_with('=')))
            || (pre.ends_with("let mut ") && suf.starts_with(' '))
            || (pre.ends_with("const ") && (suf.starts_with(' ') || suf.starts_with('=')))
            || (pre.ends_with("var ") && (suf.starts_with(' ') || suf.starts_with('=')))
            || (pre.ends_with(' ') && suf.starts_with(" = "))
            || (pre.ends_with('(')
                && (suf.starts_with(':') || suf.starts_with(',') || suf.starts_with(')')))
            || (pre.ends_with(", ")
                && (suf.starts_with(':') || suf.starts_with(')') || suf.starts_with(',')))
            || (suf.starts_with(" =>")
                && (pre.ends_with('(') || pre.ends_with(", ") || pre.ends_with("async ")))
            || (suf.starts_with(" =>") && pre.ends_with(' ') && pre.trim_end().ends_with("async"))
            || (pre.ends_with('|') && (suf.starts_with('|') || suf.starts_with(',')));
        if matched {
            return true;
        }
        let step = before[pos..].chars().next().map_or(1, char::len_utf8);
        start = pos + step;
    }
    false
}

/// The type an `impl` block is for (`impl<T> Trait for Store<T>` -> `Store`), or a trait's name.
pub(in crate::ts) fn owner_name(item: &Node, src: &[u8]) -> Option<String> {
    let field = match item.kind() {
        "impl_item" => "type",
        "trait_item"
        | "class_definition"
        | "class_declaration"
        | "abstract_class_declaration"
        | "class"
        | "record_declaration"
        | "enum_declaration"
        | "interface_declaration" => "name",
        _ => return None,
    };
    Some(head(item.child_by_field_name(field)?.utf8_text(src).ok()?))
}

pub(in crate::ts) fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte offsets where `w` occurs as a whole word in `t`.
pub(in crate::ts) fn word_at(t: &str, w: &str) -> Vec<usize> {
    t.match_indices(w)
        .filter(|(i, _)| {
            !t[..*i].chars().next_back().is_some_and(is_ident)
                && !t[i + w.len()..].chars().next().is_some_and(is_ident)
        })
        .map(|(i, _)| i)
        .collect()
}

pub(in crate::ts) fn has_word(t: &str, w: &str) -> bool {
    t.match_indices(w).any(|(i, _)| {
        !t[..i].chars().next_back().is_some_and(is_ident)
            && !t[i + w.len()..].chars().next().is_some_and(is_ident)
    })
}

pub(in crate::ts) fn swap_self(t: &str, owner: &str) -> String {
    let mut out = t.to_string();
    for i in word_at(t, "Self").into_iter().rev() {
        out.replace_range(i..i + 4, owner);
    }
    out
}

pub(in crate::ts) fn swap_self_base(b: Base, owner: Option<&str>) -> Option<Base> {
    let fix = |t: String| match owner {
        Some(o) => Some(swap_self(&t, o)),
        None => (!has_word(&t, "Self")).then_some(t),
    };
    Some(match b {
        Base::Type(t) => Base::Type(fix(t)?),
        Base::Static(t, f) => Base::Static(fix(t)?, f),
        b @ Base::Call(_) => b,
    })
}

pub(in crate::ts) fn assigns(t: &str, name: &str) -> bool {
    t.match_indices(name).any(|(i, _)| {
        if t[..i].chars().next_back().is_some_and(is_ident)
            || t[i + name.len()..].chars().next().is_some_and(is_ident)
        {
            return false;
        }
        let after = t[i + name.len()..].trim_start();
        (after.starts_with('=') && !after.starts_with("=="))
            || after
                .strip_prefix(['+', '-', '*', '/', '|', '&', '%', '^'])
                .is_some_and(|r| r.starts_with('='))
    })
}

pub(in crate::ts) fn binding<'a>(
    s: Node<'a>,
    name: &str,
    src: &[u8],
) -> Option<(Option<String>, Option<Node<'a>>)> {
    let decl = |d: Node<'a>, value: &str| {
        let ty = d
            .child_by_field_name("type")
            .and_then(|t| t.utf8_text(src).ok())
            .map(|t| t.trim_start_matches(':').trim().to_string());
        (ty, d.child_by_field_name(value))
    };
    match s.kind() {
        "expression_statement" => {
            let a = s.named_child(0).filter(|a| a.kind() == "assignment")?;
            let left = a.child_by_field_name("left")?;
            (left.kind() == "identifier" && left.utf8_text(src).ok()? == name)
                .then(|| decl(a, "right"))
        }
        "lexical_declaration" | "variable_declaration" => {
            let mut c = s.walk();
            let d = s.named_children(&mut c).find(|d| {
                d.kind() == "variable_declarator"
                    && d.child_by_field_name("name")
                        .and_then(|n| n.utf8_text(src).ok())
                        == Some(name)
            })?;
            Some(decl(d, "value"))
        }
        _ => None,
    }
}

/// The annotation of parameter `name`, if it has one.
pub(in crate::ts) fn param_type(params: Node, name: &str, src: &[u8]) -> Option<String> {
    let text = |n: Option<Node>| n.and_then(|n| n.utf8_text(src).ok());
    let mut c = params.walk();
    let p = params.named_children(&mut c).find(|p| {
        let n = p
            .child_by_field_name("name")
            .or_else(|| p.child_by_field_name("pattern"))
            .or_else(|| {
                (p.kind() == "typed_parameter")
                    .then(|| p.named_child(0))
                    .flatten()
            })
            .or(Some(*p));
        text(n) == Some(name)
    })?;
    Some(
        text(p.child_by_field_name("type"))?
            .trim_start_matches(':')
            .trim()
            .to_string(),
    )
}

/// Whether `t` may assign `name`: `name =` (not `==`), `name +=`, `name:`, `for name`, `as name`, `let/const/var name`.
pub(in crate::ts) fn rebinds(t: &str, name: &str) -> bool {
    t.match_indices(name).any(|(i, _)| {
        if t[..i].chars().next_back().is_some_and(is_ident)
            || t[i + name.len()..].chars().next().is_some_and(is_ident)
        {
            return false;
        }
        let after = t[i + name.len()..].trim_start();
        let before = t[..i].trim_end();
        (!before.ends_with('.')
            && ((after.starts_with('=') && !after.starts_with("=="))
                || (after.starts_with(':')
                    && !["with", "if", "elif", "while", "except", "return", "yield"]
                        .iter()
                        .any(|w| before.ends_with(w)))
                || after
                    .strip_prefix(['+', '-', '*', '/', '|', '&', '%'])
                    .is_some_and(|r| r.starts_with('='))
                || after.starts_with(',')))
            || [
                "for", "as", "let", "const", "var", "def", "class", "import", ",",
            ]
            .iter()
            .any(|w| before.ends_with(w))
    })
}
