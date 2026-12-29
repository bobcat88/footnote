//! Incremental Rust reference relinking (#1110) with strict resolver-universe reuse checks.
use super::{Document, Extracted, FxHashMap, Lang, LoadState, link, resolve};
use crate::scip::DEFINITION;
use std::ops::Range;
#[cfg(test)]
use {
    super::{Loaded, extract_all, load_state},
    crate::ts::{MAX_FILES, MAX_TOTAL_BYTES, NoCache, walk::walk_candidates},
    serde_json::{Value, json},
    std::path::Path,
    std::time::Instant,
};

/// Cached Rust parser build state needed to relink one edited file with exact parity to full linking.
pub(crate) struct RustReplay {
    project: String,
    record_rules: bool,
    paths: Vec<String>,
    shas: Vec<String>,
    crates: FxHashMap<String, String>,
    truncated: Option<&'static str>,
    facts: Extracted,
    docs: Vec<Document>,
    resolved: usize,
    rules: Vec<String>,
}

fn string_vec_bytes(v: &[String]) -> usize {
    let heap = v
        .iter()
        .fold(0usize, |acc, s| acc.saturating_add(s.capacity()));
    v.len()
        .saturating_mul(std::mem::size_of::<String>())
        .saturating_add(heap)
}

fn string_vec_cap_bytes(v: &Vec<String>) -> usize {
    let heap = v
        .iter()
        .fold(0usize, |acc, s| acc.saturating_add(s.capacity()));
    v.capacity()
        .saturating_mul(std::mem::size_of::<String>())
        .saturating_add(heap)
}

fn opt_string_bytes(s: &Option<String>) -> usize {
    s.as_ref().map_or(0, String::capacity)
}

fn base_bytes(base: &super::Base) -> usize {
    match base {
        super::Base::Type(a) | super::Base::Call(a) => a.capacity(),
        super::Base::Static(a, b) => a.capacity().saturating_add(b.capacity()),
    }
}

fn steps_bytes(steps: &Vec<crate::ts::Step>) -> usize {
    let heap = steps.iter().fold(0usize, |acc, step| {
        acc.saturating_add(match step {
            crate::ts::Step::Field(s) | crate::ts::Step::Call(s) => s.capacity(),
            crate::ts::Step::Try => 0,
        })
    });
    steps
        .capacity()
        .saturating_mul(std::mem::size_of::<crate::ts::Step>())
        .saturating_add(heap)
}

fn recv_bytes(recv: &Option<(super::Base, Vec<crate::ts::Step>)>) -> usize {
    recv.as_ref().map_or(0, |(base, steps)| {
        base_bytes(base).saturating_add(steps_bytes(steps))
    })
}

fn map_str_str_bytes(m: &FxHashMap<String, String>) -> usize {
    let heap = m.iter().fold(0usize, |acc, (k, v)| {
        acc.saturating_add(k.capacity())
            .saturating_add(v.capacity())
    });
    let slot = std::mem::size_of::<String>()
        .saturating_mul(2)
        .saturating_add(8);
    m.capacity().saturating_mul(slot).saturating_add(heap)
}

fn set_str_bytes(s: &super::FxHashSet<String>) -> usize {
    let heap = s
        .iter()
        .fold(0usize, |acc, k| acc.saturating_add(k.capacity()));
    let slot = std::mem::size_of::<String>().saturating_add(8);
    s.capacity().saturating_mul(slot).saturating_add(heap)
}

fn def_heap_bytes(d: &super::Def) -> usize {
    d.name
        .capacity()
        .saturating_add(d.signature.capacity())
        .saturating_add(opt_string_bytes(&d.owner))
        .saturating_add(opt_string_bytes(&d.ret))
        .saturating_add(d.overload.capacity())
        .saturating_add(d.ns.capacity())
}

fn call_heap_bytes(c: &super::Call) -> usize {
    c.name
        .capacity()
        .saturating_add(c.qualifier.capacity())
        .saturating_add(recv_bytes(&c.recv))
        .saturating_add(string_vec_cap_bytes(&c.within))
        .saturating_add(opt_string_bytes(&c.module_alias))
        .saturating_add(c.ns.capacity())
}

