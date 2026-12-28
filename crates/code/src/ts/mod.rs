//! The tree-sitter base layer (CODE-GRAPH-DESIGN.md section 12): definitions, calls and imports parsed inside the binary for
//! every supported language, with no outside indexer and no build. A call is linked only when it resolves: to a definition in
//! the same file, through the file's imports (a project module or an outside package), or to a name defined once in the
//! project. An ambiguous call gets no link: precision over recall. Links made here are graded `resolved`, not `compiler`.
//! The output has the same shape as a SCIP index, so the graph, lookups and the map need nothing new.
use crate::scip::Document;
#[cfg(test)]
use crate::scip::{DEFINITION, TEST};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tree_sitter::{Language, Node};

mod c;
pub(crate) mod cobol;
mod cpp;
pub(crate) mod cpp_plugin;
pub(crate) mod hlasm;
pub(crate) mod jcl;
mod link;
mod mainframe;
mod resolve;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Lang {
    Rust,
    Ts,
    Tsx,
    Js,
    Python,
    Java,
    Go,
    C,
    Cobol,
    Jcl,
    Hlasm,
    Cpp,
}

fn lang_of(path: &str) -> Option<Lang> {
    Some(match path.rsplit('.').next()? {
        "rs" => Lang::Rust,
        "ts" | "mts" | "cts" => Lang::Ts,
        "tsx" => Lang::Tsx,
        "js" | "jsx" | "mjs" | "cjs" => Lang::Js,
        "py" => Lang::Python,
        "java" => Lang::Java,
        "go" => Lang::Go,
        // A `.h` file is C unless a C++ source sits in its folder (checked where the project's files are listed).
        "c" | "h" | "H" => Lang::C,
        // Copybooks too: a procedure division copybook holds paragraphs. COBOL files are often upper case (`PROG.CBL`).
        "cbl" | "cob" | "cobol" | "cpy" | "copy" | "cpb" | "CBL" | "COB" | "COBOL" | "CPY"
        | "COPY" | "CPB" => Lang::Cobol,
        "jcl" | "proc" | "prc" | "JCL" | "PROC" | "PRC" => Lang::Jcl,
        "hlasm" | "mlc" | "hlasm390" | "asm" | "s" | "HLASM" | "MLC" | "HLASM390" | "ASM" | "S" => {
            Lang::Hlasm
        }
        ext if cpp_plugin::is_cpp_extension(ext) => Lang::Cpp,
        _ => return None,
    })
}

/// Canonical lowercase language id for a repo-relative source file path.
pub(crate) fn lang_name(path: &str) -> Option<&'static str> {
    Some(match lang_of(path)? {
        Lang::Rust => "rust",
        Lang::Ts | Lang::Tsx => "typescript",
        Lang::Js => "javascript",
        Lang::Python => "python",
        Lang::Java => "java",
        Lang::Go => "go",
        Lang::C => "c",
        Lang::Cobol => "cobol",
        Lang::Jcl => "jcl",
        Lang::Hlasm => "hlasm",
        Lang::Cpp => "cpp",
    })
}

/// The tree-sitter grammar of a source file, when it has one (COBOL, JCL and HLASM are read by line scanners).
pub(crate) fn language_for(path: &str) -> Option<Language> {
    grammar(lang_of(path)?).map(|g| g.0)
}

/// Short content-addressed cache key for parser `FileFacts` across projects (`None` when extraction depends on path).
pub(crate) fn lang_cache_key(path: &str) -> Option<&'static str> {
    Some(match lang_of(path)? {
        Lang::Rust => "rs",
        Lang::Ts => "ts",
        Lang::Tsx => "tsx",
        Lang::Js => "js",
        Lang::Python => "py",
        Lang::Java => "java",
        Lang::Go => "go",
        Lang::C => "c",
        Lang::Cpp => "cpp",
        // `cobol::extract`, `jcl::extract`, and `hlasm::extract` record path-relative metadata, so skip cross-project sharing.
        Lang::Cobol | Lang::Jcl | Lang::Hlasm => return None,
    })
}

