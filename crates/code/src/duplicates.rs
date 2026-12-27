//! Duplicate code for `footnote code-audit` (#1151): functions whose bodies match once their locals and parameters are
//! renamed, and token sequences that repeat across the project.
//!
//! Files are listed, read and parsed with what the code graph already uses (`ts::candidates`, `read::safe_read_source`,
//! `ts::language_for`). Each leaf token of a file becomes an interned id; identifiers bound inside a function (parameters,
//! `let`/`var`/`:=` names, assignment targets) are renamed by order of first use, so `fn a(x)` and `fn b(y)` match.
//! Comments, test code and items under a `footnote-allow(duplicate): <reason>` comment are left out.
//!
//! Functions are grouped by a hash of their body tokens. Repeated blocks come from a rolling hash over the whole token
//! stream: windows are sorted by hash and only equal-hash runs are compared, so no pair of windows is compared.
use crate::read::safe_read_source;
use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Smallest function body, in tokens, that is compared with the others.
pub const DEFAULT_MIN_FUNCTION_TOKENS: usize = 25;
/// Shortest repeated token sequence reported as a block.
pub const DEFAULT_MIN_BLOCK_TOKENS: usize = 50;
/// Shortest repeated block, in lines.
pub const DEFAULT_MIN_BLOCK_LINES: usize = 5;

/// Deepest syntax tree read. Deeper files are skipped, as the refactor planner skips them, so the walks below stay bounded.
const MAX_DEPTH: usize = 512;
/// The suppression directive: `footnote-allow(duplicate): <reason>`. A reason is required.
const DIRECTIVE: &str = "footnote-allow(duplicate)";
const BASE: u64 = 1_000_003;

/// Thresholds and scope of one audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AuditOptions {
    pub min_function_tokens: usize,
    pub min_block_tokens: usize,
    pub min_block_lines: usize,
    pub include_tests: bool,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            min_function_tokens: DEFAULT_MIN_FUNCTION_TOKENS,
            min_block_tokens: DEFAULT_MIN_BLOCK_TOKENS,
            min_block_lines: DEFAULT_MIN_BLOCK_LINES,
            include_tests: false,
        }
    }
}

/// One place a finding was seen: a repo-relative path, its first and last line, and the function's name when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Site {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub line: usize,
    pub end_line: usize,
}

/// A group of copies. `id` depends on the normalized tokens only, so it survives moves, renames and line shifts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub id: String,
    pub kind: &'static str,
    /// Tokens in one copy (comments and whitespace do not count).
    pub tokens: usize,
    pub occurrences: Vec<Site>,
}

/// A `footnote-allow(duplicate)` comment without a reason. It suppresses nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvalidSuppression {
    pub path: String,
    pub line: usize,
}

#[derive(Debug, Serialize)]
pub struct AuditReport {
    pub options: AuditOptions,
    pub files_scanned: usize,
    pub functions_scanned: usize,
    pub tokens_scanned: usize,
    pub findings: Vec<Finding>,
    pub invalid_suppressions: Vec<InvalidSuppression>,
}

/// Finds duplicate functions and repeated blocks under `root`. Output is deterministic: files are visited in path order.
pub fn code_audit(root: &Path, opts: AuditOptions) -> Result<AuditReport> {
    let mut corpus = Corpus::default();
    let mut files = crate::ts::candidates(root);
    files.sort();
    files.dedup();
    let mut files_scanned = 0;
    for rel in &files {
        if !opts.include_tests && is_test_file(rel) {
            continue;
        }
        if crate::ts::language_for(rel).is_none() {
            continue;
        }
        let Ok(guarded) = safe_read_source(root, rel) else {
            continue;
        };
        if lower_file(&mut corpus, rel, &guarded.text, opts) {
            files_scanned += 1;
        }
    }
    let (mut findings, covered) = duplicate_functions(&corpus, opts);
    findings.extend(repeated_blocks(&corpus, opts, &covered));
    Ok(AuditReport {
        options: opts,
        files_scanned,
        functions_scanned: corpus.fns.len(),
        tokens_scanned: corpus.toks.len(),
        findings,
        invalid_suppressions: corpus.invalid,
    })
}

/// Test files by path (`tests/`, `*_test.go`, `*.test.ts`, `test_*.py`, the crate's `tests.rs`).
fn is_test_file(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    crate::query::is_test_caller(rel, "", "file", None)
        || matches!(name, "tests.rs" | "test.rs" | "conftest.py")
        || name.starts_with("test_")
}