fn field_spec_heap_bytes(spec: &crate::ts::FieldSpec) -> usize {
    match spec {
        crate::ts::FieldSpec::Explicit(s) => s.capacity(),
        crate::ts::FieldSpec::Init(r) | crate::ts::FieldSpec::Reassign(r) => recv_bytes(r),
    }
}

fn extracted_bytes(f: &Extracted) -> usize {
    let mut total = std::mem::size_of::<Extracted>();
    total = total.saturating_add(
        f.defs
            .capacity()
            .saturating_mul(std::mem::size_of::<super::Def>()),
    );
    for d in &f.defs {
        total = total.saturating_add(def_heap_bytes(d));
    }
    total = total.saturating_add(
        f.calls
            .capacity()
            .saturating_mul(std::mem::size_of::<super::Call>()),
    );
    for c in &f.calls {
        total = total.saturating_add(call_heap_bytes(c));
    }
    total = total.saturating_add(
        f.imports
            .capacity()
            .saturating_mul(std::mem::size_of::<FxHashMap<String, String>>()),
    );
    for m in &f.imports {
        total = total.saturating_add(map_str_str_bytes(m));
    }
    total = total.saturating_add(
        f.top_imports
            .capacity()
            .saturating_mul(std::mem::size_of::<super::FxHashSet<String>>()),
    );
    for s in &f.top_imports {
        total = total.saturating_add(set_str_bytes(s));
    }
    total = total.saturating_add(
        f.conflicting
            .capacity()
            .saturating_mul(std::mem::size_of::<super::FxHashSet<String>>()),
    );
    for s in &f.conflicting {
        total = total.saturating_add(set_str_bytes(s));
    }
    total = total.saturating_add(
        f.reexports
            .capacity()
            .saturating_mul(std::mem::size_of::<Vec<super::ReExport>>()),
    );
    total = total.saturating_add(
        f.namespaces
            .capacity()
            .saturating_mul(std::mem::size_of::<super::FxHashSet<String>>()),
    );
    total = total.saturating_add(
        f.py_imports
            .capacity()
            .saturating_mul(std::mem::size_of::<Vec<super::PyImport>>()),
    );
    total = total.saturating_add(
        f.py_all
            .capacity()
            .saturating_mul(std::mem::size_of::<super::PyAll>()),
    );
    total = total.saturating_add(
        f.raw_fields.capacity().saturating_mul(
            std::mem::size_of::<(usize, String, String)>()
                .saturating_add(std::mem::size_of::<Vec<crate::ts::FieldSpec>>())
                .saturating_add(8),
        ),
    );
    for ((_, cls, field), specs) in &f.raw_fields {
        total = total
            .saturating_add(cls.capacity())
            .saturating_add(field.capacity())
            .saturating_add(
                specs
                    .capacity()
                    .saturating_mul(std::mem::size_of::<crate::ts::FieldSpec>()),
            );
        for spec in specs {
            total = total.saturating_add(field_spec_heap_bytes(spec));
        }
    }
    total = total.saturating_add(
        f.field_names
            .capacity()
            .saturating_mul(std::mem::size_of::<(usize, String, String)>().saturating_add(8)),
    );
    for (_, cls, field) in &f.field_names {
        total = total
            .saturating_add(cls.capacity())
            .saturating_add(field.capacity());
    }
    total = total.saturating_add(
        f.supers.capacity().saturating_mul(
            std::mem::size_of::<(usize, String)>()
                .saturating_add(std::mem::size_of::<Vec<String>>())
                .saturating_add(8),
        ),
    );
    for ((_, cls), parents) in &f.supers {
        total = total
            .saturating_add(cls.capacity())
            .saturating_add(string_vec_cap_bytes(parents));
    }
    total = total.saturating_add(f.rust_links.capacity().saturating_mul(std::mem::size_of::<(
        usize,
        String,
        String,
    )>()));
    for (_, a, b) in &f.rust_links {
        total = total
            .saturating_add(a.capacity())
            .saturating_add(b.capacity());
    }
    total = total.saturating_add(
        f.cobol_field_refs
            .capacity()
            .saturating_mul(std::mem::size_of::<super::cobol::FieldRef>()),
    );
    total
}

