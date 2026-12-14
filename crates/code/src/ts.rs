//! The tree-sitter base layer (CODE-GRAPH-DESIGN.md section 12): definitions, calls and imports parsed inside the binary for
//! every supported language, with no outside indexer and no build. A call is linked only when it resolves: to a definition in
//! the same file, through the file's imports (a project module or an outside package), or to a name defined once in the
//! project. An ambiguous call gets no link: precision over recall. Links made here are graded `resolved`, not `compiler`.
//! The output has the same shape as a SCIP index, so the graph, lookups and the map need nothing new.
use crate::scip::{
    DEFINITION, Document, GUESS, MACRO_ARG, Occurrence, PROPAGATED_LITERAL, Symbol, TEST,
    Unresolved,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, Tree};

mod c;
pub(crate) mod cobol;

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
        "c" | "h" => Lang::C,
        // Copybooks too: a procedure division copybook holds paragraphs. COBOL files are often upper case (`PROG.CBL`).
        "cbl" | "cob" | "cobol" | "cpy" | "copy" | "CBL" | "COB" | "COBOL" | "CPY" | "COPY" => {
            Lang::Cobol
        }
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
    })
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
        // `cobol::extract` records path-relative metadata (`file` / program fallback), so skip cross-project sharing.
        Lang::Cobol => return None,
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
        Lang::Cobol => return None,
    })
}

const JS_IMPORTS: &str = "(import_statement) @imp";
/// `export { a, b as c } from './x'` and `export * from './x'`: names a module hands on from another one (#404).
const JS_REEXPORTS: &str = "(export_statement source: (string)) @reexp";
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

/// A cached definition's kind, back to the `'static` text the parser gives it (`function`, `type` or `module`).
fn def_kind<'de, D: serde::Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    match String::deserialize(d)?.as_str() {
        "function" => Ok("function"),
        "type" => Ok("type"),
        "module" => Ok("module"),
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
#[derive(Clone, Debug, Serialize, Deserialize)]
enum Base {
    Type(String),
    /// `Type::f()`: whatever `f` returns.
    Static(String, String),
    /// Python and TypeScript `make()`: a class constructor when `make` is a project class, else what the one free function
    /// `make` declares it returns.
    Call(String),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
enum Step {
    Field(String),
    Call(String),
    Try,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    let (docs, resolved, rules, seen, truncated) =
        parse(root, project, all, cache, MAX_FILES, MAX_TOTAL_BYTES)?;
    // Measurement hook: FOOTNOTE_CODE_RULES=<file> writes every link with its rule (file, line, name, target file, rule).
    if let Some(out) = std::env::var_os("FOOTNOTE_CODE_RULES") {
        let _ = std::fs::write(out, rules.join("\n"));
    }
    Ok(Parsed {
        docs,
        resolved,
        seen,
        truncated,
    })
}

/// A parser build: one document per file read, how many calls resolved, and each file read with its stamp.
pub(crate) struct Parsed {
    pub docs: Vec<Document>,
    pub resolved: usize,
    pub seen: Vec<Seen>,
    /// Why the build stopped reading source files before the end of the list, when it did: the files past the cut have no
    /// documents and no facts.
    pub truncated: Option<&'static str>,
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
    defs: Vec<Def>,
    calls: Vec<Call>,
    imports: HashMap<String, String>,
    top_imports: HashSet<String>,
    conflicting: HashSet<String>,
    reexports: Vec<ReExport>,
    namespaces: HashSet<String>,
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
}

impl FileFacts {
    /// Each definition's name.
    pub(crate) fn def_names(&self) -> impl Iterator<Item = String> + '_ {
        self.defs.iter().map(|d| d.name.clone())
    }
}

/// Stable text of the project's closure macros: Rust facts extracted under another set are read again.
fn macro_fingerprint(macros: &HashMap<String, bool>) -> String {
    let mut v: Vec<String> = macros.iter().map(|(n, t)| format!("{n}={t}")).collect();
    v.sort();
    v.join(",")
}

