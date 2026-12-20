use super::FileFacts;
use super::extract::{label_kind, new_def};
use super::keywords::{
    is_data_clause_keyword, is_figurative_or_nonvar, is_move_stop_word, is_non_field_word,
    is_number_word,
};
use super::lex::{Kind, Tok, is_prog_lit};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Kind of reference to a COBOL data item (#296).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) enum FieldRefKind {
    Read,
    Write,
    Redefines,
}

/// A COBOL `DATA DIVISION` `REDEFINES` edge or `PROCEDURE DIVISION` field read/write (#296).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FieldRef {
    pub(crate) name: String,
    pub(crate) prog: String,
    pub(crate) within: Option<String>,
    pub(crate) file: usize,
    pub(crate) range: [i32; 4],
    pub(crate) kind: FieldRefKind,
}

pub(super) struct DataItem {
    up: String,
    children: Vec<usize>,
}

#[derive(Default)]
pub(super) struct ProgState {
    pub(super) lits: HashMap<String, HashSet<String>>,
    pub(super) var_moves: Vec<(String, String)>,
    pub(super) data_items: Vec<DataItem>,
    pub(super) data_by_name: HashMap<String, Vec<usize>>,
    pub(super) group_stack: Vec<(u8, Option<usize>)>,
}

pub(super) struct DynPending {
    pub(super) state_idx: usize,
    pub(super) var: String,
    pub(super) row: i32,
    pub(super) col: i32,
    pub(super) end: i32,
}

pub(super) fn skip_qualification(toks: &[Tok], mut j: usize) -> usize {
    while toks.get(j).is_some_and(|x| x.is("OF") || x.is("IN"))
        && toks.get(j + 1).is_some_and(|x| x.kind == Kind::Word)
    {
        j += 2;
    }
    j
}

