//! The index stage of the tree-sitter base layer: the project-wide tables built from what `extract` read, and the
//! per-language resolvers over them. Each resolver answers one question about a name (which type, which module, which
//! method), abstaining whenever two definitions could be meant; the call-by-call linking that uses them is in `link.rs`.
use super::{
    Base, Call, Def, Extracted, FieldMap, Lang, Loaded, MAX_REEXPORT_HOPS, PY_STDLIB, PyAll,
    PyImport, ReExport, SmallIdx, Step, TsConfigMap, TypeEnv, dir_of, first, head, head_dyn,
    is_ident, narrow, relative, resolve_js_alias, resolve_type, strip_js_ext, unwrap_ty,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

/// The project-wide tables every resolver reads: the files, what `extract` read from them, and the name indexes on top.
pub(super) struct Tables<'a> {
    pub root: &'a std::path::Path,
    pub canon_root: Option<&'a std::path::Path>,
    pub files: &'a [(String, Lang, Vec<u8>)],
    pub lazy: &'a [bool],
    pub defs: &'a [Def],
    pub imports: &'a [FxHashMap<String, String>],
    pub top_imports: &'a [FxHashSet<String>],
    pub conflicting: &'a [FxHashSet<String>],
    pub reexports: &'a [Vec<ReExport>],
    pub cpp: &'a FxHashMap<usize, super::cpp::Facts>,
    pub namespaces: &'a [FxHashSet<String>],
    pub py_imports: &'a [Vec<PyImport>],
    pub py_all: &'a [PyAll],
    pub raw_fields: &'a FieldMap,
    pub field_names: &'a FxHashSet<(usize, String, String)>,
    pub supers: &'a FxHashMap<(usize, String), Vec<String>>,
    pub crates: &'a FxHashMap<String, String>,
    pub tsconfigs: &'a TsConfigMap,
    pub js_stems: &'a FxHashSet<String>,
    /// Directory prefixes ending with `/` that hold `main.rs` or `lib.rs` (for O(1) `module_of`).
    crate_roots: FxHashSet<&'a str>,
    /// Definition name -> its indexes. A class `constructor` is a definition for its calls' caller only: no name, owner or
    /// method lookup reaches it (#405).
    pub by_name: FxHashMap<&'a str, Vec<usize>>,
    /// Method tables: (type, method) -> its definitions, from every `impl Type` and `trait Type` block.
    pub methods: FxHashMap<(&'a str, &'a str), Vec<usize>>,
    /// Which modules are the project's own: every path component, without extension.
    stems: FxHashSet<String>,
    java_dirs: FxHashSet<String>,
    /// Rust, per file: the folder of the workspace crate that holds it (the deepest `Cargo.toml` above it).
    pub rust_dir: Vec<Option<&'a str>>,
}

impl<'a> Tables<'a> {
    pub(super) fn new(src: &'a Loaded, x: &'a Extracted) -> Self {
        let files = src.files.as_slice();
        let defs = x.defs.as_slice();
        let by_name: FxHashMap<&str, Vec<usize>> = defs
            .iter()
            .enumerate()
            .filter(|(_, d)| !d.ctor && !d.variant)
            .fold(FxHashMap::default(), |mut m, (i, d)| {
                m.entry(d.name.as_str()).or_default().push(i);
                m
            });
        let methods: FxHashMap<(&str, &str), Vec<usize>> =
            defs.iter()
                .enumerate()
                .fold(FxHashMap::default(), |mut m, (i, d)| {
                    if let Some(o) = d.owner.as_ref().filter(|_| !d.ctor) {
                        m.entry((o.as_str(), d.name.as_str())).or_default().push(i);
                    }
                    m
                });
        let rust_dir: Vec<Option<&str>> = files
            .iter()
            .map(|(p, l, _)| {
                (*l == Lang::Rust)
                    .then(|| {
                        src.crates
                            .values()
                            .map(String::as_str)
                            .filter(|d| p.starts_with(d))
                            .max_by_key(|d| d.len())
                    })
                    .flatten()
            })
            .collect();
        let crate_roots: FxHashSet<&'a str> = files
            .iter()
            .filter_map(|(fp, _, _)| {
                fp.strip_suffix("main.rs")
                    .or_else(|| fp.strip_suffix("lib.rs"))
            })
            .collect();
        Self {
            root: std::path::Path::new(""),
            canon_root: None,
            files,
            lazy: &[],
            defs,
            imports: &x.imports,
            top_imports: &x.top_imports,
            conflicting: &x.conflicting,
            reexports: &x.reexports,
            cpp: &x.cpp,
            namespaces: &x.namespaces,
            py_imports: &x.py_imports,
            py_all: &x.py_all,
            raw_fields: &x.raw_fields,
            field_names: &x.field_names,
            supers: &x.supers,
            crates: &src.crates,
            tsconfigs: &src.tsconfigs,
            js_stems: &src.js_stems,
            crate_roots,
            by_name,
            methods,
            stems: path_stems(files),
            java_dirs: java_package_dirs(files),
            rust_dir,
        }
    }

    pub(super) fn with_lazy(
        mut self,
        root: &'a std::path::Path,
        canon_root: Option<&'a std::path::Path>,
        lazy: &'a [bool],
    ) -> Self {
        self.root = root;
        self.canon_root = canon_root;
        self.lazy = lazy;
        self
    }

    /// Whether the module `m`, as written in `file`, is the project's own: relative paths, `crate`/`self`/`super`, or a name
    /// some project path carries.
    pub(super) fn local(&self, m: &str, file: usize) -> bool {
        if self.files[file].1 == Lang::Java {
            // `a.b.C` or `a.b.C.f` (a static import): the package is `a/b` or `a/b/C`'s parent.
            let path = m.replace('.', "/");
            return std::iter::successors(Some(path.as_str()), |p| p.rsplit_once('/').map(|x| x.0))
                .skip(1)
                .take(2)
                .any(|d| self.java_dirs.contains(d));
        }
        if matches!(self.files[file].1, Lang::Ts | Lang::Tsx | Lang::Js)
            && resolve_js_alias(self.tsconfigs, &self.files[file].0, m, self.js_stems).is_some()
        {
            return true;
        }
        m.starts_with('.')
            || m.starts_with('/')
            || ["crate", "self", "super"].contains(&first(m))
            || self.stems.contains(&first(m).replace('-', "_"))
            || self.crates.contains_key(first(m)) // a workspace crate (`use deep::helper`)
    }

    /// The bare name of a type as written in `file`: Rust keeps a path's head only when it is a single word.
    pub(super) fn type_name(&self, ty: &str, file: usize) -> Option<String> {
        if self.files[file].1 == Lang::Rust {
            if ty.contains("::") {
                return None;
            }
            let h = head(ty);
            (!h.is_empty()).then_some(h)
        } else {
            head_dyn(ty)
        }
    }

    /// The file that declares a type, when the name is unique.
    pub(super) fn home(&self, o: &str) -> Option<usize> {
        match self
            .by_name
            .get(o)?
            .iter()
            .filter(|&&d| self.defs[d].kind == "type")
            .collect::<SmallVec<[&usize; 4]>>()[..]
        {
            [d] => Some(self.defs[*d].file),
            _ => None,
        }
    }

