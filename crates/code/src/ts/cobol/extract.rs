use super::data::{
    DynPending, ProgState, balanced_parens_end, collect_add_refs, collect_compute_refs,
    collect_if_refs, collect_move, collect_move_refs, collect_read_refs, parse_data_item,
};
use super::keywords::{is_call_keyword, perform_clause, statement_word};
use super::lex::{Kind, Tok, expr_text, tokens};
use super::{
    CALL, CICS_CALL, COPY, Call, DYNAMIC_UNRESOLVED, Def, FileFacts, PROGRAM_SIG, PROPAGATED_CALL,
    make_copybook_def, stem_ext,
};
use std::collections::{HashMap, HashSet};

struct Prog {
    /// The upper-case `PROGRAM-ID`, empty before the first one (a copybook, or text with no header).
    name: String,
    def: Option<usize>,
    in_data: bool,
    in_proc: bool,
    /// The label that is open (its index in `defs`), until the next label or the end of the program closes it.
    label: Option<usize>,
    state_idx: usize,
}

/// A call found on the way, resolved to a label of its program (when `to_label`) once every label is known.
struct Pending {
    name: String,
    qualifier: String,
    row: i32,
    col: i32,
    end: i32,
    to_label: bool,
    /// The `GO TO` statement a target belongs to (its token index plus one), 0 for any other call.
    chain: usize,
    /// A target after the first one: kept only while every name before it is a label of the program.
    follow: bool,
}

pub(super) fn new_def(name: &str, sig: String, tok: &Tok, owner: Option<String>) -> Def {
    let mut def = Def::new(
        name.to_string(),
        "function",
        [tok.row, tok.col, tok.row, tok.end],
        [tok.row, tok.col, tok.row, 1000],
        sig,
    );
    def.owner = owner;
    def
}

/// A copybook of procedure division text (`CSUTLDPY.cpy`) has no `PROCEDURE DIVISION` line: it opens with a paragraph name.
fn procedure_copybook(path_ext: &str, toks: &[Tok]) -> bool {
    matches!(path_ext, "cpy" | "copy" | "cpb")
        && toks.first().zip(toks.get(1)).is_some_and(|(a, b)| {
            a.kind == Kind::Word
                && !a.up.chars().all(|c| c.is_ascii_digit())
                && !statement_word(&a.up)
                && (b.kind == Kind::Period || b.is("SECTION"))
        })
}

