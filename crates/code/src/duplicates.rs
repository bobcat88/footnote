//! Code audit for `footnote code-audit` (#1151, #1152): duplicate functions, repeated token sequences, functions above a
//! cognitive complexity threshold, and import cycles between modules. `code_audit_since` keeps only what is new or worse
//! than at a git revision. Review hints (#1154: pass-through wrappers, single-caller helpers) are never failures; see
//! `hints`.
//!
//! Files are listed, read and parsed with what the code graph already uses (`ts::candidates`, `read::safe_read_source`,
//! `ts::language_for`). Each leaf token of a file becomes an interned id; identifiers bound inside a function (parameters,
//! `let`/`var`/`:=` names, assignment targets) are renamed by order of first use, so `fn a(x)` and `fn b(y)` match.
//! Comments, test code and items under a `footnote-allow(duplicate): <reason>` comment are left out. A body that is one
//! `match` yielding literals (an enum-to-string table) is not a duplicate: every enum has one.
//!
//! Functions are grouped by a hash of their body tokens. Repeated blocks come from a rolling hash over the whole token
//! stream: windows are sorted by hash and only equal-hash runs are compared, so no pair of windows is compared.
//! Import cycles come from the refactor planner's file-level import rules, folded onto `ModuleResolver` modules.
use crate::modules::ModuleResolver;
use crate::read::safe_read_source;
use crate::refactor::{find_cycle_from, import_edges};
use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tree_sitter::{Node, Parser};

mod hints;

/// Smallest function body, in tokens, that is compared with the others.
pub const DEFAULT_MIN_FUNCTION_TOKENS: usize = 25;
/// Shortest repeated token sequence reported as a block.
pub const DEFAULT_MIN_BLOCK_TOKENS: usize = 50;
/// Shortest repeated block, in lines.
pub const DEFAULT_MIN_BLOCK_LINES: usize = 5;
/// Highest cognitive complexity a function may have before it is reported.
pub const DEFAULT_MAX_COMPLEXITY: usize = 25;

/// Deepest syntax tree read. Deeper files are skipped, as the refactor planner skips them, so the walks below stay bounded.
const MAX_DEPTH: usize = 512;
/// Folder depth of the modules that import cycles are counted between, for files with no manifest.
const MODULE_DEPTH: usize = 2;
/// The suppression directive: `footnote-allow(duplicate): <reason>`. A reason is required.
const DIRECTIVE: &str = "footnote-allow(duplicate)";
/// The hint directive: `footnote-allow(abstraction): <reason>` leaves a function out of the review hints.
const HINT_DIRECTIVE: &str = "footnote-allow(abstraction)";
const BASE: u64 = 1_000_003;

/// Thresholds and scope of one audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AuditOptions {
    pub min_function_tokens: usize,
    pub min_block_tokens: usize,
    pub min_block_lines: usize,
    pub include_tests: bool,
    pub max_complexity: usize,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            min_function_tokens: DEFAULT_MIN_FUNCTION_TOKENS,
            min_block_tokens: DEFAULT_MIN_BLOCK_TOKENS,
            min_block_lines: DEFAULT_MIN_BLOCK_LINES,
            include_tests: false,
            max_complexity: DEFAULT_MAX_COMPLEXITY,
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

/// A `footnote-allow(duplicate)` or `footnote-allow(abstraction)` comment without a reason. It suppresses nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvalidSuppression {
    pub path: String,
    pub line: usize,
}

/// A function whose cognitive complexity is above the threshold. `id` names it by path and name, so a base comparison
/// matches it across edits that move it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComplexFunction {
    pub id: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub line: usize,
    pub end_line: usize,
    pub score: usize,
}

/// A review hint, never a failure. `kind` is `pass_through_wrapper` (`callee` is what it forwards to) or
/// `single_caller_helper` (`caller` is the one call). The id names the function by path and name, as `ComplexFunction` does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hint {
    pub id: String,
    pub kind: &'static str,
    pub path: String,
    pub name: String,
    pub line: usize,
    pub end_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callee: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller: Option<Site>,
}

