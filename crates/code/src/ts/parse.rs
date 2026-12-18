use super::{
    Base, Call, Def, Document, FactsCache, FieldSpec, FileFacts, JS_CONSTRUCTOR, JS_REEXPORTS,
    Lang, MAX_FILE, PyAll, PyImport, RUST_FIELDS, RUST_PATH_CALLS, ReExport, Seen, SmallVec, Step,
    TsConfigMap, bfs_bounded, bindings, c, cobol, cpp, cpp_plugin, grammar, hlasm, jcl, lang_of,
    link, load_tsconfigs, macro_calls, mtime_ns, py_module_name, python_all, python_imports,
    qualifier, range, reexport_of, resolve, safe_read_repo_bytes, safe_read_repo_file,
    strip_js_ext, truncate_sig,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, Tree};

/// Stable text of the project's closure macros: Rust facts extracted under another set are read again.
pub(super) fn macro_fingerprint(macros: &FxHashMap<String, bool>) -> String {
    let mut v: Vec<String> = macros.iter().map(|(n, t)| format!("{n}={t}")).collect();
    v.sort();
    format!("v2;{}", v.join(","))
}

/// Mark the functions of out-of-line `#[cfg(test)] mod name;` files (`name.rs`, `name/mod.rs` and below) as tests.
fn mark_test_mod_files(x: &mut Extracted, files: &[(String, Lang, Vec<u8>)]) {
    let mut roots: FxHashSet<String> = FxHashSet::default();
    for (file, a, _) in &x.rust_links {
        let Some(name) = a.strip_prefix("\0testmod\0") else {
            continue;
        };
        let path = &files[*file].0;
        let (dir, stem) = path
            .rsplit_once('/')
            .map_or(("", path.as_str()), |(d, f)| (d, f));
        let base = if matches!(stem, "mod.rs" | "lib.rs" | "main.rs") {
            dir.to_string()
        } else {
            let own = stem.strip_suffix(".rs").unwrap_or(stem);
            if dir.is_empty() {
                own.to_string()
            } else {
                format!("{dir}/{own}")
            }
        };
        let base = if base.is_empty() {
            name.to_string()
        } else {
            format!("{base}/{name}")
        };
        roots.insert(format!("{base}.rs"));
        roots.insert(format!("{base}/"));
    }
    if roots.is_empty() {
        return;
    }
    for d in &mut x.defs {
        if d.kind == "function" && files[d.file].1 == Lang::Rust {
            let p = &files[d.file].0;
            if roots
                .iter()
                .any(|r| p == r || (r.ends_with('/') && p.starts_with(r.as_str())))
            {
                d.is_test = true;
            }
        }
    }
}

/// What the load stage read: the files under the caps with their stamps, and the project-wide facts found beside them.
pub(super) struct Loaded {
    pub(super) files: Vec<(String, Lang, Vec<u8>)>,
    pub(super) seen: Vec<Seen>,
    pub(super) tsconfigs: TsConfigMap,
    /// Rust workspace crates by the name code uses (`footnote_core`) -> their folder (`crates/core/`).
    pub(super) crates: FxHashMap<String, String>,
    /// JavaScript and TypeScript files by their path without extension.
    pub(super) js_stems: FxHashSet<String>,
    pub(super) truncated: Option<&'static str>,
}

/// What the extract stage read from the files, merged in file order: definitions and calls with file indexes, and the
/// per-file tables (imports, re-exports, fields, supertypes) indexed by file.
pub(super) struct Extracted {
    pub(super) cpp: FxHashMap<usize, cpp::Facts>,
    pub(super) defs: Vec<Def>,
    pub(super) calls: Vec<Call>,
    pub(super) imports: Vec<FxHashMap<String, String>>, // file -> bound name -> module
    pub(super) top_imports: Vec<FxHashSet<String>>,
    pub(super) conflicting: Vec<FxHashSet<String>>,
    /// file -> its `export ... from` statements, and the names bound by `import * as ns` (a namespace, not a class).
    pub(super) reexports: Vec<Vec<ReExport>>,
    pub(super) namespaces: Vec<FxHashSet<String>>,
    /// Python, per file: the names its imports bind (with the name each takes from its module) and its `__all__` (#411).
    pub(super) py_imports: Vec<Vec<PyImport>>,
    pub(super) py_all: Vec<PyAll>,
    /// Per-class fields, (file, class, field) -> declarations/assignments: one step of a receiver chain (`self.store.save()`).
    pub(super) raw_fields: FieldMap,
    /// Every field name declared or assigned on (file, class), including untyped ones, so it hides an inherited method.
    pub(super) field_names: FxHashSet<(usize, String, String)>,
    /// Inheritance: (file, class) -> the types a class or interface extends or implements.
    pub(super) supers: FxHashMap<(usize, String), Vec<String>>,
    /// Rust trait relations as written: (file, an `impl`'s type or a trait, the trait it implements or the supertrait) (#406).
    pub(super) rust_links: Vec<(usize, String, String)>,
    pub(super) cobol_field_refs: Vec<cobol::FieldRef>,
}

/// A finished parser build, before `index_with` hands it on: `rules` is every link with the rule that made it.
pub(super) struct Built {
    pub(super) docs: Vec<Document>,
    pub(super) resolved: usize,
    pub(super) rules: Vec<String>,
    pub(super) seen: Vec<Seen>,
    pub(super) truncated: Option<&'static str>,
}

/// The build, in stages: `load` the files, `extract` each file's facts (cached or parsed), index them into tables and
/// resolvers (`resolve.rs`), and link every call over them (`link.rs`).
pub(super) fn parse(
    root: &Path,
    project: &str,
    all: Vec<String>,
    cache: &mut dyn FactsCache,
    max_files: usize,
    max_bytes: u64,
    record_rules: bool,
) -> anyhow::Result<Built> {
    let guesses = std::env::var_os("FOOTNOTE_CODE_GUESSES").is_some_and(|v| v == "1");
    let loaded = load(root, all, max_files, max_bytes);
    let facts = extract_all(&loaded.files, &loaded.seen, cache);
    let tables = resolve::Tables::new(&loaded, &facts);
    let resolver = resolve::Resolver::new(&tables, &facts.rust_links);
    let linked = link::link_calls(
        project,
        &resolver,
        &facts.calls,
        &facts.cobol_field_refs,
        guesses,
        record_rules,
    );
    Ok(Built {
        docs: linked.docs,
        resolved: linked.resolved,
        rules: linked.rules,
        seen: loaded.seen,
        truncated: loaded.truncated,
    })
}

/// Read the source files among `all`, in order, until a cap ends the walk, and the project-wide facts beside them.
pub(super) fn load(root: &Path, all: Vec<String>, max_files: usize, max_bytes: u64) -> Loaded {
    let mut files: Vec<(String, Lang, Vec<u8>)> = Vec::new();
    let mut seen: Vec<Seen> = Vec::new();
    let tsconfigs = load_tsconfigs(root, &all);
    let canon_root = std::fs::canonicalize(root).ok();
    let mut clean_dirs = FxHashSet::default();
    let mut bad_dirs = FxHashSet::default();
    let crates = workspace_crates(
        root,
        canon_root.as_deref(),
        &all,
        &mut clean_dirs,
        &mut bad_dirs,
    );
    let mut js_stems: FxHashSet<String> = FxHashSet::default();
    let cpp_dirs = c::cpp_dirs(all.iter());
    let cpp_enabled = !cpp_dirs.is_empty() && cpp_plugin::language().is_some();
    let mut truncated = None;
    let mut held: u64 = 0;
    let c_dirs: FxHashSet<String> = all
        .iter()
        .filter(|p| p.ends_with(".c"))
        .map(|p| p.rsplit_once('/').map_or("", |d| d.0).to_string())
        .collect();
    // A project with more C++ sources than C ones: its headers in a folder with no source of either are C++.
    let cpp_majority = cpp_enabled
        && all
            .iter()
            .filter(|p| {
                p.rsplit_once('.').is_some_and(|e| {
                    cpp_plugin::is_cpp_extension(e.1) && !e.1.starts_with(['h', 'H'])
                })
            })
            .count()
            > all.iter().filter(|p| p.ends_with(".c")).count();
    for rel in all {
        let Some(l) = lang_of(&rel) else { continue };
        // A `.h` file beside C++ sources is C++, as are isolated headers in a mostly C++ project. In a folder that also
        // holds `.c` sources it is shared with C and stays C.
        let l = if l == Lang::C && (rel.ends_with(".h") || rel.ends_with(".H")) && {
            let dir = rel.rsplit_once('/').map_or("", |d| d.0);
            if c_dirs.contains(dir) {
                false
            } else {
                cpp_dirs.contains(dir) || cpp_majority
            }
        } {
            Lang::Cpp
        } else {
            l
        };
        if l == Lang::Cpp && !cpp_enabled {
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
            // `.asm`/`.s` files are HLASM only when they contain mainframe HLASM markers (never x86/ARM).
            if l == Lang::Hlasm && hlasm::needs_marker_sniff(&rel) && !hlasm::looks_like_hlasm(&b) {
                continue;
            }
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
    Loaded {
        files,
        seen,
        tsconfigs,
        crates,
        js_stems,
        truncated,
    }
}

/// The Rust workspace crates among `all`, by the name code uses (`footnote_core`) -> their folder (`crates/core/`).
pub(super) fn workspace_crates(
    root: &Path,
    canon_root: Option<&Path>,
    all: &[String],
    clean_dirs: &mut FxHashSet<String>,
    bad_dirs: &mut FxHashSet<String>,
) -> FxHashMap<String, String> {
    all.iter()
        .filter(|p| p.ends_with("Cargo.toml"))
        .filter_map(|p| {
            let bytes = safe_read_repo_bytes(root, canon_root, p, MAX_FILE, clean_dirs, bad_dirs)?;
            let text = String::from_utf8(bytes).ok()?;
            let pkg = text.split("[package]").nth(1)?;
            // Only the `[package]` table: stop at the next `[section]` header.
            let pkg = pkg.find("\n[").map_or(pkg, |end| &pkg[..end]);
            let name = pkg.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == "name").then(|| v.trim().trim_matches('"').replace('-', "_"))
            })?;
            Some((name, p.trim_end_matches("Cargo.toml").to_string()))
        })
        .collect()
}