fn doc_heap_bytes(d: &Document) -> usize {
    let mut total = d.path.capacity();
    total = total.saturating_add(
        d.occurrences
            .capacity()
            .saturating_mul(std::mem::size_of::<crate::scip::Occurrence>()),
    );
    for o in &d.occurrences {
        total = total.saturating_add(o.symbol.capacity());
    }
    total = total.saturating_add(
        d.symbols
            .capacity()
            .saturating_mul(std::mem::size_of::<crate::scip::Symbol>()),
    );
    for s in &d.symbols {
        total = total
            .saturating_add(s.symbol.capacity())
            .saturating_add(s.display_name.capacity())
            .saturating_add(s.signature.capacity());
    }
    total = total.saturating_add(
        d.unresolved
            .capacity()
            .saturating_mul(std::mem::size_of::<crate::scip::Unresolved>()),
    );
    for u in &d.unresolved {
        total = total
            .saturating_add(u.name.capacity())
            .saturating_add(string_vec_bytes(&u.candidates));
    }
    total
}

impl RustReplay {
    /// Estimate resident heap bytes held by this replay entry for cache budgeting.
    pub(crate) fn estimated_bytes(&self) -> usize {
        let docs_bytes = self.docs.iter().fold(
            self.docs
                .capacity()
                .saturating_mul(std::mem::size_of::<Document>()),
            |acc, d| acc.saturating_add(doc_heap_bytes(d)),
        );
        std::mem::size_of::<Self>()
            .saturating_add(self.project.capacity())
            .saturating_add(string_vec_cap_bytes(&self.paths))
            .saturating_add(string_vec_cap_bytes(&self.shas))
            .saturating_add(map_str_str_bytes(&self.crates))
            .saturating_add(extracted_bytes(&self.facts))
            .saturating_add(docs_bytes)
            .saturating_add(string_vec_cap_bytes(&self.rules))
    }
}

/// Replay state awaiting ownership of the final `docs` vector after `write_known` and `replace_db` succeed.
pub(crate) struct PendingRustReplay {
    project: String,
    record_rules: bool,
    paths: Vec<String>,
    shas: Vec<String>,
    crates: FxHashMap<String, String>,
    truncated: Option<&'static str>,
    facts: Extracted,
    resolved: usize,
    rules: Vec<String>,
}

impl PendingRustReplay {
    pub(crate) fn into_replay(self, docs: Vec<Document>) -> RustReplay {
        RustReplay {
            project: self.project,
            record_rules: self.record_rules,
            paths: self.paths,
            shas: self.shas,
            crates: self.crates,
            truncated: self.truncated,
            facts: self.facts,
            docs,
            resolved: self.resolved,
            rules: self.rules,
        }
    }
}

/// Outcome of the replay stage for a single `parse` call.
pub(crate) struct RustReplayOutcome {
    pub(crate) pending: PendingRustReplay,
    #[cfg(test)]
    pub(crate) reused: bool,
}

pub(super) struct PreparedReuse {
    project: String,
    record_rules: bool,
    paths: Vec<String>,
    shas: Vec<String>,
    crates: FxHashMap<String, String>,
    truncated: Option<&'static str>,
    resolved: usize,
    rules: Vec<String>,
}

impl PreparedReuse {
    pub(super) fn finish(self, facts: Extracted) -> RustReplayOutcome {
        RustReplayOutcome {
            pending: PendingRustReplay {
                project: self.project,
                record_rules: self.record_rules,
                paths: self.paths,
                shas: self.shas,
                crates: self.crates,
                truncated: self.truncated,
                facts,
                resolved: self.resolved,
                rules: self.rules,
            },
            #[cfg(test)]
            reused: true,
        }
    }
}

fn calls_in(facts: &Extracted, file: usize) -> Range<usize> {
    let start = facts.calls.partition_point(|call| call.file < file);
    let end = facts.calls.partition_point(|call| call.file <= file);
    start..end
}

fn rule_path(rule: &str) -> &str {
    rule.split_once('\t').map_or(rule, |(path, _)| path)
}

fn rule_range(rules: &[String], path: &str) -> Range<usize> {
    let start = rules.partition_point(|rule| rule_path(rule) < path);
    let end = rules.partition_point(|rule| rule_path(rule) <= path);
    start..end
}