pub(super) fn balanced_parens_end(toks: &[Tok], open_idx: usize) -> Option<usize> {
    if !toks
        .get(open_idx)
        .is_some_and(|t| t.kind == Kind::Other && t.raw == "(")
    {
        return None;
    }
    let mut depth = 1usize;
    for (idx, tok) in toks.iter().enumerate().skip(open_idx + 1) {
        if tok.kind == Kind::Other {
            if tok.raw == "(" {
                depth += 1;
            } else if tok.raw == ")" {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
        }
    }
    None
}

pub(super) enum MoveSrc {
    Lit(String),
    Var(String),
}

pub(super) fn collect_move(toks: &[Tok], st: &mut ProgState) {
    let Some(first) = toks.get(1) else {
        return;
    };
    if first.is("CORR") || first.is("CORRESPONDING") {
        return;
    }
    let (src, mut j) = if first.kind == Kind::Lit {
        if !is_prog_lit(&first.raw) {
            return;
        }
        (MoveSrc::Lit(first.raw.trim().to_uppercase()), 2)
    } else if first.kind == Kind::Word
        && !is_figurative_or_nonvar(&first.up)
        && !is_move_stop_word(&first.up)
    {
        let mut j = skip_qualification(toks, 2);
        if toks
            .get(j)
            .is_some_and(|x| x.kind == Kind::Other && x.raw == "(")
        {
            return;
        }
        j = skip_qualification(toks, j);
        (MoveSrc::Var(first.up.clone()), j)
    } else {
        return;
    };
    if !toks.get(j).is_some_and(|x| x.is("TO")) {
        return;
    }
    j += 1;
    while let Some(dst) = toks.get(j) {
        if dst.kind == Kind::Period {
            break;
        }
        if dst.kind == Kind::Other && dst.raw == "," {
            j += 1;
            continue;
        }
        if dst.kind != Kind::Word {
            break;
        }
        if (dst.area_a && label_kind(&toks[j..]).is_some()) || is_move_stop_word(&dst.up) {
            break;
        }
        j = skip_qualification(toks, j + 1);
        if let Some(close_idx) = balanced_parens_end(toks, j) {
            j = close_idx + 1;
            continue;
        }
        match &src {
            MoveSrc::Lit(lit) => {
                st.lits
                    .entry(dst.up.clone())
                    .or_default()
                    .insert(lit.clone());
            }
            MoveSrc::Var(src_var) => {
                st.var_moves.push((src_var.clone(), dst.up.clone()));
            }
        }
    }
}

pub(super) fn format_pic_tokens(toks: &[Tok]) -> String {
    let mut out = String::new();
    for t in toks {
        if t.kind == Kind::Lit {
            out.push_str(&t.raw);
        } else {
            out.push_str(&t.up);
        }
    }
    out
}

pub(super) fn parse_data_item(
    toks: &[Tok],
    lvl: u8,
    st: &mut ProgState,
    prog: &str,
    out: &mut FileFacts,
) -> usize {
    let Some(lvl_tok) = toks.first() else {
        return 1;
    };
    let mut j = 1usize;
    let next_is_pic = toks.get(2).is_some_and(|x| x.is("PIC") || x.is("PICTURE"));
    let name_tok = toks.get(1).filter(|n| {
        n.kind == Kind::Word
            && !n.is("FILLER")
            && (!is_data_clause_keyword(&n.up)
                || (next_is_pic
                    && matches!(
                        n.up.as_str(),
                        "KEY" | "INDEX" | "SIGN" | "VALUE" | "DISPLAY"
                    )))
    });
    if name_tok.is_some() || toks.get(1).is_some_and(|n| n.is("FILLER")) {
        j = 2;
    }

    let mut pic: Option<String> = None;
    let mut redefines: Option<&Tok> = None;
    let mut occurs: Option<String> = None;
    let mut end_row = lvl_tok.row;

    while let Some(tok) = toks.get(j) {
        end_row = end_row.max(tok.row);
        if tok.kind == Kind::Period {
            j = j.saturating_add(1);
            break;
        }
        if tok.kind == Kind::Word {
            if tok.is("PIC") || tok.is("PICTURE") {
                let mut k = j.saturating_add(1);
                if toks.get(k).is_some_and(|x| x.is("IS")) {
                    k = k.saturating_add(1);
                }
                let start = k;
                while let Some(pt) = toks.get(k) {
                    if pt.kind == Kind::Period
                        || (pt.kind == Kind::Word && is_data_clause_keyword(&pt.up))
                    {
                        break;
                    }
                    k = k.saturating_add(1);
                }
                if k > start {
                    pic = Some(format_pic_tokens(&toks[start..k]));
                }
                j = k;
                continue;
            }
            if tok.is("REDEFINES") {
                if let Some(tgt) = toks
                    .get(j.saturating_add(1))
                    .filter(|x| x.kind == Kind::Word)
                {
                    redefines = Some(tgt);
                    j = j.saturating_add(2);
                    continue;
                }
            } else if tok.is("OCCURS") {
                if let Some(cnt) = toks
                    .get(j.saturating_add(1))
                    .filter(|x| x.kind == Kind::Word)
                {
                    let mut occ = cnt.up.clone();
                    let mut k = j.saturating_add(2);
                    if toks.get(k).is_some_and(|x| x.is("TO"))
                        && let Some(hi) = toks
                            .get(k.saturating_add(1))
                            .filter(|x| x.kind == Kind::Word)
                    {
                        occ.push_str(" TO ");
                        occ.push_str(&hi.up);
                        k = k.saturating_add(2);
                    }
                    occurs = Some(occ);
                    j = k;
                    continue;
                }
            } else if (tok.is("VALUE") || tok.is("VALUES"))
                && matches!(lvl, 1..=49 | 77)
                && let Some(n) = name_tok
            {
                let mut k = j.saturating_add(1);
                if toks.get(k).is_some_and(|x| x.is("IS") || x.is("ARE")) {
                    k = k.saturating_add(1);
                }
                if let Some(lit) = toks.get(k).filter(|x| x.kind == Kind::Lit)
                    && is_prog_lit(&lit.raw)
                {
                    st.lits
                        .entry(n.up.clone())
                        .or_default()
                        .insert(lit.raw.trim().to_uppercase());
                }
            }
        }
        j = j.saturating_add(1);
    }

    if !matches!(lvl, 66 | 88) {
        while st.group_stack.last().is_some_and(|(l, _)| *l >= lvl) {
            st.group_stack.pop();
        }
    }
    let parent_idx = st.group_stack.last().and_then(|(_, idx)| *idx);

    if let Some(n) = name_tok {
        let idx = st.data_items.len();
        st.data_items.push(DataItem {
            up: n.up.clone(),
            children: Vec::new(),
        });
        if let Some(p_idx) = parent_idx
            && let Some(p) = st.data_items.get_mut(p_idx)
        {
            p.children.push(idx);
        }
        st.data_by_name.entry(n.up.clone()).or_default().push(idx);
        if !matches!(lvl, 66 | 88) {
            st.group_stack.push((lvl, Some(idx)));
        }

        let mut sig = format!("{lvl:02} {}", n.raw);
        if let Some(ref p) = pic {
            sig.push_str(" PIC ");
            sig.push_str(p);
        }
        if let Some(r) = redefines {
            sig.push_str(" REDEFINES ");
            sig.push_str(&r.raw);
        }
        if let Some(ref o) = occurs {
            sig.push_str(" OCCURS ");
            sig.push_str(o);
        }
        let mut def = new_def(&n.raw, sig, n, Some(prog.to_string()));
        def.kind = "value";
        def.span = [lvl_tok.row, lvl_tok.col, end_row.max(lvl_tok.row), 1000];
        out.defs.push(def);

        if let Some(r) = redefines {
            out.cobol_field_refs.push(FieldRef {
                name: r.up.clone(),
                prog: prog.to_string(),
                within: None,
                file: 0,
                range: [r.row, r.col, r.row, r.end],
                kind: FieldRefKind::Redefines,
            });
        }
    } else if !matches!(lvl, 66 | 88) {
        st.group_stack.push((lvl, None));
    }

    j
}

pub(super) fn emit_subscript_reads(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
    let mut k = 0usize;
    while let Some(t) = toks.get(k) {
        if t.kind == Kind::Word && t.is("FUNCTION") {
            k = k.saturating_add(2);
            continue;
        }
        if t.kind == Kind::Word && !is_non_field_word(&t.up) {
            let mut within = None;
            let mut next = k.saturating_add(1);
            if toks.get(next).is_some_and(|x| x.is("OF") || x.is("IN"))
                && let Some(q) = toks
                    .get(next.saturating_add(1))
                    .filter(|x| x.kind == Kind::Word)
            {
                within = Some(q.up.clone());
                next = skip_qualification(toks, next);
            }
            refs.push(FieldRef {
                name: t.up.clone(),
                prog: prog.to_string(),
                within,
                file: 0,
                range: [t.row, t.col, t.row, t.end],
                kind: FieldRefKind::Read,
            });
            k = next;
            continue;
        }
        k = k.saturating_add(1);
    }
}

/// Parse `<name> [(OF|IN <qual>)*] [(<subscript>)]` starting at `j`, emitting `kind` on `<name>` and `Read` on subscripts.
pub(super) fn parse_field_ref<'a>(
    toks: &'a [Tok],
    j: usize,
    prog: &str,
    kind: FieldRefKind,
    refs: &mut Vec<FieldRef>,
) -> Option<(usize, &'a Tok, Option<String>)> {
    let tok = toks.get(j)?;
    if tok.kind != Kind::Word || is_non_field_word(&tok.up) {
        return None;
    }
    let mut k = j.saturating_add(1);
    let mut within = None;
    while toks.get(k).is_some_and(|x| x.is("OF") || x.is("IN"))
        && let Some(q) = toks
            .get(k.saturating_add(1))
            .filter(|x| x.kind == Kind::Word)
    {
        if within.is_none() {
            within = Some(q.up.clone());
        }
        k = k.saturating_add(2);
    }
    if let Some(close_idx) = balanced_parens_end(toks, k) {
        if close_idx > k.saturating_add(1) {
            emit_subscript_reads(&toks[k.saturating_add(1)..close_idx], prog, refs);
        }
        k = close_idx.saturating_add(1);
    }
    refs.push(FieldRef {
        name: tok.up.clone(),
        prog: prog.to_string(),
        within: within.clone(),
        file: 0,
        range: [tok.row, tok.col, tok.row, tok.end],
        kind,
    });
    Some((k, tok, within))
}

