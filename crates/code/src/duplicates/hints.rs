//! Review hints for `footnote code-audit` (#1154). A hint is never a failure. Two shapes are hinted, both for functions
//! private to their file by the language's rule (`is_private`): a function whose body only forwards its parameters,
//! unchanged and in order, to one call (`pass_through_wrapper`), and a short function whose name is used exactly once
//! besides its definition, by one call in its own file (`single_caller_helper`).
//!
//! Trait impl methods, decorated or attributed functions (a trait or a framework calls them) and items marked
//! `footnote-allow(abstraction): <reason>` get no hint. Names are counted during the one walk: every identifier, in test
//! code and suppressed items too, so a name used as a value or called elsewhere is never single-caller.
use super::{
    Corpus, Directive, FnCand, HINT_DIRECTIVE, Hint, Lower, Site, directive, unwrap_declarator,
};
use rustc_hash::FxHashMap;
use tree_sitter::Node;

/// Longest single-caller helper, in lines of its whole item.
const SHORT_HELPER_LINES: usize = 5;

/// The hints of `c`, in file order. An id names its function by path, name and order among same-named functions in its
/// file, as `ComplexFunction` does, so a base comparison matches it.
pub(super) fn review_hints(c: &Corpus) -> Vec<Hint> {
    let mut ordinal: FxHashMap<(u32, &str), usize> = FxHashMap::default();
    let mut out = Vec::new();
    for f in &c.fns {
        let seen = ordinal.entry((f.file, f.name.as_str())).or_insert(0);
        *seen += 1;
        if !f.private {
            continue;
        }
        let path = c.paths[f.file as usize].as_str();
        if let Some(callee) = &f.callee {
            out.push(hint(
                f,
                path,
                *seen,
                "pass_through_wrapper",
                Some(callee.clone()),
                None,
            ));
        }
        if let Some(caller) = single_caller(c, f) {
            out.push(hint(
                f,
                path,
                *seen,
                "single_caller_helper",
                None,
                Some(caller),
            ));
        }
    }
    out
}

fn hint(
    f: &FnCand,
    path: &str,
    seen: usize,
    kind: &'static str,
    callee: Option<String>,
    caller: Option<Site>,
) -> Hint {
    Hint {
        id: format!("{kind}:{path}::{}#{seen}", f.name),
        kind,
        path: path.to_string(),
        name: f.name.clone(),
        line: f.line,
        end_line: f.end_line,
        callee,
        caller,
    }
}

/// The one place `f` is called from: its name occurs exactly twice (its definition and that call), and the call is in
/// `f`'s file and outside `f`. Only short functions qualify.
fn single_caller(c: &Corpus, f: &FnCand) -> Option<Site> {
    if f.end_line + 1 - f.line > SHORT_HELPER_LINES {
        return None;
    }
    let id = *c.ids.get(f.name.as_str())?;
    if c.uses.get(&id) != Some(&2) {
        return None;
    }
    let [(file, line)] = c.calls.get(&id)?.as_slice() else {
        return None;
    };
    (*file == f.file && !(f.line..=f.end_line).contains(line)).then(|| Site {
        path: c.paths[*file as usize].clone(),
        name: None,
        line: *line,
        end_line: *line,
    })
}

