use super::{Facts, Macro, last_segment, strip_const};
use crate::ts::resolve::Tables;
use crate::ts::{Base, Call, Def, FieldSpec, Lang, Link, Step, bfs_bounded};
use rustc_hash::{FxHashMap, FxHashSet};

/// The project's classes by their path through the classes they are nested in (`SkipList::Iterator`; namespaces are not part
/// of it), and how a written name finds one.
struct Classes {
    keys: FxHashMap<String, Vec<usize>>,
    by_last: FxHashMap<String, Vec<String>>,
}

impl Classes {
    fn new(defs: &[Def], files: &[(String, Lang, Vec<u8>)]) -> Self {
        let mut keys: FxHashMap<String, Vec<usize>> = FxHashMap::default();
        for (i, d) in defs.iter().enumerate() {
            if d.kind == "type" && files[d.file].1 == Lang::Cpp {
                let k = match &d.owner {
                    Some(o) => format!("{o}::{}", d.name),
                    None => d.name.clone(),
                };
                keys.entry(k).or_default().push(i);
            }
        }
        let mut by_last: FxHashMap<String, Vec<String>> = FxHashMap::default();
        for k in keys.keys() {
            by_last
                .entry(last_segment(k).to_string())
                .or_default()
                .push(k.clone());
        }
        Classes { keys, by_last }
    }

    /// The class `path` names as written inside `scope` (a class key, or empty): the one nested in the classes around the
    /// call, innermost first, else a top-level one, else the longest tail of the path (a namespace we do not track) that is
    /// one, else the only class of that last name.
    fn resolve(&self, path: &str, scope: &str) -> Option<&str> {
        let path = path.trim_start_matches("::");
        if path == "std" || path.starts_with("std::") {
            return None;
        }
        let mut s = scope;
        loop {
            let cand = if s.is_empty() {
                path.to_string()
            } else {
                format!("{s}::{path}")
            };
            if let Some((k, _)) = self.keys.get_key_value(&cand) {
                return Some(k);
            }
            if s.is_empty() {
                break;
            }
            s = s.rsplit_once("::").map_or("", |x| x.0);
        }
        let segs: Vec<&str> = path.split("::").collect();
        for k in 1..segs.len() {
            if let Some((key, _)) = self.keys.get_key_value(&segs[k..].join("::")) {
                return Some(key);
            }
        }
        match self.by_last.get(*segs.last()?)?[..] {
            [ref one] => self.keys.get_key_value(one).map(|(k, _)| k.as_str()),
            _ => None,
        }
    }
}

/// Gives each method and field the key of its class (an out-of-line `ns::A::f` is written with its namespaces; one whose
/// qualifier names no class of the project is a function in a namespace), then removes the declarations the project
/// defines elsewhere: the definition is the symbol, the declaration only a reference to it.
pub(in crate::ts) fn finish(defs: &mut Vec<Def>, files: &[(String, Lang, Vec<u8>)]) {
    let classes = Classes::new(defs, files);
    let owners: Vec<Option<Option<String>>> = defs
        .iter()
        .map(|d| {
            (files[d.file].1 == Lang::Cpp && matches!(d.kind, "function" | "value")).then(|| {
                d.owner
                    .as_deref()
                    .and_then(|o| classes.resolve(o, ""))
                    .map(String::from)
            })
        })
        .collect();
    for (d, o) in defs.iter_mut().zip(owners) {
        if let Some(o) = o {
            if o.is_none()
                && let Some(scope) = &d.owner
            {
                if !d.ns.is_empty() {
                    d.ns.push_str("::");
                }
                d.ns.push_str(scope);
            }
            d.owner = o;
        }
    }
    let is_cpp = |d: &Def| files[d.file].1 == Lang::Cpp;
    let mut bodies: FxHashMap<(&str, Option<&str>, &str), Vec<&str>> = FxHashMap::default();
    for d in defs
        .iter()
        .filter(|d| is_cpp(d) && d.kind == "function" && !d.decl)
    {
        bodies
            .entry((d.ns.as_str(), d.owner.as_deref(), d.name.as_str()))
            .or_default()
            .push(d.overload.as_str());
    }
    let drop: Vec<bool> = defs
        .iter()
        .map(|d| {
            is_cpp(d)
                && d.decl
                && d.kind == "function"
                && bodies
                    .get(&(d.ns.as_str(), d.owner.as_deref(), d.name.as_str()))
                    .is_some_and(|v| v.contains(&d.overload.as_str()))
        })
        .collect();
    let mut keep = drop.into_iter().map(|x| !x);
    defs.retain(|_| keep.next().unwrap_or(true));
}