fn doc_resolved_calls(doc: &Document) -> usize {
    doc.occurrences
        .iter()
        .filter(|o| o.roles & DEFINITION == 0 && !o.symbol.starts_with("treesitter pkg "))
        .count()
}

fn is_pure_sorted_rust(state: &LoadState, facts: &Extracted) -> bool {
    !state.loaded.files.is_empty()
        && state
            .loaded
            .files
            .iter()
            .all(|(_, lang, _)| *lang == Lang::Rust)
        && state.loaded.files.windows(2).all(|w| w[0].0 < w[1].0)
        && facts.cpp.is_empty()
        && facts.cobol_field_refs.is_empty()
}

fn single_edited_file(prior: &RustReplay, state: &LoadState) -> Option<usize> {
    let files = &state.loaded.files;
    if files.len() != prior.paths.len() || state.loaded.seen.len() != prior.shas.len() {
        return None;
    }
    let mut edited = None;
    for (i, ((path, lang, _), seen)) in files.iter().zip(&state.loaded.seen).enumerate() {
        if *lang != Lang::Rust || *path != prior.paths[i] {
            return None;
        }
        if seen.sha != prior.shas[i] {
            if edited.is_some() {
                return None;
            }
            edited = Some(i);
        }
    }
    edited
}

fn permits_reuse(
    old: &Extracted,
    old_calls: &Range<usize>,
    next: &Extracted,
    next_calls: &Range<usize>,
) -> bool {
    // Compare full definitions in order, even when a changed span would only affect the definition occurrence.
    // A definition added or removed under an existing name can also alter an unchanged file's candidate list.
    old.defs == next.defs
        && old.imports == next.imports
        && old.top_imports == next.top_imports
        && old.conflicting == next.conflicting
        && old.raw_fields == next.raw_fields
        && old.field_names == next.field_names
        && old.supers == next.supers
        && old.rust_links == next.rust_links
        // Project-wide Rust macro discovery can alter extraction of otherwise unchanged source files.
        && old.calls[..old_calls.start] == next.calls[..next_calls.start]
        && old.calls[old_calls.end..] == next.calls[next_calls.end..]
}

/// Attempt the `#1110` one-file Rust relink fast path. Returns `None` if any invariant fails so the caller
/// falls back cleanly to full `link::link_calls`.
pub(super) fn try_relink(
    prior: &mut RustReplay,
    project: &str,
    state: &LoadState,
    facts: &Extracted,
    resolver: &resolve::Resolver<'_>,
    guesses: bool,
    record_rules: bool,
) -> Option<(link::Linked, PreparedReuse)> {
    if guesses
        || prior.project != project
        || (record_rules && !prior.record_rules)
        || prior.crates != state.loaded.crates
        || prior.truncated != state.loaded.truncated
        || !facts.cpp.is_empty()
        || !facts.cobol_field_refs.is_empty()
    {
        return None;
    }
    let file = single_edited_file(prior, state)?;
    if state.lazy.get(file).copied().unwrap_or(false) {
        return None;
    }
    let old_calls = calls_in(&prior.facts, file);
    let next_calls = calls_in(facts, file);
    if !permits_reuse(&prior.facts, &old_calls, facts, &next_calls) {
        return None;
    }
    let (doc, count, new_rules) = link::relink_rust_file(
        project,
        resolver,
        &facts.calls[next_calls],
        file,
        record_rules,
    );
    let old_file_resolved = doc_resolved_calls(&prior.docs[file]);
    let resolved = prior.resolved - old_file_resolved + count;
    let mut docs = std::mem::take(&mut prior.docs);
    docs[file] = doc;
    let rules = if record_rules {
        let path = state.loaded.files[file].0.as_str();
        let old_rules = rule_range(&prior.rules, path);
        debug_assert_eq!(old_rules.len(), old_file_resolved);
        let mut merged = Vec::with_capacity(prior.rules.len() - old_rules.len() + new_rules.len());
        merged.extend_from_slice(&prior.rules[..old_rules.start]);
        merged.extend(new_rules);
        merged.extend_from_slice(&prior.rules[old_rules.end..]);
        merged
    } else {
        Vec::new()
    };
    let mut shas = std::mem::take(&mut prior.shas);
    shas[file] = state.loaded.seen[file].sha.clone();
    let saved_rules = if record_rules {
        rules.clone()
    } else {
        Vec::new()
    };
    let prepared = PreparedReuse {
        project: std::mem::take(&mut prior.project),
        record_rules,
        paths: std::mem::take(&mut prior.paths),
        shas,
        crates: std::mem::take(&mut prior.crates),
        truncated: prior.truncated,
        resolved,
        rules: saved_rules,
    };
    Some((
        link::Linked {
            docs,
            resolved,
            rules,
        },
        prepared,
    ))
}

