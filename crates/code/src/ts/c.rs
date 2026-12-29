//! C: the parts of the tree-sitter base layer that are specific to the language (#297). The grammar's own tags query tags
//! prototypes and has no calls, so a C file is read by a walk of its tree instead: function definitions (a name wrapped in
//! parentheses or a pointer return included), function-like macros, struct members that hold a function pointer, and calls
//! made by name or through a member (`ctx->read(..)`). `#include` lines come out as imports, so a call can be resolved to a
//! definition the caller's headers show it. The linking itself is in `ts/link.rs`.
use super::{Call, Def, FileFacts, Lang, Link, narrow, range};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tree_sitter::Node;

/// Types: the grammar's own patterns for them, without its prototype pattern (`function_declarator` also matches a `.h` line).
pub(super) const TYPES: &str =
    "(struct_specifier name: (type_identifier) @name body: (_)) @definition.class
(union_specifier name: (type_identifier) @name body: (_)) @definition.class
(type_definition declarator: (type_identifier) @name) @definition.type
(enum_specifier name: (type_identifier) @name body: (_)) @definition.type";

/// `#include "x.h"` and `#include <x/y.h>`: the path as written, with its quotes.
pub(super) const INCLUDES: &str = "(preproc_include path: (_) @imp)";

/// Folders of the project that hold C++ sources. A `.h` file in one of them is left alone: it is far more likely C++ there,
/// and the C grammar would read its classes as errors.
pub(super) fn cpp_dirs<'a>(paths: impl Iterator<Item = &'a String>) -> FxHashSet<String> {
    paths
        .filter_map(|p| {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
            let ext = name.rsplit_once('.')?.1;
            super::cpp_plugin::is_cpp_extension(ext).then(|| dir.to_string())
        })
        .collect()
}

/// The include path `#include "a/b.h"` names, without its quotes or angle brackets.
pub(super) fn include_path(text: &str) -> &str {
    text.trim().trim_matches(['"', '<', '>'])
}

fn text<'a>(n: Node, src: &'a [u8]) -> &'a str {
    n.utf8_text(src).unwrap_or("")
}

/// The identifier a declarator names and the `function_declarator` around it, looking through pointers, parentheses (a
/// definition written `int (name)(int x)` keeps a macro from expanding the name) and attributes. A function that returns a
/// function pointer has two `function_declarator`s: the inner one holds the name.
fn function_name(mut d: Node) -> Option<(Node, Node)> {
    for _ in 0..=super::parse::MAX_AST_DEPTH {
        match d.kind() {
            "function_declarator" => {
                let inner = d.child_by_field_name("declarator")?;
                // `LUA_API int (lua_gettop) (lua_State *L)`: the grammar reads `int` as the name and `(lua_gettop)` as its
                // parameters; the name is the lone type-only parameter.
                if inner.kind() == "function_declarator"
                    && let Some(params) = inner.child_by_field_name("parameters")
                    && params.named_child_count() == 1
                    && let Some(p) = params
                        .named_child(0)
                        .filter(|p| p.kind() == "parameter_declaration")
                    && p.child_by_field_name("declarator").is_none()
                    && let Some(ty) = p
                        .child_by_field_name("type")
                        .filter(|t| t.kind() == "type_identifier")
                {
                    return Some((ty, d));
                }
                if let Some(n) = plain_name(inner) {
                    return Some((n, d));
                }
                d = inner;
            }
            "pointer_declarator"
            | "parenthesized_declarator"
            | "attributed_declarator"
            | "array_declarator" => {
                d = d
                    .child_by_field_name("declarator")
                    .or_else(|| d.named_child(0))?;
            }
            _ => return None,
        }
    }
    None
}

/// `name` or `(name)`.
fn plain_name(mut d: Node) -> Option<Node> {
    for _ in 0..=super::parse::MAX_AST_DEPTH {
        match d.kind() {
            "identifier" => return Some(d),
            "parenthesized_declarator" => d = d.named_child(0)?,
            _ => return None,
        }
    }
    None
}

