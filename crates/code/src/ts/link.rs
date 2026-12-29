//! The link stage of the tree-sitter base layer: each call goes to the one definition it reaches, by the first rule that
//! names one, or is reported unresolved with its nearest candidates. Precision over recall: two candidates abstain.
use super::resolve::{Resolver, Tables};
use super::{
    Base, Call, Def, Lang, SmallIdx, Step, binds_locally, c, cobol, cpp, first, hlasm, is_ident,
    jcl, narrow, package_of, parse::LocalBindings, resolve_js_alias,
};
use crate::scip::{
    DEFINITION, Document, GUESS, MACRO_ARG, Occurrence, PROPAGATED_LITERAL, READ_ACCESS, Symbol,
    TEST, Unresolved, WRITE_ACCESS,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;

/// What the link stage made: one document per file, how many calls resolved, and each link with the rule that made it.
pub(super) struct Linked {
    pub docs: Vec<Document>,
    pub resolved: usize,
    pub rules: Vec<String>,
}

/// Link every call in `calls`. `project` names the project's own package in symbols; `guesses` also records the lower,
/// opt-in tier (`FOOTNOTE_CODE_GUESSES=1`), kept apart from the links so the default graph is unchanged.
pub(super) fn link_calls(
    project: &str,
    res: &Resolver<'_>,
    calls: &[Call],
    cobol_field_refs: &[cobol::FieldRef],
    guesses: bool,
    record_rules: bool,
) -> Linked {
    let mut linker = Linker::new(project, res, calls, guesses, record_rules);
    for c in calls {
        linker.link(c);
    }
    for r in cobol_field_refs {
        linker.link_cobol_field(r);
    }
    Linked {
        docs: linker.docs,
        resolved: linker.resolved,
        rules: linker.rules,
    }
}

/// Relink calls in a single Rust file using the same linker initialization and rules as a full pass.
pub(super) fn relink_rust_file(
    project: &str,
    res: &Resolver<'_>,
    calls: &[Call],
    file: usize,
    record_rules: bool,
) -> (Document, usize, Vec<String>) {
    debug_assert!(res.t.files.iter().all(|(_, lang, _)| *lang == Lang::Rust));
    debug_assert!(calls.iter().all(|c| c.file == file));
    let mut linker = Linker::new(project, res, calls, false, record_rules);
    for call in calls {
        linker.link(call);
    }
    (linker.docs.swap_remove(file), linker.resolved, linker.rules)
}

/// Where a call goes.
enum Target {
    /// A project definition, with the name of the rule that made the link.
    Def(usize, &'static str),
    /// A call into an outside package (named): counted for the architecture map, never linked.
    Outside(String),
    None,
}

impl Target {
    fn found(t: Option<(usize, &'static str)>) -> Self {
        t.map_or(Self::None, |(d, rule)| Self::Def(d, rule))
    }
}

/// One call and the project definitions its name could reach.
struct Scope<'c> {
    t: &'c Tables<'c>,
    c: &'c Call,
    /// Definitions of that name; `new X(..)` reaches a class `X` and nothing else.
    cands: std::cell::OnceCell<Cow<'c, [usize]>>,
    /// Those in the call's own file that a call of this shape can reach.
    same: std::cell::OnceCell<SmallIdx>,
    bare: bool,
    /// The module the call's name or qualifier was imported from.
    via: Option<&'c str>,
    rust: bool,
}

impl<'c> Scope<'c> {
    fn new(t: &'c Tables<'c>, c: &'c Call) -> Self {
        let via = if c.member && c.qualifier.is_empty() {
            None // called on a computed value (`new Hono().get()`): never through an import (hono, 18 Nov 2026)
        } else if c.qualifier.is_empty() {
            t.imports[c.file].get(&c.name)
        } else {
            t.imports[c.file].get(&c.qualifier)
        };
        Self {
            t,
            c,
            cands: std::cell::OnceCell::new(),
            same: std::cell::OnceCell::new(),
            bare: c.qualifier.is_empty() && !c.member,
            via: via.map(String::as_str),
            rust: t.files[c.file].1 == Lang::Rust,
        }
    }

    fn cands(&self) -> &[usize] {
        self.cands
            .get_or_init(|| {
                let raw = self
                    .t
                    .by_name
                    .get(self.c.name.as_str())
                    .map_or(&[][..], Vec::as_slice);
                if self.c.is_new {
                    Cow::Owned(
                        raw.iter()
                            .copied()
                            .filter(|&d| self.t.defs[d].class)
                            .collect(),
                    )
                } else if self.rust {
                    Cow::Owned(
                        raw.iter()
                            .copied()
                            .filter(|&d| {
                                (!matches!(self.t.defs[d].kind, "type" | "module"))
                                    || self.t.defs[d].class
                            })
                            .collect(),
                    )
                } else {
                    Cow::Borrowed(raw)
                }
            })
            .as_ref()
    }

    fn same(&self) -> &[usize] {
        self.same
            .get_or_init(|| {
                let c = self.c;
                let t = self.t;
                let is_self = ["self", "this", "Self"].contains(&c.qualifier.as_str());
                let same: SmallIdx = self
                    .cands()
                    .iter()
                    .copied()
                    .filter(|&d| t.defs[d].file == c.file)
                    // A bare Rust call (`write_help(..)`) never reaches a method; clap's `Command::write_help` caught this.
                    .filter(|&d| {
                        !(c.qualifier.is_empty() && t.defs[d].owner.is_some())
                            // A bare Java call is on `this` or on a class around it, never on another class of the file.
                            || t.defs[d].owner.as_ref().is_some_and(|o| c.within.contains(o))
                    })
                    // A `self`/`this`/`Self` call only reaches a method owned by the call's enclosing class.
                    .filter(|&d| {
                        !is_self
                            || c.within
                                .first()
                                .is_some_and(|o| t.defs[d].owner.as_deref() == Some(o.as_str()))
                    })
                    .collect();
                narrow(t.defs, &same, c.args)
            })
            .as_slice()
    }
}

type LocalFileCache<'a> = (Cow<'a, str>, Vec<usize>, FxHashMap<usize, LocalBindings>);

struct Linker<'a> {
    project: &'a str,
    res: &'a Resolver<'a>,
    guesses: bool,
    record_rules: bool,
    docs: Vec<Document>,
    resolved: usize,
    rules: Vec<String>,
    // For `binds_locally`: lazily decoded per file (borrowing UTF-8 bytes from `t.files` or reading lazily
    // for verified-unchanged files) with line offsets and per-item pre-indexed local bindings.
    local_cache: Vec<Option<LocalFileCache<'a>>>,
    /// Items that already had a bare call, so a 1-call item skips building `LocalBindings`.
    seen_bare_item: FxHashSet<(usize, usize)>,
    clean_dirs: FxHashSet<String>,
    bad_dirs: FxHashSet<String>,
    mine: Vec<Vec<usize>>,
    /// C: the files each file includes, directly and through its headers.
    c_seen: Vec<FxHashSet<usize>>,
    /// C++: class, overload and namespace resolution index.
    cpp_ix: Option<cpp::Index<'a>>,
    /// COBOL: the programs, labels and copybooks of the project, by upper-case name.
    cobol_ix: cobol::Index,
    /// JCL: the procs and datasets of the project, by upper-case name.
    jcl_ix: jcl::Index,
    /// HLASM: CSECT/RSECT/ENTRY entry points and macro/copybook files, by upper-case name.
    hlasm_ix: hlasm::Index,
}