/// Capture full-link Rust state for reuse by the next warm sync, when eligible.
pub(super) fn capture_full(
    project: &str,
    state: &LoadState,
    facts: Extracted,
    guesses: bool,
    record_rules: bool,
    resolved: usize,
    rules: &[String],
) -> Option<RustReplayOutcome> {
    if guesses || !is_pure_sorted_rust(state, &facts) {
        return None;
    }
    if record_rules && rules.len() != resolved {
        return None;
    }
    Some(RustReplayOutcome {
        pending: PendingRustReplay {
            project: project.to_string(),
            record_rules,
            paths: state.loaded.files.iter().map(|(p, ..)| p.clone()).collect(),
            shas: state.loaded.seen.iter().map(|s| s.sha.clone()).collect(),
            crates: state.loaded.crates.clone(),
            truncated: state.loaded.truncated,
            facts,
            resolved,
            rules: if record_rules {
                rules.to_vec()
            } else {
                Vec::new()
            },
        },
        #[cfg(test)]
        reused: false,
    })
}

#[cfg(test)]
const PROJECT: &str = "incremental-refs-bench";

#[cfg(test)]
fn full(loaded: &Loaded, facts: &Extracted) -> link::Linked {
    let tables = resolve::Tables::new(loaded, facts);
    let resolver = resolve::Resolver::new(&tables, &facts.rust_links);
    link::link_calls(PROJECT, &resolver, &facts.calls, &[], false, true)
}

#[cfg(test)]
struct Prior<'a> {
    facts: &'a Extracted,
    linked: &'a link::Linked,
    calls: Range<usize>,
    rules: Range<usize>,
    file: usize,
}

#[cfg(test)]
impl<'a> Prior<'a> {
    fn new(loaded: &Loaded, facts: &'a Extracted, linked: &'a link::Linked, file: usize) -> Self {
        // The build sorts input paths and emits rules in call order. Guesses are off, so each rule is one resolved call.
        assert_eq!(linked.rules.len(), linked.resolved);
        let path = loaded.files[file].0.as_str();
        let rules = rule_range(&linked.rules, path);
        debug_assert_eq!(rules.len(), doc_resolved_calls(&linked.docs[file]));
        Self {
            facts,
            linked,
            calls: calls_in(facts, file),
            rules,
            file,
        }
    }

    fn replay(&self, loaded: &Loaded, next: &Extracted) -> Replay {
        let edited_calls = calls_in(next, self.file);
        if !permits_reuse(self.facts, &self.calls, next, &edited_calls) {
            return Replay::Full(full(loaded, next));
        }
        let tables = resolve::Tables::new(loaded, next);
        let resolver = resolve::Resolver::new(&tables, &next.rust_links);
        let (doc, count, rules) = link::relink_rust_file(
            PROJECT,
            &resolver,
            &next.calls[edited_calls],
            self.file,
            true,
        );
        Replay::Edited {
            doc,
            resolved: self.linked.resolved - self.rules.len() + count,
            rules,
        }
    }

    fn assert_parity(&self, replay: &Replay, expected: &link::Linked) {
        let (docs, resolved, rules): (&[Document], _, Box<dyn Iterator<Item = &String>>) =
            match replay {
                Replay::Full(linked) => {
                    (&linked.docs, linked.resolved, Box::new(linked.rules.iter()))
                }
                Replay::Edited {
                    resolved, rules, ..
                } => (
                    &self.linked.docs,
                    *resolved,
                    Box::new(
                        self.linked.rules[..self.rules.start]
                            .iter()
                            .chain(rules)
                            .chain(&self.linked.rules[self.rules.end..]),
                    ),
                ),
            };
        assert_eq!(resolved, expected.resolved);
        assert!(rules.eq(&expected.rules), "rule events differ");
        assert_eq!(docs.len(), expected.docs.len());
        for (i, (cached, want)) in docs.iter().zip(&expected.docs).enumerate() {
            let actual = match (replay, i == self.file) {
                (Replay::Edited { doc, .. }, true) => doc,
                _ => cached,
            };
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(want).unwrap(),
                "document differs: {}",
                want.path
            );
        }
    }
}