pub(super) fn collect_descendants(
    st: &ProgState,
    group_idx: usize,
    group_up: &str,
    out: &mut Vec<(String, String)>,
) {
    let Some(group) = st.data_items.get(group_idx) else {
        return;
    };
    for &child_idx in &group.children {
        let Some(child) = st.data_items.get(child_idx) else {
            continue;
        };
        if child.children.is_empty() {
            out.push((child.up.clone(), group_up.to_string()));
        } else {
            collect_descendants(st, child_idx, &child.up, out);
        }
    }
}

pub(super) fn is_descendant_of(st: &ProgState, anc_idx: usize, target_idx: usize) -> bool {
    let Some(anc) = st.data_items.get(anc_idx) else {
        return false;
    };
    for &c in &anc.children {
        if c == target_idx || is_descendant_of(st, c, target_idx) {
            return true;
        }
    }
    false
}

pub(super) fn find_qualified_data_item(
    st: &ProgState,
    name: &str,
    qual: Option<&str>,
) -> Option<usize> {
    let cands = st.data_by_name.get(name)?;
    if let Some(q) = qual
        && let Some(anc_cands) = st.data_by_name.get(q)
    {
        for &cand in cands {
            if anc_cands.iter().any(|&anc| is_descendant_of(st, anc, cand)) {
                return Some(cand);
            }
        }
        return None;
    }
    cands.first().copied()
}