/// Modules that import each other in a loop. `modules` is a witness path: it starts and ends on the same module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportCycle {
    pub id: String,
    pub modules: Vec<String>,
}

/// Summary counts for the final (possibly diff-scoped) `AuditReport`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AuditCounts {
    pub duplicate_functions: usize,
    pub repeated_blocks: usize,
    pub complex_functions: usize,
    pub import_cycles: usize,
    pub pass_through_wrappers: usize,
    pub single_caller_helpers: usize,
    pub invalid_suppressions: usize,
}

impl AuditCounts {
    fn of(report: &AuditReport) -> Self {
        let mut duplicate_functions = 0;
        let mut repeated_blocks = 0;
        for f in &report.findings {
            match f.kind {
                "duplicate_function" => duplicate_functions += 1,
                "repeated_block" => repeated_blocks += 1,
                _ => {}
            }
        }
        let mut pass_through_wrappers = 0;
        let mut single_caller_helpers = 0;
        for h in &report.hints {
            match h.kind {
                "pass_through_wrapper" => pass_through_wrappers += 1,
                "single_caller_helper" => single_caller_helpers += 1,
                _ => {}
            }
        }
        Self {
            duplicate_functions,
            repeated_blocks,
            complex_functions: report.complex_functions.len(),
            import_cycles: report.import_cycles.len(),
            pass_through_wrappers,
            single_caller_helpers,
            invalid_suppressions: report.invalid_suppressions.len(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AuditReport {
    pub options: AuditOptions,
    pub files_scanned: usize,
    pub functions_scanned: usize,
    pub tokens_scanned: usize,
    pub counts: AuditCounts,
    pub findings: Vec<Finding>,
    pub complex_functions: Vec<ComplexFunction>,
    pub import_cycles: Vec<ImportCycle>,
    /// Review hints, never failures (`hints`).
    pub hints: Vec<Hint>,
    pub invalid_suppressions: Vec<InvalidSuppression>,
    /// The base ref this report is compared with (`code_audit_since`); absent for a plain audit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Findings that were already at the base, left out of this report.
    pub pre_existing: usize,
}

impl AuditReport {
    /// Drops what `before` already reports and keeps new findings, findings with more copies than before, functions more
    /// complex than before, new cycles, new hints and invalid suppressions beyond what `before` had per file. Returns
    /// how many were dropped.
    fn keep_new_or_worse(&mut self, before: &AuditReport) -> usize {
        let copies: FxHashMap<&str, usize> = before
            .findings
            .iter()
            .map(|f| (f.id.as_str(), f.occurrences.len()))
            .collect();
        let scores: FxHashMap<&str, usize> = before
            .complex_functions
            .iter()
            .map(|c| (c.id.as_str(), c.score))
            .collect();
        let cycles: FxHashSet<&str> = before.import_cycles.iter().map(|c| c.id.as_str()).collect();
        let hint_ids: FxHashSet<&str> = before.hints.iter().map(|h| h.id.as_str()).collect();
        let mut pre_invalid: FxHashMap<&str, usize> = FxHashMap::default();
        for inv in &before.invalid_suppressions {
            *pre_invalid.entry(inv.path.as_str()).or_insert(0) += 1;
        }
        let count = |r: &AuditReport| {
            r.findings.len()
                + r.complex_functions.len()
                + r.import_cycles.len()
                + r.hints.len()
                + r.invalid_suppressions.len()
        };
        let total = count(self);
        self.findings.retain(|f| {
            copies
                .get(f.id.as_str())
                .is_none_or(|&n| f.occurrences.len() > n)
        });
        self.complex_functions
            .retain(|c| scores.get(c.id.as_str()).is_none_or(|&s| c.score > s));
        self.import_cycles
            .retain(|c| !cycles.contains(c.id.as_str()));
        self.hints.retain(|h| !hint_ids.contains(h.id.as_str()));
        self.invalid_suppressions.retain(|inv| {
            if let Some(left) = pre_invalid.get_mut(inv.path.as_str())
                && *left > 0
            {
                *left -= 1;
                return false;
            }
            true
        });
        self.counts = AuditCounts::of(self);
        total - count(self)
    }
}

/// Audits the working tree under `root`: duplicate functions, repeated blocks, functions above `max_complexity` and import
/// cycles. Output is deterministic: files are visited in path order.
pub fn code_audit(root: &Path, opts: AuditOptions) -> Result<AuditReport> {
    let mut corpus = Corpus::default();
    let mut files = crate::ts::candidates(root);
    files.sort();
    files.dedup();
    let mut scanned = Vec::new();
    for rel in &files {
        if crate::ts::language_for(rel).is_none() {
            continue;
        }
        if crate::ts::is_minified_or_bundle(rel, None) || is_bindgen_file_name(rel) {
            continue;
        }
        let Ok(guarded) = safe_read_source(root, rel) else {
            continue;
        };
        if crate::ts::is_minified_or_bundle(rel, Some(guarded.text.as_bytes())) {
            continue;
        }
        // Test files are read only for the names they use, so a helper that a test calls is not single-caller.
        let names_only = !opts.include_tests && is_test_file(rel);
        let parsed = lower_file(&mut corpus, rel, &guarded.text, opts, names_only);
        if parsed && !names_only {
            scanned.push(rel.clone());
        }
    }
    let (mut findings, covered) = duplicate_functions(&corpus, opts);
    findings.extend(repeated_blocks(&corpus, opts, &covered));
    let mut report = AuditReport {
        options: opts,
        files_scanned: scanned.len(),
        functions_scanned: corpus.fns.len(),
        tokens_scanned: corpus.toks.len(),
        counts: AuditCounts::default(),
        findings,
        complex_functions: complex_functions(&corpus, opts.max_complexity),
        import_cycles: import_cycles(root, &scanned),
        hints: hints::review_hints(&corpus),
        invalid_suppressions: corpus.invalid,
        base: None,
        pre_existing: 0,
    };
    report.counts = AuditCounts::of(&report);
    Ok(report)
}

/// `code_audit` of the working tree, reduced to what is new or worse than at `base` (a commit, tag or branch). The base is
/// audited from a temporary checkout of that revision with the same rules, so both sides are comparable.
pub fn code_audit_since(root: &Path, base: &str, opts: AuditOptions) -> Result<AuditReport> {
    let before_checkout = crate::diff::checkout_revision(root, base)?;
    let before = code_audit(before_checkout.path(), opts)?;
    let mut report = code_audit(root, opts)?;
    report.pre_existing = report.keep_new_or_worse(&before);
    report.base = Some(base.to_string());
    Ok(report)
}

/// Functions above `max` in cognitive complexity, in file order. Same-named functions in one file (`draw` in two impls)
/// are told apart by their order there, so each has its own id.
fn complex_functions(c: &Corpus, max: usize) -> Vec<ComplexFunction> {
    let mut ordinal: FxHashMap<(u32, &str), usize> = FxHashMap::default();
    let mut out = Vec::new();
    for f in &c.fns {
        let seen = ordinal.entry((f.file, f.name.as_str())).or_insert(0);
        *seen += 1;
        if f.score <= max {
            continue;
        }
        let path = c.paths[f.file as usize].clone();
        let name = (!f.name.is_empty()).then(|| f.name.clone());
        let id = match &name {
            Some(name) => format!("complex:{path}::{name}#{seen}"),
            None => format!("complex:{path}:{}", f.line),
        };
        out.push(ComplexFunction {
            id,
            path,
            name,
            line: f.line,
            end_line: f.end_line,
            score: f.score,
        });
    }
    out
}

/// Import cycles between modules: the file edges of `files` folded onto `ModuleResolver` modules. Ancestor/descendant
/// edges (such as `src` <-> `src/hook` or `.` <-> `simulator`) are ignored so module-tree links are not reported as
/// cycles. Each cycle is reported once, as a closed path that starts at its first module.
fn import_cycles(root: &Path, files: &[String]) -> Vec<ImportCycle> {
    let module_of = ModuleResolver::from_root(root, MODULE_DEPTH)
        .resolve_all(files)
        .0;
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (from, targets) in import_edges(root, files) {
        let Some(a) = module_of.get(&from) else {
            continue;
        };
        for to in targets {
            let Some(b) = module_of.get(&to) else {
                continue;
            };
            if b == a || is_ancestor_module(a, b) || is_ancestor_module(b, a) {
                continue;
            }
            edges.entry(a.clone()).or_default().insert(b.clone());
        }
    }
    let mut seen: FxHashSet<String> = FxHashSet::default();
    let mut out = Vec::new();
    for start in edges.keys() {
        if seen.contains(start) {
            continue;
        }
        let Some(path) = find_cycle_from(&edges, start) else {
            continue;
        };
        seen.extend(path.iter().cloned());
        let mut members: Vec<&str> = path.iter().map(String::as_str).collect();
        members.sort_unstable();
        members.dedup();
        out.push(ImportCycle {
            id: format!("cycle:{}", members.join(",")),
            modules: path,
        });
    }
    out
}

/// True when `parent` is a strict ancestor module of `child` (`"."` contains every nested module; `"src"` contains
/// `"src/hook"`, not `"src2"`).
fn is_ancestor_module(parent: &str, child: &str) -> bool {
    if parent == child {
        return false;
    }
    if parent == "." {
        return true;
    }
    child
        .strip_prefix(parent)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether a repo-relative path names a generated `bindgen_*.rs` file (case-insensitive).
fn is_bindgen_file_name(rel: &str) -> bool {
    let name = rel.rsplit(['/', '\\']).next().unwrap_or(rel);
    let lower = name.to_ascii_lowercase();
    lower.starts_with("bindgen_") && lower.ends_with(".rs")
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
    /// Identifier occurrences by interned name, in every parsed file, test code included.
    uses: FxHashMap<u32, usize>,
    /// Call sites by interned callee name: `(file, line)`.
    calls: FxHashMap<u32, Vec<(u32, usize)>>,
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
    /// Cognitive complexity of the body (`cognitive`).
    score: usize,
    /// Private, with no attribute, decorator or `footnote-allow(abstraction)`: a function the hints may name.
    private: bool,
    /// The callee, when the body only forwards its parameters to it (`hints::forwarded_call`).
    callee: Option<String>,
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

/// Parses one file and appends its tokens and functions to `corpus`. With `names_only`, it adds only the names it uses and
/// calls. Returns false when the file could not be parsed.
fn lower_file(
    corpus: &mut Corpus,
    rel: &str,
    text: &str,
    opts: AuditOptions,
    names_only: bool,
) -> bool {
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
    if names_only {
        lower.note_names(tree.root_node());
    } else {
        lower.emit(tree.root_node());
    }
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
            self.note_names(node);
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
        // An enum-to-string table is left out of the token stream, so neither its function nor any block inside it is compared.
        if is_literal_table(body) {
            self.note_names(node);
            return;
        }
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
            let name = function_name(node, self.src).unwrap_or("").to_string();
            let mut score = 0;
            cognitive(body, 0, self.src, &mut score);
            let private = !name.is_empty() && self.is_hint_candidate(node, &name);
            let callee = private
                .then(|| hints::forwarded_call(node, body, self.src, &name))
                .flatten();
            self.corpus.fns.push(FnCand {
                file: self.file,
                name,
                line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                start,
                end,
                span,
                score,
                private,
                callee,
            });
        }
    }

    fn leaf(&mut self, node: Node) {
        self.note_name(node);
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
        let (mut test, mut allowed) = (false, false);
        for p in hints::leading(node) {
            if p.kind().contains("comment") {
                let text = p.utf8_text(self.src).unwrap_or("");
                match directive(text) {
                    Some((DIRECTIVE, Directive::Allowed)) => allowed = true,
                    Some((_, Directive::MissingReason)) => {
                        self.corpus.invalid.push(InvalidSuppression {
                            path: self.rel.to_string(),
                            line: p.start_position().row + 1,
                        })
                    }
                    _ => {}
                }
            } else {
                test |= attribute_is_test(p, self.src);
            }
        }
        allowed || (!self.opts.include_tests && (test || is_test_item(node, self.src)))
    }
}

enum Directive {
    Allowed,
    MissingReason,
}

/// `Some` when `comment` is a `footnote-allow(duplicate)` or `footnote-allow(abstraction)` directive: its name, and whether
/// it gives a reason.
fn directive(comment: &str) -> Option<(&'static str, Directive)> {
    let text = comment
        .trim_start_matches(['/', '*', '!', '#', '-', ';', ' ', '\t'])
        .trim_end_matches(['*', '/', ' ', '\t', '\r', '\n'])
        .trim();
    let (name, rest) = [DIRECTIVE, HINT_DIRECTIVE]
        .into_iter()
        .find_map(|name| text.strip_prefix(name).map(|rest| (name, rest)))?;
    let reason = rest.trim().trim_start_matches(':').trim();
    let state = if reason.is_empty() {
        Directive::MissingReason
    } else {
        Directive::Allowed
    };
    Some((name, state))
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
        "method_declaration" => node.children(&mut node.walk()).any(|c| {
            c.kind() == "modifiers" && c.utf8_text(src).is_ok_and(|t| t.contains("@Test"))
        }),
        _ => false,
    }
}

/// Declarations that can carry a directive or test marker: functions, methods, classes, modules, `export_statement`,
/// and `*_item`, `*_definition` and `*_declaration` nodes.
fn is_item(kind: &str) -> bool {
    kind.contains("function")
        || kind.contains("method")
        || kind.ends_with("_item")
        || kind.ends_with("_definition")
        || kind.ends_with("_declaration")
        || kind == "export_statement"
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

/// Name of a function-like node: the `name` field directly, or for C/C++ `function_definition` nodes the name nested
/// under `declarator`.
fn function_name<'a>(node: Node, src: &'a [u8]) -> Option<&'a str> {
    if let Some(name) = node.child_by_field_name("name") {
        return name.utf8_text(src).ok();
    }
    if node.kind() != "function_definition" {
        return None;
    }
    let mut cur = node.child_by_field_name("declarator")?;
    for _ in 0..16 {
        match cur.kind() {
            "identifier" | "field_identifier" | "qualified_identifier" | "destructor_name" => {
                return cur.utf8_text(src).ok();
            }
            _ => cur = unwrap_declarator(cur)?,
        }
    }
    None
}

/// One step into a C/C++ declarator wrapper (`function_declarator`, pointer, reference, parens, attribute or array).
fn unwrap_declarator(node: Node) -> Option<Node> {
    match node.kind() {
        "function_declarator" => node.child_by_field_name("declarator"),
        "pointer_declarator"
        | "reference_declarator"
        | "parenthesized_declarator"
        | "attributed_declarator"
        | "array_declarator" => node
            .child_by_field_name("declarator")
            .or_else(|| node.named_child(0)),
        _ => None,
    }
}

/// Branch and loop kinds across the supported grammars. Each one adds 1 plus its nesting depth.
const CONTROL: &[&str] = &[
    "while_expression",
    "while_statement",
    "loop_expression",
    "for_expression",
    "for_statement",
    "for_in_statement",
    "enhanced_for_statement",
    "do_statement",
    "match_expression",
    "match_statement",
    "switch_statement",
    "switch_expression",
    "expression_switch_statement",
    "type_switch_statement",
    "catch_clause",
    "except_clause",
    "conditional_expression",
    "ternary_expression",
];
/// Kinds whose contents sit one level deeper, without adding to the score: closures and nested functions.
const NESTED: &[&str] = &[
    "closure_expression",
    "lambda",
    "lambda_expression",
    "func_literal",
];
/// Rust literal kinds: a `match` arm that yields one of these belongs to an enum-to-string table.
const LITERALS: &[&str] = &[
    "string_literal",
    "raw_string_literal",
    "char_literal",
    "integer_literal",
    "float_literal",
    "boolean_literal",
];

/// A body that is one `match` whose arms all yield a literal: the enum-to-string tables that repeat in every enum.
fn is_literal_table(body: Node) -> bool {
    let stmts: Vec<Node> = body
        .named_children(&mut body.walk())
        .filter(|n| !n.is_extra())
        .collect();
    let [first] = stmts.as_slice() else {
        return false;
    };
    // The grammar wraps a block-like `match` in an expression statement.
    let only = if first.kind() == "expression_statement" {
        first
            .named_children(&mut first.walk())
            .next()
            .unwrap_or(*first)
    } else {
        *first
    };
    if only.kind() != "match_expression" {
        return false;
    }
    let Some(block) = only.child_by_field_name("body") else {
        return false;
    };
    let arms: Vec<Node> = block
        .named_children(&mut block.walk())
        .filter(|n| !n.is_extra())
        .collect();
    !arms.is_empty()
        && arms.iter().all(|arm| {
            arm.kind() == "match_arm"
                && arm
                    .child_by_field_name("value")
                    .is_some_and(|v| LITERALS.contains(&v.kind()))
        })
}

fn is_if(kind: &str) -> bool {
    matches!(kind, "if_expression" | "if_statement")
}

/// An `if` that continues an `if`: the `if` after an `else` (Rust, JavaScript), or the `alternative` of an `if` (Go, Java).
fn is_else_if(node: Node) -> bool {
    node.parent().is_some_and(|p| {
        p.kind() == "else_clause"
            || (is_if(p.kind()) && p.child_by_field_name("alternative") == Some(node))
    })
}

/// The operator of a boolean node (`&&`, `||`, `and`, `or`).
fn logical_op<'a>(node: Node, src: &'a [u8]) -> Option<&'a str> {
    if !matches!(node.kind(), "binary_expression" | "boolean_operator") {
        return None;
    }
    let op = node.child_by_field_name("operator")?.utf8_text(src).ok()?;
    matches!(op, "&&" | "||" | "and" | "or").then_some(op)
}

