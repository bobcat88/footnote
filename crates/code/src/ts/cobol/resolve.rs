use super::data::FieldRef;
use super::{
    CALL, CICS_CALL, COPY, COPYBOOK_SIG, Call, DYNAMIC_UNRESOLVED, Def, PROGRAM_SIG,
    PROPAGATED_CALL, stem_ext, unique_idx,
};
use std::collections::{HashMap, HashSet};

pub(in crate::ts) struct Index {
    programs: HashMap<String, Vec<usize>>,
    /// (file, program, label) -> definitions.
    labels: HashMap<(usize, String, String), Vec<usize>>,
    /// File stem -> the files of that name: their copybook definition (or first program), folders and extension kind.
    copybooks: HashMap<String, Vec<Copybook>>,
    /// (file, program, data-item upper name) -> definitions.
    data_items: HashMap<(usize, String, String), Vec<usize>>,
    /// (file, data-item upper name) -> definitions in copybooks (no program owner).
    copybook_items: HashMap<(usize, String), Vec<usize>>,
    /// Data-item definition index -> ancestor group names in upper case.
    ancestors: HashMap<usize, Vec<String>>,
    /// File -> `(upper_stem, optional_library)` copybooks `COPY`'d by this file.
    copied_by: HashMap<usize, Vec<(String, Option<String>)>>,
}

impl Index {
    /// Look up a unique COBOL `PROGRAM-ID` definition by upper-case name.
    pub(in crate::ts) fn program(&self, name: &str) -> Option<usize> {
        unique_idx(self.programs.get(&name.to_uppercase()))
    }

    /// Look up a unique COBOL copybook definition by upper-case stem.
    pub(in crate::ts) fn copybook(&self, name: &str) -> Option<usize> {
        match copybook_files(name, self) {
            [one] => Some(one.def),
            _ => None,
        }
    }
}

struct Copybook {
    def: usize,
    file: usize,
    /// The folders of the file's path, upper case, for `COPY name OF library`.
    dirs: Vec<String>,
    /// A `.cpy` or `.copy` file: what a compiler tries first.
    ext: bool,
}

pub(in crate::ts) fn index<'a>(
    defs: &[Def],
    calls: &[Call],
    is_cobol: impl Fn(usize) -> bool,
    path_of: impl Fn(usize) -> &'a str,
) -> Index {
    let mut ix = Index {
        programs: HashMap::new(),
        labels: HashMap::new(),
        copybooks: HashMap::new(),
        data_items: HashMap::new(),
        copybook_items: HashMap::new(),
        ancestors: HashMap::new(),
        copied_by: HashMap::new(),
    };
    // Per file, the definition a `COPY` of it reaches: its copybook definition, else its first program.
    let mut stands: HashMap<usize, usize> = HashMap::new();
    let mut group_stacks: HashMap<(usize, String), Vec<(u8, String)>> = HashMap::new();
    for (i, d) in defs.iter().enumerate() {
        if !is_cobol(d.file) {
            continue;
        }
        if d.kind == "value" {
            let prog = d.owner.clone().unwrap_or_default();
            let up = d.name.to_uppercase();
            let stack = group_stacks.entry((d.file, prog.clone())).or_default();
            let lvl = d
                .signature
                .get(..2)
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(1);
            if !matches!(lvl, 66 | 88) {
                while stack.last().is_some_and(|(l, _)| *l >= lvl) {
                    stack.pop();
                }
            }
            let anc: Vec<String> = stack.iter().map(|(_, n)| n.clone()).collect();
            if !anc.is_empty() {
                ix.ancestors.insert(i, anc);
            }
            if !matches!(lvl, 66 | 88) {
                stack.push((lvl, up.clone()));
            }
            if prog.is_empty() {
                ix.copybook_items.entry((d.file, up)).or_default().push(i);
            } else {
                ix.data_items.entry((d.file, prog, up)).or_default().push(i);
            }
            continue;
        }
        match &d.owner {
            None if d.signature.starts_with(PROGRAM_SIG) => {
                ix.programs
                    .entry(d.name.to_uppercase())
                    .or_default()
                    .push(i);
                stands.entry(d.file).or_insert(i);
            }
            None if d.signature.starts_with(COPYBOOK_SIG) => {
                stands.insert(d.file, i);
            }
            Some(p) => ix
                .labels
                .entry((d.file, p.clone(), d.name.to_uppercase()))
                .or_default()
                .push(i),
            None => {}
        }
    }
    for c in calls {
        if is_cobol(c.file) && c.qualifier == COPY {
            let up = c.name.trim().to_uppercase();
            let base = up.rsplit(['/', '\\']).next().unwrap_or(&up);
            let stem = base.rsplit_once('.').map_or(base, |(s, _)| s).to_string();
            let lib = c
                .within
                .first()
                .map(|l| l.rsplit(['/', '\\']).next().unwrap_or(l).to_uppercase());
            ix.copied_by.entry(c.file).or_default().push((stem, lib));
        }
    }
    for (file, def) in stands {
        let path = path_of(file);
        let (stem, ext) = stem_ext(path);
        let mut dirs: Vec<String> = path.split(['/', '\\']).map(str::to_uppercase).collect();
        dirs.pop();
        ix.copybooks
            .entry(stem.to_uppercase())
            .or_default()
            .push(Copybook {
                def,
                file,
                dirs,
                ext: matches!(ext.as_str(), "cpy" | "copy" | "cpb"),
            });
    }
    ix
}