/// The facts of every file: read from the cache where the file's content and the project's closure macros are unchanged,
/// parsed otherwise.
pub(super) fn extract_all(
    files: &[(String, Lang, Vec<u8>)],
    seen: &[Seen],
    cache: &mut dyn FactsCache,
) -> Extracted {
    let rust_fields = rust_fields_query();
    // Rust macros defined in the project that turn `m!(name, |..| body)` into a function (#413), name -> is a test wrapper.
    let shas: Vec<&str> = seen.iter().map(|f| f.sha.as_str()).collect();
    let closure_macros = project_closure_macros(files, &shas, &mut Parser::new(), cache);
    let macro_fp = macro_fingerprint(&closure_macros);
    let fps: Vec<&str> = files
        .iter()
        .map(|f| {
            if f.1 == Lang::Rust {
                macro_fp.as_str()
            } else if f.1 == Lang::Cpp {
                // The same .h can be parsed as C in another project or after a source is removed.
                "cpp-v1"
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
        files,
        &missing,
        rust_fields,
        &closure_macros,
        parse_threads(),
    );
    for (&i, f) in missing.iter().zip(extracted) {
        cache.put_facts(&files[i].0, shas[i], fps[i], &f);
        cached[i] = Some(f);
    }
    let mut extracted = Extracted::merge(cached);
    mark_test_mod_files(&mut extracted, files);
    if files.iter().any(|f| f.1 == Lang::Cpp) {
        cpp::finish(&mut extracted.defs, files);
    }
    extracted
}

impl Extracted {
    /// The files' facts in file order, so ids and links do not depend on how many threads parsed.
    fn merge(cached: Vec<Option<FileFacts>>) -> Self {
        let n = cached.len();
        let mut x = Self {
            cpp: FxHashMap::default(),
            defs: Vec::new(),
            calls: Vec::new(),
            imports: vec![FxHashMap::default(); n],
            top_imports: vec![FxHashSet::default(); n],
            conflicting: vec![FxHashSet::default(); n],
            reexports: (0..n).map(|_| Vec::new()).collect(),
            namespaces: vec![FxHashSet::default(); n],
            py_imports: (0..n).map(|_| Vec::new()).collect(),
            py_all: vec![PyAll::Absent; n],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        let mut c_fp_types: FxHashSet<String> = FxHashSet::default();
        let mut c_members: Vec<(usize, c::Member)> = Vec::new();
        for (i, facts) in cached.into_iter().enumerate() {
            let Some(facts) = facts else { continue };
            if let Some(cpp) = facts.cpp {
                x.cpp.insert(i, *cpp);
            }
            for mut d in facts.defs {
                d.file = i;
                x.defs.push(d);
            }
            for mut c in facts.calls {
                c.file = i;
                x.calls.push(c);
            }
            x.imports[i] = facts.imports;
            x.top_imports[i] = facts.top_imports;
            x.conflicting[i] = facts.conflicting;
            x.reexports[i] = facts.reexports;
            x.namespaces[i] = facts.namespaces;
            x.py_imports[i] = facts.py_imports;
            x.py_all[i] = facts.py_all;
            for (class, field, specs) in facts.raw_fields {
                x.raw_fields.insert((i, class, field), specs);
            }
            for (class, field) in facts.field_names {
                x.field_names.insert((i, class, field));
            }
            for (class, list) in facts.supers {
                x.supers.insert((i, class), list);
            }
            x.rust_links
                .extend(facts.rust_links.into_iter().map(|(a, b)| (i, a, b)));
            c_fp_types.extend(facts.fp_types);
            c_members.extend(facts.members.into_iter().map(|m| (i, m)));
            for mut r in facts.cobol_field_refs {
                r.file = i;
                x.cobol_field_refs.push(r);
            }
        }
        // C members typed by a function pointer typedef (`lua_Alloc frealloc;`) are definitions: what `g->frealloc(..)` calls.
        for (i, m) in c_members {
            if c_fp_types.contains(&m.ty) {
                let mut d = m.def;
                d.file = i;
                x.defs.push(d);
            }
        }
        x
    }
}

/// Compiled tree-sitter queries for one language: tags, imports and (JavaScript and TypeScript) re-exports.
pub(super) type LangQueries = (Language, Query, Query, Option<Query>);

/// Compiled tree-sitter queries per language: tags, imports and (JavaScript and TypeScript) re-exports. A language whose
/// queries do not compile has no entry, and its files read as empty.
#[cfg(test)]
pub(super) type Compiled = FxHashMap<Lang, LangQueries>;

/// Process-wide cached queries for `l`, compiled at most once.
pub(super) fn compiled_lang(l: Lang) -> Option<&'static LangQueries> {
    use std::sync::OnceLock;
    macro_rules! slot {
        ($l:expr) => {{
            static CELL: OnceLock<Option<LangQueries>> = OnceLock::new();
            CELL.get_or_init(|| compile($l)).as_ref()
        }};
    }
    match l {
        Lang::Rust => slot!(Lang::Rust),
        Lang::Python => slot!(Lang::Python),
        Lang::Ts => slot!(Lang::Ts),
        Lang::Tsx => slot!(Lang::Tsx),
        Lang::Js => slot!(Lang::Js),
        Lang::Go => slot!(Lang::Go),
        Lang::Java => slot!(Lang::Java),
        Lang::C => slot!(Lang::C),
        Lang::Cpp => {
            // Re-check plugin policy, no_links, and installation on every call (#685);
            // never negatively cache an absent or policy-disabled lang-cpp plugin.
            let _ = super::cpp_plugin::language()?;
            static CPP_CELL: OnceLock<LangQueries> = OnceLock::new();
            if let Some(q) = CPP_CELL.get() {
                return Some(q);
            }
            let q = compile(Lang::Cpp)?;
            let _ = CPP_CELL.set(q);
            CPP_CELL.get()
        }
        Lang::Cobol | Lang::Jcl | Lang::Hlasm => None,
    }
}

/// Process-wide cached `RUST_FIELDS` query, compiled at most once.
pub(super) fn rust_fields_query() -> Option<&'static Query> {
    static CELL: std::sync::OnceLock<Option<Query>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| Query::new(&tree_sitter_rust::LANGUAGE.into(), RUST_FIELDS).ok())
        .as_ref()
}