/// A language's tree-sitter grammar, its tags query and its import query; `None` for COBOL, which is read by a line scanner.
fn grammar(l: Lang) -> Option<(Language, &'static str, &'static str)> {
    Some(match l {
        Lang::Rust => (
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::TAGS_QUERY,
            "(use_declaration argument: (_) @imp)",
        ),
        Lang::Ts => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            tree_sitter_typescript::TAGS_QUERY,
            JS_IMPORTS,
        ),
        Lang::Tsx => (
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            tree_sitter_typescript::TAGS_QUERY,
            JS_IMPORTS,
        ),
        Lang::Js => (
            tree_sitter_javascript::LANGUAGE.into(),
            tree_sitter_javascript::TAGS_QUERY,
            JS_IMPORTS,
        ),
        Lang::Python => (
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_python::TAGS_QUERY,
            "(import_statement) @imp (import_from_statement) @imp",
        ),
        Lang::Java => (
            tree_sitter_java::LANGUAGE.into(),
            tree_sitter_java::TAGS_QUERY,
            "(import_declaration) @imp",
        ),
        Lang::Go => (
            tree_sitter_go::LANGUAGE.into(),
            tree_sitter_go::TAGS_QUERY,
            "(import_spec) @imp",
        ),
        Lang::C => (tree_sitter_c::LANGUAGE.into(), c::TYPES, c::INCLUDES),
        Lang::Cpp => (cpp_plugin::language()?, cpp::TYPES, c::INCLUDES),
        Lang::Cobol | Lang::Jcl | Lang::Hlasm => return None,
    })
}

const JS_IMPORTS: &str = "(import_statement) @imp";
/// `export { a, b as c } from './x'` and `export * from './x'`: names a module hands on from another one (#404).
/// Includes the tree-sitter error-recovery shapes for `export ... from "..." with/assert { ... }` (`tree-sitter-javascript`
/// 0.25.0 and `tree-sitter-typescript` 0.23.2 recover them as `labeled_statement`, `expression_statement`, or direct `ERROR`).
const JS_REEXPORTS: &str = concat!(
    "(export_statement source: (string)) @reexp ",
    "(labeled_statement label: (statement_identifier) @_lbl ",
    "(ERROR \"from\" source: (string) \"{\") @reexp ",
    "(#eq? @_lbl \"export\")) ",
    "(expression_statement (identifier) @_lbl ",
    "(ERROR \"from\" source: (string) \"{\") @reexp ",
    "(#eq? @_lbl \"export\")) ",
    "(ERROR \"export\" \"from\" source: (string) \"{\") @reexp",
);
/// How many re-export hops (`index.ts` -> `index.ts` -> the file that defines the name) are followed.
const MAX_REEXPORT_HOPS: u8 = 4;
/// The JavaScript tags query leaves `constructor` out of its method pattern (`#not-eq? @name "constructor"`). It is a definition
/// here so the calls in its body have a caller (#405); `Def::ctor` keeps it out of every by-name lookup.
const JS_CONSTRUCTOR: &str = "(method_definition name: (property_identifier) @name (#eq? @name \"constructor\")) @definition.constructor";
const RUST_PATH_CALLS: &str =
    "(call_expression function: (scoped_identifier name: (identifier) @name)) @reference.call";
const RUST_FIELDS: &str = "(struct_item name: (type_identifier) @s body: (field_declaration_list (field_declaration name: (field_identifier) @f type: (_) @t)))";

/// Folders that hold dependencies, builds or caches, never the project's own code.
const SKIP: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    ".next",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".mypy_cache",
    ".gradle",
    "bin",
    "obj",
    "coverage",
];
pub(crate) const MAX_FILE: u64 = 1 << 20;
/// How many files the parser reads; the first ones in path order, past it a file never gets facts (#315).
pub(crate) const MAX_FILES: usize = 20_000;
/// The most source bytes one parser build holds: files are read in path order until the next would pass it, and the build
/// reports the cut (`Parsed::truncated`). Every file stays resident until extraction ends, so without it `MAX_FILES` x
/// `MAX_FILE` would allow 20 GB (#517).
pub(crate) const MAX_TOTAL_BYTES: u64 = 512 << 20;