/// Every file's tokens, interned, in one stream; `files[i]` is the file of `toks[i]`.
#[derive(Default)]
struct Corpus {
    paths: Vec<String>,
    names: Vec<String>,
    ids: FxHashMap<String, u32>,
    toks: Vec<u32>,
    lines: Vec<u32>,
    files: Vec<u32>,
    fns: Vec<FnCand>,
    invalid: Vec<InvalidSuppression>,
}

/// An outermost function with a body. `start..end` is its body's token range in `Corpus::toks`; `span` is the whole
/// item, signature included, which is what a block must lie inside to be left to the function's finding.
struct FnCand {
    file: u32,
    name: String,
    line: usize,
    end_line: usize,
    start: usize,
    end: usize,
    span: (usize, usize),
}

impl Corpus {
    fn intern(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.ids.get(text) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(text.to_string());
        self.ids.insert(text.to_string(), id);
        id
    }
}

/// Parses one file and appends its tokens and functions to `corpus`. Returns false when the file was skipped.
fn lower_file(corpus: &mut Corpus, rel: &str, text: &str, opts: AuditOptions) -> bool {
    let Some(lang) = crate::ts::language_for(rel) else {
        return false;
    };
    let mut parser = Parser::new();
    if parser.set_language(&lang).is_err() {
        return false;
    }
    let Some(tree) = parser.parse(text, None) else {
        return false;
    };
    if too_deep(tree.root_node(), 0) {
        return false;
    }
    let file = corpus.paths.len() as u32;
    corpus.paths.push(rel.to_string());
    let mut lower = Lower {
        src: text.as_bytes(),
        rel,
        file,
        opts,
        corpus,
        locals: FxHashSet::default(),
        renames: FxHashMap::default(),
        body: None,
        body_range: None,
        in_fn: false,
        after_access: false,
    };
    lower.emit(tree.root_node());
    true
}

fn too_deep(node: Node, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    node.children(&mut node.walk())
        .any(|c| too_deep(c, depth + 1))
}

/// Walks one file's tree into the corpus. `in_fn` is true inside an outermost function, whose bindings are renamed.
struct Lower<'a> {
    src: &'a [u8],
    rel: &'a str,
    file: u32,
    opts: AuditOptions,
    corpus: &'a mut Corpus,
    /// Names bound inside the current function (parameters and locals).
    locals: FxHashSet<String>,
    /// Bound name -> placeholder index, in order of first use within the current function.
    renames: FxHashMap<String, usize>,
    /// Node id of the current function's body, and the token range it produced.
    body: Option<usize>,
    body_range: Option<(usize, usize)>,
    in_fn: bool,
    /// The previous leaf was `.`, `->` or `::`: the next name is a member, never a local.
    after_access: bool,
}