#[allow(clippy::type_complexity)]
fn parse(
    root: &Path,
    project: &str,
    all: Vec<String>,
    cache: &mut dyn FactsCache,
    max_files: usize,
    max_bytes: u64,
) -> anyhow::Result<(
    Vec<Document>,
    usize,
    Vec<String>,
    Vec<Seen>,
    Option<&'static str>,
)> {
    let guesses = std::env::var_os("FOOTNOTE_CODE_GUESSES").is_some_and(|v| v == "1");
    let mut files: Vec<(String, Lang, Vec<u8>)> = Vec::new();
    let mut seen: Vec<Seen> = Vec::new();
    let tsconfigs = load_tsconfigs(root, &all);
    let canon_root = std::fs::canonicalize(root).ok();
    let mut clean_dirs = HashSet::new();
    let mut bad_dirs = HashSet::new();
    // Rust workspace crates by the name code uses (`footnote_core`) -> their folder (`crates/core/`).
    let crates: HashMap<String, String> = all
        .iter()
        .filter(|p| p.ends_with("Cargo.toml"))
        .filter_map(|p| {
            let bytes = safe_read_repo_bytes(
                root,
                canon_root.as_deref(),
                p,
                MAX_FILE,
                &mut clean_dirs,
                &mut bad_dirs,
            )?;
            let text = String::from_utf8(bytes).ok()?;
            let name = text.split("[package]").nth(1)?.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == "name").then(|| v.trim().trim_matches('"').replace('-', "_"))
            })?;
            Some((name, p.trim_end_matches("Cargo.toml").to_string()))
        })
        .collect();
    let mut js_stems: HashSet<String> = HashSet::new();
    let cpp_dirs = c::cpp_dirs(all.iter());
    let mut truncated = None;
    let mut held: u64 = 0;
    for rel in all {
        let Some(l) = lang_of(&rel) else { continue };
        // A `.h` file beside C++ sources is C++, which has no grammar here: left out rather than read as C.
        if l == Lang::C
            && rel.ends_with(".h")
            && cpp_dirs.contains(rel.rsplit_once('/').map_or("", |d| d.0))
        {
            continue;
        }
        if files.len() >= max_files {
            truncated = Some("file count cap");
            break;
        }
        if let Some((b, meta)) = safe_read_repo_file(
            root,
            canon_root.as_deref(),
            &rel,
            MAX_FILE,
            &mut clean_dirs,
            &mut bad_dirs,
        ) {
            // Deterministic: the first file that would pass the budget ends the walk, so a later small file is not
            // taken in its place and the same repository always yields the same set.
            let len = b.len() as u64;
            if held.saturating_add(len) > max_bytes {
                truncated = Some("source byte budget");
                break;
            }
            held += len;
            if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) {
                js_stems.insert(strip_js_ext(&rel).to_string());
            }
            seen.push(Seen {
                path: rel.clone(),
                size: meta.len(),
                mtime: mtime_ns(&meta),
                sha: footnote_core::hash(&b),
            });
            files.push((rel, l, b));
        }
    }
    let mut defs: Vec<Def> = Vec::new();
    let mut calls: Vec<Call> = Vec::new();
    let mut imports: Vec<HashMap<String, String>> = vec![HashMap::new(); files.len()]; // file -> bound name -> module
    let mut top_imports: Vec<HashSet<String>> = vec![HashSet::new(); files.len()];
    let mut conflicting: Vec<HashSet<String>> = vec![HashSet::new(); files.len()];
    // file -> its `export ... from` statements, and the names bound by `import * as ns` (a namespace, not a class).
    let mut reexports: Vec<Vec<ReExport>> = (0..files.len()).map(|_| Vec::new()).collect();
    let mut namespaces: Vec<HashSet<String>> = vec![HashSet::new(); files.len()];
    // Python, per file: the names its imports bind (with the name each takes from its module) and its `__all__` (#411).
    let mut py_imports: Vec<Vec<PyImport>> = (0..files.len()).map(|_| Vec::new()).collect();
    let mut py_all: Vec<PyAll> = vec![PyAll::Absent; files.len()];
    // Per-class fields, (file, class, field) -> declarations/assignments: one step of a receiver chain (`self.store.save()`).
    let mut raw_fields: HashMap<(usize, String, String), Vec<FieldSpec>> = HashMap::new();
    // Every field name declared or assigned on (file, class), including untyped ones, so it hides an inherited method.
    let mut field_names: HashSet<(usize, String, String)> = HashSet::new();
    // Inheritance: (file, class) -> the types a class or interface extends or implements.
    let mut supers: HashMap<(usize, String), Vec<String>> = HashMap::new();
    // Rust trait relations as written: (file, an `impl`'s type or a trait, the trait it implements or the supertrait) (#406).
    let mut rust_links: Vec<(usize, String, String)> = Vec::new();
    let rust_fields = Query::new(&tree_sitter_rust::LANGUAGE.into(), RUST_FIELDS).ok();
    // Rust macros defined in the project that turn `m!(name, |..| body)` into a function (#413), name -> is a test wrapper.
    let shas: Vec<&str> = seen.iter().map(|f| f.sha.as_str()).collect();
    let closure_macros = project_closure_macros(&files, &shas, &mut Parser::new(), cache);
    let macro_fp = macro_fingerprint(&closure_macros);
    let fps: Vec<&str> = files
        .iter()
        .map(|f| {
            if f.1 == Lang::Rust {
                macro_fp.as_str()
            } else {
                ""
            }
        })
        .collect();
    // The cache is read here, one thread, and written in file order below; only the files it lacks are parsed, in parallel.
    let mut cached: Vec<Option<FileFacts>> = files
        .iter()
        .enumerate()
        .map(|(i, f)| cache.facts(&f.0, shas[i], fps[i]))
        .collect();
    let missing: Vec<usize> = (0..files.len()).filter(|&i| cached[i].is_none()).collect();
    let extracted = extract_files(
        &files,
        &missing,
        rust_fields.as_ref(),
        &closure_macros,
        parse_threads(),
    );
    for (&i, f) in missing.iter().zip(extracted) {
        cache.put_facts(&files[i].0, shas[i], fps[i], &f);
        cached[i] = Some(f);
    }
    let mut c_fp_types: HashSet<String> = HashSet::new();
    let mut c_members: Vec<(usize, c::Member)> = Vec::new();
    // Merged in file order, so ids and links do not depend on how many threads parsed.
    for (i, facts) in cached.into_iter().enumerate() {
        let Some(facts) = facts else { continue };
        for mut d in facts.defs {
            d.file = i;
            defs.push(d);
        }
        for mut c in facts.calls {
            c.file = i;
            calls.push(c);
        }
        imports[i] = facts.imports;
        top_imports[i] = facts.top_imports;
        conflicting[i] = facts.conflicting;
        reexports[i] = facts.reexports;
        namespaces[i] = facts.namespaces;
        py_imports[i] = facts.py_imports;
        py_all[i] = facts.py_all;
        for (class, field, specs) in facts.raw_fields {
            raw_fields.insert((i, class, field), specs);
        }
        for (class, field) in facts.field_names {
            field_names.insert((i, class, field));
        }
        for (class, list) in facts.supers {
            supers.insert((i, class), list);
        }
        rust_links.extend(facts.rust_links.into_iter().map(|(a, b)| (i, a, b)));
        c_fp_types.extend(facts.fp_types);
        c_members.extend(facts.members.into_iter().map(|m| (i, m)));
    }
    // C members typed by a function pointer typedef (`lua_Alloc frealloc;`) are definitions: what `g->frealloc(..)` calls.
    for (i, m) in c_members {
        if c_fp_types.contains(&m.ty) {
            let mut d = m.def;
            d.file = i;
            defs.push(d);
        }
    }

    // Which modules are the project's own: relative paths, `crate`/`self`/`super`, or a name some project path carries.
    let stems: HashSet<String> = files
        .iter()
        .flat_map(|(p, ..)| {
            p.split('/')
                .map(|s| s.split('.').next().unwrap_or(s).replace('-', "_"))
                .collect::<Vec<_>>()
        })
        .collect();
    // Java packages the project holds, as every tail of a source folder: `org/acme/store` for `src/main/java/org/acme/store`.
    // Its folders are named `java` and `main` too, so a stem match would call `java.util.Set` local.
    let java_dirs: HashSet<String> = files
        .iter()
        .filter(|f| f.1 == Lang::Java)
        .filter_map(|f| f.0.rsplit_once('/').map(|d| d.0))
        .flat_map(|d| {
            d.char_indices()
                .filter(|&(_, c)| c == '/')
                .map(|(i, _)| &d[i + 1..])
                .chain([d])
        })
        .map(str::to_string)
        .collect();
    let local = |m: &str, file: usize| {
        if files[file].1 == Lang::Java {
            // `a.b.C` or `a.b.C.f` (a static import): the package is `a/b` or `a/b/C`'s parent.
            let path = m.replace('.', "/");
            return std::iter::successors(Some(path.as_str()), |p| p.rsplit_once('/').map(|x| x.0))
                .skip(1)
                .take(2)
                .any(|d| java_dirs.contains(d));
        }
        if matches!(files[file].1, Lang::Ts | Lang::Tsx | Lang::Js)
            && resolve_js_alias(&tsconfigs, &files[file].0, m, &js_stems).is_some()
        {
            return true;
        }
        m.starts_with('.')
            || m.starts_with('/')
            || ["crate", "self", "super"].contains(&first(m))
            || stems.contains(&first(m).replace('-', "_"))
            || crates.contains_key(first(m)) // a workspace crate (`use deep::helper`)
    };
    // A class `constructor` is a definition for its calls' caller only: no name, owner or method lookup reaches it (#405).
    let by_name: HashMap<&str, Vec<usize>> = defs
        .iter()
        .enumerate()
        .filter(|(_, d)| !d.ctor && !d.variant)
        .fold(HashMap::new(), |mut m, (i, d)| {
            m.entry(d.name.as_str()).or_default().push(i);
            m
        });
    // Method tables: (type, method) -> its definitions, from every `impl Type` and `trait Type` block.
    let methods: HashMap<(&str, &str), Vec<usize>> =
        defs.iter()
            .enumerate()
            .fold(HashMap::new(), |mut m, (i, d)| {
                if let Some(o) = d.owner.as_ref().filter(|_| !d.ctor) {
                    m.entry((o.as_str(), d.name.as_str())).or_default().push(i);
                }
                m
            });
    let type_name = |ty: &str, file: usize| -> Option<String> {
        if files[file].1 == Lang::Rust {
            if ty.contains("::") {
                return None;
            }
            let h = head(ty);
            (!h.is_empty()).then_some(h)
        } else {
            head_dyn(ty)
        }
    };
    // Rust, per file: the folder of the workspace crate that holds it (the deepest `Cargo.toml` above it).
    let rust_dir: Vec<Option<&str>> = files
        .iter()
        .map(|(p, l, _)| {
            (*l == Lang::Rust)
                .then(|| {
                    crates
                        .values()
                        .map(String::as_str)
                        .filter(|d| p.starts_with(d))
                        .max_by_key(|d| d.len())
                })
                .flatten()
        })
        .collect();
    // The module a `src/` file is: `src/a/mod.rs` and `src/a.rs` are `a`, `lib.rs` and `main.rs` the crate root.
    let rust_mod = |f: usize| -> Option<Vec<&str>> {
        let rel = files[f].0.strip_prefix(rust_dir[f]?)?;
        let rel = rel.strip_prefix("src/")?.strip_suffix(".rs")?;
        let rel = rel.strip_suffix("/mod").unwrap_or(rel);
        Some(if matches!(rel, "lib" | "main") {
            Vec::new()
        } else {
            rel.split('/').collect()
        })
    };
    // `use <module>::<name>` in a Rust file, followed to the type it names (#406). The module is a workspace crate
    // (`grep_regex::..`) or a path inside the file's own (`crate::`, `self::`, `super::`); anything else (`std`, a
    // dependency) is not ours, so a dependency's type never binds to a project type of the same name. In that crate the
    // type is the one defined in the named module; when the module only re-exports it, the one of that name in the crate.
    // Two candidates at either step abstain.
    let rust_import_type = |name: &str, file: usize, module: &str| -> Option<usize> {
        let mut segs = module.split("::");
        let head = segs.next()?;
        let (dir, mut at) = match head {
            "crate" => (rust_dir[file]?, Vec::new()),
            "self" => (rust_dir[file]?, rust_mod(file)?),
            "super" => {
                let mut m = rust_mod(file)?;
                m.pop();
                (rust_dir[file]?, m)
            }
            h => (crates.get(h)?.as_str(), Vec::new()),
        };
        for s in segs {
            if s == "super" {
                at.pop();
            } else {
                at.push(s);
            }
        }
        // `use a::Kind::Variant` and the like name a member of a type, not a type of a module.
        if at.last().is_some_and(|s| s.starts_with(char::is_uppercase)) {
            return None;
        }
        let relative = matches!(head, "self" | "super");
        let all: Vec<usize> = by_name
            .get(name)?
            .iter()
            .copied()
            .filter(|&d| defs[d].kind == "type" && rust_dir[defs[d].file] == Some(dir))
            .collect();
        let there: Vec<usize> = all
            .iter()
            .copied()
            .filter(|&d| {
                rust_mod(defs[d].file).is_some_and(|m| m == at)
                    // `mod tests { use super::Store; }` sits in the file that defines it.
                    || (relative && defs[d].file == file)
            })
            .collect();
        match if there.is_empty() { &all } else { &there }[..] {
            [d] => Some(d),
            _ => None,
        }
    };
    // The one type definition a Rust type name denotes in `file`: through its `use`, else (`local_ok`) the only one the
    // file defines (an item hides a glob import), else the only one in the project. A call's qualifier keeps only its last
    // word (`io::Error::new` is `Error`), so path calls pass `local_ok = false` and keep the project-wide rule.
    let rtype = |ty: &str, file: usize, local_ok: bool| -> Option<usize> {
        let name = type_name(ty, file)?;
        if let Some(m) = imports[file].get(&name) {
            return (!conflicting[file].contains(&name))
                .then(|| rust_import_type(&name, file, m))
                .flatten();
        }
        let types: Vec<usize> = by_name
            .get(name.as_str())?
            .iter()
            .copied()
            .filter(|&d| defs[d].kind == "type")
            .collect();
        if local_ok
            && let [d] = types
                .iter()
                .copied()
                .filter(|&d| defs[d].file == file)
                .collect::<Vec<_>>()[..]
        {
            return Some(d);
        }
        match types[..] {
            [d] => Some(d),
            _ => None,
        }
    };
    // Rust method tables keyed by the type definition, not its name: crates can define a `Builder` each.
    let rust_methods: HashMap<(usize, &str), Vec<usize>> =
        defs.iter()
            .enumerate()
            .fold(HashMap::new(), |mut m, (i, d)| {
                if files[d.file].1 == Lang::Rust
                    && !d.qualified_owner
                    && let Some(t) = d
                        .owner
                        .as_deref()
                        .filter(|o| !o.is_empty())
                        .and_then(|o| rtype(o, d.file, true))
                {
                    m.entry((t, d.name.as_str())).or_default().push(i);
                }
                m
            });
    let plain_owner = |ty: &str, file: usize| {
        if files[file].1 == Lang::Rust {
            return rtype(ty, file, true).map(|d| defs[d].name.clone());
        }
        // Imported type identity is not established by this table, except a TypeScript or Python class imported from
        // the project's own module: its name is checked unique below.
        let owner = type_name(ty, file)?;
        if imports[file].get(&owner).is_some_and(|m| !local(m, file)) {
            return None;
        }
        // Equal short names in different modules are distinct types. Never combine their method tables.
        let types = by_name.get(owner.as_str())?;
        if types.iter().filter(|&&d| defs[d].kind == "type").count() != 1 {
            return None;
        }
        Some(owner)
    };
    // Python modules by the dotted name they are imported as (#411), with the folder that name is relative to (its import
    // root): a file belongs to the package its folders form while they hold an `__init__.py` or sit inside a package that
    // does (an implicit namespace package), so `src/flask/sansio/app.py` is `flask.sansio.app` under `src`.
    let init_dirs: HashSet<&str> = files
        .iter()
        .filter(|(p, l, _)| *l == Lang::Python && p.rsplit('/').next() == Some("__init__.py"))
        .map(|(p, ..)| dir_of(p))
        .collect();
    let mut py_modules: HashMap<String, Vec<(usize, &str)>> = HashMap::new();
    let mut py_paths: HashMap<&str, usize> = HashMap::new();
    for (i, (p, l, _)) in files.iter().enumerate() {
        if *l != Lang::Python {
            continue;
        }
        py_paths.insert(p.as_str(), i);
        let stem = p.strip_suffix(".py").unwrap_or(p);
        let comps: Vec<&str> = stem.split('/').collect();
        let (file_part, dirs) = comps.split_last().unwrap_or((&"", &[]));
        let mut parts: Vec<&str> = if *file_part == "__init__" {
            Vec::new()
        } else {
            vec![file_part]
        };
        let mut k = dirs.len();
        let dir_at = |k: usize| -> &str {
            let end = dirs[..k]
                .iter()
                .map(|d| d.len() + 1)
                .sum::<usize>()
                .saturating_sub(1);
            &p[..end]
        };
        while k > 0 && (init_dirs.contains(dir_at(k)) || init_dirs.contains(dir_at(k - 1))) {
            parts.push(dirs[k - 1]);
            k -= 1;
        }
        if parts.is_empty() {
            continue;
        }
        parts.reverse();
        py_modules
            .entry(parts.join("."))
            .or_default()
            .push((i, dir_at(k)));
        // Folders above the package without an `__init__.py` are namespace packages, importable from a root higher up.
        while k > 0 {
            k -= 1;
            parts.insert(0, dirs[k]);
            py_modules
                .entry(parts.join("."))
                .or_default()
                .push((i, dir_at(k)));
        }
    }
    // The files a Python module path names from `from`: `.mod` and `..` are relative to the importing file's folder. An
    // absolute path names the module of the importing file's own tree when it has one, else the one nearest the project
    // root; a tie, or a standard library name, names nothing.
    let py_module_files = |from: usize, module: &str| -> Vec<usize> {
        let dots = module.chars().take_while(|c| *c == '.').count();
        let rest = &module[dots..];
        if dots == 0 {
            let head = rest.split('.').next().unwrap_or("");
            if rest.is_empty() || PY_STDLIB.split(' ').any(|s| s == head) {
                return Vec::new();
            }
            let Some(found) = py_modules.get(rest) else {
                return Vec::new();
            };
            let mine = dir_of(&files[from].0);
            let own: Vec<usize> = found
                .iter()
                .filter(|(_, root)| {
                    root.is_empty() || mine == *root || mine.starts_with(&format!("{root}/"))
                })
                .map(|f| f.0)
                .collect();
            if own.len() == 1 {
                return own;
            }
            let depth = |root: &str| {
                if root.is_empty() {
                    0
                } else {
                    root.split('/').count()
                }
            };
            let shallow = found.iter().map(|(_, r)| depth(r)).min().unwrap_or(0);
            return match found
                .iter()
                .filter(|(_, r)| depth(r) == shallow)
                .map(|f| f.0)
                .collect::<Vec<_>>()[..]
            {
                [one] if own.is_empty() => vec![one],
                _ => Vec::new(),
            };
        }
        let rest = rest.replace('.', "/");
        let mut parts: Vec<&str> = dir_of(&files[from].0)
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        for _ in 1..dots {
            if parts.pop().is_none() {
                return Vec::new();
            }
        }
        let join = |a: &str, b: &str| match (a.is_empty(), b.is_empty()) {
            (true, _) => b.to_string(),
            (_, true) => a.to_string(),
            _ => format!("{a}/{b}"),
        };
        let stem = join(&parts.join("/"), &rest);
        let module_file = (!rest.is_empty()).then(|| format!("{stem}.py"));
        module_file
            .into_iter()
            .chain([join(&stem, "__init__.py")])
            .filter_map(|p| py_paths.get(p.as_str()).copied())
            .collect()
    };
    // The module-level functions and classes named `name` that a Python module reaches (#411): its own, or, when it has
    // none, those its `from .mod import name [as ..]` and `from .mod import *` statements hand on (a star import only
    // passes what the module's `__all__` lists, or its public names when it has none), at most `MAX_REEXPORT_HOPS` hops away.
    // The caller links only a single definition, so two re-exports of different ones, a cycle or a dead end abstain.
    let py_defs = |start: Vec<usize>, name: &str| -> Vec<usize> {
        let mut found: Vec<usize> = Vec::new();
        let mut seen: HashSet<(usize, String)> = HashSet::new();
        let mut work: Vec<(usize, String, u8)> = start
            .into_iter()
            .map(|f| (f, name.to_string(), 0))
            .collect();
        while let Some((f, n, hops)) = work.pop() {
            if !seen.insert((f, n.clone())) {
                continue;
            }
            let before = found.len();
            found.extend(
                by_name
                    .get(n.as_str())
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&d| {
                        defs[d].file == f
                            && defs[d].owner.is_none()
                            && defs[d].span[1] == 0
                            && matches!(defs[d].kind, "function" | "type")
                    }),
            );
            if found.len() > before || hops >= MAX_REEXPORT_HOPS {
                continue;
            }
            let named: Vec<&PyImport> = py_imports[f]
                .iter()
                .filter(|r| r.module_level && r.bound == n && r.name.is_some())
                .collect();
            if named.is_empty() {
                for r in py_imports[f].iter().filter(|r| r.module_level && r.star) {
                    for g in py_module_files(f, &r.module) {
                        let passes = match &py_all[g] {
                            PyAll::Absent => !n.starts_with('_'),
                            PyAll::Unknown => false,
                            PyAll::Names(set) => set.contains(&n),
                        };
                        if passes {
                            work.push((g, n.clone(), hops + 1));
                        }
                    }
                }
            }
            for r in named {
                for g in py_module_files(f, &r.module) {
                    work.push((g, r.name.clone().unwrap_or_default(), hops + 1));
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    };
    // The module files a name in `file` stands for: `import a [as p]`, or `from a import b` where `b` is a submodule and not
    // something `a` defines. One binding only: a name bound twice has no single identity.
    let py_qualifier_modules = |file: usize, q: &str| -> Vec<usize> {
        let mut bound: Vec<(&str, Option<&str>)> = py_imports[file]
            .iter()
            .filter(|r| r.bound == q && !r.star)
            .map(|r| (r.module.as_str(), r.name.as_deref()))
            .collect();
        bound.sort_unstable();
        bound.dedup();
        let [(module, name)] = bound[..] else {
            return Vec::new();
        };
        let at = py_module_files(file, module);
        let Some(name) = name else { return at };
        if !py_defs(at, name).is_empty() {
            return Vec::new(); // it is a class or a function of that module, not a module
        }
        let sub = if module.ends_with('.') {
            format!("{module}{name}")
        } else {
            format!("{module}.{name}")
        };
        py_module_files(file, &sub)
    };
    // The one class a Python type name denotes in `file`: through its import (followed across re-exports), else the only
    // class the file defines, or `pkg.Name` through an imported module. Two candidates abstain (#411).
    let py_cls = |ty: &str, file: usize| -> Option<usize> {
        if files[file].1 != Lang::Python {
            return None;
        }
        let ty = ty.trim().trim_matches(['"', '\'']);
        let plain = |s: &str| !s.is_empty() && s.chars().all(is_ident);
        let one = |v: Vec<usize>| -> Option<usize> {
            match v.into_iter().filter(|&d| defs[d].class).collect::<Vec<_>>()[..] {
                [d] => Some(d),
                _ => None,
            }
        };
        if let Some((q, n)) = ty.split_once('.') {
            return (plain(q) && plain(n))
                .then(|| one(py_defs(py_qualifier_modules(file, q), n)))
                .flatten();
        }
        let name = type_name(ty, file)?;
        let binds: Vec<&PyImport> = py_imports[file]
            .iter()
            .filter(|r| r.bound == name)
            .collect();
        let Some(first) = binds.first() else {
            return match by_name
                .get(name.as_str())?
                .iter()
                .copied()
                .filter(|&d| defs[d].file == file && defs[d].class && defs[d].span[1] == 0)
                .collect::<Vec<_>>()[..]
            {
                [d] => Some(d),
                _ => None,
            };
        };
        let original = first.name.as_ref()?;
        if binds
            .iter()
            .any(|r| r.module != first.module || r.name.as_ref() != Some(original))
        {
            return None;
        }
        one(py_defs(py_module_files(file, &first.module), original))
    };
    // Python: the class by identity, else the only class of that name in the project (what every table did before).
    let py_class_of = |ty: &str, file: usize| -> Option<usize> {
        py_cls(ty, file).or_else(|| {
            let name = plain_owner(ty, file)?;
            match by_name
                .get(name.as_str())?
                .iter()
                .copied()
                .filter(|&d| defs[d].kind == "type")
                .collect::<Vec<_>>()[..]
            {
                [d] => Some(d),
                _ => None,
            }
        })
    };
    let owner = |ty: &str, file: usize| {
        if files[file].1 == Lang::Python {
            return py_class_of(ty, file).map(|d| defs[d].name.clone());
        }
        plain_owner(ty, file)
    };
    // The file that declares a type, when the name is unique.
    let home = |o: &str| -> Option<usize> {
        match by_name
            .get(o)?
            .iter()
            .filter(|&&d| defs[d].kind == "type")
            .collect::<Vec<_>>()[..]
        {
            [d] => Some(defs[*d].file),
            _ => None,
        }
    };
    // Exact class `(file, name)` for field lookup: prefers a type declared directly in `file` (so `this`/`self` in
    // `hono-base.ts` stays distinct from `hono.ts`), else falls back to a project-unique type.
    let class_home = |ty: &str, file: usize| -> Option<(usize, String)> {
        if let Some(d) = py_class_of(ty, file) {
            return Some((defs[d].file, defs[d].name.clone()));
        }
        let rust = files[file].1 == Lang::Rust;
        let name = type_name(ty, file)?;
        if rust && imports[file].contains_key(&name) {
            return rtype(ty, file, true).map(|d| (defs[d].file, name));
        }
        if imports[file].get(&name).is_some_and(|m| !local(m, file)) {
            return None;
        }
        let types = by_name.get(name.as_str())?;
        if !imports[file].contains_key(&name)
            && types
                .iter()
                .any(|&d| defs[d].kind == "type" && defs[d].file == file)
        {
            return Some((file, name));
        }
        match types
            .iter()
            .filter(|&&d| defs[d].kind == "type")
            .collect::<Vec<_>>()[..]
        {
            [d] => Some((defs[*d].file, name)),
            _ => None,
        }
    };
    // One definition, or the first of several in one file with one owner in Python, TypeScript and JavaScript: `@overload`
    // signatures and property setters are one symbol there. Java and Rust overloads are different functions: abstain.
    let pick = |found: &[usize]| -> Option<usize> {
        match found {
            [one] => Some(*one),
            [first, rest @ ..]
                if matches!(
                    files[defs[*first].file].1,
                    Lang::Python | Lang::Ts | Lang::Tsx | Lang::Js
                ) && rest.iter().all(|&d| {
                    defs[d].file == defs[*first].file
                        && defs[d].owner == defs[*first].owner
                        && defs[d].kind == defs[*first].kind
                }) =>
            {
                Some(*first)
            }
            _ => None,
        }
    };
    // The traits a type implements and the supertraits of a trait, as type definitions: where a default method is found.
    let mut rust_traits: HashMap<usize, Vec<usize>> = HashMap::new();
    for (file, ty, tr) in &rust_links {
        if let (Some(t), Some(r)) = (rtype(ty, *file, true), rtype(tr, *file, true))
            && t != r
            && !rust_traits.get(&t).is_some_and(|v| v.contains(&r))
        {
            rust_traits.entry(t).or_default().push(r);
        }
    }
    // The method `name` of a Rust type definition: its own impls (they win), else the nearest traits that define it, as a
    // default method: one definition or none.
    let rust_method = |t: usize, name: &str, args: Option<usize>| -> Option<usize> {
        let mut level = vec![t];
        let mut seen: HashSet<usize> = level.iter().copied().collect();
        for _ in 0..8 {
            let found: Vec<usize> = level
                .iter()
                .filter_map(|t| rust_methods.get(&(*t, name)))
                .flatten()
                .copied()
                .collect();
            if !found.is_empty() {
                return pick(&narrow(&defs, &found, args));
            }
            level = level
                .iter()
                .flat_map(|t| rust_traits.get(t).into_iter().flatten().copied())
                .filter(|t| seen.insert(*t))
                .collect();
            if level.is_empty() {
                return None;
            }
        }
        None
    };
    // Python method tables keyed by the class definition, not its name: two packages can define a `Blueprint` each (#411).
    let py_methods: HashMap<(usize, &str), Vec<usize>> =
        defs.iter()
            .enumerate()
            .fold(HashMap::new(), |mut m, (i, d)| {
                if files[d.file].1 == Lang::Python
                    && let Some(o) = d.owner.as_deref().filter(|o| !o.is_empty())
                    // The innermost class of that name in this file whose body holds the method.
                    && let Some(&c) = by_name
                        .get(o)
                        .into_iter()
                        .flatten()
                        .filter(|&&c| {
                            defs[c].file == d.file
                                && defs[c].class
                                && defs[c].span[0] <= d.span[0]
                                && d.span[2] <= defs[c].span[2]
                        })
                        .min_by_key(|&&c| defs[c].span[2] - defs[c].span[0])
                {
                    m.entry((c, d.name.as_str())).or_default().push(i);
                }
                m
            });
    // The method `name` of a Python class definition, or else of the nearest bases that define it: one of them, or none.
    let py_method = |cls: usize, name: &str, args: Option<usize>| -> Option<usize> {
        let mut level = vec![cls];
        let mut seen: HashSet<usize> = level.iter().copied().collect();
        for _ in 0..8 {
            let found: Vec<usize> = level
                .iter()
                .filter_map(|c| py_methods.get(&(*c, name)))
                .flatten()
                .copied()
                .collect();
            if !found.is_empty() {
                return pick(&narrow(&defs, &found, args));
            }
            // A field of that name hides the base's method: unknown, not the base's.
            if level.iter().any(|&c| {
                field_names.contains(&(defs[c].file, defs[c].name.clone(), name.to_string()))
            }) {
                return None;
            }
            let mut next = Vec::new();
            for &c in &level {
                for s in supers
                    .get(&(defs[c].file, defs[c].name.clone()))
                    .into_iter()
                    .flatten()
                {
                    if let Some(b) = py_class_of(s, defs[c].file)
                        && seen.insert(b)
                    {
                        next.push(b);
                    }
                }
            }
            level = next;
            if level.is_empty() {
                return None;
            }
        }
        None
    };
    // The method of that type, or else of the nearest ancestors that define the name: one of them, or none.
    let method = |ty: &str, name: &str, file: usize, args: Option<usize>| {
        if files[file].1 == Lang::Rust {
            return rust_method(rtype(ty, file, true)?, name, args);
        }
        if files[file].1 == Lang::Python {
            return py_method(py_class_of(ty, file)?, name, args);
        }
        let mut level = vec![owner(ty, file)?];
        let mut seen: HashSet<String> = level.iter().cloned().collect();
        for _ in 0..8 {
            let defined: Vec<&Vec<usize>> = level
                .iter()
                .filter_map(|o| methods.get(&(o.as_str(), name)))
                .collect();
            if !defined.is_empty() {
                let found: Vec<usize> = defined
                    .iter()
                    .flat_map(|v| narrow(&defs, v, args))
                    .collect();
                return pick(&found);
            }
            // A field of that name (`match = match` in a class) hides the base's method: unknown, not the base's.
            if level.iter().any(|o| {
                home(o).is_some_and(|f| field_names.contains(&(f, o.clone(), name.to_string())))
            }) {
                return None;
            }
            level = level
                .iter()
                .flat_map(|o| {
                    let at = home(o);
                    at.and_then(|f| supers.get(&(f, o.clone())))
                        .into_iter()
                        .flatten()
                        .filter_map(move |s| owner(s, at?))
                })
                .filter(|o| seen.insert(o.clone()))
                .collect();
            if level.is_empty() {
                return None;
            }
        }
        None
    };
    // `Type::f()` on a call's qualifier, which is only the path's last word.
    let path_method = |q: &str, name: &str, file: usize, args: Option<usize>| {
        rust_method(rtype(q, file, false)?, name, args)
    };
    let env = TypeEnv {
        defs: &defs,
        imports: &imports,
        local: &local,
        by_name: &by_name,
        raw_fields: &raw_fields,
        supers: &supers,
        type_name: &type_name,
        owner: &owner,
        class_home: &class_home,
        method: &method,
    };
    let type_of = |b: &Base, steps: &[Step], file: usize| resolve_type(&env, b, steps, file, 0);
    // JavaScript and TypeScript files by their path without extension: what a `./x` import names, as `x` or `x/index`.
    let mut stem_files: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        if matches!(f.1, Lang::Ts | Lang::Tsx | Lang::Js) {
            stem_files.entry(strip_js_ext(&f.0)).or_default().push(i);
        }
    }
    let module_files = |from: usize, module: &str| -> Vec<usize> {
        let base = if module.starts_with('.') {
            relative(&files[from].0, module)
        } else {
            resolve_js_alias(&tsconfigs, &files[from].0, module, &js_stems)
        };
        let Some(base) = base else {
            return Vec::new();
        };
        let index = format!("{base}/index");
        [base.as_str(), index.as_str()]
            .iter()
            .flat_map(|s| stem_files.get(s).into_iter().flatten().copied())
            .collect()
    };
    // The definitions the name `name` imported from `module` reaches: the module's own, or, when it has none (a barrel
    // `index.ts`) and `follow` is set, those its `export ... from` statements hand on, through renames and `export *`, at most
    // `MAX_REEXPORT_HOPS` hops away. A named re-export hides a star one, as in the language. The caller links only a single
    // definition, so two barrels that hand on different ones, a cycle or a dead end abstain (#404).
    let exported = |from: usize, module: &str, name: &str, follow: bool| -> Vec<usize> {
        let mut found: Vec<usize> = Vec::new();
        let mut seen: HashSet<(usize, String)> = HashSet::new();
        let mut work: Vec<(usize, String, u8)> = module_files(from, module)
            .into_iter()
            .map(|f| (f, name.to_string(), 0))
            .collect();
        while let Some((f, n, hops)) = work.pop() {
            if !seen.insert((f, n.clone())) {
                continue;
            }
            let before = found.len();
            found.extend(
                by_name
                    .get(n.as_str())
                    .into_iter()
                    .flatten()
                    .copied()
                    // Past the first module, a method of a class is no export.
                    .filter(|&d| defs[d].file == f && (hops == 0 || defs[d].owner.is_none())),
            );
            if found.len() > before || !follow || hops >= MAX_REEXPORT_HOPS {
                continue;
            }
            let mut next: Vec<(&str, String)> = Vec::new();
            for r in &reexports[f] {
                for (exported, original) in r.names.iter().flatten() {
                    if *exported == n {
                        next.push((r.module.as_str(), original.clone()));
                    }
                }
            }
            if next.is_empty() {
                next.extend(
                    reexports[f]
                        .iter()
                        .filter(|r| r.names.is_none())
                        .map(|r| (r.module.as_str(), n.clone())),
                );
            }
            for (module, name) in next {
                for g in module_files(f, module) {
                    work.push((g, name.clone(), hops + 1));
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    };
    let in_module = |cands: &[usize], module: &str| -> Vec<usize> {
        let last = module
            .trim_start_matches(['.', '/'])
            .rsplit(['/', '.', ':'])
            .find(|s| !s.is_empty())
            .unwrap_or("");
        cands
            .iter()
            .copied()
            .filter(|&d| {
                files[defs[d].file]
                    .0
                    .split('/')
                    .enumerate()
                    // A folder by its name, the file by its exact stem: `./hono` is not `hono.test.ts` (hono).
                    .any(|(i, seg)| {
                        let file = i + 1 == files[defs[d].file].0.split('/').count();
                        Some(last)
                            == if file {
                                seg.rsplit_once('.').map(|s| s.0)
                            } else {
                                Some(seg)
                            }
                    })
            })
            .collect()
    };

    // Python (#411): the definitions a call reaches through its imports. A bare `Name(..)` is the name its `from m import
    // Orig as Name` takes from `m`, a package re-export followed; `pkg.Name(..)` is `Name` in the module `pkg` stands for.
    let py_call_defs = |c: &Call| -> Vec<usize> {
        if !c.member && c.qualifier.is_empty() {
            let mut bound: Vec<(&str, &str)> = py_imports[c.file]
                .iter()
                .filter(|r| r.bound == c.name && !r.star)
                .filter_map(|r| Some((r.module.as_str(), r.name.as_deref()?)))
                .collect();
            bound.sort_unstable();
            bound.dedup();
            return match bound[..] {
                [(module, name)]
                    if py_imports[c.file]
                        .iter()
                        .filter(|r| r.bound == c.name)
                        .count()
                        == bound.len().max(1) =>
                {
                    py_defs(py_module_files(c.file, module), name)
                }
                _ => Vec::new(),
            };
        }
        c.module_alias.as_deref().map_or_else(Vec::new, |q| {
            py_defs(py_qualifier_modules(c.file, q), &c.name)
        })
    };
    let sym = |d: &Def| {
        format!(
            "treesitter local {project} . {}/{}:{}{}",
            files[d.file].0,
            d.name,
            d.range[0],
            match d.kind {
                "function" => "().",
                "module" => "/",
                _ => "#",
            }
        )
    };
    let mut docs: Vec<Document> = files
        .iter()
        .map(|(p, ..)| Document {
            path: p.clone(),
            occurrences: vec![],
            symbols: vec![],
            unresolved: vec![],
        })
        .collect();
    for d in &defs {
        let s = sym(d);
        docs[d.file].symbols.push(Symbol {
            symbol: s.clone(),
            display_name: d.name.clone(),
            signature: d.signature.clone(),
        });
        docs[d.file].occurrences.push(Occurrence {
            range: d.range,
            symbol: s,
            roles: if d.is_test {
                DEFINITION | TEST
            } else {
                DEFINITION
            },
            enclosing: Some(d.span),
            ..Default::default()
        });
    }
    let mut resolved = 0;
    let mut rules: Vec<String> = Vec::new();
    // For `binds_locally`: each file decoded once, its line offsets and its own definitions.
    let texts: Vec<String> = files
        .iter()
        .map(|f| String::from_utf8_lossy(&f.2).into_owned())
        .collect();
    let starts: Vec<Vec<usize>> = texts
        .iter()
        .map(|t| {
            std::iter::once(0)
                .chain(t.match_indices('\n').map(|(i, _)| i + 1))
                .collect()
        })
        .collect();
    let mut mine: Vec<Vec<usize>> = vec![Vec::new(); files.len()];
    for (i, d) in defs.iter().enumerate() {
        mine[d.file].push(i);
    }
    // C: the files each file includes, directly and through its headers.
    let c_seen = c::visible(&files, &imports);
    // COBOL: the programs, labels and copybooks of the project, by upper-case name.
    let cobol_ix = cobol::index(
        &defs,
        |f| files[f].1 == Lang::Cobol,
        |f| files[f].0.as_str(),
    );
    for c in &calls {
        // `new X(..)` reaches a class `X` and nothing else, through the same import and same-file rules as a call.
        let cands: Vec<usize> = by_name
            .get(c.name.as_str())
            .map_or(&[][..], |v| v.as_slice())
            .iter()
            .copied()
            .filter(|&d| !c.is_new || defs[d].class)
            .collect();
        let cands = cands.as_slice();
        let same: Vec<usize> = cands
            .iter()
            .copied()
            .filter(|&d| defs[d].file == c.file)
            // A bare Rust call (`write_help(..)`) never reaches a method; clap's `Command::write_help` caught this.
            .filter(|&d| {
                !(c.qualifier.is_empty() && defs[d].owner.is_some())
                    // A bare Java call is on `this` or on a class around it, never on another class of the file.
                    || defs[d].owner.as_ref().is_some_and(|o| c.within.contains(o))
            })
            .collect();
        let same = narrow(&defs, &same, c.args);
        let bare = c.qualifier.is_empty() && !c.member;
        let via = if c.member && c.qualifier.is_empty() {
            None // called on a computed value (`new Hono().get()`): never through an import (hono, 18 Nov 2026)
        } else if c.qualifier.is_empty() {
            imports[c.file].get(&c.name)
        } else {
            imports[c.file].get(&c.qualifier)
        };
        // A name the calling item binds itself (a closure in a `let`, a parameter) is not a project function.
        let is_c = files[c.file].1 == Lang::C;
        // (C reads its locals from the tree, when the call is extracted.)
        let is_cobol = files[c.file].1 == Lang::Cobol;
        if bare
            && !is_c
            && !is_cobol
            && binds_locally(&texts[c.file], &starts[c.file], &defs, &mine[c.file], c)
        {
            continue;
        }
        let rust = files[c.file].1 == Lang::Rust;
        // `Type::f()` or `Class.f()`: the `f` defined in the file that defines `Type`, when that is one definition.
        let owned_by = |q: &str| -> Option<usize> {
            if q.is_empty() {
                return None;
            }
            let homes: HashSet<usize> = by_name
                .get(q)
                .into_iter()
                .flatten()
                .filter(|&&d| defs[d].kind == "type")
                .map(|&d| defs[d].file)
                .collect();
            let in_homes: Vec<usize> = cands
                .iter()
                .copied()
                .filter(|d| homes.contains(&defs[*d].file))
                .collect();
            pick(&narrow(&defs, &in_homes, c.args))
        };
        // Each link names the rule that made it, so its precision can be measured per rule (FOOTNOTE_CODE_RULES below).
        let typed = c
            .recv
            .as_ref()
            .and_then(|(b, s)| type_of(b, s, c.file))
            .and_then(|(t, file)| method(&t, &c.name, file, c.args));
        let by_field = files[c.file].1 != Lang::Rust
            && c.recv.as_ref().is_some_and(|(_, s)| {
                s.iter()
                    .rev()
                    .find(|x| !matches!(x, Step::Try))
                    .is_some_and(|x| matches!(x, Step::Field(_)))
            });
        let by_return = matches!(&c.recv, Some((Base::Call(f), _)) if owner(f, c.file).is_none());
        // `Builder::new()` on a Rust type that the file imports (#406). A name defined here or once in the project is
        // `type_path` below; an import would otherwise reach any `new` of its crate.
        let imported_path = (rust && !c.member && imports[c.file].contains_key(&c.qualifier))
            .then(|| path_method(&c.qualifier, &c.name, c.file, c.args))
            .flatten();
        let target: Option<(usize, &str)> = if is_c {
            c::target(c, cands, &defs, &files, &c_seen[c.file])
        } else if files[c.file].1 == Lang::Cobol {
            cobol::target(c, &cobol_ix)
        } else if let Some(d) = typed {
            Some((
                d,
                if by_field {
                    "field_type"
                } else if by_return {
                    "return_type"
                } else {
                    "receiver_type"
                },
            ))
        } else if let Some(d) = imported_path {
            Some((d, "type_path"))
        } else if !same.is_empty()
            // A name imported at the top of the file wins over a same-file definition of it (hono's
            // `Deno.upgradeWebSocket = ...` in a test). Only the top: `use super::f` inside `mod tests` must not hide `f`.
            && ((bare && !top_imports[c.file].contains(&c.name))
                || ["self", "this", "Self"].contains(&c.qualifier.as_str()))
        {
            Some((same[0], "same_file"))
        } else if let Some(module) = via {
            if !local(module, c.file) {
                // A call into an outside package: counted for the architecture map, never linked.
                let pkg = package_of(files[c.file].1, module);
                docs[c.file].occurrences.push(Occurrence {
                    range: c.range,
                    symbol: format!("treesitter pkg {pkg} . {}.", c.name),
                    roles: 0,
                    enclosing: None,
                    ..Default::default()
                });
                continue;
            }
            // From a workspace crate: its definitions, narrowed by the module path inside it when one is given.
            let found = match crates.get(first(module)) {
                Some(home) => {
                    let inside: Vec<usize> = cands
                        .iter()
                        .copied()
                        .filter(|&x| files[defs[x].file].0.starts_with(home.as_str()))
                        .collect();
                    if module.contains("::") && in_module(&inside, module).len() == 1 {
                        in_module(&inside, module)
                    } else {
                        inside
                    }
                }
                // A relative or tsconfig/jsconfig-aliased JavaScript/TypeScript import names one file: `./websocket` or
                // `@/lib/ws`, as a file or a folder's index; `adapter/bun/` must not reach `helper/websocket/` (hono, 18 Nov 2026).
                None if matches!(files[c.file].1, Lang::Ts | Lang::Tsx | Lang::Js)
                    && (module.starts_with('.')
                        || resolve_js_alias(&tsconfigs, &files[c.file].0, module, &js_stems)
                            .is_some()) =>
                {
                    // A name reaches through a barrel's re-exports bare or through `import * as ns`; a class
                    // (`Foo.create()`) could name any member, so it stays on the module's own definitions.
                    let follow =
                        c.qualifier.is_empty() || namespaces[c.file].contains(&c.qualifier);
                    exported(c.file, module, &c.name, follow)
                        .into_iter()
                        .filter(|&x| !c.is_new || defs[x].class)
                        .collect()
                }
                // A Python package: the definition its imports reach, or else the module's own by name.
                None if files[c.file].1 == Lang::Python => match py_call_defs(c)[..] {
                    [one] => vec![one],
                    _ => in_module(cands, module),
                },
                None => in_module(cands, module),
            };
            pick(&narrow(&defs, &found, c.args)).map(|d| (d, "import"))
        } else if c.member {
            None // a method on some value: its type is unknown here, and std or a dependency may define it
        } else if let Some(one) = if rust {
            // Rust: only a method of that very type. The file rule linked `ByteBuf::default()` (derived) to a neighbour's
            // `impl Default for Phase` (brotli, 18 Nov 2026).
            path_method(&c.qualifier, &c.name, c.file, c.args)
        } else {
            owned_by(&c.qualifier)
        } {
            Some((one, "type_path"))
        } else if rust && rtype(&c.qualifier, c.file, false).is_some() {
            None // a project type without that method: derived, a trait default, or a trait from a dependency
        } else if !c.qualifier.is_empty() {
            // `footnote_core::hash()`, `store::open()`: the qualifier names a crate (its folder) or a module (its file).
            let home = crates.get(c.qualifier.as_str());
            let found: Vec<usize> = match home {
                Some(d) => cands
                    .iter()
                    .copied()
                    .filter(|&x| files[defs[x].file].0.starts_with(d.as_str()))
                    .collect(),
                None => in_module(cands, &c.qualifier),
            };
            match found.as_slice() {
                [one] => Some((*one, "module_path")),
                _ => None,
            }
        } else {
            // A bare name defined in another file, not imported: measured 0 right in 12 (17 Nov 2026), so never linked.
            None
        };
        if let Some((t, rule)) = target {
            let mut roles = if c.in_macro { MACRO_ARG } else { 0 };
            let occ_rule = if rule == "propagated_literal" {
                roles |= PROPAGATED_LITERAL;
                "propagated_literal"
            } else {
                ""
            };
            docs[c.file].occurrences.push(Occurrence {
                range: c.range,
                symbol: sym(&defs[t]),
                roles,
                enclosing: None,
                rule: occ_rule,
            });
            rules.push(format!(
                "{}\t{}\t{}\t{}\t{rule}",
                files[c.file].0,
                c.range[0] + 1,
                c.name,
                files[defs[t].file].0
            ));
            resolved += 1;
        } else if c.is_new && cands.is_empty() {
            // `new Map()`, `new Error()`, a class of a dependency: not a project class, so nothing to report.
        } else {
            // Lower tiers (opt-in, FOOTNOTE_CODE_GUESSES=1): kept apart from the links above, so the default graph is unchanged.
            let by_receiver_name = || {
                // `store.save()`: a receiver named like a project type (`Store`, `my_store` -> `MyStore`), when that type has the method.
                let ty: String = c
                    .qualifier
                    .split('_')
                    .map(|w| {
                        let mut ch = w.chars();
                        ch.next()
                            .map(|f| f.to_uppercase().chain(ch).collect::<String>())
                            .unwrap_or_default()
                    })
                    .collect();
                (c.member && !ty.is_empty() && c.qualifier.chars().all(is_ident))
                    .then(|| method(&ty, &c.name, c.file, c.args))
                    .flatten()
            };
            // Tried and dropped (19 Nov 2026): a name defined once in the project (member 0.04 to 0.69, bare 0.0 to 0.65 precision).
            let guess: Option<(usize, &'static str)> = if guesses {
                by_receiver_name().map(|d| (d, "guess_receiver_name"))
            } else {
                None
            };
            if let Some((t, rule)) = guess {
                docs[c.file].occurrences.push(Occurrence {
                    range: c.range,
                    symbol: sym(&defs[t]),
                    roles: GUESS,
                    enclosing: None,
                    rule,
                });
                rules.push(format!(
                    "{}	{}	{}	{}	{rule}",
                    files[c.file].0,
                    c.range[0] + 1,
                    c.name,
                    files[defs[t].file].0
                ));
            }
            // The report: where the call is and which project definitions share its name, so an agent knows where to grep.
            // Five at most, the nearest first (#406): this file, the imported module, this crate, then the longest shared folder.
            let mut near: Vec<usize> = cands.to_vec();
            near.sort_by_cached_key(|&d| {
                let at = &files[defs[d].file].0;
                let shared = at
                    .split('/')
                    .zip(files[c.file].0.split('/'))
                    .take_while(|(x, y)| x == y)
                    .count();
                let imported = via.is_some_and(|m| match crates.get(first(m)) {
                    Some(dir) if files[c.file].1 == Lang::Rust => at.starts_with(dir.as_str()),
                    _ => !in_module(&[d], m).is_empty(),
                });
                (
                    defs[d].file != c.file,
                    !imported,
                    rust_dir[defs[d].file] != rust_dir[c.file],
                    std::cmp::Reverse(shared),
                )
            });
            docs[c.file].unresolved.push(Unresolved {
                line: c.range[0] + 1,
                name: c.name.clone(),
                candidates: near
                    .iter()
                    .take(5)
                    .map(|&d| format!("{}:{}", files[defs[d].file].0, defs[d].range[0] + 1))
                    .collect(),
            });
        }
    }
    Ok((docs, resolved, rules, seen, truncated))
}

/// Compiled tree-sitter queries per language: tags, imports and (JavaScript and TypeScript) re-exports. A language whose
/// queries do not compile has no entry, and its files read as empty.
type Compiled = HashMap<Lang, (Language, Query, Query, Option<Query>)>;

/// The queries of one language (see `Compiled`).
fn compile(l: Lang) -> Option<(Language, Query, Query, Option<Query>)> {
    let (lang, tags, imp) = grammar(l)?;
    // The grammar's tags query plus calls it leaves out: Rust path calls (`a::f()`), measured as the biggest gap.
    // TypeScript's own query holds only TS-only items; functions, classes and calls come from the JavaScript one (#216).
    let tags = match l {
        Lang::Rust => format!("{tags}\n{RUST_PATH_CALLS}"),
        Lang::Ts | Lang::Tsx => {
            format!(
                "{}\n{tags}\n{JS_CONSTRUCTOR}",
                tree_sitter_javascript::TAGS_QUERY
            )
        }
        Lang::Js => format!("{tags}\n{JS_CONSTRUCTOR}"),
        _ => tags.to_string(),
    };
    let (Ok(t), Ok(q)) = (Query::new(&lang, &tags), Query::new(&lang, imp)) else {
        return None;
    };
    let re = matches!(l, Lang::Ts | Lang::Tsx | Lang::Js)
        .then(|| Query::new(&lang, JS_REEXPORTS).ok())
        .flatten();
    Some((lang, t, q, re))
}

/// One parsing thread's reusable state: a parser (its grammar is set again only when the language changes) and a query
/// cursor, both kept across files instead of built for each one.
struct Worker {
    parser: Parser,
    cursor: QueryCursor,
    loaded: Option<Lang>,
}

impl Worker {
    fn new() -> Self {
        Worker {
            parser: Parser::new(),
            cursor: QueryCursor::new(),
            loaded: None,
        }
    }

    /// Make the parser read `l`; false when its grammar is refused.
    fn load(&mut self, l: Lang, lang: &Language) -> bool {
        if self.loaded == Some(l) {
            return true;
        }
        self.loaded = None;
        if self.parser.set_language(lang).is_err() {
            return false;
        }
        self.loaded = Some(l);
        true
    }
}

/// Threads that parse files at once: the cores the machine has, or `FOOTNOTE_CODE_THREADS` (at least 1; a measurement hook).
fn parse_threads() -> usize {
    std::env::var("FOOTNOTE_CODE_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// Stack of a parsing thread: as the main thread's (build.rs), since the tree walks recurse.
const PARSE_STACK: usize = 8 << 20;

/// The facts of `files[i]` for each `i` in `work`, in that order, whatever the thread count: threads take files from one
/// shared counter (largest first, so none ends the run alone with a big file) and each result goes back to its place.
/// Only the tree being read is held per thread, and a result is the file's facts, which the build keeps anyway.
fn extract_files(
    files: &[(String, Lang, Vec<u8>)],
    work: &[usize],
    rust_fields: Option<&Query>,
    closure_macros: &HashMap<String, bool>,
    threads: usize,
) -> Vec<FileFacts> {
    let mut compiled: Compiled = HashMap::new();
    for &i in work {
        let l = files[i].1;
        if let std::collections::hash_map::Entry::Vacant(e) = compiled.entry(l)
            && let Some(c) = compile(l)
        {
            e.insert(c);
        }
    }
    let mut order: Vec<usize> = (0..work.len()).collect();
    order.sort_by_key(|&k| std::cmp::Reverse(files[work[k]].2.len()));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let run = || {
        let mut w = Worker::new();
        let mut done: Vec<(usize, FileFacts)> = Vec::new();
        loop {
            let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(&k) = order.get(at) else { break };
            let (path, l, src) = &files[work[k]];
            let facts = if *l == Lang::Cobol {
                // A line scanner, no grammar.
                let mut f = FileFacts::default();
                cobol::extract(src, path, &mut f);
                f
            } else {
                extract(l, src, &mut w, &compiled, rust_fields, closure_macros)
            };
            done.push((k, facts));
        }
        done
    };
    // Small jobs stay on this thread: a hook's sync of a few files is not worth a spawn.
    let threads = if work.len() < 4 {
        1
    } else {
        threads.min(work.len())
    };
    let mut slots: Vec<Option<FileFacts>> = work.iter().map(|_| None).collect();
    let mut batches: Vec<Vec<(usize, FileFacts)>> = Vec::new();
    std::thread::scope(|s| {
        let handles: Vec<_> = (1..threads)
            .filter_map(|_| {
                std::thread::Builder::new()
                    .stack_size(PARSE_STACK)
                    .spawn_scoped(s, run)
                    .ok()
            })
            .collect();
        // This thread works too, and takes what a refused spawn leaves.
        batches.push(run());
        for h in handles {
            match h.join() {
                Ok(b) => batches.push(b),
                Err(p) => std::panic::resume_unwind(p),
            }
        }
    });
    for (k, f) in batches.into_iter().flatten() {
        slots[k] = Some(f);
    }
    slots.into_iter().map(Option::unwrap_or_default).collect()
}

/// What the parser reads from one file alone, before any link across files is made. It depends only on the file's bytes
/// (and, for Rust, on the project's closure-taking macros), so `sync` keeps it per file and content hash (#416).
fn extract(
    l: &Lang,
    src: &[u8],
    w: &mut Worker,
    compiled: &Compiled,
    rust_fields: Option<&Query>,
    closure_macros: &HashMap<String, bool>,
) -> FileFacts {
    let mut out = FileFacts::default();
    // Per-class fields, (class, field) -> declarations/assignments: one step of a receiver chain (`self.store.save()`).
    let mut raw_fields: HashMap<(String, String), Vec<FieldSpec>> = HashMap::new();
    // Every field name declared or assigned on a class, including untyped ones, so it hides an inherited method.
    let mut field_names: HashSet<(String, String)> = HashSet::new();
    // Inheritance: class -> the types a class or interface extends or implements.
    let mut supers: HashMap<String, Vec<String>> = HashMap::new();
    let Some((lang, tags, imp, reexp)) = compiled.get(l) else {
        return out;
    };
    if !w.load(*l, lang) {
        return out;
    }
    let Some(tree) = w.parser.parse(src, None) else {
        return out;
    };
    // A closure-taking test macro's invocations, parsed as the Rust they stand for (#413).
    let mut tree = tree;
    let mut macro_fns: Vec<MacroFn> = Vec::new();
    let rewritten: Vec<u8>;
    let src = match rust_macro_closures(&mut w.parser, *l, &tree, src, closure_macros) {
        Some((t, buf, f)) => {
            (tree, rewritten, macro_fns) = (t, buf, f);
            rewritten.as_slice()
        }
        None => src,
    };
    // `m!(name, |..| body)` defines the function `name`, where a compiler's index defines it too.
    for m in &macro_fns {
        out.defs.push(Def {
            name: m.name.clone(),
            kind: "function",
            file: 0,
            range: m.name_range,
            span: m.span,
            signature: format!("fn {}()", m.name),
            owner: None,
            ret: None,
            arity: None,
            is_test: m.is_test,
            ctor: false,
            class: false,
            qualified_owner: false,
            variant: false,
            link: Link::default(),
        });
    }
    if *l == Lang::Rust {
        for (variant, owner) in rust_tuple_variants(tree.root_node(), src) {
            let Some(name) = variant.child_by_field_name("name") else {
                continue;
            };
            out.defs.push(Def {
                name: name.utf8_text(src).unwrap_or_default().into(),
                kind: "type",
                file: 0,
                range: range(&name),
                span: range(&variant),
                signature: variant
                    .utf8_text(src)
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(200)
                    .collect(),
                owner: Some(owner),
                ret: None,
                arity: None,
                is_test: false,
                ctor: false,
                class: false,
                qualified_owner: false,
                variant: true,
                link: Link::default(),
            });
        }
    }
    let names = tags.capture_names();
    let mut seen = HashSet::new();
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
        if cap.starts_with("definition.") {
            if !seen.insert(node.id()) {
                continue; // Rust methods match both `definition.method` and `definition.function`
            }
            let kind = match cap {
                "definition.function" | "definition.method" | "definition.constructor" => {
                    "function"
                }
                // `mod store;`: a module is a path step, never the owner of `Type::f()`.
                "definition.module" => "module",
                _ => "type",
            };
            let signature = node
                .utf8_text(src)
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .trim();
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
                    .map(|r| owner.as_deref().map_or(r.to_string(), |o| swap_self(r, o)));
                (owner, ret)
            } else {
                (None, None)
            };
            out.defs.push(Def {
                name: text.into(),
                kind,
                file: 0,
                range: range(&n),
                // A decorated Python definition holds its decorators, as a compiler's index does: `@app.route("/")` is
                // a call the decorated function makes, not one of the code around it (#411).
                span: range(
                    &node
                        .parent()
                        .filter(|p| *l == Lang::Python && p.kind() == "decorated_definition")
                        .unwrap_or(node),
                ),
                signature: signature.chars().take(200).collect(),
                owner,
                ret,
                arity: java_arity(node, *l),
                is_test: *l == Lang::Rust && kind == "function" && rust_is_test_def(node, src),
                ctor: cap == "definition.constructor",
                class: cap == "definition.class",
                qualified_owner,
                variant: false,
                link: Link::default(),
            });
        } else if cap == "reference.class" {
            // `new X(..)` is a call to the class `X` (#405). The TypeScript and JavaScript queries both tag it; only a plain
            // name counts (`new ns.X()` has a qualifier to resolve), and it is read once.
            if n.kind() == "identifier" && seen.insert(n.id()) {
                out.calls.push(Call {
                    name: text.into(),
                    qualifier: String::new(),
                    member: false,
                    recv: None,
                    args: None,
                    within: Vec::new(),
                    file: 0,
                    range: range(&n),
                    in_macro: false,
                    is_new: true,
                    module_alias: None,
                });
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
            out.calls.push(Call {
                name: text.into(),
                qualifier,
                member,
                recv,
                args: (*l == Lang::Java)
                    .then(|| {
                        node.child_by_field_name("arguments")
                            .map(|a| a.named_child_count())
                    })
                    .flatten(),
                within: if *l == Lang::Java && !member && qualifier_is_empty {
                    enclosing_classes(node, src)
                } else {
                    Vec::new()
                },
                file: 0,
                range: range(&n),
                in_macro: false,
                is_new: false,
                module_alias: (*l == Lang::Python && member)
                    .then(|| {
                        f.and_then(|f| f.child_by_field_name("object"))
                            .and_then(|o| py_module_name(o, src))
                    })
                    .flatten(),
            });
        } else if *l == Lang::Rust {
            // A macro's arguments are an unparsed token tree: `f(..)` and `a::f(..)` inside them are calls (#197).
            for (name, qualifier) in macro_calls(node, src) {
                out.calls.push(Call {
                    name: name.utf8_text(src).unwrap_or_default().into(),
                    qualifier,
                    member: false,
                    recv: None,
                    args: None,
                    within: Vec::new(),
                    file: 0,
                    range: range(&name),
                    in_macro: true,
                    is_new: false,
                    module_alias: None,
                });
            }
        }
    }
    if *l == Lang::Rust {
        out.rust_links
            .extend(rust_trait_links(tree.root_node(), src));
    }
    if *l == Lang::C {
        c::extract(tree.root_node(), src, &mut out);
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
                    if text.contains(&format!("* as {bound}")) {
                        out.namespaces.insert(bound.clone());
                    }
                    // One name imported from two modules (in different scopes of a file) has no single identity.
                    // An alias (`use a::Other as Builder`) hides the real name, so `Builder` is not a lookup key.
                    if *l == Lang::Rust
                        && (out.imports.get(&bound).is_some_and(|m| *m != module)
                            || text.contains(&format!(" as {bound}")))
                    {
                        out.conflicting.insert(bound.clone());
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
    out.raw_fields = raw_fields
        .into_iter()
        .map(|((class, field), specs)| (class, field, specs))
        .collect();
    out.field_names = field_names.into_iter().collect();
    out.supers = supers.into_iter().collect();
    out
}

/// Java overloads: of several definitions of one name, those taking as many parameters as the call has arguments. Abstains
/// (keeps them all) when the count is unknown or one of them is varargs, and leaves a single definition alone.
fn narrow(defs: &[Def], v: &[usize], args: Option<usize>) -> Vec<usize> {
    match args {
        Some(n) if v.len() > 1 && v.iter().all(|&d| defs[d].arity.is_some()) => v
            .iter()
            .copied()
            .filter(|&d| defs[d].arity == Some(n))
            .collect(),
        _ => v.to_vec(),
    }
}

/// A Java method's parameter count (`None` when it is varargs or not Java).
fn java_arity(node: Node, l: Lang) -> Option<usize> {
    if l != Lang::Java {
        return None;
    }
    let params = node.child_by_field_name("parameters")?;
    let mut c = params.walk();
    let kinds: Vec<&str> = params.named_children(&mut c).map(|p| p.kind()).collect();
    (!kinds.contains(&"spread_parameter"))
        .then(|| kinds.iter().filter(|k| **k == "formal_parameter").count())
}

fn is_rust_test_mod_name(name: &str) -> bool {
    matches!(name, "test" | "tests") || name.ends_with("_test") || name.ends_with("_tests")
}

/// Nesting limit for `all(...)` in a `#[cfg]`: deeper input is treated as not requiring `test` (fail closed).
const MAX_CFG_DEPTH: usize = 32;

fn cfg_expr_requires_test(expr: &str) -> bool {
    cfg_requires_test_at(expr, 0)
}

fn cfg_requires_test_at(expr: &str, level: usize) -> bool {
    if level > MAX_CFG_DEPTH {
        return false;
    }
    let s = expr.trim();
    if s == "test" {
        return true;
    }
    let Some(rest) = s.strip_prefix("all") else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(inner) = rest.strip_prefix('(').and_then(|x| x.strip_suffix(')')) else {
        return false;
    };
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                let Some(d) = depth.checked_sub(1) else {
                    return false;
                };
                depth = d;
            }
            ',' if depth == 0 => {
                args.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_str || depth != 0 {
        return false;
    }
    args.push(&inner[start..]);
    args.into_iter().any(|a| cfg_requires_test_at(a, level + 1))
}

fn rust_attr_is_cfg_test(attr: Node, src: &[u8]) -> bool {
    if attr.kind() != "attribute" {
        return false;
    }
    let Some(path_node) = attr.named_child(0) else {
        return false;
    };
    if !matches!(path_node.kind(), "identifier" | "scoped_identifier") {
        return false;
    }
    let Ok(path_text) = path_node.utf8_text(src) else {
        return false;
    };
    let path_text = path_text.trim();
    if path_text != "cfg" && !path_text.ends_with("::cfg") {
        return false;
    }
    let Some(args) = attr
        .child_by_field_name("arguments")
        .and_then(|n| n.utf8_text(src).ok())
    else {
        return false;
    };
    let Some(inner) = args
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    cfg_expr_requires_test(inner)
}

fn rust_attr_is_test_fn(attr: Node, src: &[u8]) -> bool {
    if rust_attr_is_cfg_test(attr, src) {
        return true;
    }
    if attr.kind() != "attribute" || attr.child_by_field_name("value").is_some() {
        return false;
    }
    let Some(path_node) = attr.named_child(0) else {
        return false;
    };
    if !matches!(path_node.kind(), "identifier" | "scoped_identifier") {
        return false;
    }
    let Ok(path_text) = path_node.utf8_text(src) else {
        return false;
    };
    let last = path_text.split("::").last().map(str::trim).unwrap_or("");
    matches!(last, "test" | "rstest" | "test_case" | "wasm_bindgen_test")
}

fn rust_preceding_attr_matches(node: Node, src: &[u8], pred: impl Fn(Node, &[u8]) -> bool) -> bool {
    let mut sib = node.prev_sibling();
    while let Some(cur) = sib {
        match cur.kind() {
            "attribute_item" => {
                if cur.named_child(0).is_some_and(|attr| pred(attr, src)) {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        sib = cur.prev_sibling();
    }
    false
}

fn rust_has_inner_cfg_test(container: Node, src: &[u8]) -> bool {
    let mut c = container.walk();
    container.named_children(&mut c).any(|k| {
        k.kind() == "inner_attribute_item"
            && k.named_child(0)
                .is_some_and(|attr| rust_attr_is_cfg_test(attr, src))
    })
}

fn rust_is_test_def(node: Node, src: &[u8]) -> bool {
    if rust_preceding_attr_matches(node, src, rust_attr_is_test_fn) {
        return true;
    }
    let mut p = node.parent();
    while let Some(x) = p {
        match x.kind() {
            "mod_item"
                if x.child_by_field_name("name")
                    .and_then(|n| n.utf8_text(src).ok())
                    .is_some_and(is_rust_test_mod_name)
                    || rust_preceding_attr_matches(x, src, rust_attr_is_cfg_test) =>
            {
                return true;
            }
            "impl_item" if rust_preceding_attr_matches(x, src, rust_attr_is_cfg_test) => {
                return true;
            }
            "declaration_list" | "source_file" if rust_has_inner_cfg_test(x, src) => {
                return true;
            }
            _ => {}
        }
        p = x.parent();
    }
    false
}

/// Whether the innermost item around a call declares the called name before the call: `let f =`, `const f`, `var f`,
/// `f := `, `f = `, a parameter `f:` or a closure argument `|f|`. Text patterns, not scopes: a miss only loses a link.
/// `text` is the file decoded once, `starts` its line offsets and `mine` its definitions: per call, a scan of every
/// definition in the project and a fresh decode of the file made large repositories quadratic (#246).
fn binds_locally(text: &str, starts: &[usize], defs: &[Def], mine: &[usize], c: &Call) -> bool {
    let Some(item) = mine
        .iter()
        .map(|&d| &defs[d])
        .filter(|d| d.span[0] <= c.range[0] && c.range[0] <= d.span[2])
        .min_by_key(|d| d.span[2] - d.span[0])
    else {
        return false;
    };
    let at = |line: i32| starts.get(line as usize).copied().unwrap_or(text.len());
    let before = &text[at(item.span[0])..at(c.range[0] + 1)];
    let n = &c.name;
    [
        format!("let {n} "),
        format!("let {n}="),
        format!("let mut {n} "),
        format!("const {n} "),
        format!("const {n}="),
        format!("var {n} "),
        format!("var {n}="),
        format!("{n} := "),
        format!(" {n} = "),
        format!("({n}:"),
        format!(", {n}:"),
        format!("|{n}|"),
        format!("|{n},"),
        format!("({n},"),
        format!("({n})"),
    ]
    .iter()
    .any(|p| before.contains(p.as_str()))
}

/// The type an `impl` block is for (`impl<T> Trait for Store<T>` -> `Store`), or a trait's name.
fn owner_name(item: &Node, src: &[u8]) -> Option<String> {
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

/// The trait relations a Rust file states: `impl Trait for Type` as (`Type`, `Trait`) and `trait A: B + C` as (`A`, `B`),
/// (`A`, `C`), as written. A type behind `Box`, `Arc` or `Rc` is not the type that implements (`impl Tr for Box<Foo>`).
fn rust_trait_links(root: Node, src: &[u8]) -> Vec<(String, String)> {
    let text = |n: Node| n.utf8_text(src).ok().map(|t| t.trim().to_string());
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "impl_item" => {
                if let (Some(t), Some(tr)) = (
                    n.child_by_field_name("type").and_then(text),
                    n.child_by_field_name("trait").and_then(text),
                ) && !["Box<", "Arc<", "Rc<"]
                    .iter()
                    .any(|w| t.trim_start_matches(['&', ' ']).starts_with(w))
                {
                    out.push((t, tr));
                }
            }
            "trait_item" => {
                if let (Some(name), Some(bounds)) = (
                    n.child_by_field_name("name").and_then(text),
                    n.child_by_field_name("bounds"),
                ) {
                    let mut c = bounds.walk();
                    out.extend(bounds.named_children(&mut c).filter_map(|b| {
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
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out
}

/// The `macro_rules!` definitions of a Rust file as (name, `Some(is_test)` when the macro turns its closure into a function):
/// `($name:ident, $f:expr) => { #[test] fn $name() { .. $f(..) .. } }`, a test wrapper such as ripgrep's `rgtest!`. Every
/// rule of the macro must have that shape; any other macro is `None` (#413).
fn rust_closure_macros(root: Node, src: &[u8]) -> Vec<(String, Option<bool>)> {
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
fn closure_rule(rule: Node, src: &[u8]) -> Option<bool> {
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
fn rust_tuple_variants<'a>(root: Node<'a>, src: &[u8]) -> Vec<(Node<'a>, String)> {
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
struct MacroFn {
    name: String,
    /// The first argument, where the generated function is defined.
    name_range: [i32; 4],
    /// The whole invocation: the generated function's body.
    span: [i32; 4],
    /// Where the macro's own name starts: the call the rewritten source holds there is not a call of a function `m`.
    macro_at: usize,
    is_test: bool,
}

/// Whether the arguments of a macro invocation are `(name, |..| body)`: an identifier, a comma, a closure, nothing else.
fn closure_args(args: Node, src: &[u8]) -> bool {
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
fn rust_macro_closures(
    parser: &mut Parser,
    l: Lang,
    tree: &Tree,
    src: &[u8],
    macros: &HashMap<String, bool>,
) -> Option<(Tree, Vec<u8>, Vec<MacroFn>)> {
    if l != Lang::Rust || macros.is_empty() {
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

/// The closure-taking test macros the project's Rust files define, by name. A name defined twice, once in another shape,
/// is not one (#413).
fn project_closure_macros(
    files: &[(String, Lang, Vec<u8>)],
    shas: &[&str],
    parser: &mut Parser,
    cache: &mut dyn FactsCache,
) -> HashMap<String, bool> {
    let mut found: HashMap<String, Option<bool>> = HashMap::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return HashMap::new();
    }
    for (i, (path, _, src)) in files.iter().enumerate().filter(|f| f.1.1 == Lang::Rust) {
        if !src.windows(12).any(|w| w == b"macro_rules!") {
            continue;
        }
        let macros = match cache.macros(path, shas[i]) {
            Some(m) => m,
            None => {
                let Some(tree) = parser.parse(src, None) else {
                    continue;
                };
                let m = rust_closure_macros(tree.root_node(), src);
                cache.put_macros(path, shas[i], &m);
                m
            }
        };
        for (name, shape) in macros {
            let prior = found.insert(name.clone(), shape);
            if prior.is_some_and(|p| p != shape) {
                found.insert(name, None);
            }
        }
    }
    found
        .into_iter()
        .filter_map(|(n, t)| Some((n, t?)))
        .collect()
}

/// The rewritten call that starts at byte `at` and ends at `end`, when it is `m(name, |..| body)` with no syntax error.
fn macro_fn(
    t: &Tree,
    buf: &[u8],
    at: usize,
    end: usize,
    macros: &HashMap<String, bool>,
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

/// An `impl` whose type is written as a path (`impl From<A> for io::Error`): the name left by `owner_name` is only its last
/// word. Generic arguments do not count (`impl Wrapper<a::B>`).
fn impl_names_a_path(item: &Node, src: &[u8]) -> bool {
    item.kind() == "impl_item"
        && item
            .child_by_field_name("type")
            .and_then(|t| t.utf8_text(src).ok())
            .is_some_and(|t| t.split('<').next().unwrap_or("").contains("::"))
}

fn impl_owner(n: &Node, src: &[u8]) -> Option<String> {
    let mut p = n.parent();
    while let Some(x) = p {
        if let Some(o) = owner_name(&x, src) {
            return Some(o);
        }
        p = x.parent();
    }
    None
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte offsets where `w` occurs as a whole word in `t`.
fn word_at(t: &str, w: &str) -> Vec<usize> {
    t.match_indices(w)
        .filter(|(i, _)| {
            !t[..*i].chars().next_back().is_some_and(is_ident)
                && !t[i + w.len()..].chars().next().is_some_and(is_ident)
        })
        .map(|(i, _)| i)
        .collect()
}

fn has_word(t: &str, w: &str) -> bool {
    !word_at(t, w).is_empty()
}

fn swap_self(t: &str, owner: &str) -> String {
    let mut out = t.to_string();
    for i in word_at(t, "Self").into_iter().rev() {
        out.replace_range(i..i + 4, owner);
    }
    out
}

fn swap_self_base(b: Base, owner: Option<&str>) -> Option<Base> {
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

type ClassHomeFn<'a> = dyn Fn(&str, usize) -> Option<(usize, String)> + 'a;
type MethodFn<'a> = dyn Fn(&str, &str, usize, Option<usize>) -> Option<usize> + 'a;
type FieldMap = HashMap<(usize, String, String), Vec<FieldSpec>>;

struct TypeEnv<'a> {
    defs: &'a [Def],
    imports: &'a [HashMap<String, String>],
    local: &'a dyn Fn(&str, usize) -> bool,
    by_name: &'a HashMap<&'a str, Vec<usize>>,
    raw_fields: &'a FieldMap,
    supers: &'a HashMap<(usize, String), Vec<String>>,
    type_name: &'a dyn Fn(&str, usize) -> Option<String>,
    owner: &'a dyn Fn(&str, usize) -> Option<String>,
    class_home: &'a ClassHomeFn<'a>,
    method: &'a MethodFn<'a>,
}

fn resolve_field(
    env: &TypeEnv<'_>,
    file: usize,
    cls: &str,
    field: &str,
    depth: u8,
) -> Option<(String, usize)> {
    let specs = env
        .raw_fields
        .get(&(file, cls.to_string(), field.to_string()))?;
    let explicit: Vec<&String> = specs
        .iter()
        .filter_map(|s| match s {
            FieldSpec::Explicit(t) => Some(t),
            _ => None,
        })
        .collect();
    if !explicit.is_empty() {
        let mut keys: Vec<(String, &str)> = Vec::new();
        for t in explicit {
            let n = (env.type_name)(t, file)?;
            if !keys.iter().any(|(k, _)| k == &n) {
                keys.push((n, t.as_str()));
            }
        }
        return match keys[..] {
            [(_, raw)] => Some((raw.to_string(), file)),
            _ => None,
        };
    }
    let mut has_init = false;
    let mut chosen: Option<(String, String, usize)> = None;
    for s in specs {
        let (is_init, rhs) = match s {
            FieldSpec::Init(r) => (true, r),
            FieldSpec::Reassign(r) => (false, r),
            FieldSpec::Explicit(_) => unreachable!(),
        };
        if is_init {
            has_init = true;
        }
        let (b, steps) = rhs.as_ref()?;
        let (ty, ctx) = resolve_type(env, b, steps, file, depth + 1)?;
        let n = (env.type_name)(&ty, ctx)?;
        match &chosen {
            None => chosen = Some((n, ty, ctx)),
            Some((prev_n, _, _)) if prev_n == &n => {}
            Some(_) => return None,
        }
    }
    has_init
        .then(|| chosen.map(|(_, ty, ctx)| (ty, ctx)))
        .flatten()
}

fn resolve_type(
    env: &TypeEnv<'_>,
    b: &Base,
    steps: &[Step],
    file: usize,
    depth: u8,
) -> Option<(String, usize)> {
    if depth > 8 {
        return None;
    }
    let (mut t, mut context) = match b {
        Base::Type(t) => (t.clone(), file),
        Base::Static(ty, f) => {
            let d = &env.defs[(env.method)(ty, f, file, None)?];
            (d.ret.clone()?, d.file)
        }
        Base::Call(f) if (env.owner)(f, file).is_some() => (f.clone(), file),
        Base::Call(f) => {
            // A function imported from outside the project is not the project's function of that name.
            if env.imports[file]
                .get(f)
                .is_some_and(|m| !(env.local)(m, file))
            {
                return None;
            }
            // One definition: overloads may differ in what they return.
            let [one] = env.by_name.get(f.as_str())?[..] else {
                return None;
            };
            let d = &env.defs[one];
            if d.kind != "function" || d.owner.is_some() {
                return None;
            }
            (d.ret.clone()?, d.file)
        }
    };
    for s in steps {
        t = match s {
            Step::Try => unwrap_ty(&t)?,
            Step::Call(m) if m == "unwrap" || m == "expect" => unwrap_ty(&t)?,
            Step::Call(m) => {
                let d = &env.defs[(env.method)(&t, m, context, None)?];
                context = d.file;
                d.ret.clone()?
            }
            Step::Field(f) => {
                let mut level = vec![(env.class_home)(&t, context)?];
                let mut seen: HashSet<(usize, String)> = level.iter().cloned().collect();
                let mut hit = None;
                for _ in 0..8 {
                    let hits: Vec<(String, usize)> = level
                        .iter()
                        .filter_map(|(f_id, c_name)| resolve_field(env, *f_id, c_name, f, depth))
                        .collect();
                    if hits.len() == 1 {
                        hit = hits.into_iter().next();
                        break;
                    }
                    if !hits.is_empty() {
                        break;
                    }
                    level = level
                        .iter()
                        .filter_map(|(f_id, c_name)| {
                            env.supers
                                .get(&(*f_id, c_name.clone()))
                                .map(|sups| (*f_id, sups))
                        })
                        .flat_map(|(f_id, sups)| {
                            sups.iter()
                                .filter_map(move |sup| (env.class_home)(sup, f_id))
                        })
                        .filter(|k| seen.insert(k.clone()))
                        .collect();
                    if level.is_empty() {
                        break;
                    }
                }
                let (one, field_ctx) = hit?;
                context = field_ctx;
                one
            }
        };
    }
    Some((t, context))
}

/// The type's own name: `&'a mut crate::x::Store<T>` -> `Store`; `Box`, `Arc` and `Rc` are looked through.
fn head(t: &str) -> String {
    let mut t = t.trim();
    loop {
        let mut s = t.trim_start_matches('&').trim_start();
        if s.starts_with('\'') {
            s = s.split_once(' ').map_or("", |x| x.1);
        }
        for p in ["mut ", "dyn ", "impl "] {
            s = s.trim_start_matches(p).trim_start();
        }
        let name = s
            .split('<')
            .next()
            .unwrap_or("")
            .rsplit("::")
            .next()
            .unwrap_or("")
            .trim();
        match (["Box", "Arc", "Rc"].contains(&name), generic_arg(s)) {
            (true, Some(inner)) => t = inner,
            _ => return name.to_string(),
        }
    }
}

/// The first type argument: `Result<Store, E>` -> `Store`.
fn generic_arg(t: &str) -> Option<&str> {
    let inner = t.get(t.find('<')? + 1..t.rfind('>')?)?;
    let mut depth = 0;
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => return Some(inner[..i].trim()),
            _ => {}
        }
    }
    Some(inner.trim())
}

/// What `?`, `unwrap()` or `expect()` leaves of a `Result` or an `Option`.
fn unwrap_ty(t: &str) -> Option<String> {
    let s = t.trim().trim_start_matches('&').trim_start();
    let name = s.split('<').next()?.rsplit("::").next()?.trim();
    // `Promise`: what TypeScript's `await` leaves.
    ["Result", "Option", "Promise"]
        .contains(&name)
        .then(|| generic_arg(s).map(str::to_string))
        .flatten()
}

/// Trace a Rust expression to where its type is written: `self`, a typed `let` or parameter, `Type { .. }`, `Type::f()`,
/// followed by fields, method calls and `?`. Anything else (a closure argument, a pattern, a macro) gives up.
fn receiver(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    if depth > 12 {
        return None;
    }
    let text = |n: Node| n.utf8_text(src).ok().map(str::to_string);
    let then = |inner: Node, step: Step| {
        let (b, mut s) = receiver(inner, src, depth + 1)?;
        s.push(step);
        Some((b, s))
    };
    match e.kind() {
        "self" => Some((Base::Type("Self".into()), vec![])),
        "identifier" => declared(e, src, depth),
        "field_expression" => then(
            e.child_by_field_name("value")?,
            Step::Field(text(e.child_by_field_name("field")?)?),
        ),
        "call_expression" => {
            let f = e.child_by_field_name("function")?;
            match f.kind() {
                "field_expression" => then(
                    f.child_by_field_name("value")?,
                    Step::Call(text(f.child_by_field_name("field")?)?),
                ),
                "scoped_identifier" => Some((
                    Base::Static(
                        text(f.child_by_field_name("path")?)?,
                        text(f.child_by_field_name("name")?)?,
                    ),
                    vec![],
                )),
                _ => None,
            }
        }
        "try_expression" => then(e.named_child(0)?, Step::Try),
        "reference_expression" => receiver(e.child_by_field_name("value")?, src, depth + 1),
        "parenthesized_expression" | "await_expression" => {
            receiver(e.named_child(0)?, src, depth + 1)
        }
        "struct_expression" => Some((Base::Type(text(e.child_by_field_name("name")?)?), vec![])),
        _ => None,
    }
}

/// Where a Rust variable is declared before `e`: the nearest `let` in an enclosing block (so shadowing holds) or a
/// parameter of the enclosing function. A closure argument, a loop, `if let` or match pattern with that name gives up.
fn declared(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    let name = e.utf8_text(src).ok()?;
    let mut child = e;
    while let Some(p) = child.parent() {
        match p.kind() {
            "block" => {
                let mut c = p.walk();
                let lets: Vec<Node> = p
                    .named_children(&mut c)
                    .take_while(|k| k.end_byte() <= child.start_byte())
                    .filter(|k| k.kind() == "let_declaration")
                    .collect();
                for l in lets.iter().rev() {
                    let pat = l.child_by_field_name("pattern")?.utf8_text(src).ok()?;
                    if pat.trim_start_matches("mut ").trim() == name {
                        if let Some(t) = l.child_by_field_name("type") {
                            return Some((Base::Type(t.utf8_text(src).ok()?.into()), vec![]));
                        }
                        return receiver(l.child_by_field_name("value")?, src, depth + 1);
                    }
                    if has_word(pat, name) {
                        return None; // bound inside a tuple or struct pattern
                    }
                }
            }
            "function_item" => {
                let params = p.child_by_field_name("parameters")?;
                let mut c = params.walk();
                let found = params
                    .named_children(&mut c)
                    .filter(|k| k.kind() == "parameter")
                    .find(|k| {
                        k.child_by_field_name("pattern")
                            .and_then(|x| x.utf8_text(src).ok())
                            .is_some_and(|x| x.trim_start_matches("mut ").trim() == name)
                    })?;
                return Some((
                    Base::Type(
                        found
                            .child_by_field_name("type")?
                            .utf8_text(src)
                            .ok()?
                            .into(),
                    ),
                    vec![],
                ));
            }
            "closure_expression" | "for_expression" | "if_expression" | "while_expression"
            | "match_arm" => {
                // `|dir: Dir| dir.create()`: a closure parameter with a written type is that type (#413).
                if p.kind() == "closure_expression"
                    && let Some(ty) = closure_param_type(p, name, src)
                {
                    return Some((Base::Type(ty), vec![]));
                }
                let head = String::from_utf8_lossy(&src[p.start_byte()..child.start_byte()]);
                if has_word(&head, name) {
                    return None;
                }
            }
            _ => {}
        }
        child = p;
    }
    None
}

/// The written type of the closure parameter `name` (`|dir: Dir, mut cmd: TestCommand|`); none for an untyped or destructured one.
fn closure_param_type(closure: Node, name: &str, src: &[u8]) -> Option<String> {
    let params = closure.child_by_field_name("parameters")?;
    let mut c = params.walk();
    let found = params
        .named_children(&mut c)
        .filter(|k| k.kind() == "parameter")
        .find(|k| {
            k.child_by_field_name("pattern")
                .and_then(|x| x.utf8_text(src).ok())
                .is_some_and(|x| x.trim_start_matches("mut ").trim() == name)
        })?;
    Some(
        found
            .child_by_field_name("type")?
            .utf8_text(src)
            .ok()?
            .into(),
    )
}

/// A TypeScript or Python type's own class: `Store | null`, `Optional[Store]`, `"Store"` -> `Store`. Arrays, unions of
/// classes and qualified names (`models.Store`) give up; `list[Store]` comes out as `list`, which no project class owns.
fn head_dyn(t: &str) -> Option<String> {
    let t = t
        .trim()
        .trim_start_matches(':')
        .trim()
        .trim_matches(['"', '\'']);
    let t = t
        .strip_prefix("Optional[")
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(t);
    let parts: Vec<&str> = t
        .split('|')
        .map(str::trim)
        .filter(|p| !["None", "null", "undefined"].contains(p))
        .collect();
    let [one] = parts[..] else { return None };
    let name = one.split(['<', '[']).next()?.trim();
    (!one.contains("[]") && !name.is_empty() && name.chars().all(is_ident))
        .then(|| name.to_string())
}

fn is_null_literal(v: Node) -> bool {
    matches!(v.kind(), "none" | "null" | "undefined" | "null_literal")
}

/// TypeScript and Python field specs as (class, field, Option<FieldSpec>): explicit annotations (`attr: T`,
/// `constructor(private readonly r: R)`, `self.x: T`), constructor / class-level initializers, and non-constructor
/// reassignments (so conflicting reassignments are skipped, while still recording the field name).
fn class_fields(root: Node, src: &[u8]) -> Vec<(String, String, Option<FieldSpec>)> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("").to_string();
    let clean_ty = |t: String| t.trim_start_matches(':').trim().to_string();
    let mut out = Vec::new();
    // Stack carries (node, enclosing class name, whether inside constructor/init directly, function nesting depth).
    let mut stack = vec![(root, String::new(), false, 0usize)];
    while let Some((n, outer, in_ctor, fn_depth)) = stack.pop() {
        let (cls, next_ctor, next_depth) = match n.kind() {
            "class_definition"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration" => (owner_name(&n, src).unwrap_or_default(), false, 0),
            // Anonymous `class { ... }` expression or non-arrow JS/TS function gets its own `this`.
            "class" => (owner_name(&n, src).unwrap_or_default(), false, 0),
            "function_declaration" | "function_expression" | "function" => {
                (String::new(), false, 0)
            }
            "function_definition" => {
                let name = n
                    .child_by_field_name("name")
                    .and_then(|k| k.utf8_text(src).ok())
                    .unwrap_or("");
                let ctor = !outer.is_empty() && fn_depth == 0 && name == "__init__";
                (outer, ctor, fn_depth + 1)
            }
            "method_definition" => {
                let name = n
                    .child_by_field_name("name")
                    .and_then(|k| k.utf8_text(src).ok())
                    .unwrap_or("");
                let ctor = !outer.is_empty() && fn_depth == 0 && name == "constructor";
                (outer, ctor, fn_depth + 1)
            }
            _ => (outer, in_ctor, fn_depth),
        };
        if !cls.is_empty() {
            let assign_spec = |rhs: Node| -> Option<FieldSpec> {
                if is_null_literal(rhs) {
                    return None;
                }
                let resolved = receiver_dyn(rhs, src, 0)
                    .and_then(|(b, s)| Some((swap_self_base(b, Some(&cls))?, s)));
                Some(if in_ctor {
                    FieldSpec::Init(resolved)
                } else {
                    FieldSpec::Reassign(resolved)
                })
            };
            match n.kind() {
                "assignment" | "assignment_expression" => {
                    if let Some(l) = n.child_by_field_name("left") {
                        let class_body_field = l.kind() == "identifier"
                            && n.parent()
                                .and_then(|p| p.parent())
                                .and_then(|b| b.parent())
                                .is_some_and(|c| c.kind() == "class_definition");
                        let self_attr = matches!(l.kind(), "attribute" | "member_expression")
                            && l.child_by_field_name("object")
                                .is_some_and(|o| matches!(text(o).as_str(), "self" | "this"));
                        let field_node = if self_attr {
                            l.child_by_field_name("attribute")
                                .or_else(|| l.child_by_field_name("property"))
                        } else if class_body_field {
                            Some(l)
                        } else {
                            None
                        };
                        if let Some(f) = field_node {
                            let spec = if let Some(t) = n.child_by_field_name("type") {
                                Some(FieldSpec::Explicit(clean_ty(text(t))))
                            } else if let Some(rhs) = n.child_by_field_name("right") {
                                if class_body_field {
                                    (!is_null_literal(rhs)).then(|| {
                                        FieldSpec::Init(receiver_dyn(rhs, src, 0).and_then(
                                            |(b, s)| Some((swap_self_base(b, Some(&cls))?, s)),
                                        ))
                                    })
                                } else {
                                    assign_spec(rhs)
                                }
                            } else {
                                None
                            };
                            out.push((cls.clone(), text(f), spec));
                        }
                    }
                }
                "public_field_definition" => {
                    if let Some(f) = n.child_by_field_name("name") {
                        let spec =
                            if let Some(t) = n.child_by_field_name("type") {
                                Some(FieldSpec::Explicit(clean_ty(text(t))))
                            } else if let Some(val) = n.child_by_field_name("value") {
                                (!is_null_literal(val)).then(|| {
                                    FieldSpec::Init(receiver_dyn(val, src, 0).and_then(|(b, s)| {
                                        Some((swap_self_base(b, Some(&cls))?, s))
                                    }))
                                })
                            } else {
                                None
                            };
                        out.push((cls.clone(), text(f), spec));
                    }
                }
                "property_signature"
                    if n.parent().is_some_and(|p| p.kind() == "interface_body") =>
                {
                    if let (Some(f), Some(t)) =
                        (n.child_by_field_name("name"), n.child_by_field_name("type"))
                    {
                        out.push((
                            cls.clone(),
                            text(f),
                            Some(FieldSpec::Explicit(clean_ty(text(t)))),
                        ));
                    }
                }
                // `constructor(private store: Store)`
                "required_parameter" | "optional_parameter" if in_ctor => {
                    let mut c = n.walk();
                    let property = n
                        .children(&mut c)
                        .any(|k| k.kind() == "accessibility_modifier" || k.kind() == "readonly");
                    if property
                        && let (Some(pat), Some(ty)) = (
                            n.child_by_field_name("pattern"),
                            n.child_by_field_name("type"),
                        )
                    {
                        out.push((
                            cls.clone(),
                            text(pat),
                            Some(FieldSpec::Explicit(clean_ty(text(ty)))),
                        ));
                    }
                }
                _ => {}
            }
        }
        let mut c = n.walk();
        for k in n.children(&mut c) {
            stack.push((k, cls.clone(), next_ctor, next_depth));
        }
    }
    out
}

/// Trace a TypeScript, JavaScript or Python receiver to a written type: `this`/`self`, an annotated or constructed local,
/// an annotated parameter, `new T()` or `T()`, followed by fields, method calls and `await`. Anything else gives up.
fn receiver_dyn(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    if depth > 12 {
        return None;
    }
    let text = |n: Node| n.utf8_text(src).ok().map(str::to_string);
    let then = |inner: Node, step: Step| {
        let (b, mut s) = receiver_dyn(inner, src, depth + 1)?;
        s.push(step);
        Some((b, s))
    };
    let member = |m: Node| {
        let name = m
            .child_by_field_name("property")
            .or_else(|| m.child_by_field_name("attribute"))?;
        text(name)
    };
    match e.kind() {
        "this" => Some((Base::Type("Self".into()), vec![])),
        "identifier" if text(e)? == "self" => Some((Base::Type("Self".into()), vec![])),
        "identifier" => declared_dyn(e, src, depth),
        "member_expression" | "attribute" => {
            then(e.child_by_field_name("object")?, Step::Field(member(e)?))
        }
        "call_expression" | "call" => {
            let f = e.child_by_field_name("function")?;
            match f.kind() {
                "member_expression" | "attribute" => {
                    let obj = f.child_by_field_name("object")?;
                    then(obj, Step::Call(member(f)?)).or_else(|| {
                        // Python `pkg.Store(..)`: a class (or function) reached through an imported module (#411).
                        let module = (f.kind() == "attribute")
                            .then(|| py_module_name(obj, src))
                            .flatten()?;
                        Some((Base::Call(format!("{module}.{}", member(f)?)), vec![]))
                    })
                }
                // `Store(...)` is a constructor when `Store` is a project class, else `make(...)` returns its declared type.
                "identifier" => Some((Base::Call(text(f)?), vec![])),
                _ => None,
            }
        }
        "new_expression" => {
            let c = e
                .child_by_field_name("constructor")
                .filter(|c| c.kind() == "identifier")?;
            Some((Base::Type(text(c)?), vec![]))
        }
        "await_expression" => then(e.named_child(0)?, Step::Try),
        "await" | "parenthesized_expression" | "non_null_expression" => {
            receiver_dyn(e.named_child(0)?, src, depth + 1)
        }
        _ => None,
    }
}

/// Where a TypeScript or Python variable gets its type before `e`: the nearest declaration or assignment in an enclosing
/// block, or an annotated parameter. A rebinding in between, a loop, `with`, `except` or comprehension variable gives up.
fn declared_dyn(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    let name = e.utf8_text(src).ok()?;
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let mut child = e;
    while let Some(p) = child.parent() {
        match p.kind() {
            "block" | "module" | "statement_block" | "program" => {
                let mut c = p.walk();
                let before: Vec<Node> = p
                    .named_children(&mut c)
                    .take_while(|k| k.end_byte() <= child.start_byte())
                    .collect();
                for s in before.iter().rev() {
                    if let Some((ty, value)) = binding(*s, name, src) {
                        return match ty {
                            Some(t) => Some((Base::Type(t), vec![])),
                            None => receiver_dyn(value?, src, depth + 1),
                        };
                    }
                    if rebinds(text(*s), name) {
                        return None;
                    }
                }
            }
            "function_definition"
            | "function_declaration"
            | "function_expression"
            | "function"
            | "method_definition"
            | "arrow_function"
            | "lambda" => {
                let params = p
                    .child_by_field_name("parameters")
                    .or_else(|| p.child_by_field_name("parameter"));
                if params.is_some_and(|x| has_word(text(x), name)) {
                    return param_type(params?, name, src).map(|t| (Base::Type(t), vec![]));
                }
                // Python: a name assigned anywhere in a function is that function's own, never an outer one.
                if p.kind() == "function_definition" && rebinds(text(p), name) {
                    return None;
                }
            }
            // Python comprehensions bind their variable after the expression that uses it.
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let mut c = p.walk();
                if p.named_children(&mut c)
                    .any(|k| k.kind() == "for_in_clause" && has_word(text(k), name))
                {
                    return None;
                }
            }
            "for_statement" | "for_in_statement" | "with_statement" | "except_clause"
            | "catch_clause"
                if has_word(
                    &String::from_utf8_lossy(&src[p.start_byte()..child.start_byte()]),
                    name,
                ) =>
            {
                return None;
            }
            _ => {}
        }
        child = p;
    }
    None
}

/// Trace a Java receiver to a written type: `this`, a local, parameter or field, `new T()` or a cast, followed by fields and
/// method calls. A `var` follows its value; anything else (a lambda parameter, a pattern, an anonymous class) gives up.
fn receiver_java(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    if depth > 12 {
        return None;
    }
    let text = |n: Node| n.utf8_text(src).ok().map(str::to_string);
    let then = |inner: Node, step: Step| {
        let (b, mut s) = receiver_java(inner, src, depth + 1)?;
        s.push(step);
        Some((b, s))
    };
    let me = || (!in_anonymous(e)).then(|| Base::Type("Self".into()));
    match e.kind() {
        "this" => Some((me()?, vec![])),
        "identifier" => declared_java(e, src, depth),
        "field_access" => then(
            e.child_by_field_name("object")?,
            Step::Field(text(e.child_by_field_name("field")?)?),
        ),
        "method_invocation" => {
            let name = text(e.child_by_field_name("name")?)?;
            match e.child_by_field_name("object") {
                Some(o) => then(o, Step::Call(name)),
                None => Some((me()?, vec![Step::Call(name)])),
            }
        }
        "object_creation_expression" if e.child_by_field_name("body").is_none() => {
            let t = text(e.child_by_field_name("type")?)?;
            Some((Base::Type(head_dyn(&t)?), vec![]))
        }
        "cast_expression" => Some((Base::Type(text(e.child_by_field_name("type")?)?), vec![])),
        "parenthesized_expression" => receiver_java(e.named_child(0)?, src, depth + 1),
        _ => None,
    }
}

/// The named Java types around a node, innermost first.
fn enclosing_classes(n: Node, src: &[u8]) -> Vec<String> {
    std::iter::successors(n.parent(), |p| p.parent())
        .filter(|p| {
            matches!(
                p.kind(),
                "class_declaration"
                    | "interface_declaration"
                    | "record_declaration"
                    | "enum_declaration"
            )
        })
        .filter_map(|p| owner_name(&p, src))
        .collect()
}

/// Whether `n` sits in an anonymous class body, where `this` and bare names are no longer the enclosing named class's.
fn in_anonymous(n: Node) -> bool {
    let mut p = n.parent();
    while let Some(x) = p {
        if x.kind() == "class_body"
            && x.parent()
                .is_some_and(|c| matches!(c.kind(), "object_creation_expression" | "enum_constant"))
        {
            return true;
        }
        if matches!(
            x.kind(),
            "class_declaration" | "record_declaration" | "enum_declaration"
        ) {
            return false;
        }
        p = x.parent();
    }
    false
}

/// Where a Java name gets its type before `e`: a local declared in an enclosing block, a for-each variable, a parameter, or
/// a field of the enclosing class. Anything that may rebind it in between gives up.
fn declared_java(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    let name = e.utf8_text(src).ok()?;
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let typed = |t: Node, value: Option<Node>| {
        let ty = text(t).trim();
        if ty == "var" {
            receiver_java(value?, src, depth + 1)
        } else {
            Some((Base::Type(ty.to_string()), vec![]))
        }
    };
    let mut anon = false;
    let mut child = e;
    while let Some(p) = child.parent() {
        match p.kind() {
            "block" | "constructor_body" | "switch_block_statement_group" => {
                let mut c = p.walk();
                let before: Vec<Node> = p
                    .named_children(&mut c)
                    .take_while(|k| k.end_byte() <= child.start_byte())
                    .collect();
                for s in before.iter().rev() {
                    if s.kind() == "local_variable_declaration" {
                        let mut c = s.walk();
                        let d = s.named_children(&mut c).find(|d| {
                            d.kind() == "variable_declarator"
                                && d.child_by_field_name("name").map(text) == Some(name)
                        });
                        if let Some(d) = d {
                            return typed(
                                s.child_by_field_name("type")?,
                                d.child_by_field_name("value"),
                            );
                        }
                    }
                    let t = text(*s);
                    if (t.contains("instanceof") && has_word(t, name)) || assigns(t, name) {
                        return None;
                    }
                }
            }
            "method_declaration" | "constructor_declaration" => {
                if let Some(params) = p.child_by_field_name("parameters") {
                    let mut c = params.walk();
                    let found = params.named_children(&mut c).find(|k| {
                        matches!(k.kind(), "formal_parameter" | "spread_parameter")
                            && k.child_by_field_name("name").map(text) == Some(name)
                    });
                    if let Some(k) = found {
                        return typed(k.child_by_field_name("type")?, None)
                            .filter(|_| k.kind() == "formal_parameter");
                    }
                }
            }
            "lambda_expression"
                if p.child_by_field_name("parameters")
                    .is_some_and(|k| has_word(text(k), name)) =>
            {
                return None;
            }
            "enhanced_for_statement" if p.child_by_field_name("name").map(text) == Some(name) => {
                let in_body = p
                    .child_by_field_name("body")
                    .is_some_and(|b| b.id() == child.id());
                return in_body
                    .then(|| typed(p.child_by_field_name("type")?, None))
                    .flatten();
            }
            "for_statement" | "catch_clause" | "try_with_resources_statement"
                if has_word(
                    &String::from_utf8_lossy(&src[p.start_byte()..child.start_byte()]),
                    name,
                ) =>
            {
                return None;
            }
            "class_body"
                if p.parent().is_some_and(|c| {
                    matches!(c.kind(), "object_creation_expression" | "enum_constant")
                }) =>
            {
                anon = true;
            }
            "class_declaration"
            | "record_declaration"
            | "enum_declaration"
            | "interface_declaration" => {
                return (!anon).then(|| {
                    (
                        Base::Type("Self".into()),
                        vec![Step::Field(name.to_string())],
                    )
                });
            }
            _ => {}
        }
        child = p;
    }
    None
}

/// Python, TypeScript and JavaScript inheritance as (class, super): `class A(B)`, `extends B`, `implements C`.
fn class_supers(root: Node, src: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if let Some(class) = owner_name(&n, src).filter(|_| n.kind() != "impl_item") {
            let mut c = n.walk();
            // Python names its bases by field (an argument list); the others by node kind.
            let kids = n
                .children(&mut c)
                .filter(|k| matches!(k.kind(), "class_heritage" | "extends_type_clause"));
            for k in n
                .child_by_field_name("superclasses")
                .into_iter()
                .chain(kids)
            {
                let mut ids = vec![k];
                while let Some(x) = ids.pop() {
                    match x.kind() {
                        "identifier"
                        | "type_identifier"
                        | "attribute"
                        | "member_expression"
                        | "nested_type_identifier" => {
                            if let Ok(t) = x.utf8_text(src) {
                                out.push((class.clone(), t.to_string()));
                            }
                        }
                        "type_arguments" | "arguments" | "keyword_argument" => {}
                        // `Generic[T]`: the base, not its parameters.
                        "subscript" => ids.extend(x.child_by_field_name("value")),
                        _ => {
                            let mut c = x.walk();
                            ids.extend(x.named_children(&mut c));
                        }
                    }
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out
}

/// Java inheritance as (class, super): what each class or interface extends or implements, generics dropped.
fn java_supers(root: Node, src: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        let decl = matches!(
            n.kind(),
            "class_declaration"
                | "interface_declaration"
                | "record_declaration"
                | "enum_declaration"
        );
        {
            if let Some(class) = decl.then(|| owner_name(&n, src)).flatten() {
                let mut c = n.walk();
                for k in n.children(&mut c).filter(|k| {
                    matches!(
                        k.kind(),
                        "superclass" | "super_interfaces" | "extends_interfaces"
                    )
                }) {
                    let mut ids = vec![k];
                    while let Some(x) = ids.pop() {
                        match x.kind() {
                            "type_identifier" | "scoped_type_identifier" => {
                                if let Ok(t) = x.utf8_text(src) {
                                    out.push((class.clone(), t.to_string()));
                                }
                            }
                            "type_arguments" => {}
                            _ => {
                                let mut c = x.walk();
                                ids.extend(x.named_children(&mut c));
                            }
                        }
                    }
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out
}

/// Whether `t` assigns `name` (`name = v`, `name += v`; not `name == v`).
fn assigns(t: &str, name: &str) -> bool {
    word_at(t, name).into_iter().any(|i| {
        let after = t[i + name.len()..].trim_start();
        (after.starts_with('=') && !after.starts_with("=="))
            || after
                .strip_prefix(['+', '-', '*', '/', '|', '&', '%', '^'])
                .is_some_and(|r| r.starts_with('='))
    })
}

/// Java field specs as (class, field, Option<FieldSpec>): `Repo repo;` in a class body, a record's components, and
/// `this.repo = new Repo()` in constructors / reassignments in methods.
fn java_fields(root: Node, src: &[u8]) -> Vec<(String, String, Option<FieldSpec>)> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("").to_string();
    let mut out = Vec::new();
    let mut stack = vec![(root, String::new(), false)];
    while let Some((n, outer, in_ctor)) = stack.pop() {
        let (cls, next_ctor) = match n.kind() {
            "class_declaration"
            | "record_declaration"
            | "enum_declaration"
            | "interface_declaration" => (owner_name(&n, src).unwrap_or_default(), false),
            "class_body"
                if n.parent().is_some_and(|c| {
                    matches!(c.kind(), "object_creation_expression" | "enum_constant")
                }) =>
            {
                (String::new(), false)
            }
            "constructor_declaration" => (outer.clone(), !outer.is_empty()),
            "method_declaration" => (outer.clone(), false),
            _ => (outer, in_ctor),
        };
        if matches!(n.kind(), "class_declaration" | "record_declaration") && !cls.is_empty() {
            if let Some(body) = n.child_by_field_name("body") {
                let mut c = body.walk();
                for f in body
                    .named_children(&mut c)
                    .filter(|f| f.kind() == "field_declaration")
                {
                    let Some(ty) = f.child_by_field_name("type") else {
                        continue;
                    };
                    let mut k = f.walk();
                    for d in f
                        .named_children(&mut k)
                        .filter(|d| d.kind() == "variable_declarator")
                    {
                        if let Some(name) = d.child_by_field_name("name") {
                            out.push((
                                cls.clone(),
                                text(name),
                                Some(FieldSpec::Explicit(text(ty))),
                            ));
                        }
                    }
                }
            }
            if let Some(params) = n.child_by_field_name("parameters") {
                let mut c = params.walk();
                for p in params
                    .named_children(&mut c)
                    .filter(|p| p.kind() == "formal_parameter")
                {
                    if let (Some(name), Some(ty)) =
                        (p.child_by_field_name("name"), p.child_by_field_name("type"))
                    {
                        out.push((cls.clone(), text(name), Some(FieldSpec::Explicit(text(ty)))));
                    }
                }
            }
        } else if n.kind() == "assignment_expression"
            && !cls.is_empty()
            && let (Some(left), Some(right)) = (
                n.child_by_field_name("left"),
                n.child_by_field_name("right"),
            )
            && left.kind() == "field_access"
            && left
                .child_by_field_name("object")
                .is_some_and(|o| o.kind() == "this")
            && let Some(field) = left.child_by_field_name("field")
        {
            let spec = (!is_null_literal(right)).then(|| {
                let resolved = receiver_java(right, src, 0)
                    .and_then(|(b, s)| Some((swap_self_base(b, Some(&cls))?, s)));
                if next_ctor {
                    FieldSpec::Init(resolved)
                } else {
                    FieldSpec::Reassign(resolved)
                }
            });
            out.push((cls.clone(), text(field), spec));
        }
        let mut c = n.walk();
        for k in n.children(&mut c) {
            stack.push((k, cls.clone(), next_ctor));
        }
    }
    out
}

/// A statement that declares `name` directly: `x = v`, `x: T = v` (Python), `const x: T = v` (TypeScript). Gives the
/// written type, or the value to trace.
fn binding<'a>(s: Node<'a>, name: &str, src: &[u8]) -> Option<(Option<String>, Option<Node<'a>>)> {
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
fn param_type(params: Node, name: &str, src: &[u8]) -> Option<String> {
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
fn rebinds(t: &str, name: &str) -> bool {
    word_at(t, name).into_iter().any(|i| {
        let after = t[i + name.len()..].trim_start();
        let before = t[..i].trim_end();
        (after.starts_with('=') && !after.starts_with("=="))
            || after.starts_with(':')
            || after
                .strip_prefix(['+', '-', '*', '/', '|', '&', '%'])
                .is_some_and(|r| r.starts_with('='))
            || after.starts_with(',')
            || [
                "for", "as", "let", "const", "var", "def", "class", "import", ",",
            ]
            .iter()
            .any(|w| before.ends_with(w))
    })
}

#[cfg(test)]
thread_local! {
    /// Test probe: how many times this thread parsed `.footnoteignore`.
    pub(crate) static IGNORE_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Load `.footnoteignore` rules from `<root>/.footnoteignore` when present.
pub(crate) fn load_footnote_ignore(root: &Path) -> ignore::gitignore::Gitignore {
    #[cfg(test)]
    IGNORE_LOADS.with(|c| c.set(c.get() + 1));
    let mut ig = ignore::gitignore::GitignoreBuilder::new(root);
    let ignore_path = root.join(IGNORE_FILE);
    if ignore_path.is_file() {
        ig.add(ignore_path);
    }
    ig.build()
        .unwrap_or_else(|_| ignore::gitignore::Gitignore::empty())
}

/// A folder the parser never reads (`node_modules`, `target`...).
pub(crate) fn is_skipped_dir(name: &str) -> bool {
    SKIP.contains(&name)
}

/// Whether a repo-relative `/` path lives under a dot/skipped folder or matches `.footnoteignore`.
pub(crate) fn is_ignored_rel(ig: &ignore::gitignore::Gitignore, rel: &str) -> bool {
    let mut dirs: Vec<&str> = rel.split('/').collect();
    dirs.pop();
    dirs.iter().any(|d| d.starts_with('.') || SKIP.contains(d))
        || ig.matched_path_or_any_parents(rel, false).is_ignore()
}

/// The project's files, relative with `/`: what git tracks or would track (so `.gitignore` is honoured), or, outside a git
/// repository or without git, ripgrep's parallel `ignore` walker honoring `.gitignore`, dot-folder / `SKIP` pruning,
/// symlink rejection, and deterministic sorted output (#355). Git runs hardened (`footnote_core::git_command`): the
/// repository's own `core.fsmonitor` never starts a program.
pub(crate) fn candidates(root: &Path) -> Vec<String> {
    let mut files = listed(root);
    // The same folder rules in and outside git: git lists untracked dot folders like `.claude/worktrees` (copies of the
    // project), and `.footnoteignore` (gitignore syntax) lets a project keep scripts or skills off its code map.
    let ig = load_footnote_ignore(root);
    files.retain(|f| !is_ignored_rel(&ig, f));
    files
}

/// A project's own list of paths to leave off the code map, in `.gitignore` syntax.
pub const IGNORE_FILE: &str = ".footnoteignore";

fn safe_repo_file_meta(
    root: &Path,
    rel: &str,
    clean_dirs: &mut HashSet<String>,
    bad_dirs: &mut HashSet<String>,
) -> Option<(String, std::fs::Metadata)> {
    let norm = crate::read::normalize_rel_path(rel).ok()?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut cur = root.to_path_buf();
    let mut prefix = String::new();
    for &dir in &parts[..parts.len() - 1] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(dir);
        cur.push(dir);
        if bad_dirs.contains(&prefix) {
            return None;
        }
        if clean_dirs.contains(&prefix) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            return None;
        };
        if meta.file_type().is_symlink() || footnote_core::is_link(&cur) || !meta.is_dir() {
            bad_dirs.insert(prefix);
            return None;
        }
        clean_dirs.insert(prefix.clone());
    }
    cur.push(parts[parts.len() - 1]);
    let meta = std::fs::symlink_metadata(&cur).ok()?;
    if meta.file_type().is_symlink() || footnote_core::is_link(&cur) || !meta.is_file() {
        return None;
    }
    Some((norm, meta))
}

fn safe_read_repo_bytes(
    root: &Path,
    canon_root: Option<&Path>,
    rel: &str,
    max_bytes: u64,
    clean_dirs: &mut HashSet<String>,
    bad_dirs: &mut HashSet<String>,
) -> Option<Vec<u8>> {
    safe_read_repo_file(root, canon_root, rel, max_bytes, clean_dirs, bad_dirs).map(|(b, _)| b)
}

/// `safe_read_repo_bytes` with the file's metadata, taken before the read (a later change shows as a newer stamp).
fn safe_read_repo_file(
    root: &Path,
    canon_root: Option<&Path>,
    rel: &str,
    max_bytes: u64,
    clean_dirs: &mut HashSet<String>,
    bad_dirs: &mut HashSet<String>,
) -> Option<(Vec<u8>, std::fs::Metadata)> {
    use std::io::Read as _;
    let (norm, meta) = safe_repo_file_meta(root, rel, clean_dirs, bad_dirs)?;
    if meta.len() > max_bytes {
        return None;
    }
    let canon_root = canon_root?;
    let path = root.join(&norm);
    let canon_file = std::fs::canonicalize(&path).ok()?;
    if !canon_file.starts_with(canon_root) {
        return None;
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    std::fs::File::open(&path)
        .ok()?
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 <= max_bytes).then_some((buf, meta))
}

fn listed(root: &Path) -> Vec<String> {
    let git = footnote_core::git_command(root).and_then(|mut cmd| {
        cmd.args(["ls-files", "-co", "--exclude-standard", "-z"])
            .stderr(std::process::Stdio::null())
            .output()
    });
    if let Some(out) = git
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty())
    {
        let mut clean_dirs = HashSet::new();
        let mut bad_dirs = HashSet::new();
        return out
            .stdout
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .filter_map(|p| {
                let rel = String::from_utf8_lossy(p);
                safe_repo_file_meta(root, &rel, &mut clean_dirs, &mut bad_dirs)
                    .map(|(norm, _)| norm)
            })
            .collect();
    }
    walk_candidates(root)
}

/// The paths of `rels` (relative, `/`) that a build would list: inside git, what `git ls-files -co --exclude-standard` keeps
/// (`.gitignore` at every level, `.git/info/exclude`); outside git, the `.ignore` and `.gitignore` files the build's walker reads.
pub(crate) fn keep_listed(root: &Path, rels: Vec<String>) -> Vec<String> {
    if rels.is_empty() {
        return rels;
    }
    let mut kept: HashSet<String> = HashSet::new();
    for chunk in rels.chunks(200) {
        let git = footnote_core::git_command(root).and_then(|mut cmd| {
            cmd.args(["ls-files", "-co", "--exclude-standard", "-z", "--"])
                .args(chunk)
                .stderr(std::process::Stdio::null())
                .output()
        });
        match git.ok().filter(|o| o.status.success()) {
            Some(out) => kept.extend(
                out.stdout
                    .split(|&b| b == 0)
                    .filter(|p| !p.is_empty())
                    .map(|p| String::from_utf8_lossy(p).replace('\\', "/")),
            ),
            None => {
                let mut cache = HashMap::new();
                return rels
                    .into_iter()
                    .filter(|r| !gitignored_outside_git(root, r, &mut cache))
                    .collect();
            }
        }
    }
    rels.into_iter().filter(|r| kept.contains(r)).collect()
}

/// Outside git: whether the build's walker (`walk_candidates`) would leave the file out by an ignore file: `.ignore` or
/// `.gitignore` in any folder from the filesystem root down to the file's, as ripgrep's walker reads them (#420). Per kind the
/// deepest matching rule wins, and an `.ignore` rule beats any `.gitignore` one.
fn gitignored_outside_git(
    root: &Path,
    rel: &str,
    cache: &mut HashMap<(std::path::PathBuf, &'static str), Option<ignore::gitignore::Gitignore>>,
) -> bool {
    let file = root.join(rel);
    let Some(folder) = file.parent() else {
        return false;
    };
    let mut levels: Vec<&Path> = folder.ancestors().collect();
    levels.reverse();
    let (mut by_ignore, mut by_gitignore) = (None, None);
    for dir in levels {
        let Ok(below) = file.strip_prefix(dir) else {
            continue;
        };
        for (name, verdict) in [
            (".ignore", &mut by_ignore),
            (".gitignore", &mut by_gitignore),
        ] {
            let matcher = cache.entry((dir.to_path_buf(), name)).or_insert_with(|| {
                let path = dir.join(name);
                if !path.is_file() {
                    return None;
                }
                let mut b = ignore::gitignore::GitignoreBuilder::new(dir);
                b.add(path);
                b.build().ok()
            });
            if let Some(ig) = matcher {
                let m = ig.matched_path_or_any_parents(below, false);
                if m.is_ignore() {
                    *verdict = Some(true);
                } else if m.is_whitelist() {
                    *verdict = Some(false);
                }
            }
        }
    }
    by_ignore.or(by_gitignore).unwrap_or(false)
}

/// Parallel `.gitignore`-aware file walker backed by ripgrep's `ignore` crate (#355).
/// Never follows symlinks/reparse points and returns deterministically sorted relative paths.
pub(crate) fn walk_candidates(root: &Path) -> Vec<String> {
    use ignore::WalkState;
    use std::sync::Mutex;

    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if footnote_core::is_link(e.path()) {
                return false;
            }
            let is_dir = e.file_type().is_some_and(|ft| ft.is_dir());
            if !is_dir {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            // Dot folders too: build copies like `.next-qloop-heavy` held most of a 43 MB copy of a Next.js repo (#246).
            !(name.starts_with('.') || SKIP.contains(&name.as_ref()))
        });

    struct Batch<'a> {
        out: &'a Mutex<Vec<String>>,
        local: Vec<String>,
    }
    impl Drop for Batch<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty()
                && let Ok(mut guard) = self.out.lock()
            {
                guard.append(&mut self.local);
            }
        }
    }

    let found: Mutex<Vec<String>> = Mutex::new(Vec::new());
    builder.build_parallel().run(|| {
        let mut batch = Batch {
            out: &found,
            local: Vec::with_capacity(64),
        };
        Box::new(move |entry| {
            if let Ok(e) = entry
                && e.file_type().is_some_and(|ft| ft.is_file())
                && !footnote_core::is_link(e.path())
            {
                let rel = e
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(e.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                batch.local.push(rel);
                if batch.local.len() >= 128
                    && let Ok(mut guard) = batch.out.lock()
                {
                    guard.append(&mut batch.local);
                }
            }
            WalkState::Continue
        })
    });
    let mut out = found.into_inner().unwrap_or_default();
    out.sort();
    out
}

/// The project path a relative import points at, without extension: `relative("src/a/b.ts", "../c.js")` is `src/c`.
fn relative(from: &str, module: &str) -> Option<String> {
    let joined = normalize_repo_path(dir_of(from), module)?;
    Some(strip_js_ext(&joined).to_string())
}

/// The JS/TS extensions, in the order an extensionless import is tried (TypeScript first, as the compiler does).
pub(crate) const JS_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];

/// A relative JS/TS import resolved to a repo file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsImportTarget {
    /// The repo file the specifier names.
    pub file: String,
    /// True when the specifier itself ends in a JS/TS extension (`./a.js`, `./a.ts`), false for `./a` or `./a/`.
    pub wrote_ext: bool,
}

/// Resolve the relative specifier `spec` of `importer` to the first repo file `is_file` accepts, trying the specifier as
/// written, then (when it wrote an extension) the same stem with any JS/TS extension (`./a.js` names `a.ts`, as in Node16
/// TypeScript), else `<spec>.<ext>` and `<spec>/index.<ext>`. Bare specifiers (packages, aliases) are not resolved.
pub(crate) fn resolve_relative_js_import(
    importer: &str,
    spec: &str,
    is_file: impl Fn(&str) -> bool,
) -> Option<JsImportTarget> {
    if !spec.starts_with('.') {
        return None;
    }
    let base = normalize_repo_path(dir_of(importer), spec)?;
    let stem = strip_js_ext(&base);
    let wrote_ext = stem.len() != base.len();
    let hit = |file: String| Some(JsImportTarget { file, wrote_ext });
    if !base.is_empty() && is_file(&base) {
        return hit(base);
    }
    for ext in JS_EXTENSIONS {
        if !stem.is_empty() {
            let direct = format!("{stem}.{ext}");
            if is_file(&direct) {
                return hit(direct);
            }
        }
        if !wrote_ext {
            let index = if base.is_empty() {
                format!("index.{ext}")
            } else {
                format!("{base}/index.{ext}")
            };
            if is_file(&index) {
                return hit(index);
            }
        }
    }
    None
}
const MAX_TSCONFIG_BYTES: usize = 256 * 1024;
const MAX_TSCONFIG_EXTENDS_DEPTH: usize = 8;

/// `path` without its JS/TS extension (one of `JS_EXTENSIONS`), else `path` unchanged: `src/a.d.ts` is `src/a.d`.
#[must_use]
pub(crate) fn strip_js_ext(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if JS_EXTENSIONS.contains(&ext) => stem,
        _ => path,
    }
}

pub(crate) fn dir_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

/// `rel` joined onto `base_dir` with `.`/`..` folded, as a repo-relative path; `None` for an absolute or drive-letter path or
/// one that climbs out of the repo.
pub(crate) fn normalize_repo_path(base_dir: &str, rel: &str) -> Option<String> {
    let rel = rel.trim().replace('\\', "/");
    if rel.starts_with('/') {
        return None;
    }
    let b = rel.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return None;
    }
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// Strip `//` line comments, `/* */` block comments, and trailing commas outside JSON strings.
fn strip_jsonc(input: &str) -> String {
    let input = input.trim_start_matches('\u{feff}');
    let mut no_comments = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
        } else if ch == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\n' {
                            no_comments.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => no_comments.push(ch),
            }
        } else {
            no_comments.push(ch);
        }
    }

    let mut out = String::with_capacity(no_comments.len());
    in_string = false;
    escaped = false;
    for (idx, ch) in no_comments.char_indices() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if ch == ',' {
            let next_non_ws = no_comments[idx + ch.len_utf8()..]
                .chars()
                .find(|c| !c.is_whitespace());
            if !matches!(next_non_ws, Some('}' | ']')) {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
struct PathRule {
    prefix: String,
    suffix: String,
    wildcard: bool,
    paths_base: String,
    targets: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct TsConfig {
    base_url: Option<String>,
    paths: Vec<PathRule>,
}

#[derive(Default)]
struct TsConfigMap {
    by_dir: HashMap<String, TsConfig>,
}

fn load_tsconfigs(root: &Path, all: &[String]) -> TsConfigMap {
    let mut files_by_dir: HashMap<String, &str> = HashMap::new();
    for rel in all {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        if name == "tsconfig.json" {
            files_by_dir.insert(dir_of(rel).to_string(), rel.as_str());
        } else if name == "jsconfig.json" {
            files_by_dir
                .entry(dir_of(rel).to_string())
                .or_insert(rel.as_str());
        }
    }
    let mut by_dir = HashMap::new();
    for (dir, rel) in files_by_dir {
        let mut visited = HashSet::new();
        if let Some(cfg) = parse_tsconfig_file(root, rel, 0, &mut visited)
            && (cfg.base_url.is_some() || !cfg.paths.is_empty())
        {
            by_dir.insert(dir, cfg);
        }
    }
    TsConfigMap { by_dir }
}

fn resolve_extends_path(root: &Path, from_dir: &str, ext: &str) -> Option<String> {
    if !ext.starts_with('.') {
        return None;
    }
    let norm = normalize_repo_path(from_dir, ext)?;
    [norm.clone(), format!("{norm}.json")]
        .into_iter()
        .find(|cand| crate::read::safe_read_source(root, cand).is_ok())
}

fn parse_tsconfig_file(
    root: &Path,
    rel: &str,
    depth: usize,
    visited: &mut HashSet<String>,
) -> Option<TsConfig> {
    if depth >= MAX_TSCONFIG_EXTENDS_DEPTH || !visited.insert(rel.to_string()) {
        return None;
    }
    let guarded = crate::read::safe_read_source(root, rel).ok()?;
    if guarded.bytes > MAX_TSCONFIG_BYTES {
        return None;
    }
    let cleaned = strip_jsonc(&guarded.text);
    let val: serde_json::Value = serde_json::from_str(&cleaned).ok()?;
    let obj = val.as_object()?;
    let cfg_dir = dir_of(rel);

    let mut cfg = TsConfig::default();
    if let Some(ext) = obj.get("extends") {
        let parents: Vec<&str> = match ext {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(arr) => arr.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        for p in parents {
            if let Some(parent_rel) = resolve_extends_path(root, cfg_dir, p)
                && let Some(parent_cfg) = parse_tsconfig_file(root, &parent_rel, depth + 1, visited)
            {
                if parent_cfg.base_url.is_some() {
                    cfg.base_url = parent_cfg.base_url;
                }
                if !parent_cfg.paths.is_empty() {
                    cfg.paths = parent_cfg.paths;
                }
            }
        }
    }

    if let Some(opts) = obj.get("compilerOptions").and_then(|v| v.as_object()) {
        let mut local_base = None;
        if let Some(b) = opts.get("baseUrl").and_then(|v| v.as_str())
            && let Some(norm) = normalize_repo_path(cfg_dir, b)
        {
            local_base = Some(norm.clone());
            cfg.base_url = Some(norm);
        }
        if let Some(paths_obj) = opts.get("paths").and_then(|v| v.as_object()) {
            let paths_base = local_base.unwrap_or_else(|| cfg_dir.to_string());
            let mut rules = Vec::new();
            for (pattern, targets_val) in paths_obj {
                let Some(arr) = targets_val.as_array() else {
                    continue;
                };
                let targets: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().replace('\\', "/"))
                    .filter(|s| !s.is_empty())
                    .collect();
                if targets.is_empty() {
                    continue;
                }
                let pat = pattern.trim().replace('\\', "/");
                if let Some((pre, suf)) = pat.split_once('*') {
                    // Only single-wildcard TS patterns are valid in tsconfig.json.
                    if suf.contains('*') {
                        continue;
                    }
                    rules.push(PathRule {
                        prefix: pre.to_string(),
                        suffix: suf.to_string(),
                        wildcard: true,
                        paths_base: paths_base.clone(),
                        targets,
                    });
                } else {
                    rules.push(PathRule {
                        prefix: pat,
                        suffix: String::new(),
                        wildcard: false,
                        paths_base: paths_base.clone(),
                        targets,
                    });
                }
            }
            rules.sort_by(|a, b| {
                a.wildcard
                    .cmp(&b.wildcard)
                    .then(b.prefix.len().cmp(&a.prefix.len()))
                    .then(b.suffix.len().cmp(&a.suffix.len()))
                    .then(a.prefix.cmp(&b.prefix))
                    .then(a.suffix.cmp(&b.suffix))
            });
            cfg.paths = rules;
        }
    }
    Some(cfg)
}

fn match_js_stem(cand: String, js_stems: &HashSet<String>) -> Option<String> {
    let stripped = strip_js_ext(&cand).to_string();
    if js_stems.contains(&stripped) {
        return Some(stripped);
    }
    let idx = if stripped.is_empty() {
        "index".to_string()
    } else {
        format!("{stripped}/index")
    };
    js_stems.contains(&idx).then_some(idx)
}

fn resolve_js_alias(
    configs: &TsConfigMap,
    from_file: &str,
    module: &str,
    js_stems: &HashSet<String>,
) -> Option<String> {
    if module.is_empty() || module.starts_with('.') || configs.by_dir.is_empty() {
        return None;
    }
    let module = module.trim().replace('\\', "/");
    let start_dir = dir_of(from_file);
    let mut cur: Option<&str> = Some(start_dir);
    let cfg = loop {
        let d = cur?;
        if let Some(c) = configs.by_dir.get(d) {
            break c;
        }
        cur = if d.is_empty() { None } else { Some(dir_of(d)) };
    };

    for rule in &cfg.paths {
        let matched = if !rule.wildcard {
            if module == rule.prefix || strip_js_ext(&module) == rule.prefix {
                ""
            } else {
                continue;
            }
        } else if module.len() >= rule.prefix.len() + rule.suffix.len()
            && module.starts_with(&rule.prefix)
            && module.ends_with(&rule.suffix)
        {
            &module[rule.prefix.len()..module.len() - rule.suffix.len()]
        } else {
            continue;
        };
        for target in &rule.targets {
            let expanded = if rule.wildcard {
                if let Some((t_pre, t_suf)) = target.split_once('*') {
                    format!("{t_pre}{matched}{t_suf}")
                } else {
                    target.clone()
                }
            } else {
                target.clone()
            };
            if let Some(norm) = normalize_repo_path(&rule.paths_base, &expanded)
                && let Some(hit) = match_js_stem(norm, js_stems)
            {
                return Some(hit);
            }
        }
    }

    if let Some(base) = &cfg.base_url
        && let Some(norm) = normalize_repo_path(base, &module)
        && let Some(hit) = match_js_stem(norm, js_stems)
    {
        return Some(hit);
    }
    None
}

fn first(m: &str) -> &str {
    m.split(['/', '.', ':'])
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

/// The qualifier of a call (the object in `obj.f()`, the path in `a::f()`, as its last plain name) and whether the call is on
/// a value (`.`) rather than through a path.
fn qualifier(call: &Node, name: &Node, src: &[u8]) -> (String, bool) {
    // Java keeps the receiver of `obj.method()` in the `object` field.
    if let Some(o) = call.child_by_field_name("object") {
        return (o.utf8_text(src).map_or(String::new(), last_word), true);
    }
    let Some(f) = call
        .child_by_field_name("function")
        .or_else(|| call.named_child(0))
    else {
        return (String::new(), false);
    };
    let text = f.utf8_text(src).unwrap_or("");
    let name = name.utf8_text(src).unwrap_or("");
    let Some(rest) = text.strip_suffix(name).filter(|r| !r.is_empty()) else {
        return (String::new(), false);
    };
    let member = rest.ends_with('.') || rest.ends_with("?.") || rest.ends_with("->");
    // A computed receiver (`new Hono().get()`, `f()?.g()`, `a[0].f()`) has no name to resolve through.
    if member && rest.contains([')', ']']) {
        return (String::new(), true);
    }
    (
        last_word(rest.trim_end_matches(['.', ':', '?', '!', '-', '>'])),
        member,
    )
}
fn last_word(s: &str) -> String {
    s.rsplit(['.', ':', '(', ')', ' '])
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_string()
}

/// The `export ... from 'module'` statement `n` is, if it hands names on: `{ a, b as c }` by name, `*` as a star. `export * as
/// ns from` binds a namespace, which no call here resolves through, so it is left out.
fn reexport_of(n: Node, src: &[u8]) -> Option<ReExport> {
    let unquote = |x: Node| {
        x.utf8_text(src)
            .ok()
            .map(|t| t.trim_matches(['"', '\'']).to_string())
    };
    let module = unquote(n.child_by_field_name("source")?)?;
    let mut cur = n.walk();
    let children: Vec<Node> = n.children(&mut cur).collect();
    if children.iter().any(|c| c.kind() == "namespace_export") {
        return None;
    }
    let Some(clause) = children.iter().find(|c| c.kind() == "export_clause") else {
        return Some(ReExport {
            module,
            names: None,
        });
    };
    let mut cur = clause.walk();
    let names = clause
        .named_children(&mut cur)
        .filter(|s| s.kind() == "export_specifier")
        .filter_map(|s| {
            let original = unquote(s.child_by_field_name("name")?)?;
            let exported = s
                .child_by_field_name("alias")
                .and_then(unquote)
                .unwrap_or_else(|| original.clone());
            Some((exported, original))
        })
        .collect();
    Some(ReExport {
        module,
        names: Some(names),
    })
}

/// The names a Python `import a.b`, `import a as p`, `from m import x as y` or `from m import *` statement binds (#411).
fn python_imports(n: Node, src: &[u8]) -> Vec<PyImport> {
    let text = |x: Node| {
        x.utf8_text(src)
            .unwrap_or("")
            .split_whitespace()
            .collect::<String>()
    };
    let mut module_level = true;
    let mut p = n.parent();
    while let Some(x) = p {
        if matches!(
            x.kind(),
            "function_definition" | "class_definition" | "lambda"
        ) {
            module_level = false;
            break;
        }
        p = x.parent();
    }
    let item = |x: Node| -> Option<(String, String)> {
        // (name in the module, name bound here)
        match x.kind() {
            "dotted_name" => Some((text(x), text(x))),
            "aliased_import" => Some((
                text(x.child_by_field_name("name")?),
                text(x.child_by_field_name("alias")?),
            )),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let mut cur = n.walk();
    match n.kind() {
        "import_statement" => {
            for x in n.children_by_field_name("name", &mut cur) {
                let Some((module, bound)) = item(x) else {
                    continue;
                };
                // `import a.b` binds `a`; `import a.b as p` binds `p` to `a.b`.
                let (bound, module) = if x.kind() == "dotted_name" {
                    let head = module.split('.').next().unwrap_or("").to_string();
                    (head.clone(), head)
                } else {
                    (bound, module)
                };
                out.push(PyImport {
                    bound,
                    module,
                    name: None,
                    star: false,
                    module_level,
                });
            }
        }
        "import_from_statement" => {
            let Some(module) = n.child_by_field_name("module_name").map(text) else {
                return out;
            };
            let mut c = n.walk();
            if n.children(&mut c).any(|k| k.kind() == "wildcard_import") {
                out.push(PyImport {
                    bound: String::new(),
                    module: module.clone(),
                    name: None,
                    star: true,
                    module_level,
                });
            }
            for x in n.children_by_field_name("name", &mut cur) {
                if let Some((name, bound)) = item(x) {
                    out.push(PyImport {
                        bound,
                        module: module.clone(),
                        name: Some(name),
                        star: false,
                        module_level,
                    });
                }
            }
        }
        _ => {}
    }
    out
}

/// A Python file's `__all__`: absent, a list of names we can read, or built some other way (then nothing is known).
#[derive(Clone, Default, Serialize, Deserialize)]
enum PyAll {
    #[default]
    Absent,
    Unknown,
    Names(HashSet<String>),
}

fn python_all(root: Node, src: &[u8]) -> PyAll {
    let text = |x: Node| x.utf8_text(src).unwrap_or("");
    let mut out = PyAll::Absent;
    let mut cur = root.walk();
    for s in root.named_children(&mut cur) {
        if s.kind() != "expression_statement" {
            continue;
        }
        let Some(a) = s.named_child(0) else { continue };
        match a.kind() {
            "assignment" | "augmented_assignment" => {
                if a.child_by_field_name("left").map(text) != Some("__all__") {
                    continue;
                }
                let names: Option<Vec<String>> = a
                    .child_by_field_name("right")
                    .filter(|r| matches!(r.kind(), "list" | "tuple"))
                    .and_then(|r| {
                        let mut c = r.walk();
                        r.named_children(&mut c)
                            .map(|e| {
                                (e.kind() == "string")
                                    .then(|| text(e).trim_matches(['"', '\'']).to_string())
                            })
                            .collect()
                    });
                out = match (names, out) {
                    (Some(n), PyAll::Absent) => PyAll::Names(n.into_iter().collect()),
                    (Some(n), PyAll::Names(mut set)) if a.kind() == "augmented_assignment" => {
                        set.extend(n);
                        PyAll::Names(set)
                    }
                    (Some(n), _) if a.kind() == "assignment" => {
                        PyAll::Names(n.into_iter().collect())
                    }
                    _ => PyAll::Unknown,
                };
            }
            // `__all__.extend(..)`, `__all__ += other.__all__` are built at run time.
            "call" if text(a).starts_with("__all__.") => out = PyAll::Unknown,
            _ => {}
        }
    }
    out
}

/// The plain name a Python call goes through (`flask` in `flask.Flask()`), unless the function around the call binds that
/// name itself (a parameter, an assignment, a loop variable), in which case it is a value and not an imported module.
fn py_module_name(obj: Node, src: &[u8]) -> Option<String> {
    if obj.kind() != "identifier" {
        return None;
    }
    let name = obj.utf8_text(src).ok()?;
    if matches!(name, "self" | "cls") {
        return None;
    }
    let mut p = obj.parent();
    while let Some(x) = p {
        if matches!(x.kind(), "function_definition" | "lambda") {
            let text = x.utf8_text(src).ok()?;
            if rebinds(text, name)
                || x.child_by_field_name("parameters")
                    .is_some_and(|ps| ps.utf8_text(src).is_ok_and(|t| has_word(t, name)))
            {
                return None;
            }
        }
        p = x.parent();
    }
    Some(name.to_string())
}

/// Names an import statement binds, each with the module it comes from.
fn bindings(l: Lang, text: &str) -> Vec<(String, String)> {
    let text = text.trim().trim_end_matches(';');
    match l {
        Lang::Rust => rust_use(text),
        Lang::Ts | Lang::Tsx | Lang::Js => {
            let Some(q) = text.find(['"', '\'']) else {
                return vec![];
            };
            let module = text[q + 1..].trim_end_matches(['"', '\'']).to_string();
            let clause = text[..q]
                .trim()
                .trim_start_matches("import")
                .trim_start_matches("type")
                .trim()
                .trim_end_matches("from")
                .trim();
            clause
                .replace(['{', '}'], ",")
                .split(',')
                .filter_map(|p| {
                    let p = p.trim();
                    let bound = p
                        .rsplit(" as ")
                        .next()?
                        .trim()
                        .trim_start_matches("* ")
                        .trim();
                    (!bound.is_empty() && bound != "*").then(|| (bound.to_string(), module.clone()))
                })
                .collect()
        }
        Lang::Python => {
            if let Some(rest) = text.strip_prefix("from ") {
                let Some((module, names)) = rest.split_once(" import ") else {
                    return vec![];
                };
                names
                    .trim_matches(['(', ')', ' '])
                    .split(',')
                    .filter_map(|n| {
                        let n = n.trim();
                        let bound = n.rsplit(" as ").next()?.trim();
                        (!bound.is_empty() && bound != "*")
                            .then(|| (bound.to_string(), module.trim().to_string()))
                    })
                    .collect()
            } else {
                text.trim_start_matches("import ")
                    .split(',')
                    .filter_map(|n| {
                        let n = n.trim();
                        let (module, bound) =
                            n.split_once(" as ").map_or((n, first(n)), |(m, b)| (m, b));
                        (!module.is_empty())
                            .then(|| (bound.trim().to_string(), module.trim().to_string()))
                    })
                    .collect()
            }
        }
        Lang::Java => {
            let path = text
                .trim_start_matches("import")
                .trim()
                .trim_start_matches("static ")
                .trim();
            let bound = path.rsplit('.').next().unwrap_or(path);
            if bound == "*" {
                vec![]
            } else {
                vec![(bound.to_string(), path.to_string())]
            }
        }
        Lang::Go => {
            let Some(q) = text.find('"') else {
                return vec![];
            };
            let module = text[q + 1..].trim_end_matches('"').to_string();
            let alias = text[..q].trim();
            let bound = if alias.is_empty() {
                module.rsplit('/').next().unwrap_or(&module).to_string()
            } else {
                alias.to_string()
            };
            vec![(bound, module)]
        }
        Lang::Cobol => vec![],
        // `#include "a/b.h"`: bound by its path as written, so a lookup by function name never meets it.
        Lang::C => {
            let path = c::include_path(text);
            if path.is_empty() {
                vec![]
            } else {
                vec![(path.to_string(), path.to_string())]
            }
        }
    }
}

/// `a::b::{c, d as e, f::g}` -> (c, a::b), (e, a::b), (g, a::b::f); `a::b` -> (b, a).
fn rust_use(text: &str) -> Vec<(String, String)> {
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((base, rest)) = text.split_once("::{") {
        return rest
            .trim_end_matches('}')
            .split(',')
            .flat_map(|item| {
                let item = item.trim();
                if item.is_empty() || item == "self" || item.contains('{') {
                    return vec![];
                }
                rust_use(&format!("{base}::{item}"))
            })
            .collect();
    }
    let (path, alias) = text
        .split_once(" as ")
        .map_or((text.as_str(), None), |(p, a)| (p, Some(a.trim())));
    let Some((module, name)) = path.rsplit_once("::") else {
        return vec![];
    };
    if name == "*" {
        return vec![];
    }
    vec![(alias.unwrap_or(name).to_string(), module.to_string())]
}

/// The outside package a module belongs to, as its manager names it.
fn package_of(l: Lang, module: &str) -> String {
    match l {
        Lang::Ts | Lang::Tsx | Lang::Js if module.starts_with('@') => {
            module.splitn(3, '/').take(2).collect::<Vec<_>>().join("/")
        }
        Lang::Go if module.contains('.') => {
            module.splitn(4, '/').take(3).collect::<Vec<_>>().join("/")
        }
        Lang::Java => module.splitn(3, '.').take(2).collect::<Vec<_>>().join("."),
        _ => first(module).replace('-', "_"),
    }
    .replace(' ', "_")
}

const RUST_STD: &[&str] = &[
    "crate",
    "self",
    "super",
    "std",
    "core",
    "alloc",
    "proc_macro",
    "test",
];

const PY_STDLIB: &str = "abc argparse array ast asyncio atexit base64 binascii bisect builtins bz2 calendar cmath cmd code codecs collections colorsys concurrent configparser contextlib contextvars copy csv ctypes curses dataclasses datetime dbm decimal difflib dis doctest email encodings enum errno faulthandler fcntl filecmp fileinput fnmatch fractions ftplib functools gc getopt getpass gettext glob graphlib grp gzip hashlib heapq hmac html http imaplib importlib inspect io ipaddress itertools json keyword linecache locale logging lzma mailbox marshal math mimetypes mmap msvcrt multiprocessing netrc numbers operator optparse os pathlib pdb pickle pkgutil platform plistlib poplib posixpath pprint profile pstats pty pwd queue random re readline reprlib resource runpy sched secrets select selectors shelve shlex shutil signal site smtplib socket socketserver sqlite3 ssl stat statistics string struct subprocess sys sysconfig syslog tarfile tempfile termios textwrap threading time timeit tkinter token tokenize tomllib trace traceback tracemalloc tty turtle types typing unicodedata unittest urllib uuid venv warnings wave weakref webbrowser winreg wsgiref xml xmlrpc zipapp zipfile zipimport zlib zoneinfo __future__";
const NODE_BUILTINS: &str = "assert async_hooks buffer child_process cluster console constants crypto dgram diagnostics_channel dns domain events fs http http2 https inspector module net os path perf_hooks process punycode querystring readline repl stream string_decoder sys timers tls trace_events tty url util v8 vm wasi worker_threads zlib";

/// The Python distribution that provides an import name, for the names that differ (the rest are
/// the module name, lowercased with `_` and `.` normalized to `-`).
pub fn pypi_name(module: &str) -> String {
    const KNOWN: &[(&str, &str)] = &[
        ("yaml", "pyyaml"),
        ("PIL", "pillow"),
        ("cv2", "opencv-python"),
        ("sklearn", "scikit-learn"),
        ("skimage", "scikit-image"),
        ("bs4", "beautifulsoup4"),
        ("dotenv", "python-dotenv"),
        ("dateutil", "python-dateutil"),
        ("jwt", "pyjwt"),
        ("git", "gitpython"),
        ("attr", "attrs"),
        ("serial", "pyserial"),
        ("OpenSSL", "pyopenssl"),
        ("Crypto", "pycryptodome"),
        ("docx", "python-docx"),
        ("magic", "python-magic"),
    ];
    KNOWN.iter().find(|k| k.0 == module).map_or_else(
        || module.to_lowercase().replace(['_', '.'], "-"),
        |k| k.1.into(),
    )
}

/// Combined Rust query for single-file import detection (`use` and `extern crate`).
const RUST_SOURCE_IMPORTS: &str =
    "(use_declaration argument: (_) @imp) (extern_crate_declaration name: (identifier) @ec)";
/// Static JS `import` / `export ... from` query for single-file import detection.
const JS_STATIC_SOURCE_IMPORTS: &str =
    "(import_statement source: (string) @s) (export_statement source: (string) @s)";
/// Static TS/TSX `import` / `export ... from` / `import x = require(...)` query for single-file import detection.
const TS_STATIC_SOURCE_IMPORTS: &str = concat!(
    "(import_statement source: (string) @s) ",
    "(export_statement source: (string) @s) ",
    "(import_require_clause source: (string) @s)",
);
/// Dynamic JS/TS/TSX `require('...')` and `import('...')` query (run only when prefilter finds hints).
const JS_DYNAMIC_SOURCE_IMPORTS: &str = concat!(
    "(call_expression function: (identifier) @f arguments: (arguments) @a) ",
    "(call_expression function: (import) arguments: (arguments) @a)",
);
/// Go `import_spec` path string capture (skips inline comments).
const GO_SOURCE_IMPORTS: &str = "(import_spec path: (_) @s)";

/// Unquote a single matching literal quote pair (`"..."`, `'...'`, or `` `...` ``).
fn unquote_literal(raw: &str) -> Option<&str> {
    let s = raw.trim();
    let first = s.as_bytes().first().copied()?;
    if matches!(first, b'"' | b'\'' | b'`')
        && s.len() >= 2
        && s.as_bytes().last().copied() == Some(first)
    {
        Some(&s[1..s.len() - 1])
    } else {
        None
    }
}

/// Strip an optional Rust raw identifier prefix (`r#foo` -> `foo`).
fn strip_rust_raw(ident: &str) -> &str {
    ident.strip_prefix("r#").unwrap_or(ident)
}

/// Top-level crate roots of a Rust `use` AST node (natively skipping comments and stripping `r#`).
fn collect_rust_use_roots(node: Node<'_>, src: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "use_list" => {
            let mut cur = node.walk();
            for child in node.named_children(&mut cur) {
                collect_rust_use_roots(child, src, out);
            }
        }
        "scoped_use_list" => {
            if let Some(path) = node.child_by_field_name("path") {
                collect_rust_use_roots(path, src, out);
            } else if let Some(list) = node.child_by_field_name("list") {
                collect_rust_use_roots(list, src, out);
            }
        }
        "scoped_identifier" => {
            if let Some(target) = node
                .child_by_field_name("path")
                .or_else(|| node.child_by_field_name("name"))
            {
                collect_rust_use_roots(target, src, out);
            }
        }
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                collect_rust_use_roots(path, src, out);
            }
        }
        "use_wildcard" => {
            if let Some(first) = node.named_child(0) {
                collect_rust_use_roots(first, src, out);
            }
        }
        "identifier" | "crate" | "self" | "super" => {
            if let Ok(raw) = node.utf8_text(src) {
                let clean = strip_rust_raw(raw.trim());
                if !clean.is_empty() {
                    out.push(clean.to_string());
                }
            }
        }
        _ => {}
    }
}

/// Extract Python module paths from an `import_statement` or `import_from_statement` AST node.
fn collect_python_import_modules(node: Node<'_>, src: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "import_statement" => {
            let mut cur = node.walk();
            for child in node.named_children(&mut cur) {
                let target = match child.kind() {
                    "dotted_name" => Some(child),
                    "aliased_import" => child.child_by_field_name("name"),
                    _ => None,
                };
                if let Some(n) = target
                    && let Ok(text) = n.utf8_text(src)
                {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                }
            }
        }
        "import_from_statement" => {
            if let Some(m) = node.child_by_field_name("module_name")
                && let Ok(text) = m.utf8_text(src)
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
        _ => {}
    }
}

fn is_ident_byte(b: u8, allow_dollar: bool) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || (allow_dollar && b == b'$')
}

fn last_import_keyword_end(l: Lang, bytes: &[u8]) -> Option<usize> {
    use std::sync::OnceLock;
    static RUST_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();
    static IMPORT_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();
    static JS_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();

    let (ac, allow_dollar) = match l {
        Lang::Rust => (
            RUST_AC
                .get_or_init(|| aho_corasick::AhoCorasick::new(["use", "extern"]).ok())
                .as_ref()?,
            false,
        ),
        Lang::Python | Lang::Go => (
            IMPORT_AC
                .get_or_init(|| aho_corasick::AhoCorasick::new(["import"]).ok())
                .as_ref()?,
            false,
        ),
        Lang::Js | Lang::Ts | Lang::Tsx => (
            JS_AC
                .get_or_init(|| aho_corasick::AhoCorasick::new(["import", "require", "from"]).ok())
                .as_ref()?,
            true,
        ),
        Lang::Java | Lang::C | Lang::Cobol => return None,
    };

    let mut last_end = None;
    for m in ac.find_iter(bytes) {
        let s = m.start();
        let e = m.end();
        let prev_ok = s == 0 || !is_ident_byte(bytes[s - 1], allow_dollar);
        let next_ok = e == bytes.len() || !is_ident_byte(bytes[e], allow_dollar);
        if prev_ok && next_ok {
            last_end = Some(e);
        }
    }
    last_end
}

fn skip_js_ws_and_comments(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() {
        if bytes[j].is_ascii_whitespace() {
            j += 1;
        } else if bytes.get(j..j + 2) == Some(b"//") {
            j += 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
        } else if bytes.get(j..j + 2) == Some(b"/*") {
            j += 2;
            while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            j = if j + 1 < bytes.len() {
                j + 2
            } else {
                bytes.len()
            };
        } else {
            break;
        }
    }
    j
}

/// Fast byte prefilter for dynamic JS/TS/TSX `require(...)` or `import(...)` expressions.
fn has_js_dynamic_import_hint(bytes: &[u8]) -> bool {
    use std::sync::OnceLock;
    static DYN_AC: OnceLock<Option<aho_corasick::AhoCorasick>> = OnceLock::new();
    let Some(ac) = DYN_AC
        .get_or_init(|| aho_corasick::AhoCorasick::new(["require", "import"]).ok())
        .as_ref()
    else {
        return true;
    };
    ac.find_iter(bytes).any(|m| {
        let s = m.start();
        let e = m.end();
        if s > 0 && is_ident_byte(bytes[s - 1], true) {
            return false;
        }
        if bytes[s..e] == *b"require" {
            e == bytes.len() || !is_ident_byte(bytes[e], true)
        } else {
            bytes.get(skip_js_ws_and_comments(bytes, e)) == Some(&b'(')
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteKind {
    Single,
    Double,
    Backtick,
    PyTripleSingle,
    PyTripleDouble,
    RustRaw(usize),
}

struct LexState {
    depth: usize,
    line_comment: bool,
    block_comment: usize,
    quote: Option<QuoteKind>,
    escape: bool,
    prev_non_cr: u8,
}

impl LexState {
    fn new() -> Self {
        Self {
            depth: 0,
            line_comment: false,
            block_comment: 0,
            quote: None,
            escape: false,
            prev_non_cr: 0,
        }
    }
}

/// Detect a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`) at `i`, returning `(hashes, body_start)`.
fn rust_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if bytes[i] != b'r' {
        return None;
    }
    let prefix_ok = i == 0
        || !is_ident_byte(bytes[i - 1], false)
        || (matches!(bytes[i - 1], b'b' | b'c') && (i == 1 || !is_ident_byte(bytes[i - 2], false)));
    if !prefix_ok {
        return None;
    }
    let mut j = i + 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    (bytes.get(j) == Some(&b'"')).then_some((hashes, j + 1))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepKind {
    CommentOrWs,
    ClosedQuote,
    DelimiterOrToken,
    SemicolonAtZero,
    Newline,
}

/// Advance lexical state by one token/byte starting at `i`, returning `(next_i, kind)`.
fn step_lex(l: Lang, text: &str, bytes: &[u8], i: usize, st: &mut LexState) -> (usize, StepKind) {
    let len = bytes.len();
    let b = bytes[i];

    if st.line_comment {
        if b == b'\n' {
            st.line_comment = false;
            return (i + 1, StepKind::Newline);
        }
        if b != b'\r' {
            st.prev_non_cr = b;
        }
        return (i + 1, StepKind::CommentOrWs);
    }

    if st.block_comment > 0 {
        if l == Lang::Rust && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            st.block_comment += 1;
            return (i + 2, StepKind::CommentOrWs);
        }
        if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
            st.block_comment -= 1;
            return (i + 2, StepKind::CommentOrWs);
        }
        return (i + 1, StepKind::CommentOrWs);
    }

    if let Some(q) = st.quote {
        match q {
            QuoteKind::RustRaw(hashes) => {
                if b == b'"'
                    && i + 1 + hashes <= len
                    && bytes[i + 1..i + 1 + hashes].iter().all(|&c| c == b'#')
                {
                    st.quote = None;
                    st.prev_non_cr = b'#';
                    return (i + 1 + hashes, StepKind::ClosedQuote);
                }
                if b != b'\r' {
                    st.prev_non_cr = b;
                }
                return (i + 1, StepKind::CommentOrWs);
            }
            QuoteKind::PyTripleSingle | QuoteKind::PyTripleDouble => {
                let delim = if q == QuoteKind::PyTripleSingle {
                    b'\''
                } else {
                    b'"'
                };
                if st.escape {
                    st.escape = false;
                } else if b == b'\\' {
                    st.escape = true;
                } else if b == delim && i + 3 <= len && bytes[i..i + 3] == [delim, delim, delim] {
                    st.quote = None;
                    st.prev_non_cr = delim;
                    return (i + 3, StepKind::ClosedQuote);
                }
                if b != b'\r' {
                    st.prev_non_cr = b;
                }
                return (i + 1, StepKind::CommentOrWs);
            }
            QuoteKind::Single | QuoteKind::Double | QuoteKind::Backtick => {
                let delim = match q {
                    QuoteKind::Single => b'\'',
                    QuoteKind::Double => b'"',
                    QuoteKind::Backtick => b'`',
                    _ => b'"',
                };
                let allows_escape = !(q == QuoteKind::Backtick && l == Lang::Go);
                if st.escape {
                    st.escape = false;
                } else if allows_escape && b == b'\\' {
                    st.escape = true;
                } else if b == delim {
                    st.quote = None;
                    st.prev_non_cr = delim;
                    return (i + 1, StepKind::ClosedQuote);
                }
                if b != b'\r' {
                    st.prev_non_cr = b;
                }
                return (i + 1, StepKind::CommentOrWs);
            }
        }
    }

    if l == Lang::Python && b == b'#' {
        st.line_comment = true;
        return (i + 1, StepKind::CommentOrWs);
    }
    if l != Lang::Python && b == b'/' && i + 1 < len {
        if bytes[i + 1] == b'/' {
            st.line_comment = true;
            return (i + 2, StepKind::CommentOrWs);
        }
        if bytes[i + 1] == b'*' {
            st.block_comment = 1;
            return (i + 2, StepKind::CommentOrWs);
        }
    }

    if l == Lang::Rust {
        if let Some((hashes, body_start)) = rust_raw_string_start(bytes, i) {
            st.quote = Some(QuoteKind::RustRaw(hashes));
            st.prev_non_cr = b'"';
            return (body_start, StepKind::DelimiterOrToken);
        }
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') {
                st.quote = Some(QuoteKind::Single);
                st.escape = true;
                st.prev_non_cr = b'\\';
                return (i + 2, StepKind::DelimiterOrToken);
            }
            if text.is_char_boundary(i + 1)
                && let Some(ch) = text[i + 1..].chars().next()
                && !matches!(ch, '\'' | '\n' | '\r')
                && bytes.get(i + 1 + ch.len_utf8()) == Some(&b'\'')
            {
                st.prev_non_cr = b'\'';
                return (i + 1 + ch.len_utf8() + 1, StepKind::ClosedQuote);
            }
            // Lifetime `'a` or `'_`: never open a character quote.
            st.prev_non_cr = b'\'';
            return (i + 1, StepKind::DelimiterOrToken);
        }
    }

    if l == Lang::Python
        && matches!(b, b'"' | b'\'')
        && i + 3 <= len
        && bytes[i..i + 3] == [b, b, b]
    {
        st.quote = Some(if b == b'\'' {
            QuoteKind::PyTripleSingle
        } else {
            QuoteKind::PyTripleDouble
        });
        st.prev_non_cr = b;
        return (i + 3, StepKind::DelimiterOrToken);
    }

    let kind = match b {
        b'"' => {
            st.quote = Some(QuoteKind::Double);
            StepKind::DelimiterOrToken
        }
        b'\'' => {
            st.quote = Some(QuoteKind::Single);
            StepKind::DelimiterOrToken
        }
        b'`' if !matches!(l, Lang::Rust | Lang::Python) => {
            st.quote = Some(QuoteKind::Backtick);
            StepKind::DelimiterOrToken
        }
        b'(' | b'{' | b'[' => {
            st.depth += 1;
            StepKind::DelimiterOrToken
        }
        b')' | b'}' | b']' => {
            st.depth = st.depth.saturating_sub(1);
            StepKind::DelimiterOrToken
        }
        b';' if st.depth == 0 => StepKind::SemicolonAtZero,
        b'\n' => StepKind::Newline,
        c if c.is_ascii_whitespace() => StepKind::CommentOrWs,
        _ => StepKind::DelimiterOrToken,
    };
    if b != b'\r' {
        st.prev_non_cr = b;
    }
    (i + 1, kind)
}

/// Seed lexical state over `text[..last_end]` and scan forward from `last_end` to a safe statement end,
/// so parsing `&text[..end]` from byte 0 preserves enclosing comment/group/string context and skips trailing code.
fn statement_scan_end(l: Lang, text: &str, last_end: usize) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut st = LexState::new();
    let mut i = 0usize;
    while i < last_end {
        let (next_i, _) = step_lex(l, text, bytes, i, &mut st);
        i = next_i;
    }
    if i >= len {
        return len;
    }

    let mut saw_token_after_kw = false;
    while i < len {
        let was_line_comment = st.line_comment;
        let prev_non_cr = st.prev_non_cr;
        let (next_i, kind) = step_lex(l, text, bytes, i, &mut st);
        i = next_i;
        match kind {
            StepKind::ClosedQuote | StepKind::DelimiterOrToken => {
                saw_token_after_kw = true;
            }
            StepKind::SemicolonAtZero => break,
            StepKind::Newline if st.depth == 0 && l != Lang::Rust => {
                let py_cont = l == Lang::Python && !was_line_comment && prev_non_cr == b'\\';
                if !py_cont && saw_token_after_kw {
                    break;
                }
            }
            _ => {}
        }
    }

    if i <= len && text.is_char_boundary(i) {
        i
    } else {
        len
    }
}

fn import_scan_slice(l: Lang, text: &str) -> &str {
    let Some(last_end) = last_import_keyword_end(l, text.as_bytes()) else {
        return "";
    };
    let end = statement_scan_end(l, text, last_end);
    &text[..end]
}

/// Language tag for an outside (non-relative, non-stdlib, non-builtin) module specifier.
fn outside_import_lang(l: Lang, module: &str) -> Option<&'static str> {
    if module.is_empty()
        || module.starts_with(['.', '/', '~', '#'])
        || module.starts_with("@/")
        || module.contains("://")
    {
        return None;
    }
    let head = first(module);
    match l {
        Lang::Rust => (!RUST_STD.contains(&head)).then_some("rust"),
        Lang::Python => (!PY_STDLIB.split(' ').any(|s| s == head)).then_some("python"),
        Lang::Go => module
            .split('/')
            .next()
            .is_some_and(|h| h.contains('.'))
            .then_some("go"),
        Lang::Js | Lang::Ts | Lang::Tsx => (!module.starts_with("node:")
            && !NODE_BUILTINS.split(' ').any(|s| s == head))
        .then_some("javascript"),
        Lang::Java | Lang::C | Lang::Cobol => None,
    }
}

/// Normalized npm package name from a module specifier (`@org/pkg/sub` -> `@org/pkg`, `react-dom/client` -> `react-dom`).
fn npm_package_name(module: &str) -> Option<String> {
    if let Some(rest) = module.strip_prefix('@') {
        let mut parts = rest.splitn(3, '/');
        let scope = parts.next().filter(|s| !s.is_empty())?;
        let name = parts.next().filter(|s| !s.is_empty())?;
        Some(format!("@{scope}/{name}"))
    } else {
        module
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

struct SourceImportQueries {
    language: Language,
    query: Query,
    dynamic_query: Option<Query>,
}

fn source_import_queries(l: Lang) -> Option<&'static SourceImportQueries> {
    use std::sync::OnceLock;
    static RUST: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static PYTHON: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static GO: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static JS: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static TS: OnceLock<Option<SourceImportQueries>> = OnceLock::new();
    static TSX: OnceLock<Option<SourceImportQueries>> = OnceLock::new();

    let slot = match l {
        Lang::Rust => &RUST,
        Lang::Python => &PYTHON,
        Lang::Go => &GO,
        Lang::Js => &JS,
        Lang::Ts => &TS,
        Lang::Tsx => &TSX,
        Lang::Java | Lang::C | Lang::Cobol => return None,
    };
    slot.get_or_init(|| {
        let (language, _, default_imp) = grammar(l)?;
        let query_src = match l {
            Lang::Rust => RUST_SOURCE_IMPORTS,
            Lang::Go => GO_SOURCE_IMPORTS,
            Lang::Js => JS_STATIC_SOURCE_IMPORTS,
            Lang::Ts | Lang::Tsx => TS_STATIC_SOURCE_IMPORTS,
            _ => default_imp,
        };
        let query = Query::new(&language, query_src).ok()?;
        let dynamic_query = if matches!(l, Lang::Js | Lang::Ts | Lang::Tsx) {
            Some(Query::new(&language, JS_DYNAMIC_SOURCE_IMPORTS).ok()?)
        } else {
            None
        };
        Some(SourceImportQueries {
            language,
            query,
            dynamic_query,
        })
    })
    .as_ref()
}

/// Extract external imports from a single source text using the tree-sitter parser and stdlib/builtin filters.
/// Accepted `lang` values: `"rust"`, `"python"`, `"go"`, `"javascript"`, `"typescript"`, `"tsx"`.
/// Returns sorted, deduplicated `(language, package)` pairs (`"typescript"` and `"tsx"` report `"javascript"`).
pub fn imports_in_source(lang: &str, text: &str) -> Vec<(&'static str, String)> {
    let l = match lang {
        "rust" => Lang::Rust,
        "python" => Lang::Python,
        "go" => Lang::Go,
        "javascript" => Lang::Js,
        "typescript" => Lang::Ts,
        "tsx" => Lang::Tsx,
        _ => return Vec::new(),
    };
    let slice = import_scan_slice(l, text);
    if slice.is_empty() {
        return Vec::new();
    }
    let Some(qs) = source_import_queries(l) else {
        return Vec::new();
    };
    let mut parser = Parser::new();
    if parser.set_language(&qs.language).is_err() {
        return Vec::new();
    }
    let src = slice.as_bytes();
    let Some(tree) = parser.parse(src, None) else {
        return Vec::new();
    };
    let mut cur = QueryCursor::new();
    let mut modules: Vec<String> = Vec::new();
    let mut it = cur.matches(&qs.query, tree.root_node(), src);
    while let Some(m) = it.next() {
        match l {
            Lang::Rust if m.pattern_index == 0 => {
                for c in m.captures() {
                    collect_rust_use_roots(c.node, src, &mut modules);
                }
            }
            Lang::Rust => {
                for c in m.captures() {
                    if let Ok(name) = c.node.utf8_text(src) {
                        let clean = strip_rust_raw(name.trim());
                        if !clean.is_empty() {
                            modules.push(clean.to_string());
                        }
                    }
                }
            }
            Lang::Python => {
                for c in m.captures() {
                    collect_python_import_modules(c.node, src, &mut modules);
                }
            }
            Lang::Go | Lang::Js | Lang::Ts | Lang::Tsx => {
                for c in m.captures() {
                    if let Ok(raw) = c.node.utf8_text(src)
                        && let Some(spec) = unquote_literal(raw)
                    {
                        modules.push(spec.to_string());
                    }
                }
            }
            Lang::Java | Lang::C | Lang::Cobol => {}
        }
    }
    if let Some(dyn_q) = qs.dynamic_query.as_ref()
        && has_js_dynamic_import_hint(src)
    {
        let mut dyn_cur = QueryCursor::new();
        let mut dyn_it = dyn_cur.matches(dyn_q, tree.root_node(), src);
        let first_string_arg = |args: Node<'_>| -> Option<String> {
            let mut arg_cur = args.walk();
            let arg = args
                .named_children(&mut arg_cur)
                .find(|n| n.kind() != "comment")?;
            if arg.kind() != "string" {
                return None;
            }
            let raw = arg.utf8_text(src).ok()?;
            unquote_literal(raw).map(str::to_string)
        };
        while let Some(m) = dyn_it.next() {
            if m.pattern_index == 0 {
                let caps = m.captures();
                if let [f, a] = caps
                    && f.node.utf8_text(src).ok() == Some("require")
                    && let Some(spec) = first_string_arg(a.node)
                {
                    modules.push(spec);
                }
            } else {
                for c in m.captures() {
                    if let Some(spec) = first_string_arg(c.node) {
                        modules.push(spec);
                    }
                }
            }
        }
    }

    let mut out = std::collections::BTreeSet::new();
    for m in modules {
        let Some(tag) = outside_import_lang(l, &m) else {
            continue;
        };
        let pkg = if matches!(l, Lang::Js | Lang::Ts | Lang::Tsx) {
            let Some(name) = npm_package_name(&m) else {
                continue;
            };
            name
        } else {
            package_of(l, &m)
        };
        if !pkg.is_empty() {
            out.insert((tag, pkg));
        }
    }
    out.into_iter().collect()
}

/// The outside packages the project's source imports, as (language, package name as its manager names it), for the stack
/// detector (#304). Standard library and the project's own modules are left out; Java is not covered. Same parser and the
/// same notion of "local" as the code graph.
pub fn imports(root: &Path) -> Vec<(&'static str, String)> {
    import_counts(root).into_iter().map(|(k, _)| k).collect()
}

/// `imports` with how many import statements name each package (one per statement, not per file), so callers can rank libraries.
pub fn import_counts(root: &Path) -> Vec<((&'static str, String), usize)> {
    import_counts_with(root, MAX_FILES, MAX_TOTAL_BYTES)
}

/// `import_counts` with its file and byte caps as arguments: it reads the same files as `parse` would under them, in path
/// order, and stops at the first file that would pass the byte budget (#585).
fn import_counts_with(
    root: &Path,
    max_files: usize,
    max_bytes: u64,
) -> Vec<((&'static str, String), usize)> {
    import_counts_with_stats(root, max_files, max_bytes).0
}

/// CommonJS `require("x")`: a call to the identifier `require` whose first argument is a string. The JavaScript, TypeScript
/// and TSX grammars share these node kinds, so the query compiles against each of them.
const REQUIRE_QUERY: &str =
    "(call_expression function: (identifier) @f arguments: (arguments . (string) @s))";

/// How much work an import scan did, so a test can check that queries are compiled once per language and files parsed once (#520).
#[derive(Default)]
struct ImportScanStats {
    imp_queries_compiled: usize,
    require_queries_compiled: usize,
    parses: usize,
}

/// Package counts keyed by (language, package), as `import_counts` returns them.
type ImportCounts = Vec<((&'static str, String), usize)>;
/// A file the import scan reads: its path, language and bytes.
type ImportFile = (String, Lang, Vec<u8>);

/// `import_counts_with`, also returning what the scan did.
fn import_counts_with_stats(
    root: &Path,
    max_files: usize,
    max_bytes: u64,
) -> (ImportCounts, ImportScanStats) {
    let all = candidates(root);
    let tsconfigs = load_tsconfigs(root, &all);
    let canon_root = std::fs::canonicalize(root).ok();
    let mut clean_dirs = HashSet::new();
    let mut bad_dirs = HashSet::new();
    let mut files: Vec<ImportFile> = Vec::new();
    let mut js_stems: HashSet<String> = HashSet::new();
    let mut held: u64 = 0;
    for rel in &all {
        let Some(l) = lang_of(rel).filter(|l| !matches!(l, Lang::Java | Lang::C | Lang::Cobol))
        else {
            continue;
        };
        if files.len() >= max_files {
            break;
        }
        if let Some(b) = safe_read_repo_bytes(
            root,
            canon_root.as_deref(),
            rel,
            MAX_FILE,
            &mut clean_dirs,
            &mut bad_dirs,
        ) {
            let len = b.len() as u64;
            if held.saturating_add(len) > max_bytes {
                break;
            }
            held += len;
            if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) {
                js_stems.insert(strip_js_ext(rel).to_string());
            }
            files.push((rel.clone(), l, b));
        }
    }
    let stems: HashSet<String> = all
        .iter()
        .flat_map(|p| {
            p.split('/')
                .map(|s| s.split('.').next().unwrap_or(s).replace('-', "_"))
        })
        .collect();
    // The project's own names: Rust workspace crates (as code spells them) and the Go module path.
    let own: HashSet<String> = all
        .iter()
        .filter(|p| p.ends_with("Cargo.toml") || p.ends_with("go.mod"))
        .filter_map(|p| {
            safe_read_repo_bytes(
                root,
                canon_root.as_deref(),
                p,
                MAX_FILE,
                &mut clean_dirs,
                &mut bad_dirs,
            )
            .and_then(|b| String::from_utf8(b).ok())
        })
        .flat_map(|t| {
            t.lines()
                .filter_map(|l| {
                    let l = l.trim();
                    if let Some(m) = l.strip_prefix("module ") {
                        return Some(m.trim().to_string());
                    }
                    let (k, v) = l.split_once('=')?;
                    (k.trim() == "name").then(|| v.trim().trim_matches('"').replace('-', "_"))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut stats = ImportScanStats::default();
    let mut found: std::collections::BTreeMap<(&'static str, String), usize> = Default::default();
    // One grammar, import query and (for JavaScript and TypeScript) require query per language, compiled before any file is
    // read; files are then taken a language at a time so the parser switches grammar once per language, not once per file.
    let mut by_lang: Vec<(Lang, Vec<&ImportFile>)> = Vec::new();
    for f in &files {
        match by_lang.iter_mut().find(|(l, _)| *l == f.1) {
            Some((_, group)) => group.push(f),
            None => by_lang.push((f.1, vec![f])),
        }
    }
    let mut parser = Parser::new();
    let mut cur = QueryCursor::new();
    for (l, group) in &by_lang {
        let l = *l;
        let Some((lang, _, imp)) = grammar(l) else {
            continue;
        };
        stats.imp_queries_compiled += 1;
        let Ok(q) = Query::new(&lang, imp) else {
            continue;
        };
        let require = if matches!(l, Lang::Js | Lang::Ts | Lang::Tsx) {
            stats.require_queries_compiled += 1;
            Query::new(&lang, REQUIRE_QUERY).ok()
        } else {
            None
        };
        if parser.set_language(&lang).is_err() {
            continue;
        }
        for (rel, _, src) in group {
            stats.parses += 1;
            let Some(tree) = parser.parse(src, None) else {
                continue;
            };
            let mut modules: Vec<String> = Vec::new();
            let mut it = cur.matches(&q, tree.root_node(), src.as_slice());
            while let Some(m) = it.next() {
                for c in m.captures() {
                    if let Ok(text) = c.node.utf8_text(src) {
                        modules.extend(bindings(l, text).into_iter().map(|(_, m)| m));
                    }
                }
            }
            // CommonJS `require("x")`, read from the same tree.
            if let Some(rq) = &require {
                let mut it = cur.matches(rq, tree.root_node(), src.as_slice());
                while let Some(m) = it.next() {
                    let t: Vec<&str> = m
                        .captures()
                        .iter()
                        .map(|c| c.node.utf8_text(src).unwrap_or(""))
                        .collect();
                    if let [f, s] = t[..]
                        && f == "require"
                    {
                        modules.push(s.trim_matches(['"', '\'', '`']).to_string());
                    }
                }
            }
            for m in modules {
                let Some(name) = outside_import_lang(l, &m) else {
                    continue;
                };
                let head = first(&m);
                let aliased_local = matches!(l, Lang::Ts | Lang::Tsx | Lang::Js)
                    && resolve_js_alias(&tsconfigs, rel, &m, &js_stems).is_some();
                let local_project = aliased_local
                    || stems.contains(&head.replace('-', "_"))
                    || match l {
                        Lang::Rust => own.contains(&head.replace('-', "_")),
                        Lang::Go => own.iter().any(|o| m.starts_with(o.as_str())),
                        _ => false,
                    };
                if !local_project {
                    *found.entry((name, package_of(l, &m))).or_default() += 1;
                }
            }
        }
    }
    (found.into_iter().collect(), stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full parser build of `root` without the facts cache.
    fn parse(root: &Path, project: &str) -> anyhow::Result<(Vec<Document>, usize, Vec<String>)> {
        let (docs, resolved, rules, ..) = super::parse(
            root,
            project,
            candidates(root),
            &mut NoCache,
            MAX_FILES,
            MAX_TOTAL_BYTES,
        )?;
        Ok((docs, resolved, rules))
    }

    /// #517: the parser stops reading once the next file would pass the byte budget, in path order, and says so.
    #[test]
    fn the_byte_budget_cuts_the_files_read_in_path_order() {
        let t = tempfile::tempdir().unwrap();
        let (small, big) = (
            "x = 1
",
            "def f():
    pass
",
        );
        // `c.py` would still fit after `a.py`, but it comes after the file that does not: it is not taken in its place.
        for (name, src) in [("a.py", small), ("b.py", big), ("c.py", small)] {
            std::fs::write(t.path().join(name), src).unwrap();
        }
        let run = |max_files: usize, max_bytes: usize| {
            let (docs, _, _, seen, truncated) = super::parse(
                t.path(),
                "demo",
                candidates(t.path()),
                &mut NoCache,
                max_files,
                max_bytes as u64,
            )
            .unwrap();
            let paths: Vec<String> = seen.into_iter().map(|s| s.path).collect();
            (docs.len(), paths, truncated)
        };
        let total = small.len() * 2 + big.len();
        assert_eq!(
            run(10, total),
            (3, ["a.py", "b.py", "c.py"].map(String::from).to_vec(), None)
        );
        let (docs, paths, truncated) = run(10, small.len() + big.len() - 1);
        assert_eq!(paths, ["a.py"]);
        assert_eq!(docs, 1);
        assert_eq!(truncated, Some("source byte budget"));
        // The file count cap reports through the same field.
        let (_, paths, truncated) = run(2, total);
        assert_eq!(paths, ["a.py", "b.py"]);
        assert_eq!(truncated, Some("file count cap"));
    }

    /// #585: `import_counts` reads the same files as `parse` under the same caps: path order, cut at the byte budget.
    #[test]
    fn import_counts_stop_at_the_byte_budget() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, c) = ("import numpy\n", "import pandas\nx = 1\n", "import numpy\n");
        for (name, src) in [("a.py", a), ("b.py", b), ("c.py", c)] {
            std::fs::write(t.path().join(name), src).unwrap();
        }
        let count = |max_files: usize, max_bytes: usize| {
            import_counts_with(t.path(), max_files, max_bytes as u64)
                .into_iter()
                .map(|((_, pkg), n)| (pkg, n))
                .collect::<Vec<_>>()
        };
        let all = a.len() + b.len() + c.len();
        assert_eq!(
            count(10, all),
            [("numpy".to_string(), 2), ("pandas".to_string(), 1)]
        );
        // `c.py` fits after `a.py` but follows the file that does not: it is not taken in its place.
        assert_eq!(count(10, a.len() + b.len() - 1), [("numpy".to_string(), 1)]);
        assert_eq!(count(1, all), [("numpy".to_string(), 1)]);
        assert_eq!(
            import_counts(t.path()).len(),
            2,
            "the default budget keeps all of them"
        );
    }

    /// #520: the import scan compiles each language's queries once and parses each file once, `require` calls included.
    #[test]
    fn import_counts_compile_queries_once_per_language() {
        let t = tempfile::tempdir().unwrap();
        let sources = [
            ("rs", "use serde::Serialize;\nuse anyhow::Result;\n"),
            ("py", "import numpy\nfrom requests import get\n"),
            (
                "js",
                "import React from \"react\";\nconst _ = require(\"lodash\");\n",
            ),
            (
                "ts",
                "import { z } from \"zod\";\nconst n: number = 1;\ninterface P { a: string }\nconst e = require(\"express\");\n",
            ),
            (
                "tsx",
                "import React from \"react\";\nconst C = (): JSX.Element => <div>{1}</div>;\nconst m = require('moment');\n",
            ),
        ];
        for (ext, src) in sources {
            for i in 1..=3 {
                std::fs::write(t.path().join(format!("f{i}.{ext}")), src).unwrap();
            }
        }
        let (counts, stats) = import_counts_with_stats(t.path(), MAX_FILES, MAX_TOTAL_BYTES);
        assert_eq!(stats.imp_queries_compiled, 5);
        assert_eq!(stats.require_queries_compiled, 3);
        assert_eq!(stats.parses, 15);
        let got: Vec<(&str, &str, usize)> = counts
            .iter()
            .map(|((l, p), n)| (*l, p.as_str(), *n))
            .collect();
        assert_eq!(
            got,
            [
                ("javascript", "express", 3),
                ("javascript", "lodash", 3),
                ("javascript", "moment", 3),
                ("javascript", "react", 6),
                ("javascript", "zod", 3),
                ("python", "numpy", 3),
                ("python", "requests", 3),
                ("rust", "anyhow", 3),
                ("rust", "serde", 3),
            ]
        );
    }

    #[test]
    fn imports_in_source_ignores_comments_and_strings_and_handles_all_languages() {
        // Rust: comments and string literals ignored; glob, bare, top-level braces, extern crate kept.
        assert_eq!(
            imports_in_source(
                "rust",
                concat!(
                    "// use fake_comment::A;\n",
                    "/* extern crate fake_block; */\n",
                    "const S: &str = \"use fake_str::B;\";\n",
                    "use std::fs;\n",
                    "use crate::local;\n",
                    "use rayon::prelude::*;\n",
                    "use serde;\n",
                    "use {tokio::sync::Mutex, clap::Parser};\n",
                    "extern crate anyhow;\n",
                ),
            ),
            vec![
                ("rust", "anyhow".to_string()),
                ("rust", "clap".to_string()),
                ("rust", "rayon".to_string()),
                ("rust", "serde".to_string()),
                ("rust", "tokio".to_string()),
            ]
        );

        // Python: docstrings, comments, strings, stdlib, and relative imports ignored; star import kept.
        assert_eq!(
            imports_in_source(
                "python",
                concat!(
                    "\"\"\"\nimport fake_docstring\nfrom fake_doc import X\n\"\"\"\n",
                    "# import fake_comment\n",
                    "s = \"from fake_str import Y\"\n",
                    "import os, ast, yaml\n",
                    "from .local import helper\n",
                    "from fastai.vision.all import *\n",
                    "from PIL import Image\n",
                ),
            ),
            vec![
                ("python", "PIL".to_string()),
                ("python", "fastai".to_string()),
                ("python", "yaml".to_string()),
            ]
        );

        // JS/TS/TSX: comments, strings, templates, node builtins, relative/alias paths ignored;
        // side-effect, re-export, dynamic import(), require(), scoped @org/pkg, hyphenated subpath kept.
        let js_src = concat!(
            "// import a from 'fake-c1';\n",
            "/* const b = require('fake-c2'); */\n",
            "const s = \"import x from 'fake-c3'\";\n",
            "const t = `require('fake-c4')`;\n",
            "import 'reflect-metadata';\n",
            "import fs from 'node:fs';\n",
            "import fsp from 'fs/promises';\n",
            "import local from './local';\n",
            "import alias from '@/components/btn';\n",
            "import { createRoot } from 'react-dom/client';\n",
            "import { useTable } from '@tanstack/react-table/build';\n",
            "export { z } from 'zod';\n",
            "const req = require('express/lib/router');\n",
            "const lazy = import('lodash.debounce');\n",
        );
        let expected_js = vec![
            ("javascript", "@tanstack/react-table".to_string()),
            ("javascript", "express".to_string()),
            ("javascript", "lodash.debounce".to_string()),
            ("javascript", "react-dom".to_string()),
            ("javascript", "reflect-metadata".to_string()),
            ("javascript", "zod".to_string()),
        ];
        assert_eq!(imports_in_source("javascript", js_src), expected_js);

        // TypeScript angle-bracket cast and `import x = require(...)` parse cleanly under `typescript`.
        assert_eq!(
            imports_in_source(
                "typescript",
                "import x = require('chalk');\nconst v = <number>1;\n",
            ),
            vec![("javascript", "chalk".to_string())]
        );

        // TSX JSX parses cleanly under `tsx`.
        assert_eq!(
            imports_in_source(
                "tsx",
                "import React from 'react';\nexport const C = () => <div />;\n",
            ),
            vec![("javascript", "react".to_string())]
        );

        // Go: comments, string literals, stdlib ignored; single and block imports kept.
        assert_eq!(
            imports_in_source(
                "go",
                concat!(
                    "package main\n",
                    "// import \"github.com/fake/comment\"\n",
                    "import (\n",
                    "\t\"fmt\"\n",
                    "\t\"github.com/gin-gonic/gin\"\n",
                    "\t\"gopkg.in/yaml.v3\"\n",
                    ")\n",
                    "const s = `import \"github.com/fake/str\"`\n",
                ),
            ),
            vec![
                ("go", "github.com/gin-gonic/gin".to_string()),
                ("go", "gopkg.in/yaml.v3".to_string()),
            ]
        );

        // Unknown language returns empty.
        assert!(imports_in_source("unknown", "import foo").is_empty());
    }

    #[test]
    fn imports_in_source_handles_inline_comments_es2022_raw_idents_and_late_imports() {
        // JS/TS: inline comments with apostrophes and ES2022 string-named bindings do not poison extraction.
        assert_eq!(
            imports_in_source(
                "javascript",
                concat!(
                    "import /* don't */ React from 'react';\n",
                    "import { \"foo\" as bar } from 'pkg-in';\n",
                    "export { a as \"b\" } from 'pkg-ex';\n",
                ),
            ),
            vec![
                ("javascript", "pkg-ex".to_string()),
                ("javascript", "pkg-in".to_string()),
                ("javascript", "react".to_string()),
            ]
        );
        assert_eq!(
            imports_in_source("typescript", "import x = require(\"chalk\");\n"),
            vec![("javascript", "chalk".to_string())]
        );

        // Go: inline comment before import path string does not poison extraction.
        assert_eq!(
            imports_in_source(
                "go",
                "package main\nimport /* \"x\" */ alias \"github.com/gin-gonic/gin\"\n",
            ),
            vec![("go", "github.com/gin-gonic/gin".to_string())]
        );

        // Rust: comments inside brace groups and raw crate identifiers (`r#...`) are preserved.
        assert_eq!(
            imports_in_source(
                "rust",
                concat!(
                    "use {\n",
                    "    // note\n",
                    "    serde::Serialize,\n",
                    "    /* inline */ tokio::spawn,\n",
                    "};\n",
                    "use r#async_trait::async_trait;\n",
                    "extern crate r#futures;\n",
                    "use ::clap::Parser;\n",
                ),
            ),
            vec![
                ("rust", "async_trait".to_string()),
                ("rust", "clap".to_string()),
                ("rust", "futures".to_string()),
                ("rust", "serde".to_string()),
                ("rust", "tokio".to_string()),
            ]
        );

        // Python: backslash line continuation does not emit `\\` as a package.
        assert_eq!(
            imports_in_source("python", "import requests, \\\n    yaml\n"),
            vec![
                ("python", "requests".to_string()),
                ("python", "yaml".to_string()),
            ]
        );

        // Tail-trim preserves multi-line imports and late imports past 100 KB while skipping non-import tails.
        let mut padded = String::from("import (\n\t\"fmt\"\n\t\"github.com/gin-gonic/gin\"\n)\n");
        padded.push_str(&"func f() int { return 1 }\n".repeat(4_500));
        padded.push_str("import \"gopkg.in/yaml.v3\"\n");
        assert_eq!(
            imports_in_source("go", &padded),
            vec![
                ("go", "github.com/gin-gonic/gin".to_string()),
                ("go", "gopkg.in/yaml.v3".to_string()),
            ]
        );

        // Zero import keywords skips parsing cleanly and avoids false positives on substrings (`user`).
        let no_kw = "fn user_reuse_handler() -> usize { 42 }\n".repeat(5_000);
        assert!(imports_in_source("rust", &no_kw).is_empty());

        // JS `export const ...` later in the file does not drop real `export ... from` or ASI split `from`.
        let ts_split = concat!(
            "import {\n",
            "  Button,\n",
            "}\n",
            "from 'zod'\n",
            "export const App = () => null;\n",
        );
        assert_eq!(
            imports_in_source("typescript", ts_split),
            vec![("javascript", "zod".to_string())]
        );

        // Enclosing groups with inner keyword comments, lifetimes/raw strings, nested Rust comments, and split lines.
        assert_eq!(
            imports_in_source(
                "go",
                "package main\nimport (\n\t\"fmt\"\n\t// blank import\n\t_ \"github.com/lib/pq\"\n\t\"github.com/gin-gonic/gin\"\n)\nfunc after() {}\n",
            ),
            vec![
                ("go", "github.com/gin-gonic/gin".to_string()),
                ("go", "github.com/lib/pq".to_string()),
            ]
        );
        assert_eq!(
            imports_in_source(
                "python",
                "from requests import (\n    # lazy import\n    Session,\n)\ndef after():\n    pass\n",
            ),
            vec![("python", "requests".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "rust",
                "use {\n    // use this; not that\n    serde::Serialize,\n};\nfn after() {}\n",
            ),
            vec![("rust", "serde".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "rust",
                "use {\n    /* /* use; */ ; */ serde::Serialize,\n};\nfn after() {}\n",
            ),
            vec![("rust", "serde".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "rust",
                "fn f<'a>(x: &'a str) { let _ = r#\"(\"#; }\nuse tokio::spawn;\nfn after() {}\n",
            ),
            vec![("rust", "tokio".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "require(\n  // lazy require\n  'express'\n)\nconst after = 1;\n",
            ),
            vec![("javascript", "express".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "import(\n  // lazy dynamic\n  'pkg-dyn-c'\n)\nconst after = 1;\n",
            ),
            vec![("javascript", "pkg-dyn-c".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "import { Foo } from\n  'zod';\nconst after = 1;\n",
            ),
            vec![("javascript", "zod".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "import { Foo } from\n  // import from cdn\n  'zod';\nconst after = 1;\n",
            ),
            vec![("javascript", "zod".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "import\n  // side-effect import\n  'pkg-bare';\nconst after = 1;\n",
            ),
            vec![("javascript", "pkg-bare".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "const a = import ('lodash.debounce');\nconst after = 1;\n",
            ),
            vec![("javascript", "lodash.debounce".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "const b = import\n('chalk');\nconst after = 1;\n",
            ),
            vec![("javascript", "chalk".to_string())]
        );
        assert_eq!(
            imports_in_source(
                "javascript",
                "const c = import /* lazy */ ('pkg-comment');\nconst after = 1;\n",
            ),
            vec![("javascript", "pkg-comment".to_string())]
        );
        assert!(
            imports_in_source("javascript", "const x = require(dynVar, 'not-a-pkg');\n").is_empty()
        );
    }

    #[test]
    fn pypi_name_maps_all_known_aliases_and_normalizes_fallback() {
        for (module, expected) in [
            ("yaml", "pyyaml"),
            ("PIL", "pillow"),
            ("cv2", "opencv-python"),
            ("sklearn", "scikit-learn"),
            ("skimage", "scikit-image"),
            ("bs4", "beautifulsoup4"),
            ("dotenv", "python-dotenv"),
            ("dateutil", "python-dateutil"),
            ("jwt", "pyjwt"),
            ("git", "gitpython"),
            ("attr", "attrs"),
            ("serial", "pyserial"),
            ("OpenSSL", "pyopenssl"),
            ("Crypto", "pycryptodome"),
            ("docx", "python-docx"),
            ("magic", "python-magic"),
            ("Flask", "flask"),
            ("a_b.c", "a-b-c"),
        ] {
            assert_eq!(pypi_name(module), expected);
        }
    }

    /// What a file's facts hold that has an order of its own (the maps and sets inside compare as sorted lists).
    fn facts_key(f: &FileFacts) -> String {
        let mut imports: Vec<_> = f.imports.iter().collect();
        imports.sort();
        let mut tops: Vec<_> = f.top_imports.iter().collect();
        tops.sort();
        format!(
            "{}|{}|{}|{}|{}|{imports:?}|{tops:?}",
            serde_json::to_string(&f.defs).unwrap(),
            serde_json::to_string(&f.calls).unwrap(),
            serde_json::to_string(&f.rust_links).unwrap(),
            serde_json::to_string(&f.reexports).unwrap(),
            serde_json::to_string(&f.py_imports).unwrap(),
        )
    }

    #[test]
    fn parallel_extraction_equals_one_fresh_worker_per_file() {
        let samples: [(&str, Lang, &str); 6] = [
            (
                "a.rs",
                Lang::Rust,
                "use crate::b::g;
struct S { v: Vec<u8> }
impl S { fn m(&self) { g(); self.v.len(); } }
fn f() { S::m(&S { v: vec![] }); }
",
            ),
            (
                "a.py",
                Lang::Python,
                "from .b import g
class C:
    def m(self):
        g()
",
            ),
            (
                "a.ts",
                Lang::Ts,
                "import { g } from './b';
export class C { m(): void { g(); new C(); } }
",
            ),
            (
                "a.js",
                Lang::Js,
                "export { g } from './b';
function h() { g(); }
",
            ),
            (
                "A.java",
                Lang::Java,
                "package a;
class A { void m() { n(1); } void n(int x) {} }
",
            ),
            (
                "a.go",
                Lang::Go,
                "package a
func F() { G() }
func G() {}
",
            ),
        ];
        // Languages interleave, so a worker reloads its grammar as it goes.
        let files: Vec<(String, Lang, Vec<u8>)> = (0..48)
            .map(|i| {
                let (n, l, src) = samples[i % samples.len()];
                (
                    format!("{i}/{n}"),
                    l,
                    format!(
                        "{src}// {i}
"
                    )
                    .into_bytes(),
                )
            })
            .collect();
        let work: Vec<usize> = (0..files.len()).collect();
        let none = HashMap::new();
        let fresh: Vec<String> = files
            .iter()
            .map(|(_, l, src)| {
                let compiled: Compiled = compile(*l).map(|c| (*l, c)).into_iter().collect();
                facts_key(&extract(l, src, &mut Worker::new(), &compiled, None, &none))
            })
            .collect();
        assert!(fresh.iter().all(|k| k.len() > 20), "files read as empty");
        for threads in [1, 2, 5, 16] {
            let got: Vec<String> = extract_files(&files, &work, None, &none, threads)
                .iter()
                .map(facts_key)
                .collect();
            assert_eq!(got, fresh, "{threads} threads");
        }
    }

    #[test]
    fn imports_bind_names_to_their_modules() {
        assert_eq!(
            rust_use("crate::store::{Filters, open as o, sub::Deep}"),
            [
                ("Filters".into(), "crate::store".into()),
                ("o".into(), "crate::store".into()),
                ("Deep".into(), "crate::store::sub".into())
            ]
        );
        assert_eq!(
            bindings(Lang::Js, "import express, { Router as R } from 'express'"),
            [
                ("express".into(), "express".into()),
                ("R".into(), "express".into())
            ]
        );
        assert_eq!(
            bindings(Lang::Python, "from .store import open_db, Row as R"),
            [
                ("open_db".into(), ".store".into()),
                ("R".into(), ".store".into())
            ]
        );
        assert_eq!(
            bindings(Lang::Python, "import os.path as p, json"),
            [
                ("p".into(), "os.path".into()),
                ("json".into(), "json".into())
            ]
        );
        assert_eq!(
            bindings(Lang::Go, "\"github.com/acme/kit/log\""),
            [("log".into(), "github.com/acme/kit/log".into())]
        );
        assert_eq!(
            bindings(Lang::Java, "import com.acme.store.Repo;"),
            [("Repo".into(), "com.acme.store.Repo".into())]
        );
        assert_eq!(package_of(Lang::Ts, "@scope/pkg/sub"), "@scope/pkg");
        assert_eq!(relative("src/a/b.ts", "../c.js").as_deref(), Some("src/c"));
        assert_eq!(relative("main.ts", "./ws").as_deref(), Some("ws"));
        assert_eq!(relative("main.ts", "../out"), None); // outside the project
        assert_eq!(
            package_of(Lang::Go, "github.com/acme/kit/log"),
            "github.com/acme/kit"
        );
    }

    #[test]
    fn strip_js_ext_drops_one_js_extension() {
        let cases = [
            ("src/a.js", "src/a"),
            ("src/a.mjs", "src/a"),
            ("src/a.cjs", "src/a"),
            ("src/a.jsx", "src/a"),
            ("src/a.ts", "src/a"),
            ("src/a.mts", "src/a"),
            ("src/a.cts", "src/a"),
            ("src/a.tsx", "src/a"),
            ("src/a.d.ts", "src/a.d"),
            ("../c.js", "../c"),
            (".ts", ""),
            ("src/a.json", "src/a.json"),
            ("src/a.TS", "src/a.TS"),
            ("src/a.ts.map", "src/a.ts.map"),
            ("src.ts/a", "src.ts/a"),
            ("./ws", "./ws"),
            ("src/a.", "src/a."),
            ("ts", "ts"),
            ("", ""),
        ];
        for (path, want) in cases {
            assert_eq!(strip_js_ext(path), want, "{path}");
            // The suffix scan it replaces (#337).
            let scan = JS_EXTENSIONS
                .iter()
                .find_map(|e| path.strip_suffix(&format!(".{e}")))
                .unwrap_or(path);
            assert_eq!(strip_js_ext(path), scan, "{path}");
        }
    }

    #[test]
    fn relative_js_import_resolves_extension_and_index_forms() {
        let files = ["src/a.ts", "src/lib/index.tsx", "index.js", "src/b.d.ts"];
        let is_file = |p: &str| files.contains(&p);
        let hit = |from: &str, spec: &str| {
            resolve_relative_js_import(from, spec, is_file).map(|t| (t.file, t.wrote_ext))
        };
        let some = |f: &str, w: bool| Some((f.to_string(), w));
        assert_eq!(hit("src/x.ts", "./a"), some("src/a.ts", false));
        assert_eq!(hit("src/x.ts", "./a.js"), some("src/a.ts", true));
        assert_eq!(hit("src/x.ts", "./a.ts"), some("src/a.ts", true));
        assert_eq!(hit("src/x.ts", "./lib"), some("src/lib/index.tsx", false));
        assert_eq!(hit("src/x.ts", "./lib/"), some("src/lib/index.tsx", false));
        assert_eq!(hit("src/lib/y.ts", ".."), None); // `src/index.*` does not exist
        assert_eq!(hit("src/x.ts", ".."), some("index.js", false));
        assert_eq!(hit("x.ts", "."), some("index.js", false));
        assert_eq!(hit("src/x.ts", "./b.d"), some("src/b.d.ts", false));
        assert_eq!(hit("src/x.ts", "./lib.js"), None); // a stem is not a directory
        assert_eq!(hit("src/x.ts", "react"), None);
        assert_eq!(hit("src/x.ts", "../../outside"), None);
    }

    #[test]
    fn calls_resolve_through_imports_and_ambiguous_ones_stay_unlinked() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        w(
            "app/main.py",
            "from .store import save\nimport requests\n\ndef run():\n    save()\n    helper()\n    requests.get('x')\n    load()\n\ndef helper():\n    pass\n",
        );
        w(
            "app/store.py",
            "def save():\n    pass\n\ndef load():\n    pass\n",
        );
        w(
            "app/other.py",
            "def save():\n    pass\n\ndef load():\n    pass\n",
        );
        let (docs, resolved) = index(t.path(), "demo").unwrap();
        let main = docs.iter().find(|d| d.path == "app/main.py").unwrap();
        let refs: Vec<&str> = main
            .occurrences
            .iter()
            .filter(|o| o.roles == 0)
            .map(|o| o.symbol.as_str())
            .collect();
        assert!(
            refs.iter().any(|s| s.contains("app/store.py/save:")),
            "{refs:?}"
        ); // through the import, not other.py
        assert!(refs.iter().any(|s| s.contains("app/main.py/helper:"))); // same file
        assert!(
            refs.iter()
                .any(|s| s.starts_with("treesitter pkg requests . get."))
        ); // outside package
        assert!(!refs.iter().any(|s| s.contains("/load:"))); // two `load`, neither imported: no link
        assert_eq!(resolved, 2);
    }

    #[test]
    fn rust_calls_inside_macro_arguments_are_found() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("src")).unwrap();
        std::fs::write(
            t.path().join("src/lib.rs"),
            "mod store;\nfn helper() -> u32 { 1 }\nfn run(x: Vec<u32>) {\n    assert_eq!(helper(), 1);\n    println!(\"{}\", store::open());\n    println!(\"{}\", x.len());\n}\n",
        )
        .unwrap();
        std::fs::write(
            t.path().join("src/store.rs"),
            "pub fn open() -> u32 { 2 }\n",
        )
        .unwrap();
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut found: Vec<&str> = rules.iter().map(String::as_str).collect();
        found.sort();
        assert_eq!(
            found,
            [
                "src/lib.rs\t4\thelper\tsrc/lib.rs\tsame_file",
                "src/lib.rs\t5\topen\tsrc/store.rs\tmodule_path"
            ],
            "{rules:?}"
        ); // `x.len()` is a method on an unknown type: left out
    }

    #[test]
    fn outside_git_the_walk_skips_dependency_and_dot_folders() {
        let t = tempfile::tempdir().unwrap();
        for p in ["src/a.ts", ".next-qloop/chunk.js", "node_modules/x/i.js"] {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        assert_eq!(candidates(t.path()), ["src/a.ts"]);
    }

    #[test]
    fn in_git_dot_folders_and_footnoteignore_paths_are_left_out() {
        let t = tempfile::tempdir().unwrap();
        for p in [
            "src/a.ts",
            ".claude/worktrees/x/src/a.ts",
            "skills/s/run.py",
            "tools/t.py",
        ] {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        std::fs::write(t.path().join(IGNORE_FILE), "skills/\n").unwrap();
        let git = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(t.path())
            .status();
        if !git.is_ok_and(|s| s.success()) {
            return; // no git on this machine: the walk path is covered above
        }
        let mut files = candidates(t.path());
        files.sort();
        assert_eq!(files, [IGNORE_FILE, "src/a.ts", "tools/t.py"]);
    }

    #[test]
    fn typescript_files_get_definitions_and_calls() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(
            t.path().join("a.ts"),
            "export class Store {\n  save(x: number): void {\n    this.flush(x);\n  }\n  flush(x: number) {}\n}\nfunction run(s: Store) {\n  helper(1);\n  other.flush(2);\n}\nconst helper = (n: number) => n;\n",
        )
        .unwrap();
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        assert_eq!(
            rules,
            [
                "a.ts\t3\tflush\ta.ts\treceiver_type",
                "a.ts\t8\thelper\ta.ts\tsame_file"
            ],
            "{rules:?}"
        ); // `other.flush(2)` is a call on a value of unknown type: no link
    }

    #[test]
    fn typescript_constructors_are_definitions_but_never_callees_by_name() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "util.ts",
            "export function wire() {}
",
        );
        w(
            "svc.ts",
            "import { wire } from './util';
export class Svc {
  constructor() {
    wire();
  }
}
",
        );
        w(
            "other.ts",
            "class A {
  constructor() {}
}
class B {
  constructor() {}
}
function go(x: A, y) {
  x.constructor();
  y.constructor();
  constructor();
}
",
        );
        let (docs, _, rules) = parse(t.path(), "demo").unwrap();
        let doc = |p: &str| docs.iter().find(|d| d.path == p).unwrap();
        // The constructor is a definition spanning its body, so a call in it has the constructor as its caller.
        let svc = doc("svc.ts");
        let ctor = svc
            .symbols
            .iter()
            .find(|s| s.display_name == "constructor")
            .expect("constructor definition");
        let span = svc
            .occurrences
            .iter()
            .find(|o| o.symbol == ctor.symbol && o.roles & DEFINITION != 0)
            .and_then(|o| o.enclosing)
            .unwrap();
        let call = svc
            .occurrences
            .iter()
            .find(|o| o.roles & DEFINITION == 0)
            .expect("the call to wire");
        assert!(
            span[0] <= call.range[0] && call.range[2] <= span[2],
            "{span:?}"
        );
        assert_eq!(rules, ["svc.ts	4	wire	util.ts	import"], "{rules:?}");
        // A call named `constructor` on a value, or bare, is linked to no constructor.
        assert!(
            doc("other.ts")
                .unresolved
                .iter()
                .all(|u| u.candidates.is_empty())
        );
    }

    #[test]
    fn new_x_links_to_an_imported_or_same_file_class_and_unknown_ones_stay_unresolved() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "foo.ts",
            "export class Foo {}
export function Bar() {}
",
        );
        w(
            "zed.ts",
            "export class Zed {}
",
        );
        w(
            "lib.ts",
            "export class Foo {}
",
        );
        w(
            "main.ts",
            "import { Foo } from './foo';
import { Bar } from './foo';
import { Map2 } from 'dep';
class Local {}
function go() {
  new Foo();
  new Local();
  new Bar();
  new Zed();
  new Missing();
  new Map2();
  new Error('x');
  new ns.Foo();
}
",
        );
        let (docs, _, rules) = parse(t.path(), "demo").unwrap();
        assert_eq!(
            rules,
            [
                "main.ts	6	Foo	foo.ts	import",
                "main.ts	7	Local	main.ts	same_file"
            ],
            "{rules:?}"
        );
        // `Bar` is a function and `Zed` is not imported: both stay unlinked; `Missing`, `Error` and the package class are
        // no project class, so they are not even reported.
        let miss: Vec<&str> = docs
            .iter()
            .flat_map(|d| d.unresolved.iter().map(|u| u.name.as_str()))
            .collect();
        assert_eq!(miss, ["Zed"], "{miss:?}");
    }

    fn reexport_project(files: &[(&str, &str)]) -> (Vec<Document>, Vec<String>) {
        let t = tempfile::tempdir().unwrap();
        for (p, s) in files {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        }
        let (docs, _, rules) = parse(t.path(), "demo").unwrap();
        (docs, rules)
    }

    fn unresolved_names(docs: &[Document]) -> Vec<&str> {
        let mut v: Vec<&str> = docs
            .iter()
            .flat_map(|d| d.unresolved.iter().map(|u| u.name.as_str()))
            .collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn calls_through_a_barrel_link_to_the_file_that_defines_the_name() {
        let (docs, mut rules) = reexport_project(&[
            (
                "lib/deco.ts",
                "export function Injectable() {}\nexport class Service {}\n",
            ),
            (
                "lib/util.ts",
                "export function slug() {}\nexport function other() {}\n",
            ),
            (
                "lib/index.ts",
                "export { Injectable, Service } from './deco';\nexport * from './util';\n",
            ),
            (
                "app.ts",
                "import { Injectable, slug, Service } from './lib';\nimport * as lib from './lib/index';\n@Injectable()\nclass A {}\nfunction go() { slug(); lib.other(); new Service(); }\n",
            ),
        ]);
        rules.sort();
        assert_eq!(
            rules,
            [
                "app.ts\t3\tInjectable\tlib/deco.ts\timport",
                "app.ts\t5\tService\tlib/deco.ts\timport",
                "app.ts\t5\tother\tlib/util.ts\timport",
                "app.ts\t5\tslug\tlib/util.ts\timport",
            ],
            "{rules:?}"
        );
        assert!(unresolved_names(&docs).is_empty(), "{docs:?}");
    }

    #[test]
    fn a_renamed_re_export_links_under_its_original_definition() {
        let (_, rules) = reexport_project(&[
            (
                "a.ts",
                "export function original() {}\nexport function plain() {}\n",
            ),
            (
                "barrel.ts",
                "export { original as renamed } from './a';\nexport { plain } from './a';\n",
            ),
            ("outer.ts", "export * from './barrel';\n"),
            (
                "app.ts",
                "import { renamed, plain } from './outer';\nfunction go() { renamed(); plain(); }\n",
            ),
        ]);
        assert_eq!(
            rules,
            [
                "app.ts\t2\trenamed\ta.ts\timport",
                "app.ts\t2\tplain\ta.ts\timport"
            ],
            "{rules:?}"
        );
    }

    #[test]
    fn a_barrel_that_reaches_two_definitions_of_a_name_abstains() {
        let (docs, rules) = reexport_project(&[
            ("a.ts", "export function dup() {}\n"),
            ("b.ts", "export function dup() {}\n"),
            ("barrel.ts", "export * from './a';\nexport * from './b';\n"),
            (
                "app.ts",
                "import { dup } from './barrel';\nfunction go() { dup(); }\n",
            ),
            ("one.ts", "export * from './a';\n"),
            ("two.ts", "export * from './b';\n"),
            (
                "mixed.ts",
                "import { dup } from './one';\nimport { dup as dup2 } from './two';\nfunction go2() { dup(); }\n",
            ),
        ]);
        assert!(rules.iter().all(|r| !r.starts_with("app.ts")), "{rules:?}");
        assert!(unresolved_names(&docs).contains(&"dup"), "{docs:?}");
        // Each of the two barrels alone hands on one definition, so a call through it still links.
        assert_eq!(rules, ["mixed.ts\t3\tdup\ta.ts\timport"], "{rules:?}");
    }

    #[test]
    fn a_named_re_export_hides_a_star_one_and_other_names_pass() {
        let (_, rules) = reexport_project(&[
            ("a.ts", "export function f() {}\n"),
            ("b.ts", "export function f() {}\nexport function g() {}\n"),
            (
                "barrel.ts",
                "export * from './b';\nexport { f } from './a';\n",
            ),
            (
                "app.ts",
                "import { f, g } from './barrel';\nfunction go() { f(); g(); }\n",
            ),
        ]);
        assert_eq!(
            rules,
            ["app.ts\t2\tf\ta.ts\timport", "app.ts\t2\tg\tb.ts\timport"],
            "{rules:?}"
        );
    }

    #[test]
    fn re_export_cycles_terminate_and_chains_stop_after_four_hops() {
        let (docs, rules) = reexport_project(&[
            ("x.ts", "export * from './y';\n"),
            (
                "y.ts",
                "export * from './x';\nexport { ghost } from './x';\n",
            ),
            (
                "app.ts",
                "import { ghost, spin } from './x';\nfunction go() { ghost(); spin(); }\n",
            ),
            (
                "deep/def.ts",
                "export function far() {}\nexport function near() {}\n",
            ),
            ("deep/h1.ts", "export * from './def';\n"),
            ("deep/h2.ts", "export * from './h1';\n"),
            ("deep/h3.ts", "export * from './h2';\n"),
            ("deep/h4.ts", "export * from './h3';\n"),
            (
                "deep/h5.ts",
                "export { far } from './h4';\nexport * from './h4';\n",
            ),
            (
                "use.ts",
                "import { near as n } from './deep/h4';\nimport { far } from './deep/h5';\nimport { near } from './deep/h4';\nfunction go2() { far(); near(); n(); }\n",
            ),
        ]);
        // `near` is four hops from `h4`; `far` through `h5` is five.
        assert_eq!(rules, ["use.ts\t4\tnear\tdeep/def.ts\timport"], "{rules:?}");
        assert!(unresolved_names(&docs).contains(&"far"), "{docs:?}");
    }

    #[test]
    fn a_class_import_never_follows_re_exports_to_a_member_name() {
        let (_, rules) = reexport_project(&[
            ("util.ts", "export function create() {}\n"),
            ("foo.ts", "export class Foo { create() {} }\n"),
            (
                "barrel.ts",
                "export * from './util';\nexport * from './foo';\n",
            ),
            (
                "app.ts",
                "import { Foo } from './barrel';\nfunction go() { Foo.create(); }\n",
            ),
        ]);
        assert!(rules.is_empty(), "{rules:?}");
    }

    #[test]
    fn python_calls_through_a_package_link_to_the_submodule_that_defines_the_name() {
        let (docs, mut rules) = reexport_project(&[
            (
                "pkg/__init__.py",
                "from .sub import Name as Name
from .util import *
from .deep import Alias as Renamed
",
            ),
            (
                "pkg/sub.py",
                "class Name:
    pass
",
            ),
            (
                "pkg/util.py",
                "__all__ = [\"slug\"]

def slug():
    pass

def hidden():
    pass
",
            ),
            (
                "pkg/extra.py",
                "def hidden():
    pass
",
            ),
            (
                "pkg/deep.py",
                "def Alias():
    pass
",
            ),
            (
                "main.py",
                "import pkg
import pkg as p
from pkg import Name, slug, Renamed

def go():
    pkg.Name()
    p.Name()
    Name()
    slug()
    pkg.slug()
    Renamed()
    pkg.hidden()
",
            ),
        ]);
        rules.sort();
        assert_eq!(
            rules,
            [
                "main.py	10	slug	pkg/util.py	import",
                "main.py	11	Renamed	pkg/deep.py	import",
                "main.py	6	Name	pkg/sub.py	import",
                "main.py	7	Name	pkg/sub.py	import",
                "main.py	8	Name	pkg/sub.py	import",
                "main.py	9	slug	pkg/util.py	import",
            ],
            "{rules:?}"
        );
        // `hidden` is not in the star-imported module's `__all__`: nothing links it.
        assert_eq!(unresolved_names(&docs), ["hidden"], "{docs:?}");
    }

    #[test]
    fn a_python_package_that_reaches_two_definitions_of_a_name_abstains() {
        let (_, rules) = reexport_project(&[
            (
                "pkg/__init__.py",
                "from .a import Dup
from .b import Dup
from .a import One
",
            ),
            (
                "pkg/a.py",
                "class Dup:
    pass

class One:
    pass
",
            ),
            (
                "pkg/b.py",
                "class Dup:
    pass
",
            ),
            (
                "main.py",
                "import pkg
from pkg import Dup, One

def go():
    pkg.Dup()
    Dup()
    pkg.One()
    One()
",
            ),
        ]);
        let mut rules = rules;
        rules.sort();
        assert_eq!(
            rules,
            [
                "main.py	7	One	pkg/a.py	import",
                "main.py	8	One	pkg/a.py	import",
            ],
            "{rules:?}"
        );
    }

    #[test]
    fn python_re_exports_stop_after_four_hops_and_survive_cycles() {
        let chain = |n: usize| -> Vec<(String, String)> {
            let mut v = vec![(
                "end.py".to_string(),
                "def target():
    pass
"
                .to_string(),
            )];
            for i in 0..n {
                let from = if i == 0 {
                    "end".to_string()
                } else {
                    format!("h{}", i - 1)
                };
                v.push((
                    format!("h{i}/__init__.py"),
                    format!(
                        "from {from} import target
from . import h{i}
"
                    ),
                ));
            }
            v
        };
        let run = |hops: usize| {
            let mut files = chain(hops);
            files.push((
                "main.py".into(),
                format!(
                    "from h{} import target

def go():
    target()
",
                    hops - 1
                ),
            ));
            let refs: Vec<(&str, &str)> = files
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            reexport_project(&refs).1
        };
        // main -> h3 -> h2 -> h1 -> h0 -> end: four hops past the module `main` imports.
        assert_eq!(run(4), ["main.py	4	target	end.py	import"]);
        assert!(run(6).is_empty(), "too far");
    }

    #[test]
    fn an_annotated_python_attribute_types_self_calls_even_when_two_classes_share_a_name() {
        let (docs, mut rules) = reexport_project(&[
            (
                "pkg/__init__.py",
                "from .app import App as App
",
            ),
            (
                "pkg/app.py",
                "class App:
    def run(self):
        pass
",
            ),
            (
                "pkg/sansio/app.py",
                "class App:
    def run(self):
        pass

    def stop(self):
        pass
",
            ),
            (
                "pkg/ctx.py",
                "from __future__ import annotations
import typing as t

if t.TYPE_CHECKING:
    from .app import App

class Ctx:
    def __init__(self, app: App, other, plain=None):
        self.app = app
        self.other = other
        self.made = App()

    def go(self):
        self.app.run()
        self.other.run()
        self.made.run()
        self.app.stop()
",
            ),
            (
                "main.py",
                "import pkg

def make():
    a = pkg.App()
    a.run()
    b = pkg.nothing()
    b.run()
",
            ),
        ]);
        rules.sort();
        assert_eq!(
            rules,
            [
                "main.py	4	App	pkg/app.py	import",
                "main.py	5	run	pkg/app.py	receiver_type",
                "pkg/ctx.py	11	App	pkg/app.py	import",
                "pkg/ctx.py	14	run	pkg/app.py	field_type",
                "pkg/ctx.py	16	run	pkg/app.py	field_type",
            ],
            "{rules:?}"
        );
        // `self.other` has no annotation, and `stop` is only on the other `App`: neither links.
        assert_eq!(
            unresolved_names(&docs),
            ["nothing", "run", "run", "stop"],
            "{docs:?}"
        );
    }

    #[test]
    fn a_python_class_is_the_one_its_import_names_when_the_name_is_defined_twice() {
        let (_, mut rules) = reexport_project(&[
            (
                "pkg/a.py",
                "class Box:
    def open(self):
        pass

class Lid(Box):
    pass
",
            ),
            (
                "pkg/b.py",
                "class Box:
    def open(self):
        pass

    def shut(self):
        self.open()
",
            ),
            (
                "main.py",
                "from pkg.a import Box, Lid

def go(b: Box, l: Lid):
    b.open()
    l.open()
",
            ),
        ]);
        rules.sort();
        assert_eq!(
            rules,
            [
                "main.py	4	open	pkg/a.py	receiver_type",
                "main.py	5	open	pkg/a.py	receiver_type",
                "pkg/b.py	6	open	pkg/b.py	receiver_type",
            ],
            "{rules:?}"
        );
    }

    #[test]
    fn python_locals_typed_by_a_constructor_or_an_annotation_link_through_the_package() {
        let (_, mut rules) = reexport_project(&[
            (
                "pkg/__init__.py",
                "from .box import Box as Box
",
            ),
            (
                "pkg/box.py",
                "class Box:
    def open(self):
        pass
",
            ),
            (
                "other/box.py",
                "class Box:
    def open(self):
        pass
",
            ),
            (
                "main.py",
                "import pkg
from pkg import Box

def go(p):
    a = Box()
    a.open()
    b: Box = p.get()
    b.open()
    c = p.get()
    c.open()
",
            ),
        ]);
        rules.sort();
        assert_eq!(
            rules,
            [
                "main.py	5	Box	pkg/box.py	import",
                "main.py	6	open	pkg/box.py	receiver_type",
                "main.py	8	open	pkg/box.py	receiver_type",
            ],
            "{rules:?}"
        ); // `c` has no declared type: line 10 stays unresolved
    }

    #[test]
    fn a_decorated_python_function_makes_the_calls_in_its_decorators() {
        let (docs, _) = reexport_project(&[(
            "m.py",
            "def deco(x):
    pass

def outer():
    @deco(1)
    def inner():
        pass
",
        )]);
        let inner = docs
            .iter()
            .flat_map(|d| &d.occurrences)
            .find(|o| o.roles & DEFINITION != 0 && o.symbol.contains("/inner:"))
            .unwrap();
        // The decorator is on line 5 (index 4): inside `inner`'s span, as in a compiler's index.
        assert_eq!(inner.enclosing.map(|e| e[0]), Some(4), "{inner:?}");
    }

    #[test]
    fn python_and_typescript_method_calls_link_through_the_receiver_type() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "store.py",
            "class Db:\n    def run(self):\n        pass\n\nclass Store:\n    def __init__(self):\n        self.db = Db()\n\n    def save(self) -> \"Db\":\n        self.db.run()\n        return self.db\n",
        );
        w(
            "other.py",
            "class Other:\n    def save(self):\n        pass\n\n    def run(self):\n        pass\n",
        );
        w(
            "main.py",
            "from store import Store\n\ndef main(o: Other, u):\n    s = Store()\n    s.save().run()\n    o.run()\n    u.save()\n    for s in []:\n        s.save()\n    v = [x.save() for x in []]\n",
        );
        w(
            "app.ts",
            "class Repo {\n  find(): Item { return new Item(); }\n}\nclass Item {\n  open() {}\n}\nclass Svc {\n  constructor(private repo: Repo) {}\n  async load(): Promise<Item> { return this.repo.find(); }\n  async go(r: Repo | null) {\n    this.repo.find().open();\n    (await this.load()).open();\n    const i = new Item();\n    i.open();\n    let j = r;\n    j.find();\n    for (const k of []) { k.open(); }\n  }\n}\n",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut typed: Vec<&str> = rules
            .iter()
            .map(String::as_str)
            .filter(|l| l.ends_with("receiver_type") || l.ends_with("field_type"))
            .collect();
        typed.sort();
        assert_eq!(
            typed,
            [
                "app.ts\t11\tfind\tapp.ts\tfield_type",
                "app.ts\t11\topen\tapp.ts\treceiver_type",
                "app.ts\t12\tload\tapp.ts\treceiver_type",
                "app.ts\t12\topen\tapp.ts\treceiver_type",
                "app.ts\t14\topen\tapp.ts\treceiver_type",
                "app.ts\t16\tfind\tapp.ts\treceiver_type",
                "app.ts\t9\tfind\tapp.ts\tfield_type",
                "main.py\t5\trun\tstore.py\treceiver_type",
                "main.py\t5\tsave\tstore.py\treceiver_type",
                "main.py\t6\trun\tother.py\treceiver_type",
                "store.py\t10\trun\tstore.py\tfield_type",
            ],
            "{rules:?}"
        ); // `u.save()` (no annotation), loop and comprehension variables: no link
    }

    #[test]
    fn class_field_types_resolve_self_and_this_calls_under_field_type() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "py_fields.py",
            "class Engine:
    def start(self):
        pass

class Logger:
    def log(self):
        pass

def make_engine() -> Engine:
    return Engine()

class BaseSvc:
    base_engine: Engine

class Svc(BaseSvc):
    declared: Engine
    def __init__(self, declared: Engine, logger: \"Logger\"):
        self.declared = declared
        self._logger = logger
        self._opt: Engine | None = None
        if declared:
            self._opt = Engine()
        self._made = make_engine()
        self._conflict = Engine()
        self._conflict = Logger()
        self._reassigned = Engine()

    def run(self):
        self.declared.start()
        self._logger.log()
        self._opt.start()
        self._made.start()
        self.base_engine.start()
        self._conflict.start()
        self._reassigned.start()

    def mutate(self):
        self._reassigned = Logger()
",
        );
        w(
            "ts_a.ts",
            "export interface Router {
  add(): void;
}
class App {
  router!: Router;
  go() {
    this.router.add();
  }
}
",
        );
        w(
            "ts_b.ts",
            "class Helper {
  run() {}
}
class Alt {
  run() {}
}
class App {
  private readonly helper: Helper;
  constructor(private readonly direct: Helper) {
    this.helper = direct;
    this.inferred = new Helper();
    this.conflict = new Helper();
  }
  go() {
    this.direct.run();
    this.helper.run();
    this.inferred.run();
    this.conflict.run();
  }
  reset() {
    this.conflict = new Alt();
  }
}
",
        );
        w(
            "FieldSvc.java",
            "class Repo {
  void save() {}
}
class AltRepo {
  void save() {}
}
class BaseJava {
  protected Repo inheritedRepo;
}
class FieldSvc extends BaseJava {
  FieldSvc() {
    this.ctorRepo = new Repo();
    this.badRepo = new Repo();
  }
  void go() {
    this.inheritedRepo.save();
    this.ctorRepo.save();
    this.badRepo.save();
  }
  void reset() {
    this.badRepo = new AltRepo();
  }
}
",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut field_links: Vec<&str> = rules
            .iter()
            .map(String::as_str)
            .filter(|l| l.ends_with("field_type"))
            .collect();
        field_links.sort();
        assert_eq!(
            field_links,
            [
                "FieldSvc.java\t16\tsave\tFieldSvc.java\tfield_type",
                "FieldSvc.java\t17\tsave\tFieldSvc.java\tfield_type",
                "py_fields.py\t29\tstart\tpy_fields.py\tfield_type",
                "py_fields.py\t30\tlog\tpy_fields.py\tfield_type",
                "py_fields.py\t31\tstart\tpy_fields.py\tfield_type",
                "py_fields.py\t32\tstart\tpy_fields.py\tfield_type",
                "py_fields.py\t33\tstart\tpy_fields.py\tfield_type",
                "ts_a.ts\t7\tadd\tts_a.ts\tfield_type",
                "ts_b.ts\t15\trun\tts_b.ts\tfield_type",
                "ts_b.ts\t16\trun\tts_b.ts\tfield_type",
                "ts_b.ts\t17\trun\tts_b.ts\tfield_type",
            ],
            "{rules:?}"
        ); // conflicting/reassigned fields (`_conflict`, `_reassigned`, `conflict`, `badRepo`) stay unlinked
    }

    #[test]
    fn a_local_takes_the_declared_return_type_of_the_one_function_it_calls() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "m.py",
            "class Base:
    def run(self):
        pass

class Db(Base):
    pass

class Other:
    def run(self):
        pass

def open_db() -> Db:
    return Db()

def untyped():
    return Db()

def twice() -> Db:
    pass

def twice() -> Other:
    pass

def go():
    a = open_db()
    a.run()
    b = untyped()
    b.run()
    c = twice()
    c.run()
    d = open_db()
    if a:
        d = Other()
    d.run()
    e = Db()
    e.run()
    f: Other = untyped()
    f.run()
",
        );
        w(
            "m.ts",
            "class Repo {
  find() {}
}
function makeRepo(): Repo { return new Repo(); }
async function loadRepo(): Promise<Repo> { return new Repo(); }
async function go(c: boolean) {
  const r = makeRepo();
  r.find();
  const q = await loadRepo();
  q.find();
  let s = makeRepo();
  if (c) { s = other(); }
  s.find();
}
",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut got: Vec<&str> = rules
            .iter()
            .map(String::as_str)
            .filter(|l| l.contains("	run	") || l.contains("	find	"))
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                "m.py	26	run	m.py	return_type",   // inherited from Base through Db
                "m.py	36	run	m.py	receiver_type", // `e = Db()` is a constructor, not a return type
                "m.py	38	run	m.py	receiver_type", // the annotation wins over the call
                "m.ts	10	find	m.ts	return_type",
                "m.ts	8	find	m.ts	return_type",
            ],
            "{rules:?}"
        ); // no return type, two definitions of `twice`, and a variable reassigned in an `if`: no link
    }

    #[test]
    fn java_overloads_are_told_apart_by_argument_count() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "A.java",
            "class Util {
  static void log(String a) {}
  static void log(String a, int b) {}
  static void same(int a) {}
  static void same(long a) {}
  static void rest(String... a) {}
  static void rest(String a, int b) {}
}
class Use {
  void go(Util u) {
    u.log(\"a\");
    u.log(\"a\", 1);
    u.same(1);
    u.rest(\"a\", 1);
  }
}
",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut typed: Vec<&str> = rules.iter().map(String::as_str).collect();
        typed.sort();
        // Two `same` of one arity and a varargs `rest` stay unlinked.
        assert_eq!(
            typed,
            [
                "A.java	11	log	A.java	receiver_type",
                "A.java	12	log	A.java	receiver_type"
            ],
            "{rules:?}"
        );
    }

    #[test]
    fn java_calls_reach_methods_inherited_from_a_superclass_or_interface() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "A.java",
            "interface Named {
  String name();
}
class Base implements Named {
  public String name() { return \"\"; }
  void open() {}
}
class Mid extends Base {}
class Child extends Mid {
  void go(Child c) {
    open();
    this.name();
    c.open();
  }
}
class Loose extends Elsewhere {
  void go() { open(); }
}
",
        );
        w(
            "B.java",
            "class Other {
  void open() {}
}
",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
        got.sort();
        // `Loose extends Elsewhere` (outside the project): its `open()` may be Elsewhere's, so no link.
        assert_eq!(
            got,
            [
                "A.java	11	open	A.java	receiver_type",
                "A.java	12	name	A.java	receiver_type",
                "A.java	13	open	A.java	receiver_type",
            ],
            "{rules:?}"
        );
    }

    #[test]
    fn python_and_typescript_calls_reach_inherited_methods() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "base.py",
            "class Base:
    def open(self):
        pass
",
        );
        w(
            "a.py",
            "from base import Base

class Child(Base):
    def go(self):
        self.open()

class Loose(Elsewhere):
    def go(self):
        self.open()
",
        );
        w(
            "base.ts",
            "export class Root { open() {} }
export interface Named { name(): string }
",
        );
        w(
            "b.ts",
            "import { Root, Named } from './base';
class Kid extends Root implements Named {
  name() { return ''; }
  go() { this.open(); }
}
class Fld extends Root {
  open: () => void = () => {};
  go() { this.open(); }
}
class Wild extends Elsewhere {
  go() { this.open(); }
}
",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
        got.sort();
        // `Loose` extends something outside the project: its `open()` may be that class's, so no link.
        assert_eq!(
            got,
            [
                "a.py	5	open	base.py	receiver_type",
                "b.ts	4	open	base.ts	receiver_type",
            ],
            "{got:?}"
        );
    }

    #[test]
    fn java_standard_library_imports_stay_outside_the_project() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("src/main/java/acme")).unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        // A project class named like `java.util.Set`, and a folder named `java` that must not make the import local.
        w(
            "src/main/java/acme/Set.java",
            "package acme;
class Set {
  void add(Object o) {}
}
",
        );
        w(
            "src/main/java/acme/C.java",
            "package acme;
import java.util.Set;
class C {
  private Set<String> s;
  void f() { s.add(\"x\"); }
}
",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        assert!(
            !rules.iter().any(|l| l.contains("receiver_type")),
            "{rules:?}"
        );
    }

    #[test]
    fn java_method_calls_link_through_the_receiver_type() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w(
            "A.java",
            "class Repo {\n  Item find() { return new Item(); }\n}\nclass Item {\n  void open() {}\n}\nclass Svc {\n  private Repo repo;\n  void go(Repo r, Object u) {\n    repo.find().open();\n    this.repo.find();\n    var i = new Item();\n    i.open();\n    r.find();\n    u.open();\n    for (Item k : items()) { k.open(); }\n    Runnable f = () -> r.find();\n  }\n}\n",
        );
        w(
            "B.java",
            "class Other {\n  void open() {}\n  Item find() { return null; }\n}\n",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut typed: Vec<&str> = rules
            .iter()
            .map(String::as_str)
            .filter(|l| l.ends_with("receiver_type") || l.ends_with("field_type"))
            .collect();
        typed.sort();
        assert_eq!(
            typed,
            [
                "A.java\t10\tfind\tA.java\tfield_type",
                "A.java\t10\topen\tA.java\treceiver_type",
                "A.java\t11\tfind\tA.java\tfield_type",
                "A.java\t13\topen\tA.java\treceiver_type",
                "A.java\t14\tfind\tA.java\treceiver_type",
                "A.java\t16\topen\tA.java\treceiver_type",
                "A.java\t17\tfind\tA.java\treceiver_type",
            ],
            "{rules:?}"
        ); // `u.open()` (Object): no link, though `Other.open` exists
    }

    #[test]
    fn a_rust_type_path_links_only_to_that_types_own_method() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("src")).unwrap();
        std::fs::write(
            t.path().join("src/lib.rs"),
            "#[derive(Default)]\npub struct ByteBuf;\npub struct Phase;\nimpl Default for Phase {\n    fn default() -> Self {\n        Phase\n    }\n}\nfn run() {\n    let a = ByteBuf::default();\n    let b = Phase::default();\n    default();\n}\n",
        )
        .unwrap();
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let typed: Vec<&str> = rules
            .iter()
            .map(String::as_str)
            .filter(|l| l.ends_with("type_path"))
            .collect();
        assert_eq!(
            typed,
            ["src/lib.rs\t11\tdefault\tsrc/lib.rs\ttype_path"],
            "{rules:?}"
        );
        // A bare `default()` is not `Phase::default`: no link.
        assert!(!rules.iter().any(|l| l.contains("\t12\t")), "{rules:?}");
    }

    #[test]
    fn rust_method_calls_link_through_the_receiver_type() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        w(
            "src/store.rs",
            "pub struct Db;\nimpl Db {\n    pub fn run(&self) {}\n}\npub struct Store {\n    db: Db,\n}\nimpl Store {\n    pub fn open() -> anyhow::Result<Self> {\n        todo!()\n    }\n    pub fn save(&self) {\n        self.db.run();\n    }\n}\n",
        );
        w(
            "src/other.rs",
            "pub struct Other;\nimpl Other {\n    pub fn save(&self) {}\n    pub fn run(&self) {}\n}\n",
        );
        w(
            "src/main.rs",
            "fn main() {\n    let s = Store::open().unwrap();\n    s.save();\n    let s = Store::open()?;\n    s.db.run();\n    let f = |s: Other| s.save();\n    let v = Vec::new();\n    v.save();\n}\n\nfn with(o: &Other) {\n    o.run();\n}\n",
        );
        let (_, _, rules) = parse(t.path(), "demo").unwrap();
        let mut got: Vec<&str> = rules
            .iter()
            .map(String::as_str)
            .filter(|l| l.ends_with("receiver_type"))
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                "src/main.rs\t12\trun\tsrc/other.rs\treceiver_type", // parameter `o: &Other`
                "src/main.rs\t3\tsave\tsrc/store.rs\treceiver_type", // `Store::open().unwrap()`
                "src/main.rs\t5\trun\tsrc/store.rs\treceiver_type", // shadowed `s`, `?`, then field `db: Db`
                "src/main.rs\t6\tsave\tsrc/other.rs\treceiver_type", // closure parameter `s: Other` (#413)
                "src/store.rs\t13\trun\tsrc/store.rs\treceiver_type", // `self.db`
            ],
            "{rules:?}"
        );
    }

    /// A Cargo workspace of three crates in a temp folder: two define a `Builder` (and an `Engine` in a module), one uses them.
    fn two_crate_workspace(user: &str) -> Vec<String> {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        for n in ["a", "b", "c"] {
            w(
                &format!("{n}/Cargo.toml"),
                &format!(
                    "[package]
name = \"{n}\"
"
                ),
            );
        }
        w(
            "a/src/lib.rs",
            "pub mod engine;
pub struct Builder;
impl Builder {
    pub fn new() -> Builder {
        Builder
    }
    pub fn build(&self) -> Engine {
        todo!()
    }
}
use crate::engine::Engine;
pub struct Wrapper;
impl Wrapper {
    pub fn wrap(&self) {}
}
",
        );
        w(
            "a/src/engine.rs",
            "pub struct Engine;
impl Engine {
    pub fn start(&self) {}
}
",
        );
        w(
            "c/src/lib.rs",
            "pub mod engine;
pub struct Builder;
impl Builder {
    pub fn new() -> Builder {
        Builder
    }
    pub fn build(&self) {}
}
",
        );
        w(
            "c/src/engine.rs",
            "pub struct Engine;
impl Engine {
    pub fn start(&self) {}
}
",
        );
        w("b/src/lib.rs", user);
        parse(t.path(), "demo").unwrap().2
    }

    #[test]
    fn a_rust_type_imported_from_a_workspace_crate_links_to_that_crates_method() {
        let rules = two_crate_workspace(
            "use a::Builder;
use a::engine::Engine;
fn run(b: &Builder, e: &Engine) {
    b.build();
    e.start();
    Builder::new().build().start();
    let x = Builder::new();
}
",
        );
        let mut got: Vec<&str> = rules
            .iter()
            .map(String::as_str)
            .filter(|l| l.starts_with("b/"))
            .collect();
        got.sort();
        // Both `a` and `c` define `Builder` and `Engine`: the `use` path says which, and `c`'s methods never join `a`'s.
        assert_eq!(
            got,
            [
                "b/src/lib.rs	4	build	a/src/lib.rs	receiver_type",
                "b/src/lib.rs	5	start	a/src/engine.rs	receiver_type",
                "b/src/lib.rs	6	build	a/src/lib.rs	receiver_type",
                "b/src/lib.rs	6	new	a/src/lib.rs	type_path",
                "b/src/lib.rs	6	start	a/src/engine.rs	receiver_type",
                "b/src/lib.rs	7	new	a/src/lib.rs	type_path",
            ],
            "{rules:?}"
        );
    }

    /// The (file, line) of each definition `name` and the calls `parse` linked, for a one-crate Rust fixture.
    fn rust_fixture(files: &[(&str, &str)]) -> (Vec<Document>, Vec<String>) {
        let t = tempfile::tempdir().unwrap();
        for (p, s) in files {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        }
        let (docs, _, rules) = parse(t.path(), "demo").unwrap();
        (docs, rules)
    }

    /// The line span (0-based) of the definition named `name` in `doc`, and whether it is marked a test.
    fn def_span(doc: &Document, name: &str) -> Option<([i32; 2], bool)> {
        let sym = doc.symbols.iter().find(|s| s.display_name == name)?;
        let o = doc
            .occurrences
            .iter()
            .find(|o| o.symbol == sym.symbol && o.roles & DEFINITION != 0)?;
        let e = o.enclosing?;
        Some(([e[0], e[2]], o.roles & TEST != 0))
    }

    const TEST_MACRO: &str = "macro_rules! t {
    ($name:ident, $f:expr) => {
        #[test]
        fn $name() {
            ($f)(Dir::new())
        }
    };
}
";

    #[test]
    fn a_closure_given_to_a_project_test_macro_is_a_function_with_calls_and_typed_receivers() {
        let src = format!(
            "{TEST_MACRO}pub struct Dir;
impl Dir {{
    pub fn new() -> Dir {{
        Dir
    }}
    pub fn create(&self) {{}}
}}
fn helper() {{}}
t!(case, |d: Dir| {{
    d.create();
    helper();
}});
fn after() {{
    helper();
}}
t!(quiet, || {{
    helper();
}});
t!(moved, move |d: Dir| {{
    d.create();
}});
"
        );
        let (docs, rules) = rust_fixture(&[("tests/t.rs", &src)]);
        let doc = &docs[0];
        assert_eq!(def_span(doc, "quiet"), Some(([23, 25], true)), "{doc:?}");
        assert_eq!(def_span(doc, "moved"), Some(([26, 28], true)), "{doc:?}");
        // `case` is defined at its name, spans the invocation (lines 17 to 20) and is a test.
        assert_eq!(def_span(doc, "case"), Some(([16, 19], true)), "{doc:?}");
        // No call of a function `t` is made by the macro's own name.
        assert!(doc.unresolved.is_empty(), "{:?}", doc.unresolved);
        let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
        got.sort();
        assert_eq!(
            got,
            [
                "tests/t.rs	18	create	tests/t.rs	receiver_type",
                "tests/t.rs	19	helper	tests/t.rs	same_file",
                "tests/t.rs	22	helper	tests/t.rs	same_file",
                "tests/t.rs	25	helper	tests/t.rs	same_file",
                "tests/t.rs	28	create	tests/t.rs	receiver_type",
            ],
            "{rules:?}"
        );
    }

    #[test]
    fn a_macro_the_project_does_not_define_or_without_a_closure_makes_no_function() {
        let src = format!(
            "{TEST_MACRO}macro_rules! plain {{
    ($name:ident, $f:expr) => {{
        const $name: u32 = 0;
    }};
}}
pub struct Dir;
impl Dir {{
    pub fn create(&self) {{}}
}}
fn helper() {{}}
other!(outside, |d: Dir| {{
    d.create();
    helper();
}});
plain!(plain_one, |d: Dir| {{
    helper();
}});
t!(not_a_closure, make);
t!(two, |d: Dir| {{ helper(); }}, 1);
"
        );
        let (docs, rules) = rust_fixture(&[("tests/t.rs", &src)]);
        for name in ["outside", "plain_one", "not_a_closure", "two"] {
            assert_eq!(def_span(&docs[0], name), None, "{name}: {docs:?}");
        }
        // The closure's calls have no caller: the old macro-argument links stay what they were.
        assert!(!rules.iter().any(|l| l.contains("create")), "{rules:?}");
    }

    #[test]
    fn a_test_macro_defined_in_another_file_or_twice_with_other_shapes() {
        let (docs, _) = rust_fixture(&[
            ("tests/macros.rs", TEST_MACRO),
            (
                "tests/a.rs",
                "t!(far, |d: Dir| { run(); });
fn run() {}
",
            ),
        ]);
        let a = docs.iter().find(|d| d.path == "tests/a.rs").unwrap();
        assert_eq!(def_span(a, "far"), Some(([0, 0], true)), "{a:?}");
        // The name `t` is also a macro that is not a test wrapper elsewhere: neither definition is trusted.
        let (docs, _) = rust_fixture(&[
            ("tests/macros.rs", TEST_MACRO),
            (
                "tests/other.rs",
                "macro_rules! t { () => {}; }
",
            ),
            (
                "tests/a.rs",
                "t!(far, |d: Dir| { run(); });
fn run() {}
",
            ),
        ]);
        let a = docs.iter().find(|d| d.path == "tests/a.rs").unwrap();
        assert_eq!(def_span(a, "far"), None, "{a:?}");
    }

    #[test]
    fn tuple_structs_and_enum_variants_are_callees_through_their_type() {
        let (docs, rules) = rust_fixture(&[
            (
                "Cargo.toml",
                "[package]
name = \"demo\"
",
            ),
            (
                "src/lib.rs",
                "pub struct W(u32);
pub enum E {
    A(u8),
    Unit,
    Named { x: u8 },
}
pub struct Error;
pub enum Kind {
    Error(String),
}
fn run() {
    W(1);
    E::A(1);
    Kind::Error(String::new());
    let _ = Error;
}
",
            ),
            (
                "src/user.rs",
                "use crate::{E, Kind};
fn go() {
    E::A(2);
    Kind::Error(String::new());
}
",
            ),
            (
                "src/dep.rs",
                "use dependency::{E, Kind};
use std::io::Error;
fn go() {
    E::A(2);
    Kind::Error(String::new());
    Error::new();
}
",
            ),
        ]);
        let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
        got.sort();
        // `W(1)` was already a call of the struct; `E::A(1)` reaches the variant, not the unit or struct-like ones, and a
        // variant called `Error` does not make the struct `Error` ambiguous. Types a dependency or `std` provides, under the
        // same names, stay outside the project (src/dep.rs).
        assert_eq!(
            got,
            [
                "src/lib.rs	12	W	src/lib.rs	same_file",
                "src/lib.rs	13	A	src/lib.rs	type_path",
                "src/lib.rs	14	Error	src/lib.rs	type_path",
                "src/user.rs	3	A	src/lib.rs	type_path",
                "src/user.rs	4	Error	src/lib.rs	type_path",
            ],
            "{rules:?}"
        );
        let lib = docs.iter().find(|d| d.path == "src/lib.rs").unwrap();
        let names: Vec<&str> = lib
            .symbols
            .iter()
            .map(|s| s.display_name.as_str())
            .collect();
        assert!(
            names.contains(&"A") && !names.contains(&"Unit") && !names.contains(&"x"),
            "{names:?}"
        );
    }

    #[test]
    fn a_rust_type_from_a_dependency_never_binds_to_a_project_type_of_that_name() {
        // `Wrapper` is defined once in the project (crate `a`); `other` is not a workspace crate, nor is `std`.
        let rules = two_crate_workspace(
            "use other::{Builder, Wrapper};
use std::fmt::Engine;
fn run(b: &Builder, w: &Wrapper, e: &Engine, q: &other::Wrapper) {
    b.build();
    w.wrap();
    e.start();
    q.wrap();
    Wrapper::new();
}
",
        );
        assert!(!rules.iter().any(|l| l.starts_with("b/")), "{rules:?}");
    }

    #[test]
    fn a_rust_import_links_only_when_its_path_names_one_type() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        w(
            "a/Cargo.toml",
            "[package]
name = \"a\"
",
        );
        w(
            "b/Cargo.toml",
            "[package]
name = \"b\"
",
        );
        w(
            "a/src/lib.rs",
            "pub mod x;
pub mod y;
",
        );
        for m in ["x", "y"] {
            w(
                &format!("a/src/{m}.rs"),
                "pub struct Item;
impl Item {
    pub fn go(&self) {}
}
",
            );
        }
        let run = "fn run(i: &Item) {
    i.go();
}
";
        // Two `Item` in the crate and the path stops at the crate root: no link.
        w(
            "b/src/one.rs",
            &format!(
                "use a::Item;
{run}"
            ),
        );
        // The module names one of them.
        w(
            "b/src/two.rs",
            &format!(
                "use a::y::Item;
{run}"
            ),
        );
        // The same name imported from two modules of one file has no single identity.
        w(
            "b/src/three.rs",
            &format!(
                "use a::x::Item;
{run}mod m {{
    use a::y::Item;
}}
"
            ),
        );
        let rules = parse(t.path(), "demo").unwrap().2;
        assert_eq!(
            rules,
            ["b/src/two.rs	3	go	a/src/y.rs	receiver_type"],
            "{rules:?}"
        );
    }

    #[test]
    fn a_rust_alias_does_not_borrow_the_name_of_another_type() {
        // `Builder` here is `a::Wrapper`: it must not link to `a::Builder::build`.
        let rules = two_crate_workspace(
            "use a::Wrapper as Builder;
fn run(b: &Builder) {
    b.build();
}
",
        );
        assert!(!rules.iter().any(|l| l.starts_with("b/")), "{rules:?}");
    }

    #[test]
    fn a_rust_trait_default_method_links_through_the_type_that_implements_it() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("src")).unwrap();
        let src = [
            "use dep::Tr;",                                           // 1
            "pub trait Shape {",                                      // 2
            "    fn area(&self) -> u32;",                             // 3
            "    fn describe(&self) {}",                              // 4
            "    fn label(&self) {}",                                 // 5
            "}",                                                      // 6
            "pub trait Named: Shape {",                               // 7
            "    fn name(&self) {}",                                  // 8
            "}",                                                      // 9
            "pub struct Sq;",                                         // 10
            "impl Shape for Sq {",                                    // 11
            "    fn area(&self) -> u32 { 1 }",                        // 12
            "    fn label(&self) {}",                                 // 13
            "}",                                                      // 14
            "impl Named for Sq {}",                                   // 15
            "pub struct Circle;",                                     // 16
            "impl Shape for Circle {",                                // 17
            "    fn area(&self) -> u32 { 2 }",                        // 18
            "}",                                                      // 19
            "pub struct Other;",                                      // 20
            "impl Tr for Other {}",                                   // 21
            "fn run(s: &Sq, c: &Circle, n: &dyn Named, o: &Other) {", // 22
            "    s.describe();",                                      // 23
            "    s.label();",                                         // 24
            "    c.label();",                                         // 25
            "    s.name();",                                          // 26
            "    n.describe();",                                      // 27
            "    o.describe();",                                      // 28
            "}",                                                      // 29
        ]
        .join(
            "
",
        );
        std::fs::write(t.path().join("src/lib.rs"), src).unwrap();
        let (docs, _, rules) = parse(t.path(), "demo").unwrap();
        let mut links: Vec<(i32, String)> = docs[0]
            .occurrences
            .iter()
            .filter(|o| o.roles == 0 && o.range[0] >= 22)
            .map(|o| {
                let at = o.symbol.rsplit_once('/').unwrap().1;
                (o.range[0] + 1, at.trim_end_matches("().").to_string())
            })
            .collect();
        links.sort();
        // `describe` and `name` are defaults of the traits `Sq` implements (`Named: Shape` for `n`); `Sq`'s own `label` (line
        // 13, 0-based 12) wins over the default `Circle` inherits (line 5); `Other` implements a dependency's trait: no link.
        let want: Vec<(i32, String)> = [
            (23, "describe:3"),
            (24, "label:12"),
            (25, "label:4"),
            (26, "name:7"),
            (27, "describe:3"),
        ]
        .map(|(l, s)| (l, s.to_string()))
        .into();
        assert_eq!(links, want, "{rules:?}");
    }

    #[test]
    fn unresolved_candidates_list_the_nearest_definitions_first() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        // Six crates sort before `z` and define `build`; so do two files of `z`. Cut at five by path, `z` would not show.
        for n in 1..=6 {
            w(
                &format!("a{n}/Cargo.toml"),
                &format!(
                    "[package]
name = \"a{n}\"
"
                ),
            );
            w(
                &format!("a{n}/src/lib.rs"),
                "pub fn build() {}
",
            );
        }
        w(
            "z/Cargo.toml",
            "[package]
name = \"z\"
",
        );
        w(
            "z/src/lib.rs",
            "fn build() {}
fn run(x: Foo) {
    x.build();
}
",
        );
        w(
            "z/src/other.rs",
            "pub fn build() {}
",
        );
        let (docs, _, _) = parse(t.path(), "demo").unwrap();
        let doc = docs.iter().find(|d| d.path == "z/src/lib.rs").unwrap();
        let [u] = &doc.unresolved[..] else {
            panic!("{:?}", doc.unresolved.len());
        };
        assert_eq!(
            u.candidates,
            [
                "z/src/lib.rs:1",
                "z/src/other.rs:1",
                "a1/src/lib.rs:1",
                "a2/src/lib.rs:1",
                "a3/src/lib.rs:1"
            ],
        );
    }

    #[test]
    fn receiver_tables_abstain_on_ambiguous_and_external_types_and_follow_custom_returns() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| std::fs::write(t.path().join(p), s).unwrap();
        w("a.rs", "struct Same; impl Same { fn save(&self) {} }");
        w("b.rs", "struct Same; impl Same { fn other(&self) {} }");
        w(
            "store.rs",
            "struct Store; impl Store { fn save(&self) {} fn clone(&self) -> Other { todo!() } } struct Other; impl Other { fn save(&self) {} }",
        );
        w(
            "caller.rs",
            "use dependency::Store; fn f(s: &Store, x: &Same) { s.save(); x.save(); } fn g(s: &dependency::Other) { s.save(); }",
        );
        w("custom.rs", "fn f(s: &Store) { s.clone().save(); }");
        w(
            "unknown.rs",
            "struct Unknown; impl Unknown { fn save(&self) {} } fn f(s: &Unknown) { s.borrow().save(); }",
        );
        let (_, _, rules) = parse(t.path(), "fixture").unwrap();
        let typed: Vec<_> = rules
            .iter()
            .filter(|r| r.ends_with("receiver_type"))
            .collect();
        assert_eq!(typed.len(), 2, "{rules:?}");
        assert!(
            typed
                .iter()
                .any(|r| r.starts_with("custom.rs\t1\tsave\tstore.rs")),
            "{rules:?}"
        );
        assert!(
            typed
                .iter()
                .any(|r| r.starts_with("custom.rs\t1\tclone\tstore.rs")),
            "{rules:?}"
        );
    }

    #[test]
    fn ignore_walker_honors_gitignore_skips_build_dirs_and_sorts() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join(".gitignore"), "ignored_dir/\n*.gen.rs\n").unwrap();
        std::fs::create_dir_all(t.path().join("src")).unwrap();
        std::fs::create_dir_all(t.path().join("ignored_dir")).unwrap();
        std::fs::create_dir_all(t.path().join("target")).unwrap();
        std::fs::create_dir_all(t.path().join(".hidden_cache")).unwrap();
        std::fs::write(t.path().join("src/b.rs"), "fn b() {}").unwrap();
        std::fs::write(t.path().join("src/a.rs"), "fn a() {}").unwrap();
        std::fs::write(t.path().join("src/out.gen.rs"), "fn g() {}").unwrap();
        std::fs::write(t.path().join("ignored_dir/x.rs"), "fn x() {}").unwrap();
        std::fs::write(t.path().join("target/t.rs"), "fn t() {}").unwrap();
        std::fs::write(t.path().join(".hidden_cache/h.rs"), "fn h() {}").unwrap();

        let files = walk_candidates(t.path());
        assert_eq!(files, vec![".gitignore", "src/a.rs", "src/b.rs"]);
    }

    #[test]
    fn strip_jsonc_removes_comments_and_trailing_commas_safely() {
        let raw = "\u{feff}{\n  // line comment with \"quotes\"\n  \"url\": \"https://example.com/a//b/*c*/\", /* block\n  comment */\n  \"arr\": [1, 2, ],\n  \"escaped\": \"a\\\"b, }\",\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": { \"@/*\": [\"src/*\", ], },\n  },\n}\n";
        let cleaned = strip_jsonc(raw);
        let v: serde_json::Value = serde_json::from_str(&cleaned).expect(&cleaned);
        assert_eq!(v["url"], "https://example.com/a//b/*c*/");
        assert_eq!(v["arr"], serde_json::json!([1, 2]));
        assert_eq!(v["escaped"], "a\"b, }");
        assert_eq!(v["compilerOptions"]["paths"]["@/*"][0], "src/*");
    }

    #[test]
    fn tsconfig_and_jsconfig_path_aliases_resolve_local_imports() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        w(
            "tsconfig.base.json",
            "// shared base\n{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@shared/*\": [\"shared/*\", ],\n      \"@utils\": [\"src/utils/index.ts\"],\n    },\n  },\n}\n",
        );
        w(
            "tsconfig.json",
            "{\n  \"extends\": \"./tsconfig.base.json\",\n  \"compilerOptions\": {\n    /* local aliases */\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@/*\": [\"src/*\"],\n      \"@shared/*\": [\"shared/*\"],\n      \"@utils\": [\"src/utils/index.ts\"],\n    },\n  },\n}\n",
        );
        w(
            "src/lib/math.ts",
            "export function add(a: number, b: number): number { return a + b; }\n",
        );
        w(
            "src/utils/index.ts",
            "export function fmt(n: number): string { return String(n); }\n",
        );
        w(
            "shared/core.ts",
            "export function ping(): number { return 1; }\n",
        );
        w(
            "src/app.ts",
            "import { add } from '@/lib/math';\nimport { fmt } from '@utils';\nimport { ping } from '@shared/core.js';\nimport { ext } from '@scope/real-pkg';\nimport { helper } from 'src/lib/helper';\nexport function run() { return fmt(add(ping(), helper())) + ext(); }\n",
        );
        w(
            "src/lib/helper.ts",
            "export function helper() { return 2; }\n",
        );

        // Nested subproject using jsconfig.json with its own baseUrl + paths.
        w(
            "apps/web/jsconfig.json",
            "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"~/*\": [\"lib/*\"] } } }",
        );
        w(
            "apps/web/lib/greet.js",
            "export function greet() { return 'hi'; }\n",
        );
        w(
            "apps/web/pages/home.js",
            "import { greet } from '~/greet';\nexport function page() { return greet(); }\n",
        );

        // Nested subproject inheriting paths via `extends`.
        w(
            "apps/inherited/tsconfig.json",
            "{ \"extends\": \"../../tsconfig.base.json\" }\n",
        );
        w(
            "apps/inherited/index.ts",
            "import { ping } from '@shared/core';\nexport function runInherited() { return ping(); }\n",
        );

        let (docs, _, rules) = parse(t.path(), "demo").unwrap();
        let mut got: Vec<&str> = rules.iter().map(String::as_str).collect();
        got.sort();
        assert_eq!(
            got,
            [
                "apps/inherited/index.ts\t2\tping\tshared/core.ts\timport",
                "apps/web/pages/home.js\t2\tgreet\tapps/web/lib/greet.js\timport",
                "src/app.ts\t6\tadd\tsrc/lib/math.ts\timport",
                "src/app.ts\t6\tfmt\tsrc/utils/index.ts\timport",
                "src/app.ts\t6\thelper\tsrc/lib/helper.ts\timport",
                "src/app.ts\t6\tping\tshared/core.ts\timport",
            ],
            "{rules:?}"
        );

        // External scoped npm package stays in outside occurrences, while resolved aliases do not.
        let app_doc = docs.iter().find(|d| d.path == "src/app.ts").unwrap();
        let outside_syms: Vec<&str> = app_doc
            .occurrences
            .iter()
            .filter(|o| o.symbol.starts_with("treesitter pkg "))
            .map(|o| o.symbol.as_str())
            .collect();
        assert_eq!(outside_syms, ["treesitter pkg @scope/real-pkg . ext."]);

        let counts = import_counts(t.path());
        assert!(
            counts
                .iter()
                .any(|((l, p), _)| *l == "javascript" && p == "@scope/real-pkg"),
            "{counts:?}"
        );
        assert!(
            !counts.iter().any(|((_, p), _)| p.starts_with("@shared")),
            "{counts:?}"
        );
    }

    #[test]
    fn rust_test_definitions_mark_test_role_without_false_positives() {
        let t = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let f = t.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        w(
            "src/lib.rs",
            r#"pub fn prod_top() {}
#[cfg(not(test))]
pub fn prod_not_test() {}
#[cfg(any(test, feature = "bench"))]
pub fn prod_any_test() {}
#[cfg_attr(test, allow(dead_code))]
pub fn prod_cfg_attr() {}
#[cfg(feature = "test")]
pub fn prod_feature_test() {}
#[test]
fn unit_top() {}
#[tokio::test(flavor = "multi_thread")]
async fn async_unit() {}
#[cfg(test)]
fn cfg_test_helper() {}
#[cfg(test)]
mod tests {
    fn in_tests_mod() {}
}
#[cfg(all(unix, test))]
mod custom_suite {
    fn in_custom_suite() {}
}
"#,
        );
        w(
            "src/inner_test.rs",
            "#![cfg(test)]\nfn inner_attr_helper() {}\n",
        );

        let (docs, _, _) = parse(t.path(), "demo").unwrap();
        let mut marked: Vec<(String, String, bool)> = docs
            .iter()
            .flat_map(|d| {
                d.occurrences
                    .iter()
                    .filter(|o| o.roles & DEFINITION != 0 && o.symbol.ends_with("()."))
                    .filter_map(|o| {
                        let name = d
                            .symbols
                            .iter()
                            .find(|s| s.symbol == o.symbol)?
                            .display_name
                            .clone();
                        Some((d.path.clone(), name, o.roles & TEST != 0))
                    })
            })
            .collect();
        marked.sort();
        assert_eq!(
            marked,
            [
                ("src/inner_test.rs".into(), "inner_attr_helper".into(), true),
                ("src/lib.rs".into(), "async_unit".into(), true),
                ("src/lib.rs".into(), "cfg_test_helper".into(), true),
                ("src/lib.rs".into(), "in_custom_suite".into(), true),
                ("src/lib.rs".into(), "in_tests_mod".into(), true),
                ("src/lib.rs".into(), "prod_any_test".into(), false),
                ("src/lib.rs".into(), "prod_cfg_attr".into(), false),
                ("src/lib.rs".into(), "prod_feature_test".into(), false),
                ("src/lib.rs".into(), "prod_not_test".into(), false),
                ("src/lib.rs".into(), "prod_top".into(), false),
                ("src/lib.rs".into(), "unit_top".into(), true),
            ],
            "{marked:?}"
        );
    }

    #[test]
    fn generic_arg_rejects_close_before_open_without_panicking() {
        for t in [">::Box<", ">::Result<", "><", ">", "<", "Box<", "Box>"] {
            assert_eq!(generic_arg(t), None, "{t:?}");
            assert_eq!(unwrap_ty(&t.replace("Box", "Option")), None, "{t:?}");
            let _ = head(t); // must not panic
        }
        assert_eq!(head(">::Box<"), "Box");
        assert_eq!(generic_arg("Result<Store, E>"), Some("Store"));
        assert_eq!(head("Box<Arc<Store>>"), "Store");
    }

    #[test]
    fn cfg_expr_depth_is_bounded_and_fails_closed() {
        let nest = |n: usize| format!("{}test{}", "all(".repeat(n), ")".repeat(n));
        assert!(cfg_expr_requires_test(&nest(1)));
        assert!(cfg_expr_requires_test(&nest(MAX_CFG_DEPTH)));
        assert!(!cfg_expr_requires_test(&nest(MAX_CFG_DEPTH + 1)));
        // Deep enough to overflow the thread stack if recursion were unbounded.
        assert!(!cfg_expr_requires_test(&nest(100_000)));
    }

    #[test]
    fn deeply_nested_cfg_attribute_does_not_overflow_the_index() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("src")).unwrap();
        let n = 20_000;
        std::fs::write(
            t.path().join("src/lib.rs"),
            format!(
                "#[cfg({}test{})]\nfn deep() {{}}\n",
                "all(".repeat(n),
                ")".repeat(n)
            ),
        )
        .unwrap();
        assert!(parse(t.path(), "demo").is_ok());
    }

    #[test]
    fn git_listed_and_parse_reject_symlinks_and_reparse_points() {
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside");
        let repo = t.path().join("repo");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            outside.join("secret.rs"),
            "use leaked_dep::Client;\npub fn leaked_outside_secret() {}\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/ok.rs"),
            "use safe_dep::Thing;\npub fn safe_local_fn() {}\n",
        )
        .unwrap();

        let init = footnote_core::git_command(&repo)
            .unwrap()
            .arg("init")
            .output();
        assert!(init.is_ok_and(|o| o.status.success()), "git init failed");
        let _ = footnote_core::git_command(&repo)
            .unwrap()
            .args(["add", "src/ok.rs"])
            .output();

        // Directory junction (works unprivileged on Windows) or directory symlink (Unix)
        // plus file symlink when supported by the host OS.
        let linked_dir = repo.join("src").join("linked_dir");
        let linked_dir_ok = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&linked_dir)
                    .arg(&outside)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &linked_dir).is_ok()
            }
        };
        assert!(linked_dir_ok, "creating linked directory failed");

        let linked_file = repo.join("src").join("leak.rs");
        let file_linked = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(outside.join("secret.rs"), &linked_file).is_ok()
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(outside.join("secret.rs"), &linked_file).is_ok()
            }
        };
        if file_linked {
            let _ = footnote_core::git_command(&repo)
                .unwrap()
                .args(["add", "src/leak.rs"])
                .output();
        }

        let found = listed(&repo);
        assert_eq!(found, vec!["src/ok.rs"], "listed leaked links: {found:?}");

        let (docs, _, _) = parse(&repo, "demo").unwrap();
        let doc_paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(doc_paths, vec!["src/ok.rs"]);
        assert!(
            !docs
                .iter()
                .flat_map(|d| d.symbols.iter())
                .any(|s| s.display_name == "leaked_outside_secret")
        );

        let pkgs: Vec<String> = import_counts(&repo)
            .into_iter()
            .map(|((_, p), _)| p)
            .collect();
        assert!(pkgs.contains(&"safe_dep".to_string()), "{pkgs:?}");
        assert!(!pkgs.contains(&"leaked_dep".to_string()), "{pkgs:?}");

        #[cfg(windows)]
        let _ = std::fs::remove_dir(&linked_dir);
    }

    /// Write `files` under a temp dir and parse it: the symbol names per file and the links (`file line name target rule`).
    fn c_project(files: &[(&str, &str)]) -> (Vec<(String, Vec<String>)>, Vec<String>) {
        let t = tempfile::tempdir().unwrap();
        for (p, s) in files {
            let at = t.path().join(p);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, s).unwrap();
        }
        let (docs, _, mut rules) = parse(t.path(), "demo").unwrap();
        rules.sort();
        let syms = docs
            .into_iter()
            .map(|d| {
                (
                    d.path,
                    d.symbols.into_iter().map(|s| s.display_name).collect(),
                )
            })
            .collect();
        (syms, rules)
    }

    #[test]
    fn c_bare_calls_link_by_scope_and_abstain_when_unsure() {
        let (_, rules) = c_project(&[
            (
                "util.h",
                "static inline int twice(int x) { return x * 2; }\nint shared(int x);\n",
            ),
            (
                "a.c",
                "#include \"util.h\"
static int local(int x) { return x; }
int shared(int x) { return local(x) + twice(x); }
int clash(int x) { return x; }
",
            ),
            (
                "c.c",
                "int third(int x) { return clash(x); }
",
            ),
            (
                "b.c",
                "#include \"util.h\"
static int local(int x) { return x + 1; }
int clash(int x) { return x + 2; }
int use(int x, int (*local_cb)(int)) {
    int unseen = 0;
    return local(x) + shared(x) + twice(x) + clash(x) + local_cb(x) + printf(\"%d\", unseen);
}
",
            ),
        ]);
        assert_eq!(
            rules,
            [
                "a.c\t3\tlocal\ta.c\tsame_file",
                "a.c\t3\ttwice\tutil.h\tincluded",
                "b.c\t6\tclash\tb.c\tsame_file",
                "b.c\t6\tlocal\tb.c\tsame_file",
                "b.c\t6\tshared\ta.c\texternal",
                "b.c\t6\ttwice\tutil.h\tincluded",
                // The prototype in the header is a reference from the header, to the one definition.
                "util.h\t2\tshared\ta.c\texternal",
            ],
            "{rules:?}"
        ); // `clash` is defined twice and `third` sees neither, `local_cb` is a parameter, `printf` is outside the project
    }

    #[test]
    fn c_function_like_macros_are_definitions_and_lose_to_functions() {
        let (syms, rules) = c_project(&[
            (
                "m.h",
                "#define CHECK(x) ((x) ? 0 : fail())
#define both(x) ((x) + 1)
int fail(void);
",
            ),
            (
                "m.c",
                "#include \"m.h\"
int both(int x) { return x; }
int fail(void) { return 1; }
int run(int v) { return CHECK(v) + both(v); }
",
            ),
        ]);
        let m = syms.iter().find(|s| s.0 == "m.h").unwrap();
        assert_eq!(m.1, ["CHECK", "both"], "{syms:?}");
        assert!(
            rules.contains(&"m.c\t4\tCHECK\tm.h\tmacro_included".to_string()),
            "{rules:?}"
        );
        assert!(
            rules.contains(&"m.c\t4\tboth\tm.c\tsame_file".to_string()),
            "{rules:?}"
        );
    }

    #[test]
    fn c_definitions_survive_macros_in_the_head_and_unreadable_bodies() {
        let (syms, rules) = c_project(&[(
            "z.c",
            "int ZEXPORT inflateEnd(z_streamp strm) { return helper(strm); }
LUA_API int (lua_gettop) (lua_State *L) { return helper(L); }
char *(*pick(int n))(int) { return helper_fn; }
int ZEXPORT broken(int x) {
    switch (x) {
        if (x) {
            helper(x);
        }
        else
    } while (--x);
    }
    Note: not C at all
}
int ZEXPORT after(int y) {
    if (y) {
        return helper(y);
    }
    else if (y > 1) {
        return 2;
    }
    return 0;
}
int helper(int h) { return h; }
",
        )]);
        let names = &syms[0].1;
        for want in [
            "inflateEnd",
            "lua_gettop",
            "pick",
            "broken",
            "after",
            "helper",
        ] {
            assert!(names.contains(&want.to_string()), "{want} in {names:?}");
        }
        assert!(!names.iter().any(|n| n == "if" || n == "else"), "{names:?}");
        // `after` follows the unreadable body, and the call inside it still has a caller to be linked from.
        assert!(
            rules.iter().any(|r| r.starts_with("z.c\t16\thelper\tz.c")),
            "{rules:?}"
        );
    }

    #[test]
    fn c_function_pointer_members_are_call_targets() {
        let (syms, rules) = c_project(&[
            (
                "s.h",
                "typedef void *(*alloc_fn)(void *ud, unsigned n);
struct ops {
    int (*read)(struct ops *self, char *buf);
    alloc_fn alloc;
    int (*dup)(int);
    int name;
};
struct other { int (*dup)(int); };
",
            ),
            (
                "s.c",
                "#include \"s.h\"
int run(struct ops *o, char *b) {
    o->alloc(0, 4);
    o->dup(1);
    return o->read(o, b);
}
",
            ),
        ]);
        let h = syms.iter().find(|s| s.0 == "s.h").unwrap();
        for want in ["read", "alloc", "dup"] {
            assert!(h.1.contains(&want.to_string()), "{want} in {:?}", h.1);
        }
        assert!(!h.1.contains(&"name".to_string()), "{:?}", h.1);
        // `dup` is a member of two structs, so it is not decided.
        assert_eq!(
            rules,
            [
                "s.c\t3\talloc\ts.h\tfn_pointer_member",
                "s.c\t5\tread\ts.h\tfn_pointer_member"
            ],
            "{rules:?}"
        );
    }

    #[test]
    fn c_header_beside_cpp_sources_is_not_read_as_c() {
        let (syms, _) = c_project(&[
            ("lib/api.h", "int api(void);\nint api(void) { return 1; }\n"),
            ("cxx/api.h", "class A { public: int f(); };\n"),
            ("cxx/a.cpp", "int main() { return 0; }\n"),
        ]);
        let paths: Vec<&str> = syms.iter().map(|s| s.0.as_str()).collect();
        assert!(paths.contains(&"lib/api.h"), "{paths:?}");
        assert!(!paths.contains(&"cxx/api.h"), "{paths:?}");
    }

    #[test]
    fn cobol_calls_link_to_labels_of_their_program_and_to_programs() {
        let (syms, rules) = c_project(&[
            (
                "app/main.cbl",
                "       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAIN.
       PROCEDURE DIVISION.
       Start-It.
           PERFORM WORK THRU WORK-EXIT
           PERFORM work
           CALL 'SUB' USING X
           CALL 'ELSEWHERE'
           CALL WS-DYN
           GO TO FINISH.
       WORK.
           PERFORM FINISH.
       WORK-EXIT.
           EXIT.
       FINISH.
           GOBACK.
",
            ),
            (
                "app/SUB.CBL",
                "       PROGRAM-ID. SUB.
       PROCEDURE DIVISION.
       FINISH.
           EXIT PROGRAM.
",
            ),
            (
                "app/cpy/DATA.cpy",
                "       01  WS-REC.
           05 A PIC X.
",
            ),
        ]);
        let m = syms.iter().find(|s| s.0 == "app/main.cbl").unwrap();
        assert_eq!(m.1, ["MAIN", "Start-It", "WORK", "WORK-EXIT", "FINISH"]);
        assert_eq!(
            rules,
            [
                "app/main.cbl	10	FINISH	app/main.cbl	label",
                "app/main.cbl	12	FINISH	app/main.cbl	label",
                "app/main.cbl	5	WORK	app/main.cbl	label",
                "app/main.cbl	6	work	app/main.cbl	label",
                "app/main.cbl	7	SUB	app/SUB.CBL	program",
            ],
            "{rules:?}"
        ); // `FINISH` of `SUB` is another program's label; 'ELSEWHERE' is outside the project; `WS-DYN` is dynamic
    }
    /// The unresolved report of a project: (file, name) pairs.
    fn unresolved_of(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let t = tempfile::tempdir().unwrap();
        for (p, s) in files {
            let at = t.path().join(p);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, s).unwrap();
        }
        let (docs, _, _) = parse(t.path(), "demo").unwrap();
        let mut out: Vec<(String, String)> = docs
            .iter()
            .flat_map(|d| {
                d.unresolved
                    .iter()
                    .map(|u| (d.path.clone(), u.name.clone()))
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn cobol_copy_and_sql_include_link_to_the_copybook_file() {
        let prog = |name: &str, body: &str| {
            format!(
                "       IDENTIFICATION DIVISION.
       PROGRAM-ID. {name}.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
{body}       PROCEDURE DIVISION.
           GOBACK.
"
            )
        };
        let a = prog(
            "A",
            "       COPY custrec.
       COPY ACCTREC OF LIB1.
       COPY 'DUP'.
       COPY GHOST.
           EXEC SQL INCLUDE lgpolicy END-EXEC.
           EXEC SQL INCLUDE SQLCA END-EXEC.
       COPY SELF.
",
        );
        let b = prog(
            "B",
            "       COPY CUSTREC REPLACING ==X== BY ==Y==.
       COPY NESTED.
",
        );
        let refs: Vec<(&str, &str)> = vec![
            ("app/a.cbl", a.as_str()),
            ("app/b.cbl", b.as_str()),
            ("app/cpy/CUSTREC.cpy", "       01  CUST PIC X.\n"),
            ("app/cpy/nested.CPY", "       COPY CUSTREC.\n"),
            ("app/lgpolicy.cpy", "       01  POL PIC X.\n"),
            ("lib1/ACCTREC.cpy", "       01  ACC PIC X.\n"),
            ("lib2/ACCTREC.cpy", "       01  ACC2 PIC X.\n"),
            ("one/DUP.cpy", "       01  D1 PIC X.\n"),
            ("two/DUP.cpy", "       01  D2 PIC X.\n"),
            ("app/self.cbl", "       COPY SELF.\n"),
        ];
        let (_, rules) = c_project(&refs);
        assert_eq!(
            rules,
            [
                "app/a.cbl\t11\tSELF\tapp/self.cbl\tcopybook",
                "app/a.cbl\t5\tcustrec\tapp/cpy/CUSTREC.cpy\tcopybook",
                "app/a.cbl\t6\tACCTREC\tlib1/ACCTREC.cpy\tcopybook",
                "app/a.cbl\t9\tlgpolicy\tapp/lgpolicy.cpy\tcopybook",
                "app/b.cbl\t5\tCUSTREC\tapp/cpy/CUSTREC.cpy\tcopybook",
                "app/b.cbl\t6\tNESTED\tapp/cpy/nested.CPY\tcopybook",
                "app/cpy/nested.CPY\t1\tCUSTREC\tapp/cpy/CUSTREC.cpy\tcopybook",
            ],
            "{rules:?}"
        );
        // Reported, not dropped nor guessed: no file (`GHOST`, `SQLCA`), two files and no library (`DUP`), a file that copies itself.
        assert_eq!(
            unresolved_of(&refs),
            [
                ("app/a.cbl".to_string(), "DUP".to_string()),
                ("app/a.cbl".into(), "GHOST".into()),
                ("app/a.cbl".into(), "SQLCA".into()),
                ("app/self.cbl".into(), "SELF".into()),
            ]
        );
    }

    #[test]
    fn cobol_exec_cics_links_literal_programs_and_keeps_missing_unresolved() {
        let caller = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. CALLER.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC CICS LINK PROGRAM('CALLEE') COMMAREA(WS-A) END-EXEC.
           EXEC CICS XCTL PROGRAM ('FREEPROG') END-EXEC.
           EXEC CICS START TRANSID('T1') PROGRAM('CALLEE') END-EXEC.
           EXEC CICS LINK PROGRAM('MISSING') END-EXEC.
           EXEC CICS SEND MAP('M1') END-EXEC.
           GOBACK.
";
        let callee = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. CALLEE.
       PROCEDURE DIVISION.
           GOBACK.
";
        let free = ">>SOURCE FORMAT IS FREE
identification division.
program-id. freeprog.
procedure division.
    goback.
";
        let refs = [
            ("app/caller.cbl", caller),
            ("app/callee.cbl", callee),
            ("app/free.cob", free),
        ];
        let (_, rules) = c_project(&refs);
        assert_eq!(
            rules,
            [
                "app/caller.cbl\t5\tCALLEE\tapp/callee.cbl\tcics_program",
                "app/caller.cbl\t6\tFREEPROG\tapp/free.cob\tcics_program",
                "app/caller.cbl\t7\tCALLEE\tapp/callee.cbl\tcics_program",
            ],
            "{rules:?}"
        );
        assert_eq!(
            unresolved_of(&refs),
            [("app/caller.cbl".to_string(), "MISSING".to_string())]
        );
    }

    #[test]
    fn cobol_dynamic_calls_resolve_from_literal_assignments_and_keep_unknown_dynamic() {
        let caller = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAINPGM.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       05 LIT-SUB      PIC X(8)
          VALUE 'SUBPROG'.
       77 WS-CICS-PGM  PIC X(8) VALUE 'CICSPGM'.
       01 WS-CALL-PGM  PIC X(8).
       01 WS-UNK-PGM   PIC X(8).
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE LIT-SUB TO WS-CALL-PGM
           CALL WS-CALL-PGM USING WS-ARG
           EXEC CICS LINK PROGRAM(WS-CICS-PGM) END-EXEC.
           EXEC CICS XCTL PROGRAM(WS-UNK-PGM) END-EXEC.
           EXEC CICS XCTL PROGRAM(TBL(IDX)) END-EXEC.
           GOBACK.
";
        let sub = "       PROGRAM-ID. SUBPROG.
       PROCEDURE DIVISION.
           GOBACK.
";
        let cics = "       PROGRAM-ID. CICSPGM.
       PROCEDURE DIVISION.
           GOBACK.
";
        let refs = [
            ("app/main.cbl", caller),
            ("app/sub.cbl", sub),
            ("app/cics.cbl", cics),
        ];
        let (_, rules) = c_project(&refs);
        assert_eq!(
            rules,
            [
                "app/main.cbl\t13\tSUBPROG\tapp/sub.cbl\tpropagated_literal",
                "app/main.cbl\t14\tCICSPGM\tapp/cics.cbl\tpropagated_literal",
            ],
            "{rules:?}"
        );
        assert_eq!(
            unresolved_of(&refs),
            [
                ("app/main.cbl".to_string(), "dynamic:TBL(IDX)".to_string()),
                ("app/main.cbl".to_string(), "dynamic:WS-UNK-PGM".to_string()),
            ]
        );
    }
}