/// What `target` looks things up in: the project's classes, methods, free functions, fields and bases.
pub(in crate::ts) struct Index<'a> {
    macros: FxHashMap<&'a str, Vec<(usize, &'a Macro)>>,
    facts: &'a FxHashMap<usize, Facts>,
    defs: &'a [Def],
    classes: Classes,
    /// Class key -> method name -> definitions (constructors are left out: a class stands for them).
    methods: FxHashMap<String, FxHashMap<&'a str, Vec<usize>>>,
    free: FxHashMap<&'a str, Vec<usize>>,
    by_method: FxHashMap<&'a str, Vec<usize>>,
    /// Class key -> the keys of its base classes.
    bases: FxHashMap<String, Vec<String>>,
    /// (class key, field) -> its declared type as written, `None` when the declarations disagree.
    fields: FxHashMap<(String, String), Option<String>>,
    namespaces: FxHashSet<&'a str>,
    inline_ns: FxHashSet<&'a str>,
    using_ns: Vec<Vec<(String, String)>>,
    using_sym: Vec<FxHashMap<(String, String), Vec<String>>>,
    type_aliases: FxHashMap<String, String>,
    headers: Vec<bool>,
    file_is_test: Vec<bool>,
    field_defs: FxHashMap<(String, &'a str), usize>,
}

fn is_test_path(p: &str) -> bool {
    p.starts_with("test/")
        || p.starts_with("tests/")
        || p.contains("/test/")
        || p.contains("/tests/")
        || p.ends_with("_test.cc")
        || p.ends_with("_test.cpp")
        || p.ends_with("_unittest.cc")
}

fn is_std_qual(q: &str) -> bool {
    let q = q.trim_start_matches("::");
    q == "std" || q.starts_with("std::")
}

impl<'a> Index<'a> {
    pub(in crate::ts) fn new(t: &Tables<'a>) -> Self {
        let (defs, files, fields, supers) = (t.defs, t.files, t.raw_fields, t.supers);
        let mut ix = Index {
            macros: FxHashMap::default(),
            facts: t.cpp,
            defs,
            classes: Classes::new(defs, files),
            methods: FxHashMap::default(),
            free: FxHashMap::default(),
            by_method: FxHashMap::default(),
            bases: FxHashMap::default(),
            fields: FxHashMap::default(),
            namespaces: FxHashSet::default(),
            inline_ns: FxHashSet::default(),
            using_ns: vec![Vec::new(); files.len()],
            using_sym: vec![FxHashMap::default(); files.len()],
            type_aliases: FxHashMap::default(),
            headers: files
                .iter()
                .map(|f| {
                    f.0.rsplit_once('.').is_some_and(|(_, ext)| {
                        matches!(
                            ext,
                            "h" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "inl" | "tpp"
                        )
                    })
                })
                .collect(),
            file_is_test: files.iter().map(|f| is_test_path(&f.0)).collect(),
            field_defs: FxHashMap::default(),
        };
        for (i, d) in defs
            .iter()
            .enumerate()
            .filter(|(_, d)| files[d.file].1 == Lang::Cpp)
        {
            match (d.kind, d.owner.as_deref()) {
                // A constructor is reached as its class (the call `T(..)`, `new T(..)`, `T x(..)`).
                ("function", Some(o)) if d.name == last_segment(o) => {}
                ("function", Some(o)) => {
                    ix.methods
                        .entry(o.to_string())
                        .or_default()
                        .entry(d.name.as_str())
                        .or_default()
                        .push(i);
                    ix.by_method.entry(d.name.as_str()).or_default().push(i);
                }
                ("value", Some(o)) => {
                    ix.field_defs.insert((o.to_string(), d.name.as_str()), i);
                }
                ("function", None) => ix.free.entry(d.name.as_str()).or_default().push(i),
                _ => {}
            }
        }
        for ((f, class), list) in supers {
            if files[*f].1 != Lang::Cpp {
                continue;
            }
            let Some(key) = ix.classes.resolve(class, "").map(String::from) else {
                continue;
            };
            let resolved: Vec<String> = list
                .iter()
                .filter_map(|b| ix.classes.resolve(b, &key).map(String::from))
                .collect();
            ix.bases.entry(key).or_default().extend(resolved);
        }
        // A field's type is known when every declaration of it (one per file that holds the class) agrees.
        let mut seen: FxHashMap<(String, &str), Vec<&str>> = FxHashMap::default();
        for ((f, class, field), specs) in fields {
            if files[*f].1 != Lang::Cpp {
                continue;
            }
            let Some(key) = ix.classes.resolve(class, "") else {
                continue;
            };
            let e = seen.entry((key.to_string(), field.as_str())).or_default();
            for s in specs {
                match s {
                    FieldSpec::Explicit(t) => e.push(t.as_str()),
                    _ => e.push(""),
                }
            }
            if specs.is_empty() {
                e.push("");
            }
        }
        for ((class, field), mut types) in seen {
            types.sort_unstable();
            types.dedup();
            ix.fields.insert(
                (class, field.to_string()),
                match types[..] {
                    [one] if !one.is_empty() => Some(one.to_string()),
                    _ => None,
                },
            );
        }
        for (f, set) in t.namespaces.iter().enumerate() {
            let Some(facts) = t.cpp.get(&f) else { continue };
            for m in &facts.macros {
                ix.macros.entry(&m.name).or_default().push((f, m));
            }
            ix.namespaces.extend(set.iter().map(String::as_str));
            ix.inline_ns
                .extend(facts.inline_ns.iter().map(String::as_str));
            ix.using_ns[f].clone_from(&facts.using_ns);
            for (ns, sym, prefix) in &facts.using_sym {
                ix.using_sym[f]
                    .entry((ns.clone(), sym.clone()))
                    .or_default()
                    .push(prefix.clone());
            }
            for (alias, target) in &facts.aliases {
                ix.type_aliases
                    .entry(alias.clone())
                    .or_insert_with(|| target.clone());
            }
        }
        ix
    }