impl Lower<'_> {
    fn emit(&mut self, node: Node) {
        if self.skipped(node) {
            return;
        }
        let start = self.corpus.toks.len();
        if node.kind().contains("comment") {
            return;
        }
        if node.child_count() == 0 {
            self.leaf(node);
        } else if !self.in_fn
            && is_function(node.kind())
            && node.child_by_field_name("body").is_some()
        {
            self.function(node);
            return;
        } else {
            for child in node.children(&mut node.walk()) {
                self.emit(child);
            }
        }
        if self.body == Some(node.id()) {
            self.body_range = Some((start, self.corpus.toks.len()));
        }
    }

    /// An outermost function: its bindings are renamed in every token it produces, and its body is a candidate.
    fn function(&mut self, node: Node) {
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        let mut bindings = FxHashSet::default();
        collect_bindings(node, self.src, &mut bindings);
        self.locals = bindings;
        self.renames.clear();
        self.body = Some(body.id());
        self.body_range = None;
        self.in_fn = true;
        let span_start = self.corpus.toks.len();
        for child in node.children(&mut node.walk()) {
            self.emit(child);
        }
        let span = (span_start, self.corpus.toks.len());
        self.in_fn = false;
        self.locals.clear();
        self.body = None;
        if let Some((start, end)) = self.body_range.take().filter(|&(start, end)| end > start) {
            let name = node
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(self.src).ok())
                .unwrap_or("")
                .to_string();
            self.corpus.fns.push(FnCand {
                file: self.file,
                name,
                line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                start,
                end,
                span,
            });
        }
    }

    fn leaf(&mut self, node: Node) {
        if node.start_byte() == node.end_byte() {
            return;
        }
        let text = node.utf8_text(self.src).unwrap_or("");
        let id = if node.kind() == "identifier" && !self.after_access && self.locals.contains(text)
        {
            let next = self.renames.len();
            let index = *self.renames.entry(text.to_string()).or_insert(next);
            self.corpus.intern(&format!("$L{index}"))
        } else {
            self.corpus.intern(text)
        };
        self.after_access = matches!(text, "." | "->" | "::");
        self.corpus.toks.push(id);
        self.corpus.lines.push(node.start_position().row as u32 + 1);
        self.corpus.files.push(self.file);
    }

    /// True when `node` is left out: a `footnote-allow(duplicate)` comment above it, or test code (unless tests are included).
    /// A directive without a reason is recorded and suppresses nothing.
    fn skipped(&mut self, node: Node) -> bool {
        if !is_item(node.kind()) {
            return false;
        }
        let mut anchor = node;
        let mut prev = node.prev_sibling();
        let (mut test, mut allowed) = (false, false);
        while let Some(p) = prev {
            if p.end_position().row + 1 < anchor.start_position().row {
                break;
            }
            let kind = p.kind();
            if kind.contains("comment") {
                let text = p.utf8_text(self.src).unwrap_or("");
                match directive(text) {
                    Some(Directive::Allowed) => allowed = true,
                    Some(Directive::MissingReason) => {
                        self.corpus.invalid.push(InvalidSuppression {
                            path: self.rel.to_string(),
                            line: p.start_position().row + 1,
                        })
                    }
                    None => {}
                }
            } else if matches!(kind, "attribute_item" | "decorator") {
                test |= attribute_is_test(p, self.src);
            } else {
                break;
            }
            anchor = p;
            prev = p.prev_sibling();
        }
        allowed || (!self.opts.include_tests && (test || is_test_item(node, self.src)))
    }
}

enum Directive {
    Allowed,
    MissingReason,
}

/// `Some` when `comment` is a `footnote-allow(duplicate)` directive, whether or not it gives a reason.
fn directive(comment: &str) -> Option<Directive> {
    let text = comment
        .trim_start_matches(['/', '*', '!', '#', '-', ';', ' ', '\t'])
        .trim_end_matches(['*', '/', ' ', '\t', '\r', '\n']);
    let rest = text.trim().strip_prefix(DIRECTIVE)?;
    let reason = rest.trim().trim_start_matches(':').trim();
    Some(if reason.is_empty() {
        Directive::MissingReason
    } else {
        Directive::Allowed
    })
}

/// Attributes that mark test code: `#[test]`, `#[cfg(test)]`, `#[tokio::test]`.
fn attribute_is_test(attr: Node, src: &[u8]) -> bool {
    attr.utf8_text(src)
        .unwrap_or("")
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        // `cfg(not(test))` is production code.
        .fold((false, ""), |(found, prev), w| {
            if w.is_empty() {
                (found, prev)
            } else {
                (found || (w == "test" && prev != "not"), w)
            }
        })
        .0
}

/// Test code by declaration: a `tests` module, Python `test_*` functions and `Test*` classes, Go `Test*` functions, and
/// Java methods annotated `@Test`.
fn is_test_item(node: Node, src: &[u8]) -> bool {
    let name = node
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(src).ok())
        .unwrap_or("");
    match node.kind() {
        "mod_item" => matches!(name, "tests" | "test"),
        "function_definition" => name.starts_with("test_"),
        "class_definition" => name.starts_with("Test"),
        "function_declaration" => name.starts_with("Test"),
        "method_declaration" => (0..node.child_count()).any(|i| {
            node.child(i).is_some_and(|c| {
                c.kind() == "modifiers" && c.utf8_text(src).is_ok_and(|t| t.contains("@Test"))
            })
        }),
        _ => false,
    }
}

/// Declarations that can carry a directive or test marker: functions, methods, classes, modules and `*_item`,
/// `*_definition` and `*_declaration` nodes.
fn is_item(kind: &str) -> bool {
    kind.contains("function")
        || kind.contains("method")
        || kind.ends_with("_item")
        || kind.ends_with("_definition")
        || kind.ends_with("_declaration")
}