/// Parameters a definition takes (`None` when it is variadic or the list could not be read).
fn arity(fd: Node, src: &[u8]) -> Option<usize> {
    let params = fd.child_by_field_name("parameters")?;
    let mut c = params.walk();
    let kids: Vec<Node> = params.named_children(&mut c).collect();
    if let [one] = kids[..]
        && text(one, src).trim() == "void"
    {
        return Some(0);
    }
    kids.iter()
        .all(|k| k.kind() == "parameter_declaration")
        .then_some(kids.len())
}

fn has_storage(def: Node, src: &[u8], word: &str) -> bool {
    let mut c = def.walk();
    def.children(&mut c)
        .any(|k| k.kind() == "storage_class_specifier" && text(k, src) == word)
}

fn new_def(
    name: Node,
    span: Node,
    end: Option<[i32; 2]>,
    src: &[u8],
    link: Link,
    owner: Option<String>,
    arity: Option<usize>,
) -> Def {
    let mut def = Def::new(
        text(name, src).into(),
        "function",
        range(&name),
        {
            let r = range(&span);
            end.map_or(r, |e| [r[0], r[1], e[0], e[1]])
        },
        super::truncate_first_line_sig(text(span, src)),
    );
    def.owner = owner;
    def.arity = arity;
    def.link = link;
    def
}

/// The name of the struct whose body holds `field` (`struct S {..}`, or `typedef struct {..} S;`); empty when it has none.
fn struct_owner(field: Node, src: &[u8]) -> String {
    let mut p = field.parent();
    while let Some(x) = p {
        if matches!(x.kind(), "struct_specifier" | "union_specifier") {
            if let Some(n) = x.child_by_field_name("name") {
                return text(n, src).into();
            }
            if let Some(t) = x.parent().filter(|t| t.kind() == "type_definition")
                && let Some(mut n) = t.child_by_field_name("declarator")
            {
                // `typedef struct {..} *S;` names `S`, not `*S`.
                while matches!(n.kind(), "pointer_declarator" | "array_declarator")
                    && let Some(inner) = n.child_by_field_name("declarator")
                {
                    n = inner;
                }
                return text(n, src).into();
            }
            return String::new();
        }
        p = x.parent();
    }
    String::new()
}

/// A struct member whose type is a name (`lua_Alloc frealloc;`): a function pointer when that name is a typedef of one, which
/// only the whole project can say (`fp_types`), so the definition waits in the file's facts until `parse` has them all.
#[derive(Serialize, Deserialize)]
pub(super) struct Member {
    pub(super) ty: String,
    pub(super) def: Def,
}