    /// The class and its bases, nearest first, one level at a time.
    fn levels(&self, ty: &str) -> Vec<Vec<&str>> {
        let Some((first, _)) = self.classes.keys.get_key_value(ty) else {
            return Vec::new();
        };
        let mut out: Vec<Vec<&str>> = Vec::new();
        let _: Option<()> = bfs_bounded(
            first.as_str(),
            |level| {
                out.push(level.to_vec());
                std::ops::ControlFlow::Continue(())
            },
            |t, next| {
                if let Some(bases) = self.bases.get(*t) {
                    next.extend(bases.iter().map(String::as_str));
                }
            },
        );
        out
    }

    /// The definitions of `cands` a call with `args` arguments can reach; of overloads that differ only in `const`, the
    /// ones a receiver of that constness reaches (`konst` is `None` when it is not known).
    fn fit(&self, cands: &[usize], args: Option<usize>, konst: Option<bool>) -> Vec<usize> {
        let mut v: Vec<usize> = match args {
            None => cands.to_vec(),
            Some(n) => cands
                .iter()
                .copied()
                .filter(|&d| {
                    let d = &self.defs[d];
                    match (d.arity, d.min_args) {
                        (Some(most), Some(least)) => (least..=most).contains(&n),
                        _ => true,
                    }
                })
                .collect(),
        };
        if let (Some(k), true) = (konst, v.len() > 1) {
            let same: Vec<usize> = v
                .iter()
                .copied()
                .filter(|&d| self.defs[d].overload.ends_with("const") == k)
                .collect();
            // Without a mutable overload a mutable receiver uses the `const` one.
            if !same.is_empty() {
                v = same;
            }
        }
        v
    }

    /// The methods `name` of class `ty` or of the nearest base that has one, narrowed as `fit` says.
    fn lookup(&self, ty: &str, name: &str, args: Option<usize>, konst: Option<bool>) -> Vec<usize> {
        for level in self.levels(ty) {
            let all: Vec<usize> = level
                .iter()
                .filter_map(|t| self.methods.get(*t)?.get(name))
                .flatten()
                .copied()
                .collect();
            let v = self.fit(&all, args, konst);
            if !v.is_empty() {
                return v;
            }
        }
        Vec::new()
    }