/// The file of a copybook name written as `COPY name`: a plain name, or a literal that may carry folders and an extension.
fn copybook_files<'a>(name: &str, ix: &'a Index) -> &'a [Copybook] {
    let up = name.trim().to_uppercase();
    let base = up.rsplit(['/', '\\']).next().unwrap_or(&up);
    if let Some(v) = ix.copybooks.get(base) {
        return v;
    }
    match base.rsplit_once('.') {
        Some((stem, _)) => ix.copybooks.get(stem).map_or(&[][..], |v| v),
        None => &[],
    }
}

/// The definition a COBOL call reaches: a label of its own program (names are not case sensitive; one definition of the name,
/// or no link), the one program of that name in the project for `CALL 'literal'`, or the one file that `COPY name` names. A
/// name shared by several files is told by the library (`OF lib` is a folder of the path), then by the extension a compiler
/// tries first (`.cpy`); when that does not leave one file, nothing is linked.
pub(in crate::ts) fn target(c: &Call, ix: &Index) -> Option<(usize, &'static str)> {
    if c.qualifier == COPY {
        let all = copybook_files(&c.name, ix);
        let mut found: Vec<&Copybook> = all.iter().filter(|x| x.file != c.file).collect();
        if let Some(lib) = c.within.first() {
            let lib = lib.rsplit(['/', '\\']).next().unwrap_or(lib);
            found.retain(|x| x.dirs.iter().any(|d| d == lib));
        }
        if found.len() > 1 {
            let by_ext: Vec<&Copybook> = found.iter().copied().filter(|x| x.ext).collect();
            if !by_ext.is_empty() {
                found = by_ext;
            }
        }
        return match found.as_slice() {
            [one] => Some((one.def, "copybook")),
            _ => None,
        };
    }
    if c.qualifier == DYNAMIC_UNRESOLVED {
        return None;
    }
    let name = c.name.to_uppercase();
    if c.qualifier == CALL || c.qualifier == CICS_CALL || c.qualifier == PROPAGATED_CALL {
        let rule = match c.qualifier.as_str() {
            CICS_CALL => "cics_program",
            PROPAGATED_CALL => "propagated_literal",
            _ => "program",
        };
        return match ix.programs.get(&name)?.as_slice() {
            [one] => Some((*one, rule)),
            _ => None,
        };
    }
    let found = ix.labels.get(&(c.file, c.qualifier.clone(), name));
    match found?.as_slice() {
        [one] => Some((*one, "label")),
        _ => None,
    }
}