/// The callee of a pass-through wrapper: a function whose body is one call, with its parameters passed unchanged and in
/// order, to a callee other than the function itself. Anything added (an operator, a conversion, `?`, a closure, a default
/// value, a call on the result) means it is not a wrapper.
pub(super) fn forwarded_call(node: Node, body: Node, src: &[u8], name: &str) -> Option<String> {
    let params = param_names(function_parameters(node)?, src)?;
    let stmts = statements(body);
    let [stmt] = stmts.as_slice() else {
        return None;
    };
    let expr = match stmt.kind() {
        "expression_statement" | "return_statement" => {
            single_item(significant(*stmt).into_iter().next()?)?
        }
        _ => *stmt,
    };
    let expr = single_item(expr)?;
    if !expr.kind().contains("call") {
        return None;
    }
    let callee = expr.child_by_field_name("function")?.utf8_text(src).ok()?;
    // `self.f(...)` and `Self::f(...)` call the function itself, and a call inside the callee is added logic.
    let base = callee
        .trim_start_matches("self.")
        .trim_start_matches("this.")
        .trim_start_matches("Self::");
    if callee.contains('(') || base == name {
        return None;
    }
    let args = significant(expr.child_by_field_name("arguments")?);
    let forwards = !params.is_empty()
        && args.len() == params.len()
        && args.iter().zip(&params).all(|(arg, p)| {
            arg.kind() == "identifier" && arg.utf8_text(src).is_ok_and(|t| t == *p)
        });
    forwards.then(|| callee.to_string())
}

/// Parameter list of a function node: `parameters` directly, or inside C/C++ `declarator` wrappers.
fn function_parameters(node: Node) -> Option<Node> {
    if let Some(params) = node.child_by_field_name("parameters") {
        return Some(params);
    }
    let mut cur = node.child_by_field_name("declarator")?;
    for _ in 0..16 {
        if cur.kind() == "function_declarator" {
            return cur.child_by_field_name("parameters");
        }
        cur = unwrap_declarator(cur)?;
    }
    None
}

/// The plain parameter names, in order, or `None` when one is not a plain name (a pattern, a splat, a default value).
/// Receivers (`self`, `&self`, `cls`) are not parameters.
fn param_names<'s>(params: Node, src: &'s [u8]) -> Option<Vec<&'s str>> {
    let mut names = Vec::new();
    for p in significant(params) {
        if p.kind().contains("self") || p.utf8_text(src).is_ok_and(|t| t == "self" || t == "cls") {
            continue;
        }
        if p.kind().contains("default") {
            return None;
        }
        let mut name = if p.kind() == "identifier" {
            p
        } else {
            ["pattern", "name", "declarator"]
                .iter()
                .find_map(|field| p.child_by_field_name(field))
                .or_else(|| significant(p).into_iter().next())?
        };
        for _ in 0..16 {
            if !matches!(
                name.kind(),
                "pointer_declarator" | "reference_declarator" | "parenthesized_declarator"
            ) {
                break;
            }
            name = unwrap_declarator(name)?;
        }
        if name.kind() != "identifier" {
            return None;
        }
        names.push(name.utf8_text(src).ok()?);
    }
    Some(names)
}

/// Named children that are neither comments nor extras.
fn significant(node: Node) -> Vec<Node> {
    node.named_children(&mut node.walk())
        .filter(|n| !n.is_extra() && !n.kind().contains("comment"))
        .collect()
}

/// The statements of a block. Go wraps them in a `statement_list`, which is opened here.
fn statements(block: Node) -> Vec<Node> {
    let items = significant(block);
    match items.as_slice() {
        [list] if list.kind() == "statement_list" => significant(*list),
        _ => items,
    }
}

/// `node`, or the one item of a list node (Go's `expression_list` in `return f(a)`). `None` for a list of several.
fn single_item(node: Node) -> Option<Node> {
    if !matches!(node.kind(), "statement_list" | "expression_list") {
        return Some(node);
    }
    let items = significant(node);
    let [only] = items.as_slice() else {
        return None;
    };
    single_item(*only)
}

/// The comments and attributes or decorators directly above `node` (no blank line between), nearest first.
pub(super) fn leading(node: Node) -> Vec<Node> {
    let mut out = Vec::new();
    let mut anchor = node;
    let mut prev = node.prev_sibling();
    while let Some(p) = prev {
        let mark =
            p.kind().contains("comment") || matches!(p.kind(), "attribute_item" | "decorator");
        if !mark || p.end_position().row + 1 < anchor.start_position().row {
            break;
        }
        out.push(p);
        anchor = p;
        prev = p.prev_sibling();
    }
    out
}