#[cfg(test)]
enum Replay {
    Full(link::Linked),
    Edited {
        doc: Document,
        resolved: usize,
        rules: Vec<String>,
    },
}

#[cfg(test)]
fn load_rust(root: &Path) -> LoadState {
    let paths = walk_candidates(root)
        .into_iter()
        .filter(|path| path.ends_with(".rs") || path.ends_with("Cargo.toml"))
        .collect();
    let state = load_state(root, paths, MAX_FILES, MAX_TOTAL_BYTES);
    assert!(state.loaded.truncated.is_none());
    assert!(
        state
            .loaded
            .files
            .iter()
            .all(|(_, lang, _)| *lang == Lang::Rust)
    );
    assert!(state.lazy.iter().all(|&lazy| !lazy));
    state
}

#[cfg(test)]
fn replace_bytes(state: &mut LoadState, file: usize, bytes: Vec<u8>) {
    let seen = &mut state.loaded.seen[file];
    seen.size = bytes.len() as u64;
    seen.sha = footnote_core::hash(&bytes);
    state.loaded.files[file].2 = bytes;
}

#[cfg(test)]
#[test]
fn rust_replay_falls_back_when_ambiguous_names_change() {
    let root = tempfile::tempdir().unwrap();
    let unique = "pub fn target() {}\n";
    let ambiguous = "pub fn target() {}\n";
    std::fs::write(root.path().join("a.rs"), unique).unwrap();
    std::fs::write(root.path().join("b.rs"), "// other module\n").unwrap();
    std::fs::write(root.path().join("caller.rs"), "fn caller() { target(); }\n").unwrap();
    let mut state = load_rust(root.path());
    let original = extract_all(&mut state, &mut NoCache);
    let initial_links = full(&state.loaded, &original);

    replace_bytes(&mut state, 1, ambiguous.as_bytes().to_vec());
    let both = extract_all(&mut state, &mut NoCache);
    let both_links = full(&state.loaded, &both);
    let adding = Prior::new(&state.loaded, &original, &initial_links, 1);
    let replay = adding.replay(&state.loaded, &both);
    assert!(matches!(replay, Replay::Full(_)));
    adding.assert_parity(&replay, &both_links);
    assert_eq!(both_links.docs[2].unresolved[0].candidates.len(), 2);
    assert_eq!(initial_links.docs[2].unresolved[0].candidates.len(), 1);

    replace_bytes(&mut state, 1, b"// other module\n".to_vec());
    let removed = extract_all(&mut state, &mut NoCache);
    let removing = Prior::new(&state.loaded, &both, &both_links, 1);
    let replay = removing.replay(&state.loaded, &removed);
    assert!(matches!(replay, Replay::Full(_)));
    removing.assert_parity(&replay, &initial_links);
}

#[cfg(test)]
#[test]
fn rust_replay_reuses_unchanged_files_on_body_edit() {
    let root = tempfile::tempdir().unwrap();
    let caller_orig = "fn caller() {\n    target_a();\n}\n";
    std::fs::write(root.path().join("a.rs"), "pub fn target_a() {}\n").unwrap();
    std::fs::write(root.path().join("b.rs"), "pub fn target_b() {}\n").unwrap();
    std::fs::write(root.path().join("caller.rs"), caller_orig).unwrap();
    let mut state = load_rust(root.path());
    let original = extract_all(&mut state, &mut NoCache);
    let initial_links = full(&state.loaded, &original);
    let caller_idx = state
        .loaded
        .files
        .iter()
        .position(|f| f.0 == "caller.rs")
        .unwrap();
    let prior = Prior::new(&state.loaded, &original, &initial_links, caller_idx);

    let caller_next = "fn caller() {\n    target_b();\n}\n";
    replace_bytes(&mut state, caller_idx, caller_next.as_bytes().to_vec());
    let next = extract_all(&mut state, &mut NoCache);
    let expected = full(&state.loaded, &next);
    let replay = prior.replay(&state.loaded, &next);
    assert!(matches!(replay, Replay::Edited { .. }));
    prior.assert_parity(&replay, &expected);
    assert_ne!(
        serde_json::to_value(&initial_links.docs[caller_idx]).unwrap(),
        serde_json::to_value(&expected.docs[caller_idx]).unwrap(),
    );
}