/// The queries of one language (see `Compiled`).
pub(super) fn compile(l: Lang) -> Option<LangQueries> {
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
pub(super) struct Worker {
    parser: Parser,
    cursor: QueryCursor,
    loaded: Option<Lang>,
}

impl Worker {
    pub(super) fn new() -> Self {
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
pub(super) fn parse_threads() -> usize {
    std::env::var("FOOTNOTE_CODE_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// Stack of a parsing thread: as the main thread's (build.rs), since the tree walks recurse.
pub(super) const PARSE_STACK: usize = 8 << 20;

/// The facts of `files[i]` for each `i` in `work`, in that order, whatever the thread count: threads take files from one
/// shared counter (largest first, so none ends the run alone with a big file) and each result goes back to its place.
/// Only the tree being read is held per thread, and a result is the file's facts, which the build keeps anyway.
pub(super) fn extract_files(
    files: &[(String, Lang, Vec<u8>)],
    work: &[usize],
    rust_fields: Option<&Query>,
    closure_macros: &FxHashMap<String, bool>,
    threads: usize,
) -> Vec<FileFacts> {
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
            } else if *l == Lang::Jcl {
                // A line scanner, no grammar.
                let mut f = FileFacts::default();
                jcl::extract(src, path, &mut f);
                f
            } else if *l == Lang::Hlasm {
                // A line scanner, no grammar.
                let mut f = FileFacts::default();
                hlasm::extract(src, path, &mut f);
                f
            } else {
                extract_with_queries(
                    l,
                    src,
                    &mut w,
                    compiled_lang(*l),
                    rust_fields,
                    closure_macros,
                )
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

/// Deepest AST accepted before recursive walks run.
pub(super) const MAX_AST_DEPTH: usize = 512;

/// Iterative (heap-free, stack-safe) check that no node sits more than `limit` levels below `root`.
pub(super) fn ast_depth_exceeds(root: Node<'_>, limit: usize) -> bool {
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

/// What the parser reads from one file alone, before any link across files is made. It depends only on the file's bytes
/// (and, for Rust, on the project's closure-taking macros), so `sync` keeps it per file and content hash (#416).
#[cfg(test)]
pub(super) fn extract(
    l: &Lang,
    src: &[u8],
    w: &mut Worker,
    compiled: &Compiled,
    rust_fields: Option<&Query>,
    closure_macros: &FxHashMap<String, bool>,
) -> FileFacts {
    extract_with_queries(l, src, w, compiled.get(l), rust_fields, closure_macros)
}

fn extract_with_queries(
    l: &Lang,
    src: &[u8],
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
    let Some(tree) = w.parser.parse(src, None) else {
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
            let mut def = Def::new(
                name.utf8_text(src).unwrap_or_default().into(),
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
        if cap.starts_with("definition.") {
            if !seen.insert(node.id()) {
                continue; // Rust methods match both `definition.method` and `definition.function`
            }
            if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) && has_enclosing_ts_fn(node) {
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
                truncate_sig(signature),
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
        ts_callable_fields(tree.root_node(), src, &mut out.defs);
        if matches!(l, Lang::Ts | Lang::Tsx) {
            ts_generic_calls(tree.root_node(), src, &mut out.calls);
        }
    }
    if *l == Lang::Python {
        py_callable_fields(tree.root_node(), src, &mut out.defs);
        py_value_defs(tree.root_node(), src, &mut out.defs);
    }
    if *l == Lang::Rust {
        out.rust_links
            .extend(rust_trait_links(tree.root_node(), src));
        rust_extra_extract(tree.root_node(), src, &mut out);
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
                    // An alias (`use a::Other as Builder`) records the original name in `rust_links` for Rust.
                    if *l == Lang::Rust {
                        let key = format!("\0alias\0{bound}");
                        let has_alias = out.rust_links.iter().any(|(k, _)| *k == key);
                        let other_module = out.imports.get(&bound).is_some_and(|m| *m != module);
                        if let Some(orig) = rust_use_orig_name(text, &bound) {
                            let val = format!("{module}::{orig}");
                            if out.rust_links.iter().any(|(k, v)| *k == key && *v != val)
                                || (!has_alias && other_module)
                            {
                                out.conflicting.insert(bound.clone());
                            }
                            out.rust_links.push((key, val));
                        } else if other_module || has_alias {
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
    out.raw_fields = raw_fields
        .into_iter()
        .map(|((class, field), specs)| (class, field, specs))
        .collect();
    out.field_names = field_names.into_iter().collect();
    out.supers = supers.into_iter().collect();
    out
}

pub(super) type SmallIdx = SmallVec<[usize; 8]>;

/// Java overloads: of several definitions of one name, those taking as many parameters as the call has arguments. Abstains
/// (keeps them all) when the count is unknown or one of them is varargs, and leaves a single definition alone.
pub(super) fn narrow(defs: &[Def], v: &[usize], args: Option<usize>) -> SmallIdx {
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
pub(super) fn java_arity(node: Node, l: Lang) -> Option<usize> {
    if l != Lang::Java {
        return None;
    }
    let params = node.child_by_field_name("parameters")?;
    let mut c = params.walk();
    let kinds: SmallVec<[&str; 8]> = params.named_children(&mut c).map(|p| p.kind()).collect();
    (!kinds.contains(&"spread_parameter"))
        .then(|| kinds.iter().filter(|k| **k == "formal_parameter").count())
}

pub(super) fn is_rust_test_mod_name(name: &str) -> bool {
    matches!(name, "test" | "tests") || name.ends_with("_test") || name.ends_with("_tests")
}

/// Nesting limit for `all(...)` in a `#[cfg]`: deeper input is treated as not requiring `test` (fail closed).
pub(super) const MAX_CFG_DEPTH: usize = 32;

pub(super) fn cfg_expr_requires_test(expr: &str) -> bool {
    cfg_requires_test_at(expr, 0)
}

pub(super) fn cfg_requires_test_at(expr: &str, level: usize) -> bool {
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

pub(super) fn rust_attr_is_cfg_test(attr: Node, src: &[u8]) -> bool {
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

pub(super) fn rust_attr_is_test_fn(attr: Node, src: &[u8]) -> bool {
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

pub(super) fn rust_preceding_attr_matches(
    node: Node,
    src: &[u8],
    pred: impl Fn(Node, &[u8]) -> bool,
) -> bool {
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

pub(super) fn rust_has_inner_cfg_test(container: Node, src: &[u8]) -> bool {
    let mut c = container.walk();
    container.named_children(&mut c).any(|k| {
        k.kind() == "inner_attribute_item"
            && k.named_child(0)
                .is_some_and(|attr| rust_attr_is_cfg_test(attr, src))
    })
}

pub(super) fn rust_is_test_def(node: Node, src: &[u8]) -> bool {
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
            "function_item" if rust_preceding_attr_matches(x, src, rust_attr_is_test_fn) => {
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
pub(super) fn binds_locally(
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
pub(super) fn owner_name(item: &Node, src: &[u8]) -> Option<String> {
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
pub(super) fn rust_trait_links(root: Node, src: &[u8]) -> Vec<(String, String)> {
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

/// Given a `use` text and an alias `bound`, return the original item name if `...Orig as bound` appears.
pub(super) fn rust_use_orig_name<'a>(text: &'a str, bound: &str) -> Option<&'a str> {
    let needle = format!(" as {bound}");
    let idx = text.match_indices(&needle).find_map(|(i, _)| {
        let after = text[i + needle.len()..].chars().next();
        (!after.is_some_and(|c| c.is_alphanumeric() || c == '_')).then_some(i)
    })?;
    let before = text[..idx].trim_end();
    let orig = before
        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .filter(|s| !s.is_empty())?;
    (orig != bound).then_some(orig)
}

/// Extract Rust-specific facts not covered by the generic `tags.scm` query:
/// - `function_signature_item` inside `trait_item` (so trait methods without default bodies are callable symbols)
/// - `tuple_struct_pattern` (`Enum::Variant(x)` and `Variant(x)`)
/// - `macro_invocation` with `scoped_identifier` (`anyhow::bail!(...)`) and typed `recv.method()` inside macros
/// - `extern crate ... as ...` and inline `mod name { ... }` items in `rust_links`.
pub(super) fn rust_extra_extract(root: Node, src: &[u8], out: &mut FileFacts) {
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "macro_definition" => continue,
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
                        let sig = item
                            .utf8_text(src)
                            .unwrap_or("")
                            .lines()
                            .next()
                            .unwrap_or("")
                            .trim();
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
                            truncate_sig(sig),
                        );
                        def.owner = Some(trait_name.clone());
                        def.ret = ret;
                        out.defs.push(def);
                    }
                }
            }
            "tuple_struct_pattern" => {
                if let Some(ty_node) = n.child_by_field_name("type").or_else(|| n.named_child(0)) {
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
                                let mut call = Call::new(name_txt.into(), qual, range(&name_node));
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
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
}

/// Extract typed `recv.method(...)` and chained `recv.a(...).b(...)` calls inside a Rust macro invocation's token trees.
fn rust_macro_member_calls(mac: Node, src: &[u8], out: &mut FileFacts) {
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
pub(super) fn rust_closure_macros(root: Node, src: &[u8]) -> Vec<(String, Option<bool>)> {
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
pub(super) fn closure_rule(rule: Node, src: &[u8]) -> Option<bool> {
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
pub(super) fn rust_tuple_variants<'a>(root: Node<'a>, src: &[u8]) -> Vec<(Node<'a>, String)> {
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
pub(super) struct MacroFn {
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
pub(super) fn closure_args(args: Node, src: &[u8]) -> bool {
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
pub(super) fn rust_macro_closures(
    parser: &mut Parser,
    l: Lang,
    tree: &Tree,
    src: &[u8],
    macros: &FxHashMap<String, bool>,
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
pub(super) fn project_closure_macros(
    files: &[(String, Lang, Vec<u8>)],
    shas: &[&str],
    parser: &mut Parser,
    cache: &mut dyn FactsCache,
) -> FxHashMap<String, bool> {
    let mut found: FxHashMap<String, Option<bool>> = FxHashMap::default();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return FxHashMap::default();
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
                if ast_depth_exceeds(tree.root_node(), MAX_AST_DEPTH) {
                    continue;
                }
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
pub(super) fn macro_fn(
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

/// An `impl` whose type is written as a path (`impl From<A> for io::Error`): the name left by `owner_name` is only its last
/// word. Generic arguments do not count (`impl Wrapper<a::B>`).
pub(super) fn impl_names_a_path(item: &Node, src: &[u8]) -> bool {
    item.kind() == "impl_item"
        && item
            .child_by_field_name("type")
            .and_then(|t| t.utf8_text(src).ok())
            .is_some_and(|t| t.split('<').next().unwrap_or("").contains("::"))
}

pub(super) fn impl_owner(n: &Node, src: &[u8]) -> Option<String> {
    let mut p = n.parent();
    while let Some(x) = p {
        if let Some(o) = owner_name(&x, src) {
            return Some(o);
        }
        p = x.parent();
    }
    None
}

pub(super) fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte offsets where `w` occurs as a whole word in `t`.
pub(super) fn word_at(t: &str, w: &str) -> Vec<usize> {
    t.match_indices(w)
        .filter(|(i, _)| {
            !t[..*i].chars().next_back().is_some_and(is_ident)
                && !t[i + w.len()..].chars().next().is_some_and(is_ident)
        })
        .map(|(i, _)| i)
        .collect()
}

pub(super) fn has_word(t: &str, w: &str) -> bool {
    t.match_indices(w).any(|(i, _)| {
        !t[..i].chars().next_back().is_some_and(is_ident)
            && !t[i + w.len()..].chars().next().is_some_and(is_ident)
    })
}

pub(super) fn swap_self(t: &str, owner: &str) -> String {
    let mut out = t.to_string();
    for i in word_at(t, "Self").into_iter().rev() {
        out.replace_range(i..i + 4, owner);
    }
    out
}

pub(super) fn swap_self_base(b: Base, owner: Option<&str>) -> Option<Base> {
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

pub(super) type ClassHomeFn<'a> = dyn Fn(&str, usize) -> Option<(usize, String)> + 'a;
pub(super) type MethodFn<'a> = dyn Fn(&str, &str, usize, Option<usize>) -> Option<usize> + 'a;
pub(super) type FieldMap = FxHashMap<(usize, String, String), Vec<FieldSpec>>;

pub(super) struct TypeEnv<'a> {
    pub(super) defs: &'a [Def],
    pub(super) imports: &'a [FxHashMap<String, String>],
    pub(super) local: &'a dyn Fn(&str, usize) -> bool,
    pub(super) by_name: &'a FxHashMap<&'a str, Vec<usize>>,
    pub(super) raw_fields: &'a FieldMap,
    pub(super) supers: &'a FxHashMap<(usize, String), Vec<String>>,
    pub(super) type_name: &'a dyn Fn(&str, usize) -> Option<String>,
    pub(super) owner: &'a dyn Fn(&str, usize) -> Option<String>,
    pub(super) class_home: &'a ClassHomeFn<'a>,
    pub(super) method: &'a MethodFn<'a>,
}

pub(super) fn resolve_field(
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

pub(super) fn resolve_type(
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
            Step::Call(m) if m == "__iter__" => iter_elem_ty(&t)?,
            Step::Call(m) if m == "get" && t.contains("ContextVar") => unwrap_ty(&t)?,
            Step::Call(m) if m == "iter" => py_elem_ty(&t, false)?,
            Step::Call(m) if m == "index" => py_elem_ty(&t, true)?,
            Step::Call(m) if matches!(m.as_str(), "shift" | "pop") => {
                let trimmed = t.trim();
                trimmed
                    .strip_suffix("[]")
                    .map(str::trim)
                    .map(str::to_string)
                    .or_else(|| {
                        trimmed
                            .strip_prefix("Array<")
                            .and_then(|s| s.strip_suffix('>'))
                            .map(|s| s.trim().to_string())
                    })?
            }
            Step::Field(f) if f.starts_with('#') => {
                let idx: usize = f[1..].parse().ok()?;
                ts_tuple_elem(&t, idx)?
            }
            Step::Call(m) => {
                if let Some(d_id) = (env.method)(&t, m, context, None) {
                    let d = &env.defs[d_id];
                    context = d.file;
                    d.ret.clone()?
                } else if matches!(
                    m.as_str(),
                    "as_ref" | "as_deref" | "as_mut" | "clone" | "to_owned"
                ) {
                    t.clone()
                } else {
                    return None;
                }
            }
            Step::Field(f) => {
                let seed = (env.class_home)(&t, context)?;
                let hit = bfs_bounded(
                    seed,
                    |level| {
                        let hits: Vec<(String, usize)> = level
                            .iter()
                            .filter_map(|(f_id, c_name)| {
                                resolve_field(env, *f_id, c_name, f, depth)
                            })
                            .collect();
                        if hits.len() == 1 {
                            std::ops::ControlFlow::Break(hits.into_iter().next())
                        } else if !hits.is_empty() {
                            std::ops::ControlFlow::Break(None)
                        } else {
                            std::ops::ControlFlow::Continue(())
                        }
                    },
                    |(f_id, c_name), next| {
                        if let Some(sups) = env.supers.get(&(*f_id, c_name.clone())) {
                            for sup in sups {
                                if let Some(k) = (env.class_home)(sup, *f_id) {
                                    next.push(k);
                                }
                            }
                        }
                    },
                )
                .flatten();
                let (one, field_ctx) = hit?;
                context = field_ctx;
                one
            }
        };
    }
    Some((t, context))
}

/// The type's own name: `&'a mut crate::x::Store<T>` -> `Store`; `Box`, `Arc` and `Rc` are looked through.
pub(super) fn head(t: &str) -> String {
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
pub(super) fn generic_arg(t: &str) -> Option<&str> {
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

/// What `?`, `unwrap()`, `expect()` or `ContextVar.get()` leaves of a `Result`, `Option`, `Promise` or `ContextVar`.
pub(super) fn unwrap_ty(t: &str) -> Option<String> {
    let s = t.trim().trim_start_matches('&').trim_start();
    if let Some(inner) = s
        .strip_prefix("ContextVar[")
        .or_else(|| s.rsplit_once(".ContextVar[").map(|(_, r)| r))
        .and_then(|r| r.strip_suffix(']'))
    {
        return Some(inner.trim().to_string());
    }
    let name = s.split('<').next()?.rsplit("::").next()?.trim();
    // `Promise`: what TypeScript's `await` leaves.
    ["Result", "Option", "Promise"]
        .contains(&name)
        .then(|| generic_arg(s).map(str::to_string))
        .flatten()
}

/// Element type of an iterated Rust container (`Vec<T>`, `&[T]`, `Option<T>`, `Result<T, E>`, `SmallVec<[T; N]>`, `HashSet<T>`, `BTreeSet<T>`).
pub(super) fn iter_elem_ty(t: &str) -> Option<String> {
    let mut s = t.trim().trim_start_matches('&').trim_start();
    if s.starts_with('\'') {
        s = s.split_once(' ').map_or("", |x| x.1).trim_start();
    }
    s = s.trim_start_matches("mut ").trim_start();
    if let Some(inner) = s.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        return Some(inner.split(';').next()?.trim().to_string());
    }
    let name = s.split('<').next()?.rsplit("::").next()?.trim();
    if matches!(
        name,
        "Vec" | "Option" | "Result" | "HashSet" | "BTreeSet" | "VecDeque" | "Box" | "SmallVec"
    ) {
        let arg = generic_arg(s)?;
        if let Some(inner) = arg.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
            return Some(inner.split(';').next()?.trim().to_string());
        }
        return Some(arg.to_string());
    }
    None
}

/// Trace a Rust expression to where its type is written: `self`, a typed `let` or parameter, `Type { .. }`, `Type::f()`,
/// followed by fields, method calls and `?`. Anything else (a closure argument, a pattern, a macro) gives up.
pub(super) fn receiver(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    if depth > 48 {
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
                "identifier" => Some((Base::Call(text(f)?), vec![])),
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
pub(super) fn declared(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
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
                    if strip_pat_binding(pat) == name {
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
                            .is_some_and(|x| strip_pat_binding(x) == name)
                    })?;
                let raw_ty = found.child_by_field_name("type")?.utf8_text(src).ok()?;
                let ty = rust_generic_bound(p, raw_ty, src).unwrap_or_else(|| raw_ty.into());
                return Some((Base::Type(ty), vec![]));
            }
            "closure_expression" | "for_expression" | "if_expression" | "while_expression"
            | "match_arm" => {
                // `|dir: Dir| dir.create()`: a closure parameter with a written type is that type (#413).
                if p.kind() == "closure_expression"
                    && let Some(ty) = closure_param_type(p, name, src)
                {
                    return Some((Base::Type(ty), vec![]));
                }
                if p.kind() == "for_expression"
                    && p.child_by_field_name("pattern")
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|x| strip_pat_binding(x) == name)
                    && let Some(val) = p.child_by_field_name("value")
                {
                    let (b, mut s) = receiver(val, src, depth + 1)?;
                    s.push(Step::Call("__iter__".into()));
                    return Some((b, s));
                }
                if matches!(p.kind(), "if_expression" | "while_expression")
                    && let Some(cond) = p.child_by_field_name("condition")
                    && cond.kind() == "let_condition"
                    && let (Some(pat), Some(val)) = (
                        cond.child_by_field_name("pattern"),
                        cond.child_by_field_name("value"),
                    )
                {
                    if rust_pattern_binds_unwrap(pat, name, src) {
                        let (b, mut s) = receiver(val, src, depth + 1)?;
                        s.push(Step::Try);
                        return Some((b, s));
                    }
                    if let Some(vkey) = rust_pattern_binds_tuple_var(pat, name, src) {
                        return Some((Base::Static("__vty__".into(), vkey), vec![]));
                    }
                }
                if p.kind() == "match_arm"
                    && let Some(pat) = p.child_by_field_name("pattern")
                {
                    if rust_pattern_binds_unwrap(pat, name, src)
                        && let Some(val) = p
                            .parent()
                            .and_then(|m| m.parent())
                            .filter(|m| m.kind() == "match_expression")
                            .and_then(|m| m.child_by_field_name("value"))
                    {
                        let (b, mut s) = receiver(val, src, depth + 1)?;
                        s.push(Step::Try);
                        return Some((b, s));
                    }
                    if let Some(vkey) = rust_pattern_binds_tuple_var(pat, name, src) {
                        return Some((Base::Static("__vty__".into(), vkey), vec![]));
                    }
                }
                let is_bound = match p.kind() {
                    "closure_expression" => p
                        .child_by_field_name("parameters")
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|t| has_word(t, name)),
                    "for_expression" | "match_arm" => p
                        .child_by_field_name("pattern")
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|t| has_word(t, name)),
                    "if_expression" | "while_expression" => p
                        .child_by_field_name("condition")
                        .filter(|c| c.kind() == "let_condition")
                        .and_then(|c| c.child_by_field_name("pattern"))
                        .and_then(|x| x.utf8_text(src).ok())
                        .is_some_and(|t| has_word(t, name)),
                    _ => false,
                };
                if is_bound {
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
pub(super) fn closure_param_type(closure: Node, name: &str, src: &[u8]) -> Option<String> {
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

fn strip_pat_binding(pat: &str) -> &str {
    let mut s = pat.trim();
    loop {
        if let Some(rest) = s.strip_prefix("ref ").or_else(|| s.strip_prefix("mut ")) {
            s = rest.trim_start();
        } else {
            return s;
        }
    }
}

/// Whether `pat` is `Some(name)` or `Ok(name)` (with optional `ref`/`mut` and `Option::`/`Result::` prefix).
fn rust_pattern_binds_unwrap(pat: Node, name: &str, src: &[u8]) -> bool {
    let mut stack = vec![pat];
    while let Some(n) = stack.pop() {
        if n.kind() == "tuple_struct_pattern"
            && let Some(ty) = n.child_by_field_name("type").or_else(|| n.named_child(0))
            && let Ok(ty_txt) = ty.utf8_text(src)
            && matches!(ty_txt.rsplit("::").next(), Some("Some" | "Ok"))
        {
            let mut c = n.walk();
            for kid in n.named_children(&mut c).skip(1) {
                if kid
                    .utf8_text(src)
                    .ok()
                    .is_some_and(|t| strip_pat_binding(t) == name)
                {
                    return true;
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    false
}

/// If `pat` is `Enum::Variant(name)` (not `Some`/`Ok`), return `"Enum::Variant"`.
fn rust_pattern_binds_tuple_var(pat: Node, name: &str, src: &[u8]) -> Option<String> {
    let mut stack = vec![pat];
    while let Some(n) = stack.pop() {
        if n.kind() == "tuple_struct_pattern"
            && let Some(ty) = n.child_by_field_name("type").or_else(|| n.named_child(0))
            && let Ok(ty_txt) = ty.utf8_text(src)
            && let Some((enum_part, var_part)) = ty_txt.rsplit_once("::")
            && !matches!(var_part, "Some" | "Ok" | "Err")
        {
            let mut c = n.walk();
            for kid in n.named_children(&mut c).skip(1) {
                if kid
                    .utf8_text(src)
                    .ok()
                    .is_some_and(|t| strip_pat_binding(t) == name)
                {
                    let enum_name = enum_part.rsplit("::").next().unwrap_or(enum_part).trim();
                    return Some(format!("{enum_name}::{var_part}"));
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    None
}

/// Resolve a generic type parameter `T` (or `&T` / `&mut T`) to its trait bound on `func` or enclosing `impl_item`.
fn rust_generic_bound(func: Node, raw_ty: &str, src: &[u8]) -> Option<String> {
    let param_name = head(raw_ty);
    if param_name.is_empty() {
        return None;
    }
    let mut scopes = vec![func];
    if let Some(imp) = func
        .parent()
        .and_then(|p| p.parent())
        .filter(|p| p.kind() == "impl_item")
    {
        scopes.push(imp);
    }
    for scope in scopes {
        if let Some(tp) = scope.child_by_field_name("type_parameters") {
            let mut c = tp.walk();
            for child in tp.named_children(&mut c) {
                if child.kind() == "constrained_type_parameter"
                    && child
                        .child_by_field_name("left")
                        .and_then(|x| x.utf8_text(src).ok())
                        == Some(param_name.as_str())
                    && let Some(bounds) = child.child_by_field_name("bounds")
                    && let Some(first_bound) = bounds.named_child(0)
                    && let Ok(b) = first_bound.utf8_text(src)
                {
                    return Some(b.trim().to_string());
                }
            }
        }
        let mut c = scope.walk();
        for child in scope.named_children(&mut c) {
            if child.kind() == "where_clause" {
                let mut wc = child.walk();
                for pred in child.named_children(&mut wc) {
                    if pred.kind() == "where_predicate"
                        && pred
                            .child_by_field_name("left")
                            .and_then(|x| x.utf8_text(src).ok())
                            == Some(param_name.as_str())
                        && let Some(bounds) = pred.child_by_field_name("bounds")
                        && let Some(first_bound) = bounds.named_child(0)
                        && let Ok(b) = first_bound.utf8_text(src)
                    {
                        return Some(b.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

/// A TypeScript or Python type's own class: `Store | null`, `Optional[Store]`, `"Store"` -> `Store`. Arrays, unions of
/// classes and qualified names (`models.Store`) give up; `list[Store]` comes out as `list`, which no project class owns.
pub(super) fn head_dyn(t: &str) -> Option<String> {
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
    let one = one
        .split('&')
        .map(str::trim)
        .find(|p| !matches!(*p, "object" | "unknown" | "any" | "Record<string, any>"))
        .unwrap_or(one);
    let name = one.split(['<', '[']).next()?.trim();
    (!one.contains("[]") && !name.is_empty() && name.chars().all(is_ident))
        .then(|| name.to_string())
}

pub(super) fn is_null_literal(v: Node) -> bool {
    matches!(v.kind(), "none" | "null" | "undefined" | "null_literal")
}

/// TypeScript and Python field specs as (class, field, Option<FieldSpec>): explicit annotations (`attr: T`,
/// `constructor(private readonly r: R)`, `self.x: T`), constructor / class-level initializers, and non-constructor
/// reassignments (so conflicting reassignments are skipped, while still recording the field name).
pub(super) fn class_fields(root: Node, src: &[u8]) -> Vec<(String, String, Option<FieldSpec>)> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("").to_string();
    let clean_ty = |t: String| t.trim_start_matches(':').trim().to_string();
    let mut out = Vec::new();
    // Stack carries (node, enclosing class name, whether inside constructor/init directly, function nesting depth).
    let mut stack: Vec<(Node, Option<std::rc::Rc<str>>, bool, usize)> =
        vec![(root, None, false, 0)];
    while let Some((n, outer, in_ctor, fn_depth)) = stack.pop() {
        let (cls, next_ctor, next_depth) = match n.kind() {
            "class_definition"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration" => (
                owner_name(&n, src)
                    .filter(|s| !s.is_empty())
                    .map(std::rc::Rc::<str>::from),
                false,
                0,
            ),
            // Anonymous `class { ... }` expression or non-arrow JS/TS function gets its own `this`.
            "class" => (
                owner_name(&n, src)
                    .filter(|s| !s.is_empty())
                    .map(std::rc::Rc::<str>::from),
                false,
                0,
            ),
            "function_declaration" | "function_expression" | "function" => (None, false, 0),
            "function_definition" => {
                let name = n
                    .child_by_field_name("name")
                    .and_then(|k| k.utf8_text(src).ok())
                    .unwrap_or("");
                if fn_depth == 0
                    && let Some(cls_name) = outer.as_deref()
                    && !name.is_empty()
                    && n.parent().is_some_and(|p| {
                        p.kind() == "decorated_definition" && {
                            let mut dc = p.walk();
                            p.named_children(&mut dc).any(|d| {
                                d.kind() == "decorator"
                                    && d.utf8_text(src).is_ok_and(|t| t.trim() == "@property")
                            })
                        }
                    })
                    && let Some(ty) = n.child_by_field_name("return_type")
                {
                    out.push((
                        cls_name.to_string(),
                        name.to_string(),
                        Some(FieldSpec::Explicit(clean_ty(text(ty)))),
                    ));
                }
                let ctor = outer.is_some() && fn_depth == 0 && name == "__init__";
                (outer, ctor, fn_depth + 1)
            }
            "method_definition" => {
                let name = n
                    .child_by_field_name("name")
                    .and_then(|k| k.utf8_text(src).ok())
                    .unwrap_or("");
                let mut kc = n.walk();
                let is_getter = n
                    .children(&mut kc)
                    .any(|k| !k.is_named() && k.utf8_text(src).ok() == Some("get"));
                if is_getter
                    && fn_depth == 0
                    && let Some(cls_name) = outer.as_deref()
                    && !name.is_empty()
                {
                    let spec = if let Some(ty) = n.child_by_field_name("return_type") {
                        let raw = clean_ty(text(ty));
                        let resolved = ts_resolve_type_param(n, &raw, src).unwrap_or(raw);
                        Some(FieldSpec::Explicit(resolved))
                    } else {
                        ts_getter_return_expr(n).and_then(|expr| {
                            (!is_null_literal(expr)).then(|| {
                                FieldSpec::Init(receiver_dyn(expr, src, 0).and_then(|(b, s)| {
                                    Some((swap_self_base(b, Some(cls_name))?, s))
                                }))
                            })
                        })
                    };
                    if spec.is_some() {
                        out.push((cls_name.to_string(), name.to_string(), spec));
                    }
                }
                let ctor = outer.is_some() && fn_depth == 0 && name == "constructor";
                (outer, ctor, fn_depth + 1)
            }
            _ => (outer, in_ctor, fn_depth),
        };
        if let Some(cls_name) = cls.as_deref() {
            let assign_spec = |rhs: Node| -> Option<FieldSpec> {
                if is_null_literal(rhs) {
                    return None;
                }
                let resolved = receiver_dyn(rhs, src, 0)
                    .and_then(|(b, s)| Some((swap_self_base(b, Some(cls_name))?, s)));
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
                                            |(b, s)| Some((swap_self_base(b, Some(cls_name))?, s)),
                                        ))
                                    })
                                } else {
                                    assign_spec(rhs)
                                }
                            } else {
                                None
                            };
                            out.push((cls_name.to_string(), text(f), spec));
                        }
                    }
                }
                "public_field_definition" => {
                    if let Some(f) = n.child_by_field_name("name") {
                        let spec = if let Some(t) = n.child_by_field_name("type") {
                            let raw = clean_ty(text(t));
                            let resolved = ts_resolve_type_param(n, &raw, src).unwrap_or(raw);
                            Some(FieldSpec::Explicit(resolved))
                        } else if let Some(val) = n.child_by_field_name("value") {
                            (!is_null_literal(val)).then(|| {
                                FieldSpec::Init(receiver_dyn(val, src, 0).and_then(|(b, s)| {
                                    Some((swap_self_base(b, Some(cls_name))?, s))
                                }))
                            })
                        } else {
                            None
                        };
                        out.push((cls_name.to_string(), text(f), spec));
                    }
                }
                "property_signature"
                    if n.parent().is_some_and(|p| p.kind() == "interface_body") =>
                {
                    if let (Some(f), Some(t)) =
                        (n.child_by_field_name("name"), n.child_by_field_name("type"))
                    {
                        out.push((
                            cls_name.to_string(),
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
                        let raw = clean_ty(text(ty));
                        let resolved = ts_resolve_type_param(n, &raw, src).unwrap_or(raw);
                        out.push((
                            cls_name.to_string(),
                            text(pat),
                            Some(FieldSpec::Explicit(resolved)),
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
pub(super) fn receiver_dyn(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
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
        "super" => ts_super_name(e, src).map(|s| (Base::Type(s), vec![])),
        "identifier" if text(e)? == "self" => Some((Base::Type("Self".into()), vec![])),
        "identifier" => declared_dyn(e, src, depth),
        "member_expression" | "attribute" => {
            let obj = e.child_by_field_name("object")?;
            let m = member(e)?;
            then(obj, Step::Field(m.clone())).or_else(|| {
                ((e.kind() == "member_expression"
                    && obj.kind() == "identifier"
                    && text(obj)?.starts_with(char::is_uppercase))
                    || (e.kind() == "attribute" && obj.kind() == "identifier"))
                    .then(|| Some((Base::Type(text(obj)?), vec![Step::Field(m)])))
                    .flatten()
            })
        }
        "call_expression" | "call" => {
            if e.kind() == "call_expression"
                && !e.parent().is_some_and(|p| p.kind() == "await_expression")
                && let Some(ta) = {
                    let mut kc = e.walk();
                    e.named_children(&mut kc)
                        .find(|k| k.kind() == "type_arguments")
                }
                && ta.named_child_count() == 1
                && let Some(arg) = ta.named_child(0)
                && let Some(ty_text) = text(arg)
                && let Some(name) = head_dyn(&ty_text)
                && !matches!(
                    name.as_str(),
                    "any"
                        | "unknown"
                        | "never"
                        | "object"
                        | "void"
                        | "string"
                        | "number"
                        | "boolean"
                        | "symbol"
                        | "bigint"
                )
            {
                return Some((Base::Type(name), vec![]));
            }
            let f = e.child_by_field_name("function")?;
            match f.kind() {
                "member_expression" | "attribute" => {
                    let obj = f.child_by_field_name("object")?;
                    let m = member(f)?;
                    then(obj, Step::Call(m.clone())).or_else(|| {
                        // Python `pkg.Store(..)`: a class (or function) reached through an imported module (#411).
                        if f.kind() == "attribute" {
                            if m == "ensure_object"
                                && let Some(args) = e.child_by_field_name("arguments")
                                && args.named_child_count() == 1
                                && let Some(arg) =
                                    args.named_child(0).filter(|a| a.kind() == "identifier")
                            {
                                return Some((Base::Type(text(arg)?), vec![]));
                            }
                            let module = py_module_name(obj, src)?;
                            return Some((Base::Call(format!("{module}.{m}")), vec![]));
                        }
                        // TS/JS `Test.createTestingModule(..)`, `NestFactory.create(..)`: static class or exported value call.
                        (obj.kind() == "identifier")
                            .then(|| Some((Base::Static(text(obj)?, m), vec![])))
                            .flatten()
                    })
                }
                // `Store(...)` is a constructor when `Store` is a project class, else `make(...)` returns its declared type.
                "identifier" if e.kind() == "call" && text(f).as_deref() == Some("super") => {
                    py_super_name(e, src).map(|s| (Base::Type(s), vec![]))
                }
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
        "subscript" => {
            let val = e.child_by_field_name("value")?;
            then(val, Step::Call("index".into()))
        }
        "await_expression" => then(e.named_child(0)?, Step::Try),
        "await" | "parenthesized_expression" | "non_null_expression" => {
            receiver_dyn(e.named_child(0)?, src, depth + 1)
        }
        "as_expression" | "satisfies_expression" => {
            if e.kind() == "as_expression"
                && let Some(ty_node) = e.child_by_field_name("type").or_else(|| e.named_child(1))
                && let Some(ty_text) = text(ty_node)
                && let Some(name) = head_dyn(&ty_text)
                && !matches!(
                    name.as_str(),
                    "any"
                        | "unknown"
                        | "never"
                        | "object"
                        | "void"
                        | "string"
                        | "number"
                        | "boolean"
                        | "symbol"
                        | "bigint"
                )
            {
                return Some((Base::Type(name), vec![]));
            }
            receiver_dyn(e.named_child(0)?, src, depth + 1)
        }
        "binary_expression" => {
            let op = e
                .child_by_field_name("operator")
                .and_then(|o| o.utf8_text(src).ok())
                .unwrap_or("");
            if matches!(op, "||" | "??") {
                return e
                    .child_by_field_name("left")
                    .and_then(|l| receiver_dyn(l, src, depth + 1))
                    .or_else(|| {
                        e.child_by_field_name("right")
                            .and_then(|r| receiver_dyn(r, src, depth + 1))
                    });
            }
            None
        }
        _ => None,
    }
}

/// Where a TypeScript or Python variable gets its type before `e`: the nearest declaration or assignment in an enclosing
/// block, or an annotated parameter. A rebinding in between, a loop, `with`, `except` or comprehension variable gives up.
pub(super) fn declared_dyn(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
    let name = e.utf8_text(src).ok()?;
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let mut child = e;
    while let Some(p) = child.parent() {
        match p.kind() {
            "block" | "module" | "statement_block" | "program" => {
                let mut c = p.walk();
                let before: Vec<Node> = p
                    .named_children(&mut c)
                    .filter(|k| {
                        k.kind() != "comment"
                            && !(k.kind() == "expression_statement"
                                && k.named_child(0).is_some_and(|x| x.kind() == "string"))
                    })
                    .take_while(|k| k.end_byte() <= child.start_byte())
                    .collect();
                let mut saw_rebind = false;
                for s in before.iter().rev() {
                    if p.kind() == "statement_block"
                        && !saw_rebind
                        && let Some(ty) = ts_guard_instanceof(*s, name, src)
                    {
                        return Some((Base::Type(ty), vec![]));
                    }
                    if s.kind() == "with_statement" {
                        if let Some(val) = py_with_binding(*s, name, src) {
                            return receiver_dyn(val, src, depth + 1);
                        }
                        continue;
                    }
                    if let Some((ty, value)) = binding(*s, name, src) {
                        return match ty {
                            Some(t) => {
                                let resolved = if p.kind() == "statement_block" {
                                    ts_resolve_type_param(*s, &t, src).unwrap_or(t)
                                } else {
                                    t
                                };
                                Some((Base::Type(resolved), vec![]))
                            }
                            None if !saw_rebind => receiver_dyn(value?, src, depth + 1),
                            None => None,
                        };
                    }
                    if p.kind() == "statement_block"
                        && !saw_rebind
                        && let Some((idx, value)) = ts_array_binding(*s, name, src)
                        && let Some((b, mut steps)) = receiver_dyn(value, src, depth + 1)
                    {
                        steps.push(Step::Field(format!("#{idx}")));
                        return Some((b, steps));
                    }
                    if is_ts_direct_rebind(*s, name, src)
                        || (p.kind() != "statement_block" && rebinds(text(*s), name))
                    {
                        if p.kind() != "statement_block" {
                            return None;
                        }
                        saw_rebind = true;
                    }
                }
                if saw_rebind {
                    return None;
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
                    let ty = param_type(params?, name, src)?;
                    let resolved = ts_resolve_type_param(p, &ty, src).unwrap_or(ty);
                    return Some((Base::Type(resolved), vec![]));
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
            "if_statement" => {
                if let Some(cond) = p.child_by_field_name("condition")
                    && p.child_by_field_name("consequence")
                        .is_some_and(|c| c.id() == child.id())
                {
                    if let Some(val) = py_named_expr(cond, name, src) {
                        return receiver_dyn(val, src, depth + 1);
                    }
                    if let Some(ty) = ts_pos_instanceof(cond, name, src) {
                        return Some((Base::Type(ty), vec![]));
                    }
                }
            }
            "binary_expression" => {
                if p.child_by_field_name("operator")
                    .and_then(|o| o.utf8_text(src).ok())
                    == Some("&&")
                    && p.child_by_field_name("right")
                        .is_some_and(|r| r.id() == child.id())
                    && let Some(left) = p.child_by_field_name("left")
                    && let Some(ty) = ts_pos_instanceof(left, name, src)
                {
                    return Some((Base::Type(ty), vec![]));
                }
            }
            "for_statement" => {
                if let Some(left) = p.child_by_field_name("left")
                    && left.kind() == "identifier"
                    && left.utf8_text(src).ok() == Some(name)
                    && let Some(right) = p.child_by_field_name("right")
                    && let Some((b, mut steps)) = receiver_dyn(right, src, depth + 1)
                {
                    steps.push(Step::Call("iter".into()));
                    return Some((b, steps));
                }
                if has_word(
                    &String::from_utf8_lossy(&src[p.start_byte()..child.start_byte()]),
                    name,
                ) {
                    return None;
                }
            }
            "for_in_statement" | "with_statement" | "except_clause" | "catch_clause"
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
pub(super) fn receiver_java(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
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
pub(super) fn enclosing_classes(n: Node, src: &[u8]) -> Vec<String> {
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
pub(super) fn in_anonymous(n: Node) -> bool {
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
pub(super) fn declared_java(e: Node, src: &[u8], depth: u8) -> Option<(Base, Vec<Step>)> {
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
                    .filter(|k| {
                        k.kind() != "comment"
                            && !(k.kind() == "expression_statement"
                                && k.named_child(0).is_some_and(|x| x.kind() == "string"))
                    })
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
pub(super) fn class_supers(root: Node, src: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "type_alias_declaration"
            && let Some(alias) = n
                .child_by_field_name("name")
                .and_then(|k| k.utf8_text(src).ok())
            && let Some(val) = n.child_by_field_name("value")
            && let Some(base) = val
                .child_by_field_name("name")
                .or_else(|| (val.kind() == "type_identifier").then_some(val))
                .and_then(|k| k.utf8_text(src).ok())
                .filter(|b| !b.is_empty() && b.chars().all(is_ident))
        {
            out.push((alias.to_string(), base.to_string()));
        }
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
pub(super) fn java_supers(root: Node, src: &[u8]) -> Vec<(String, String)> {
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
pub(super) fn assigns(t: &str, name: &str) -> bool {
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
pub(super) fn java_fields(root: Node, src: &[u8]) -> Vec<(String, String, Option<FieldSpec>)> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("").to_string();
    let mut out = Vec::new();
    let mut stack: Vec<(Node, Option<std::rc::Rc<str>>, bool)> = vec![(root, None, false)];
    while let Some((n, outer, in_ctor)) = stack.pop() {
        let (cls, next_ctor) = match n.kind() {
            "class_declaration"
            | "record_declaration"
            | "enum_declaration"
            | "interface_declaration" => (
                owner_name(&n, src)
                    .filter(|s| !s.is_empty())
                    .map(std::rc::Rc::<str>::from),
                false,
            ),
            "class_body"
                if n.parent().is_some_and(|c| {
                    matches!(c.kind(), "object_creation_expression" | "enum_constant")
                }) =>
            {
                (None, false)
            }
            "constructor_declaration" => {
                let ctor = outer.is_some();
                (outer, ctor)
            }
            "method_declaration" => (outer, false),
            _ => (outer, in_ctor),
        };
        if matches!(n.kind(), "class_declaration" | "record_declaration")
            && let Some(cls_name) = cls.as_deref()
        {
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
                                cls_name.to_string(),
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
                        out.push((
                            cls_name.to_string(),
                            text(name),
                            Some(FieldSpec::Explicit(text(ty))),
                        ));
                    }
                }
            }
        } else if n.kind() == "assignment_expression"
            && let Some(cls_name) = cls.as_deref()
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
                    .and_then(|(b, s)| Some((swap_self_base(b, Some(cls_name))?, s)));
                if next_ctor {
                    FieldSpec::Init(resolved)
                } else {
                    FieldSpec::Reassign(resolved)
                }
            });
            out.push((cls_name.to_string(), text(field), spec));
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
pub(super) fn binding<'a>(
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
pub(super) fn param_type(params: Node, name: &str, src: &[u8]) -> Option<String> {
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
pub(super) fn rebinds(t: &str, name: &str) -> bool {
    word_at(t, name).into_iter().any(|i| {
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

/// Extend a TypeScript/JavaScript `method_definition` or `function_declaration` span backwards to include any
/// preceding `decorator` siblings and immediately preceding same-name overload signatures (`method_signature` /
/// `function_signature`, including wrapped in `export_statement`).
pub(super) fn ts_decorated_span(node: &Node, name: &str, src: &[u8]) -> [i32; 4] {
    let matches_overload = |n: Node| -> bool {
        let sig = if n.kind() == "export_statement" {
            let mut c = n.walk();
            n.named_children(&mut c)
                .find(|k| k.kind() == "function_signature")
        } else {
            Some(n)
        };
        let Some(sig) = sig else {
            return false;
        };
        matches!(sig.kind(), "method_signature" | "function_signature")
            && sig
                .child_by_field_name("name")
                .and_then(|k| k.utf8_text(src).ok())
                == Some(name)
    };
    let mut first = if node.kind() == "function_declaration"
        && node
            .parent()
            .is_some_and(|p| p.kind() == "export_statement")
    {
        node.parent().unwrap_or(*node)
    } else {
        *node
    };
    while let Some(prev) = first.prev_named_sibling() {
        if prev.kind() == "decorator" || matches_overload(prev) {
            first = prev;
        } else {
            break;
        }
    }
    let a = first.start_position();
    let b = node.end_position();
    [a.row as i32, a.column as i32, b.row as i32, b.column as i32]
}

/// Resolve a bare generic type parameter name (`T`) to its `extends` constraint or default type from enclosing
/// function, method, class, or interface `type_parameters`.
pub(super) fn ts_resolve_type_param(node: Node, ty: &str, src: &[u8]) -> Option<String> {
    let mut promise_depth = 0usize;
    let mut cur_ty = ty.trim();
    while let Some(inner) = cur_ty
        .strip_prefix("Promise<")
        .and_then(|s| s.strip_suffix('>'))
    {
        promise_depth += 1;
        if promise_depth > MAX_AST_DEPTH {
            return None;
        }
        cur_ty = inner.trim();
    }
    let name = head_dyn(cur_ty)?;
    let mut cur = Some(node);
    while let Some(n) = cur {
        if let Some(tp_list) = n.child_by_field_name("type_parameters") {
            let mut c = tp_list.walk();
            for tp in tp_list.named_children(&mut c) {
                if tp.kind() == "type_parameter"
                    && tp
                        .child_by_field_name("name")
                        .and_then(|k| k.utf8_text(src).ok())
                        == Some(name.as_str())
                {
                    if let Some(constraint) = tp
                        .child_by_field_name("constraint")
                        .or_else(|| tp.child_by_field_name("value"))
                        .and_then(|k| k.utf8_text(src).ok())
                    {
                        let cleaned = constraint
                            .trim()
                            .trim_start_matches("extends")
                            .trim_start_matches('=')
                            .trim();
                        if !cleaned.is_empty() {
                            let mut out = cleaned.to_string();
                            for _ in 0..promise_depth {
                                out = format!("Promise<{out}>");
                            }
                            return Some(out);
                        }
                    }
                    return None;
                }
            }
        }
        cur = n.parent();
    }
    None
}

/// If a getter `method_definition` has a single `return <expr>;` statement in its body, return `<expr>`.
pub(super) fn ts_getter_return_expr<'a>(method: Node<'a>) -> Option<Node<'a>> {
    let body = method.child_by_field_name("body")?;
    let mut c = body.walk();
    let stmts: Vec<Node<'a>> = body.named_children(&mut c).collect();
    let [stmt] = stmts[..] else {
        return None;
    };
    (stmt.kind() == "return_statement")
        .then(|| stmt.named_child(0))
        .flatten()
}

/// Extract module-level TS/JS `const`/`let`/`var` bindings initialized to callables (`export const Get = ...`) or
/// class instances (`export const NestFactory = new NestFactoryStatic()`) that `TAGS_QUERY` does not capture.
pub(super) fn ts_const_defs(root: Node, src: &[u8], defs: &mut Vec<Def>) {
    let existing: FxHashSet<(String, [i32; 4])> =
        defs.iter().map(|d| (d.name.clone(), d.range)).collect();
    let mut c = root.walk();
    for top in root.named_children(&mut c) {
        if top.kind() == "export_statement" {
            let mut ec = top.walk();
            if let Some(ta) = top
                .named_children(&mut ec)
                .find(|k| k.kind() == "type_alias_declaration")
            {
                if let Some(name_node) = ta.child_by_field_name("name")
                    && let Ok(name) = name_node.utf8_text(src)
                    && !existing.contains(&(name.to_string(), range(&name_node)))
                {
                    let sig = truncate_sig(
                        ta.utf8_text(src)
                            .unwrap_or("")
                            .lines()
                            .next()
                            .unwrap_or("")
                            .trim(),
                    );
                    defs.push(Def::new(
                        name.to_string(),
                        "type",
                        range(&name_node),
                        range(&ta),
                        sig,
                    ));
                }
                continue;
            }
        }
        let decl = match top.kind() {
            "lexical_declaration" | "variable_declaration" => top,
            "export_statement" => {
                let mut ec = top.walk();
                let Some(inner) = top
                    .named_children(&mut ec)
                    .find(|k| matches!(k.kind(), "lexical_declaration" | "variable_declaration"))
                else {
                    continue;
                };
                inner
            }
            _ => continue,
        };
        let mut dc = decl.walk();
        for d in decl.named_children(&mut dc) {
            if d.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = d
                .child_by_field_name("name")
                .filter(|n| n.kind() == "identifier")
            else {
                continue;
            };
            let Ok(name) = name_node.utf8_text(src) else {
                continue;
            };
            let r = range(&name_node);
            if existing.contains(&(name.to_string(), r)) {
                continue;
            }
            let Some(val) = d.child_by_field_name("value") else {
                continue;
            };
            let sig = truncate_sig(
                decl.utf8_text(src)
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim(),
            );
            if val.kind() == "new_expression"
                && let Some(ctor) = val
                    .child_by_field_name("constructor")
                    .filter(|n| n.kind() == "identifier")
                && let Ok(cls) = ctor.utf8_text(src)
            {
                let mut def = Def::new(name.to_string(), "value", r, range(&d), sig);
                def.ret = Some(cls.to_string());
                defs.push(def);
                continue;
            }
            if matches!(
                val.kind(),
                "call_expression"
                    | "identifier"
                    | "member_expression"
                    | "parenthesized_expression"
                    | "binary_expression"
                    | "ternary_expression"
                    | "as_expression"
                    | "satisfies_expression"
                    | "non_null_expression"
            ) {
                let mut def = Def::new(name.to_string(), "function", r, r, sig);
                def.ret = d
                    .child_by_field_name("type")
                    .and_then(|t| t.utf8_text(src).ok())
                    .map(|t| t.trim_start_matches(':').trim().to_string());
                defs.push(def);
            }
        }
    }
}

/// Infer `ClassName` (or `Promise<ClassName>` for `async`) when a TS/JS function or method has no return type
/// annotation and its body is a single `return new ClassName(...)`.
pub(super) fn ts_infer_new_return(node: Node, src: &[u8]) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let expr = if body.kind() == "statement_block" {
        let mut c = body.walk();
        let stmts: Vec<Node> = body.named_children(&mut c).collect();
        let [stmt] = stmts[..] else { return None };
        (stmt.kind() == "return_statement")
            .then(|| stmt.named_child(0))
            .flatten()?
    } else {
        body
    };
    if expr.kind() != "new_expression" {
        return None;
    }
    let cls = expr
        .child_by_field_name("constructor")
        .filter(|n| n.kind() == "identifier")
        .and_then(|n| n.utf8_text(src).ok())?;
    let mut kc = node.walk();
    let is_async = node
        .children(&mut kc)
        .any(|k| !k.is_named() && k.utf8_text(src).ok() == Some("async"));
    Some(if is_async {
        format!("Promise<{cls}>")
    } else {
        cls.to_string()
    })
}

/// The `extends` base class name of the enclosing TS/JS class around `super`.
pub(super) fn ts_super_name(node: Node, src: &[u8]) -> Option<String> {
    let mut cur = node.parent();
    while let Some(n) = cur {
        if matches!(
            n.kind(),
            "class_declaration" | "abstract_class_declaration" | "class"
        ) {
            let mut c = n.walk();
            for k in n.children(&mut c) {
                if k.kind() == "class_heritage" {
                    let mut hc = k.walk();
                    for h in k.named_children(&mut hc) {
                        if h.kind() == "extends_clause"
                            && let Some(val) =
                                h.child_by_field_name("value").or_else(|| h.named_child(0))
                            && let Ok(t) = val.utf8_text(src)
                        {
                            return head_dyn(t);
                        }
                    }
                }
            }
            return None;
        }
        cur = n.parent();
    }
    None
}

/// Whether a TS/JS statement directly declares or assigns `name` (not a nested callback like `beforeEach(() => ...)`).
pub(super) fn is_ts_direct_rebind(s: Node, name: &str, src: &[u8]) -> bool {
    let mut stack = vec![(s, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        match node.kind() {
            "lexical_declaration" | "variable_declaration" => {
                let mut c = node.walk();
                if node.named_children(&mut c).any(|d| {
                    d.kind() == "variable_declarator"
                        && d.child_by_field_name("name")
                            .is_some_and(|n| n.utf8_text(src).is_ok_and(|t| has_word(t, name)))
                }) {
                    return true;
                }
            }
            "expression_statement" => {
                if node
                    .named_child(0)
                    .filter(|a| {
                        matches!(
                            a.kind(),
                            "assignment_expression" | "augmented_assignment_expression"
                        )
                    })
                    .and_then(|a| a.child_by_field_name("left"))
                    .is_some_and(|l| l.utf8_text(src).is_ok_and(|t| t.trim() == name))
                {
                    return true;
                }
            }
            "if_statement" | "statement_block" | "else_clause" | "for_statement"
            | "for_in_statement" | "while_statement" | "do_statement" | "try_statement"
            | "catch_clause" | "finally_clause" | "switch_statement" | "switch_body"
            | "switch_case" | "switch_default"
                if depth < MAX_AST_DEPTH =>
            {
                let mut c = node.walk();
                stack.extend(node.named_children(&mut c).map(|k| (k, depth + 1)));
            }
            _ => {}
        }
    }
    false
}

/// Extract TS/JS class fields and interface properties whose type is a `function_type`
/// (e.g. `protected exceptionFactory: (error: string) => any;`, `forwardRef?: () => Type<any>`) as callable methods.
pub(super) fn ts_callable_fields(root: Node, src: &[u8], defs: &mut Vec<Def>) {
    let existing: FxHashSet<(String, [i32; 4])> =
        defs.iter().map(|d| (d.name.clone(), d.range)).collect();
    let mut stack: Vec<(Node, Option<std::rc::Rc<str>>)> = vec![(root, None)];
    while let Some((n, outer)) = stack.pop() {
        let cls: Option<std::rc::Rc<str>> = match n.kind() {
            "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "class" => owner_name(&n, src)
                .filter(|s| !s.is_empty())
                .map(std::rc::Rc::from),
            _ => outer.clone(),
        };
        if let Some(cls_name) = cls.as_deref()
            && matches!(n.kind(), "public_field_definition" | "property_signature")
            && n.child_by_field_name("value").is_none()
            && let Some(name_node) = n.child_by_field_name("name")
            && let Some(ty_node) = n.child_by_field_name("type")
        {
            let mut tc = ty_node.walk();
            let has_fn_ty = ty_node.kind() == "function_type"
                || ty_node
                    .named_children(&mut tc)
                    .any(|k| k.kind() == "function_type");
            if has_fn_ty
                && let Ok(name) = name_node.utf8_text(src)
                && !existing.contains(&(name.to_string(), range(&name_node)))
            {
                let sig = truncate_sig(
                    n.utf8_text(src)
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim(),
                );
                let mut def = Def::new(
                    name.to_string(),
                    "function",
                    range(&name_node),
                    range(&n),
                    sig,
                );
                def.owner = Some(cls_name.to_string());
                defs.push(def);
            }
        }
        let mut c = n.walk();
        for k in n.named_children(&mut c) {
            stack.push((k, cls.clone()));
        }
    }
}

/// `name instanceof Type` (possibly inside `&&` chain), returning `Type`.
pub(super) fn ts_pos_instanceof(n: Node, name: &str, src: &[u8]) -> Option<String> {
    let mut stack = vec![(n, 0usize)];
    while let Some((mut cur, depth)) = stack.pop() {
        if depth > MAX_AST_DEPTH {
            continue;
        }
        while cur.kind() == "parenthesized_expression" {
            let Some(inner) = cur.named_child(0) else {
                break;
            };
            cur = inner;
        }
        if cur.kind() == "binary_expression" {
            let op = cur
                .child_by_field_name("operator")
                .and_then(|o| o.utf8_text(src).ok())
                .unwrap_or("");
            if op == "instanceof" {
                let Some(left) = cur.child_by_field_name("left") else {
                    continue;
                };
                let Some(right) = cur.child_by_field_name("right") else {
                    continue;
                };
                if left.kind() == "identifier"
                    && left.utf8_text(src).ok() == Some(name)
                    && right.kind() == "identifier"
                {
                    return right.utf8_text(src).ok().map(str::to_string);
                }
            } else if op == "&&" && depth < MAX_AST_DEPTH {
                if let Some(right) = cur.child_by_field_name("right") {
                    stack.push((right, depth + 1));
                }
                if let Some(left) = cur.child_by_field_name("left") {
                    stack.push((left, depth + 1));
                }
            }
        }
    }
    None
}

/// `if (!(name instanceof Type)) { return ...; }` (or `throw`), returning `Type` for statements after the guard.
pub(super) fn ts_guard_instanceof(stmt: Node, name: &str, src: &[u8]) -> Option<String> {
    if stmt.kind() != "if_statement" {
        return None;
    }
    let mut cond = stmt.child_by_field_name("condition")?;
    while cond.kind() == "parenthesized_expression" {
        cond = cond.named_child(0)?;
    }
    if cond.kind() != "unary_expression"
        || cond
            .child_by_field_name("operator")
            .and_then(|o| o.utf8_text(src).ok())
            != Some("!")
    {
        return None;
    }
    let inner = cond
        .child_by_field_name("argument")
        .or_else(|| cond.named_child(0))?;
    let ty = ts_pos_instanceof(inner, name, src)?;
    let cons = stmt.child_by_field_name("consequence")?;
    let mut c = cons.walk();
    let exits = matches!(cons.kind(), "return_statement" | "throw_statement")
        || cons
            .named_children(&mut c)
            .any(|k| matches!(k.kind(), "return_statement" | "throw_statement"));
    exits.then_some(ty)
}

/// The first base class name of the enclosing Python `class_definition` around `super()`.
pub(super) fn py_super_name(node: Node, src: &[u8]) -> Option<String> {
    let mut cur = node.parent();
    while let Some(n) = cur {
        if n.kind() == "class_definition" {
            let sup = n.child_by_field_name("superclasses")?;
            let mut c = sup.walk();
            for k in sup.named_children(&mut c) {
                match k.kind() {
                    "identifier" | "attribute" => {
                        return k.utf8_text(src).ok().map(str::to_string);
                    }
                    "subscript" => {
                        return k
                            .child_by_field_name("value")
                            .and_then(|v| v.utf8_text(src).ok())
                            .map(str::to_string);
                    }
                    _ => {}
                }
            }
            return None;
        }
        cur = n.parent();
    }
    None
}

/// Extract element/value type from Python `list[T]`, `Sequence[T]`, `Iterable[T]`, `dict[K, V]`, `Mapping[K, V]`.
fn py_elem_ty(ty: &str, is_index: bool) -> Option<String> {
    let s = ty.trim();
    let open = s.find('[')?;
    let close = s.rfind(']')?;
    let head = s[..open].rsplit('.').next().unwrap_or("").trim();
    let inner = s.get(open + 1..close)?;
    if is_index && matches!(head, "dict" | "Dict" | "Mapping" | "MutableMapping") {
        let mut depth = 0usize;
        for (i, ch) in inner.char_indices() {
            match ch {
                '[' | '(' => depth += 1,
                ']' | ')' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => return Some(inner[i + 1..].trim().to_string()),
                _ => {}
            }
        }
        return None;
    }
    if matches!(
        head,
        "list"
            | "List"
            | "set"
            | "Set"
            | "Sequence"
            | "Iterable"
            | "Collection"
            | "tuple"
            | "Tuple"
    ) {
        let first = inner.split(',').next()?.trim();
        return (!first.is_empty()).then(|| first.to_string());
    }
    None
}

/// Find `(name := expr)` inside a Python condition node.
fn py_named_expr<'a>(node: Node<'a>, name: &str, src: &[u8]) -> Option<Node<'a>> {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "named_expression"
            && n.child_by_field_name("name")
                .and_then(|k| k.utf8_text(src).ok())
                == Some(name)
        {
            return n.child_by_field_name("value");
        }
        let mut c = n.walk();
        for k in n.named_children(&mut c) {
            stack.push(k);
        }
    }
    None
}

/// `with expr as name:` -> `expr`.
fn py_with_binding<'a>(stmt: Node<'a>, name: &str, src: &[u8]) -> Option<Node<'a>> {
    let mut c = stmt.walk();
    for clause in stmt.named_children(&mut c) {
        if clause.kind() != "with_clause" {
            continue;
        }
        let mut ic = clause.walk();
        for item in clause.named_children(&mut ic) {
            if item.kind() != "with_item" {
                continue;
            }
            if let Some(pat) = item.named_child(0).filter(|k| k.kind() == "as_pattern")
                && pat
                    .child_by_field_name("alias")
                    .and_then(|a| a.utf8_text(src).ok())
                    .map(str::trim)
                    == Some(name)
            {
                return pat.named_child(0);
            }
        }
    }
    None
}

/// Extract Python class-body attribute assignments (`response_class = Response`, `jinja_environment = Environment`,
/// etc.) as callable methods on the enclosing class so `self.response_class()` and `app.request_class()` link.
pub(super) fn py_callable_fields(root: Node, src: &[u8], defs: &mut Vec<Def>) {
    let existing: FxHashSet<(String, [i32; 4])> =
        defs.iter().map(|d| (d.name.clone(), d.range)).collect();
    let mut stack: Vec<Node> = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "class_definition" {
            let cls_name = owner_name(&n, src).filter(|s| !s.is_empty());
            if let Some(cls) = cls_name.as_deref()
                && let Some(body) = n.child_by_field_name("body")
            {
                let mut bc = body.walk();
                for stmt in body.named_children(&mut bc) {
                    if stmt.kind() == "expression_statement"
                        && let Some(assign) =
                            stmt.named_child(0).filter(|a| a.kind() == "assignment")
                        && let Some(left) = assign
                            .child_by_field_name("left")
                            .filter(|l| l.kind() == "identifier")
                        && let Ok(name) = left.utf8_text(src)
                        // Only a name bound to another name (`response_class = Response`) can be called through
                        // the class; `x = 1`, `names = []` or `n = f()` are data, and ALL_CAPS ones are constants.
                        && assign.child_by_field_name("right").is_some_and(|r| {
                            matches!(r.kind(), "identifier" | "attribute")
                                && r.utf8_text(src).is_ok_and(|t| {
                                    let last = t.rsplit('.').next().unwrap_or(t);
                                    !(last.len() > 1
                                        && last
                                            .chars()
                                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                                })
                        })
                        && !existing.contains(&(name.to_string(), range(&left)))
                    {
                        let sig = truncate_sig(
                            stmt.utf8_text(src)
                                .unwrap_or("")
                                .lines()
                                .next()
                                .unwrap_or("")
                                .trim(),
                        );
                        let mut def = Def::new(
                            name.to_string(),
                            "function",
                            range(&left),
                            range(&stmt),
                            sig,
                        );
                        def.owner = Some(cls.to_string());
                        defs.push(def);
                    }
                }
            }
            let mut c = n.walk();
            for k in n.named_children(&mut c) {
                stack.push(k);
            }
            continue;
        }
        let mut c = n.walk();
        for k in n.named_children(&mut c) {
            stack.push(k);
        }
    }
}

/// Extract module-level Python annotated/call-initialized globals (`current_app: FlaskProxy = ...`,
/// `g: _AppCtxGlobalsProxy = ...`, `app = Flask(...)`) as `value` definitions.
pub(super) fn py_value_defs(root: Node, src: &[u8], defs: &mut Vec<Def>) {
    let existing: FxHashSet<(String, [i32; 4])> =
        defs.iter().map(|d| (d.name.clone(), d.range)).collect();
    let mut c = root.walk();
    for stmt in root.named_children(&mut c) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(assign) = stmt.named_child(0).filter(|a| a.kind() == "assignment") else {
            continue;
        };
        let Some(left) = assign
            .child_by_field_name("left")
            .filter(|l| l.kind() == "identifier")
        else {
            continue;
        };
        let Ok(name) = left.utf8_text(src) else {
            continue;
        };
        let r = range(&left);
        let ret = assign
            .child_by_field_name("type")
            .and_then(|t| t.utf8_text(src).ok())
            .map(|t| t.trim_start_matches(':').trim().to_string())
            .or_else(|| {
                let rhs = assign.child_by_field_name("right")?;
                match receiver_dyn(rhs, src, 0) {
                    Some((Base::Call(f), s)) if s.is_empty() => {
                        Some(f.rsplit('.').next().unwrap_or(&f).to_string())
                    }
                    Some((Base::Type(t), s)) if s.is_empty() => Some(t),
                    _ => None,
                }
            });
        if let Some(ret) = ret {
            if let Some(d) = defs.iter_mut().find(|d| {
                d.name == name
                    && d.range == r
                    && (d.kind == "type" || (d.kind == "value" && d.ret.is_none()))
            }) {
                d.kind = "value";
                d.ret = Some(ret);
                continue;
            }
            if existing.contains(&(name.to_string(), r)) {
                continue;
            }
            let sig = truncate_sig(
                stmt.utf8_text(src)
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim(),
            );
            let mut def = Def::new(name.to_string(), "value", r, range(&stmt), sig);
            def.ret = Some(ret);
            defs.push(def);
        }
    }
}

/// Extract TypeScript `call_expression` nodes with `type_arguments` (`this.validate<T>(...)`, `foo<T>(...)`)
/// that tree-sitter-typescript's built-in `TAGS_QUERY` skips.
pub(super) fn ts_generic_calls(root: Node, src: &[u8], calls: &mut Vec<Call>) {
    let existing: FxHashSet<[i32; 4]> = calls.iter().map(|c| c.range).collect();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "call_expression"
            && {
                let mut kc = node.walk();
                node.named_children(&mut kc)
                    .any(|k| k.kind() == "type_arguments")
            }
            && let Some(f) = node.child_by_field_name("function")
        {
            let name_node = match f.kind() {
                "identifier" => Some(f),
                "member_expression" => f.child_by_field_name("property"),
                _ => None,
            };
            if let Some(n) = name_node
                && let Ok(text) = n.utf8_text(src)
            {
                let r = range(&n);
                if !existing.contains(&r) {
                    let (qualifier, member) = qualifier(&node, &n, src);
                    let recv = if member {
                        f.child_by_field_name("object")
                            .and_then(|o| receiver_dyn(o, src, 0))
                            .and_then(|(b, s)| {
                                let o = impl_owner(&node, src);
                                Some((swap_self_base(b, o.as_deref())?, s))
                            })
                    } else {
                        None
                    };
                    let mut call = Call::new(text.into(), qualifier, r);
                    call.member = member;
                    call.recv = recv;
                    calls.push(call);
                }
            }
        }
        let mut c = node.walk();
        for k in node.named_children(&mut c) {
            stack.push(k);
        }
    }
}

/// `const [_, x] = expr` -> `(1, expr)`.
fn ts_array_binding<'a>(s: Node<'a>, name: &str, src: &[u8]) -> Option<(usize, Node<'a>)> {
    if !matches!(s.kind(), "lexical_declaration" | "variable_declaration") {
        return None;
    }
    let mut c = s.walk();
    for d in s.named_children(&mut c) {
        if d.kind() != "variable_declarator" {
            continue;
        }
        let Some(pat) = d
            .child_by_field_name("name")
            .filter(|n| n.kind() == "array_pattern")
        else {
            continue;
        };
        let mut pc = pat.walk();
        for (idx, elem) in pat.named_children(&mut pc).enumerate() {
            if elem.kind() == "identifier" && elem.utf8_text(src).ok() == Some(name) {
                return Some((idx, d.child_by_field_name("value")?));
            }
        }
    }
    None
}

/// Extract the `idx`-th element of a TS tuple type `[A, B, ...]`.
fn ts_tuple_elem(ty: &str, idx: usize) -> Option<String> {
    let inner = ty.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut cur_idx = 0usize;
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if cur_idx == idx {
                    return Some(inner[start..i].trim().to_string());
                }
                cur_idx += 1;
                start = i + 1;
            }
            _ => {}
        }
    }
    (cur_idx == idx).then(|| inner[start..].trim().to_string())
}

/// Whether a TS/JS definition node sits inside an enclosing function/method body (a local function/class).
fn has_enclosing_ts_fn(mut node: Node) -> bool {
    while let Some(p) = node.parent() {
        if matches!(
            p.kind(),
            "function_declaration"
                | "method_definition"
                | "function_expression"
                | "function"
                | "arrow_function"
        ) {
            return true;
        }
        node = p;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_elem_ty_handles_malformed_brackets_without_panicking() {
        assert_eq!(py_elem_ty("][", false), None);
        assert_eq!(py_elem_ty("][", true), None);
        assert_eq!(py_elem_ty("list][int", false), None);
    }

    #[test]
    fn ts_resolve_type_param_caps_nested_promise_depth() {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        let src = b"function f<T extends string>(): T { return '' as T; }";
        let tree = parser.parse(src, None).unwrap();
        let fn_node = tree.root_node().named_child(0).unwrap();
        let deep = format!("{}T{}", "Promise<".repeat(600), ">".repeat(600));
        assert_eq!(ts_resolve_type_param(fn_node, &deep, src), None);
    }

    #[test]
    fn extract_skips_ast_exceeding_max_depth() {
        let mut src = String::new();
        for _ in 0..600 {
            src.push_str("if (x) { ");
        }
        src.push_str("const y = 1;");
        for _ in 0..600 {
            src.push_str(" }");
        }
        let mut compiled = Compiled::default();
        if let Some(c) = compile(Lang::Ts) {
            compiled.insert(Lang::Ts, c);
        }
        let mut worker = Worker::new();
        let facts = extract(
            &Lang::Ts,
            src.as_bytes(),
            &mut worker,
            &compiled,
            None,
            &FxHashMap::default(),
        );
        assert!(facts.defs.is_empty());
    }

    #[test]
    fn cached_queries_reuse_same_allocation() {
        let a = compiled_lang(Lang::Rust).unwrap();
        let b = compiled_lang(Lang::Rust).unwrap();
        assert!(std::ptr::eq(a, b));
        let ra = rust_fields_query().unwrap();
        let rb = rust_fields_query().unwrap();
        assert!(std::ptr::eq(ra, rb));
        assert!(compiled_lang(Lang::Cobol).is_none());
    }
}
