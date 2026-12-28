//! COBOL dead-code candidate analysis (#294).
//!
//! Intra-program reachability follows:
//! - `PERFORM label`
//! - `PERFORM start THRU|THROUGH end` (inclusive range in source order; if `end` is a
//!   section, through the end of that section)
//! - `GO TO label` and `GO TO a b ... DEPENDING ON var`
//! - `EXEC CICS HANDLE ABEND LABEL(label)`
//! - Sequential fall-through between paragraphs/sections, stopping at unconditional
//!   transfers (`GO TO`, `STOP RUN`, `GOBACK`, `EXIT PROGRAM`, `EXEC CICS RETURN|XCTL|ABEND`).
//!
//! Unreachable paragraphs/sections within a program are reported as dead-code candidates.
//! Programs with zero callers in the indexed workspace (COBOL `CALL`/`EXEC CICS` or JCL
//! `EXEC PGM=` steps) are reported as `"unreferenced in these sources"`, never as dead
//! (external JCL, CICS transaction tables, or outside callers may invoke them).

use crate::read::GuardCtx;
use crate::ts::cobol::{
    ExecBlock, ExecKind, Kind, PROGRAM_SIG, Tok, label_kind, perform_clause, statement_word,
    tokens_and_exec_blocks,
};
use anyhow::{Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

/// Human-readable status string for programs with no callers in the indexed workspace.
pub const UNREFERENCED_IN_SOURCES: &str = "unreferenced in these sources";

/// Whether a COBOL program has at least one caller in the indexed workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProgramStatus {
    Referenced,
    UnreferencedInTheseSources,
}

impl ProgramStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Referenced => "referenced",
            Self::UnreferencedInTheseSources => UNREFERENCED_IN_SOURCES,
        }
    }
}

/// One unreachable paragraph or section inside a COBOL program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadLabel {
    pub name: String,
    pub is_section: bool,
    /// 1-based start line in the source file.
    pub line: usize,
    /// 1-based end line in the source file.
    pub end_line: usize,
    pub signature: String,
}

/// Dead-code candidate report for one `PROGRAM-ID` program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramDeadReport {
    pub program: String,
    pub path: String,
    /// 1-based line of `PROGRAM-ID`.
    pub line: usize,
    pub status: ProgramStatus,
    pub status_label: String,
    pub callers_count: usize,
    pub total_labels: usize,
    pub reachable_labels: usize,
    pub dead_candidates: Vec<DeadLabel>,
}

/// Workspace-wide COBOL dead-code candidate report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CobolDeadReport {
    pub programs: Vec<ProgramDeadReport>,
    pub unreferenced_programs: Vec<String>,
    pub total_programs: usize,
    pub total_labels: usize,
    pub total_dead_candidates: usize,
    /// What the report covers, so an empty one is not read as "no dead code".
    pub note: String,
}

struct LabelSeg<'a> {
    name: String,
    up: String,
    is_section: bool,
    line: usize,
    end_line: usize,
    signature: String,
    in_declaratives: bool,
    toks: &'a [Tok],
}

struct RawProg<'a> {
    name: String,
    line: usize,
    end_line: usize,
    prelude: &'a [Tok],
    labels: Vec<LabelSeg<'a>>,
}

#[derive(Clone, Copy)]
enum FlowEdge {
    /// `PERFORM A` or `PERFORM A THRU B`: executes `start..=end` and returns (no fall-through past `end`).
    PerformRange(usize, usize),
    /// Entry point, `GO TO`, `HANDLE ABEND`, or sequential fall-through: may fall through past `target`.
    Jump(usize),
}

struct FlowResult {
    edges: Vec<FlowEdge>,
    falls_through: bool,
}

/// Analyze COBOL dead-code candidates across all indexed COBOL programs in `db` under `root`.
pub fn cobol_dead_candidates(db: &Path, root: &Path) -> Result<CobolDeadReport> {
    let conn = crate::open_reader(db)?;
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.name, f.id, f.path, COALESCE(s.line, 1), COALESCE(s.end_line, 1)
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE s.signature LIKE ?1
             ORDER BY f.path, s.line",
        )
        .context("failed to query COBOL programs from graph")?;

    let prefix = format!("{PROGRAM_SIG}%");
    let rows: Vec<(i64, String, i64, String, usize, usize)> = stmt
        .query_map(params![prefix], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get::<_, i64>(4)?.max(1) as usize,
                r.get::<_, i64>(5)?.max(1) as usize,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let caller_counts = crate::query_caller_counts_batched(
        &conn,
        "SELECT r.symbol_id, COUNT(DISTINCT COALESCE(r.caller_id, -r.file_id))
         FROM refs r
         JOIN symbols s ON s.id = r.symbol_id
         LEFT JOIN symbols cs ON cs.id = r.caller_id
         WHERE r.symbol_id IN (SELECT value FROM json_each(?1))
           AND (
               r.file_id != s.file_id
               OR (cs.id IS NOT NULL AND (cs.line < COALESCE(s.line, 1) OR cs.line > COALESCE(s.end_line, 1)))
           )
         GROUP BY r.symbol_id",
        rows.iter().map(|r| r.0).collect(),
    )?;

    let mut by_file: HashMap<String, Vec<ProgramDeadReport>> = HashMap::new();
    let mut outputs: HashMap<i64, ProgramDeadReport> = HashMap::new();
    let guard = GuardCtx::new(root);
    for (sym_id, prog_name, _file_id, rel_path, prog_line, _prog_end_line) in rows {
        let callers_count = caller_counts.get(&sym_id).copied().unwrap_or(0);

        let analyses = if let Some(cached) = by_file.get(&rel_path) {
            cached.clone()
        } else {
            let text = read_cobol_source_lossy(&guard, &rel_path)?;
            let parsed = analyze_cobol_source(&text, &rel_path);
            by_file.insert(rel_path.clone(), parsed.clone());
            parsed
        };

        // Match the specific PROGRAM-ID in the file (supports multiple/nested programs).
        let matched = analyses
            .into_iter()
            .find(|p| p.program.eq_ignore_ascii_case(&prog_name) && p.line == prog_line)
            .or_else(|| {
                by_file
                    .get(&rel_path)
                    .and_then(|v| {
                        v.iter()
                            .find(|p| p.program.eq_ignore_ascii_case(&prog_name))
                    })
                    .cloned()
            });

        if let Some(mut rep) = matched {
            let status = if callers_count > 0 {
                ProgramStatus::Referenced
            } else {
                ProgramStatus::UnreferencedInTheseSources
            };
            rep.status = status;
            rep.status_label = status.as_str().to_string();
            rep.callers_count = callers_count;
            outputs.entry(sym_id).or_insert(rep);
        }
    }

    let mut programs: Vec<ProgramDeadReport> = outputs.into_values().collect();
    let mut unreferenced_programs = Vec::new();
    let mut total_labels = 0usize;
    let mut total_dead_candidates = 0usize;
    programs.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));

    for p in &programs {
        total_labels += p.total_labels;
        total_dead_candidates += p.dead_candidates.len();
        if p.status == ProgramStatus::UnreferencedInTheseSources {
            unreferenced_programs.push(p.program.clone());
        }
    }

    Ok(CobolDeadReport {
        total_programs: programs.len(),
        programs,
        unreferenced_programs,
        total_labels,
        total_dead_candidates,
        note: "COBOL only: other languages are not analyzed, so an empty report says nothing about them".into(),
    })
}