/// One definition: its name, kind (`function` or `type`), the file, the name's range and the whole item's range.
#[derive(Serialize, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
struct Def {
    name: String,
    #[serde(deserialize_with = "def_kind")]
    kind: Kind,
    file: usize,
    range: [i32; 4],
    span: [i32; 4],
    signature: String,
    /// Rust: the type whose `impl` (or trait) holds this function, and its declared return type with `Self` spelled out.
    owner: Option<String>,
    ret: Option<String>,
    /// Java: how many parameters, or `None` for a varargs method; tells overloads apart by argument count.
    arity: Option<usize>,
    /// Rust: true when the function is `#[test]` or lives inside a test module / `#[cfg(test)]` scope.
    is_test: bool,
    /// TypeScript and JavaScript: a class `constructor`. A definition so its calls have a caller, never a callee by name (#405).
    ctor: bool,
    /// A `class` definition (a `type` that is not an interface or module): the only target of `new X(..)`.
    class: bool,
    /// Rust: the `impl` names its type through a path (`impl Trait for io::Error`), so `owner` is only the last word and
    /// could be a dependency's type that shares a name with ours (#406).
    qualified_owner: bool,
    /// Rust: a tuple variant of an enum (`Kind::Regex(s)`), with the enum as `owner`. Reached through its enum's path, as a
    /// method is, never by its bare name: a variant called `Error` must not make the type `Error` ambiguous (#413).
    variant: bool,
    #[serde(default)]
    link: Link,
    /// C++: a declaration without a body (a prototype, a method declared in its class), which stands for the definition
    /// elsewhere when the project has one (`cpp::finish` drops it then).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    decl: bool,
    /// C++: how few arguments a call may pass (the parameters without a default value), with `arity` the most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_args: Option<usize>,
    /// C++: the parameter types and the `const` of a method, as written without names or defaults: what tells overloads
    /// apart, and a declaration from the definition of the same overload.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    overload: String,
    /// C++: enclosing namespace path (`"lib::detail"`), empty for global namespace.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    ns: String,
}

impl Def {
    pub(super) fn new(
        name: String,
        kind: Kind,
        range: [i32; 4],
        span: [i32; 4],
        signature: String,
    ) -> Self {
        Self {
            name,
            kind,
            file: 0,
            range,
            span,
            signature,
            owner: None,
            ret: None,
            arity: None,
            is_test: false,
            ctor: false,
            class: false,
            qualified_owner: false,
            variant: false,
            link: Link::default(),
            decl: false,
            min_args: None,
            overload: String::new(),
            ns: String::new(),
        }
    }
}

pub(crate) fn cargo_package_name(text: &str) -> Option<String> {
    let mut in_package = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == "name"
        {
            let name = strip_quotes(v);
            if !name.is_empty() {
                return Some(name.replace('-', "_"));
            }
        }
    }
    None
}

pub(crate) fn strip_quotes(s: &str) -> &str {
    s.trim().trim_matches(['"', '\'', '`'])
}

pub(super) fn truncate_sig(s: &str) -> String {
    s.chars().take(200).collect()
}

pub(super) fn truncate_first_line_sig(s: &str) -> String {
    truncate_sig(s.lines().next().unwrap_or("").trim())
}

/// Bounded 8-level breadth-first search over unique nodes, returning `Some(R)` when `visit` breaks early.
pub(super) fn bfs_bounded<N, R>(
    seed: N,
    mut visit: impl FnMut(&[N]) -> std::ops::ControlFlow<R>,
    mut neighbors: impl FnMut(&N, &mut Vec<N>),
) -> Option<R>
where
    N: Eq + std::hash::Hash + Clone,
{
    let mut level = vec![seed.clone()];
    let mut seen = FxHashSet::default();
    seen.insert(seed);
    for _ in 0..8 {
        if let std::ops::ControlFlow::Break(hit) = visit(&level) {
            return Some(hit);
        }
        let mut next = Vec::new();
        for node in &level {
            neighbors(node, &mut next);
        }
        next.retain(|n| seen.insert(n.clone()));
        if next.is_empty() {
            break;
        }
        level = next;
    }
    None
}