#[cfg(test)]
fn time_ms<T>(run: impl FnOnce() -> T) -> f64 {
    let start = Instant::now();
    let result = run();
    let elapsed = start.elapsed().as_secs_f64() * 1_000.0;
    std::hint::black_box(result);
    elapsed
}

#[cfg(test)]
fn compare(loaded: &Loaded, old: &Prior<'_>, next: &Extracted, reused: bool) -> Value {
    let replay = old.replay(loaded, next);
    let reference = full(loaded, next);
    assert_eq!(matches!(replay, Replay::Edited { .. }), reused);
    old.assert_parity(&replay, &reference);
    if reused {
        assert_ne!(
            serde_json::to_value(&old.linked.docs[old.file]).unwrap(),
            serde_json::to_value(&reference.docs[old.file]).unwrap(),
            "the edit should change the linked document"
        );
    }
    drop((replay, reference));

    let full_relink = || time_ms(|| full(loaded, next));
    let selective = || time_ms(|| old.replay(loaded, next));
    let mut samples_ms = Vec::new();
    for pair in 0..22 {
        let (full, replay) = if pair % 2 == 0 {
            (full_relink(), selective())
        } else {
            let replay = selective();
            (full_relink(), replay)
        };
        if pair >= 2 {
            samples_ms.push(json!({ "full": full, "replay": replay }));
        }
    }
    let calls_in_edited_file = calls_in(next, old.file).len();
    json!({
        "samples_ms": samples_ms,
        "parity": true,
        "fallback": !reused,
        "calls": next.calls.len(),
        "calls_in_edited_file": calls_in_edited_file,
        "calls_reused": if reused { next.calls.len() - calls_in_edited_file } else { 0 },
        "definitions": next.defs.len(),
        "files_reused": if reused { loaded.files.len() - 1 } else { 0 },
    })
}

#[cfg(test)]
#[test]
#[ignore = "local benchmark: run scripts/bench_incremental_refs.py"]
fn bench_rust_reference_resolution() {
    let Some(repo) = std::env::var_os("FOOTNOTE_INCREMENTAL_REFS_REPO") else {
        return;
    };
    if cfg!(debug_assertions) {
        panic!("use the release-check profile");
    }
    let mut state = load_rust(Path::new(&repo));
    let edit_path = "crates/code/src/ts/parse/mod.rs";
    let file = state
        .loaded
        .files
        .iter()
        .position(|f| f.0 == edit_path)
        .unwrap();
    let baseline_source = String::from_utf8(state.loaded.files[file].2.clone()).unwrap();
    assert_eq!(baseline_source.matches("v.sort();").count(), 1);
    let baseline = extract_all(&mut state, &mut NoCache);
    let linked = full(&state.loaded, &baseline);
    let prior = Prior::new(&state.loaded, &baseline, &linked, file);

    let edited_source = baseline_source.replace("v.sort();", "v.sort_unstable();");
    replace_bytes(&mut state, file, edited_source.into_bytes());
    let body = extract_all(&mut state, &mut NoCache);
    let body_edit = compare(&state.loaded, &prior, &body, true);

    let duplicate =
        format!("{baseline_source}\nmod duplicate {{ pub fn macro_fingerprint() {{}} }}\n");
    replace_bytes(&mut state, file, duplicate.into_bytes());
    let names = extract_all(&mut state, &mut NoCache);
    let added_name = compare(&state.loaded, &prior, &names, false);

    let receipt = json!({
        "scope": "resolver table construction and linking, with rule recording enabled",
        "files": state.loaded.files.len(),
        "edited_file": edit_path,
        "warmup_pairs": 2,
        "body_edit": body_edit,
        "duplicate_definition": added_name,
    });
    println!("incremental_refs_receipt={receipt}");
}