/// Cognitive complexity, after Sonar's rules over tree-sitter kinds, added into `score`. Each `if`, `else if`, `else`, loop,
/// `match`/`switch`, `catch`/`except` and ternary adds 1, and a structure also adds its nesting depth. Each run of one
/// boolean operator adds 1. Closures and nested functions add nesting, not score.
fn cognitive(node: Node, nesting: usize, src: &[u8], score: &mut usize) {
    let kind = node.kind();
    let mut inner = nesting;
    if is_if(kind) {
        if is_else_if(node) {
            *score += 1;
        } else {
            *score += 1 + nesting;
            inner = nesting + 1;
        }
        // A bare `else` block in the `alternative` field (Go, Java). Rust, JavaScript and Python wrap theirs in
        // `else_clause` or `elif_clause`.
        if node.child_by_field_name("alternative").is_some_and(|alt| {
            !matches!(alt.kind(), "else_clause" | "elif_clause") && !is_if(alt.kind())
        }) {
            *score += 1;
        }
    } else if kind == "elif_clause" {
        *score += 1;
    } else if kind == "else_clause" {
        if !node.children(&mut node.walk()).any(|c| is_if(c.kind())) {
            *score += 1;
        }
    } else if CONTROL.contains(&kind) {
        *score += 1 + nesting;
        inner = nesting + 1;
    } else if NESTED.contains(&kind) || is_function(kind) {
        inner = nesting + 1;
    } else if let Some(op) = logical_op(node, src)
        && node.parent().and_then(|p| logical_op(p, src)) != Some(op)
    {
        *score += 1;
    }
    for child in node.children(&mut node.walk()) {
        cognitive(child, inner, src, score);
    }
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