/// Analyze a single COBOL source string (may contain one or more `PROGRAM-ID`s) without a DB.
/// All programs returned from source-only analysis are marked `"unreferenced in these sources"`
/// because no workspace callers are known.
#[must_use]
pub fn analyze_cobol_source(text: &str, path: &str) -> Vec<ProgramDeadReport> {
    let (toks, nlines, execs) = tokens_and_exec_blocks(text);
    let last_line = nlines.max(1) as usize;
    let progs = extract_programs(&toks, last_line);

    progs
        .into_iter()
        .map(|prog| analyze_program(&prog, path, &execs))
        .collect()
}

fn extract_programs<'a>(toks: &'a [Tok], last_line: usize) -> Vec<RawProg<'a>> {
    struct OpenProg<'a> {
        name: String,
        line: usize,
        in_proc: bool,
        in_declaratives: bool,
        header: bool,
        prelude_start: Option<usize>,
        prelude_end: Option<usize>,
        labels: Vec<RawLabel>,
        _phantom: std::marker::PhantomData<&'a ()>,
    }

    struct RawLabel {
        name: String,
        up: String,
        is_section: bool,
        line: usize,
        in_declaratives: bool,
        tok_start: usize,
        tok_end: usize,
    }

    let mut stack: Vec<OpenProg<'a>> = Vec::new();
    let mut finished: Vec<RawProg<'a>> = Vec::new();
    let mut sentence_start = true;
    let mut i = 0usize;

    let close_open_label = |p: &mut OpenProg<'a>, end_idx: usize| {
        if let Some(last) = p.labels.last_mut()
            && last.tok_end == usize::MAX
        {
            last.tok_end = end_idx;
        } else if p.prelude_start.is_some() && p.prelude_end.is_none() {
            p.prelude_end = Some(end_idx);
        }
    };

    let finalize_prog = |p: OpenProg<'a>, end_line: usize, end_idx: usize| -> RawProg<'a> {
        let mut p = p;
        close_open_label(&mut p, end_idx);
        let prelude = match (p.prelude_start, p.prelude_end) {
            (Some(s), Some(e)) if s <= e && e <= toks.len() => &toks[s..e],
            _ => &[],
        };
        let n = p.labels.len();
        let mut labels = Vec::with_capacity(n);
        for idx in 0..n {
            let l = &p.labels[idx];
            let next_line = if idx + 1 < n {
                p.labels[idx + 1].line.saturating_sub(1).max(l.line)
            } else {
                end_line.max(l.line)
            };
            let signature = if l.is_section {
                format!("{} SECTION.", l.name)
            } else {
                format!("{}.", l.name)
            };
            let slice = if l.tok_start <= l.tok_end && l.tok_end <= toks.len() {
                &toks[l.tok_start..l.tok_end]
            } else {
                &[]
            };
            labels.push(LabelSeg {
                name: l.name.clone(),
                up: l.up.clone(),
                is_section: l.is_section,
                line: l.line,
                end_line: next_line,
                signature,
                in_declaratives: l.in_declaratives,
                toks: slice,
            });
        }
        RawProg {
            name: p.name,
            line: p.line,
            end_line,
            prelude,
            labels,
        }
    };

    while i < toks.len() {
        let t = &toks[i];
        let next = toks.get(i + 1);
        let at_start = std::mem::replace(&mut sentence_start, t.kind == Kind::Period);

        if t.kind == Kind::Word {
            if t.up == "PROGRAM-ID" {
                let mut j = i + 1;
                if toks.get(j).is_some_and(|x| x.kind == Kind::Period) {
                    j += 1;
                }
                if let Some(n) = toks
                    .get(j)
                    .filter(|n| matches!(n.kind, Kind::Word | Kind::Lit))
                {
                    if let Some(top) = stack.last_mut() {
                        close_open_label(top, i);
                    }
                    stack.push(OpenProg {
                        name: n.raw.trim().to_uppercase(),
                        line: (t.row + 1) as usize,
                        in_proc: false,
                        in_declaratives: false,
                        header: false,
                        prelude_start: None,
                        prelude_end: None,
                        labels: Vec::new(),
                        _phantom: std::marker::PhantomData,
                    });
                    i = j + 1;
                    continue;
                }
            } else if t.up == "END" && next.is_some_and(|n| n.is("PROGRAM")) {
                if let Some(p) = stack.pop() {
                    let end_line = (t.row + 1) as usize;
                    finished.push(finalize_prog(p, end_line, i));
                }
                i += 2;
                continue;
            } else if t.up == "PROCEDURE" && next.is_some_and(|n| n.is("DIVISION")) {
                if let Some(top) = stack.last_mut() {
                    top.in_proc = true;
                    top.header = true;
                }
                i += 2;
                continue;
            }
        }

        let Some(top) = stack.last_mut() else {
            i += 1;
            continue;
        };

        if !top.in_proc {
            i += 1;
            continue;
        }

        if top.header {
            if t.kind == Kind::Period {
                top.header = false;
                top.prelude_start = Some(i + 1);
                sentence_start = true;
            }
            i += 1;
            continue;
        }

        if t.is("DECLARATIVES") && next.is_some_and(|n| n.kind == Kind::Period) {
            top.in_declaratives = true;
            i += 2;
            sentence_start = true;
            continue;
        }
        if t.is("END") && next.is_some_and(|n| n.is("DECLARATIVES")) {
            close_open_label(top, i);
            top.in_declaratives = false;
            let mut j = i + 2;
            if toks.get(j).is_some_and(|n| n.kind == Kind::Period) {
                j += 1;
            }
            if top.labels.is_empty() {
                top.prelude_start = Some(j);
                top.prelude_end = None;
            }
            i = j;
            sentence_start = true;
            continue;
        }

        if t.kind == Kind::Word
            && (if t.free { at_start } else { t.area_a })
            && !statement_word(&t.up)
            && let Some(kind) = label_kind(&toks[i..])
        {
            close_open_label(top, i);
            let mut after = i + kind;
            while toks.get(after).is_some_and(|x| x.kind != Kind::Period) {
                after += 1;
            }
            if toks.get(after).is_some_and(|x| x.kind == Kind::Period) {
                after += 1;
            }
            top.labels.push(RawLabel {
                name: t.raw.clone(),
                up: t.up.clone(),
                is_section: kind == 2,
                line: (t.row + 1) as usize,
                in_declaratives: top.in_declaratives,
                tok_start: after,
                tok_end: usize::MAX,
            });
            i = after;
            sentence_start = true;
            continue;
        }

        i += 1;
    }

    while let Some(p) = stack.pop() {
        finished.push(finalize_prog(p, last_line, toks.len()));
    }
    finished.sort_by_key(|p| p.line);
    finished
}