/// Private by the language's rule, from the file extension: Rust without `pub`, Python `_name` (not a dunder), Go
/// lower-case, Java `private`, C and C++ `static`, and JavaScript or TypeScript functions that are not exported. A trait
/// impl method is never private here: its trait calls it.
fn is_private(node: Node, name: &str, src: &[u8], rel: &str) -> bool {
    if in_trait_impl(node) {
        return false;
    }
    let ext = rel.rsplit_once('.').map_or("", |(_, ext)| ext);
    let has_child = |kind: &str, text: Option<&str>| {
        node.children(&mut node.walk()).any(|c| {
            c.kind() == kind && text.is_none_or(|t| c.utf8_text(src).is_ok_and(|s| s.contains(t)))
        })
    };
    match ext {
        "rs" => node.kind() == "function_item" && !has_child("visibility_modifier", None),
        "py" => name.starts_with('_') && !name.starts_with("__"),
        "go" => name.starts_with(char::is_lowercase),
        "java" => has_child("modifiers", Some("private")),
        "c" | "h" | "cc" | "cpp" | "cxx" | "hh" | "hpp" => {
            has_child("storage_class_specifier", Some("static"))
        }
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" => {
            node.kind() == "function_declaration"
                && node.parent().is_none_or(|p| p.kind() != "export_statement")
        }
        _ => false,
    }
}

/// True for a method of a trait impl (`impl Trait for Type`).
fn in_trait_impl(node: Node) -> bool {
    node.parent()
        .and_then(|p| p.parent())
        .is_some_and(|g| g.kind() == "impl_item" && g.child_by_field_name("trait").is_some())
}

/// True when `node` names the function of a call: `f(...)`, or the member of `x.f(...)`, `x->f(...)` or `T::f(...)`.
fn is_callee(node: Node) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if parent.kind() == "method_invocation" {
        return parent.child_by_field_name("name") == Some(node);
    }
    let calls = |call: Node, callee: Node| {
        call.kind().contains("call") && call.child_by_field_name("function") == Some(callee)
    };
    calls(parent, node)
        || (["field", "attribute", "property", "name"]
            .iter()
            .any(|field| parent.child_by_field_name(field) == Some(node))
            && parent.parent().is_some_and(|g| calls(g, parent)))
}

impl Lower<'_> {
    /// Counts every identifier under `node` without emitting tokens: code that is left out of the token stream still
    /// calls the helpers it names.
    pub(super) fn note_names(&mut self, node: Node) {
        self.note_name(node);
        for child in node.children(&mut node.walk()) {
            self.note_names(child);
        }
    }

    /// Counts an identifier occurrence, and records it as a call when it names the callee of a call.
    pub(super) fn note_name(&mut self, node: Node) {
        if !node.kind().ends_with("identifier") {
            return;
        }
        let Ok(text) = node.utf8_text(self.src) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let id = self.corpus.intern(text);
        *self.corpus.uses.entry(id).or_insert(0) += 1;
        if is_callee(node) {
            self.corpus
                .calls
                .entry(id)
                .or_default()
                .push((self.file, node.start_position().row + 1));
        }
    }

    /// True when `node` may get a hint: private by its language's rule, with no attribute or decorator, and no
    /// `footnote-allow(abstraction)` directive above it.
    pub(super) fn is_hint_candidate(&self, node: Node, name: &str) -> bool {
        let marks = leading(node);
        let allowed = marks.iter().any(|m| {
            m.kind().contains("comment")
                && matches!(
                    directive(m.utf8_text(self.src).unwrap_or("")),
                    Some((HINT_DIRECTIVE, Directive::Allowed))
                )
        });
        let attributed = marks.iter().any(|m| !m.kind().contains("comment"));
        !allowed && !attributed && is_private(node, name, self.src, self.rel)
    }
}