/// C: how far a definition is seen. A `static` function is the file's own; a function-like macro is a definition of last
/// resort (a real function of its name wins).
#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Link {
    #[default]
    External,
    Internal,
    Macro,
}

/// A definition's kind. An alias, so serde's derive does not read it as text borrowed from the input.
type Kind = &'static str;

/// A cached definition's kind, back to the `'static` text the parser gives it (`function`, `type`, `module` or `value`).
fn def_kind<'de, D: serde::Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    match String::deserialize(d)?.as_str() {
        "function" => Ok("function"),
        "type" => Ok("type"),
        "module" => Ok("module"),
        "value" => Ok("value"),
        other => Err(serde::de::Error::custom(format!("unknown kind {other}"))),
    }
}

/// One `export ... from 'module'` statement of a JavaScript or TypeScript file (#404).
#[derive(Serialize, Deserialize)]
struct ReExport {
    module: String,
    /// `(exported name, name in `module`)` for `{ a, b as c }`; `None` for `export *`.
    names: Option<Vec<(String, String)>>,
}

/// One name a Python `import` or `from .. import ..` statement binds (#411).
#[derive(Serialize, Deserialize)]
struct PyImport {
    /// The name bound in the file (`Blueprint`, `flask`, `p` for `import pkg as p`); empty for `import *`.
    bound: String,
    /// The module as written, with its leading dots: `flask`, `.blueprints`, `..`.
    module: String,
    /// `from module import name [as bound]`: the name in `module`; `None` for `import module [as bound]` and `import *`.
    name: Option<String>,
    star: bool,
    /// Outside any function, class or lambda: the only imports a package hands its names on through.
    module_level: bool,
}

/// What a Rust method call is called on, as steps the method tables can follow: `self.store.open()?` is the impl's type,
/// then field `store`, then method `open`, then `?`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Base {
    Type(String),
    /// `Type::f()`: whatever `f` returns.
    Static(String, String),
    /// Python and TypeScript `make()`: a class constructor when `make` is a project class, else what the one free function
    /// `make` declares it returns.
    Call(String),
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Step {
    Field(String),
    Call(String),
    Try,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
enum FieldSpec {
    /// Explicit type annotation on a class/struct/interface/record field, parameter property, or `self.x: T`.
    Explicit(String),
    /// Constructor or class-level initializer value (`Some((base, steps))`), or `None` when the RHS type is unknown.
    Init(Option<(Base, Vec<Step>)>),
    /// Assignment in a non-constructor method (`Some((base, steps))`), or `None` when the RHS type is unknown.
    Reassign(Option<(Base, Vec<Step>)>),
}

/// One call: the called name, its qualifier (`os` in `os.path.join`, `self`, or empty) and where it is.
#[derive(Serialize, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
struct Call {
    name: String,
    qualifier: String,
    /// Called on a value (`obj.f()`), not through a path (`a::f()`) or bare: only `self`/`this` or an imported module may resolve it.
    member: bool,
    /// Rust member calls: the receiver, when it can be traced to a type.
    recv: Option<(Base, Vec<Step>)>,
    /// Java: how many arguments the call passes.
    args: Option<usize>,
    /// Java bare calls: the named classes around the call.
    within: Vec<String>,
    file: usize,
    range: [i32; 4],
    /// Found inside a Rust macro's arguments: linked with `scip::MACRO_ARG`, so a compiler graph can take it (#197).
    in_macro: bool,
    /// TypeScript and JavaScript `new X(..)`: a call to the class `X`, and to nothing else.
    is_new: bool,
    /// Python member calls: the receiver, when it is one plain name that no enclosing function rebinds (`flask` in
    /// `flask.Flask()`), so an import of that name may be the module the call goes through (#411).
    module_alias: Option<String>,
    /// C++: the call is a method or function declaration's own name, a reference to the definition from the declaring file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    decl: bool,
    /// C++: enclosing namespace path (`"lib::detail"`), empty for global namespace.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    ns: String,
}

impl Call {
    pub(super) fn new(name: String, qualifier: String, range: [i32; 4]) -> Self {
        Self {
            name,
            qualifier,
            member: false,
            recv: None,
            args: None,
            within: Vec::new(),
            file: 0,
            range,
            in_macro: false,
            is_new: false,
            module_alias: None,
            decl: false,
            ns: String::new(),
        }
    }
}

/// Calls inside a Rust macro's token tree: an identifier right before a `(..)` group, bare (`run(..)`) or after a path
/// (`store::open(..)`, qualifier `store`). Method calls (`.f(..)`) are left out: no receiver type is known there.
fn macro_calls<'a>(mac: Node<'a>, src: &[u8]) -> Vec<(Node<'a>, String)> {
    let mut out = Vec::new();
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
            if k.kind() != "identifier" || !next_is_args {
                continue;
            }
            let prev = |back: usize| i.checked_sub(back).and_then(|j| kids.get(j));
            let prev_text =
                |back: usize| prev(back).and_then(|n| n.utf8_text(src).ok()).unwrap_or("");
            match prev_text(1) {
                "." => {}
                "::" => out.push((*k, prev_text(2).to_string())),
                _ => out.push((*k, String::new())),
            }
        }
    }
    out
}