/// Maximum distinct `(label, bound)` states before collapsing `PERFORM ... THRU`
/// bounds to conservative unbounded analysis (#927).
const MAX_BOUNDED_STATES: usize = 8_192;
/// Maximum queued flow edges during reachability BFS before failing safe (#927).
const MAX_BFS_QUEUE: usize = 65_536;
/// Maximum BFS step/edge expansions before failing safe (#927).
const MAX_BFS_EXPANSIONS: usize = 131_072;

fn analyze_program(prog: &RawProg<'_>, path: &str, execs: &[ExecBlock]) -> ProgramDeadReport {
    let mut name_to_indices: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, l) in prog.labels.iter().enumerate() {
        name_to_indices.entry(l.up.as_str()).or_default().push(idx);
    }

    // Section end index: for any section at `s`, the last paragraph belonging to `s`
    // before the next section (or end of labels).
    let section_end = |start_idx: usize| -> usize {
        if !prog.labels[start_idx].is_section {
            return start_idx;
        }
        let mut end = start_idx;
        while end + 1 < prog.labels.len() && !prog.labels[end + 1].is_section {
            end += 1;
        }
        end
    };

    let prelude_flow = analyze_segment(
        prog.prelude,
        prog.line,
        prog.labels.first().map_or(prog.end_line, |l| l.line),
        &name_to_indices,
        &section_end,
        execs,
    );

    let label_flows: Vec<FlowResult> = prog
        .labels
        .iter()
        .map(|l| {
            analyze_segment(
                l.toks,
                l.line,
                l.end_line,
                &name_to_indices,
                &section_end,
                execs,
            )
        })
        .collect();

    let mut reachable: HashSet<usize> = HashSet::new();
    // Nodes whose unbounded sequential fall-through to `u + 1` has been activated.
    let mut fallthrough_active: HashSet<usize> = HashSet::new();
    // `(node, bound)` pairs: `bound = Some(end)` when executing inside a `PERFORM ... THRU end`
    // range, so `GO TO` within `..=end` does not escape past `end`.
    let mut visited_bounded: HashSet<(usize, Option<usize>)> = HashSet::new();
    let mut queue: VecDeque<(FlowEdge, Option<usize>)> = VecDeque::new();
    // Once bounded state count hits `MAX_BOUNDED_STATES`, collapse new states to `bound = None`
    // and track unvisited labels in `pending_unbounded` so expanding `PERFORM P1 THRU P_i`
    // ranges stay O(N log N) and never falsely report live code as dead (#927).
    let mut collapse_bounds = false;
    let mut pending_unbounded: BTreeSet<usize> = BTreeSet::new();
    let mut truncated = false;
    let mut expansions = 0usize;

    let push_edge = |queue: &mut VecDeque<(FlowEdge, Option<usize>)>,
                     edge: FlowEdge,
                     bound: Option<usize>,
                     truncated: &mut bool|
     -> bool {
        if queue.len() >= MAX_BFS_QUEUE {
            *truncated = true;
            return false;
        }
        queue.push_back((edge, bound));
        true
    };

    for &e in &prelude_flow.edges {
        if !push_edge(&mut queue, e, None, &mut truncated) {
            break;
        }
    }
    if !truncated
        && prelude_flow.falls_through
        && let Some(first_non_decl) = prog.labels.iter().position(|l| !l.in_declaratives)
    {
        push_edge(
            &mut queue,
            FlowEdge::Jump(first_non_decl),
            None,
            &mut truncated,
        );
    }

    if !truncated {
        for (idx, l) in prog.labels.iter().enumerate() {
            if l.in_declaratives
                && !push_edge(&mut queue, FlowEdge::Jump(idx), None, &mut truncated)
            {
                break;
            }
        }
    }

    let visit_unbounded_range = |start: usize,
                                 end_excl: usize,
                                 pending: &mut BTreeSet<usize>,
                                 reachable: &mut HashSet<usize>,
                                 visited_bounded: &mut HashSet<(usize, Option<usize>)>,
                                 queue: &mut VecDeque<(FlowEdge, Option<usize>)>,
                                 truncated: &mut bool| {
        let to_visit: Vec<usize> = pending.range(start..end_excl).copied().collect();
        for v in to_visit {
            pending.remove(&v);
            reachable.insert(v);
            if visited_bounded.insert((v, None)) {
                for &e in &label_flows[v].edges {
                    if queue.len() >= MAX_BFS_QUEUE {
                        *truncated = true;
                        return;
                    }
                    queue.push_back((e, None));
                }
            }
        }
    };

    while !truncated && let Some((item, cur_bound)) = queue.pop_front() {
        expansions += 1;
        if expansions > MAX_BFS_EXPANSIONS {
            truncated = true;
            break;
        }
        match item {
            FlowEdge::PerformRange(start, end) => {
                let end_excl = end.saturating_add(1).min(label_flows.len());
                if start >= end_excl {
                    continue;
                }
                if collapse_bounds {
                    visit_unbounded_range(
                        start,
                        end_excl,
                        &mut pending_unbounded,
                        &mut reachable,
                        &mut visited_bounded,
                        &mut queue,
                        &mut truncated,
                    );
                } else {
                    for (u, flow) in label_flows.iter().enumerate().take(end_excl).skip(start) {
                        expansions += 1;
                        if expansions > MAX_BFS_EXPANSIONS {
                            truncated = true;
                            break;
                        }
                        reachable.insert(u);
                        if visited_bounded.len() >= MAX_BOUNDED_STATES {
                            collapse_bounds = true;
                            pending_unbounded = (0..label_flows.len()).collect();
                            visit_unbounded_range(
                                u,
                                end_excl,
                                &mut pending_unbounded,
                                &mut reachable,
                                &mut visited_bounded,
                                &mut queue,
                                &mut truncated,
                            );
                            break;
                        }
                        if visited_bounded.insert((u, Some(end))) {
                            for &e in &flow.edges {
                                if !push_edge(&mut queue, e, Some(end), &mut truncated) {
                                    break;
                                }
                            }
                            if truncated {
                                break;
                            }
                        }
                    }
                }
            }
            FlowEdge::Jump(u) => {
                if u >= label_flows.len() {
                    continue;
                }
                let mut effective_bound = if collapse_bounds {
                    None
                } else {
                    match cur_bound {
                        Some(b) if u <= b => Some(b),
                        _ => None,
                    }
                };
                if effective_bound.is_some() && visited_bounded.len() >= MAX_BOUNDED_STATES {
                    collapse_bounds = true;
                    pending_unbounded = (0..label_flows.len()).collect();
                    effective_bound = None;
                }
                if collapse_bounds {
                    pending_unbounded.remove(&u);
                }
                reachable.insert(u);
                let newly_visited = visited_bounded.insert((u, effective_bound));
                if newly_visited {
                    for &e in &label_flows[u].edges {
                        if !push_edge(&mut queue, e, effective_bound, &mut truncated) {
                            break;
                        }
                    }
                    if truncated {
                        break;
                    }
                }
                let can_fall = match effective_bound {
                    Some(b) => newly_visited && u < b,
                    None => fallthrough_active.insert(u),
                };
                if can_fall
                    && label_flows[u].falls_through
                    && u + 1 < prog.labels.len()
                    && !prog.labels[u + 1].in_declaratives
                {
                    push_edge(
                        &mut queue,
                        FlowEdge::Jump(u + 1),
                        effective_bound,
                        &mut truncated,
                    );
                }
            }
        }
    }

    if truncated {
        // Fail safe: when analysis bounds are exceeded, treat all labels as reachable rather
        // than falsely reporting live code as dead (#927).
        reachable.extend(0..prog.labels.len());
    }

    let mut dead_candidates = Vec::new();
    for (idx, l) in prog.labels.iter().enumerate() {
        if !l.in_declaratives && !reachable.contains(&idx) {
            dead_candidates.push(DeadLabel {
                name: l.name.clone(),
                is_section: l.is_section,
                line: l.line,
                end_line: l.end_line,
                signature: l.signature.clone(),
            });
        }
    }

    let total_labels = prog.labels.len();
    let reachable_labels = reachable.len();

    ProgramDeadReport {
        program: prog.name.clone(),
        path: path.to_string(),
        line: prog.line,
        status: ProgramStatus::UnreferencedInTheseSources,
        status_label: UNREFERENCED_IN_SOURCES.to_string(),
        callers_count: 0,
        total_labels,
        reachable_labels,
        dead_candidates,
    }
}