pub(super) fn parse_first_qual(toks: &[Tok], start: usize) -> Option<String> {
    if toks.get(start).is_some_and(|x| x.is("OF") || x.is("IN")) {
        toks.get(start.saturating_add(1))
            .filter(|x| x.kind == Kind::Word)
            .map(|x| x.up.clone())
    } else {
        None
    }
}

pub(super) fn collect_move_refs(
    toks: &[Tok],
    st: &ProgState,
    prog: &str,
    refs: &mut Vec<FieldRef>,
) {
    let Some(first) = toks.get(1) else {
        return;
    };
    if first.is("CORR") || first.is("CORRESPONDING") {
        let Some(src_tok) = toks.get(2).filter(|t| t.kind == Kind::Word) else {
            return;
        };
        let src_qual = parse_first_qual(toks, 3);
        let mut j = skip_qualification(toks, 3);
        if !toks.get(j).is_some_and(|x| x.is("TO")) {
            return;
        }
        j = j.saturating_add(1);
        let Some(dst_tok) = toks.get(j).filter(|t| t.kind == Kind::Word) else {
            return;
        };
        let dst_qual = parse_first_qual(toks, j.saturating_add(1));
        let Some(src_idx) = find_qualified_data_item(st, &src_tok.up, src_qual.as_deref()) else {
            return;
        };
        let Some(dst_idx) = find_qualified_data_item(st, &dst_tok.up, dst_qual.as_deref()) else {
            return;
        };
        let mut src_desc = Vec::new();
        let mut dst_desc = Vec::new();
        collect_descendants(st, src_idx, &src_tok.up, &mut src_desc);
        collect_descendants(st, dst_idx, &dst_tok.up, &mut dst_desc);
        let dst_map: HashMap<String, String> = dst_desc.into_iter().collect();
        for (child_up, src_parent) in src_desc {
            if let Some(dst_parent) = dst_map.get(&child_up) {
                refs.push(FieldRef {
                    name: child_up.clone(),
                    prog: prog.to_string(),
                    within: Some(src_parent),
                    file: 0,
                    range: [src_tok.row, src_tok.col, src_tok.row, src_tok.end],
                    kind: FieldRefKind::Read,
                });
                refs.push(FieldRef {
                    name: child_up,
                    prog: prog.to_string(),
                    within: Some(dst_parent.clone()),
                    file: 0,
                    range: [dst_tok.row, dst_tok.col, dst_tok.row, dst_tok.end],
                    kind: FieldRefKind::Write,
                });
            }
        }
        return;
    }

    let mut j = if first.kind == Kind::Lit
        || is_figurative_or_nonvar(&first.up)
        || is_number_word(&first.up)
    {
        if first.is("FUNCTION") {
            let mut k = 3usize;
            if let Some(close_idx) = balanced_parens_end(toks, k) {
                if close_idx > k.saturating_add(1) {
                    emit_subscript_reads(&toks[k.saturating_add(1)..close_idx], prog, refs);
                }
                k = close_idx.saturating_add(1);
            }
            k
        } else {
            2
        }
    } else if let Some((next_j, _, _)) = parse_field_ref(toks, 1, prog, FieldRefKind::Read, refs) {
        next_j
    } else {
        return;
    };

    if !toks.get(j).is_some_and(|x| x.is("TO")) {
        return;
    }
    j = j.saturating_add(1);
    while let Some(dst) = toks.get(j) {
        if dst.kind == Kind::Period {
            break;
        }
        if dst.kind == Kind::Other && dst.raw == "," {
            j = j.saturating_add(1);
            continue;
        }
        if dst.kind != Kind::Word
            || (dst.area_a && label_kind(&toks[j..]).is_some())
            || is_move_stop_word(&dst.up)
        {
            break;
        }
        if let Some((next_j, _, _)) = parse_field_ref(toks, j, prog, FieldRefKind::Write, refs) {
            j = next_j;
        } else {
            j = j.saturating_add(1);
        }
    }
}