    /// One definition, or the first of several in one file with one owner in Python, TypeScript and JavaScript: `@overload`
    /// signatures and property setters are one symbol there. Java and Rust overloads are different functions: abstain.
    pub(super) fn pick(&self, found: &[usize]) -> Option<usize> {
        let defs = self.defs;
        match found {
            [one] => Some(*one),
            [first, rest @ ..]
                if matches!(
                    self.files[defs[*first].file].1,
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
    }

    /// The candidates `cands` that sit in the module `module` names: a folder by its name, the file by its exact stem.
    pub(super) fn in_module(&self, cands: &[usize], module: &str) -> SmallIdx {
        let last = module_last(module);
        cands
            .iter()
            .copied()
            .filter(|&d| path_in_module(&self.files[self.defs[d].file].0, last))
            .collect()
    }
}

pub(super) fn module_last(module: &str) -> &str {
    module
        .trim_start_matches(['.', '/'])
        .rsplit(['/', '.', ':'])
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

pub(super) fn path_in_module(path: &str, last: &str) -> bool {
    let (dir, file) = match path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, path),
    };
    // A folder by its name, the file by its exact stem: `./hono` is not `hono.test.ts` (hono).
    if file.rsplit_once('.').map(|s| s.0) == Some(last) {
        return true;
    }
    dir.is_some_and(|d| d.split('/').any(|seg| seg == last))
}

/// Every component of every project path, without extension: a module name that matches one is the project's own.
fn path_stems(files: &[(String, Lang, Vec<u8>)]) -> FxHashSet<String> {
    files
        .iter()
        .flat_map(|(p, ..)| {
            p.split('/')
                .map(|s| s.split('.').next().unwrap_or(s).replace('-', "_"))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Java packages the project holds, as every tail of a source folder: `org/acme/store` for `src/main/java/org/acme/store`.
/// Its folders are named `java` and `main` too, so a stem match would call `java.util.Set` local.
fn java_package_dirs(files: &[(String, Lang, Vec<u8>)]) -> FxHashSet<String> {
    /// The package folder under a standard source root (`src/main/java/org/acme` is `org/acme`); the folders of the root
    /// itself (`java`, `main`) are never packages, so `java.util.Set` stays the JDK's.
    fn under_source_root(d: &str) -> (&str, bool) {
        for root in ["src/main/java", "src/test/java", "src/java", "src"] {
            let at = if let Some(rest) = d.strip_prefix(root) {
                Some(rest)
            } else {
                d.find(&format!("/{root}"))
                    .map(|i| &d[i + 1 + root.len()..])
            };
            if let Some(rest) = at.filter(|r| r.is_empty() || r.starts_with('/')) {
                return (rest.trim_start_matches('/'), true);
            }
        }
        (d, false)
    }
    let mut out = FxHashSet::default();
    for f in files.iter().filter(|f| f.1 == Lang::Java) {
        let Some((dir, _)) = f.0.rsplit_once('/') else {
            continue;
        };
        let (pkg, rooted) = under_source_root(dir);
        if pkg.is_empty() {
            continue;
        }
        out.insert(pkg.to_string());
        if !rooted {
            for (i, c) in pkg.char_indices() {
                if c == '/' {
                    out.insert(pkg[i + 1..].to_string());
                }
            }
        }
    }
    out
}

/// Rust: `use` paths followed to the type they name, and method lookup through impls and traits (#406).
pub(super) struct RustResolver<'a> {
    t: &'a Tables<'a>,
    /// Method tables keyed by the type definition, not its name: crates can define a `Builder` each.
    methods: FxHashMap<(usize, &'a str), Vec<usize>>,
    /// The traits a type implements and the supertraits of a trait, as type definitions: where a default method is found.
    traits: FxHashMap<usize, Vec<usize>>,
    /// `(crate_dir, alias) -> target_crate_name` from `pub extern crate target as alias;`.
    extern_crates: FxHashMap<(&'a str, String), String>,
    /// `(file, alias) -> (orig_name, module)` from `use module::orig_name as alias;`.
    use_aliases: FxHashMap<(usize, String), (String, String)>,
    /// `(file, inline_mod_name) -> item names` from `mod name { ... }`.
    inline_mods: FxHashMap<(usize, String), FxHashSet<String>>,
    /// Enum tuple variants keyed by variant name (kept out of `Tables::by_name`).
    variants_by_name: FxHashMap<&'a str, Vec<usize>>,
    /// `"Enum::Variant" -> (file, field_ty)` for 1-field tuple variants.
    variant_field_types: FxHashMap<String, Vec<(usize, String)>>,
}

impl<'a> RustResolver<'a> {
    fn new(t: &'a Tables<'a>, links: &[(usize, String, String)]) -> Self {
        let mut r = Self {
            t,
            methods: FxHashMap::default(),
            traits: FxHashMap::default(),
            extern_crates: FxHashMap::default(),
            use_aliases: FxHashMap::default(),
            inline_mods: FxHashMap::default(),
            variants_by_name: FxHashMap::default(),
            variant_field_types: FxHashMap::default(),
        };
        for (i, d) in t.defs.iter().enumerate() {
            if t.files[d.file].1 == Lang::Rust && d.variant {
                r.variants_by_name
                    .entry(d.name.as_str())
                    .or_default()
                    .push(i);
            }
        }
        let mut real_links = Vec::new();
        for (file, a, b) in links {
            if let Some(alias) = a.strip_prefix("\0extern\0") {
                if let Some(dir) = t.rust_dir[*file] {
                    r.extern_crates.insert((dir, alias.to_string()), b.clone());
                }
            } else if let Some(alias) = a.strip_prefix("\0alias\0") {
                if let Some((mod_path, orig)) = b.rsplit_once("::") {
                    r.use_aliases.insert(
                        (*file, alias.to_string()),
                        (orig.to_string(), mod_path.to_string()),
                    );
                }
            } else if let Some(mod_name) = a.strip_prefix("\0mod\0") {
                r.inline_mods
                    .entry((*file, mod_name.to_string()))
                    .or_default()
                    .insert(b.clone());
            } else if let Some(vkey) = a.strip_prefix("\0vty\0") {
                r.variant_field_types
                    .entry(vkey.to_string())
                    .or_default()
                    .push((*file, b.clone()));
            } else if a.starts_with("\0testmod\0") {
                // Handled when the files are merged: it marks test files.
            } else {
                real_links.push((*file, a.clone(), b.clone()));
            }
        }
        r.methods = r.method_table();
        r.traits = r.trait_table(&real_links);
        r
    }

    fn method_table(&self) -> FxHashMap<(usize, &'a str), Vec<usize>> {
        let t = self.t;
        t.defs
            .iter()
            .enumerate()
            .fold(FxHashMap::default(), |mut m, (i, d)| {
                if t.files[d.file].1 == Lang::Rust
                    && !d.qualified_owner
                    && let Some(ty) = d
                        .owner
                        .as_deref()
                        .filter(|o| !o.is_empty())
                        .and_then(|o| self.rtype(o, d.file, true))
                {
                    m.entry((ty, d.name.as_str())).or_default().push(i);
                }
                m
            })
    }

    fn trait_table(&self, links: &[(usize, String, String)]) -> FxHashMap<usize, Vec<usize>> {
        let mut traits: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
        for (file, ty, tr) in links {
            if let (Some(t), Some(r)) = (self.rtype(ty, *file, true), self.rtype(tr, *file, true))
                && t != r
                && !traits.get(&t).is_some_and(|v| v.contains(&r))
            {
                traits.entry(t).or_default().push(r);
            }
        }
        traits
    }

    /// The module a `src/` file is: `src/a/mod.rs` and `src/a.rs` are `a`, `lib.rs` and `main.rs` the crate root.
    /// Also handles non-`src/` crate roots like `crates/core/main.rs` (`crates/core/flags/lowargs.rs` -> `flags::lowargs`).
    fn module_of(&self, f: usize) -> Option<SmallVec<[&'a str; 6]>> {
        let t = self.t;
        let dir = t.rust_dir[f]?;
        let rel = t.files[f].0.strip_prefix(dir)?;
        let rel = if let Some(s) = rel.strip_prefix("src/") {
            s
        } else if let Some((sub, rest)) = rel.split_once('/')
            && sub == "crates"
            && let Some((c, after_sub)) = rest.split_once('/')
            && t.crate_roots
                .contains(&t.files[f].0[..dir.len() + 7 + c.len() + 1])
        {
            after_sub
        } else {
            rel
        };
        let rel = rel.strip_suffix(".rs")?;
        let rel = rel.strip_suffix("/mod").unwrap_or(rel);
        Some(if matches!(rel, "lib" | "main") {
            SmallVec::new()
        } else {
            rel.split('/').collect()
        })
    }

    /// `use <module>::<name>` in a Rust file, followed to the type it names (#406). The module is a workspace crate
    /// (`grep_regex::..`) or a path inside the file's own (`crate::`, `self::`, `super::`); anything else (`std`, a
    /// dependency) is not ours, so a dependency's type never binds to a project type of the same name. In that crate the
    /// type is the one defined in the named module; when the module only re-exports it, the one of that name in the crate.
    /// Two candidates at either step abstain.
    fn import_type(&self, name: &str, file: usize, module: &str) -> Option<usize> {
        let t = self.t;
        let mut segs = module.split("::");
        let head = segs.next()?;
        let (mut dir, mut at) = match head {
            "crate" => (t.rust_dir[file]?, SmallVec::new()),
            "self" => (t.rust_dir[file]?, self.module_of(file)?),
            "super" => {
                let mut m = self.module_of(file)?;
                m.pop();
                (t.rust_dir[file]?, m)
            }
            h => (t.crates.get(h)?.as_str(), SmallVec::new()),
        };
        let mut first_after_crate = !matches!(head, "crate" | "self" | "super");
        for s in segs {
            if first_after_crate
                && let Some(target_crate) = self.extern_crates.get(&(dir, s.to_string()))
                && let Some(target_dir) = t.crates.get(target_crate.as_str())
            {
                dir = target_dir.as_str();
                at.clear();
                first_after_crate = false;
                continue;
            }
            first_after_crate = false;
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
        let all: SmallIdx = t
            .by_name
            .get(name)?
            .iter()
            .copied()
            .filter(|&d| t.defs[d].kind == "type" && t.rust_dir[t.defs[d].file] == Some(dir))
            .collect();
        let there: SmallIdx = all
            .iter()
            .copied()
            .filter(|&d| {
                self.module_of(t.defs[d].file).is_some_and(|m| m == at)
                    // `mod tests { use super::Store; }` sits in the file that defines it.
                    || (relative && t.defs[d].file == file)
            })
            .collect();
        match if there.is_empty() { &all } else { &there }[..] {
            [d] => Some(d),
            _ => None,
        }
    }

    /// The one type definition a Rust type name denotes in `file`: through its `use`, else (`local_ok`) the only one the
    /// file defines (an item hides a glob import), else the only one in the project. A call's qualifier keeps only its last
    /// word (`io::Error::new` is `Error`), so path calls pass `local_ok = false` and keep the project-wide rule.
    pub(super) fn rtype(&self, ty: &str, file: usize, local_ok: bool) -> Option<usize> {
        let t = self.t;
        let head_part = ty
            .trim()
            .trim_start_matches('&')
            .trim_start()
            .split('<')
            .next()
            .unwrap_or("");
        if let Some((mod_path, type_name)) = head_part.rsplit_once("::") {
            let mod_path = mod_path
                .trim_start_matches("mut ")
                .trim_start_matches("dyn ")
                .trim_start_matches("impl ")
                .trim();
            let type_name = type_name.trim();
            let first_seg = mod_path.split("::").next().unwrap_or("");
            if matches!(first_seg, "crate" | "self" | "super") || t.crates.contains_key(first_seg) {
                return self.import_type(type_name, file, mod_path);
            }
            let rest = mod_path.strip_prefix(first_seg).unwrap_or("");
            if let Some((orig, imp_mod)) = self.use_aliases.get(&(file, first_seg.to_string())) {
                let full_mod = format!("{imp_mod}::{orig}{rest}");
                return self.import_type(type_name, file, &full_mod);
            }
            if let Some(imp_mod) = t.imports[file].get(first_seg) {
                let full_mod = format!("{imp_mod}::{first_seg}{rest}");
                return self.import_type(type_name, file, &full_mod);
            }
            return None;
        }
        let name = t.type_name(ty, file)?;
        if let Some((orig, module)) = self.use_aliases.get(&(file, name.clone())) {
            return (!t.conflicting[file].contains(&name))
                .then(|| self.import_type(orig, file, module))
                .flatten();
        }
        if let Some(m) = t.imports[file].get(&name) {
            return (!t.conflicting[file].contains(&name))
                .then(|| self.import_type(&name, file, m))
                .flatten();
        }
        let types: SmallIdx = t
            .by_name
            .get(name.as_str())?
            .iter()
            .copied()
            .filter(|&d| t.defs[d].kind == "type")
            .collect();
        if local_ok
            && let [d] = types
                .iter()
                .copied()
                .filter(|&d| t.defs[d].file == file)
                .collect::<SmallIdx>()[..]
        {
            return Some(d);
        }
        match types[..] {
            [d] => Some(d),
            _ => None,
        }
    }

    /// The method `name` of a Rust type definition: its own impls (they win), else the nearest traits that define it, as a
    /// default method: one definition or none.
    pub(super) fn method(&self, ty: usize, name: &str, args: Option<usize>) -> Option<usize> {
        super::bfs_bounded(
            ty,
            |level| {
                let found: SmallIdx = level
                    .iter()
                    .filter_map(|t| self.methods.get(&(*t, name)))
                    .flatten()
                    .copied()
                    .collect();
                if !found.is_empty() {
                    std::ops::ControlFlow::Break(self.t.pick(&narrow(self.t.defs, &found, args)))
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            },
            |t, next| {
                if let Some(traits) = self.traits.get(t) {
                    next.extend(traits.iter().copied());
                }
            },
        )
        .flatten()
    }

    /// `Type::f()` on a call's qualifier. Pass `local_ok = true` when the qualifier has no `::` prefix (e.g. `Parser::new()`).
    pub(super) fn path_method(
        &self,
        q: &str,
        name: &str,
        file: usize,
        args: Option<usize>,
        local_ok: bool,
    ) -> Option<usize> {
        self.method(self.rtype(q, file, local_ok)?, name, args)
    }

    /// Function or type inside an inline `mod mod_name { ... }` in `file`.
    pub(super) fn inline_mod_def(&self, file: usize, mod_name: &str, name: &str) -> Option<usize> {
        if !self
            .inline_mods
            .get(&(file, mod_name.to_string()))?
            .contains(name)
        {
            return None;
        }
        let found: SmallIdx = self
            .t
            .by_name
            .get(name)?
            .iter()
            .copied()
            .filter(|&d| self.t.defs[d].file == file)
            .collect();
        match found[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    /// Function or type inside `super::name` (parent module of `file` in the same crate).
    pub(super) fn super_mod_def(&self, file: usize, name: &str) -> Option<usize> {
        let dir = self.t.rust_dir[file]?;
        // Inside an inline `mod tests { .. }`, `super` is the file's own module: its one definition of that name.
        if self.inline_mods.keys().any(|(f, _)| *f == file) {
            let same: SmallIdx = self
                .t
                .by_name
                .get(name)
                .into_iter()
                .flatten()
                .copied()
                .filter(|&d| self.t.defs[d].file == file && self.t.defs[d].owner.is_none())
                .collect();
            if let [one] = same[..] {
                return Some(one);
            }
        }
        let mut target_mod = self.module_of(file)?;
        target_mod.pop()?;
        let found: SmallIdx = self
            .t
            .by_name
            .get(name)?
            .iter()
            .copied()
            .filter(|&d| {
                self.t.rust_dir[self.t.defs[d].file] == Some(dir)
                    && self.t.defs[d].owner.is_none()
                    && self
                        .module_of(self.t.defs[d].file)
                        .is_some_and(|m| m == target_mod)
            })
            .collect();
        match found[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    /// Field type of a 1-field tuple enum variant (`"ContextMode::Limited"` -> `(&ContextLimited, file)`).
    pub(super) fn variant_field_type(&self, key: &str, file: usize) -> Option<(String, usize)> {
        let cands = self.variant_field_types.get(key)?;
        if let [one] = &cands[..] {
            return Some((one.1.clone(), one.0));
        }
        let (enum_name, _) = key.split_once("::")?;
        let enum_def = self.rtype(enum_name, file, true)?;
        let enum_file = self.t.defs[enum_def].file;
        cands
            .iter()
            .find(|(f, _)| *f == enum_file)
            .map(|(f, ty)| (ty.clone(), *f))
    }

    /// Unqualified enum tuple variant in a `tuple_struct_pattern` (`InvalidInt(ref err)`).
    pub(super) fn bare_variant(&self, name: &str, file: usize) -> Option<usize> {
        let cands = self.variants_by_name.get(name)?;
        let same: SmallIdx = cands
            .iter()
            .copied()
            .filter(|&d| self.t.defs[d].file == file)
            .collect();
        if let [one] = same[..] {
            return Some(one);
        }
        if let Some(mod_path) = self.t.imports[file].get(name)
            && let Some((crate_or_mod, enum_name)) = mod_path.rsplit_once("::")
            && let Some(enum_id) = self
                .rtype(enum_name, file, true)
                .or_else(|| self.import_type(enum_name, file, crate_or_mod))
            && let Some(enum_def) = self.t.defs.get(enum_id)
        {
            let matched: SmallIdx = cands
                .iter()
                .copied()
                .filter(|&d| self.t.defs[d].owner.as_deref() == Some(enum_def.name.as_str()))
                .collect();
            if let [one] = matched[..] {
                return Some(one);
            }
        }
        if matches!(name, "Some" | "Ok" | "Err") {
            return None;
        }
        let dir = self.t.rust_dir[file]?;
        let in_crate: SmallIdx = cands
            .iter()
            .copied()
            .filter(|&d| self.t.rust_dir[self.t.defs[d].file] == Some(dir))
            .collect();
        match in_crate[..] {
            [one] => Some(one),
            _ => None,
        }
    }
}

/// Python (#411): modules by the dotted name they are imported as, and what a name reaches through imports and re-exports.
pub(super) struct PyResolver<'a> {
    t: &'a Tables<'a>,
    /// Python modules by the dotted name they are imported as, with the folder that name is relative to (its import root).
    modules: FxHashMap<String, Vec<(usize, &'a str)>>,
    paths: FxHashMap<&'a str, usize>,
    /// Method tables keyed by the class definition, not its name: two packages can define a `Blueprint` each.
    methods: FxHashMap<(usize, &'a str), Vec<usize>>,
}

impl<'a> PyResolver<'a> {
    fn new(t: &'a Tables<'a>) -> Self {
        let modules = module_index(t.files);
        let paths = module_paths(t.files);
        let defs = t.defs;
        let methods: FxHashMap<(usize, &str), Vec<usize>> =
            defs.iter()
                .enumerate()
                .fold(FxHashMap::default(), |mut m, (i, d)| {
                    if t.files[d.file].1 == Lang::Python
                    && let Some(o) = d.owner.as_deref().filter(|o| !o.is_empty())
                    // The innermost class of that name in this file whose body holds the method.
                    && let Some(&c) = t
                        .by_name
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
        Self {
            t,
            modules,
            paths,
            methods,
        }
    }

    /// The files a Python module path names from `from`: `.mod` and `..` are relative to the importing file's folder. An
    /// absolute path names the module of the importing file's own tree when it has one, else the one nearest the project
    /// root; a tie, or a standard library name, names nothing.
    pub(super) fn module_files(&self, from: usize, module: &str) -> SmallIdx {
        let files = self.t.files;
        let dots = module.chars().take_while(|c| *c == '.').count();
        let rest = &module[dots..];
        if dots == 0 {
            let head = rest.split('.').next().unwrap_or("");
            if rest.is_empty() || PY_STDLIB.split(' ').any(|s| s == head) {
                return SmallIdx::new();
            }
            let Some(found) = self.modules.get(rest) else {
                return SmallIdx::new();
            };
            let mine = dir_of(&files[from].0);
            let own: SmallIdx = found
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
                .collect::<SmallIdx>()[..]
            {
                [one] if own.is_empty() => smallvec::smallvec![one],
                _ => SmallIdx::new(),
            };
        }
        let rest = rest.replace('.', "/");
        let mut parts: SmallVec<[&str; 8]> = dir_of(&files[from].0)
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        for _ in 1..dots {
            if parts.pop().is_none() {
                return SmallIdx::new();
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
            .filter_map(|p| self.paths.get(p.as_str()).copied())
            .collect()
    }

    /// The module-level functions and classes named `name` that a Python module reaches (#411): its own, or, when it has
    /// none, those its `from .mod import name [as ..]` and `from .mod import *` statements hand on (a star import only
    /// passes what the module's `__all__` lists, or its public names when it has none), at most `MAX_REEXPORT_HOPS` hops
    /// away. The caller links only a single definition, so two re-exports of different ones, a cycle or a dead end abstain.
    pub(super) fn defs_named(&self, start: &[usize], name: &str) -> SmallIdx {
        self.defs_named_inner(start, name, false)
    }

    pub(super) fn defs_named_with_values(&self, start: &[usize], name: &str) -> SmallIdx {
        self.defs_named_inner(start, name, true)
    }

    fn defs_named_inner(&self, start: &[usize], name: &str, include_values: bool) -> SmallIdx {
        let t = self.t;
        let mut found: SmallIdx = SmallIdx::new();
        let mut seen: FxHashSet<(usize, String)> = FxHashSet::default();
        let mut work: SmallVec<[(usize, String, u8); 4]> = start
            .iter()
            .copied()
            .map(|f| (f, name.to_string(), 0))
            .collect();
        while let Some((f, n, hops)) = work.pop() {
            if !seen.insert((f, n.clone())) {
                continue;
            }
            let before = found.len();
            found.extend(
                t.by_name
                    .get(n.as_str())
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&d| {
                        t.defs[d].file == f
                            && t.defs[d].owner.is_none()
                            && (matches!(t.defs[d].kind, "function" | "type")
                                || (include_values && t.defs[d].kind == "value"))
                    }),
            );
            if found.len() > before || hops >= MAX_REEXPORT_HOPS {
                continue;
            }
            let named: Vec<&PyImport> = t.py_imports[f]
                .iter()
                .filter(|r| r.module_level && r.bound == n && r.name.is_some())
                .collect();
            if named.is_empty() {
                for r in t.py_imports[f].iter().filter(|r| r.module_level && r.star) {
                    for g in self.module_files(f, &r.module) {
                        let passes = match &t.py_all[g] {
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
                for g in self.module_files(f, &r.module) {
                    work.push((g, r.name.clone().unwrap_or_default(), hops + 1));
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The module files a name in `file` stands for: `import a [as p]`, or `from a import b` where `b` is a submodule and not
    /// something `a` defines. One binding only: a name bound twice has no single identity.
    pub(super) fn qualifier_modules(&self, file: usize, q: &str) -> SmallIdx {
        if let Some((head, tail)) = q.split_once('.') {
            let mut bound: SmallVec<[(&str, Option<&str>); 4]> = self.t.py_imports[file]
                .iter()
                .filter(|r| r.bound == head && !r.star)
                .map(|r| (r.module.as_str(), r.name.as_deref()))
                .collect();
            bound.sort_unstable();
            bound.dedup();
            let [(module, name)] = bound[..] else {
                return SmallIdx::new();
            };
            let base = match name {
                None => module.to_string(),
                Some(n) if module.ends_with('.') => format!("{module}{n}"),
                Some(n) => format!("{module}.{n}"),
            };
            return self.module_files(file, &format!("{base}.{tail}"));
        }
        let mut bound: SmallVec<[(&str, Option<&str>); 4]> = self.t.py_imports[file]
            .iter()
            .filter(|r| r.bound == q && !r.star)
            .map(|r| (r.module.as_str(), r.name.as_deref()))
            .collect();
        bound.sort_unstable();
        bound.dedup();
        let [(module, name)] = bound[..] else {
            return SmallIdx::new();
        };
        let at = self.module_files(file, module);
        let Some(name) = name else { return at };
        if !self.defs_named(&at, name).is_empty() {
            return SmallIdx::new(); // it is a class or a function of that module, not a module
        }
        let sub = if module.ends_with('.') {
            format!("{module}{name}")
        } else {
            format!("{module}.{name}")
        };
        self.module_files(file, &sub)
    }

    /// The one class a Python type name denotes in `file`: through its import (followed across re-exports), else the only
    /// class the file defines, or `pkg.Name` through an imported module. Two candidates abstain (#411).
    pub(super) fn cls(&self, ty: &str, file: usize) -> Option<usize> {
        let t = self.t;
        if t.files[file].1 != Lang::Python {
            return None;
        }
        let ty = ty.trim().trim_matches(['"', '\'']);
        let plain = |s: &str| !s.is_empty() && s.chars().all(is_ident);
        let one = |v: SmallIdx| -> Option<usize> {
            match v
                .into_iter()
                .filter(|&d| t.defs[d].class)
                .collect::<SmallIdx>()[..]
            {
                [d] => Some(d),
                _ => None,
            }
        };
        if let Some((q, n)) = ty.rsplit_once('.') {
            return (q.split('.').all(plain) && plain(n))
                .then(|| one(self.defs_named(&self.qualifier_modules(file, q), n)))
                .flatten();
        }
        let name = t.type_name(ty, file)?;
        let binds: Vec<&PyImport> = t.py_imports[file]
            .iter()
            .filter(|r| r.bound == name)
            .collect();
        let Some(first) = binds.first() else {
            let in_file: Vec<usize> = t
                .by_name
                .get(name.as_str())?
                .iter()
                .copied()
                .filter(|&d| t.defs[d].file == file && t.defs[d].class)
                .collect();
            let top: Vec<usize> = in_file
                .iter()
                .copied()
                .filter(|&d| t.defs[d].span[1] == 0)
                .collect();
            return match top[..] {
                [d] => Some(d),
                _ => match in_file[..] {
                    [d] => Some(d),
                    _ => None,
                },
            };
        };
        let original = first.name.as_ref()?;
        if binds
            .iter()
            .any(|r| r.module != first.module || r.name.as_ref() != Some(original))
        {
            return None;
        }
        one(self.defs_named(&self.module_files(file, &first.module), original))
    }

    /// The definitions a call reaches through its imports. A bare `Name(..)` is the name its `from m import Orig as Name`
    /// takes from `m`, a package re-export followed; `pkg.Name(..)` is `Name` in the module `pkg` stands for.
    pub(super) fn call_defs(&self, c: &Call) -> SmallIdx {
        let imports = &self.t.py_imports[c.file];
        if !c.member && c.qualifier.is_empty() {
            let mut bound: SmallVec<[(&str, &str); 4]> = imports
                .iter()
                .filter(|r| r.bound == c.name && !r.star)
                .filter_map(|r| Some((r.module.as_str(), r.name.as_deref()?)))
                .collect();
            bound.sort_unstable();
            bound.dedup();
            return match bound[..] {
                [(module, name)]
                    if imports.iter().filter(|r| r.bound == c.name).count()
                        == bound.len().max(1) =>
                {
                    self.defs_named(&self.module_files(c.file, module), name)
                }
                _ => SmallIdx::new(),
            };
        }
        c.module_alias.as_deref().map_or_else(SmallIdx::new, |q| {
            self.defs_named(&self.qualifier_modules(c.file, q), &c.name)
        })
    }
}

/// Python modules by the dotted name they are imported as (#411), with the folder that name is relative to (its import
/// root): a file belongs to the package its folders form while they hold an `__init__.py` or sit inside a package that
/// does (an implicit namespace package), so `src/flask/sansio/app.py` is `flask.sansio.app` under `src`.
fn module_index(files: &[(String, Lang, Vec<u8>)]) -> FxHashMap<String, Vec<(usize, &str)>> {
    let init_dirs: FxHashSet<&str> = files
        .iter()
        .filter(|(p, l, _)| *l == Lang::Python && p.rsplit('/').next() == Some("__init__.py"))
        .map(|(p, ..)| dir_of(p))
        .collect();
    let mut py_modules: FxHashMap<String, Vec<(usize, &str)>> = FxHashMap::default();
    for (i, (p, l, _)) in files.iter().enumerate() {
        if *l != Lang::Python {
            continue;
        }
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
    py_modules
}

/// The Python files by path: what a module name resolves to once its file name is known.
fn module_paths(files: &[(String, Lang, Vec<u8>)]) -> FxHashMap<&str, usize> {
    files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.1 == Lang::Python)
        .map(|(i, f)| (f.0.as_str(), i))
        .collect()
}

/// JavaScript and TypeScript: what a `./x` import or a tsconfig alias names, and what a barrel's re-exports hand on.
pub(super) struct JsResolver<'a> {
    t: &'a Tables<'a>,
    /// The files by their path without extension: what a `./x` import names, as `x` or `x/index`.
    stem_files: FxHashMap<&'a str, Vec<usize>>,
}

impl<'a> JsResolver<'a> {
    fn new(t: &'a Tables<'a>) -> Self {
        let mut stem_files: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
        for (i, f) in t.files.iter().enumerate() {
            if matches!(f.1, Lang::Ts | Lang::Tsx | Lang::Js) {
                stem_files.entry(strip_js_ext(&f.0)).or_default().push(i);
            }
        }
        Self { t, stem_files }
    }

    fn module_files(&self, from: usize, module: &str) -> Vec<usize> {
        let t = self.t;
        let base = if module.starts_with('.') {
            relative(&t.files[from].0, module)
        } else {
            resolve_js_alias(t.tsconfigs, &t.files[from].0, module, t.js_stems)
        };
        let Some(base) = base else {
            return Vec::new();
        };
        // The project root (`base == ""`) is only its `index`, never `/index`.
        let index = if base.is_empty() {
            "index".to_string()
        } else {
            format!("{base}/index")
        };
        [base.as_str(), index.as_str()]
            .iter()
            .flat_map(|s| self.stem_files.get(s).into_iter().flatten().copied())
            .collect()
    }

    /// The definitions the name `name` imported from `module` reaches: the module's own, or, when it has none (a barrel
    /// `index.ts`) and `follow` is set, those its `export ... from` statements hand on, through renames and `export *`, at
    /// most `MAX_REEXPORT_HOPS` hops away. A named re-export hides a star one, as in the language. The caller links only a
    /// single definition, so two barrels that hand on different ones, a cycle or a dead end abstain (#404).
    pub(super) fn exported(&self, from: usize, module: &str, name: &str, follow: bool) -> SmallIdx {
        let t = self.t;
        let mut found: SmallIdx = SmallIdx::new();
        let mut seen: FxHashSet<(usize, String)> = FxHashSet::default();
        let mut work: Vec<(usize, String, u8)> = self
            .module_files(from, module)
            .into_iter()
            .map(|f| (f, name.to_string(), 0))
            .collect();
        while let Some((f, n, hops)) = work.pop() {
            if !seen.insert((f, n.clone())) {
                continue;
            }
            let before = found.len();
            found.extend(
                t.by_name
                    .get(n.as_str())
                    .into_iter()
                    .flatten()
                    .copied()
                    // Past the first module, a method of a class is no export.
                    .filter(|&d| t.defs[d].file == f && (hops == 0 || t.defs[d].owner.is_none())),
            );
            if found.len() > before || !follow || hops >= MAX_REEXPORT_HOPS {
                continue;
            }
            let mut next: Vec<(&str, String)> = Vec::new();
            for r in &t.reexports[f] {
                for (exported, original) in r.names.iter().flatten() {
                    if *exported == n {
                        next.push((r.module.as_str(), original.clone()));
                    }
                }
            }
            if next.is_empty() {
                next.extend(
                    t.reexports[f]
                        .iter()
                        .filter(|r| r.names.is_none())
                        .map(|r| (r.module.as_str(), n.clone())),
                );
            }
            for (module, name) in next {
                for g in self.module_files(f, module) {
                    work.push((g, name.clone(), hops + 1));
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The one class or interface a TypeScript/JavaScript type name denotes in `file`: through its import (followed
    /// across barrels), else the only type of that name in `file`, else the only one in the project.
    pub(super) fn cls(&self, ty: &str, file: usize) -> Option<usize> {
        let mut visited = FxHashSet::default();
        self.cls_bounded(ty, file, &mut visited)
    }

    fn cls_bounded(
        &self,
        ty: &str,
        file: usize,
        visited: &mut FxHashSet<(String, usize)>,
    ) -> Option<usize> {
        if visited.len() >= 64 || !visited.insert((ty.to_string(), file)) {
            return None;
        }
        let t = self.t;
        if !matches!(t.files[file].1, Lang::Ts | Lang::Tsx | Lang::Js) {
            return None;
        }
        let name = t.type_name(ty, file)?;
        if let Some(module) = t.imports[file].get(&name) {
            if !t.local(module, file) {
                return None;
            }
            let exported = self.exported(file, module, &name, true);
            let found: SmallIdx = exported
                .iter()
                .copied()
                .filter(|&d| t.defs[d].kind == "type")
                .collect();
            if let [d] = found[..] {
                return Some(d);
            }
            if let [d] = exported[..]
                && t.defs[d].kind == "value"
                && let Some(ret) = t.defs[d].ret.as_deref()
            {
                return self.cls_bounded(ret, t.defs[d].file, visited);
            }
            return None;
        }
        let types = t.by_name.get(name.as_str())?;
        if let [d] = types
            .iter()
            .copied()
            .filter(|&d| t.defs[d].kind == "type" && t.defs[d].file == file)
            .collect::<SmallIdx>()[..]
        {
            return Some(d);
        }
        match types
            .iter()
            .copied()
            .filter(|&d| t.defs[d].kind == "type")
            .collect::<SmallIdx>()[..]
        {
            [d] => Some(d),
            _ => None,
        }
    }
}

/// Every resolver over one set of tables, and the lookups that need more than one language: which type or class a name
/// denotes, and which method a type, class or its ancestors define.
pub(super) struct Resolver<'a> {
    pub t: &'a Tables<'a>,
    pub rust: RustResolver<'a>,
    pub py: PyResolver<'a>,
    pub js: JsResolver<'a>,
}

impl<'a> Resolver<'a> {
    pub(super) fn new(t: &'a Tables<'a>, rust_links: &[(usize, String, String)]) -> Self {
        Self {
            t,
            rust: RustResolver::new(t, rust_links),
            py: PyResolver::new(t),
            js: JsResolver::new(t),
        }
    }

    fn plain_owner(&self, ty: &str, file: usize) -> Option<String> {
        let t = self.t;
        if t.files[file].1 == Lang::Rust {
            return self
                .rust
                .rtype(ty, file, true)
                .map(|d| t.defs[d].name.clone());
        }
        // Imported type identity is not established by this table, except a TypeScript or Python class imported from
        // the project's own module: its name is checked unique below.
        let owner = t.type_name(ty, file)?;
        if t.imports[file]
            .get(&owner)
            .is_some_and(|m| !t.local(m, file))
        {
            return None;
        }
        // Equal short names in different modules are distinct types. Never combine their method tables.
        let types = t.by_name.get(owner.as_str())?;
        if types.iter().filter(|&&d| t.defs[d].kind == "type").count() != 1 {
            return None;
        }
        Some(owner)
    }

    /// Python: the class by identity, else the only class of that name in the project (what every table did before).
    fn py_class_of(&self, ty: &str, file: usize) -> Option<usize> {
        self.py.cls(ty, file).or_else(|| {
            let name = self.plain_owner(ty, file)?;
            match self
                .t
                .by_name
                .get(name.as_str())?
                .iter()
                .copied()
                .filter(|&d| self.t.defs[d].kind == "type")
                .collect::<Vec<_>>()[..]
            {
                [d] => Some(d),
                _ => None,
            }
        })
    }

    pub(super) fn owner(&self, ty: &str, file: usize) -> Option<String> {
        if self.t.files[file].1 == Lang::Python {
            return self
                .py_class_of(ty, file)
                .map(|d| self.t.defs[d].name.clone())
                .or_else(|| {
                    self.t
                        .by_name
                        .get(ty)?
                        .iter()
                        .any(|&d| self.t.defs[d].file == file && self.t.defs[d].class)
                        .then(|| ty.to_string())
                });
        }
        if matches!(self.t.files[file].1, Lang::Ts | Lang::Tsx | Lang::Js) {
            return self.js.cls(ty, file).map(|d| self.t.defs[d].name.clone());
        }
        self.plain_owner(ty, file)
    }

    /// Exact class `(file, name)` for field lookup: prefers a type declared directly in `file` (so `this`/`self` in
    /// `hono-base.ts` stays distinct from `hono.ts`), else falls back to a project-unique type.
    fn class_home(&self, ty: &str, file: usize) -> Option<(usize, String)> {
        let t = self.t;
        if let Some(d) = self.py_class_of(ty, file) {
            return Some((t.defs[d].file, t.defs[d].name.clone()));
        }
        if let Some(d) = self.js.cls(ty, file) {
            return Some((t.defs[d].file, t.defs[d].name.clone()));
        }
        let rust = t.files[file].1 == Lang::Rust;
        let name = t.type_name(ty, file)?;
        if rust && t.imports[file].contains_key(&name) {
            return self
                .rust
                .rtype(ty, file, true)
                .map(|d| (t.defs[d].file, name));
        }
        if t.imports[file]
            .get(&name)
            .is_some_and(|m| !t.local(m, file))
        {
            return None;
        }
        let types = t.by_name.get(name.as_str())?;
        if !t.imports[file].contains_key(&name)
            && types
                .iter()
                .any(|&d| t.defs[d].kind == "type" && t.defs[d].file == file)
        {
            return Some((file, name));
        }
        match types
            .iter()
            .filter(|&&d| t.defs[d].kind == "type")
            .collect::<Vec<_>>()[..]
        {
            [d] => Some((t.defs[*d].file, name)),
            _ => None,
        }
    }

    /// The method `name` of a Python class definition, or else of the nearest bases that define it: one of them, or none.
    pub(super) fn py_method(&self, cls: usize, name: &str, args: Option<usize>) -> Option<usize> {
        let t = self.t;
        super::bfs_bounded(
            cls,
            |level| {
                let found: Vec<usize> = level
                    .iter()
                    .filter_map(|c| self.py.methods.get(&(*c, name)))
                    .flatten()
                    .copied()
                    .collect();
                if !found.is_empty() {
                    return std::ops::ControlFlow::Break(t.pick(&narrow(t.defs, &found, args)));
                }
                // A field of that name hides the base's method: unknown, not the base's.
                if level.iter().any(|&c| {
                    t.field_names.contains(&(
                        t.defs[c].file,
                        t.defs[c].name.clone(),
                        name.to_string(),
                    ))
                }) {
                    return std::ops::ControlFlow::Break(None);
                }
                std::ops::ControlFlow::Continue(())
            },
            |&c, next| {
                for s in t
                    .supers
                    .get(&(t.defs[c].file, t.defs[c].name.clone()))
                    .into_iter()
                    .flatten()
                {
                    if let Some(b) = self.py_class_of(s, t.defs[c].file) {
                        next.push(b);
                    }
                }
            },
        )
        .flatten()
    }

    /// The method of that type, or else of the nearest ancestors that define the name: one of them, or none.
    pub(super) fn method(
        &self,
        ty: &str,
        name: &str,
        file: usize,
        args: Option<usize>,
    ) -> Option<usize> {
        let t = self.t;
        if t.files[file].1 == Lang::Rust {
            return self
                .rust
                .method(self.rust.rtype(ty, file, true)?, name, args);
        }
        if t.files[file].1 == Lang::Python {
            if let Some(cls) = self.py_class_of(ty, file) {
                return self.py_method(cls, name, args);
            }
            if let Some(cands) = t.by_name.get(ty) {
                let hits: SmallIdx = cands
                    .iter()
                    .copied()
                    .filter(|&d| t.defs[d].file == file && t.defs[d].class)
                    .filter_map(|cls| self.py_method(cls, name, args))
                    .collect();
                return t.pick(&hits);
            }
            return None;
        }
        if matches!(t.files[file].1, Lang::Ts | Lang::Tsx | Lang::Js) {
            if ty.contains('|') {
                let hits: Vec<usize> = ty
                    .split('|')
                    .map(str::trim)
                    .filter(|p| {
                        !p.is_empty()
                            && !matches!(
                                *p,
                                "null" | "undefined" | "void" | "never" | "any" | "unknown"
                            )
                    })
                    .filter_map(|p| {
                        self.js
                            .cls(p, file)
                            .and_then(|c| self.js_method(c, name, args))
                    })
                    .collect();
                if let Some(one) = t.pick(&hits) {
                    return Some(one);
                }
                // If an abstract class and its interface both define `name`, prefer the concrete/abstract class.
                let classes: Vec<usize> = hits
                    .iter()
                    .copied()
                    .filter(|&m| {
                        t.defs[m]
                            .owner
                            .as_deref()
                            .and_then(|o| self.js.cls(o, t.defs[m].file))
                            .is_some_and(|c| !t.defs[c].signature.starts_with("interface "))
                    })
                    .collect();
                if let Some(one) = t.pick(&classes) {
                    return Some(one);
                }
                return None;
            }
            return self.js_method(self.js.cls(ty, file)?, name, args);
        }
        let seed = self.owner(ty, file)?;
        super::bfs_bounded(
            seed,
            |level| {
                let defined: Vec<&Vec<usize>> = level
                    .iter()
                    .filter_map(|o| t.methods.get(&(o.as_str(), name)))
                    .collect();
                if !defined.is_empty() {
                    let found: Vec<usize> = defined
                        .iter()
                        .flat_map(|v| narrow(t.defs, v, args))
                        .collect();
                    return std::ops::ControlFlow::Break(t.pick(&found));
                }
                // A field of that name (`match = match` in a class) hides the base's method: unknown, not the base's.
                if level.iter().any(|o| {
                    t.home(o)
                        .is_some_and(|f| t.field_names.contains(&(f, o.clone(), name.to_string())))
                }) {
                    return std::ops::ControlFlow::Break(None);
                }
                std::ops::ControlFlow::Continue(())
            },
            |o, next| {
                let at = t.home(o);
                for s in at
                    .and_then(|f| t.supers.get(&(f, o.clone())))
                    .into_iter()
                    .flatten()
                {
                    if let Some(owner) = at.and_then(|f| self.owner(s, f)) {
                        next.push(owner);
                    }
                }
            },
        )
        .flatten()
    }

    /// The method `name` of a TypeScript/JavaScript class or interface definition, or else of the nearest ancestors that
    /// define it: one of them, or none.
    pub(super) fn js_method(&self, cls: usize, name: &str, args: Option<usize>) -> Option<usize> {
        self.js_method_filtered(cls, name, args, false)
    }

    pub(super) fn js_method_filtered(
        &self,
        cls: usize,
        name: &str,
        args: Option<usize>,
        static_only: bool,
    ) -> Option<usize> {
        let t = self.t;
        super::bfs_bounded(
            cls,
            |level| {
                let found: Vec<usize> = level
                    .iter()
                    .filter_map(|&c| {
                        let def = &t.defs[c];
                        t.methods.get(&(def.name.as_str(), name)).map(|v| {
                            v.iter().copied().filter(move |&d| {
                                t.defs[d].file == def.file
                                    && (!static_only
                                        || t.defs[d]
                                            .signature
                                            .split_whitespace()
                                            .any(|w| w == "static"))
                            })
                        })
                    })
                    .flatten()
                    .collect();
                if !found.is_empty() {
                    return std::ops::ControlFlow::Break(t.pick(&narrow(t.defs, &found, args)));
                }
                if level.iter().any(|&c| {
                    t.field_names.contains(&(
                        t.defs[c].file,
                        t.defs[c].name.clone(),
                        name.to_string(),
                    ))
                }) {
                    return std::ops::ControlFlow::Break(None);
                }
                std::ops::ControlFlow::Continue(())
            },
            |&c, next| {
                for s in t
                    .supers
                    .get(&(t.defs[c].file, t.defs[c].name.clone()))
                    .into_iter()
                    .flatten()
                {
                    if let Some(b) = self.js.cls(s, t.defs[c].file) {
                        next.push(b);
                    }
                }
            },
        )
        .flatten()
    }

    /// The type a receiver (`b` followed through `steps`) has in `file`, with the file its name is read in.
    pub(super) fn type_of(&self, b: &Base, steps: &[Step], file: usize) -> Option<(String, usize)> {
        let (base_storage, resolved_file) = match b {
            Base::Static(tag, key) if tag == "__vty__" => {
                let (ty, vfile) = self.rust.variant_field_type(key, file)?;
                (Some(Base::Type(ty)), vfile)
            }
            _ => (None, file),
        };
        let b = base_storage.as_ref().unwrap_or(b);
        let file = resolved_file;
        let t = self.t;
        let local = |m: &str, f: usize| t.local(m, f);
        let type_name = |ty: &str, f: usize| t.type_name(ty, f);
        let owner = |ty: &str, f: usize| self.owner(ty, f);
        let class_home = |ty: &str, f: usize| self.class_home(ty, f);
        let method =
            |ty: &str, name: &str, f: usize, args: Option<usize>| self.method(ty, name, f, args);
        let env = TypeEnv {
            defs: t.defs,
            imports: t.imports,
            local: &local,
            by_name: &t.by_name,
            raw_fields: t.raw_fields,
            supers: t.supers,
            type_name: &type_name,
            owner: &owner,
            class_home: &class_home,
            method: &method,
        };
        if let Some(hit) = resolve_type(&env, b, steps, file, 0) {
            return Some(hit);
        }
        if t.files[file].1 == Lang::Python
            && let Base::Type(name) = b
        {
            if let [Step::Field(f), rest @ ..] = steps {
                let mods = self.py.qualifier_modules(file, name);
                if !mods.is_empty() {
                    let targets = self.py.defs_named_with_values(&mods, f);
                    if let [d] = targets[..]
                        && t.defs[d].kind == "value"
                        && let Some(ret) = t.defs[d].ret.as_deref()
                    {
                        return resolve_type(
                            &env,
                            &Base::Type(ret.to_string()),
                            rest,
                            t.defs[d].file,
                            0,
                        );
                    }
                }
            }
            if let Some(module) = t.imports[file].get(name.as_str())
                && t.local(module, file)
            {
                let targets = self
                    .py
                    .defs_named_with_values(&self.py.module_files(file, module), name);
                if let [d] = targets[..]
                    && t.defs[d].kind == "value"
                    && let Some(ret) = t.defs[d].ret.as_deref()
                {
                    return resolve_type(
                        &env,
                        &Base::Type(ret.to_string()),
                        steps,
                        t.defs[d].file,
                        0,
                    );
                }
            }
        }
        if t.files[file].1 == Lang::Python
            && let Base::Call(call_name) = b
            && let Some((q, "get")) = call_name.rsplit_once('.')
            && let Some(module) = t.imports[file].get(q)
            && t.local(module, file)
        {
            let targets = self
                .py
                .defs_named_with_values(&self.py.module_files(file, module), q);
            if let [d] = targets[..]
                && t.defs[d].kind == "value"
                && let Some(ret) = t.defs[d].ret.as_deref().and_then(unwrap_ty)
            {
                return resolve_type(&env, &Base::Type(ret), steps, t.defs[d].file, 0);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_resolver_cls_breaks_value_export_cycles() {
        let mut a_def = Def::new(
            "X".into(),
            "value",
            [0, 0, 0, 1],
            [0, 0, 0, 1],
            "export const X = new X();".into(),
        );
        a_def.ret = Some("X".into());
        let mut imports = FxHashMap::default();
        imports.insert("X".into(), "./a".into());

        let loaded = Loaded {
            files: vec![("src/a.ts".into(), Lang::Ts, Vec::new())],
            crates: FxHashMap::default(),
            tsconfigs: TsConfigMap::default(),
            js_stems: FxHashSet::default(),
            seen: Vec::new(),
            truncated: None,
        };
        let extracted = Extracted {
            cpp: FxHashMap::default(),
            defs: vec![a_def],
            calls: Vec::new(),
            imports: vec![imports],
            top_imports: vec![FxHashSet::default()],
            conflicting: vec![FxHashSet::default()],
            reexports: vec![vec![ReExport {
                module: "./a".into(),
                names: None,
            }]],
            namespaces: vec![FxHashSet::default()],
            py_imports: vec![Vec::new()],
            py_all: vec![PyAll::Absent],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        let tables = Tables::new(&loaded, &extracted);
        let resolver = JsResolver::new(&tables);
        assert_eq!(resolver.cls("X", 0), None);
    }

    #[test]
    fn rust_resolver_rtype_follows_use_alias_module_prefix() {
        let mut bar_foo = Def::new(
            "Bar".into(),
            "type",
            [0, 0, 0, 1],
            [0, 0, 0, 1],
            "pub struct Bar;".into(),
        );
        bar_foo.file = 1;
        let mut bar_other = Def::new(
            "Bar".into(),
            "type",
            [0, 0, 0, 1],
            [0, 0, 0, 1],
            "pub struct Bar;".into(),
        );
        bar_other.file = 2;

        let mut crates = FxHashMap::default();
        crates.insert("app".into(), "app/".into());
        let loaded = Loaded {
            files: vec![
                ("app/src/main.rs".into(), Lang::Rust, Vec::new()),
                ("app/src/foo.rs".into(), Lang::Rust, Vec::new()),
                ("app/src/other.rs".into(), Lang::Rust, Vec::new()),
            ],
            crates,
            tsconfigs: TsConfigMap::default(),
            js_stems: FxHashSet::default(),
            seen: Vec::new(),
            truncated: None,
        };
        let rust_links = vec![(0, "\0alias\0f".into(), "crate::foo".into())];
        let extracted = Extracted {
            cpp: FxHashMap::default(),
            defs: vec![bar_foo, bar_other],
            calls: Vec::new(),
            imports: vec![
                FxHashMap::default(),
                FxHashMap::default(),
                FxHashMap::default(),
            ],
            top_imports: vec![
                FxHashSet::default(),
                FxHashSet::default(),
                FxHashSet::default(),
            ],
            conflicting: vec![
                FxHashSet::default(),
                FxHashSet::default(),
                FxHashSet::default(),
            ],
            reexports: vec![Vec::new(), Vec::new(), Vec::new()],
            namespaces: vec![
                FxHashSet::default(),
                FxHashSet::default(),
                FxHashSet::default(),
            ],
            py_imports: vec![Vec::new(), Vec::new(), Vec::new()],
            py_all: vec![PyAll::Absent, PyAll::Absent, PyAll::Absent],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links,
            cobol_field_refs: Vec::new(),
        };
        let tables = Tables::new(&loaded, &extracted);
        let resolver = RustResolver::new(&tables, &extracted.rust_links);
        assert_eq!(resolver.rtype("f::Bar", 0, false), Some(0));
    }
}
