use super::{
    FactsCache, Lang, MAX_AST_DEPTH, PARSE_STACK, Parser, ast_depth_exceeds, declared,
    first_line_sig, impl_owner, owner_name, parse_threads, rust_attr_is_cfg_test,
    rust_preceding_attr_matches, swap_self, swap_self_base,
};
use crate::ts::{Base, Call, Def, FileFacts, Step, macro_calls, range};
use rustc_hash::FxHashMap;
use std::sync::OnceLock;
use tree_sitter::{Node, Tree};

fn has_macro_rules(src: &[u8]) -> bool {
    static FINDER: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();
    match FINDER.get_or_init(|| aho_corasick::AhoCorasick::new([b"macro_rules!"]).ok()) {
        Some(ac) => ac.is_match(src),
        None => src.windows(12).any(|w| w == b"macro_rules!"),
    }
}

/// Fused single-pass Rust AST walk collecting both `rust_trait_links` and `rust_extra_extract` results
/// in their exact original insertion order (`trait_links` before `extra` links).
pub(in crate::ts) fn rust_extra_and_trait_links(root: Node, src: &[u8], out: &mut FileFacts) {
    let text = |n: Node| n.utf8_text(src).ok().map(|t| t.trim().to_string());
    let mut trait_links: Vec<(String, String)> = Vec::new();
    let mut stack = vec![(root, false)];
    while let Some((n, in_macro_def)) = stack.pop() {
        match n.kind() {
            "impl_item" => {
                if let (Some(t), Some(tr)) = (
                    n.child_by_field_name("type").and_then(text),
                    n.child_by_field_name("trait").and_then(text),
                ) && !["Box<", "Arc<", "Rc<"]
                    .iter()
                    .any(|w| t.trim_start_matches(['&', ' ']).starts_with(w))
                {
                    trait_links.push((t, tr));
                }
            }
            "trait_item" => {
                if let (Some(name), Some(bounds)) = (
                    n.child_by_field_name("name").and_then(text),
                    n.child_by_field_name("bounds"),
                ) {
                    let mut c = bounds.walk();
                    trait_links.extend(bounds.named_children(&mut c).filter_map(|b| {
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
        let next_in_macro_def = in_macro_def || n.kind() == "macro_definition";
        if !in_macro_def {
            match n.kind() {
                "macro_definition" => {}
                "trait_item" => {
                    let body = n.child_by_field_name("body").or_else(|| {
                        let mut c = n.walk();
                        n.named_children(&mut c)
                            .find(|k| k.kind() == "declaration_list")
                    });
                    if let (Some(trait_name), Some(body)) = (owner_name(&n, src), body) {
                        let mut c = body.walk();
                        for item in body.named_children(&mut c) {
                            if item.kind() != "function_signature_item" {
                                continue;
                            }
                            let Some(name_node) = item.child_by_field_name("name") else {
                                continue;
                            };
                            let Ok(name_text) = name_node.utf8_text(src) else {
                                continue;
                            };
                            let sig = first_line_sig(&src[item.start_byte()..item.end_byte()]);
                            let ret = item
                                .child_by_field_name("return_type")
                                .and_then(|r| r.utf8_text(src).ok())
                                .map(|r| r.trim_start_matches("->").trim())
                                .map(|r| swap_self(r, &trait_name));
                            let mut def = Def::new(
                                name_text.into(),
                                "function",
                                range(&name_node),
                                range(&item),
                                sig,
                            );
                            def.owner = Some(trait_name.clone());
                            def.ret = ret;
                            out.defs.push(def);
                        }
                    }
                }
                "tuple_struct_pattern" => {
                    if let Some(ty_node) =
                        n.child_by_field_name("type").or_else(|| n.named_child(0))
                    {
                        match ty_node.kind() {
                            "scoped_identifier" | "scoped_type_identifier" => {
                                if let (Some(path_node), Some(name_node)) = (
                                    ty_node.child_by_field_name("path"),
                                    ty_node.child_by_field_name("name"),
                                ) && let (Ok(path_txt), Ok(name_txt)) =
                                    (path_node.utf8_text(src), name_node.utf8_text(src))
                                {
                                    let qual = path_txt
                                        .rsplit("::")
                                        .next()
                                        .unwrap_or(path_txt)
                                        .trim()
                                        .to_string();
                                    let mut call =
                                        Call::new(name_txt.into(), qual, range(&name_node));
                                    call.within = vec!["__pattern__".into()];
                                    if path_txt.contains("::") {
                                        call.module_alias = Some(path_txt.to_string());
                                    }
                                    out.calls.push(call);
                                }
                            }
                            "identifier" | "type_identifier" => {
                                if let Ok(name_txt) = ty_node.utf8_text(src) {
                                    let mut call =
                                        Call::new(name_txt.into(), String::new(), range(&ty_node));
                                    call.within = vec!["__pattern__".into()];
                                    out.calls.push(call);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "macro_invocation" => {
                    if n.child_by_field_name("macro")
                        .is_some_and(|m| m.kind() == "scoped_identifier")
                    {
                        for (name, qualifier) in macro_calls(n, src) {
                            let mut call = Call::new(
                                name.utf8_text(src).unwrap_or_default().into(),
                                qualifier,
                                range(&name),
                            );
                            call.in_macro = true;
                            out.calls.push(call);
                        }
                    }
                    rust_macro_member_calls(n, src, out);
                }
                "extern_crate_declaration" => {
                    let mut c = n.walk();
                    let idents: Vec<&str> = n
                        .named_children(&mut c)
                        .filter(|k| k.kind() == "identifier")
                        .filter_map(|k| k.utf8_text(src).ok())
                        .collect();
                    if let Some(&target) = idents.first() {
                        let alias = idents.get(1).copied().unwrap_or(target);
                        out.rust_links
                            .push((format!("\0extern\0{alias}"), target.to_string()));
                    }
                }
                "mod_item" => {
                    // Out-of-line `#[cfg(test)] mod tests;`: the file that holds it is test code.
                    if n.child_by_field_name("body").is_none()
                        && rust_preceding_attr_matches(n, src, rust_attr_is_cfg_test)
                        && let Some(name) = n
                            .child_by_field_name("name")
                            .and_then(|x| x.utf8_text(src).ok())
                    {
                        out.rust_links
                            .push((format!("\0testmod\0{name}"), String::new()));
                    }
                    if let (Some(mod_node), Some(body)) =
                        (n.child_by_field_name("name"), n.child_by_field_name("body"))
                        && let Ok(mod_name) = mod_node.utf8_text(src)
                    {
                        let mut c = body.walk();
                        for item in body.named_children(&mut c) {
                            if matches!(
                                item.kind(),
                                "function_item"
                                    | "struct_item"
                                    | "enum_item"
                                    | "trait_item"
                                    | "type_item"
                            ) && let Some(iname) = item
                                .child_by_field_name("name")
                                .and_then(|x| x.utf8_text(src).ok())
                            {
                                out.rust_links
                                    .push((format!("\0mod\0{mod_name}"), iname.to_string()));
                            }
                        }
                    }
                }
                "enum_item" => {
                    if let (Some(ename), Some(body)) = (
                        n.child_by_field_name("name")
                            .and_then(|x| x.utf8_text(src).ok()),
                        n.child_by_field_name("body"),
                    ) {
                        let mut c = body.walk();
                        for var in body.named_children(&mut c) {
                            if var.kind() == "enum_variant"
                                && let (Some(vname), Some(fields)) = (
                                    var.child_by_field_name("name")
                                        .and_then(|x| x.utf8_text(src).ok()),
                                    var.child_by_field_name("body")
                                        .filter(|b| b.kind() == "ordered_field_declaration_list"),
                                )
                            {
                                let mut fc = fields.walk();
                                let tys: Vec<&str> = fields
                                    .named_children(&mut fc)
                                    .filter_map(|k| k.utf8_text(src).ok())
                                    .collect();
                                if let [fty] = tys[..] {
                                    out.rust_links.push((
                                        format!("\0vty\0{ename}::{vname}"),
                                        fty.trim().to_string(),
                                    ));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c).map(|k| (k, next_in_macro_def)));
    }
    if !trait_links.is_empty() {
        trait_links.append(&mut out.rust_links);
        out.rust_links = trait_links;
    }
}

/// Extract typed `recv.method(...)` and chained `recv.a(...).b(...)` calls inside a Rust macro invocation's token trees.
pub(in crate::ts) fn rust_macro_member_calls(mac: Node, src: &[u8], out: &mut FileFacts) {
    let mut c = mac.walk();
    let mut stack: Vec<Node> = mac
        .children(&mut c)
        .filter(|k| k.kind() == "token_tree")
        .collect();
    while let Some(tree) = stack.pop() {
        let mut c = tree.walk();
        let kids: Vec<Node> = tree.children(&mut c).collect();
        for (i, k) in kids.iter().enumerate() {
            if k.kind() == "token_tree" {
                stack.push(*k);
                continue;
            }
            let next_is_args = kids.get(i + 1).is_some_and(|n| {
                n.kind() == "token_tree" && n.utf8_text(src).is_ok_and(|t| t.starts_with('('))
            });
            if k.kind() != "identifier" || !next_is_args || i < 2 {
                continue;
            }
            if kids[i - 1].utf8_text(src).ok() != Some(".") {
                continue;
            }
            let Some((recv_node, chain_steps)) = rust_macro_chain_root(&kids, i - 2, src) else {
                continue;
            };
            let Ok(recv_text) = recv_node.utf8_text(src) else {
                continue;
            };
            let base = if recv_text == "self" {
                Some((Base::Type("Self".into()), vec![]))
            } else if recv_node.kind() == "identifier" {
                declared(recv_node, src, 0)
            } else {
                None
            };
            let Some((b, mut s)) = base.and_then(|(b, s)| {
                let o = impl_owner(&mac, src);
                Some((swap_self_base(b, o.as_deref())?, s))
            }) else {
                continue;
            };
            s.extend(chain_steps);
            let Ok(mname) = k.utf8_text(src) else {
                continue;
            };
            let qual = if s.is_empty() {
                recv_text.into()
            } else {
                String::new()
            };
            let mut call = Call::new(mname.into(), qual, range(k));
            call.member = true;
            call.in_macro = true;
            call.recv = Some((b, s));
            out.calls.push(call);
        }
    }
}

/// Walk backwards across `.method(...)` / `.field` steps in a macro `token_tree` to find the root identifier and steps.
fn rust_macro_chain_root<'a>(
    kids: &[Node<'a>],
    mut idx: usize,
    src: &[u8],
) -> Option<(Node<'a>, Vec<Step>)> {
    let mut rev_steps = Vec::new();
    loop {
        let cur = kids.get(idx)?;
        if cur.kind() == "token_tree" && cur.utf8_text(src).is_ok_and(|t| t.starts_with('(')) {
            if idx < 2 || kids[idx - 1].kind() != "identifier" {
                return None;
            }
            let mname = kids[idx - 1].utf8_text(src).ok()?.to_string();
            if kids[idx - 2].utf8_text(src).ok() != Some(".") {
                return None;
            }
            rev_steps.push(Step::Call(mname));
            idx = idx.checked_sub(3)?;
        } else if (cur.kind() == "identifier" || cur.kind() == "self")
            && idx >= 2
            && kids[idx - 1].utf8_text(src).ok() == Some(".")
        {
            let fname = cur.utf8_text(src).ok()?.to_string();
            rev_steps.push(Step::Field(fname));
            idx = idx.checked_sub(2)?;
        } else if cur.kind() == "identifier" || cur.kind() == "self" {
            rev_steps.reverse();
            return Some((*cur, rev_steps));
        } else {
            return None;
        }
    }
}

/// The `macro_rules!` definitions of a Rust file as (name, `Some(is_test)` when the macro turns its closure into a function):
/// `($name:ident, $f:expr) => { #[test] fn $name() { .. $f(..) .. } }`, a test wrapper such as ripgrep's `rgtest!`. Every
/// rule of the macro must have that shape; any other macro is `None` (#413).
pub(in crate::ts) fn rust_closure_macros(root: Node, src: &[u8]) -> Vec<(String, Option<bool>)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "macro_definition" {
            if let Some(name) = n
                .child_by_field_name("name")
                .and_then(|x| x.utf8_text(src).ok())
            {
                let mut c = n.walk();
                let rules: Vec<Option<bool>> = n
                    .children(&mut c)
                    .filter(|r| r.kind() == "macro_rule")
                    .map(|r| closure_rule(r, src))
                    .collect();
                let shape = match rules[..] {
                    [Some(t), ..] if rules.iter().all(|r| *r == Some(t)) => Some(t),
                    _ => None,
                };
                out.push((name.to_string(), shape));
            }
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.children(&mut c));
    }
    out
}

/// One rule of a macro: `Some(is_test)` for `($name:ident, $f:expr) => { .. fn $name .. $f .. }`, where `is_test` says the
/// output carries `#[test]`. The matcher is an `ident`, a comma, then an `expr` or `tt`.
pub(in crate::ts) fn closure_rule(rule: Node, src: &[u8]) -> Option<bool> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let (left, right) = (
        rule.child_by_field_name("left")?,
        rule.child_by_field_name("right")?,
    );
    let mut c = left.walk();
    let parts: Vec<Node> = left
        .children(&mut c)
        .filter(|k| !matches!(k.kind(), "(" | ")" | "[" | "]" | "{" | "}"))
        .collect();
    let [a, comma, b] = parts[..] else {
        return None;
    };
    let binding = |k: Node, kinds: &[&str]| -> Option<String> {
        let ty = k.child_by_field_name("type").map(text)?;
        (k.kind() == "token_binding_pattern" && kinds.contains(&ty))
            .then(|| k.child_by_field_name("name").map(|n| text(n).to_string()))
            .flatten()
    };
    let (name, fun) = (binding(a, &["ident"])?, binding(b, &["expr", "tt"])?);
    if comma.kind() != "," || name == fun {
        return None;
    }
    // The output's tokens in order: `fn $name` defines the function, `$f` is used, `#[test]` marks it a test.
    let mut out = Vec::new();
    let mut stack = vec![right];
    while let Some(n) = stack.pop() {
        if n.child_count() == 0 {
            out.push(text(n).to_string());
        }
        let mut c = n.walk();
        let kids: Vec<Node> = n.children(&mut c).collect();
        stack.extend(kids.into_iter().rev());
    }
    let defines = out.windows(2).any(|w| w[0] == "fn" && w[1] == name);
    let uses = out.contains(&fun);
    (defines && uses).then(|| out.concat().contains("#[test]"))
}

/// The tuple variants of the enums in a Rust file, each with its enum's name: `Io(io::Error)` in `enum Error`. A unit or
/// struct-like variant is not called like a function, so it is left out (#413).
pub(in crate::ts) fn rust_tuple_variants<'a>(
    root: Node<'a>,
    src: &[u8],
) -> Vec<(Node<'a>, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "enum_item" {
            let owner = n
                .child_by_field_name("name")
                .and_then(|x| x.utf8_text(src).ok());
            if let (Some(owner), Some(body)) = (owner, n.child_by_field_name("body")) {
                let mut c = body.walk();
                out.extend(
                    body.named_children(&mut c)
                        .filter(|v| {
                            v.kind() == "enum_variant"
                                && v.child_by_field_name("body")
                                    .is_some_and(|b| b.kind() == "ordered_field_declaration_list")
                        })
                        .map(|v| (v, owner.to_string())),
                );
            }
        }
        let mut c = n.walk();
        stack.extend(n.children(&mut c));
    }
    out
}

/// A call `m!(name, |..| body)` of a project macro that turns its closure into the function `name` (#413).
pub(in crate::ts) struct MacroFn {
    pub(in crate::ts) name: String,
    /// The first argument, where the generated function is defined.
    pub(in crate::ts) name_range: [i32; 4],
    /// The whole invocation: the generated function's body.
    pub(in crate::ts) span: [i32; 4],
    /// Where the macro's own name starts: the call the rewritten source holds there is not a call of a function `m`.
    pub(in crate::ts) macro_at: usize,
    pub(in crate::ts) is_test: bool,
}

/// Whether the arguments of a macro invocation are `(name, |..| body)`: an identifier, a comma, a closure, nothing else.
pub(in crate::ts) fn closure_args(args: Node, src: &[u8]) -> bool {
    let mut c = args.walk();
    let kids: Vec<Node> = args.children(&mut c).collect();
    let text = |n: &Node| n.utf8_text(src).unwrap_or("").to_string();
    let [open, name, comma, rest @ .., close] = &kids[..] else {
        return false;
    };
    let rest: Vec<String> = rest.iter().take(2).map(text).collect();
    text(open) == "("
        && text(close) == ")"
        && name.kind() == "identifier"
        && text(comma) == ","
        && match &rest[..] {
            [p, ..] if p == "|" || p == "||" => true,
            [m, p] => m == "move" && (p == "|" || p == "||"),
            _ => false,
        }
}

/// The closure-taking test macros invoked in a Rust file (see `rust_closure_macros`), parsed as Rust. The grammar leaves a
/// macro's arguments as a token tree, so the calls in `rgtest!(name, |dir: Dir| { dir.create(); })` had no caller and
/// `dir` no type. The source is copied with the `!` of each such invocation blanked (same length, so every position holds)
/// and parsed again: `rgtest (name, |dir: Dir| { .. })` is a call whose closure is code. Each one must come back as exactly
/// `(identifier, closure)` without a syntax error, or its rewrite is undone; a rewrite that adds a syntax error to the
/// file, or does not settle after one retry, leaves the first parse alone.
pub(in crate::ts) fn rust_macro_closures(
    parser: &mut Parser,
    l: Lang,
    tree: &Tree,
    src: &[u8],
    macros: &FxHashMap<String, bool>,
) -> Option<(Tree, Vec<u8>, Vec<MacroFn>)> {
    if l != Lang::Rust || macros.is_empty() || !src.contains(&b'!') {
        return None;
    }
    // Per candidate: the `!` byte, the macro name's start byte and the invocation's end byte.
    let mut keep: Vec<(usize, usize, usize)> = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        if n.kind() == "macro_invocation" {
            let mut c = n.walk();
            let kids: Vec<Node> = n.children(&mut c).collect();
            if let (Some(name), Some(bang), Some(args)) = (
                n.child_by_field_name("macro")
                    .filter(|m| m.kind() == "identifier"),
                kids.iter().find(|k| k.kind() == "!"),
                kids.iter().find(|k| k.kind() == "token_tree"),
            ) && name.utf8_text(src).is_ok_and(|t| macros.contains_key(t))
                && closure_args(*args, src)
            {
                keep.push((bang.start_byte(), name.start_byte(), args.end_byte()));
            }
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.children(&mut c));
    }
    for _ in 0..2 {
        if keep.is_empty() {
            return None;
        }
        let mut buf = src.to_vec();
        for (bang, ..) in &keep {
            buf[*bang] = b' ';
        }
        let new = parser.parse(&buf, None)?;
        // A rewrite that breaks a file that parsed cleanly is not worth it.
        if new.root_node().has_error() && !tree.root_node().has_error() {
            return None;
        }
        let found: Vec<Option<MacroFn>> = keep
            .iter()
            .map(|&(_, at, end)| macro_fn(&new, &buf, at, end, macros))
            .collect();
        if found.iter().all(Option::is_some) {
            return Some((new, buf, found.into_iter().flatten().collect()));
        }
        keep = keep
            .into_iter()
            .zip(&found)
            .filter(|(_, f)| f.is_some())
            .map(|(c, _)| c)
            .collect();
    }
    None
}

type MacroEntries = Vec<(String, Option<bool>)>;
type IndexedMacros = (usize, MacroEntries);
type ScannedMacro = (usize, MacroEntries, Tree);

/// The closure-taking test macros the project's Rust files define, by name, plus pre-parsed `Tree`s
/// for uncached `macro_rules!` files so `extract_files` avoids parsing them twice.
/// A name defined twice, once in another shape, is not one (#413).
pub(in crate::ts) fn project_closure_macros(
    files: &[(String, Lang, Vec<u8>)],
    shas: &[&str],
    lazy: &[bool],
    cache: &mut dyn FactsCache,
) -> (FxHashMap<String, bool>, FxHashMap<usize, Tree>) {
    let rust_candidates: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(i, (_, l, src))| {
            *l == Lang::Rust && (lazy.get(*i).copied().unwrap_or(false) || has_macro_rules(src))
        })
        .map(|(i, _)| i)
        .collect();
    if rust_candidates.is_empty() {
        return (FxHashMap::default(), FxHashMap::default());
    }
    let prefetch_keys: Vec<(String, String)> = rust_candidates
        .iter()
        .map(|&i| (files[i].0.clone(), shas[i].to_string()))
        .collect();
    let _prefetch = crate::sync::PrefetchMacrosGuard::install(prefetch_keys);
    let mut cached_results: Vec<IndexedMacros> = Vec::new();
    let mut uncached: Vec<usize> = Vec::new();
    for &i in &rust_candidates {
        let (path, _, _) = &files[i];
        match cache.macros(path, shas[i]) {
            Some(m) => cached_results.push((i, m)),
            None if !lazy.get(i).copied().unwrap_or(false) => uncached.push(i),
            // A lazy verified-unchanged Rust file already had `store.has_facts(path, sha) == true`
            // and was absent from `macros`, meaning the prior build scanned it and found no `macro_rules!`.
            None => {}
        }
    }
    let scanned: Vec<ScannedMacro> = if uncached.is_empty() {
        Vec::new()
    } else {
        let threads = if uncached.len() < 4 {
            1
        } else {
            parse_threads().min(uncached.len())
        };
        let next = std::sync::atomic::AtomicUsize::new(0);
        let run = || {
            let mut parser = Parser::new();
            if parser
                .set_language(&tree_sitter_rust::LANGUAGE.into())
                .is_err()
            {
                return Vec::new();
            }
            let mut local = Vec::new();
            loop {
                let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(&i) = uncached.get(at) else { break };
                let src = &files[i].2;
                let Some(tree) = parser.parse(src, None) else {
                    continue;
                };
                if ast_depth_exceeds(tree.root_node(), MAX_AST_DEPTH) {
                    continue;
                }
                let m = rust_closure_macros(tree.root_node(), src);
                local.push((i, m, tree));
            }
            local
        };
        let mut batches = Vec::new();
        std::thread::scope(|s| {
            let handles: Vec<_> = (1..threads)
                .filter_map(|_| {
                    std::thread::Builder::new()
                        .stack_size(PARSE_STACK)
                        .spawn_scoped(s, run)
                        .ok()
                })
                .collect();
            batches.push(run());
            for h in handles {
                match h.join() {
                    Ok(b) => batches.push(b),
                    Err(p) => std::panic::resume_unwind(p),
                }
            }
        });
        let mut all: Vec<_> = batches.into_iter().flatten().collect();
        all.sort_by_key(|(i, _, _)| *i);
        all
    };
    let mut pre_trees: FxHashMap<usize, Tree> = FxHashMap::default();
    let mut combined: Vec<IndexedMacros> = cached_results;
    for (i, m, tree) in scanned {
        cache.put_macros(&files[i].0, shas[i], &m);
        pre_trees.insert(i, tree);
        combined.push((i, m));
    }
    combined.sort_by_key(|(i, _)| *i);
    let mut found: FxHashMap<String, Option<bool>> = FxHashMap::default();
    for (_, macros) in combined {
        for (name, shape) in macros {
            let prior = found.insert(name.clone(), shape);
            if prior.is_some_and(|p| p != shape) {
                found.insert(name, None);
            }
        }
    }
    let macros = found
        .into_iter()
        .filter_map(|(n, t)| Some((n, t?)))
        .collect();
    (macros, pre_trees)
}

/// The rewritten call that starts at byte `at` and ends at `end`, when it is `m(name, |..| body)` with no syntax error.
pub(in crate::ts) fn macro_fn(
    t: &Tree,
    buf: &[u8],
    at: usize,
    end: usize,
    macros: &FxHashMap<String, bool>,
) -> Option<MacroFn> {
    let call = t
        .root_node()
        .descendant_for_byte_range(at, at)?
        .parent()
        .filter(|p| p.kind() == "call_expression" && p.start_byte() == at && p.end_byte() == end)?;
    let f = call.child_by_field_name("function")?;
    let args = call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let kids: Vec<Node> = args.named_children(&mut c).collect();
    let [name, closure] = kids[..] else {
        return None;
    };
    if call.has_error()
        || f.kind() != "identifier"
        || name.kind() != "identifier"
        || closure.kind() != "closure_expression"
    {
        return None;
    }
    Some(MacroFn {
        name: name.utf8_text(buf).ok()?.to_string(),
        name_range: range(&name),
        span: range(&call),
        macro_at: at,
        is_test: *macros.get(f.utf8_text(buf).ok()?)?,
    })
}