fn is_scope_ender(up: &str) -> bool {
    matches!(
        up,
        "END-IF"
            | "END-EVALUATE"
            | "END-PERFORM"
            | "END-READ"
            | "END-WRITE"
            | "END-REWRITE"
            | "END-DELETE"
            | "END-START"
            | "END-RETURN"
            | "END-CALL"
            | "END-COMPUTE"
            | "END-ADD"
            | "END-SUBTRACT"
            | "END-MULTIPLY"
            | "END-DIVIDE"
            | "END-STRING"
            | "END-UNSTRING"
            | "END-SEARCH"
            | "END-ACCEPT"
    )
}

fn analyze_segment(
    toks: &[Tok],
    start_line: usize,
    end_line: usize,
    labels: &HashMap<&str, Vec<usize>>,
    section_end: &impl Fn(usize) -> usize,
    execs: &[ExecBlock],
) -> FlowResult {
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut falls_through = true;
    let mut cond_depth = 0usize;

    let resolve_unique = |name: &str| -> Option<usize> {
        let list = labels.get(name)?;
        match list.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    };

    // Check EXEC CICS blocks inside this segment's line span:
    // - `HANDLE ABEND LABEL(name)` / `HANDLE CONDITION ...(name)` adds a target edge
    // - `RETURN`, `XCTL`, `ABEND` at top level stop fall-through (checked if no conditional wraps)
    let mut cics_terminates_at_line: HashSet<usize> = HashSet::new();
    for blk in execs {
        if blk.kind != ExecKind::Cics || blk.start_line < start_line || blk.start_line > end_line {
            continue;
        }
        let words = &blk.toks;
        if words
            .first()
            .is_some_and(|w| w.is_word && matches!(w.up.as_str(), "RETURN" | "XCTL" | "ABEND"))
        {
            cics_terminates_at_line.insert(blk.start_line);
        }
        for k in 0..words.len() {
            let w = &words[k];
            if !w.is_word {
                continue;
            }
            if w.up == "LABEL"
                && words.get(k + 1).is_some_and(|p| p.is_other && p.raw == "(")
                && let Some(tgt) = words.get(k + 2).filter(|t| t.is_word)
                && let Some(idx) = resolve_unique(&tgt.up)
            {
                edges.push(FlowEdge::Jump(idx));
            }
        }
    }

    // Track lines where tokens appear so we can apply CICS terminators at the right cond_depth.
    // Since EXEC blocks were stripped from `toks`, we check any CICS terminator whose line falls
    // before the next token or at the end of the segment.
    let mut cics_lines: Vec<usize> = cics_terminates_at_line.into_iter().collect();
    cics_lines.sort_unstable();
    let mut cics_cursor = 0usize;
    let mut cond_lines: HashSet<usize> = HashSet::new();

    let mut i = 0usize;
    while i < toks.len() {
        let t = &toks[i];
        let t_line = (t.row + 1) as usize;
        while cics_cursor < cics_lines.len() && cics_lines[cics_cursor] < t_line {
            if cond_depth == 0 && !cond_lines.contains(&cics_lines[cics_cursor]) {
                falls_through = false;
            }
            cics_cursor += 1;
        }

        if cond_depth > 0 {
            cond_lines.insert(t_line);
        }

        if t.kind == Kind::Period {
            cond_depth = 0;
            i += 1;
            continue;
        }
        if t.kind != Kind::Word {
            i += 1;
            continue;
        }

        let next = toks.get(i + 1);
        if is_scope_ender(&t.up) {
            cond_depth = cond_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        if matches!(t.up.as_str(), "IF" | "EVALUATE" | "SEARCH") {
            cond_depth += 1;
            cond_lines.insert(t_line);
            i += 1;
            continue;
        }
        if (t.is("AT") && next.is_some_and(|n| n.is("END") || n.is("EOP")))
            || (t.is("INVALID") && next.is_some_and(|n| n.is("KEY")))
            || (t.is("SIZE") && next.is_some_and(|n| n.is("ERROR")))
            || (t.is("ON")
                && next.is_some_and(|n| n.is("EXCEPTION") || n.is("OVERFLOW") || n.is("SIZE")))
        {
            cond_depth += 1;
            cond_lines.insert(t_line);
            i += 2;
            continue;
        }

        if t.is("PERFORM") {
            if let Some(n) = next.filter(|n| n.kind == Kind::Word && !perform_clause(&n.up))
                && !toks.get(i + 2).is_some_and(|x| x.is("TIMES"))
            {
                if let Some(start_idx) = resolve_unique(&n.up) {
                    if toks
                        .get(i + 2)
                        .is_some_and(|x| x.is("THRU") || x.is("THROUGH"))
                        && let Some(end_tok) = toks.get(i + 3).filter(|x| x.kind == Kind::Word)
                        && let Some(end_idx) = resolve_unique(&end_tok.up)
                    {
                        let range_end = section_end(end_idx);
                        if start_idx <= range_end {
                            edges.push(FlowEdge::PerformRange(start_idx, range_end));
                        } else {
                            edges.push(FlowEdge::PerformRange(start_idx, section_end(start_idx)));
                        }
                        i += 4;
                        continue;
                    }
                    edges.push(FlowEdge::PerformRange(start_idx, section_end(start_idx)));
                }
                i += 2;
                continue;
            }
            // Inline PERFORM (PERFORM UNTIL / VARYING / N TIMES / inline statements)
            cond_depth += 1;
            cond_lines.insert(t_line);
            i += 1;
            continue;
        }

        if t.is("GO") && next.is_some_and(|n| n.is("TO")) {
            let mut j = i + 2;
            let mut targets = Vec::new();
            let mut has_depending = false;
            while let Some(n) = toks.get(j).filter(|n| n.kind == Kind::Word) {
                if n.is("DEPENDING") {
                    has_depending = true;
                    break;
                }
                if j > i + 2 && (n.area_a || n.is("ON")) {
                    break;
                }
                if let Some(idx) = resolve_unique(&n.up) {
                    targets.push(FlowEdge::Jump(idx));
                } else {
                    break;
                }
                j += 1;
            }
            if toks.get(j).is_some_and(|n| n.is("DEPENDING")) {
                has_depending = true;
            }
            edges.extend(targets);
            if !has_depending && cond_depth == 0 {
                falls_through = false;
            }
            i = j;
            continue;
        }

        if t.is("ALTER")
            && next.is_some_and(|n| n.kind == Kind::Word)
            && toks.get(i + 2).is_some_and(|n| n.is("TO"))
        {
            let mut j = i + 3;
            if toks.get(j).is_some_and(|n| n.is("PROCEED")) {
                j += 1;
                if toks.get(j).is_some_and(|n| n.is("TO")) {
                    j += 1;
                }
            }
            if let Some(tgt) = toks.get(j).filter(|n| n.kind == Kind::Word)
                && let Some(idx) = resolve_unique(&tgt.up)
            {
                edges.push(FlowEdge::Jump(idx));
            }
            i = j + 1;
            continue;
        }

        if ((t.is("STOP") && next.is_some_and(|n| n.is("RUN")))
            || t.is("GOBACK")
            || (t.is("EXIT") && next.is_some_and(|n| n.is("PROGRAM"))))
            && cond_depth == 0
        {
            falls_through = false;
        }

        i += 1;
    }

    while cics_cursor < cics_lines.len() {
        if cond_depth == 0 && !cond_lines.contains(&cics_lines[cics_cursor]) {
            falls_through = false;
        }
        cics_cursor += 1;
    }

    FlowResult {
        edges,
        falls_through,
    }
}

/// Read a COBOL source file through `guard` in one pass. Legacy non-UTF-8 bytes (often in comments)
/// decode lossily; binary and oversized files are refused.
fn read_cobol_source_lossy(guard: &GuardCtx, rel_path: &str) -> Result<String> {
    guard
        .read_lossy(rel_path)
        .map_err(|reason| anyhow::anyhow!("refused to read {rel_path}: {}", reason.code()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::MAX_SOURCE_FILE_BYTES;
    use crate::read::guard::GUARDED_READS;

    fn dead_names(src: &str) -> Vec<String> {
        let reps = analyze_cobol_source(src, "test.cbl");
        assert_eq!(reps.len(), 1);
        reps[0]
            .dead_candidates
            .iter()
            .map(|d| d.name.clone())
            .collect()
    }

    #[test]
    fn an_empty_report_says_the_analysis_is_cobol_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "pub fn f() {}\n").unwrap();
        let db = dir.path().join("graph.db");
        crate::index_parser(dir.path(), &db).unwrap();
        let out = serde_json::to_value(cobol_dead_candidates(&db, dir.path()).unwrap()).unwrap();
        assert_eq!(out["total_programs"], 0);
        assert!(
            out["note"].as_str().is_some_and(|n| n.contains("COBOL")),
            "{out}"
        );
    }

    #[test]
    fn perform_and_thru_ranges_mark_intermediate_paragraphs_reachable() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN-PARA.
           PERFORM STEP-A THRU STEP-C.
           STOP RUN.
       STEP-A.
           DISPLAY 'A'.
       STEP-B.
           DISPLAY 'B'.
       STEP-C.
           EXIT.
       DEAD-PARA.
           DISPLAY 'NEVER'.
";
        assert_eq!(dead_names(src), vec!["DEAD-PARA"]);
    }

    #[test]
    fn fall_through_stops_at_stop_run_goback_exit_program_and_unconditional_goto() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. FLOW.
       PROCEDURE DIVISION.
       ENTRY-PARA.
           DISPLAY '1'.
       FALL-THROUGH-1.
           EXIT.
       FALL-THROUGH-2.
           GO TO TARGET-PARA.
       DEAD-AFTER-GOTO.
           DISPLAY 'DEAD1'.
           GOBACK.
       TARGET-PARA.
           IF WS-FLAG = 'Y'
               GO TO COND-TARGET
           END-IF
           PERFORM SUB-PARA.
           GOBACK.
       DEAD-AFTER-GOBACK.
           DISPLAY 'DEAD2'.
           EXIT PROGRAM.
       COND-TARGET.
           STOP RUN.
       DEAD-AFTER-STOP-RUN.
           DISPLAY 'DEAD3'.
       SUB-PARA.
           DISPLAY 'SUB'.
";
        assert_eq!(
            dead_names(src),
            vec![
                "DEAD-AFTER-GOTO",
                "DEAD-AFTER-GOBACK",
                "DEAD-AFTER-STOP-RUN",
            ]
        );
    }

    #[test]
    fn go_to_depending_on_reaches_all_targets_and_falls_through() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEP.
       PROCEDURE DIVISION.
       MAIN-PARA.
           GO TO OPT-A OPT-B OPT-C DEPENDING ON WS-IDX.
       DEFAULT-FALLTHROUGH.
           STOP RUN.
       OPT-A.
           GOBACK.
       OPT-B.
           GOBACK.
       OPT-C.
           GOBACK.
       DEAD-OPT.
           GOBACK.