fn range(n: &Node) -> [i32; 4] {
    let (a, b) = (n.start_position(), n.end_position());
    [a.row as i32, a.column as i32, b.row as i32, b.column as i32]
}

/// Parse every supported file under `root` and resolve its calls. `project` names the project's own package in symbols.
pub fn index(root: &Path, project: &str) -> anyhow::Result<(Vec<Document>, usize)> {
    let parsed = index_with(root, project, candidates(root), &mut NoCache)?;
    Ok((parsed.docs, parsed.resolved))
}

/// A parser build of `root` over the candidate files `all`, reading per-file facts from `cache` where the file's content and
/// the project's closure macros are unchanged (#416). Resolution across files always runs over every file, so the result
/// equals a build without the cache.
pub(crate) fn index_with(
    root: &Path,
    project: &str,
    all: Vec<String>,
    cache: &mut dyn FactsCache,
) -> anyhow::Result<Parsed> {
    let rules_out = std::env::var_os("FOOTNOTE_CODE_RULES");
    let built = parse(
        root,
        project,
        all,
        cache,
        MAX_FILES,
        MAX_TOTAL_BYTES,
        rules_out.is_some(),
    )?;
    // Measurement hook: FOOTNOTE_CODE_RULES=<file> writes every link with its rule (file, line, name, target file, rule).
    if let Some(out) = rules_out {
        std::fs::write(out, built.rules.join("\n"))?;
    }
    Ok(Parsed {
        docs: built.docs,
        resolved: built.resolved,
        seen: built.seen,
        skipped: built.skipped,
        truncated: built.truncated,
    })
}

/// A parser build: one document per file read, how many calls resolved, and each file read with its stamp.
pub(crate) struct Parsed {
    pub docs: Vec<Document>,
    pub resolved: usize,
    pub seen: Vec<Seen>,
    /// Candidate source files skipped by size or content filters, stored outside `stamps`.
    pub skipped: Vec<SkippedFile>,
    /// Why the build stopped reading source files before the end of the list, when it did: the files past the cut have no
    /// documents and no facts.
    pub truncated: Option<&'static str>,
}

/// A candidate source file skipped by content/size filters (`> MAX_FILE`, minified/bundle, non-HLASM `.asm`/`.s`):
/// tracked outside `stamps` so freshness checks neither report it as added nor miss an in-place edit that makes it eligible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SkippedFile {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
}

/// A source file the parser read: size and modification time (taken before the read) and its content hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
    pub sha: String,
}

/// Modification time in nanoseconds since 1970, 0 when the platform has none: compared, never shown.
pub(crate) fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Per-file parser facts kept between builds, keyed by path and content hash (`sync.rs` stores them beside the graph).
pub(crate) trait FactsCache {
    /// Facts of `path` with content `sha`, extracted while the project's closure macros had fingerprint `fp`.
    fn facts(&mut self, path: &str, sha: &str, fp: &str) -> Option<FileFacts>;
    fn put_facts(&mut self, path: &str, sha: &str, fp: &str, facts: &FileFacts);
    /// The closure-taking macros a Rust file defines (#413).
    fn macros(&mut self, path: &str, sha: &str) -> Option<Vec<(String, Option<bool>)>>;
    fn put_macros(&mut self, path: &str, sha: &str, macros: &[(String, Option<bool>)]);
}

