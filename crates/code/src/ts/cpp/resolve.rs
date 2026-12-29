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
                let rel = match &d.owner {
                    Some(o) => format!("{o}::{}", d.name),
                    None => d.name.clone(),
                };
                let k = if d.ns.is_empty() {
                    rel
                } else {
                    format!("{}::{rel}", d.ns)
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
        let global = path.starts_with("::");
        let path = path.trim_start_matches("::");
        if path == "std" || path.starts_with("std::") {
            return None;
        }
        if global {
            return self.keys.get_key_value(path).map(|(k, _)| k.as_str());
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
        if path.contains("::") {
            return None;
        }
        match self.by_last.get(path)?[..] {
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
                    .and_then(|o| classes.resolve(o, &d.ns))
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
    let mut decl_min: FxHashMap<(String, Option<String>, String, String), usize> =
        FxHashMap::default();
    for d in defs.iter().filter(|d| is_cpp(d) && d.kind == "function") {
        if !d.decl {
            bodies
                .entry((d.ns.as_str(), d.owner.as_deref(), d.name.as_str()))
                .or_default()
                .push(d.overload.as_str());
        } else if let Some(min) = d.min_args {
            let key = (
                d.ns.clone(),
                d.owner.clone(),
                d.name.clone(),
                d.overload.clone(),
            );
            decl_min
                .entry(key)
                .and_modify(|m| *m = (*m).min(min))
                .or_insert(min);
        }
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
    for d in defs
        .iter_mut()
        .filter(|d| is_cpp(d) && !d.decl && d.kind == "function")
    {
        let key = (
            d.ns.clone(),
            d.owner.clone(),
            d.name.clone(),
            d.overload.clone(),
        );
        if let Some(&min) = decl_min.get(&key) {
            d.min_args = Some(d.min_args.map_or(min, |m| m.min(min)));
        }
    }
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
    file_paths: Vec<&'a str>,
    field_defs: FxHashMap<(String, &'a str), usize>,
    raw_fields: FxHashMap<(String, String), String>,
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
                            ext.to_ascii_lowercase().as_str(),
                            "h" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "inl" | "tpp"
                        )
                    })
                })
                .collect(),
            file_is_test: files.iter().map(|f| is_test_path(&f.0)).collect(),
            file_paths: files.iter().map(|f| f.0.as_str()).collect(),
            field_defs: FxHashMap::default(),
            raw_fields: FxHashMap::default(),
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
            for ((class, field), ty) in &facts.raw_fields {
                if let Some(key) = ix.classes.resolve(class, "") {
                    ix.raw_fields
                        .entry((key.to_string(), field.clone()))
                        .or_insert_with(|| ty.clone());
                }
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
                        (None, Some(least)) => n >= least,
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

    /// The one method `lookup` finds: disambiguates overloads by argument types or platform duplicates when possible.
    fn method(
        &self,
        ty: &str,
        name: &str,
        args: Option<usize>,
        konst: Option<bool>,
        call: Option<(&Call, &str)>,
    ) -> Option<usize> {
        let v = self.lookup(ty, name, args, konst);
        match v[..] {
            [one] => Some(one),
            [_, ..] => {
                if let Some((c, scope)) = call
                    && let Some(one) = self.disambiguate_by_args(&v, c, scope)
                {
                    return Some(one);
                }
                self.pick_platform_dup(&v)
            }
            [] => None,
        }
    }

    fn resolve_arg_ty(&self, raw: &str, scope: &str) -> Option<String> {
        if let Some(mname) = raw.strip_prefix("@mcall:") {
            let cands = self.by_method.get(mname)?;
            let mut rets: Vec<String> = cands
                .iter()
                .filter_map(|&d| {
                    self.defs[d]
                        .ret
                        .as_deref()
                        .map(|r| r.chars().filter(|c| !c.is_whitespace()).collect())
                })
                .collect();
            rets.sort_unstable();
            rets.dedup();
            return match rets[..] {
                [ref one] => Some(one.clone()),
                _ => None,
            };
        }
        if let Some(fname) = raw.strip_prefix("@field:") {
            for lvl in self.levels(scope).into_iter().flatten() {
                if let Some(t) = self.raw_fields.get(&(lvl.to_string(), fname.to_string())) {
                    return Some(t.clone());
                }
            }
            return None;
        }
        if let Some(fname) = raw.strip_prefix("@addr:") {
            for lvl in self.levels(scope).into_iter().flatten() {
                if let Some(t) = self.raw_fields.get(&(lvl.to_string(), fname.to_string())) {
                    return Some(format!("{t}*"));
                }
            }
            return None;
        }
        if let Some(t) = raw
            .strip_prefix("@lval:")
            .or_else(|| raw.strip_prefix("@rval:"))
        {
            return Some(t.to_string());
        }
        Some(raw.to_string())
    }

    fn norm_ty(t: &str) -> &str {
        let t = t.trim_end_matches("const");
        match t {
            "unsignedint" => "unsigned",
            _ => t,
        }
    }

    fn is_const_ty(t: &str) -> bool {
        if t.contains('*') {
            t.ends_with("const")
        } else {
            t.starts_with("const") || t.ends_with("const")
        }
    }

    fn strip_array_suffix(t: &str) -> Option<&str> {
        let open = t.rfind('[')?;
        let prefix = &t[..open];
        (t.ends_with(']') && !t[open + 1..t.len() - 1].contains('[') && !prefix.ends_with(')'))
            .then_some(prefix)
    }

    fn score_arg_param(arg: &str, param: &str, lvalue: Option<bool>) -> i32 {
        let a_raw = Self::norm_ty(arg);
        let a_decayed: String;
        let (a, eff_lvalue) = if let Some(elem) = Self::strip_array_suffix(a_raw) {
            a_decayed = format!("{elem}*");
            // Array-to-pointer decay yields a prvalue pointer.
            (a_decayed.as_str(), Some(false))
        } else {
            (a_raw, lvalue)
        };
        let p_raw = Self::norm_ty(param);
        let p_decayed: String;
        let p = if let Some(elem) = Self::strip_array_suffix(p_raw) {
            p_decayed = format!("{elem}*");
            // Array parameter adjusts to pointer parameter (sized or unsized).
            p_decayed.as_str()
        } else {
            p_raw
        };
        let p_no_ref = p
            .strip_suffix("&&")
            .or_else(|| p.strip_suffix('&'))
            .unwrap_or(p);
        let a_no_ref = a
            .strip_suffix("&&")
            .or_else(|| a.strip_suffix('&'))
            .unwrap_or(a);
        let is_rvalue_ref = p.ends_with("&&");
        let is_lvalue_ref = !is_rvalue_ref && p.ends_with('&');
        let is_const_ref = is_lvalue_ref && Self::is_const_ty(p_no_ref);
        let a_is_lvalue_ref = a.ends_with('&') && !a.ends_with("&&");
        let a_is_const = Self::is_const_ty(a_no_ref);
        let known_lvalue = if a_is_lvalue_ref {
            Some(true)
        } else {
            eff_lvalue
        };
        if is_lvalue_ref && !is_const_ref && (a_is_const || known_lvalue != Some(true)) {
            return -10;
        }
        if is_rvalue_ref && known_lvalue != Some(false) {
            return -10;
        }
        if a == p {
            return 4;
        }
        let p_base = Self::norm_ty(p_no_ref);
        let a_base = Self::norm_ty(a_no_ref);
        // Never allow dropping pointee constness (`const T*` -> `T*`).
        if let (Some(ai), Some(pi)) = (a_base.strip_suffix('*'), p_base.strip_suffix('*'))
            && ai.starts_with("const")
            && !pi.starts_with("const")
        {
            return -10;
        }
        let p_val = p_base.strip_prefix("const").unwrap_or(p_base);
        let a_val = a_base.strip_prefix("const").unwrap_or(a_base);
        if a_val == p_val {
            // A known mutable lvalue prefers `T&` over `const T&` ([over.ics.rank]/3.2.6).
            if is_const_ref && !a_is_const && eff_lvalue == Some(true) {
                return 2;
            }
            return 3;
        }
        // `char*` -> `constchar*` or `T*` -> `constT*` / `void*` / `constvoid*`
        if let (Some(ai), Some(pi)) = (a.strip_suffix('*'), p.strip_suffix('*')) {
            if ai == pi || pi.strip_prefix("const") == Some(ai) {
                return 2;
            }
            if pi == "constvoid" || (pi == "void" && !ai.starts_with("const")) {
                return 1;
            }
            if a != "nullptr" {
                return -10;
            }
        }
        if a == "nullptr" && p.ends_with('*') {
            return 2;
        }
        if a == "int" && p.ends_with('*') {
            return 0; // `0` can be null pointer literal
        }
        -10
    }

    fn split_params(inner: &str) -> Vec<&str> {
        if inner.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut angle = 0usize;
        let mut paren = 0usize;
        let mut start = 0usize;
        for (i, ch) in inner.char_indices() {
            match ch {
                '<' => angle += 1,
                '>' => angle = angle.saturating_sub(1),
                '(' => paren += 1,
                ')' => paren = paren.saturating_sub(1),
                ',' if angle == 0 && paren == 0 => {
                    out.push(&inner[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        out.push(&inner[start..]);
        out
    }

    /// Pick the unique best-matching overload from `cands` using recorded argument types at `c.range`.
    fn disambiguate_by_args(&self, cands: &[usize], c: &Call, scope: &str) -> Option<usize> {
        let arg_tys = self.facts.get(&c.file)?.call_args.get(&c.range)?;
        let resolved: Vec<(usize, String, Option<bool>)> = arg_tys
            .iter()
            .enumerate()
            .filter_map(|(i, arg_opt)| {
                let raw = arg_opt.as_deref()?;
                let arg = self.resolve_arg_ty(raw, scope)?;
                let lvalue = if raw.starts_with("@field:") || raw.starts_with("@lval:") {
                    Some(true)
                } else if raw.starts_with("@addr:") || raw.starts_with("@rval:") {
                    Some(false)
                } else if raw.starts_with("@mcall:") {
                    Some(arg.ends_with('&') && !arg.ends_with("&&"))
                } else {
                    None
                };
                Some((i, arg, lvalue))
            })
            .collect();
        let best_for = |overrides: &[Option<bool>]| -> Option<(i32, usize)> {
            let mut best: Option<(i32, usize)> = None;
            let mut tied = false;
            for &d in cands {
                let ov = self.defs[d].overload.as_str();
                let Some(inner) = ov
                    .strip_prefix('(')
                    .and_then(|s| s.rsplit_once(')').map(|(a, _)| a))
                else {
                    continue;
                };
                let params = Self::split_params(inner);
                let mut score = 0i32;
                let mut any_scored = false;
                for (i, arg, lvalue) in &resolved {
                    let Some(&param) = params.get(*i) else {
                        continue;
                    };
                    any_scored = true;
                    let lv = lvalue.or_else(|| overrides.get(*i).copied().flatten());
                    score += Self::score_arg_param(arg, param, lv);
                }
                if !any_scored {
                    continue;
                }
                match best {
                    None => {
                        best = Some((score, d));
                        tied = false;
                    }
                    Some((bs, _)) if score > bs => {
                        best = Some((score, d));
                        tied = false;
                    }
                    Some((bs, _)) if score == bs => {
                        tied = true;
                    }
                    _ => {}
                }
            }
            best.filter(|&(s, _)| !tied && s > 0)
        };
        let (_, winner) = best_for(&[])?;
        let unknown_indices: Vec<usize> = resolved
            .iter()
            .filter_map(|(i, arg, lv)| {
                (lv.is_none() && !Self::is_const_ty(arg) && !arg.ends_with('&')).then_some(*i)
            })
            .collect();
        if !unknown_indices.is_empty() {
            let affects_ref = cands.iter().any(|&d| {
                let ov = self.defs[d].overload.as_str();
                let Some(inner) = ov
                    .strip_prefix('(')
                    .and_then(|s| s.rsplit_once(')').map(|(a, _)| a))
                else {
                    return false;
                };
                let params = Self::split_params(inner);
                unknown_indices
                    .iter()
                    .any(|&i| params.get(i).is_some_and(|p| p.ends_with('&')))
            });
            if affects_ref {
                // Untagged legacy args have unknown value category; check all combinations (capped at 2^4)
                // and abstain if any combination picks a different winner or ties.
                if unknown_indices.len() > 4 {
                    return None;
                }
                let mut overrides =
                    vec![None; resolved.iter().map(|(i, _, _)| i + 1).max().unwrap_or(0)];
                let combos = 1usize << unknown_indices.len();
                for mask in 0..combos {
                    for (bit, &idx) in unknown_indices.iter().enumerate() {
                        overrides[idx] = Some((mask >> bit) & 1 == 0);
                    }
                    if best_for(&overrides).map(|(_, d)| d) != Some(winner) {
                        return None;
                    }
                }
            }
        }
        Some(winner)
    }

    /// When platform-specific `.cc` files define the exact same `(owner, name, overload)` (e.g. `Env::Default` in
    /// `env_posix.cc` and `env_windows.cc`), pick the POSIX/non-Windows one.
    fn pick_platform_dup(&self, cands: &[usize]) -> Option<usize> {
        if cands.len() < 2 {
            return None;
        }
        let first = &self.defs[cands[0]];
        let all_same_sig = cands.iter().all(|&id| {
            let d = &self.defs[id];
            !self.headers[d.file]
                && !self.file_is_test[d.file]
                && d.owner == first.owner
                && d.name == first.name
                && d.overload == first.overload
        });
        if !all_same_sig {
            return None;
        }
        let mut files: Vec<usize> = cands.iter().map(|&id| self.defs[id].file).collect();
        files.sort_unstable();
        files.dedup();
        if files.len() != cands.len() {
            return None;
        }
        cands
            .iter()
            .copied()
            .find(|&id| {
                let p = self.file_paths[self.defs[id].file];
                p.contains("posix") || p.contains("linux") || p.contains("unix")
            })
            .or_else(|| {
                cands
                    .iter()
                    .copied()
                    .find(|&id| !self.file_paths[self.defs[id].file].contains("win"))
            })
            .or(Some(cands[0]))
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
        let mut cur = String::new();
        let mut out = Vec::new();
        for s in ns.split("::").filter(|s| !s.is_empty()) {
            if !cur.is_empty() {
                cur.push_str("::");
            }
            cur.push_str(s);
            if !self.inline_ns.contains(cur.as_str()) {
                out.push(s);
            }
        }
        out.join("::")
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
            if let Some(one) = self.disambiguate_by_args(tier, c, "") {
                return Some((
                    one,
                    if self.defs[one].file == c.file {
                        "same_file"
                    } else {
                        "external"
                    },
                ));
            }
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
        None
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
                let d = self.method(owner, "operator=", Some(1), None, None)?;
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
        for &idx in self.free.get(c.name.as_str()).into_iter().flatten() {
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
    /// nearest base: a virtual call lands on the declaration the type shows), narrowed by argument count, between
    /// overloads that differ in `const` by the receiver, and otherwise by recorded argument types; tied or untyped
    /// overloads of one arity abstain. A bare `f()` goes to the method of the classes around the call, else the free
    /// function in the file, else the one external one.
    fn target(&self, c: &Call, seen: &FxHashSet<usize>) -> Option<(usize, &'static str)> {
        if !c.decl && is_std_qual(&c.qualifier) {
            return None;
        }
        let args = c.args;
        let within: Vec<&str> = c
            .within
            .iter()
            .filter_map(|w| self.classes.resolve(w, &c.ns))
            .collect();
        let scope = within.first().copied().unwrap_or(c.ns.as_str());
        let written = if c.qualifier.is_empty() || c.qualifier == "::" || c.decl {
            c.name.clone()
        } else {
            format!("{}::{}", c.qualifier, c.name)
        };
        if c.decl {
            let own = within.first().copied();
            if own.is_some_and(|o| last_segment(o) == c.name) {
                let cls = last_segment(own.unwrap_or(""));
                let norm = c.qualifier.trim_matches(|ch| ch == '(' || ch == ')');
                if norm == format!("const{cls}&")
                    || norm == format!("{cls}&")
                    || norm == format!("{cls}&&")
                {
                    return None;
                }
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
            if let Some(spec) = &c.recv {
                if let Some((t, konst)) = self.follow(spec, scope) {
                    return self
                        .method(t, &c.name, args, Some(konst), Some((c, scope)))
                        .map(|d| (d, "receiver_type"));
                }
                if self.is_external_receiver(spec, scope) {
                    return None;
                }
            }
            // A receiver nothing declares (or whose type cannot be traced): the one method of that name in the project.
            return self
                .unique_method(&c.name, args, c, scope)
                .map(|d| (d, "unique_method"));
        }
        if !c.qualifier.is_empty() {
            if let Some(key) = self.resolve_class(&c.qualifier, scope) {
                return self
                    .method(key, &c.name, args, None, Some((c, scope)))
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
            if let Some(d) = self.method(cl, &c.name, args, konst, Some((c, scope))) {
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

    /// True when the receiver's declared type is a standard-library / external type (e.g. `std::string`),
    /// so `unique_method` must not link `.clear()` / `.size()` to an unrelated project class.
    fn is_external_receiver(&self, spec: &(Base, Vec<Step>), scope: &str) -> bool {
        let Base::Type(t) = &spec.0 else {
            return false;
        };
        let plain = strip_const(t).0;
        if is_std_qual(plain) {
            return true;
        }
        let Some(mut cur) = self.resolve_class(plain, scope) else {
            return false;
        };
        for step in &spec.1 {
            match step {
                Step::Field(f) => {
                    let Some((written, owner)) = self.field_type(cur, f) else {
                        return false;
                    };
                    let w = strip_const(written).0;
                    if is_std_qual(w) {
                        return true;
                    }
                    let Some(next) = self.resolve_class(w, owner) else {
                        return false;
                    };
                    cur = next;
                }
                Step::Call(_) | Step::Try => return false,
            }
        }
        false
    }

    /// The method of that name when the project has exactly one (or one owner whose overloads disambiguate by args).
    fn unique_method(
        &self,
        name: &str,
        args: Option<usize>,
        c: &Call,
        scope: &str,
    ) -> Option<usize> {
        let all = self.by_method.get(name)?;
        let v = self.fit(all, args, None);
        match v[..] {
            [one] => Some(one),
            [first, ..]
                if v.iter()
                    .all(|&d| self.defs[d].owner == self.defs[first].owner) =>
            {
                self.disambiguate_by_args(&v, c, scope)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::{Extracted, Loaded};

    fn mk_def(file: usize, name: &str, owner: Option<&str>, decl: bool, overload: &str) -> Def {
        let mut d = Def::new(
            name.into(),
            "function",
            [0, 0, 0, 1],
            [0, 0, 0, 1],
            name.into(),
        );
        d.file = file;
        d.owner = owner.map(String::from);
        d.decl = decl;
        d.overload = overload.into();
        d
    }

    fn mk_class(file: usize, name: &str) -> Def {
        let mut d = Def::new(name.into(), "type", [0, 0, 0, 1], [0, 0, 0, 1], name.into());
        d.file = file;
        d.class = true;
        d
    }

    #[test]
    fn finish_propagates_min_args_from_dropped_header_decl() {
        let files = vec![
            ("a.h".into(), Lang::Cpp, Vec::new()),
            ("a.cpp".into(), Lang::Cpp, Vec::new()),
        ];
        let mut hdr = mk_def(0, "SetStr", Some("StrPair"), true, "(constchar*,int)");
        hdr.arity = Some(2);
        hdr.min_args = Some(1);
        let mut body = mk_def(1, "SetStr", Some("StrPair"), false, "(constchar*,int)");
        body.arity = Some(2);
        body.min_args = Some(2);
        let mut defs = vec![mk_class(0, "StrPair"), hdr, body];
        finish(&mut defs, &files);
        let kept: Vec<&Def> = defs.iter().filter(|d| d.name == "SetStr").collect();
        assert_eq!(kept.len(), 1);
        assert!(!kept[0].decl);
        assert_eq!(kept[0].min_args, Some(1));
    }

    #[test]
    fn resolve_variadic_std_suppression_overload_and_platform_dup() {
        let files = vec![
            ("slice.h".into(), Lang::Cpp, Vec::new()),
            ("util.h".into(), Lang::Cpp, Vec::new()),
            ("env_posix.cc".into(), Lang::Cpp, Vec::new()),
            ("env_windows.cc".into(), Lang::Cpp, Vec::new()),
            ("main.cc".into(), Lang::Cpp, Vec::new()),
        ];
        let mut log_def = mk_def(2, "Log", None, false, "(Logger*,constchar*,...)");
        log_def.arity = None;
        log_def.min_args = Some(2);

        let mut clear_def = mk_def(0, "clear", Some("Slice"), false, "()");
        clear_def.arity = Some(0);
        clear_def.min_args = Some(0);

        let mut tostr_int = mk_def(1, "ToStr", Some("XMLUtil"), false, "(int,char*,int)");
        tostr_int.arity = Some(3);
        tostr_int.min_args = Some(3);

        let mut tostr_dbl = mk_def(1, "ToStr", Some("XMLUtil"), false, "(double,char*,int)");
        tostr_dbl.arity = Some(3);
        tostr_dbl.min_args = Some(3);

        let mut env_posix = mk_def(2, "Default", Some("Env"), false, "()");
        env_posix.arity = Some(0);
        env_posix.min_args = Some(0);

        let mut env_win = mk_def(3, "Default", Some("Env"), false, "()");
        env_win.arity = Some(0);
        env_win.min_args = Some(0);

        let defs = vec![
            mk_class(0, "Slice"),
            mk_class(1, "XMLUtil"),
            mk_class(1, "Env"),
            clear_def,
            log_def,
            tostr_int,
            tostr_dbl,
            env_posix,
            env_win,
        ];
        let mut cpp: FxHashMap<usize, Facts> = FxHashMap::default();
        let mut main_facts = Facts::default();
        main_facts.call_args.insert(
            [10, 0, 10, 5],
            vec![
                Some("double".into()),
                Some("char*".into()),
                Some("int".into()),
            ],
        );
        cpp.insert(4, main_facts);

        let loaded = Loaded {
            files,
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        };
        let n = loaded.files.len();
        let mut x = Extracted {
            defs,
            calls: Vec::new(),
            imports: vec![FxHashMap::default(); n],
            top_imports: vec![FxHashSet::default(); n],
            conflicting: vec![FxHashSet::default(); n],
            reexports: (0..n).map(|_| Vec::new()).collect(),
            cpp,
            namespaces: vec![FxHashSet::default(); n],
            py_imports: (0..n).map(|_| Vec::new()).collect(),
            py_all: vec![Default::default(); n],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        finish(&mut x.defs, &loaded.files);
        let tables = Tables::new(&loaded, &x);
        let ix = Index::new(&tables);
        let seen = FxHashSet::default();

        // 1. Variadic Log(logger, fmt, arg1, arg2) with 4 args matches min_args = 2.
        let mut log_call = Call::new("Log".into(), String::new(), [1, 0, 1, 3]);
        log_call.file = 4;
        log_call.args = Some(4);
        assert_eq!(ix.targets(&log_call, &seen)[0].0, 4);

        // 2. std::string::clear() does NOT fall back to Slice::clear().
        let mut std_clear = Call::new("clear".into(), String::new(), [2, 0, 2, 5]);
        std_clear.file = 4;
        std_clear.member = true;
        std_clear.args = Some(0);
        std_clear.recv = Some((Base::Type("std::string".into()), Vec::new()));
        assert!(ix.targets(&std_clear, &seen).is_empty());

        // 3. Copy-constructor declaration is skipped.
        let mut copy_ctor = Call::new("Slice".into(), "(constSlice&)".into(), [3, 0, 3, 5]);
        copy_ctor.file = 0;
        copy_ctor.decl = true;
        copy_ctor.within = vec!["Slice".into()];
        assert!(ix.targets(&copy_ctor, &seen).is_empty());

        // 4. Argument-type disambiguation picks ToStr(double, char*, int).
        let mut tostr_call = Call::new("ToStr".into(), "XMLUtil".into(), [10, 0, 10, 5]);
        tostr_call.file = 4;
        tostr_call.args = Some(3);
        let hit = ix.targets(&tostr_call, &seen);
        assert_eq!(hit.len(), 1);
        assert_eq!(x.defs[hit[0].0].overload, "(double,char*,int)");

        // 5. Platform-duplicate Env::Default() prefers env_posix.cc.
        let mut env_call = Call::new("Default".into(), "Env".into(), [20, 0, 20, 7]);
        env_call.file = 4;
        env_call.args = Some(0);
        let env_hit = ix.targets(&env_call, &seen);
        assert_eq!(env_hit.len(), 1);
        assert_eq!(loaded.files[x.defs[env_hit[0].0].file].0, "env_posix.cc");
    }

    #[test]
    fn score_arg_param_handles_non_const_and_const_lvalue_refs() {
        assert_eq!(Index::score_arg_param("Foo", "Foo&", Some(true)), 3);
        assert_eq!(Index::score_arg_param("Foo", "Foo&", Some(false)), -10);
        assert_eq!(Index::score_arg_param("Foo", "Foo&", None), -10);
        assert_eq!(Index::score_arg_param("int", "int&", None), -10);
        assert_eq!(Index::score_arg_param("int", "int&", Some(false)), -10);
        assert_eq!(Index::score_arg_param("int", "constint&", None), 3);
        assert_eq!(Index::score_arg_param("int", "constint&", Some(true)), 2);
        assert_eq!(Index::score_arg_param("constFoo", "Foo&", Some(true)), -10);
        assert_eq!(Index::score_arg_param("Foo", "constFoo&", None), 3);
        assert_eq!(Index::score_arg_param("constFoo", "constFoo&", None), 3);
        assert_eq!(Index::score_arg_param("Foo&", "Foo&", None), 4);
        assert_eq!(Index::score_arg_param("Foo&", "constFoo&", None), 3);
        assert_eq!(
            Index::score_arg_param("constchar*", "constchar*&", None),
            -10
        );
        assert_eq!(
            Index::score_arg_param("constchar*", "constchar*const&", None),
            3
        );
    }

    #[test]
    fn literal_does_not_bind_non_const_lvalue_ref_overload() {
        let files = vec![("a.cpp".to_string(), Lang::Cpp, Vec::new())];
        let mut f_ref = mk_def(0, "f", None, false, "(int&)");
        f_ref.arity = Some(1);
        f_ref.min_args = Some(1);
        let mut f_dbl = mk_def(0, "f", None, false, "(double)");
        f_dbl.arity = Some(1);
        f_dbl.min_args = Some(1);
        let mut g_ref = mk_def(0, "g", None, false, "(int&)");
        g_ref.arity = Some(1);
        g_ref.min_args = Some(1);
        let mut g_cref = mk_def(0, "g", None, false, "(constint&)");
        g_cref.arity = Some(1);
        g_cref.min_args = Some(1);

        let mut facts = Facts::default();
        facts
            .call_args
            .insert([10, 0, 10, 1], vec![Some("@rval:int".into())]);
        facts
            .call_args
            .insert([11, 0, 11, 1], vec![Some("@rval:int".into())]);
        facts
            .call_args
            .insert([12, 0, 12, 1], vec![Some("@lval:int".into())]);
        facts
            .call_args
            .insert([13, 0, 13, 1], vec![Some("@lval:constint".into())]);
        facts
            .call_args
            .insert([14, 0, 14, 1], vec![Some("int".into())]);
        let mut cpp = FxHashMap::default();
        cpp.insert(0, facts);

        let loaded = Loaded {
            files,
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        };
        let mut x = Extracted {
            defs: vec![f_ref, f_dbl, g_ref, g_cref],
            calls: Vec::new(),
            imports: vec![FxHashMap::default()],
            top_imports: vec![FxHashSet::default()],
            conflicting: vec![FxHashSet::default()],
            reexports: vec![Vec::new()],
            cpp,
            namespaces: vec![FxHashSet::default()],
            py_imports: vec![Vec::new()],
            py_all: vec![Default::default()],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        finish(&mut x.defs, &loaded.files);
        let tables = Tables::new(&loaded, &x);
        let ix = Index::new(&tables);
        let seen = FxHashSet::default();

        // f(1) with f(int&) and f(double): must abstain rather than pick nonviable f(int&).
        let mut c_f = Call::new("f".into(), String::new(), [10, 0, 10, 1]);
        c_f.file = 0;
        c_f.args = Some(1);
        assert!(ix.targets(&c_f, &seen).is_empty());

        // g(1) with g(int&) and g(const int&): must pick g(const int&).
        let mut c_g = Call::new("g".into(), String::new(), [11, 0, 11, 1]);
        c_g.file = 0;
        c_g.args = Some(1);
        let hit = ix.targets(&c_g, &seen);
        assert_eq!(hit.len(), 1);
        assert_eq!(x.defs[hit[0].0].overload, "(constint&)");

        // int x; g(x) with g(int&) and g(const int&): must pick g(int&).
        let mut c_lval = Call::new("g".into(), String::new(), [12, 0, 12, 1]);
        c_lval.file = 0;
        c_lval.args = Some(1);
        let hit = ix.targets(&c_lval, &seen);
        assert_eq!(hit.len(), 1);
        assert_eq!(x.defs[hit[0].0].overload, "(int&)");

        // const int cx; g(cx) with g(int&) and g(const int&): must pick g(const int&).
        let mut c_const = Call::new("g".into(), String::new(), [13, 0, 13, 1]);
        c_const.file = 0;
        c_const.args = Some(1);
        let hit = ix.targets(&c_const, &seen);
        assert_eq!(hit.len(), 1);
        assert_eq!(x.defs[hit[0].0].overload, "(constint&)");

        // Unknown value category against f(int&) and f(double): must abstain cleanly.
        let mut c_unknown = Call::new("f".into(), String::new(), [14, 0, 14, 1]);
        c_unknown.file = 0;
        c_unknown.args = Some(1);
        assert!(ix.targets(&c_unknown, &seen).is_empty());
    }

    #[test]
    fn disambiguate_by_args_ignores_commas_inside_templates() {
        let files = vec![("a.cpp".to_string(), Lang::Cpp, Vec::new())];
        let mut d1 = mk_def(0, "take", None, false, "(std::map<int,int>,char*)");
        d1.arity = Some(2);
        d1.min_args = Some(2);
        let mut d2 = mk_def(0, "take", None, false, "(std::map<int,int>,int)");
        d2.arity = Some(2);
        d2.min_args = Some(2);

        let mut facts = Facts::default();
        facts.call_args.insert(
            [10, 0, 10, 4],
            vec![Some("std::map<int,int>".into()), Some("int".into())],
        );
        facts.call_args.insert(
            [11, 0, 11, 4],
            vec![Some("std::map<int,int>".into()), Some("char*".into())],
        );
        let mut cpp = FxHashMap::default();
        cpp.insert(0, facts);

        let loaded = Loaded {
            files,
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        };
        let mut x = Extracted {
            defs: vec![d1, d2],
            calls: Vec::new(),
            imports: vec![FxHashMap::default()],
            top_imports: vec![FxHashSet::default()],
            conflicting: vec![FxHashSet::default()],
            reexports: vec![Vec::new()],
            cpp,
            namespaces: vec![FxHashSet::default()],
            py_imports: vec![Vec::new()],
            py_all: vec![Default::default()],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        finish(&mut x.defs, &loaded.files);
        let tables = Tables::new(&loaded, &x);
        let ix = Index::new(&tables);
        let seen = FxHashSet::default();

        let mut c_int = Call::new("take".into(), String::new(), [10, 0, 10, 4]);
        c_int.file = 0;
        c_int.args = Some(2);
        let hit_int = ix.targets(&c_int, &seen);
        assert_eq!(hit_int.len(), 1);
        assert_eq!(x.defs[hit_int[0].0].overload, "(std::map<int,int>,int)");

        let mut c_ptr = Call::new("take".into(), String::new(), [11, 0, 11, 4]);
        c_ptr.file = 0;
        c_ptr.args = Some(2);
        let hit_ptr = ix.targets(&c_ptr, &seen);
        assert_eq!(hit_ptr.len(), 1);
        assert_eq!(x.defs[hit_ptr[0].0].overload, "(std::map<int,int>,char*)");
    }

    #[test]
    fn named_rvalue_ref_selects_lvalue_ref_and_untagged_arg_abstains_on_ref_competition() {
        let files = vec![("a.cpp".to_string(), Lang::Cpp, Vec::new())];
        let mut h_lref = mk_def(0, "h", None, false, "(int&)");
        h_lref.arity = Some(1);
        h_lref.min_args = Some(1);
        let mut h_rref = mk_def(0, "h", None, false, "(int&&)");
        h_rref.arity = Some(1);
        h_rref.min_args = Some(1);
        let mut g_ref = mk_def(0, "g", None, false, "(int&)");
        g_ref.arity = Some(1);
        g_ref.min_args = Some(1);
        let mut g_cref = mk_def(0, "g", None, false, "(constint&)");
        g_cref.arity = Some(1);
        g_cref.min_args = Some(1);
        let mut k_rref = mk_def(0, "k", None, false, "(int&&)");
        k_rref.arity = Some(1);
        k_rref.min_args = Some(1);
        let mut k_cref = mk_def(0, "k", None, false, "(constint&)");
        k_cref.arity = Some(1);
        k_cref.min_args = Some(1);

        let mut facts = Facts::default();
        // Named `int&& x` is an lvalue.
        facts
            .call_args
            .insert([10, 0, 10, 1], vec![Some("@lval:int&&".into())]);
        // `static_cast<int&&>(x)` is an rvalue.
        facts
            .call_args
            .insert([11, 0, 11, 1], vec![Some("@rval:int&&".into())]);
        // Legacy untagged `"int"` has unknown value category.
        facts
            .call_args
            .insert([12, 0, 12, 1], vec![Some("int".into())]);
        facts
            .call_args
            .insert([13, 0, 13, 1], vec![Some("int".into())]);
        let mut cpp = FxHashMap::default();
        cpp.insert(0, facts);

        let loaded = Loaded {
            files,
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        };
        let mut x = Extracted {
            defs: vec![h_lref, h_rref, g_ref, g_cref, k_rref, k_cref],
            calls: Vec::new(),
            imports: vec![FxHashMap::default()],
            top_imports: vec![FxHashSet::default()],
            conflicting: vec![FxHashSet::default()],
            reexports: vec![Vec::new()],
            cpp,
            namespaces: vec![FxHashSet::default()],
            py_imports: vec![Vec::new()],
            py_all: vec![Default::default()],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        finish(&mut x.defs, &loaded.files);
        let tables = Tables::new(&loaded, &x);
        let ix = Index::new(&tables);
        let seen = FxHashSet::default();

        // Named `int&& x` passed to h(int&) / h(int&&): selects h(int&).
        let mut c_named_rref = Call::new("h".into(), String::new(), [10, 0, 10, 1]);
        c_named_rref.file = 0;
        c_named_rref.args = Some(1);
        let hit = ix.targets(&c_named_rref, &seen);
        assert_eq!(hit.len(), 1);
        assert_eq!(x.defs[hit[0].0].overload, "(int&)");

        // Rvalue `int&&` passed to h(int&) / h(int&&): selects h(int&&).
        let mut c_rval_rref = Call::new("h".into(), String::new(), [11, 0, 11, 1]);
        c_rval_rref.file = 0;
        c_rval_rref.args = Some(1);
        let hit = ix.targets(&c_rval_rref, &seen);
        assert_eq!(hit.len(), 1);
        assert_eq!(x.defs[hit[0].0].overload, "(int&&)");

        // Score unit check: exact `int&&` parameter with lvalue=true must not take the exact-match shortcut.
        assert_eq!(Index::score_arg_param("int&&", "int&&", Some(true)), -10);
        assert_eq!(Index::score_arg_param("int&&", "int&&", Some(false)), 4);
        assert_eq!(Index::score_arg_param("int&&", "int&", Some(true)), 3);

        // Untagged `"int"` competing between g(int&) and g(const int&): must abstain.
        let mut c_g = Call::new("g".into(), String::new(), [12, 0, 12, 1]);
        c_g.file = 0;
        c_g.args = Some(1);
        assert!(ix.targets(&c_g, &seen).is_empty());

        // Untagged `"int"` competing between k(int&&) and k(const int&): must abstain.
        let mut c_k = Call::new("k".into(), String::new(), [13, 0, 13, 1]);
        c_k.file = 0;
        c_k.args = Some(1);
        assert!(ix.targets(&c_k, &seen).is_empty());
    }

    #[test]
    fn mixed_untagged_legacy_args_abstain_across_lvalue_rvalue_combinations() {
        let mut m_cc = mk_def(0, "m", None, false, "(constint&,constint&)");
        m_cc.arity = Some(2);
        m_cc.min_args = Some(2);
        let mut m_lr = mk_def(0, "m", None, false, "(int&,int&&)");
        m_lr.arity = Some(2);
        m_lr.min_args = Some(2);

        let mut facts = Facts::default();
        facts
            .call_args
            .insert([10, 0, 10, 1], vec![Some("int".into()), Some("int".into())]);
        let mut cpp = FxHashMap::default();
        cpp.insert(0, facts);
        let loaded = Loaded {
            files: vec![("a.cpp".into(), Lang::Cpp, Vec::new())],
            seen: Vec::new(),
            tsconfigs: Default::default(),
            crates: FxHashMap::default(),
            js_stems: FxHashSet::default(),
            truncated: None,
        };
        let mut x = Extracted {
            defs: vec![m_cc, m_lr],
            calls: Vec::new(),
            imports: vec![FxHashMap::default()],
            top_imports: vec![FxHashSet::default()],
            conflicting: vec![FxHashSet::default()],
            reexports: vec![Vec::new()],
            cpp,
            namespaces: vec![FxHashSet::default()],
            py_imports: vec![Vec::new()],
            py_all: vec![Default::default()],
            raw_fields: FxHashMap::default(),
            field_names: FxHashSet::default(),
            supers: FxHashMap::default(),
            rust_links: Vec::new(),
            cobol_field_refs: Vec::new(),
        };
        finish(&mut x.defs, &loaded.files);
        let tables = Tables::new(&loaded, &x);
        let ix = Index::new(&tables);
        let seen = FxHashSet::default();
        let mut c = Call::new("m".into(), String::new(), [10, 0, 10, 1]);
        c.file = 0;
        c.args = Some(2);
        // (lval, rval) chooses (int&,int&&) while uniform (lval,lval)/(rval,rval) choose (constint&,constint&).
        assert!(ix.targets(&c, &seen).is_empty());
    }

    #[test]
    fn array_decays_to_pointer_for_overload_scoring() {
        assert_eq!(Index::score_arg_param("int[]", "int*", Some(true)), 4);
        assert_eq!(Index::score_arg_param("int[]", "double*", Some(true)), -10);
        assert_eq!(
            Index::score_arg_param("constint[]", "constint*", Some(true)),
            4
        );
        assert_eq!(
            Index::score_arg_param("constint[]", "int*", Some(true)),
            -10
        );
        // Decayed array is a prvalue pointer: prefers `int*&&` over `int*&`.
        assert_eq!(Index::score_arg_param("int[]", "int*&", Some(true)), -10);
        assert_eq!(Index::score_arg_param("int[]", "int*&&", Some(true)), 3);
        // Array parameter adjusts to pointer: `int[]` beats `constint*`.
        assert_eq!(Index::score_arg_param("int[]", "int[]", Some(true)), 4);
        assert_eq!(Index::score_arg_param("int[]", "constint*", Some(true)), 3);
        // `const int[3]` converts to `const void*` and never drops const to `int*`.
        assert_eq!(
            Index::score_arg_param("constint[]", "constvoid*", Some(true)),
            1
        );
    }
}