/// Function-like nodes whose bodies are compared. Nested ones are part of their outermost function.
fn is_function(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "function_definition"
            | "function_declaration"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "arrow_function"
            | "function_expression"
            | "generator_function_declaration"
    )
}

/// Every name bound anywhere under `node`.
fn collect_bindings(node: Node, src: &[u8], out: &mut FxHashSet<String>) {
    if is_binding(node)
        && let Ok(text) = node.utf8_text(src)
    {
        out.insert(text.to_string());
    }
    for child in node.children(&mut node.walk()) {
        collect_bindings(child, src, out);
    }
}

/// An identifier that declares a name in one of the supported grammars: a parameter, a variable declared before its `=`,
/// a Rust `let` or `for` pattern, a Python assignment or `for` target, a Java enhanced `for`, an arrow function's
/// parameter, or a Go `:=` or `range` name.
fn is_binding(node: Node) -> bool {
    if node.kind() != "identifier" {
        return false;
    }
    let Some(parent) = node.parent() else {
        return false;
    };
    let field = |name: &str| parent.child_by_field_name(name) == Some(node);
    let kind = parent.kind();
    if kind.contains("param") {
        return true;
    }
    match kind {
        "variable_declarator" | "init_declarator" | "declaration" | "var_spec" | "const_spec" => {
            before_assign(parent, node)
        }
        "let_declaration" | "for_expression" => field("pattern"),
        "tuple_pattern" => true,
        "assignment" | "for_statement" | "for_in_statement" => field("left"),
        "enhanced_for_statement" => field("name"),
        "arrow_function" => field("parameter"),
        "expression_list" => parent.parent().is_some_and(|g| {
            matches!(g.kind(), "short_var_declaration" | "range_clause")
                && g.child_by_field_name("left") == Some(parent)
        }),
        _ => false,
    }
}

/// True when `id` is a child of `decl` that comes before any `=` (the names of a declaration, not its value).
fn before_assign(decl: Node, id: Node) -> bool {
    for child in decl.children(&mut decl.walk()) {
        if child == id {
            return true;
        }
        if child.kind() == "=" {
            return false;
        }
    }
    false
}