    /// The one method `lookup` finds: overloads of one arity (and constness) abstain.
    fn method(
        &self,
        ty: &str,
        name: &str,
        args: Option<usize>,
        konst: Option<bool>,
    ) -> Option<usize> {
        match self.lookup(ty, name, args, konst)[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    /// Does the class (or a base) have a field or method called `name`: it hides a free function of that name.
    fn has_member(&self, ty: &str, name: &str) -> bool {
        self.levels(ty).iter().flatten().any(|t| {
            self.methods.get(*t).is_some_and(|m| m.contains_key(name))
                || self.field_defs.contains_key(&(t.to_string(), name))
        })
    }

    /// A field's declared type as written, and the class (this one or a base) that declares it.
    fn field_type(&self, ty: &str, field: &str) -> Option<(&str, &str)> {
        for t in self.levels(ty).into_iter().flatten() {
            if let Some(f) = self.fields.get(&(t.to_string(), field.to_string())) {
                return f.as_deref().map(|f| (f, t));
            }
        }
        None
    }

    fn ns_strip_inline(&self, ns: &str) -> String {
        ns.split("::")
            .filter(|s| !s.is_empty() && !self.inline_ns.contains(s))
            .collect::<Vec<_>>()
            .join("::")
    }

    fn ns_matches(&self, def_ns: &str, target_ns: &str) -> bool {
        def_ns == target_ns || self.ns_strip_inline(def_ns) == self.ns_strip_inline(target_ns)
    }

    /// Same-file definitions take precedence, then included headers, then external bodies.
    /// For dependent calls the selected definition identifies the namespace of the overload set.
    fn pick_free(
        &self,
        pool: &[usize],
        c: &Call,
        seen: &FxHashSet<usize>,
        external_only: bool,
    ) -> Option<(usize, &'static str)> {
        let facts = self.facts.get(&c.file)?;
        let mut tiers = [Vec::new(), Vec::new(), Vec::new()];
        for idx in self.fit(pool, c.args, None) {
            let d = &self.defs[idx];
            if facts.nonzero_integer.contains(&c.range) && d.overload.ends_with("*)") {
                continue;
            }
            if d.file == c.file {
                if !external_only {
                    tiers[0].push(idx);
                }
            } else if d.link != Link::Internal {
                if seen.contains(&d.file)
                    && (self.file_is_test[c.file] || !self.file_is_test[d.file])
                {
                    tiers[1].push(idx);
                } else if !self.headers[d.file] && !self.file_is_test[d.file] {
                    tiers[2].push(idx);
                }
            }
        }
        let tier = tiers.iter().find(|t| !t.is_empty())?;
        let first = *tier.first()?;
        if tier.len() > 1
            && (!facts.dependent.contains(&c.range)
                || !tier
                    .iter()
                    .all(|&id| self.ns_matches(&self.defs[id].ns, &self.defs[first].ns)))
        {
            return None;
        }
        Some((
            first,
            if self.defs[first].file == c.file {
                "same_file"
            } else {
                "external"
            },
        ))
    }

    /// The free function visible through the enclosing namespaces, using declarations and includes.
    fn free_fn(&self, c: &Call, seen: &FxHashSet<usize>) -> Option<(usize, &'static str)> {
        let (name, file, call_ns, qualifier) =
            (c.name.as_str(), c.file, c.ns.as_str(), c.qualifier.as_str());
        let all = self.free.get(name)?;
        if !qualifier.is_empty() {
            let q = qualifier.trim_start_matches("::");
            let mut targets: Vec<String> = Vec::new();
            if qualifier == "::" {
                targets.push(String::new());
            } else {
                let mut p = call_ns;
                loop {
                    targets.push(if p.is_empty() {
                        q.to_string()
                    } else {
                        format!("{p}::{q}")
                    });
                    if p.is_empty() {
                        break;
                    }
                    p = p.rsplit_once("::").map_or("", |x| x.0);
                }
            }
            for tns in &targets {
                let pool: Vec<usize> = all
                    .iter()
                    .copied()
                    .filter(|&d| self.ns_matches(&self.defs[d].ns, tns))
                    .collect();
                if !pool.is_empty() {
                    return self.pick_free(&pool, c, seen, false);
                }
            }
            // An outer namespace from a macro (e.g. `LIB_BEGIN_NAMESPACE`) is invisible to the parser: strip unknown
            // leading segments on external definitions only (never matching a same-file helper in another namespace).
            let segs: Vec<&str> = q.split("::").collect();
            for k in 1..=segs.len() {
                if !self.namespaces.contains(segs[k - 1]) {
                    let tail = segs[k..].join("::");
                    let pool: Vec<usize> = all
                        .iter()
                        .copied()
                        .filter(|&d| self.ns_matches(&self.defs[d].ns, &tail))
                        .collect();
                    if !pool.is_empty() {
                        return self.pick_free(&pool, c, seen, true);
                    }
                } else {
                    break;
                }
            }
            return None;
        }
        // Bare call: enclosing namespaces (innermost first), then `using ns::sym`, then `using namespace`, then global.
        let mut tiers: Vec<String> = Vec::new();
        let mut prefix = call_ns.to_string();
        loop {
            if !prefix.is_empty() {
                tiers.push(prefix.clone());
            }
            if let Some(used) = self.using_sym[file].get(&(prefix.clone(), name.to_string())) {
                for u in used {
                    if !tiers.contains(u) {
                        tiers.push(u.clone());
                    }
                }
            }
            for (in_ns, target) in &self.using_ns[file] {
                if in_ns == &prefix && !tiers.contains(target) {
                    tiers.push(target.clone());
                }
            }
            if prefix.is_empty() {
                break;
            }
            prefix = prefix.rsplit_once("::").map_or("", |x| x.0).to_string();
        }
        tiers.push(String::new());
        for tns in &tiers {
            let pool: Vec<usize> = all
                .iter()
                .copied()
                .filter(|&d| self.ns_matches(&self.defs[d].ns, tns))
                .collect();
            if !pool.is_empty() {
                return self.pick_free(&pool, c, seen, false);
            }
        }
        self.pick_free(all, c, seen, false)
    }

    /// Resolve a class name, following `using A = B;` / `typedef B A;` aliases up to 4 hops.
    fn resolve_class(&self, path: &str, scope: &str) -> Option<&str> {
        if let Some(k) = self.classes.resolve(path, scope) {
            return Some(k);
        }
        if is_std_qual(path) {
            return None;
        }
        let mut cur = path.trim_start_matches("::");
        for _ in 0..4 {
            let next = self
                .type_aliases
                .get(cur)
                .or_else(|| self.type_aliases.get(last_segment(cur)))?;
            if let Some(k) = self.classes.resolve(next, scope) {
                return Some(k);
            }
            cur = next.as_str();
        }
        None
    }

    /// What `T(..)`, `new T(..)` and `T x(..)` reach: the class `T`, as a call to a class is in TypeScript. Which of its
    /// constructors runs is not decided. Template specializations in the same file share the class key.
    fn construct(&self, path: &str, scope: &str) -> Option<(usize, &'static str)> {
        let key = self.resolve_class(path, scope)?;
        let defs = self.classes.keys.get(key)?;
        match defs[..] {
            [one] => Some((one, "class")),
            [first, ..]
                if defs
                    .iter()
                    .all(|&d| self.defs[d].file == self.defs[first].file) =>
            {
                Some((first, "class"))
            }
            _ => None,
        }
    }

    /// The class a written type names and whether it is `const`, as the declaration of `owner` reads it.
    /// Follows type aliases (`string_view` -> `basic_string_view`) so member calls resolve on the underlying class.
    fn named(&self, written: &str, owner: &str) -> Option<(&str, bool)> {
        let (plain, konst) = strip_const(written);
        Some((self.resolve_class(plain, owner)?, konst))
    }

    /// The class a receiver spec leads to and whether the receiver is `const`, `None` when a step has no single answer.
    fn follow(&self, spec: &(Base, Vec<Step>), scope: &str) -> Option<(&str, bool)> {
        let mut cur: (&str, bool) = match &spec.0 {
            Base::Type(t) => self.named(t, scope)?,
            Base::Call(f) => self.call_result(None, f, scope)?,
            Base::Static(..) => return None,
        };
        for step in &spec.1 {
            cur = match step {
                Step::Field(f) => {
                    let (written, owner) = self.field_type(cur.0, f)?;
                    self.named(written, owner)?
                }
                Step::Call(m) => self.call_result(Some(cur), m, scope)?,
                Step::Try => return None,
            };
        }
        Some(cur)
    }

    /// What `m` returns when called on a `ty` (a method, else a class named `m` for `T(..)`, else the one free function).
    fn call_result(&self, ty: Option<(&str, bool)>, m: &str, scope: &str) -> Option<(&str, bool)> {
        if let Some((ty, konst)) = ty {
            let found = self.lookup(ty, m, None, Some(konst));
            if !found.is_empty() {
                return self.one_ret(&found);
            }
        }
        if let Some(key) = self.resolve_class(m, scope) {
            return Some((key, false));
        }
        self.one_ret(self.free.get(m)?)
    }

    /// The class all of `found` return.
    fn one_ret(&self, found: &[usize]) -> Option<(&str, bool)> {
        let mut rets: Vec<(&str, &str)> = Vec::new();
        for &d in found {
            let d = &self.defs[d];
            rets.push((d.ret.as_deref()?, d.owner.as_deref().unwrap_or("")));
        }
        rets.sort_unstable();
        rets.dedup();
        match rets[..] {
            [(ret, owner)] => self.named(ret, owner),
            _ => None,
        }
    }

    /// Follow visible macro wrappers, keeping the invocation as the reference site.
    /// Ambiguous redefinitions and cycles cannot choose a target.
    fn macro_assignment(&self, c: &Call, seen: &FxHashSet<usize>) -> Option<usize> {
        if c.member
            || c.decl
            || !c.qualifier.is_empty()
            || !self.macros.contains_key(c.name.as_str())
        {
            return None;
        }
        let mut stack = vec![c.name.as_str()];
        let mut visited = FxHashSet::default();
        let mut target = None;
        while let Some(name) = stack.pop() {
            if !visited.insert(name) {
                continue;
            }
            if visited.len() > 128 {
                return None;
            }
            let Some(defs) = self.macros.get(name) else {
                continue;
            };
            let mut visible = defs
                .iter()
                .filter(|(f, _)| *f == c.file || seen.contains(f));
            let Some((_, m)) = visible.next() else {
                continue;
            };
            if visible.next().is_some() {
                continue;
            }
            if let Some(ty) = &m.assign {
                let owner = self.resolve_class(ty, "")?;
                let d = self.method(owner, "operator=", Some(1), None)?;
                if target.is_some_and(|prev| prev != d) {
                    return None;
                }
                target = Some(d);
            }
            stack.extend(
                m.refs
                    .iter()
                    .map(String::as_str)
                    .filter(|r| self.macros.contains_key(r)),
            );
        }
        target
    }

    /// Dependent lookup sees an overload set before template substitution.
    /// Keep distinct visible signatures in the selected namespace, up to the point of use.
    pub(in crate::ts) fn targets(
        &self,
        c: &Call,
        seen: &FxHashSet<usize>,
    ) -> Vec<(usize, &'static str)> {
        if let Some(d) = self.macro_assignment(c, seen) {
            return vec![(d, "macro_operator")];
        }
        let Some((id, rule)) = self.target(c, seen) else {
            return Vec::new();
        };
        let single = || vec![(id, rule)];
        if !matches!(rule, "same_file" | "external")
            || !self
                .facts
                .get(&c.file)
                .is_some_and(|f| f.dependent.contains(&c.range))
        {
            return single();
        }
        let first = &self.defs[id];
        let mut sigs = FxHashSet::default();
        let mut out = Vec::new();
        for &idx in &self.free[c.name.as_str()] {
            let d = &self.defs[idx];
            if (if d.file == c.file {
                d.range >= c.range
            } else {
                !seen.contains(&d.file) || d.link == Link::Internal
            }) || !self.ns_matches(&d.ns, &first.ns)
                || !self
                    .facts
                    .get(&d.file)
                    .is_some_and(|f| f.templates.contains(&d.range))
                || !sigs.insert(&d.overload)
            {
                continue;
            }
            out.push((idx, "template_overload"));
        }
        if out.len() > 1 { out } else { single() }
    }

    /// The definition a C++ call reaches, with the rule that linked it, or `None` when it is not decided.
    ///
    /// A declaration's own name goes to the definition when one exists. `new T(..)`, `T x(..)` and a base or
    /// field initialiser go to the class `T`. `a.f()` goes to the method `f` of the class `a` is declared as (or of its
    /// nearest base: a virtual call lands on the declaration the type shows), narrowed by argument count and, between
    /// overloads that differ in `const`, by the receiver; overloads of one arity abstain. A bare `f()` goes to the method
    /// of the classes around the call, else the free function in the file, else the one external one.
    fn target(&self, c: &Call, seen: &FxHashSet<usize>) -> Option<(usize, &'static str)> {
        if !c.decl && is_std_qual(&c.qualifier) {
            return None;
        }
        let args = c.args;
        let within: Vec<&str> = c
            .within
            .iter()
            .filter_map(|w| self.classes.resolve(w, ""))
            .collect();
        let scope = within.first().copied().unwrap_or("");
        let written = if c.qualifier.is_empty() || c.qualifier == "::" || c.decl {
            c.name.clone()
        } else {
            format!("{}::{}", c.qualifier, c.name)
        };
        if c.decl {
            let own = within.first().copied();
            if own.is_some_and(|o| last_segment(o) == c.name) {
                return self.construct(&c.name, scope);
            }
            let cands: Vec<usize> = match own {
                Some(o) => self.methods.get(o)?.get(c.name.as_str())?.clone(),
                None => self.free.get(c.name.as_str())?.clone(),
            };
            // Never link a declaration to itself (self-loops are false positives); link only to an out-of-line definition.
            let same: Vec<usize> = cands
                .iter()
                .copied()
                .filter(|&d| {
                    !self.defs[d].decl
                        && self.defs[d].overload == c.qualifier
                        && (own.is_some() || self.ns_matches(&self.defs[d].ns, &c.ns))
                })
                .collect();
            return match same[..] {
                [one] => Some((one, "declaration")),
                _ => None,
            };
        }
        if c.is_new {
            // A base class or a field's class in a constructor's initialiser list.
            if c.module_alias.as_deref() == Some("init") {
                if let Some(own) = within.first()
                    && let Some(&f) = self.field_defs.get(&(own.to_string(), c.name.as_str()))
                {
                    return Some((f, "field_init"));
                }
                if let Some(own) = within.first()
                    && let Some((t, owner)) = self.field_type(own, &c.name)
                {
                    return self.construct(strip_const(t).0, owner);
                }
            }
            return self.construct(&written, scope);
        }
        if c.member {
            if let Some(spec) = &c.recv
                && let Some((t, konst)) = self.follow(spec, scope)
            {
                return self
                    .method(t, &c.name, args, Some(konst))
                    .map(|d| (d, "receiver_type"));
            }
            // A receiver nothing declares (or whose type cannot be traced): the one method of that name in the project.
            return self
                .unique_method(&c.name, args)
                .map(|d| (d, "unique_method"));
        }
        if !c.qualifier.is_empty() {
            if let Some(key) = self.resolve_class(&c.qualifier, scope) {
                return self
                    .method(key, &c.name, args, None)
                    .map(|d| (d, "class_path"));
            }
            return self.free_fn(c, seen);
        }
        // Bare: a method of the classes around the call (innermost first), else a free function, else a class.
        let konst = c.recv.as_ref().and_then(|(b, _)| match b {
            Base::Type(t) => Some(strip_const(t).1),
            _ => None,
        });
        for cl in &within {
            if let Some(d) = self.method(cl, &c.name, args, konst) {
                return Some((d, "this_method"));
            }
            if let Some(&f) = self.field_defs.get(&(cl.to_string(), c.name.as_str())) {
                return Some((f, "this_method"));
            }
            if self.has_member(cl, &c.name) {
                return None;
            }
        }
        if let Some(hit) = self.free_fn(c, seen) {
            return Some(hit);
        }
        if self.free.contains_key(c.name.as_str()) {
            return None;
        }
        self.construct(&c.name, scope)
    }

    /// The method of that name when the project has exactly one (all of its overloads agree on one definition).
    fn unique_method(&self, name: &str, args: Option<usize>) -> Option<usize> {
        let all = self.by_method.get(name)?;
        match self.fit(all, args, None)[..] {
            [one] => Some(one),
            _ => None,
        }
    }
}