fn pick_field_candidate(cands: &[usize], within: Option<&str>, ix: &Index) -> Option<usize> {
    if let [one] = cands {
        return Some(*one);
    }
    if let Some(w) = within {
        let filtered: Vec<usize> = cands
            .iter()
            .copied()
            .filter(|d| {
                ix.ancestors
                    .get(d)
                    .is_some_and(|anc| anc.iter().any(|a| a == w))
            })
            .collect();
        if let [one] = filtered.as_slice() {
            return Some(*one);
        }
    }
    None
}

/// Resolve a COBOL data-item reference (field read, write, or `REDEFINES`) to its definition (#296).
pub(in crate::ts) fn target_field(r: &FieldRef, ix: &Index) -> Option<usize> {
    if let Some(cands) = ix.data_items.get(&(r.file, r.prog.clone(), r.name.clone()))
        && let Some(one) = pick_field_candidate(cands, r.within.as_deref(), ix)
    {
        return Some(one);
    }
    if r.prog.is_empty()
        && let Some(cands) = ix.copybook_items.get(&(r.file, r.name.clone()))
        && let Some(one) = pick_field_candidate(cands, r.within.as_deref(), ix)
    {
        return Some(one);
    }
    let mut queue = vec![r.file];
    let mut visited = HashSet::new();
    visited.insert(r.file);
    let mut cands = Vec::new();
    while let Some(cur_file) = queue.pop() {
        if let Some(copies) = ix.copied_by.get(&cur_file) {
            for (stem, lib) in copies {
                if let Some(cbs) = ix.copybooks.get(stem) {
                    for cb in cbs {
                        if let Some(l) = lib
                            && !cb.dirs.iter().any(|d| d == l)
                        {
                            continue;
                        }
                        if visited.insert(cb.file) {
                            if let Some(items) = ix.copybook_items.get(&(cb.file, r.name.clone())) {
                                cands.extend(items.iter().copied());
                            }
                            queue.push(cb.file);
                        }
                    }
                }
            }
        }
    }
    if let Some(one) = pick_field_candidate(&cands, r.within.as_deref(), ix) {
        return Some(one);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::data::FieldRefKind;
    use super::*;

    fn copybook_def(file: usize, name: &str) -> Def {
        let mut d = Def::new(
            name.into(),
            "type",
            [0, 0, 0, 4],
            [0, 0, 5, 1000],
            format!("{COPYBOOK_SIG}{name}"),
        );
        d.file = file;
        d
    }

    fn copybook_field(file: usize, name: &str) -> Def {
        let mut d = Def::new(
            name.into(),
            "value",
            [1, 0, 1, 7],
            [1, 0, 1, 1000],
            format!("05 {name} PIC X(10)"),
        );
        d.file = file;
        d.owner = Some(String::new());
        d
    }

    fn copy_call(file: usize, name: &str) -> Call {
        let mut c = Call::new(name.into(), COPY.into(), [0, 0, 0, 4]);
        c.file = file;
        c
    }

    #[test]
    fn target_field_deduplicates_repeated_and_diamond_copybooks() {
        let mut prog = Def::new(
            "MAIN".into(),
            "type",
            [0, 0, 0, 4],
            [0, 0, 10, 1000],
            PROGRAM_SIG.into(),
        );
        prog.file = 0;
        let defs = vec![
            prog,
            copybook_def(1, "A"),
            copybook_def(2, "B"),
            copybook_def(3, "COMMON"),
            copybook_field(3, "SHARED-ID"),
        ];
        // MAIN copies COMMON directly twice and also via diamond A -> COMMON, B -> COMMON.
        let calls = vec![
            copy_call(0, "COMMON"),
            copy_call(0, "COMMON"),
            copy_call(0, "A"),
            copy_call(0, "B"),
            copy_call(1, "COMMON"),
            copy_call(2, "COMMON"),
        ];
        let paths = ["app/MAIN.cbl", "app/A.cpy", "app/B.cpy", "app/COMMON.cpy"];
        let ix = index(&defs, &calls, |_| true, |f| paths[f]);
        let fref = FieldRef {
            name: "SHARED-ID".into(),
            prog: "MAIN".into(),
            within: None,
            file: 0,
            range: [2, 0, 2, 9],
            kind: FieldRefKind::Read,
        };
        assert_eq!(target_field(&fref, &ix), Some(4));
    }
}