";
        assert_eq!(dead_names(src), vec!["DEAD-OPT"]);
    }

    #[test]
    fn section_perform_and_thru_section_cover_member_paragraphs() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. SECTEST.
       PROCEDURE DIVISION.
       MAIN SECTION.
       MAIN-START.
           PERFORM WORK-SEC.
           STOP RUN.
       WORK-SEC SECTION.
       WORK-1.
           DISPLAY '1'.
       WORK-2.
           EXIT.
       DEAD-SEC SECTION.
       DEAD-1.
           DISPLAY 'NO'.
";
        assert_eq!(dead_names(src), vec!["DEAD-SEC", "DEAD-1"]);
    }

    #[test]
    fn exec_cics_return_stops_fallthrough_and_handle_abend_marks_target() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. CICS1.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC CICS HANDLE ABEND LABEL(ABEND-RTN) END-EXEC.
           EXEC CICS RETURN END-EXEC.
       DEAD-PARA.
           DISPLAY 'DEAD'.
           EXEC CICS RETURN END-EXEC.
       ABEND-RTN.
           EXEC CICS ABEND ABCODE('ERR1') END-EXEC.
";
        assert_eq!(dead_names(src), vec!["DEAD-PARA"]);
    }

    #[test]
    fn declaratives_are_not_dead_and_main_starts_after_end_declaratives() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DECL.
       PROCEDURE DIVISION.
       DECLARATIVES.
       ERR-SEC SECTION.
           USE AFTER STANDARD ERROR PROCEDURE ON MY-FILE.
       ERR-PARA.
           DISPLAY 'ERR'.
       END DECLARATIVES.
       MAIN-PARA.
           STOP RUN.
       DEAD-PARA.
           DISPLAY 'DEAD'.