/// A member `int (*name)(..)`, or a typedef `typedef int (*name)(..)` (`leaf` is the kind of the name): the name, when the
/// declarator is a pointer to a function.
fn function_pointer_member<'t>(mut d: Node<'t>, leaf: &str) -> Option<Node<'t>> {
    for _ in 0..=super::parse::MAX_AST_DEPTH {
        match d.kind() {
            "pointer_declarator" | "array_declarator" | "attributed_declarator" => {
                d = d.child_by_field_name("declarator")?;
            }
            "function_declarator" => {
                let p = d.child_by_field_name("declarator")?;
                if p.kind() != "parenthesized_declarator" {
                    return None;
                }
                let mut cur = p.named_child(0)?;
                let mut stars = 0;
                for _ in 0..=super::parse::MAX_AST_DEPTH {
                    if !matches!(
                        cur.kind(),
                        "pointer_declarator" | "parenthesized_declarator"
                    ) {
                        return (stars > 0 && cur.kind() == leaf).then_some(cur);
                    }
                    stars += usize::from(cur.kind() == "pointer_declarator");
                    cur = cur
                        .child_by_field_name("declarator")
                        .or_else(|| cur.named_child(0))?;
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

/// The names a function declares for itself: parameters and locals (a function pointer among them). A call to one of these
/// names is a call through that variable, not to a project function.
fn locals(func: Node, src: &[u8]) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    locals_in(func, src, &mut out);
    out
}

fn locals_in(root: Node, src: &[u8], out: &mut FxHashSet<String>) {
    fn declared(mut d: Node, src: &[u8], out: &mut FxHashSet<String>) {
        for _ in 0..=super::parse::MAX_AST_DEPTH {
            match d.kind() {
                "identifier" => {
                    out.insert(text(d, src).into());
                    return;
                }
                "init_declarator"
                | "pointer_declarator"
                | "array_declarator"
                | "parenthesized_declarator"
                | "attributed_declarator" => {
                    let Some(i) = d
                        .child_by_field_name("declarator")
                        .or_else(|| d.named_child(0))
                    else {
                        return;
                    };
                    d = i;
                }
                // `int (*fp)(int)` declares `fp`; `int f(int)` is a prototype of a function, not a variable.
                "function_declarator" => {
                    let Some(i) = d
                        .child_by_field_name("declarator")
                        .filter(|i| i.kind() != "identifier")
                    else {
                        return;
                    };
                    d = i;
                }
                _ => return,
            }
        }
    }
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "parameter_declaration" | "declaration") {
            let mut c = n.walk();
            for d in n.children_by_field_name("declarator", &mut c) {
                declared(d, src, out);
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
}

/// Locals declared in an `ERROR`-recovered function enclosing `call`.
fn error_locals(call: Node, src: &[u8]) -> Option<(usize, FxHashSet<String>)> {
    let mut err = call.parent();
    while let Some(x) = err.filter(|x| x.kind() != "ERROR") {
        err = x.parent();
    }
    let err = err?;
    let mut c = err.walk();
    let fd = err.named_children(&mut c).find(|k| {
        k.kind() == "function_declarator"
            && k.start_byte() <= call.start_byte()
            && function_name(*k).is_some_and(|(name, _)| !KEYWORDS.contains(&text(name, src)))
            && unindented(*k, src)
    })?;
    let mut out = FxHashSet::default();
    locals_in(fd, src, &mut out);
    let mut sib = fd.next_sibling();
    while let Some(s) = sib {
        if matches!(s.kind(), "declaration" | "compound_statement") {
            locals_in(s, src, &mut out);
        }
        sib = s.next_sibling();
    }
    Some((fd.id(), out))
}

/// What `call` calls: `f(..)` is a bare name, `a->f(..)` and `a.f(..)` are members (a function pointer in a struct).
/// A call through a pointer value (`(*fp)(..)`) or a computed callee has no name to resolve.
fn callee(call: Node) -> Option<(Node, Node)> {
    let mut f = call.child_by_field_name("function")?;
    while f.kind() == "parenthesized_expression" {
        f = f.named_child(0)?;
    }
    match f.kind() {
        "identifier" => Some((f, f)),
        "field_expression" => Some((f.child_by_field_name("field")?, f)),
        _ => None,
    }
}

/// A declarator that declares a function (`f(int)`, `*f(int)`), not a function pointer variable (`(*f)(int)`).
fn prototype(mut d: Node) -> bool {
    for _ in 0..=super::parse::MAX_AST_DEPTH {
        match d.kind() {
            "pointer_declarator" | "attributed_declarator" => {
                let Some(next) = d.child_by_field_name("declarator") else {
                    return false;
                };
                d = next;
            }
            "function_declarator" => {
                return d
                    .child_by_field_name("declarator")
                    .is_some_and(|i| plain_name(i).is_some());
            }
            _ => return false,
        }
    }
    false
}

/// The byte of the `}` that closes the `{` at `open`, skipping comments, strings and character literals.
fn closing_brace(src: &[u8], open: usize) -> Option<usize> {
    let (mut depth, mut i) = (0usize, open);
    while i < src.len() {
        match src[i] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'/' if src.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < src.len() && !(src[i] == b'*' && src[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'/' if src.get(i + 1) == Some(&b'/') => {
                // A backslash before the line break (`\`, `\r\n`) continues the comment onto the next line.
                while i < src.len() && src[i] != b'\n' {
                    if src[i] == b'\\' {
                        if src.get(i + 1) == Some(&b'\n') {
                            i += 1;
                        } else if src.get(i + 1) == Some(&b'\r') && src.get(i + 2) == Some(&b'\n') {
                            i += 2;
                        }
                    }
                    i += 1;
                }
            }
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < src.len() && src[i] != q && src[i] != b'\n' {
                    i += usize::from(src[i] == b'\\') + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Words that take a parenthesis and a block but name no function.
const KEYWORDS: &[&str] = &[
    "if", "while", "for", "switch", "do", "else", "return", "sizeof",
];

/// The line `n` starts on has no indent: a function's head does, a statement inside one does not. Inside an ERROR this is
/// what tells `int f(void) {` from `if (x) {`.
fn unindented(n: Node, src: &[u8]) -> bool {
    let line = src[..n.start_byte()]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    src.get(line).is_some_and(|b| !b.is_ascii_whitespace())
}

/// Where the body that follows a declarator inside an ERROR ends (row and column): a `{` among the ERROR's flat tokens runs
/// to its matching brace; a block the parser did shape, right after the ERROR, to its own end.
fn error_body_end(declarator: Node, src: &[u8]) -> Option<[i32; 2]> {
    let next = declarator
        .next_sibling()
        .or_else(|| declarator.parent().and_then(|p| p.next_sibling()))?;
    match next.kind() {
        "{" => closing_brace(src, next.start_byte()).map(|close| position(src, close + 1)),
        "compound_statement" => {
            let e = next.end_position();
            Some([e.row as i32, e.column as i32])
        }
        _ => None,
    }
}

/// Row and column (both from 0) of a byte offset.
fn position(src: &[u8], at: usize) -> [i32; 2] {
    let before = &src[..at.min(src.len())];
    let row = before.iter().filter(|&&b| b == b'\n').count();
    let col = before.len()
        - before
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
    [row as i32, col as i32]
}

/// Everything a C file defines or calls, into `out` (its imports come from the include query).
pub(super) fn extract(root: Node, src: &[u8], out: &mut FileFacts) {
    let mut local_names: FxHashMap<usize, FxHashSet<String>> = FxHashMap::default();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "function_definition" => {
                if let Some((name, fd)) = n
                    .child_by_field_name("declarator")
                    .and_then(function_name)
                    .filter(|(name, _)| !KEYWORDS.contains(&text(*name, src)))
                {
                    let link = if has_storage(n, src, "static") {
                        Link::Internal
                    } else {
                        Link::External
                    };
                    out.defs
                        .push(new_def(name, n, None, src, link, None, arity(fd, src)));
                }
            }
            // A body the grammar could not shape (a macro in the head, `#if` in the middle) leaves the declarator and a
            // flat run of statements inside an ERROR: the function runs to the brace that closes the first one.
            "function_declarator" if n.parent().is_some_and(|p| p.kind() == "ERROR") => {
                if let Some((name, fd)) = function_name(n)
                    && !KEYWORDS.contains(&text(name, src))
                    && unindented(n, src)
                    && let Some(end) = error_body_end(n, src)
                {
                    out.defs.push(new_def(
                        name,
                        n,
                        Some(end),
                        src,
                        Link::External,
                        None,
                        arity(fd, src),
                    ));
                }
            }
            // A prototype names the function it declares: a reference to it from the file (or the function it sits in),
            // as a compiler's index records it.
            "declaration" => {
                let mut c = n.walk();
                for d in n.children_by_field_name("declarator", &mut c) {
                    if let Some((name, _)) = function_name(d).filter(|_| prototype(d)) {
                        out.calls.push(Call::new(
                            text(name, src).into(),
                            String::new(),
                            range(&name),
                        ));
                    }
                }
            }
            // A function-like macro is a definition of its own. The calls in its body are not read: a compiler's index
            // records them at each use, and a `#define` body is plain text here.
            "preproc_function_def" => {
                if let Some(name) = n.child_by_field_name("name") {
                    out.defs
                        .push(new_def(name, n, None, src, Link::Macro, None, None));
                }
            }
            "field_declaration" => {
                let mut c = n.walk();
                for d in n.children_by_field_name("declarator", &mut c) {
                    if let Some(name) = function_pointer_member(d, "field_identifier") {
                        let owner = struct_owner(n, src);
                        out.defs.push(new_def(
                            name,
                            n,
                            None,
                            src,
                            Link::External,
                            Some(owner),
                            None,
                        ));
                    } else if d.kind() == "field_identifier"
                        && let Some(ty) = n
                            .child_by_field_name("type")
                            .filter(|t| t.kind() == "type_identifier")
                    {
                        let owner = struct_owner(n, src);
                        out.members.push(Member {
                            ty: text(ty, src).into(),
                            def: new_def(d, n, None, src, Link::External, Some(owner), None),
                        });
                    }
                }
            }
            "type_definition" => {
                let mut c = n.walk();
                for d in n.children_by_field_name("declarator", &mut c) {
                    if let Some(name) = function_pointer_member(d, "type_identifier") {
                        out.fp_types.push(text(name, src).into());
                    }
                }
            }
            "call_expression" => {
                if let Some((name, f)) = callee(n) {
                    let member = f.kind() == "field_expression";
                    let mut bound = false;
                    if !member {
                        let mut p = n.parent();
                        while let Some(x) = p.filter(|x| x.kind() != "function_definition") {
                            p = x.parent();
                        }
                        if let Some(func) = p {
                            bound = local_names
                                .entry(func.id())
                                .or_insert_with(|| locals(func, src))
                                .contains(text(name, src));
                        } else if let Some((id, names)) = error_locals(n, src) {
                            bound = local_names
                                .entry(id)
                                .or_insert(names)
                                .contains(text(name, src));
                        }
                    }
                    if !bound {
                        let mut call = Call::new(
                            text(name, src).into(),
                            if member {
                                f.child_by_field_name("argument")
                                    .filter(|a| a.kind() == "identifier")
                                    .map_or(String::new(), |a| text(a, src).into())
                            } else {
                                String::new()
                            },
                            range(&name),
                        );
                        call.member = member;
                        call.args = n
                            .child_by_field_name("arguments")
                            .map(|a| a.named_child_count());
                        out.calls.push(call);
                    }
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        let kids: Vec<Node> = n.named_children(&mut c).collect();
        stack.extend(kids.into_iter().rev());
    }
}

/// `a/b/../c.h` -> `a/c.h`; a path that climbs out of the project has no match.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// Cap on transitive `#include` entries recorded per file so dense cyclic header
/// graphs cannot exhaust CPU or memory (#927).
const MAX_VISIBLE_PER_FILE: usize = 512;
/// Cap on total transitive `#include` entries recorded across all files (#927).
const MAX_VISIBLE_TOTAL: usize = 500_000;
/// Cap on adjacency edge inspections per file during transitive closure (#927).
const MAX_VISIBLE_EDGES_PER_FILE: usize = 8_192;

/// The project files each file includes, directly and through its own includes: what a call in the file can see. An include
/// names the file beside the includer, else the files whose path ends with it (`<curl/curl.h>` is `include/curl/curl.h`);
/// when several end the same way, the ones nearest the includer.
pub(super) fn visible(
    files: &[(String, Lang, Vec<u8>)],
    imports: &[FxHashMap<String, String>],
) -> Vec<FxHashSet<usize>> {
    let mut by_base: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
    for (i, f) in files
        .iter()
        .enumerate()
        .filter(|(_, f)| matches!(f.1, Lang::C | Lang::Cpp))
    {
        by_base
            .entry(f.0.rsplit('/').next().unwrap_or(&f.0))
            .or_default()
            .push(i);
    }
    let direct: Vec<Vec<usize>> = files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if !matches!(f.1, Lang::C | Lang::Cpp) {
                return Vec::new();
            }
            let dir = f.0.rsplit_once('/').map_or("", |d| d.0);
            let mut out: Vec<usize> = Vec::new();
            for inc in imports[i].keys() {
                let Some(found) = by_base.get(inc.rsplit('/').next().unwrap_or(inc)) else {
                    continue;
                };
                let beside = normalize(&format!("{dir}/{inc}"));
                if let Some(&b) = found
                    .iter()
                    .find(|&&j| beside.as_deref() == Some(files[j].0.as_str()))
                {
                    out.push(b);
                    continue;
                }
                let tail = format!("/{inc}");
                let ends: Vec<usize> = found
                    .iter()
                    .copied()
                    .filter(|&j| files[j].0 == *inc || files[j].0.ends_with(&tail))
                    .collect();
                let near = |j: usize| {
                    files[j]
                        .0
                        .split('/')
                        .zip(f.0.split('/'))
                        .take_while(|(a, b)| a == b)
                        .count()
                };
                let best = ends.iter().map(|&j| near(j)).max();
                out.extend(ends.iter().copied().filter(|&j| Some(near(j)) == best));
            }
            out.sort_unstable();
            out.dedup();
            out
        })
        .collect();
    let mut total_visible = 0usize;
    let mut todo: VecDeque<usize> = VecDeque::new();
    (0..files.len())
        .map(|i| {
            let mut seen: FxHashSet<usize> = FxHashSet::default();
            let limit = MAX_VISIBLE_PER_FILE.min(MAX_VISIBLE_TOTAL.saturating_sub(total_visible));
            if limit == 0 || direct[i].is_empty() {
                return seen;
            }
            todo.clear();
            // Deduplicate before pushing onto `todo` so dense cycles never multiply queued entries (#927).
            for &j in &direct[i] {
                if seen.len() >= limit {
                    break;
                }
                if j != i && seen.insert(j) {
                    todo.push_back(j);
                }
            }
            let mut edges = 0usize;
            while let Some(j) = todo.pop_front() {
                if seen.len() >= limit || edges >= MAX_VISIBLE_EDGES_PER_FILE {
                    break;
                }
                for &k in &direct[j] {
                    edges += 1;
                    if seen.len() >= limit || edges >= MAX_VISIBLE_EDGES_PER_FILE {
                        break;
                    }
                    if k != i && seen.insert(k) {
                        todo.push_back(k);
                    }
                }
            }
            total_visible = total_visible.saturating_add(seen.len());
            seen
        })
        .collect()
}

/// The definition a C call reaches, with the rule that linked it, or `None` when it is not decided.
///
/// A bare call goes to the definition in its own file, else the one in a header it includes, else the one external
/// definition of that name in the project, narrowed by argument count and then by the headers it includes. Multiple
/// definitions of the same name in a single file are `#if` preprocessor variants of one function, so they resolve to that
/// file; definitions in distinct files abstain. A function-like macro is taken only when no function has the name.
/// `a->f(..)` goes to the function-pointer member `f` when the project has one member of that name.
pub(super) fn target(
    c: &Call,
    cands: &[usize],
    defs: &[Def],
    files: &[(String, Lang, Vec<u8>)],
    seen: &FxHashSet<usize>,
) -> Option<(usize, &'static str)> {
    let mine: Vec<usize> = cands
        .iter()
        .copied()
        .filter(|&d| files[defs[d].file].1 == Lang::C && defs[d].kind == "function")
        .collect();
    let only = |v: &[usize], rule: &'static str| match v {
        [one] => Some((*one, rule)),
        _ => None,
    };
    let only_file = |v: &[usize], rule: &'static str| {
        let narrowed = narrow(defs, v, c.args);
        let slice = if narrowed.is_empty() { v } else { &narrowed };
        let (&first, rest) = slice.split_first()?;
        let file = defs[first].file;
        rest.iter()
            .all(|&d| defs[d].file == file)
            .then_some((first, rule))
    };
    if c.member {
        let members: Vec<usize> = mine
            .into_iter()
            .filter(|&d| defs[d].owner.is_some())
            .collect();
        return only(&members, "fn_pointer_member");
    }
    let funcs: Vec<usize> = mine
        .iter()
        .copied()
        .filter(|&d| defs[d].owner.is_none() && defs[d].link != Link::Macro)
        .collect();
    if funcs.is_empty() {
        let same_macros: Vec<usize> = mine
            .iter()
            .copied()
            .filter(|&d| defs[d].owner.is_none() && defs[d].file == c.file)
            .collect();
        if !same_macros.is_empty() {
            return only_file(&same_macros, "same_file");
        }
        let macros: Vec<usize> = mine
            .iter()
            .copied()
            .filter(|&d| defs[d].owner.is_none() && seen.contains(&defs[d].file))
            .collect();
        return only_file(&macros, "macro_included");
    }
    let same: Vec<usize> = funcs
        .iter()
        .copied()
        .filter(|&d| defs[d].file == c.file)
        .collect();
    if !same.is_empty() {
        return only_file(&same, "same_file");
    }
    let shown: Vec<usize> = funcs
        .iter()
        .copied()
        .filter(|&d| seen.contains(&defs[d].file))
        .collect();
    if let Some(hit) = only_file(&shown, "included") {
        return Some(hit);
    }
    let external: Vec<usize> = funcs
        .iter()
        .copied()
        .filter(|&d| defs[d].link != Link::Internal)
        .collect();
    only_file(&external, "external")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(file: usize, name: &str, link: Link, arity: Option<usize>) -> Def {
        let mut d = Def::new(name.into(), "function", [0; 4], [0; 4], String::new());
        d.file = file;
        d.link = link;
        d.arity = arity;
        d
    }

    #[test]
    fn target_resolves_ifdef_variants_in_same_file() {
        let files = vec![
            ("a.c".into(), Lang::C, Vec::new()),
            ("b.c".into(), Lang::C, Vec::new()),
        ];
        let defs = vec![
            def(0, "longest_match", Link::Internal, Some(2)),
            def(0, "longest_match", Link::Internal, Some(2)),
            def(1, "gzprintf", Link::External, None),
            def(1, "gzprintf", Link::External, Some(22)),
        ];
        let seen = FxHashSet::default();

        let mut call_same = Call::new("longest_match".into(), String::new(), [0; 4]);
        call_same.file = 0;
        call_same.args = Some(2);
        assert_eq!(
            target(&call_same, &[0, 1], &defs, &files, &seen),
            Some((0, "same_file"))
        );

        let mut call_ext = Call::new("gzprintf".into(), String::new(), [0; 4]);
        call_ext.file = 0;
        call_ext.args = Some(3);
        assert_eq!(
            target(&call_ext, &[2, 3], &defs, &files, &seen),
            Some((2, "external"))
        );
    }

    #[test]
    fn target_abstains_across_distinct_files() {
        let files = vec![
            ("caller.c".into(), Lang::C, Vec::new()),
            ("a.c".into(), Lang::C, Vec::new()),
            ("b.c".into(), Lang::C, Vec::new()),
        ];
        let defs = vec![
            def(1, "helper", Link::External, Some(1)),
            def(2, "helper", Link::External, Some(1)),
        ];
        let seen = FxHashSet::default();
        let mut call = Call::new("helper".into(), String::new(), [0; 4]);
        call.file = 0;
        call.args = Some(1);
        assert_eq!(target(&call, &[0, 1], &defs, &files, &seen), None);
    }

    #[test]
    fn target_resolves_same_file_macro_over_included() {
        let files = vec![
            ("a.c".into(), Lang::C, Vec::new()),
            ("h.h".into(), Lang::C, Vec::new()),
        ];
        let defs = vec![
            def(1, "MAX", Link::Macro, Some(2)),
            def(0, "MAX", Link::Macro, Some(2)),
        ];
        let mut seen = FxHashSet::default();
        seen.insert(1);
        let mut call = Call::new("MAX".into(), String::new(), [0; 4]);
        call.file = 0;
        call.args = Some(2);
        assert_eq!(
            target(&call, &[0, 1], &defs, &files, &seen),
            Some((1, "same_file"))
        );
        // Without a same-file definition, an included macro still resolves.
        assert_eq!(
            target(&call, &[0], &defs, &files, &seen),
            Some((0, "macro_included"))
        );
    }

    #[test]
    fn deep_c_pointer_declarator_does_not_overflow() {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_c::LANGUAGE.into())
            .unwrap();
        let stars = "*".repeat(2500);
        let src = format!("int {stars}fn_ptr(void) {{ int {stars}local_v = 0; return local_v; }}");
        let tree = parser.parse(src.as_bytes(), None).unwrap();
        let root = tree.root_node();
        let func = root.named_child(0).unwrap();
        let decl = func.child_by_field_name("declarator").unwrap();
        let _ = function_name(decl);
        let _ = prototype(decl);
        let _ = function_pointer_member(decl, "identifier");
        let _ = locals(func, src.as_bytes());
    }

    #[test]
    fn visible_bounds_dense_cyclic_headers() {
        let small_files = vec![
            ("a.c".into(), Lang::C, Vec::new()),
            ("b.h".into(), Lang::C, Vec::new()),
            ("c.h".into(), Lang::C, Vec::new()),
        ];
        let mut inc_a = FxHashMap::default();
        inc_a.insert("b.h".into(), "b.h".into());
        let mut inc_b = FxHashMap::default();
        inc_b.insert("c.h".into(), "c.h".into());
        let mut inc_c = FxHashMap::default();
        inc_c.insert("b.h".into(), "b.h".into());
        let small_seen = visible(&small_files, &[inc_a, inc_b, inc_c]);
        assert_eq!(small_seen[0], [1, 2].into_iter().collect());
        assert_eq!(small_seen[1], [2].into_iter().collect());
        assert_eq!(small_seen[2], [1].into_iter().collect());

        // Dense clique exceeding MAX_VISIBLE_PER_FILE must stay bounded and exclude self.
        let n = MAX_VISIBLE_PER_FILE + 88;
        let names: Vec<String> = (0..n).map(|i| format!("h{i}.h")).collect();
        let files: Vec<(String, Lang, Vec<u8>)> = names
            .iter()
            .map(|name| (name.clone(), Lang::C, Vec::new()))
            .collect();
        let imports: Vec<FxHashMap<String, String>> = (0..n)
            .map(|i| {
                let mut m = FxHashMap::default();
                for (j, name) in names.iter().enumerate() {
                    if j != i {
                        m.insert(name.clone(), name.clone());
                    }
                }
                m
            })
            .collect();
        let seen = visible(&files, &imports);
        assert_eq!(seen.len(), n);
        let mut total = 0usize;
        for (i, s) in seen.iter().enumerate() {
            assert!(!s.contains(&i));
            assert!(s.len() <= MAX_VISIBLE_PER_FILE);
            total += s.len();
        }
        assert!(total <= MAX_VISIBLE_TOTAL);
        assert!(seen[0].len() == MAX_VISIBLE_PER_FILE);
    }
}
