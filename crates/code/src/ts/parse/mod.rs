use super::{
    Base, Call, Def, Document, FactsCache, FileFacts, JS_CONSTRUCTOR, JS_REEXPORTS, Lang, MAX_FILE,
    PyAll, PyImport, RUST_FIELDS, RUST_PATH_CALLS, ReExport, ReadOutcome, Seen, SkippedFile,
    TsConfigMap, c, cobol, cpp, cpp_plugin, grammar, hlasm, jcl, lang_of, link, load_tsconfigs,
    mtime_ns, py_module_name, qualifier, resolve, safe_read_repo_bytes, safe_read_repo_file,
    safe_read_repo_file_outcome, strip_js_ext,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;
use tree_sitter::{Language, Parser, Query, QueryCursor};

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

struct LoadState {
    loaded: Loaded,
    skipped: Vec<SkippedFile>,
    root: std::path::PathBuf,
    canon_root: Option<std::path::PathBuf>,
    /// True when `loaded.files[i].2` was intentionally left empty because its stamp was pre-verified unchanged.
    lazy: Vec<bool>,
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
    pub(super) skipped: Vec<SkippedFile>,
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
    let mut prior = crate::sync::take_replay_prior();
    let capture_replay = prior.is_some() || crate::sync::wants_replay_capture();
    let mut state = load_state(root, all, max_files, max_bytes);
    let facts = extract_all(&mut state, cache);
    let (linked, prepared_reuse) = {
        let tables = resolve::Tables::new(&state.loaded, &facts).with_lazy(
            state.root.as_path(),
            state.canon_root.as_deref(),
            &state.lazy,
        );
        let resolver = resolve::Resolver::new(&tables, &facts.rust_links);
        if let Some((linked, prepared)) = prior.as_mut().and_then(|p| {
            incremental_refs::try_relink(
                p,
                project,
                &state,
                &facts,
                &resolver,
                guesses,
                record_rules,
            )
        }) {
            (linked, Some(prepared))
        } else {
            drop(prior);
            let linked = link::link_calls(
                project,
                &resolver,
                &facts.calls,
                &facts.cobol_field_refs,
                guesses,
                record_rules,
            );
            (linked, None)
        }
    };
    if capture_replay {
        let outcome = if let Some(prepared) = prepared_reuse {
            Some(prepared.finish(facts))
        } else {
            incremental_refs::capture_full(
                project,
                &state,
                facts,
                guesses,
                record_rules,
                linked.resolved,
                &linked.rules,
            )
        };
        if let Some(outcome) = outcome {
            crate::sync::set_replay_outcome(outcome);
        }
    }
    Ok(Built {
        docs: linked.docs,
        resolved: linked.resolved,
        rules: linked.rules,
        seen: state.loaded.seen,
        skipped: state.skipped,
        truncated: state.loaded.truncated,
    })
}

enum FileReadResult {
    Read(usize, Vec<u8>, std::fs::Metadata, String),
    TooLarge(usize, std::fs::Metadata),
}

/// Read the source files among `all`, in order, until a cap ends the walk, and the project-wide facts beside them.
fn load_state(root: &Path, all: Vec<String>, max_files: usize, max_bytes: u64) -> LoadState {
    let mut files: Vec<(String, Lang, Vec<u8>)> = Vec::new();
    let mut lazy: Vec<bool> = Vec::new();
    let mut seen: Vec<Seen> = Vec::new();
    let mut skipped: Vec<SkippedFile> = Vec::new();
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
    let verified = crate::sync::take_verified_stamps(root);
    enum Candidate {
        Verified(String, Lang, Seen),
        NeedRead(String, Lang),
    }
    let mut candidates: Vec<Candidate> = Vec::new();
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
        if let Some(v) = verified.as_ref().and_then(|map| map.get(&rel))
            && let Some((_, meta)) =
                crate::ts::walk::safe_repo_file_meta(root, &rel, &mut clean_dirs, &mut bad_dirs)
            && meta.len() <= MAX_FILE
            && meta.len() == v.size
            && mtime_ns(&meta) == v.mtime
        {
            candidates.push(Candidate::Verified(rel, l, v.clone()));
        } else {
            candidates.push(Candidate::NeedRead(rel, l));
        }
    }
    enum ReadSlot {
        Read(Vec<u8>, std::fs::Metadata, String),
        TooLarge(std::fs::Metadata),
    }
    let mut read_slots: Vec<Option<ReadSlot>> = (0..candidates.len()).map(|_| None).collect();
    let need_read_indices: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| matches!(c, Candidate::NeedRead(..)).then_some(i))
        .collect();
    let threads = if need_read_indices.len() < 4 {
        1
    } else {
        parse_threads().min(need_read_indices.len())
    };
    let batch_size = max_files.clamp(64, 1024);
    let mut read_cursor = 0usize;
    let mut cand_cursor = 0usize;
    'outer: while cand_cursor < candidates.len() {
        // Lazily read the next batch of uncached files so we never read far past `max_files` / `max_bytes`.
        if read_cursor < need_read_indices.len() && need_read_indices[read_cursor] == cand_cursor {
            let batch_end = (read_cursor + batch_size).min(need_read_indices.len());
            let batch = &need_read_indices[read_cursor..batch_end];
            if threads <= 1 || batch.len() < 4 {
                for &idx in batch {
                    if let Candidate::NeedRead(rel, _) = &candidates[idx] {
                        match safe_read_repo_file_outcome(
                            root,
                            canon_root.as_deref(),
                            rel,
                            MAX_FILE,
                            &mut clean_dirs,
                            &mut bad_dirs,
                        ) {
                            Some(ReadOutcome::Read(b, meta)) => {
                                let sha = footnote_core::hash(&b);
                                read_slots[idx] = Some(ReadSlot::Read(b, meta, sha));
                            }
                            Some(ReadOutcome::TooLarge(meta)) => {
                                read_slots[idx] = Some(ReadSlot::TooLarge(meta));
                            }
                            None => {}
                        }
                    }
                }
            } else {
                let next = std::sync::atomic::AtomicUsize::new(0);
                let batch_workers = threads.min(batch.len());
                let canon = canon_root.as_deref();
                let cands_ref = &candidates;
                let results: Vec<Vec<FileReadResult>> = std::thread::scope(|s| {
                    let run = || {
                        let mut local_clean = FxHashSet::default();
                        let mut local_bad = FxHashSet::default();
                        let mut done = Vec::new();
                        loop {
                            let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&idx) = batch.get(at) else { break };
                            if let Candidate::NeedRead(rel, _) = &cands_ref[idx] {
                                match safe_read_repo_file_outcome(
                                    root,
                                    canon,
                                    rel,
                                    MAX_FILE,
                                    &mut local_clean,
                                    &mut local_bad,
                                ) {
                                    Some(ReadOutcome::Read(b, meta)) => {
                                        let sha = footnote_core::hash(&b);
                                        done.push(FileReadResult::Read(idx, b, meta, sha));
                                    }
                                    Some(ReadOutcome::TooLarge(meta)) => {
                                        done.push(FileReadResult::TooLarge(idx, meta));
                                    }
                                    None => {}
                                }
                            }
                        }
                        done
                    };
                    let handles: Vec<_> = (1..batch_workers).map(|_| s.spawn(run)).collect();
                    let mut all_res = vec![run()];
                    for h in handles {
                        match h.join() {
                            Ok(r) => all_res.push(r),
                            Err(p) => std::panic::resume_unwind(p),
                        }
                    }
                    all_res
                });
                for res in results.into_iter().flatten() {
                    match res {
                        FileReadResult::Read(idx, b, meta, sha) => {
                            read_slots[idx] = Some(ReadSlot::Read(b, meta, sha));
                        }
                        FileReadResult::TooLarge(idx, meta) => {
                            read_slots[idx] = Some(ReadSlot::TooLarge(meta));
                        }
                    }
                }
            }
            read_cursor = batch_end;
        }
        // Drain all ready candidates in deterministic sorted path order.
        let ready_end = if read_cursor < need_read_indices.len() {
            need_read_indices[read_cursor]
        } else {
            candidates.len()
        };
        while cand_cursor < ready_end {
            let idx = cand_cursor;
            cand_cursor += 1;
            match &candidates[idx] {
                Candidate::Verified(rel, l, v) => {
                    if files.len() >= max_files {
                        truncated = Some("file count cap");
                        break 'outer;
                    }
                    let len = v.size;
                    if held.saturating_add(len) > max_bytes {
                        truncated = Some("source byte budget");
                        break 'outer;
                    }
                    held += len;
                    if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) {
                        js_stems.insert(strip_js_ext(rel).to_string());
                    }
                    seen.push(v.clone());
                    files.push((rel.clone(), *l, Vec::new()));
                    lazy.push(true);
                }
                Candidate::NeedRead(rel, l) => {
                    if files.len() >= max_files {
                        truncated = Some("file count cap");
                        break 'outer;
                    }
                    let (b, meta, sha) = match read_slots[idx].take() {
                        Some(ReadSlot::Read(b, meta, sha)) => (b, meta, sha),
                        Some(ReadSlot::TooLarge(meta)) => {
                            skipped.push(SkippedFile {
                                path: rel.clone(),
                                size: meta.len(),
                                mtime: mtime_ns(&meta),
                            });
                            continue;
                        }
                        None => continue,
                    };
                    // `.asm`/`.s` files are HLASM only when they contain mainframe HLASM markers (never x86/ARM).
                    if *l == Lang::Hlasm
                        && hlasm::needs_marker_sniff(rel)
                        && !hlasm::looks_like_hlasm(&b)
                    {
                        skipped.push(SkippedFile {
                            path: rel.clone(),
                            size: meta.len(),
                            mtime: mtime_ns(&meta),
                        });
                        continue;
                    }
                    // Skip minified JS/TS/CSS bundles (#1158).
                    if crate::ts::walk::is_minified_or_bundle(rel, Some(&b)) {
                        skipped.push(SkippedFile {
                            path: rel.clone(),
                            size: meta.len(),
                            mtime: mtime_ns(&meta),
                        });
                        continue;
                    }
                    // Deterministic: the first file that would pass the budget ends the walk, so a later small file is not
                    // taken in its place and the same repository always yields the same set.
                    let len = b.len() as u64;
                    if held.saturating_add(len) > max_bytes {
                        truncated = Some("source byte budget");
                        break 'outer;
                    }
                    held += len;
                    if matches!(l, Lang::Ts | Lang::Tsx | Lang::Js) {
                        js_stems.insert(strip_js_ext(rel).to_string());
                    }
                    seen.push(Seen {
                        path: rel.clone(),
                        size: meta.len(),
                        mtime: mtime_ns(&meta),
                        sha,
                    });
                    files.push((rel.clone(), *l, b));
                    lazy.push(false);
                }
            }
        }
    }
    LoadState {
        loaded: Loaded {
            files,
            seen,
            tsconfigs,
            crates,
            js_stems,
            truncated,
        },
        skipped,
        root: root.to_path_buf(),
        canon_root,
        lazy,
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
            let name = super::cargo_package_name(&text)?;
            Some((name, p.trim_end_matches("Cargo.toml").to_string()))
        })
        .collect()
}