impl<'a> Linker<'a> {
    fn new(
        project: &'a str,
        res: &'a Resolver<'a>,
        calls: &[Call],
        guesses: bool,
        record_rules: bool,
    ) -> Self {
        let t = res.t;
        let mut mine: Vec<Vec<usize>> = vec![Vec::new(); t.files.len()];
        for (i, d) in t.defs.iter().enumerate() {
            mine[d.file].push(i);
        }
        Self {
            project,
            res,
            guesses,
            record_rules,
            docs: Self::definition_docs(project, t),
            resolved: 0,
            rules: Vec::new(),
            local_cache: (0..t.files.len()).map(|_| None).collect(),
            seen_bare_item: FxHashSet::default(),
            clean_dirs: FxHashSet::default(),
            bad_dirs: FxHashSet::default(),
            mine,
            c_seen: c::visible(t.files, t.imports),
            cpp_ix: (!t.cpp.is_empty()).then(|| cpp::Index::new(t)),
            cobol_ix: cobol::index(
                t.defs,
                calls,
                |f| t.files[f].1 == Lang::Cobol,
                |f| t.files[f].0.as_str(),
            ),
            jcl_ix: jcl::index(t.defs, |f| t.files[f].1 == Lang::Jcl),
            hlasm_ix: hlasm::index(t.defs, |f| t.files[f].1 == Lang::Hlasm),
        }
    }