/// No cache: every file is read afresh and nothing is kept.
pub(crate) struct NoCache;

impl FactsCache for NoCache {
    fn facts(&mut self, _: &str, _: &str, _: &str) -> Option<FileFacts> {
        None
    }
    fn put_facts(&mut self, _: &str, _: &str, _: &str, _: &FileFacts) {}
    fn macros(&mut self, _: &str, _: &str) -> Option<Vec<(String, Option<bool>)>> {
        None
    }
    fn put_macros(&mut self, _: &str, _: &str, _: &[(String, Option<bool>)]) {}
}

/// What the parser reads from one file alone (see `extract`): definitions, calls, imports, fields and supertypes, with
/// file indexes set to 0 and renumbered when the build assembles them.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct FileFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpp: Option<Box<cpp::Facts>>,
    defs: Vec<Def>,
    calls: Vec<Call>,
    imports: FxHashMap<String, String>,
    top_imports: FxHashSet<String>,
    conflicting: FxHashSet<String>,
    reexports: Vec<ReExport>,
    namespaces: FxHashSet<String>,
    py_imports: Vec<PyImport>,
    py_all: PyAll,
    raw_fields: Vec<(String, String, Vec<FieldSpec>)>,
    field_names: Vec<(String, String)>,
    supers: Vec<(String, Vec<String>)>,
    rust_links: Vec<(String, String)>,
    /// C: typedef names of function pointer types, and members declared with a plain type name (see `c::Member`).
    #[serde(default)]
    fp_types: Vec<String>,
    #[serde(default)]
    members: Vec<c::Member>,
    #[serde(default)]
    cobol_field_refs: Vec<cobol::FieldRef>,
}

impl FileFacts {
    /// Each definition's name.
    pub(crate) fn def_names(&self) -> impl Iterator<Item = String> + '_ {
        self.defs.iter().map(|d| d.name.clone())
    }
}

mod js_imports;
mod parse;
pub(crate) use parse::{ast_depth_exceeds, rust_node_is_test_scope};
mod source_imports;
#[cfg(test)]
mod tests;
mod walk;

#[cfg(test)]
pub(crate) use walk::IGNORE_LOADS;
pub use walk::is_sibling_linked_worktree;
pub(crate) use walk::{
    IGNORE_FILE, candidates, is_ignored_rel, is_minified_or_bundle, is_skipped_dir, keep_listed,
    load_footnote_ignore,
};
use walk::{ReadOutcome, safe_read_repo_bytes, safe_read_repo_file, safe_read_repo_file_outcome};
#[cfg(test)]
use walk::{listed, walk_candidates};

#[cfg(test)]
use js_imports::{JS_EXTENSIONS, resolve_relative_js_import, rust_use, strip_jsonc};
pub(crate) use js_imports::{
    JsAliasResolution, JsImportKind, TsConfigMap, dir_of, load_tsconfigs_with_guard,
    normalize_repo_path, resolve_js_import, rewrite_js_alias_specifier, strip_js_ext,
};
use js_imports::{
    NODE_BUILTINS, PY_STDLIB, PyAll, RUST_STD, bindings, first, load_tsconfigs, package_of,
    py_module_name, python_all, python_imports, qualifier, reexport_of, relative, resolve_js_alias,
};

#[cfg(test)]
use parse::{
    Compiled, MAX_CFG_DEPTH, Worker, cfg_expr_requires_test, compile, extract, extract_files,
    generic_arg, rust_use_orig_name,
};
use parse::{
    Extracted, FieldMap, Loaded, SmallIdx, TypeEnv, binds_locally, has_word, head, head_dyn,
    is_ident, narrow, parse, rebinds, resolve_type, unwrap_ty,
};

pub use source_imports::{import_counts, imports, imports_in_source, pypi_name};
#[cfg(test)]
use source_imports::{import_counts_with, import_counts_with_stats};
