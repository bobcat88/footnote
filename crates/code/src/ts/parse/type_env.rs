use super::Def;
use crate::ts::{Base, FieldSpec, Step, bfs_bounded};
use rustc_hash::FxHashMap;

pub(in crate::ts) type ClassHomeFn<'a> = dyn Fn(&str, usize) -> Option<(usize, String)> + 'a;
pub(in crate::ts) type MethodFn<'a> =
    dyn Fn(&str, &str, usize, Option<usize>) -> Option<usize> + 'a;
pub(in crate::ts) type FieldMap = FxHashMap<(usize, String, String), Vec<FieldSpec>>;

pub(in crate::ts) struct TypeEnv<'a> {
    pub(in crate::ts) defs: &'a [Def],
    pub(in crate::ts) imports: &'a [FxHashMap<String, String>],
    pub(in crate::ts) local: &'a dyn Fn(&str, usize) -> bool,
    pub(in crate::ts) by_name: &'a FxHashMap<&'a str, Vec<usize>>,
    pub(in crate::ts) raw_fields: &'a FieldMap,
    pub(in crate::ts) supers: &'a FxHashMap<(usize, String), Vec<String>>,
    pub(in crate::ts) type_name: &'a dyn Fn(&str, usize) -> Option<String>,
    pub(in crate::ts) owner: &'a dyn Fn(&str, usize) -> Option<String>,
    pub(in crate::ts) class_home: &'a ClassHomeFn<'a>,
    pub(in crate::ts) method: &'a MethodFn<'a>,
}

pub(in crate::ts) fn resolve_field(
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

pub(in crate::ts) fn resolve_type(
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
pub(in crate::ts) fn head(t: &str) -> String {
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
pub(in crate::ts) fn generic_arg(t: &str) -> Option<&str> {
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
pub(in crate::ts) fn unwrap_ty(t: &str) -> Option<String> {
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
pub(in crate::ts) fn iter_elem_ty(t: &str) -> Option<String> {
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

pub(in crate::ts) fn py_elem_ty(ty: &str, is_index: bool) -> Option<String> {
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

pub(in crate::ts) fn ts_tuple_elem(ty: &str, idx: usize) -> Option<String> {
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