    /// One document per file, holding the file's definitions.
    fn definition_docs(project: &str, t: &Tables<'_>) -> Vec<Document> {
        let mut docs: Vec<Document> = t
            .files
            .iter()
            .map(|(p, ..)| Document {
                path: p.clone(),
                occurrences: vec![],
                symbols: vec![],
                unresolved: vec![],
            })
            .collect();
        for d in t.defs {
            let s = symbol(project, t, d);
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
        docs
    }

    fn link_cobol_field(&mut self, r: &cobol::FieldRef) {
        let Some(target) = cobol::target_field(r, &self.cobol_ix) else {
            return;
        };
        let (roles, rule) = match r.kind {
            cobol::FieldRefKind::Read => (READ_ACCESS, "cobol_read"),
            cobol::FieldRefKind::Write => (WRITE_ACCESS, "cobol_write"),
            cobol::FieldRefKind::Redefines => (0, "cobol_redefines"),
        };
        let Some(doc) = self.docs.get_mut(r.file) else {
            return;
        };
        let Some(def) = self.res.t.defs.get(target) else {
            return;
        };
        doc.occurrences.push(Occurrence {
            range: r.range,
            symbol: symbol(self.project, self.res.t, def),
            roles,
            enclosing: None,
            rule,
        });
    }

    fn link(&mut self, c: &Call) {
        let t = self.res.t;
        // A name the calling item binds itself (a closure in a `let`, a parameter) is not a project function.
        // (C and C++ read their locals from the tree, when the call is extracted.)
        let lang = t.files[c.file].1;
        let bare = c.qualifier.is_empty() && !c.member;
        if bare
            && !self.mine[c.file].is_empty()
            && lang != Lang::C
            && lang != Lang::Cpp
            && lang != Lang::Cobol
            && lang != Lang::Jcl
            && lang != Lang::Hlasm
        {
            let (text, starts, item_bindings) = self.local_cache[c.file].get_or_insert_with(|| {
                let text: Cow<'a, str> = if t.files[c.file].2.is_empty()
                    && t.lazy.get(c.file).copied().unwrap_or(false)
                {
                    let bytes = crate::ts::walk::safe_read_repo_file(
                        t.root,
                        t.canon_root,
                        &t.files[c.file].0,
                        crate::ts::MAX_FILE,
                        &mut self.clean_dirs,
                        &mut self.bad_dirs,
                    )
                    .map(|(b, _)| b)
                    .unwrap_or_default();
                    Cow::Owned(String::from_utf8_lossy(&bytes).into_owned())
                } else {
                    String::from_utf8_lossy(&t.files[c.file].2)
                };
                let starts = std::iter::once(0)
                    .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                    .collect();
                (text, starts, FxHashMap::default())
            });
            if !c.name.is_empty()
                && let Some(item_idx) = self.mine[c.file]
                    .iter()
                    .copied()
                    .filter(|&d| {
                        let def = &t.defs[d];
                        def.span[0] <= c.range[0] && c.range[0] <= def.span[2]
                    })
                    .min_by_key(|&d| t.defs[d].span[2] - t.defs[d].span[0])
            {
                let at = |line: i32| starts.get(line as usize).copied().unwrap_or(text.len());
                let mut end = (at(c.range[0]) + c.range[1].max(0) as usize).min(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                if let Some(bindings) = item_bindings.get(&item_idx) {
                    if bindings.is_bound(text, &c.name, end) {
                        return;
                    }
                } else if !self.seen_bare_item.insert((c.file, item_idx)) {
                    let def = &t.defs[item_idx];
                    let from = at(def.span[0]).min(text.len());
                    let item_end = at(def.span[2].saturating_add(1)).min(text.len()).max(from);
                    let bindings = item_bindings
                        .entry(item_idx)
                        .or_insert_with(|| LocalBindings::build(text, from, item_end));
                    if bindings.is_bound(text, &c.name, end) {
                        return;
                    }
                } else if binds_locally(text, starts, t.defs, &self.mine[c.file], c) {
                    return;
                }
            }
        }
        if lang == Lang::Cpp {
            let Some(ix) = &self.cpp_ix else { return };
            let seen = &self.c_seen[c.file];
            let targets = ix.targets(c, seen);
            if targets.is_empty() && !c.is_new {
                let scope = Scope::new(t, c);
                self.report_unresolved(&scope);
            }
            for (d, rule) in targets {
                self.link_to(c, d, rule);
            }
            return;
        }
        let scope = Scope::new(t, c);
        match self.target(&scope) {
            Target::Def(d, rule) => self.link_to(c, d, rule),
            Target::Outside(pkg) => self.docs[c.file].occurrences.push(Occurrence {
                range: c.range,
                symbol: format!("treesitter pkg {pkg} . {}.", c.name),
                roles: 0,
                enclosing: None,
                ..Default::default()
            }),
            // `new Map()`, `new Error()`, a class of a dependency: not a project class, so nothing to report.
            Target::None if c.is_new && scope.cands().is_empty() => {}
            Target::None => self.report_unresolved(&scope),
        }
    }

    /// The definition a call reaches, by the first rule that names one. Each link names its rule, so its precision can be
    /// measured per rule (FOOTNOTE_CODE_RULES).
    fn target(&self, s: &Scope<'_>) -> Target {
        let (c, t) = (s.c, self.res.t);
        match t.files[c.file].1 {
            Lang::C => {
                return Target::found(c::target(
                    c,
                    s.cands(),
                    t.defs,
                    t.files,
                    &self.c_seen[c.file],
                ));
            }
            Lang::Cobol => {
                return Target::found(
                    cobol::target(c, &self.cobol_ix)
                        .or_else(|| hlasm::target_from_cobol(c, &self.hlasm_ix)),
                );
            }

            Lang::Jcl => {
                return Target::found(jcl::target_with_hlasm(
                    c,
                    &self.jcl_ix,
                    &self.cobol_ix,
                    &self.hlasm_ix,
                ));
            }
            Lang::Hlasm => return Target::found(hlasm::target(c, &self.hlasm_ix, &self.cobol_ix)),
            _ => {}
        }
        if s.rust && c.within.first().is_some_and(|w| w == "__pattern__") {
            if c.qualifier.is_empty() {
                return Target::found(
                    self.res
                        .rust
                        .bare_variant(&c.name, c.file)
                        .map(|d| (d, "same_file")),
                );
            }
            let q = c.module_alias.as_deref().unwrap_or(&c.qualifier);
            return Target::found(
                self.res
                    .rust
                    .path_method(q, &c.name, c.file, c.args, c.module_alias.is_none())
                    .or_else(|| {
                        self.res
                            .rust
                            .path_method(&c.qualifier, &c.name, c.file, c.args, true)
                    })
                    .map(|d| (d, "type_path")),
            );
        }
        if let Some((d, rule)) = self.typed(s) {
            return Target::Def(d, rule);
        }
        if s.rust
            && c.qualifier == "Self"
            && let Some(owner) = c.within.first()
            && let Some(d) = self
                .res
                .rust
                .path_method(owner, &c.name, c.file, c.args, true)
        {
            return Target::Def(d, "type_path");
        }
        // `Builder::new()` on a Rust type that the file imports (#406). A name defined here or once in the project is
        // `type_path` below; an import would otherwise reach any `new` of its crate.
        if s.rust
            && !c.member
            && t.imports[c.file].contains_key(&c.qualifier)
            && let Some(d) = self
                .res
                .rust
                .path_method(&c.qualifier, &c.name, c.file, c.args, false)
        {
            return Target::Def(d, "type_path");
        }
        let same = s.same();
        let is_self = ["self", "this", "Self"].contains(&c.qualifier.as_str());
        if !same.is_empty()
            // A name imported at the top of the file wins over a same-file definition of it (hono's
            // `Deno.upgradeWebSocket = ...` in a test). Only the top: `use super::f` inside `mod tests` must not hide `f`.
            && ((s.bare && !t.top_imports[c.file].contains(&c.name)) || is_self)
        {
            let chosen = if t.files[c.file].1 == Lang::Python && s.bare && same.len() > 1 {
                let enc = |row: i32| {
                    self.mine[c.file]
                        .iter()
                        .copied()
                        .filter(|&i| {
                            let d = &t.defs[i];
                            d.kind == "function" && d.span[0] <= row && row <= d.span[2]
                        })
                        .min_by_key(|&i| t.defs[i].span[2] - t.defs[i].span[0])
                };
                let c_enc = enc(c.range[0]);
                same.iter()
                    .copied()
                    .filter(|&d| t.defs[d].range[0] <= c.range[0])
                    .max_by_key(|&d| {
                        let same_enc = c_enc.is_some() && enc(t.defs[d].range[0]) == c_enc;
                        (same_enc, t.defs[d].range[0])
                    })
                    .unwrap_or(same[0])
            } else {
                same[0]
            };
            return Target::Def(chosen, "same_file");
        }
        if let Some(module) = s.via {
            return self.through_import(s, module);
        }
        if c.member {
            if matches!(
                t.files[c.file].1,
                Lang::Ts | Lang::Tsx | Lang::Js | Lang::Python
            ) && c.qualifier.starts_with(char::is_uppercase)
                && let Some(one) = self.owned_by(s, &c.qualifier)
            {
                return Target::Def(one, "type_path");
            }
            if t.files[c.file].1 == Lang::Python
                && c.module_alias.is_some()
                && let [one] = self.res.py.call_defs(c)[..]
            {
                return Target::Def(one, "import");
            }
            return Target::None; // a method on some value: its type is unknown here, and std or a dependency may define it
        }
        self.through_path(s)
    }

    /// A method call on a receiver whose type the method tables can follow.
    fn typed(&self, s: &Scope<'_>) -> Option<(usize, &'static str)> {
        let (c, res) = (s.c, self.res);
        let d = c
            .recv
            .as_ref()
            .and_then(|(b, st)| res.type_of(b, st, c.file))
            .and_then(|(ty, file)| res.method(&ty, &c.name, file, c.args))?;
        let by_field = !s.rust
            && c.recv.as_ref().is_some_and(|(_, st)| {
                st.iter()
                    .rev()
                    .find(|x| !matches!(x, Step::Try))
                    .is_some_and(|x| matches!(x, Step::Field(_)))
            });
        let by_return =
            matches!(&c.recv, Some((Base::Call(f), _)) if res.owner(f, c.file).is_none());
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
    }

    /// A name or qualifier the file imports from `module`.
    fn through_import(&self, s: &Scope<'_>, module: &str) -> Target {
        let (c, t) = (s.c, self.res.t);
        if !t.local(module, c.file) {
            // A call into an outside package: counted for the architecture map, never linked.
            return Target::Outside(package_of(t.files[c.file].1, module));
        }
        if matches!(t.files[c.file].1, Lang::Ts | Lang::Tsx | Lang::Js)
            && c.member
            && !c.qualifier.is_empty()
            && !t.namespaces[c.file].contains(&c.qualifier)
        {
            let targets = self.res.js.exported(c.file, module, &c.qualifier, true);
            if let [d] = targets[..] {
                let (cls, need_static) = if t.defs[d].kind == "type" {
                    (Some(d), true)
                } else if t.defs[d].kind == "value" {
                    (
                        t.defs[d]
                            .ret
                            .as_deref()
                            .and_then(|r| self.res.js.cls(r, t.defs[d].file)),
                        false,
                    )
                } else {
                    (None, false)
                };
                if let Some(id) = cls {
                    return Target::found(
                        self.res
                            .js_method_filtered(id, &c.name, c.args, need_static)
                            .map(|m| (m, "import")),
                    );
                }
            }
        }
        if t.files[c.file].1 == Lang::Python
            && c.member
            && !c.qualifier.is_empty()
            && c.module_alias.is_some()
        {
            let targets = self
                .res
                .py
                .defs_named_with_values(&self.res.py.module_files(c.file, module), &c.qualifier);
            if let [d] = targets[..]
                && t.defs[d].kind == "value"
                && let Some(ret) = t.defs[d].ret.as_deref()
                && let Some(m) = self.res.method(ret, &c.name, t.defs[d].file, c.args)
            {
                return Target::Def(m, "import");
            }
        }
        let found = self.import_candidates(s, module);
        match t.pick(&narrow(t.defs, &found, c.args)) {
            Some(d) => Target::Def(d, "import"),
            None => Target::None,
        }
    }

    /// The definitions a project module's import reaches, before they are narrowed to one.
    fn import_candidates(&self, s: &Scope<'_>, module: &str) -> SmallIdx {
        let (c, t) = (s.c, self.res.t);
        let lang = t.files[c.file].1;
        match t.crates.get(first(module)) {
            // From a workspace crate: its definitions, narrowed by the module path inside it when one is given.
            Some(home) => {
                let inside: SmallIdx = s
                    .cands()
                    .iter()
                    .copied()
                    .filter(|&x| t.rust_dir[t.defs[x].file] == Some(home.as_str()))
                    .collect();
                if module.contains("::") {
                    let in_mod = t.in_module(&inside, module);
                    if in_mod.len() == 1 {
                        return in_mod;
                    }
                }
                inside
            }
            // A relative or tsconfig/jsconfig-aliased JavaScript/TypeScript import names one file: `./websocket` or
            // `@/lib/ws`, as a file or a folder's index; `adapter/bun/` must not reach `helper/websocket/` (hono, 18 Nov 2026).
            None if matches!(lang, Lang::Ts | Lang::Tsx | Lang::Js)
                && (module.starts_with('.')
                    || resolve_js_alias(t.tsconfigs, &t.files[c.file].0, module, t.js_stems)
                        .is_some()) =>
            {
                // A name reaches through a barrel's re-exports bare or through `import * as ns`; a class
                // (`Foo.create()`) could name any member, so it stays on the module's own definitions.
                let follow = c.qualifier.is_empty() || t.namespaces[c.file].contains(&c.qualifier);
                self.res
                    .js
                    .exported(c.file, module, &c.name, follow)
                    .into_iter()
                    .filter(|&x| !c.is_new || t.defs[x].class)
                    .collect()
            }
            // A Python package: the definition its imports reach, or else the module's own by name.
            None if lang == Lang::Python => match self.res.py.call_defs(c)[..] {
                [one] => smallvec::smallvec![one],
                _ => t.in_module(s.cands(), module),
            },
            None if lang == Lang::Java
                && c.qualifier.is_empty()
                && module
                    .rsplit_once('.')
                    .is_some_and(|(_, stem)| stem == c.name) =>
            {
                let class_mod = module.rsplit_once('.').map_or(module, |(cls, _)| cls);
                t.in_module(s.cands(), class_mod)
            }
            None => t.in_module(s.cands(), module),
        }
    }

    /// A call not made through an import: `Type::f()`, `Class.f()`, or `crate::f()` and `module::f()`.
    fn through_path(&self, s: &Scope<'_>) -> Target {
        let (c, t) = (s.c, self.res.t);
        let by_type = if s.rust {
            // Rust: only a method of that very type. The file rule linked `ByteBuf::default()` (derived) to a neighbour's
            // `impl Default for Phase` (brotli, 18 Nov 2026).
            c.module_alias
                .as_deref()
                .and_then(|q| self.res.rust.path_method(q, &c.name, c.file, c.args, false))
                .or_else(|| {
                    self.res.rust.path_method(
                        &c.qualifier,
                        &c.name,
                        c.file,
                        c.args,
                        c.module_alias.is_none(),
                    )
                })
        } else {
            self.owned_by(s, &c.qualifier)
        };
        if let Some(one) = by_type {
            return Target::Def(one, "type_path");
        }
        if s.rust && self.res.rust.rtype(&c.qualifier, c.file, false).is_some() {
            return Target::None; // a project type without that method: derived, a trait default, or a trait from a dependency
        }
        if s.rust
            && c.qualifier == "super"
            && let Some(one) = self.res.rust.super_mod_def(c.file, &c.name)
        {
            return Target::Def(one, "module_path");
        }
        if s.rust
            && let Some(one) = self.res.rust.inline_mod_def(c.file, &c.qualifier, &c.name)
        {
            return Target::Def(one, "module_path");
        }
        if c.qualifier.is_empty() {
            // A bare name defined in another file, not imported: measured 0 right in 12 (17 Nov 2026), so never linked.
            return Target::None;
        }
        // `footnote_core::hash()`, `store::open()`: the qualifier names a crate (its folder) or a module (its file).
        let found: SmallIdx = match t.crates.get(c.qualifier.as_str()) {
            Some(d) => s
                .cands()
                .iter()
                .copied()
                .filter(|&x| t.rust_dir[t.defs[x].file] == Some(d.as_str()))
                .collect(),
            None => t.in_module(s.cands(), &c.qualifier),
        };
        match found.as_slice() {
            [one] => Target::Def(*one, "module_path"),
            _ => Target::None,
        }
    }

    /// `Type::f()` or `Class.f()`: the `f` defined in the file that defines `Type`, when that is one definition.
    fn owned_by(&self, s: &Scope<'_>, q: &str) -> Option<usize> {
        if q.is_empty() {
            return None;
        }
        let t = self.res.t;
        if matches!(t.files[s.c.file].1, Lang::Ts | Lang::Tsx | Lang::Js)
            && let Some(cls) = self.res.js.cls(q, s.c.file)
        {
            return self
                .res
                .js_method_filtered(cls, &s.c.name, s.c.args, s.c.member);
        }
        if t.files[s.c.file].1 == Lang::Python {
            if let Some(m) = self.res.method(q, &s.c.name, s.c.file, s.c.args) {
                return Some(m);
            }
            let same_cls_methods: SmallIdx = t
                .by_name
                .get(q)
                .into_iter()
                .flatten()
                .copied()
                .filter(|&d| t.defs[d].file == s.c.file && t.defs[d].class)
                .filter_map(|cls| self.res.py_method(cls, &s.c.name, s.c.args))
                .collect();
            if let Some(one) = t.pick(&same_cls_methods) {
                return Some(one);
            }
        }
        let homes: FxHashSet<usize> = t
            .by_name
            .get(q)
            .into_iter()
            .flatten()
            .filter(|&&d| t.defs[d].kind == "type")
            .map(|&d| t.defs[d].file)
            .collect();
        let in_homes: SmallIdx = s
            .cands()
            .iter()
            .copied()
            .filter(|d| homes.contains(&t.defs[*d].file))
            .collect();
        t.pick(&narrow(t.defs, &in_homes, s.c.args))
    }

    fn link_to(&mut self, c: &Call, target: usize, rule: &'static str) {
        let mut roles = if c.in_macro { MACRO_ARG } else { 0 };
        let occ_rule = if rule == "propagated_literal" {
            roles |= PROPAGATED_LITERAL;
            "propagated_literal"
        } else {
            ""
        };
        self.docs[c.file].occurrences.push(Occurrence {
            range: c.range,
            symbol: symbol(self.project, self.res.t, &self.res.t.defs[target]),
            roles,
            enclosing: None,
            rule: occ_rule,
        });
        self.log_rule(c, target, rule);
        self.resolved += 1;
    }

    /// FOOTNOTE_CODE_RULES: the call's file, line and name, the target's file and the rule.
    fn log_rule(&mut self, c: &Call, target: usize, rule: &str) {
        if !self.record_rules {
            return;
        }
        let t = self.res.t;
        self.rules.push(format!(
            "{}\t{}\t{}\t{}\t{rule}",
            t.files[c.file].0,
            c.range[0] + 1,
            c.name,
            t.files[t.defs[target].file].0
        ));
    }

    /// An unresolved call: the opt-in guess tier first, then the report, so an agent knows where to grep.
    fn report_unresolved(&mut self, s: &Scope<'_>) {
        let (c, t) = (s.c, self.res.t);
        // Tried and dropped (19 Nov 2026): a name defined once in the project (member 0.04 to 0.69, bare 0.0 to 0.65 precision).
        if self.guesses
            && let Some(d) = self.by_receiver_name(c)
        {
            self.docs[c.file].occurrences.push(Occurrence {
                range: c.range,
                symbol: symbol(self.project, t, &t.defs[d]),
                roles: GUESS,
                enclosing: None,
                rule: "guess_receiver_name",
            });
            self.log_rule(c, d, "guess_receiver_name");
        }
        // Five candidates at most, the nearest first (#406): this file, the imported module, this crate, then the longest
        // shared folder.
        type NearKey = (bool, bool, bool, std::cmp::Reverse<usize>, usize);
        let mut top: [(NearKey, usize); 5] =
            [((true, true, true, std::cmp::Reverse(0), usize::MAX), 0); 5];
        let mut len = 0usize;
        let call_path = &t.files[c.file].0;
        let call_rust_dir = t.rust_dir[c.file];
        let via_crate_dir = s
            .via
            .filter(|_| s.rust)
            .and_then(|m| t.crates.get(first(m)).map(String::as_str));
        let via_last = s.via.map(super::resolve::module_last);
        for (ord, &d) in s.cands().iter().enumerate() {
            let def_file = t.defs[d].file;
            let at = &t.files[def_file].0;
            let shared = at
                .split('/')
                .zip(call_path.split('/'))
                .take_while(|(x, y)| x == y)
                .count();
            let imported = if let Some(dir) = via_crate_dir {
                t.rust_dir[def_file] == Some(dir)
            } else if let Some(last) = via_last {
                super::resolve::path_in_module(at, last)
            } else {
                false
            };
            let key = (
                def_file != c.file,
                !imported,
                t.rust_dir[def_file] != call_rust_dir,
                std::cmp::Reverse(shared),
                ord,
            );
            if len < 5 {
                let mut i = len;
                while i > 0 && key < top[i - 1].0 {
                    top[i] = top[i - 1];
                    i -= 1;
                }
                top[i] = (key, d);
                len += 1;
            } else if key < top[4].0 {
                let mut i = 4;
                while i > 0 && key < top[i - 1].0 {
                    top[i] = top[i - 1];
                    i -= 1;
                }
                top[i] = (key, d);
            }
        }
        self.docs[c.file].unresolved.push(Unresolved {
            line: c.range[0] + 1,
            name: c.name.clone(),
            candidates: top[..len]
                .iter()
                .map(|&(_, d)| format!("{}:{}", t.files[t.defs[d].file].0, t.defs[d].range[0] + 1))
                .collect(),
        });
    }

    /// `store.save()`: a receiver named like a project type (`Store`, `my_store` -> `MyStore`), when that type has the method.
    fn by_receiver_name(&self, c: &Call) -> Option<usize> {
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
            .then(|| self.res.method(&ty, &c.name, c.file, c.args))
            .flatten()
    }
}

/// The SCIP-style symbol of a definition.
fn symbol(project: &str, t: &Tables<'_>, d: &Def) -> String {
    format!(
        "treesitter local {project} . {}/{}:{}{}",
        t.files[d.file].0,
        d.name,
        d.range[0],
        match d.kind {
            "function" => "().",
            "module" => "/",
            "value" => ".",
            _ => "#",
        }
    )
}

#[cfg(test)]
mod tests {
    use super::super::{Extracted, Loaded};
    use super::*;

    fn empty_extracted(n: usize) -> Extracted {
        Extracted {
            cpp: FxHashMap::default(),
            defs: Vec::new(),
            calls: Vec::new(),
            imports: vec![FxHashMap::default(); n],
            top_imports: vec![FxHashSet::default(); n],
            conflicting: vec![FxHashSet::default(); n],
            reexports: (0..n).map(|_| Vec::new()).collect(),
            namespaces: vec![FxHashSet::default(); n],
            py_imports: (0..n).map(|_| Vec::new()).collect(),
            py_all: vec![Default::default(); n],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        }
    }

    fn loaded(files: Vec<(String, Lang, Vec<u8>)>) -> Loaded {
        Loaded {
            files,
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        }
    }

    fn method(file: usize, owner: &str, name: &str, line: i32, sig: &str) -> Def {
        let mut d = Def::new(
            name.into(),
            "function",
            [line, 0, line, 6],
            [line, 0, line, 20],
            sig.into(),
        );
        d.file = file;
        d.owner = Some(owner.into());
        d
    }

    #[test]
    fn self_call_matches_only_enclosing_class_owner() {
        let src = loaded(vec![
            ("a.ts".into(), Lang::Ts, Vec::new()),
            ("lib.rs".into(), Lang::Rust, Vec::new()),
        ]);
        let mut x = empty_extracted(2);
        x.defs = vec![
            method(0, "A", "helper", 1, "helper()"),
            method(1, "A", "helper", 1, "fn helper(&self)"),
            method(1, "B", "helper", 4, "fn helper(&self)"),
        ];
        // TS: B.run() { this.helper(); } with no typed receiver must not link to A::helper().
        let mut ts_call_no_within = Call::new("helper".into(), "this".into(), [5, 0, 5, 6]);
        ts_call_no_within.file = 0;
        ts_call_no_within.member = true;
        let mut ts_call_b = Call::new("helper".into(), "this".into(), [6, 0, 6, 6]);
        ts_call_b.file = 0;
        ts_call_b.member = true;
        ts_call_b.within = vec!["B".into()];
        // Rust: B::run() { self.helper(); } must find B::helper (index 2), not stop at same[0] (A::helper).
        let mut rs_call_b = Call::new("helper".into(), "self".into(), [7, 0, 7, 6]);
        rs_call_b.file = 1;
        rs_call_b.member = true;
        rs_call_b.within = vec!["B".into()];
        // Rust: C::run() { self.helper(); } must not link to A::helper or B::helper.
        let mut rs_call_c = Call::new("helper".into(), "self".into(), [8, 0, 8, 6]);
        rs_call_c.file = 1;
        rs_call_c.member = true;
        rs_call_c.within = vec!["C".into()];

        let calls = vec![ts_call_no_within, ts_call_b, rs_call_b, rs_call_c];
        let t = Tables::new(&src, &x);
        let res = Resolver::new(&t, &x.rust_links);
        let linked = link_calls("demo", &res, &calls, &[], false, true);
        assert_eq!(linked.resolved, 1, "{:?}", linked.rules);
        assert_eq!(linked.rules, ["lib.rs\t8\thelper\tlib.rs\tsame_file"]);
    }

    #[test]
    fn through_import_stops_when_qualifier_resolves_to_single_class() {
        let src = loaded(vec![
            ("models.ts".into(), Lang::Ts, Vec::new()),
            ("main.ts".into(), Lang::Ts, Vec::new()),
        ]);
        let mut x = empty_extracted(2);
        let mut user = Def::new(
            "User".into(),
            "type",
            [0, 0, 0, 4],
            [0, 0, 1, 1],
            "class User".into(),
        );
        user.file = 0;
        user.class = true;
        let mut order = Def::new(
            "Order".into(),
            "type",
            [2, 0, 2, 5],
            [2, 0, 4, 1],
            "class Order".into(),
        );
        order.file = 0;
        order.class = true;
        x.defs = vec![
            user,
            order,
            method(0, "Order", "cancel", 3, "static cancel()"),
        ];
        x.imports[1].insert("User".into(), "./models".into());

        let mut call = Call::new("cancel".into(), "User".into(), [1, 0, 1, 6]);
        call.file = 1;
        call.member = true;

        let t = Tables::new(&src, &x);
        let res = Resolver::new(&t, &x.rust_links);
        let linked = link_calls("demo", &res, &[call], &[], false, true);
        assert_eq!(linked.resolved, 0, "{:?}", linked.rules);
        assert!(linked.rules.is_empty(), "{:?}", linked.rules);
    }
}