";
        assert_eq!(dead_names(src), vec!["DEAD-PARA"]);
    }

    #[test]
    fn workspace_reports_unreferenced_programs_as_unreferenced_in_these_sources() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("main.cbl"),
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAINPGM.
       PROCEDURE DIVISION.
       MAIN-PARA.
           CALL 'SUBPGM'.
           STOP RUN.
       UNUSED-IN-MAIN.
           DISPLAY 'DEAD'.
",
        )
        .unwrap();
        std::fs::write(
            repo.join("sub.cbl"),
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. SUBPGM.
       PROCEDURE DIVISION.
       SUB-PARA.
           GOBACK.
",
        )
        .unwrap();

        let db = dir.path().join("graph.db");
        crate::index(&repo, &db).unwrap();
        let rep = cobol_dead_candidates(&db, &repo).unwrap();

        assert_eq!(rep.total_programs, 2);
        assert_eq!(rep.unreferenced_programs, vec!["MAINPGM"]);
        assert_eq!(rep.total_dead_candidates, 1);

        let main_rep = rep
            .programs
            .iter()
            .find(|p| p.program == "MAINPGM")
            .unwrap();
        assert_eq!(main_rep.status, ProgramStatus::UnreferencedInTheseSources);
        assert_eq!(main_rep.status_label, "unreferenced in these sources");
        assert_eq!(main_rep.callers_count, 0);
        assert_eq!(
            main_rep
                .dead_candidates
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            vec!["UNUSED-IN-MAIN"]
        );

        let sub_rep = rep.programs.iter().find(|p| p.program == "SUBPGM").unwrap();
        assert_eq!(sub_rep.status, ProgramStatus::Referenced);
        assert_eq!(sub_rep.status_label, "referenced");
        assert_eq!(sub_rep.callers_count, 1);
        assert!(sub_rep.dead_candidates.is_empty());
    }

    #[test]
    fn workspace_counts_jcl_exec_pgm_callers_as_referenced() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("job.jcl"),
            "//DAILYJOB JOB 'DAILY',CLASS=A\n//STEP01   EXEC PGM=BATCHPGM\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("batch.cbl"),
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. BATCHPGM.
       PROCEDURE DIVISION.
       MAIN-PARA.
           STOP RUN.
       DEAD-IN-BATCH.
           DISPLAY 'DEAD'.