pub(super) fn is_stmt_end(toks: &[Tok], j: usize) -> bool {
    let Some(t) = toks.get(j) else {
        return true;
    };
    if t.kind == Kind::Period {
        return true;
    }
    if t.kind == Kind::Word {
        if t.area_a && label_kind(&toks[j..]).is_some() {
            return true;
        }
        if is_move_stop_word(&t.up) {
            return true;
        }
    }
    false
}

pub(super) fn collect_expr_reads(toks: &[Tok], mut j: usize, prog: &str, refs: &mut Vec<FieldRef>) {
    while let Some(t) = toks.get(j) {
        if is_stmt_end(toks, j) {
            break;
        }
        if t.kind == Kind::Word && (t.is("ON") || t.is("NOT")) {
            let next_up = toks.get(j.saturating_add(1)).map(|x| x.up.as_str());
            if matches!(next_up, Some("SIZE" | "ON")) {
                break;
            }
        }
        if t.kind == Kind::Word && t.is("FUNCTION") {
            j = j.saturating_add(2);
            continue;
        }
        if let Some((next_j, _, _)) = parse_field_ref(toks, j, prog, FieldRefKind::Read, refs) {
            j = next_j;
        } else {
            j = j.saturating_add(1);
        }
    }
}

pub(super) fn collect_compute_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
    let mut j = 1usize;
    let mut eq_idx = None;
    while let Some(t) = toks.get(j) {
        if is_stmt_end(toks, j) {
            return;
        }
        if t.kind == Kind::Other && t.raw == "=" {
            eq_idx = Some(j);
            break;
        }
        if t.kind == Kind::Word && t.is("ROUNDED") {
            j = j.saturating_add(1);
            continue;
        }
        if let Some((next_j, _, _)) = parse_field_ref(toks, j, prog, FieldRefKind::Write, refs) {
            j = next_j;
        } else {
            j = j.saturating_add(1);
        }
    }
    if let Some(eq) = eq_idx {
        collect_expr_reads(toks, eq.saturating_add(1), prog, refs);
    }
}