/// The facts of every file: read from the cache where the file's content and the project's closure macros are unchanged,
/// parsed otherwise.
fn extract_all(state: &mut LoadState, cache: &mut dyn FactsCache) -> Extracted {
    let loaded = &mut state.loaded;
    let rust_fields = rust_fields_query();
    // Rust macros defined in the project that turn `m!(name, |..| body)` into a function (#413), name -> is a test wrapper.
    let (closure_macros, mut pre_trees) = {
        let shas: Vec<&str> = loaded.seen.iter().map(|f| f.sha.as_str()).collect();
        project_closure_macros(&loaded.files, &shas, &state.lazy, cache)
    };
    let macro_fp = macro_fingerprint(&closure_macros);
    let mut fps: Vec<&str> = loaded
        .files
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
    let prefetch_keys: Vec<(String, String, String)> = loaded
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.0.clone(), loaded.seen[i].sha.clone(), fps[i].to_string()))
        .collect();
    let _prefetch = crate::sync::PrefetchFactsGuard::install(prefetch_keys);
    // The cache is read here, one thread, and written in file order below; only the files it lacks are parsed, in parallel.
    let mut cached: Vec<Option<FileFacts>> = loaded
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| cache.facts(&f.0, &loaded.seen[i].sha, fps[i]))
        .collect();
    let mut missing: Vec<usize> = (0..loaded.files.len())
        .filter(|&i| cached[i].is_none())
        .collect();
    // Materialize bytes lazily only for verified-unchanged files that missed the facts cache.
    if missing.iter().any(|&i| state.lazy[i]) {
        let mut clean_dirs = FxHashSet::default();
        let mut bad_dirs = FxHashSet::default();
        let mut unread = FxHashSet::default();
        for &i in &missing {
            if !state.lazy[i] {
                continue;
            }
            if let Some((b, meta)) = safe_read_repo_file(
                &state.root,
                state.canon_root.as_deref(),
                &loaded.files[i].0,
                MAX_FILE,
                &mut clean_dirs,
                &mut bad_dirs,
            ) {
                let sha = footnote_core::hash(&b);
                if sha != loaded.seen[i].sha {
                    loaded.seen[i].size = meta.len();
                    loaded.seen[i].mtime = mtime_ns(&meta);
                    loaded.seen[i].sha = sha;
                }
                loaded.files[i].2 = b;
            } else {
                unread.insert(i);
            }
            state.lazy[i] = false;
        }
        if !unread.is_empty() {
            let mut remap: Vec<Option<usize>> = Vec::with_capacity(loaded.files.len());
            let mut removed_js = false;
            let mut next = 0usize;
            for (i, file) in loaded.files.iter().enumerate() {
                if unread.contains(&i) {
                    if matches!(file.1, Lang::Ts | Lang::Tsx | Lang::Js) {
                        removed_js = true;
                    }
                    remap.push(None);
                } else {
                    remap.push(Some(next));
                    next += 1;
                }
            }
            fn retain_keep<T>(v: &mut Vec<T>, remap: &[Option<usize>]) {
                let mut i = 0usize;
                v.retain(|_| {
                    let keep = remap[i].is_some();
                    i += 1;
                    keep
                });
            }
            retain_keep(&mut loaded.files, &remap);
            retain_keep(&mut loaded.seen, &remap);
            retain_keep(&mut state.lazy, &remap);
            retain_keep(&mut cached, &remap);
            retain_keep(&mut fps, &remap);
            missing = missing.into_iter().filter_map(|i| remap[i]).collect();
            pre_trees = pre_trees
                .into_iter()
                .filter_map(|(i, t)| remap[i].map(|ni| (ni, t)))
                .collect();
            if removed_js {
                loaded.js_stems = loaded
                    .files
                    .iter()
                    .filter(|(_, l, _)| matches!(l, Lang::Ts | Lang::Tsx | Lang::Js))
                    .map(|(p, ..)| strip_js_ext(p).to_string())
                    .collect();
            }
        }
    }
    let extracted = extract_files_with_trees(
        &loaded.files,
        &missing,
        rust_fields,
        &closure_macros,
        parse_threads(),
        (!pre_trees.is_empty()).then_some(pre_trees),
    );
    for (&i, f) in missing.iter().zip(extracted) {
        cache.put_facts(&loaded.files[i].0, &loaded.seen[i].sha, fps[i], &f);
        cached[i] = Some(f);
    }
    let mut extracted = Extracted::merge(cached);
    mark_test_mod_files(&mut extracted, &loaded.files);
    if loaded.files.iter().any(|f| f.1 == Lang::Cpp) {
        cpp::finish(&mut extracted.defs, &loaded.files);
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
#[cfg(test)]
pub(super) fn extract_files(
    files: &[(String, Lang, Vec<u8>)],
    work: &[usize],
    rust_fields: Option<&Query>,
    closure_macros: &FxHashMap<String, bool>,
    threads: usize,
) -> Vec<FileFacts> {
    extract_files_with_trees(files, work, rust_fields, closure_macros, threads, None)
}

pub(super) fn extract_files_with_trees(
    files: &[(String, Lang, Vec<u8>)],
    work: &[usize],
    rust_fields: Option<&Query>,
    closure_macros: &FxHashMap<String, bool>,
    threads: usize,
    pre_trees: Option<FxHashMap<usize, tree_sitter::Tree>>,
) -> Vec<FileFacts> {
    let mut order: Vec<usize> = (0..work.len()).collect();
    order.sort_by_key(|&k| std::cmp::Reverse(files[work[k]].2.len()));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let pre_trees = pre_trees.map(std::sync::Mutex::new);
    let run = || {
        let mut w = Worker::new();
        let mut done: Vec<(usize, FileFacts)> = Vec::new();
        loop {
            let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(&k) = order.get(at) else { break };
            let file_idx = work[k];
            let (path, l, src) = &files[file_idx];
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
                let pre = pre_trees
                    .as_ref()
                    .and_then(|m| m.lock().ok().and_then(|mut map| map.remove(&file_idx)));
                extract_with_tree(
                    l,
                    src,
                    pre,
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
mod dyn_lang;
mod extract;
mod java;
mod python;
mod rust;
mod rust_macros;
mod ts_js;
mod type_env;

pub(super) use dyn_lang::{class_fields, class_supers, head_dyn, is_null_literal, receiver_dyn};
pub(crate) use extract::ast_depth_exceeds;
#[cfg(test)]
pub(super) use extract::extract;
use extract::extract_with_tree;
pub(super) use extract::{
    LocalBindings, MAX_AST_DEPTH, SmallIdx, assigns, binding, binds_locally, bytes_has_word,
    first_line_sig, has_word, is_ident, narrow, owner_name, param_type, rebinds, swap_self,
    swap_self_base,
};
pub(super) use java::{enclosing_classes, in_anonymous, java_fields, java_supers, receiver_java};
pub(super) use python::{
    py_callable_fields, py_named_expr, py_super_name, py_value_defs, py_with_binding,
};
pub(crate) use rust::rust_node_is_test_scope;
#[cfg(test)]
pub(super) use rust::{MAX_CFG_DEPTH, cfg_expr_requires_test};
pub(super) use rust::{
    declared, impl_names_a_path, impl_owner, receiver, rust_attr_is_cfg_test, rust_is_test_def,
    rust_preceding_attr_matches, rust_use_orig_name,
};
pub(super) use rust_macros::{
    MacroFn, project_closure_macros, rust_extra_and_trait_links, rust_macro_closures,
    rust_tuple_variants,
};
pub(super) use ts_js::{
    has_enclosing_ts_fn, is_dom_event_handler_assign, is_ts_direct_rebind, ts_array_binding,
    ts_callable_and_generic, ts_const_defs, ts_decorated_span, ts_getter_return_expr,
    ts_guard_instanceof, ts_infer_new_return, ts_pos_instanceof, ts_resolve_type_param,
    ts_super_name,
};
#[cfg(test)]
pub(super) use type_env::generic_arg;
#[cfg(test)]
use type_env::py_elem_ty;
pub(super) use type_env::{FieldMap, TypeEnv, head, resolve_type, unwrap_ty};

mod incremental_refs;
pub(crate) use incremental_refs::{RustReplay, RustReplayOutcome};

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

    fn extract_lang(l: Lang, src: &str) -> FileFacts {
        let mut compiled = Compiled::default();
        if let Some(c) = compile(l) {
            compiled.insert(l, c);
        }
        let mut worker = Worker::new();
        extract(
            &l,
            src.as_bytes(),
            &mut worker,
            &compiled,
            None,
            &FxHashMap::default(),
        )
    }

    #[test]
    fn python_script_vars_are_not_emitted_as_types() {
        let src = r#"from pathlib import Path
import subprocess

root = Path(__file__).resolve().parent
cmd = ["node", "build.js"]
r = subprocess.run(cmd)
p = root / "index.html"
html = p.read_text()
css = "body {}"
install = True
"#;
        let facts = extract_lang(Lang::Python, src);
        let type_defs: Vec<&str> = facts
            .defs
            .iter()
            .filter(|d| d.kind == "type")
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            type_defs.is_empty(),
            "script variables must not be kind=type: {type_defs:?}"
        );
        assert!(
            facts.defs.iter().all(|d| !d.name.trim().is_empty()),
            "blank-name def emitted"
        );
    }

    #[test]
    fn python_class_emits_no_blank_names_or_self_attrs() {
        let src = r#"from pathlib import Path

class InvestmentTracker:
    FLAT_TAX_RATE = 0.314

    def __init__(self, data_path: Path, book_path: Path):
        self.data_path = data_path
        self.book_path = book_path

class :
    pass

def ():
    pass
"#;
        let facts = extract_lang(Lang::Python, src);
        let names: Vec<(&str, &str)> = facts
            .defs
            .iter()
            .map(|d| (d.name.as_str(), d.kind))
            .collect();
        assert!(
            names.iter().all(|(n, _)| !n.trim().is_empty()),
            "unexpected blank-name defs: {names:?}"
        );
        assert!(
            !names
                .iter()
                .any(|(n, _)| matches!(*n, "data_path" | "book_path" | "FLAT_TAX_RATE")),
            "class constant or self.<attr> must not be emitted as defs: {names:?}"
        );
        assert!(names.contains(&("InvestmentTracker", "type")), "{names:?}");
        assert!(names.contains(&("__init__", "function")), "{names:?}");
    }

    #[test]
    fn js_dom_event_handler_assignments_are_skipped() {
        let src = r#"const script = document.createElement("script");
script.onload = () => initApp();
script.onerror = function() { reportErr(); };
window.onmessage = () => {};
el.onclick = () => {};
obj.once = () => {};
Deno.upgradeWebSocket = () => {};

function foo() { return 1; }
const bar = () => 2;
"#;
        let facts = extract_lang(Lang::Js, src);
        let fns: Vec<&str> = facts
            .defs
            .iter()
            .filter(|d| d.kind == "function")
            .map(|d| d.name.as_str())
            .collect();
        for skipped in ["onload", "onerror", "onmessage", "onclick"] {
            assert!(
                !fns.contains(&skipped),
                "DOM event handler {skipped} must not be a standalone function def: {fns:?}"
            );
        }
        for kept in ["foo", "bar", "once", "upgradeWebSocket"] {
            assert!(
                fns.contains(&kept),
                "expected function def {kept} to be kept: {fns:?}"
            );
        }
        assert!(
            facts.calls.iter().any(|c| c.name == "initApp"),
            "calls inside DOM handler body should still be extracted"
        );
        assert!(
            facts.calls.iter().any(|c| c.name == "reportErr"),
            "calls inside DOM handler body should still be extracted"
        );
    }

    #[test]
    fn unreadable_lazy_entry_is_skipped_and_does_not_poison_facts_cache() {
        struct RecordingCache {
            puts: Vec<(String, String)>,
        }
        impl FactsCache for RecordingCache {
            fn facts(&mut self, _: &str, _: &str, _: &str) -> Option<FileFacts> {
                None
            }
            fn put_facts(&mut self, path: &str, sha: &str, _: &str, _: &FileFacts) {
                self.puts.push((path.to_string(), sha.to_string()));
            }
            fn macros(&mut self, _: &str, _: &str) -> Option<Vec<(String, Option<bool>)>> {
                None
            }
            fn put_macros(&mut self, _: &str, _: &str, _: &[(String, Option<bool>)]) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("live.rs"), "pub fn live() {}\n").unwrap();
        let canon = std::fs::canonicalize(root).ok();
        let mut js_stems = FxHashSet::default();
        js_stems.insert("gone_js".to_string());
        let mut state = LoadState {
            loaded: Loaded {
                files: vec![
                    ("gone.rs".to_string(), Lang::Rust, Vec::new()),
                    ("gone_js.js".to_string(), Lang::Js, Vec::new()),
                    ("live.rs".to_string(), Lang::Rust, Vec::new()),
                ],
                seen: vec![
                    Seen {
                        path: "gone.rs".to_string(),
                        size: 16,
                        mtime: 1,
                        sha: "real-sha-of-gone".to_string(),
                    },
                    Seen {
                        path: "gone_js.js".to_string(),
                        size: 10,
                        mtime: 1,
                        sha: "real-sha-of-gone-js".to_string(),
                    },
                    Seen {
                        path: "live.rs".to_string(),
                        size: 17,
                        mtime: 1,
                        sha: "sha-of-live".to_string(),
                    },
                ],
                tsconfigs: TsConfigMap::default(),
                crates: FxHashMap::default(),
                js_stems,
                truncated: None,
            },
            skipped: Vec::new(),
            root: root.to_path_buf(),
            canon_root: canon,
            lazy: vec![true, true, true],
        };
        let mut cache = RecordingCache { puts: Vec::new() };
        let extracted = extract_all(&mut state, &mut cache);
        assert!(
            !cache
                .puts
                .iter()
                .any(|(p, _)| p == "gone.rs" || p == "gone_js.js"),
            "unreadable lazy entry must not poison facts cache: {:?}",
            cache.puts
        );
        assert!(
            !state
                .loaded
                .seen
                .iter()
                .any(|s| s.path == "gone.rs" || s.path == "gone_js.js"),
            "unreadable lazy entry must be dropped from seen: {:?}",
            state.loaded.seen
        );
        assert!(
            !state
                .loaded
                .files
                .iter()
                .any(|(p, ..)| p == "gone.rs" || p == "gone_js.js"),
            "unreadable lazy entry must be dropped from loaded.files"
        );
        assert!(
            !state.loaded.js_stems.contains("gone_js"),
            "unreadable lazy JS entry must be dropped from js_stems: {:?}",
            state.loaded.js_stems
        );
        assert_eq!(state.loaded.seen.len(), state.loaded.files.len());
        assert_eq!(state.lazy.len(), state.loaded.files.len());
        assert_eq!(extracted.imports.len(), state.loaded.files.len());
        assert!(
            cache.puts.iter().any(|(p, _)| p == "live.rs"),
            "readable lazy entry should still be cached: {:?}",
            cache.puts
        );
        let live_def = extracted
            .defs
            .iter()
            .find(|d| d.name == "live")
            .expect("readable lazy entry should still be extracted");
        assert_eq!(state.loaded.files[live_def.file].0, "live.rs");
        let tables = resolve::Tables::new(&state.loaded, &extracted);
        let resolver = resolve::Resolver::new(&tables, &extracted.rust_links);
        let linked = link::link_calls("proj", &resolver, &extracted.calls, &[], false, false);
        assert!(
            !linked
                .docs
                .iter()
                .any(|d| d.path == "gone.rs" || d.path == "gone_js.js"),
            "unreadable lazy entry must not emit an empty document"
        );
        assert!(linked.docs.iter().any(|d| d.path == "live.rs"));
    }
}