",
        )
        .unwrap();
        std::fs::write(
            repo.join("orphan.cbl"),
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. ORPHANPGM.
       PROCEDURE DIVISION.
       ONLY-PARA.
           GOBACK.
",
        )
        .unwrap();

        let db = dir.path().join("graph.db");
        crate::index(&repo, &db).unwrap();
        let rep = cobol_dead_candidates(&db, &repo).unwrap();

        assert_eq!(rep.total_programs, 2);
        assert_eq!(rep.unreferenced_programs, vec!["ORPHANPGM"]);

        let batch = rep
            .programs
            .iter()
            .find(|p| p.program == "BATCHPGM")
            .unwrap();
        assert_eq!(batch.status, ProgramStatus::Referenced);
        assert_eq!(batch.status_label, "referenced");
        assert_eq!(batch.callers_count, 1);
        assert_eq!(
            batch
                .dead_candidates
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            vec!["DEAD-IN-BATCH"]
        );

        let orphan = rep
            .programs
            .iter()
            .find(|p| p.program == "ORPHANPGM")
            .unwrap();
        assert_eq!(orphan.status, ProgramStatus::UnreferencedInTheseSources);
        assert_eq!(orphan.status_label, "unreferenced in these sources");
        assert_eq!(orphan.callers_count, 0);
    }

    #[test]
    fn lossy_cobol_read_accepts_non_utf8_within_limit_and_refuses_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        // Valid legacy COBOL with Latin-1 comment byte (0xE9).
        let mut latin1 = b"       IDENTIFICATION DIVISION.\n      * Comment caf".to_vec();
        latin1.push(0xE9);
        latin1.extend_from_slice(b"\n       PROGRAM-ID. LEGACY.\n");
        std::fs::write(repo.join("legacy.cbl"), &latin1).unwrap();

        let text = read_cobol_source_lossy(&GuardCtx::new(&repo), "legacy.cbl").unwrap();
        assert!(text.contains("PROGRAM-ID. LEGACY."));

        // Oversized non-UTF-8 file must be refused with file_too_large.
        let mut huge = vec![b'A'; (MAX_SOURCE_FILE_BYTES as usize) + 16];
        huge[0] = 0xFF;
        std::fs::write(repo.join("huge.cbl"), &huge).unwrap();

        let err = read_cobol_source_lossy(&GuardCtx::new(&repo), "huge.cbl").unwrap_err();
        assert!(
            err.to_string().contains("file_too_large"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn non_utf8_cobol_text_is_decoded_lossily_read_once_and_analyzed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        // Latin-1 comment byte (0xE9) makes the file invalid UTF-8.
        let mut latin1 = b"       IDENTIFICATION DIVISION.\n      * Comment caf".to_vec();
        latin1.push(0xE9);
        latin1.extend_from_slice(
            b"\n       PROGRAM-ID. LEGACY.
       PROCEDURE DIVISION.
       MAIN-PARA.
           STOP RUN.
       DEAD-PARA.
           DISPLAY 'DEAD'.
",
        );
        std::fs::write(repo.join("legacy.cbl"), &latin1).unwrap();

        let text = read_cobol_source_lossy(&GuardCtx::new(&repo), "legacy.cbl").unwrap();
        assert!(text.contains("Comment caf\u{FFFD}"));

        let db = dir.path().join("graph.db");
        crate::index(&repo, &db).unwrap();
        GUARDED_READS.with_borrow_mut(Vec::clear);
        let rep = cobol_dead_candidates(&db, &repo).unwrap();

        assert_eq!(GUARDED_READS.with_borrow(Clone::clone), vec!["legacy.cbl"]);
        assert_eq!(rep.total_programs, 1);
        assert_eq!(
            rep.programs[0]
                .dead_candidates
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            vec!["DEAD-PARA"]
        );
    }

    #[test]
    fn binary_cobol_and_copybook_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let guard = GuardCtx::new(dir.path());

        for name in ["blob.cbl", "blob.cpy"] {
            // A NUL byte plus bytes that are not valid UTF-8.
            std::fs::write(
                dir.path().join(name),
                b"       PROGRAM-ID. BLOB.\n\0\xFF\xFE",
            )
            .unwrap();

            let err = read_cobol_source_lossy(&guard, name).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("refused to read {name}: binary_file")
            );
        }
    }

    #[test]
    fn unresolved_perform_does_not_corrupt_cond_depth() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. TESTUNRES.
       PROCEDURE DIVISION.
       MAIN-PARA.
           PERFORM EXTERNAL-COPYBOOK-PARA.
           STOP RUN.
       DEAD-PARA.
           DISPLAY \"DEAD\".
           STOP RUN.