/// Everything a COBOL file defines or calls, into `out`. `path` is the file's path, for its copybook name and its extension.
pub(in crate::ts) fn extract(src: &[u8], path: &str, out: &mut FileFacts) {
    let text = String::from_utf8_lossy(src);
    let (toks, nlines) = tokens(&text);
    let (stem, ext) = stem_ext(path);
    let mut states: Vec<ProgState> = vec![ProgState::default()];
    let copybook_in_proc = procedure_copybook(&ext, &toks);
    let mut progs: Vec<Prog> = vec![Prog {
        name: String::new(),
        def: None,
        in_data: !copybook_in_proc,
        in_proc: copybook_in_proc,
        label: None,
        state_idx: 0,
    }];
    let mut pending: Vec<Pending> = Vec::new();
    let mut dyn_pending: Vec<DynPending> = Vec::new();
    // The label names of each program, as written, to tell a paragraph from a data name or a clause.
    let mut known: HashMap<(String, String), usize> = HashMap::new();
    let mut header = false;
    let mut sentence_start = true;
    let last_row = nlines.max(1) - 1;
    let close = |defs: &mut Vec<Def>, at: Option<usize>, row: i32| {
        if let Some(d) = at {
            let s = defs[d].span;
            defs[d].span = [s[0], s[1], row.max(s[0]), 1000];
        }
    };
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        let next = toks.get(i + 1);
        let at_start = std::mem::replace(&mut sentence_start, t.kind == Kind::Period);
        let top = progs.len() - 1;
        if t.kind == Kind::Word {
            match t.up.as_str() {
                "PROGRAM-ID" => {
                    let mut j = i + 1;
                    if toks.get(j).is_some_and(|x| x.kind == Kind::Period) {
                        j += 1;
                    }
                    if let Some(n) = toks
                        .get(j)
                        .filter(|n| matches!(n.kind, Kind::Word | Kind::Lit))
                    {
                        let name = n.raw.trim().to_uppercase();
                        // Close any preceding program so sequential programs without `END PROGRAM` do not nest.
                        if progs.len() > 1
                            && let Some(prev) = progs.pop()
                        {
                            close(&mut out.defs, prev.label, t.row - 1);
                            if let Some(d) = prev.def {
                                let s = out.defs[d].span;
                                out.defs[d].span = [s[0], s[1], (t.row - 1).max(s[0]), 1000];
                            }
                        } else {
                            let at = progs[top].label.take();
                            close(&mut out.defs, at, t.row - 1);
                        }
                        out.defs
                            .push(new_def(&name, format!("{PROGRAM_SIG}{name}"), n, None));
                        let state_idx = states.len();
                        states.push(ProgState::default());
                        progs.push(Prog {
                            name,
                            def: Some(out.defs.len() - 1),
                            in_data: false,
                            in_proc: false,
                            label: None,
                            state_idx,
                        });
                        // The program starts at its `PROGRAM-ID` line.
                        let d = progs.last().and_then(|p| p.def).unwrap_or(0);
                        out.defs[d].span = [t.row, 0, last_row, 1000];
                        i = j + 1;
                        continue;
                    }
                }
                "END" if next.is_some_and(|n| n.is("PROGRAM")) => {
                    // `END PROGRAM name.`: the program, and its last label, end on the line before.
                    if progs.len() > 1
                        && let Some(p) = progs.pop()
                    {
                        close(&mut out.defs, p.label, t.row);
                        if let Some(d) = p.def {
                            let s = out.defs[d].span;
                            out.defs[d].span = [s[0], s[1], t.row, 1000];
                        }
                    }
                    i += 2;
                    continue;
                }
                "COPY" => {
                    // `COPY name [OF|IN library] [SUPPRESS] [REPLACING ..] .`: the name, then up to the period when text
                    // follows that is replaced (its words are the copybook's, not statements of this file).
                    if let Some(n) = next
                        .filter(|n| matches!(n.kind, Kind::Word | Kind::Lit))
                        .filter(|n| !n.raw.trim().is_empty())
                    {
                        let mut j = i + 2;
                        let mut within = Vec::new();
                        if toks.get(j).is_some_and(|x| x.is("OF") || x.is("IN"))
                            && let Some(l) = toks
                                .get(j + 1)
                                .filter(|l| matches!(l.kind, Kind::Word | Kind::Lit))
                        {
                            within.push(l.raw.trim().to_uppercase());
                            j += 2;
                        }
                        if toks
                            .get(j)
                            .is_some_and(|x| x.is("SUPPRESS") || x.is("REPLACING"))
                        {
                            while toks.get(j).is_some_and(|x| x.kind != Kind::Period) {
                                j += 1;
                            }
                        }
                        let mut call = Call::new(
                            n.raw.trim().to_string(),
                            COPY.into(),
                            [n.row, n.col, n.row, n.end],
                        );
                        call.within = within;
                        out.calls.push(call);
                        i = j;
                        continue;
                    }
                }
                "DATA" if next.is_some_and(|n| n.is("DIVISION")) => {
                    progs[top].in_data = true;
                    i += 2;
                    continue;
                }
                "WORKING-STORAGE" | "LINKAGE" | "FILE" | "LOCAL-STORAGE"
                    if next.is_some_and(|n| n.is("SECTION")) =>
                {
                    progs[top].in_data = true;
                    i += 2;
                    continue;
                }
                "PROCEDURE" if next.is_some_and(|n| n.is("DIVISION")) => {
                    progs[top].in_proc = true;
                    progs[top].in_data = false;
                    header = true;
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if !progs[top].in_proc {
            if progs[top].in_data
                && at_start
                && t.kind == Kind::Word
                && let Ok(lvl) = t.up.parse::<u8>()
                && matches!(lvl, 1..=49 | 66 | 77 | 88)
            {
                let prog = progs[top].name.clone();
                let st = &mut states[progs[top].state_idx];
                let consumed = parse_data_item(&toks[i..], lvl, st, &prog, out);
                i = i.saturating_add(consumed);
                sentence_start = true;
                continue;
            }
            i += 1;
            continue;
        }
        if header {
            // `PROCEDURE DIVISION USING a b RETURNING c.`: up to its period is not a statement.
            if t.kind == Kind::Period {
                header = false;
                sentence_start = true;
            }
            i += 1;
            continue;
        }
        // A section or paragraph name: `NAME.` or `NAME SECTION [priority].`, in area A (fixed) or alone in its sentence (free).
        if t.kind == Kind::Word
            && (if t.free { at_start } else { t.area_a })
            && !statement_word(&t.up)
            && let Some(kind) = label_kind(&toks[i..])
        {
            let prog = progs[top].name.clone();
            let at = progs[top].label.take();
            close(&mut out.defs, at, t.row - 1);
            let sig = if kind == 2 {
                format!("{} SECTION.", t.raw)
            } else {
                format!("{}.", t.raw)
            };
            let mut d = new_def(&t.raw, sig, t, Some(prog.clone()));
            d.span = [t.row, 0, last_row, 1000];
            out.defs.push(d);
            let id = out.defs.len() - 1;
            progs[top].label = Some(id);
            *known.entry((prog, t.up.clone())).or_insert(0) += 1;
            i += kind;
            continue;
        }
        let prog = progs[top].name.clone();
        let mut call = |tok: &Tok,
                        qualifier: String,
                        to_label: bool,
                        name: String,
                        chain: usize,
                        follow: bool| {
            pending.push(Pending {
                name,
                qualifier,
                row: tok.row,
                col: tok.col,
                end: tok.end,
                to_label,
                chain,
                follow,
            });
        };
        if t.is("PERFORM") {
            // `PERFORM name [THRU name2]`: the first name only. A clause, a count (`PERFORM 3 TIMES`, `PERFORM n TIMES`)
            // and an inline body (`PERFORM` then a verb) name no paragraph; a verb is no label, so the second pass drops it.
            if let Some(n) = next.filter(|n| n.kind == Kind::Word && !perform_clause(&n.up))
                && !toks.get(i + 2).is_some_and(|x| x.is("TIMES"))
            {
                call(n, prog.clone(), true, n.raw.clone(), 0, false);
            }
        } else if t.is("GO") && next.is_some_and(|n| n.is("TO")) {
            // `GO TO a [b c] [DEPENDING ON x]`: the first name is a target, and so is each name that follows it
            // while all of them are labels (the words after `a` are the next statement's, once one is not).
            let mut j = i + 2;
            while let Some(n) = toks.get(j).filter(|n| n.kind == Kind::Word) {
                if n.is("DEPENDING") || (j > i + 2 && (n.area_a || n.is("ON"))) {
                    break;
                }
                call(n, prog.clone(), true, n.raw.clone(), i + 1, j > i + 2);
                j += 1;
            }
        } else if t.is("MOVE") {
            let st = &mut states[progs[top].state_idx];
            collect_move(&toks[i..], st);
            collect_move_refs(&toks[i..], st, &prog, &mut out.cobol_field_refs);
        } else if t.is("COMPUTE") {
            collect_compute_refs(&toks[i..], &prog, &mut out.cobol_field_refs);
        } else if t.is("ADD") {
            collect_add_refs(&toks[i..], &prog, &mut out.cobol_field_refs);
        } else if t.is("IF") {
            collect_if_refs(&toks[i..], &prog, &mut out.cobol_field_refs);
        } else if t.is("READ") {
            collect_read_refs(&toks[i..], &prog, &mut out.cobol_field_refs);
        } else if t.is("CALL") {
            if let Some(n) = next.filter(|n| n.kind == Kind::Lit)
                && !n.raw.trim().is_empty()
            {
                call(n, CALL.into(), false, n.raw.trim().to_uppercase(), 0, false);
            } else if let Some(n) = next.filter(|n| n.kind == Kind::Word && !is_call_keyword(&n.up))
            {
                let (var, end) = if let Some(close_idx) = balanced_parens_end(&toks, i + 2) {
                    let last = &toks[close_idx];
                    (
                        expr_text(&toks[i + 1..=close_idx]),
                        if last.row == n.row { last.end } else { n.end },
                    )
                } else {
                    (n.up.clone(), n.end)
                };
                if !var.is_empty() {
                    dyn_pending.push(DynPending {
                        state_idx: progs[top].state_idx,
                        var,
                        row: n.row,
                        col: n.col,
                        end,
                    });
                }
            }
        } else if t.kind == Kind::CicsProgLit {
            call(t, CICS_CALL.into(), false, t.up.clone(), 0, false);
        } else if t.kind == Kind::CicsProgVar {
            dyn_pending.push(DynPending {
                state_idx: progs[top].state_idx,
                var: t.up.clone(),
                row: t.row,
                col: t.col,
                end: t.end,
            });
        }
        i += 1;
    }
    for p in progs.into_iter().rev() {
        close(&mut out.defs, p.label, last_row);
    }
    // The file as a copybook: a definition by its stem, so a `COPY` of it has something to reach. A copybook extension always
    // has one; a program file (`.cbl`) only when it defines no program (a fragment copied whole), else its program stands in.
    let has_program = out
        .defs
        .iter()
        .any(|d| d.signature.starts_with(PROGRAM_SIG));
    if !stem.is_empty() && (matches!(ext.as_str(), "cpy" | "copy" | "cpb") || !has_program) {
        out.defs.push(make_copybook_def(stem.to_string(), last_row));
    }
    let mut cut: HashSet<usize> = HashSet::new();
    for c in pending {
        // A label of that program (not a verb, not a data name); a name a program defines twice is left to `target`.
        if c.to_label {
            let label = known.contains_key(&(c.qualifier.clone(), c.name.to_uppercase()));
            if !label || (c.follow && cut.contains(&c.chain)) {
                if c.chain != 0 {
                    cut.insert(c.chain);
                }
                continue;
            }
        }
        out.calls
            .push(Call::new(c.name, c.qualifier, [c.row, c.col, c.row, c.end]));
    }
    for st in &mut states {
        for _ in 0..3 {
            let mut changed = false;
            for (src_var, dst_var) in &st.var_moves {
                if let Some(vals) = st.lits.get(src_var).cloned() {
                    let entry = st.lits.entry(dst_var.clone()).or_default();
                    let before = entry.len();
                    entry.extend(vals);
                    if entry.len() > before {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }
    for dc in dyn_pending {
        let vals = states[dc.state_idx].lits.get(&dc.var);
        if let Some(set) = vals
            && !set.is_empty()
        {
            let mut targets: Vec<String> = set.iter().cloned().collect();
            targets.sort();
            for tgt in targets {
                out.calls.push(Call::new(
                    tgt,
                    PROPAGATED_CALL.into(),
                    [dc.row, dc.col, dc.row, dc.end],
                ));
            }
        } else {
            out.calls.push(Call::new(
                format!("dynamic:{}", dc.var),
                DYNAMIC_UNRESOLVED.into(),
                [dc.row, dc.col, dc.row, dc.end],
            ));
        }
    }
}

pub(crate) fn label_kind(toks: &[Tok]) -> Option<usize> {
    let second = toks.get(1)?;
    if second.kind == Kind::Period {
        return Some(1);
    }
    if second.is("SECTION") {
        let mut j = 2;
        if toks
            .get(j)
            .is_some_and(|x| x.kind == Kind::Word && x.up.chars().all(|c| c.is_ascii_digit()))
        {
            j += 1;
        }
        if toks.get(j).is_some_and(|x| x.kind == Kind::Period) {
            return Some(2);
        }
    }
    None
}