/// Splits `items` into classes with equal slices, keeping input order inside each class.
fn split_equal<'a, T: Copy>(items: Vec<T>, slice_of: impl Fn(T) -> &'a [u32]) -> Vec<Vec<T>> {
    let mut classes: Vec<(&'a [u32], Vec<T>)> = Vec::new();
    for item in items {
        let slice = slice_of(item);
        if let Some(pos) = classes.iter().position(|entry| entry.0 == slice) {
            classes[pos].1.push(item);
        } else {
            classes.push((slice, vec![item]));
        }
    }
    classes.into_iter().map(|(_, members)| members).collect()
}

fn hash_ids(ids: &[u32]) -> u64 {
    ids.iter().fold(0u64, |h, &t| {
        h.wrapping_mul(BASE).wrapping_add(u64::from(t) + 1)
    })
}

/// FNV-1a over the token texts: a stable identity for a sequence, independent of how the ids were interned.
fn stable_hash(names: &[String], ids: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &id in ids {
        for b in names[id as usize].bytes().chain(std::iter::once(0x1f)) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Groups function bodies that are equal after normalization. Returns the groups and the token ranges they cover.
fn duplicate_functions(c: &Corpus, opts: AuditOptions) -> (Vec<Finding>, Vec<(usize, usize)>) {
    let mut by_hash: FxHashMap<u64, Vec<usize>> = FxHashMap::default();
    for (i, f) in c.fns.iter().enumerate() {
        if f.end - f.start >= opts.min_function_tokens {
            by_hash
                .entry(hash_ids(&c.toks[f.start..f.end]))
                .or_default()
                .push(i);
        }
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for members in by_hash.into_values() {
        groups.extend(
            split_equal(members, |i| &c.toks[c.fns[i].start..c.fns[i].end])
                .into_iter()
                .filter(|g| g.len() >= 2),
        );
    }
    groups.sort_by_key(|g| g[0]);

    let mut covered = Vec::new();
    let mut findings = Vec::with_capacity(groups.len());
    for group in &groups {
        let rep = &c.fns[group[0]];
        for &i in group {
            covered.push(c.fns[i].span);
        }
        findings.push(Finding {
            id: format!(
                "dup-fn-{:016x}",
                stable_hash(&c.names, &c.toks[rep.start..rep.end])
            ),
            kind: "duplicate_function",
            tokens: rep.end - rep.start,
            occurrences: group
                .iter()
                .map(|&i| {
                    let f = &c.fns[i];
                    Site {
                        path: c.paths[f.file as usize].clone(),
                        name: (!f.name.is_empty()).then(|| f.name.clone()),
                        line: f.line,
                        end_line: f.end_line,
                    }
                })
                .collect(),
        });
    }
    covered.sort_unstable();
    (findings, covered)
}

/// True when token range `start..end` lies inside one covered range (covered ranges do not overlap).
fn is_covered(covered: &[(usize, usize)], start: usize, end: usize) -> bool {
    let idx = covered.partition_point(|&(a, _)| a <= start);
    idx > 0 && covered[idx - 1].1 >= end
}

/// Token sequences of at least `min_block_tokens` that repeat in at least two places, each one maximal to the left and
/// to the right. Occurrences inside a duplicate function are left to that finding.
fn repeated_blocks(c: &Corpus, opts: AuditOptions, covered: &[(usize, usize)]) -> Vec<Finding> {
    let w = opts.min_block_tokens;
    let n = c.toks.len();
    if w == 0 || n < w {
        return Vec::new();
    }
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0u64);
    for &t in &c.toks {
        let last = prefix[prefix.len() - 1];
        prefix.push(last.wrapping_mul(BASE).wrapping_add(u64::from(t) + 1));
    }
    let top = BASE.wrapping_pow(w as u32);
    let mut windows: Vec<(u64, u32)> = (0..=n - w)
        .filter(|&p| c.files[p] == c.files[p + w - 1])
        .map(|p| {
            let hash = prefix[p + w].wrapping_sub(prefix[p].wrapping_mul(top));
            (hash, p as u32)
        })
        .collect();
    windows.sort_unstable();

    let mut classes: Vec<Vec<u32>> = Vec::new();
    let mut i = 0;
    while i < windows.len() {
        let mut j = i + 1;
        while j < windows.len() && windows[j].0 == windows[i].0 {
            j += 1;
        }
        if j - i >= 2 {
            let positions: Vec<u32> = windows[i..j].iter().map(|&(_, p)| p).collect();
            classes.extend(
                split_equal(positions, |p| &c.toks[p as usize..p as usize + w])
                    .into_iter()
                    .filter(|g| g.len() >= 2),
            );
        }
        i = j;
    }
    classes.sort_by_key(|g| g[0]);

    let mut out = Vec::new();
    for class in classes {
        let p0 = class[0] as usize;
        // Every occurrence has the same token before it: the block starts earlier, and that class reports it.
        let extends_left = p0 > 0
            && class.iter().all(|&p| {
                let p = p as usize;
                p > 0 && c.files[p - 1] == c.files[p] && c.toks[p - 1] == c.toks[p0 - 1]
            });
        if extends_left {
            continue;
        }
        let mut len = w;
        while class.iter().all(|&p| {
            let p = p as usize;
            p + len < n && c.files[p + len] == c.files[p] && c.toks[p + len] == c.toks[p0 + len]
        }) {
            len += 1;
        }

        let mut kept: Vec<(usize, usize)> = Vec::new();
        for &p in &class {
            let (start, end) = (p as usize, p as usize + len);
            if is_covered(covered, start, end) {
                continue;
            }
            let lines = c.lines[end - 1] + 1 - c.lines[start];
            if (lines as usize) < opts.min_block_lines {
                continue;
            }
            // Overlapping copies in one file count once: the earlier one is kept.
            if let Some(&(prev_start, prev_end)) = kept.last()
                && c.files[prev_start] == c.files[start]
                && start < prev_end
            {
                continue;
            }
            kept.push((start, end));
        }
        if kept.len() < 2 {
            continue;
        }
        let (first, last) = (kept[0].0, kept[0].1);
        out.push(Finding {
            id: format!(
                "dup-block-{:016x}",
                stable_hash(&c.names, &c.toks[first..last])
            ),
            kind: "repeated_block",
            tokens: last - first,
            occurrences: kept
                .iter()
                .map(|&(start, end)| Site {
                    path: c.paths[c.files[start] as usize].clone(),
                    name: None,
                    line: c.lines[start] as usize,
                    end_line: c.lines[end - 1] as usize,
                })
                .collect(),
        });
    }
    out
}

#[cfg(test)]
mod tests;