";
        let reports = analyze_cobol_source(src, "testunres.cbl");
        let dead: Vec<&str> = reports[0]
            .dead_candidates
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            dead.contains(&"DEAD-PARA"),
            "DEAD-PARA should be dead after STOP RUN, got {dead:?}"
        );
    }

    #[test]
    fn same_line_if_exec_cics_return_end_if_allows_fallthrough() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. TESTCICS.
       PROCEDURE DIVISION.
       MAIN-PARA.
           IF ERR-FLAG EXEC CICS RETURN END-EXEC END-IF
           PERFORM LIVE-PARA.
           STOP RUN.
       LIVE-PARA.
           DISPLAY \"LIVE\".
           STOP RUN.
";
        let reports = analyze_cobol_source(src, "testcics.cbl");
        let dead: Vec<&str> = reports[0]
            .dead_candidates
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(
            !dead.contains(&"LIVE-PARA"),
            "LIVE-PARA should be reachable after conditional CICS RETURN, got {dead:?}"
        );
    }

    #[test]
    fn cics_handle_abend_label_allows_fallthrough_and_reaches_label() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. TESTHNDL.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC CICS HANDLE ABEND LABEL(ABEND-RTN) END-EXEC.
       NEXT-PARA.
           DISPLAY \"NEXT\".
           STOP RUN.
       ABEND-RTN.
           DISPLAY \"ABEND\".
           STOP RUN.
       DEAD-PARA.
           DISPLAY \"DEAD\".
           STOP RUN.
";
        let dead = dead_names(src);
        assert!(
            !dead.contains(&"NEXT-PARA".to_string()),
            "NEXT-PARA must be reachable by fall-through after HANDLE ABEND LABEL, got {dead:?}"
        );
        assert!(
            !dead.contains(&"ABEND-RTN".to_string()),
            "ABEND-RTN must be reachable via HANDLE ABEND LABEL, got {dead:?}"
        );
        assert!(
            dead.contains(&"DEAD-PARA".to_string()),
            "DEAD-PARA after STOP RUN must still be dead, got {dead:?}"
        );
    }

    #[test]
    fn expanding_perform_thru_ranges_bound_bfs_and_fail_safe() {
        let n = 300;
        let mut src = String::from(
            "       IDENTIFICATION DIVISION.\n\
             \x20      PROGRAM-ID. BIGTHRU.\n\
             \x20      PROCEDURE DIVISION.\n\
             \x20      MAIN-PARA.\n",
        );
        for i in 1..=n {
            src.push_str(&format!("           PERFORM P001 THRU P{i:03}.\n"));
        }
        src.push_str("           STOP RUN.\n");
        for i in 1..=n {
            src.push_str(&format!(
                "       P{i:03}.\n\
                 \x20          IF WS-F = 'Y' GO TO P001 END-IF.\n\
                 \x20          EXIT.\n"
            ));
        }
        src.push_str("           STOP RUN.\n");
        src.push_str(
            "       DEAD-PARA.\n\
             \x20          DISPLAY 'NEVER'.\n",
        );
        let dead = dead_names(&src);
        for i in 1..=n {
            let p = format!("P{i:03}");
            assert!(!dead.contains(&p), "{p} must not be reported dead");
        }
        assert!(!dead.contains(&"MAIN-PARA".to_string()));
        assert!(dead.is_empty() || dead == vec!["DEAD-PARA"]);
    }
}