pub(super) fn collect_add_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
    let mut j = 1usize;
    while let Some(t) = toks.get(j) {
        if is_stmt_end(toks, j) || t.is("TO") || t.is("GIVING") {
            break;
        }
        if let Some((next_j, _, _)) = parse_field_ref(toks, j, prog, FieldRefKind::Read, refs) {
            j = next_j;
        } else {
            j = j.saturating_add(1);
        }
    }
    let mut has_giving = false;
    let mut k = j;
    while let Some(t) = toks.get(k) {
        if is_stmt_end(toks, k) {
            break;
        }
        if t.is("GIVING") {
            has_giving = true;
            break;
        }
        k = k.saturating_add(1);
    }
    if toks.get(j).is_some_and(|t| t.is("TO")) {
        j = j.saturating_add(1);
        while let Some(t) = toks.get(j) {
            if is_stmt_end(toks, j) || t.is("GIVING") {
                break;
            }
            if t.kind == Kind::Word && (t.is("ON") || t.is("NOT")) {
                let next_up = toks.get(j.saturating_add(1)).map(|x| x.up.as_str());
                if matches!(next_up, Some("SIZE" | "ON")) {
                    break;
                }
            }
            if t.kind == Kind::Word && t.is("ROUNDED") {
                j = j.saturating_add(1);
                continue;
            }
            if let Some((next_j, _, _)) = parse_field_ref(toks, j, prog, FieldRefKind::Read, refs) {
                if !has_giving && let Some(mut w) = refs.last().cloned() {
                    w.kind = FieldRefKind::Write;
                    refs.push(w);
                }
                j = next_j;
            } else {
                j = j.saturating_add(1);
            }
        }
    }
    if toks.get(j).is_some_and(|t| t.is("GIVING")) {
        j = j.saturating_add(1);
        while let Some(t) = toks.get(j) {
            if is_stmt_end(toks, j) {
                break;
            }
            if t.kind == Kind::Word && (t.is("ON") || t.is("NOT")) {
                let next_up = toks.get(j.saturating_add(1)).map(|x| x.up.as_str());
                if matches!(next_up, Some("SIZE" | "ON")) {
                    break;
                }
            }
            if t.kind == Kind::Word && t.is("ROUNDED") {
                j = j.saturating_add(1);
                continue;
            }
            if let Some((next_j, _, _)) = parse_field_ref(toks, j, prog, FieldRefKind::Write, refs)
            {
                j = next_j;
            } else {
                j = j.saturating_add(1);
            }
        }
    }
}

pub(super) fn collect_if_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
    let mut j = 1usize;
    while let Some(t) = toks.get(j) {
        if is_stmt_end(toks, j) || t.is("THEN") || t.is("NEXT") {
            break;
        }
        if t.kind == Kind::Word && t.is("FUNCTION") {
            j = j.saturating_add(2);
            continue;
        }
        if let Some((next_j, _, _)) = parse_field_ref(toks, j, prog, FieldRefKind::Read, refs) {
            j = next_j;
        } else {
            j = j.saturating_add(1);
        }
    }
}

pub(super) fn collect_read_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
    let mut j = 1usize;
    while let Some(t) = toks.get(j) {
        if is_stmt_end(toks, j) || t.is("AT") || t.is("INVALID") {
            break;
        }
        if t.is("NOT")
            && toks
                .get(j.saturating_add(1))
                .is_some_and(|x| x.is("AT") || x.is("INVALID") || x.is("END"))
        {
            break;
        }
        if t.is("INTO") {
            let _ = parse_field_ref(toks, j.saturating_add(1), prog, FieldRefKind::Write, refs);
            break;
        }
        j = j.saturating_add(1);
    }
}
