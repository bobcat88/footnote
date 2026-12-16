//! COBOL: a line scanner, not a grammar (#289). The one tree-sitter COBOL grammar costs about 13 MB of binary and still leaves
//! error nodes on real programs; the facts the graph needs (programs, sections, paragraphs, `PERFORM`, `GO TO`, `CALL 'lit'`)
//! come out of a token pass over the source, so the language adds no binary weight.
//!
//! What is read: fixed format (columns 1-6 and 73 on are dropped, column 7 is the indicator: `*` and `/` comment, `D` debug
//! line, `-` continuation, paragraph and section names start in area A, columns 8-11) and free format (`>>SOURCE FORMAT IS FREE`,
//! or taken from the layout when a file has no directive; a label is then the one-word sentence `NAME.` or `NAME SECTION.`).
//! `EXEC .. END-EXEC` blocks (CICS, SQL, DLI) are skipped, never read, except `EXEC SQL INCLUDE name END-EXEC`, which reads as a
//! `COPY name`. Not read: data items, dynamic `CALL identifier`.
//!
//! Definitions: a program (`PROGRAM-ID`), and each section and paragraph of its procedure division, as flat spans (a label runs
//! to the next one), as a cross-reference listing gives them. Calls: `PERFORM name`, `GO TO name ..` and `CALL 'literal'`. The
//! end of `PERFORM a THRU b` is not linked: a listing records it as a reference, not a call. The linking is `target`, called
//! from `link_calls` (`ts/link.rs`).
//!
//! Copybooks (#290): `COPY name [OF|IN library] [REPLACING ..]` and `EXEC SQL INCLUDE name END-EXEC` are calls to the copybook
//! (qualifier `COPY`, the library in `within`), and a file that is a copybook defines one `type` named by its file stem, so
//! "who includes this copybook" is the callers of that definition and `file_dependents` lists the including files. A name with
//! no file in the project, or with several and no way to tell, stays unresolved: never guessed.
use super::{Call, Def, FileFacts, Link};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// What a call qualifier holds for a `CALL 'literal'` (a reserved word, so no program is called that).
const CALL: &str = "CALL";

/// What a call qualifier holds for `EXEC CICS LINK|XCTL|START PROGRAM('literal')` (a reserved word, not a program name).
const CICS_CALL: &str = "CICS_CALL";

/// What a dynamic COBOL call resolved from intra-program literal assignments holds in `Call.qualifier` (#292).
const PROPAGATED_CALL: &str = "PROPAGATED_CALL";

/// What an unresolved dynamic COBOL `CALL var` or `EXEC CICS LINK|XCTL|START PROGRAM(var)` holds in `Call.qualifier` (#292).
const DYNAMIC_UNRESOLVED: &str = "DYNAMIC_UNRESOLVED";

/// What a copybook call's qualifier holds (a reserved word, so no program is named that).
const COPY: &str = "COPY";

/// The signature prefix that marks the definition standing for a copybook file.
const COPYBOOK_SIG: &str = "COPYBOOK ";

/// The signature prefix that marks a program among the definitions (a label's signature is `NAME.` or `NAME SECTION.`).
pub(crate) const PROGRAM_SIG: &str = "PROGRAM-ID. ";

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Word,
    Lit,
    CicsProgLit,
    CicsProgVar,
    Period,
    Other,
}

pub(crate) struct Tok {
    pub(crate) kind: Kind,
    /// The word as written, or a literal's text without its quotes.
    pub(crate) raw: String,
    /// `raw` in upper case (words only).
    pub(crate) up: String,
    pub(crate) row: i32,
    pub(crate) col: i32,
    pub(crate) end: i32,
    /// First token of its line, and starting in area A (columns 8-11) of a fixed-format line.
    pub(crate) area_a: bool,
    /// Read as free format.
    pub(crate) free: bool,
}

impl Tok {
    pub(crate) fn is(&self, w: &str) -> bool {
        self.kind == Kind::Word && self.up == w
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

/// A line's chars with tabs spread to the next multiple of 8 columns.
fn expand(line: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(line.len());
    for c in line.chars() {
        if c == '\t' {
            out.push(' ');
            while out.len() % 8 != 0 {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Free format when a file says so (`>>SOURCE FORMAT IS FREE`), else when a tenth of its lines break the fixed layout (a
/// seventh column that is not blank, `*`, `/`, `-`, `D` or `$`).
fn starts_free(lines: &[Vec<char>]) -> bool {
    let mut seen = 0;
    let mut broken = 0;
    for l in lines.iter().take(2000) {
        let t: String = l.iter().collect();
        let t = t.trim();
        if let Some(d) = t.strip_prefix(">>") {
            let d = d.to_ascii_uppercase();
            if d.contains("SOURCE") {
                return d.contains("FREE");
            }
        }
        if t.is_empty() {
            continue;
        }
        seen += 1;
        if l.len() > 6 && !" */-dD$".contains(l[6]) {
            broken += 1;
        }
    }
    broken >= 2 && broken * 10 > seen
}

/// One `EXEC CICS ... END-EXEC` or `EXEC SQL ... END-EXEC` block extracted for I/O mapping.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecKind {
    Cics,
    Sql,
}

/// Token inside an `EXEC ... END-EXEC` block (`io_map` consumer).
pub(crate) struct ExecTok {
    pub(crate) is_word: bool,
    pub(crate) is_other: bool,
    pub(crate) raw: String,
    pub(crate) up: String,
}

/// Tokens and 1-based line span of one `EXEC CICS` / `EXEC SQL` block.
pub(crate) struct ExecBlock {
    pub(crate) kind: ExecKind,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) toks: Vec<ExecTok>,
}

/// Extract all `EXEC CICS` and `EXEC SQL` blocks from a COBOL source file using the lexer's fixed/free rules.
pub(crate) fn exec_blocks(text: &str) -> Vec<ExecBlock> {
    let mut blocks = Vec::new();
    let _ = tokens_inner(text, Some(&mut blocks));
    blocks
}

/// The tokens of a source file, comments, `EXEC` blocks and continuation lines handled.
pub(crate) fn tokens(text: &str) -> (Vec<Tok>, i32) {
    tokens_inner(text, None)
}

fn tokens_inner(text: &str, mut blocks: Option<&mut Vec<ExecBlock>>) -> (Vec<Tok>, i32) {
    let lines: Vec<Vec<char>> = text.lines().map(expand).collect();
    let mut free = starts_free(&lines);
    let mut out: Vec<Tok> = Vec::new();
    // A literal left open at a line's end, to be continued by a `-` line in fixed format.
    let mut open: Option<(char, Tok)> = None;
    let mut exec = Exec::default();
    for (row, l) in lines.iter().enumerate() {
        let row = row as i32;
        let line: String = l.iter().collect();
        let trimmed = line.trim_start();
        if let Some(d) = trimmed.strip_prefix(">>") {
            let d = d.to_ascii_uppercase();
            if d.contains("SOURCE") {
                free = d.contains("FREE");
            }
            continue;
        }
        let (start, cont) = if free {
            if trimmed.starts_with("*>") {
                continue;
            }
            (0, false)
        } else {
            if l.len() < 7 {
                continue;
            }
            match l[6] {
                '*' | '/' | 'D' | 'd' | '$' => continue,
                '-' => (7, true),
                _ => (7, false),
            }
        };
        let end = if free { l.len() } else { l.len().min(72) };
        let mut i = start;
        // A continuation line resumes the open literal after its own opening quote.
        let mut lit: Option<(char, Tok)> = None;
        if cont {
            if let Some((q, t)) = open.take() {
                while i < end && l[i] == ' ' {
                    i += 1;
                }
                if i < end && l[i] == q {
                    i += 1;
                    lit = Some((q, t));
                } else {
                    push(&mut out, t, &mut exec, blocks.as_deref_mut());
                }
            }
        } else if let Some((_, t)) = open.take() {
            push(&mut out, t, &mut exec, blocks.as_deref_mut());
        }
        let mut first = !cont && lit.is_none();
        while i < end {
            if let Some((q, mut t)) = lit.take() {
                // Inside a literal: up to the closing quote (a doubled quote is one quote of the text).
                loop {
                    if i >= end {
                        t.end = end as i32;
                        open = Some((q, t));
                        break;
                    }
                    if l[i] == q {
                        if i + 1 < end && l[i + 1] == q {
                            t.raw.push(q);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        t.end = i as i32;
                        push(&mut out, t, &mut exec, blocks.as_deref_mut());
                        break;
                    }
                    t.raw.push(l[i]);
                    i += 1;
                }
                continue;
            }
            let c = l[i];
            if c == ' ' {
                i += 1;
                continue;
            }
            // `*>` starts a comment that runs to the end of the line, in either format.
            if c == '*' && i + 1 < end && l[i + 1] == '>' {
                break;
            }
            // `--` starts an inline DB2 comment inside `EXEC SQL ... END-EXEC`.
            if exec.on
                && exec.words.first().is_some_and(|w| w.up.starts_with("SQL"))
                && c == '-'
                && i + 1 < end
                && l[i + 1] == '-'
            {
                break;
            }
            let area_a = first && !free && (7..=10).contains(&i);
            first = false;
            let mut t = Tok {
                kind: Kind::Other,
                raw: String::new(),
                up: String::new(),
                row,
                col: i as i32,
                end: i as i32 + 1,
                area_a,
                free,
            };
            if c == '\'' || c == '"' {
                t.kind = Kind::Lit;
                i += 1;
                lit = Some((c, t));
                continue;
            }
            if is_word_char(c) {
                let s = i;
                while i < end
                    && (is_word_char(l[i])
                        // `1.5`: a point between digits is part of the number.
                        || (l[i] == '.'
                            && i > s
                            && l[i - 1].is_ascii_digit()
                            && i + 1 < end
                            && l[i + 1].is_ascii_digit()))
                {
                    i += 1;
                }
                t.kind = Kind::Word;
                t.raw = l[s..i].iter().collect();
                t.up = t.raw.to_uppercase();
                t.end = i as i32;
            } else if c == '.' && (i + 1 >= end || l[i + 1] == ' ') {
                t.kind = Kind::Period;
                t.raw = ".".into();
                t.up = ".".into();
                i += 1;
            } else {
                t.raw = c.to_string();
                t.up = t.raw.clone();
                i += 1;
            }
            push(&mut out, t, &mut exec, blocks.as_deref_mut());
        }
        if let Some((q, t)) = lit.take() {
            open = Some((q, t));
        }
    }
    if let Some((_, t)) = open.take() {
        out.push(t);
    }
    (out, lines.len() as i32)
}

/// Where the token pass is relative to an `EXEC .. END-EXEC` block, and the tokens read inside it.
#[derive(Default)]
struct Exec {
    on: bool,
    start_row: i32,
    words: Vec<Tok>,
}

/// Emit calls or copybooks implied by one `EXEC ... END-EXEC` block and optionally record it for `io_map`.
fn finish_exec(
    out: &mut Vec<Tok>,
    exec: &mut Exec,
    blocks: Option<&mut Vec<ExecBlock>>,
    end_row: i32,
) {
    let words = std::mem::take(&mut exec.words);
    if let Some(dest) = blocks
        && let Some(first) = words.first().filter(|w| w.kind == Kind::Word)
    {
        let kind = if first.up == "CICS" {
            Some(ExecKind::Cics)
        } else if first.up.starts_with("SQL") {
            Some(ExecKind::Sql)
        } else {
            None
        };
        if let Some(kind) = kind {
            let toks = words
                .iter()
                .skip(1)
                .map(|w| ExecTok {
                    is_word: w.kind == Kind::Word,
                    is_other: matches!(w.kind, Kind::Other | Kind::Period),
                    raw: w.raw.clone(),
                    up: if w.kind == Kind::Lit {
                        w.raw.trim().to_uppercase()
                    } else {
                        w.up.clone()
                    },
                })
                .collect();
            dest.push(ExecBlock {
                kind,
                start_line: (exec.start_row.max(0) as usize) + 1,
                end_line: (end_row.max(exec.start_row).max(0) as usize) + 1,
                toks,
            });
        }
    }
    if let [sql, inc, name] = words.as_slice()
        && sql.kind == Kind::Word
        && sql.up.starts_with("SQL")
        && inc.is("INCLUDE")
        && matches!(name.kind, Kind::Word | Kind::Lit)
    {
        out.push(Tok {
            kind: Kind::Word,
            raw: COPY.into(),
            up: COPY.into(),
            row: name.row,
            col: name.col,
            end: name.col,
            area_a: false,
            free: name.free,
        });
        out.push(Tok {
            kind: name.kind,
            raw: name.raw.clone(),
            up: name.up.clone(),
            row: name.row,
            col: name.col,
            end: name.end,
            area_a: name.area_a,
            free: name.free,
        });
        return;
    }
    // `EXEC CICS LINK|XCTL|START ... PROGRAM('TARGET')`: literal program transfer (#291).
    if words.first().is_some_and(|w| w.is("CICS"))
        && words.get(1).is_some_and(|w| {
            w.kind == Kind::Word && matches!(w.up.as_str(), "LINK" | "XCTL" | "START")
        })
    {
        let mut k = 2;
        while k + 2 < words.len() {
            if words[k].is("PROGRAM") && words[k + 1].kind == Kind::Other && words[k + 1].raw == "("
            {
                let mut depth = 1usize;
                let mut close = None;
                for (m, tok) in words.iter().enumerate().skip(k + 2) {
                    if tok.kind == Kind::Other {
                        if tok.raw == "(" {
                            depth += 1;
                        } else if tok.raw == ")" {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(m);
                                break;
                            }
                        }
                    }
                }
                if let Some(end_idx) = close {
                    let inner = &words[k + 2..end_idx];
                    if let [lit] = inner
                        && lit.kind == Kind::Lit
                    {
                        let name = lit.raw.trim().to_uppercase();
                        if !name.is_empty() {
                            out.push(Tok {
                                kind: Kind::CicsProgLit,
                                raw: name.clone(),
                                up: name,
                                row: lit.row,
                                col: lit.col,
                                end: lit.end,
                                area_a: false,
                                free: lit.free,
                            });
                        }
                    } else if let (Some(first), Some(last)) = (inner.first(), inner.last()) {
                        let var = expr_text(inner);
                        if !var.is_empty() {
                            out.push(Tok {
                                kind: Kind::CicsProgVar,
                                raw: var.clone(),
                                up: var,
                                row: first.row,
                                col: first.col,
                                end: if first.row == last.row {
                                    last.end
                                } else {
                                    first.end
                                },
                                area_a: false,
                                free: first.free,
                            });
                        }
                    }
                    k = end_idx + 1;
                    continue;
                }
            }
            k += 1;
        }
    }
}

/// Whether a literal looks like a valid COBOL program name rather than a message string.
fn is_prog_lit(raw: &str) -> bool {
    let t = raw.trim();
    !t.is_empty() && t.len() <= 32 && t.chars().all(is_word_char)
}

/// Reconstruct an uppercase COBOL expression inside balanced `PROGRAM(...)` parentheses (#292).
fn expr_text(toks: &[Tok]) -> String {
    let mut out = String::new();
    for t in toks {
        let s = if t.kind == Kind::Lit {
            t.raw.trim().to_uppercase()
        } else {
            t.up.trim().to_string()
        };
        if s.is_empty() {
            continue;
        }
        if t.kind == Kind::Other || out.ends_with('(') || out.ends_with('.') || out.is_empty() {
            out.push_str(&s);
        } else {
            out.push(' ');
            out.push_str(&s);
        }
    }
    out
}

/// Keep tokens outside `EXEC ... END-EXEC` blocks; inside them extract `EXEC SQL INCLUDE` copybooks and `EXEC CICS` program transfers.
fn push(out: &mut Vec<Tok>, t: Tok, exec: &mut Exec, blocks: Option<&mut Vec<ExecBlock>>) {
    let cap = if blocks.is_some() { 1024 } else { 128 };
    if t.kind == Kind::Word {
        if exec.on {
            if t.up == "END-EXEC" {
                exec.on = false;
                let end_row = t.row;
                finish_exec(out, exec, blocks, end_row);
            } else if exec.words.len() < cap {
                exec.words.push(t);
            }
            return;
        }
        if t.up == "EXEC" {
            exec.on = true;
            exec.start_row = t.row;
            exec.words.clear();
            return;
        }
    } else if exec.on {
        let keep = if blocks.is_some() {
            matches!(t.kind, Kind::Lit | Kind::Other | Kind::Period)
        } else {
            t.kind == Kind::Lit || (t.kind == Kind::Other && matches!(t.raw.as_str(), "(" | ")"))
        };
        if keep && exec.words.len() < cap {
            exec.words.push(t);
        }
        return;
    }
    out.push(t);
}

/// Words a sentence of one word can be without being a paragraph name.
pub(crate) fn statement_word(up: &str) -> bool {
    // A scope terminator by name: `END-PROGRAM` and `End-Program` are legal paragraph names (CICS GenApp).
    matches!(
        up,
        "END-ACCEPT"
            | "END-ADD"
            | "END-CALL"
            | "END-COMPUTE"
            | "END-DELETE"
            | "END-DISPLAY"
            | "END-DIVIDE"
            | "END-EVALUATE"
            | "END-EXEC"
            | "END-IF"
            | "END-JSON"
            | "END-MULTIPLY"
            | "END-PERFORM"
            | "END-READ"
            | "END-RECEIVE"
            | "END-RETURN"
            | "END-REWRITE"
            | "END-SEARCH"
            | "END-SEND"
            | "END-START"
            | "END-STRING"
            | "END-SUBTRACT"
            | "END-UNSTRING"
            | "END-WRITE"
            | "END-XML"
    ) || matches!(
        up,
        "EXIT" | "GOBACK" | "CONTINUE" | "DECLARATIVES" | "DIVISION" | "SECTION" | "ELSE" | "STOP"
    )
}

/// Words that follow `PERFORM` without naming a paragraph.
pub(crate) fn perform_clause(up: &str) -> bool {
    matches!(
        up,
        "UNTIL" | "VARYING" | "WITH" | "TEST" | "FOREVER" | "AFTER"
    ) || up.chars().all(|c| c.is_ascii_digit())
}

fn is_figurative_or_nonvar(up: &str) -> bool {
    matches!(
        up,
        "SPACE"
            | "SPACES"
            | "ZERO"
            | "ZEROS"
            | "ZEROES"
            | "HIGH-VALUE"
            | "HIGH-VALUES"
            | "LOW-VALUE"
            | "LOW-VALUES"
            | "QUOTE"
            | "QUOTES"
            | "NULL"
            | "NULLS"
            | "ALL"
            | "FUNCTION"
    )
}

fn is_move_stop_word(up: &str) -> bool {
    statement_word(up)
        || matches!(
            up,
            "IF" | "THEN"
                | "EVALUATE"
                | "WHEN"
                | "OTHER"
                | "PERFORM"
                | "MOVE"
                | "CALL"
                | "GO"
                | "SET"
                | "EXEC"
                | "ADD"
                | "SUBTRACT"
                | "MULTIPLY"
                | "DIVIDE"
                | "COMPUTE"
                | "INITIALIZE"
                | "DISPLAY"
                | "ACCEPT"
                | "RETURN"
                | "READ"
                | "WRITE"
                | "REWRITE"
                | "DELETE"
                | "START"
                | "OPEN"
                | "CLOSE"
                | "INSPECT"
                | "STRING"
                | "UNSTRING"
                | "SEARCH"
                | "COPY"
                | "REDEFINES"
        )
}

fn is_call_keyword(up: &str) -> bool {
    matches!(
        up,
        "PROGRAM"
            | "USING"
            | "RETURNING"
            | "GIVING"
            | "ON"
            | "NOT"
            | "END-CALL"
            | "OVERFLOW"
            | "EXCEPTION"
    )
}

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

fn is_data_clause_keyword(up: &str) -> bool {
    matches!(
        up,
        "PIC"
            | "PICTURE"
            | "REDEFINES"
            | "OCCURS"
            | "VALUE"
            | "VALUES"
            | "USAGE"
            | "COMP"
            | "COMP-1"
            | "COMP-2"
            | "COMP-3"
            | "COMP-4"
            | "COMP-5"
            | "COMPUTATIONAL"
            | "COMPUTATIONAL-1"
            | "COMPUTATIONAL-2"
            | "COMPUTATIONAL-3"
            | "COMPUTATIONAL-4"
            | "COMPUTATIONAL-5"
            | "BINARY"
            | "PACKED-DECIMAL"
            | "DISPLAY"
            | "POINTER"
            | "PROCEDURE-POINTER"
            | "FUNCTION-POINTER"
            | "INDEX"
            | "SIGN"
            | "SYNCHRONIZED"
            | "SYNC"
            | "JUSTIFIED"
            | "JUST"
            | "BLANK"
            | "EXTERNAL"
            | "GLOBAL"
            | "RENAMES"
            | "DEPENDING"
            | "INDEXED"
            | "ASCENDING"
            | "DESCENDING"
            | "KEY"
            | "THRU"
            | "THROUGH"
            | "IS"
            | "ARE"
            | "TIMES"
            | "TO"
            | "ON"
    )
}

fn is_number_word(up: &str) -> bool {
    !up.is_empty()
        && up
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'))
        && up.chars().any(|c| c.is_ascii_digit())
}

fn is_non_field_word(up: &str) -> bool {
    is_number_word(up)
        || is_figurative_or_nonvar(up)
        || is_move_stop_word(up)
        || matches!(
            up,
            "AND"
                | "OR"
                | "NOT"
                | "IS"
                | "ARE"
                | "EQUAL"
                | "EQUALS"
                | "GREATER"
                | "LESS"
                | "THAN"
                | "TO"
                | "FROM"
                | "BY"
                | "GIVING"
                | "ROUNDED"
                | "REMAINDER"
                | "INTO"
                | "OF"
                | "IN"
                | "ON"
                | "SIZE"
                | "ERROR"
                | "NUMERIC"
                | "ALPHABETIC"
                | "ALPHABETIC-LOWER"
                | "ALPHABETIC-UPPER"
                | "POSITIVE"
                | "NEGATIVE"
                | "TRUE"
                | "FALSE"
                | "CLASS"
                | "DBCS"
                | "KANJI"
                | "OMITTED"
                | "CORR"
                | "CORRESPONDING"
                | "NEXT"
                | "SENTENCE"
                | "AT"
                | "END"
                | "INVALID"
                | "KEY"
                | "RECORD"
                | "PREVIOUS"
                | "WITH"
                | "NO"
                | "LOCK"
                | "ADVANCING"
                | "BEFORE"
                | "AFTER"
                | "UPON"
        )
}

struct DataItem {
    up: String,
    children: Vec<usize>,
}

#[derive(Default)]
struct ProgState {
    lits: HashMap<String, HashSet<String>>,
    var_moves: Vec<(String, String)>,
    data_items: Vec<DataItem>,
    data_by_name: HashMap<String, Vec<usize>>,
    group_stack: Vec<(u8, Option<usize>)>,
}

struct DynPending {
    state_idx: usize,
    var: String,
    row: i32,
    col: i32,
    end: i32,
}

fn skip_qualification(toks: &[Tok], mut j: usize) -> usize {
    while toks.get(j).is_some_and(|x| x.is("OF") || x.is("IN"))
        && toks.get(j + 1).is_some_and(|x| x.kind == Kind::Word)
    {
        j += 2;
    }
    j
}

fn balanced_parens_end(toks: &[Tok], open_idx: usize) -> Option<usize> {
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

enum MoveSrc {
    Lit(String),
    Var(String),
}

fn collect_move(toks: &[Tok], st: &mut ProgState) {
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

fn new_def(name: &str, sig: String, tok: &Tok, owner: Option<String>) -> Def {
    Def {
        name: name.to_string(),
        kind: "function",
        file: 0,
        range: [tok.row, tok.col, tok.row, tok.end],
        span: [tok.row, tok.col, tok.row, 1000],
        signature: sig,
        owner,
        ret: None,
        arity: None,
        is_test: false,
        ctor: false,
        class: false,
        qualified_owner: false,
        variant: false,
        link: Link::default(),
        decl: false,
        min_args: None,
        overload: String::new(),
        ns: String::new(),
    }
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

/// A file name's stem and its extension in lower case, from a path with `/` or `\` (`app/cpy/CVACT01Y.CPY` is `CVACT01Y`, `cpy`).
fn stem_ext(path: &str) -> (&str, String) {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext.to_ascii_lowercase()),
        _ => (name, String::new()),
    }
}

/// Everything a COBOL file defines or calls, into `out`. `path` is the file's path, for its copybook name and its extension.
pub(super) fn extract(src: &[u8], path: &str, out: &mut FileFacts) {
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
                        // The enclosing program's open label ends where a nested program begins.
                        let at = progs[top].label.take();
                        close(&mut out.defs, at, t.row - 1);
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
                        out.calls.push(Call {
                            name: n.raw.trim().to_string(),
                            qualifier: COPY.into(),
                            member: false,
                            recv: None,
                            args: None,
                            within,
                            file: 0,
                            range: [n.row, n.col, n.row, n.end],
                            in_macro: false,
                            is_new: false,
                            module_alias: None,
                            decl: false,
                            ns: String::new(),
                        });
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
    if !stem.is_empty() && (matches!(ext.as_str(), "cpy" | "copy") || !has_program) {
        let at = Tok {
            kind: Kind::Word,
            raw: stem.to_string(),
            up: stem.to_uppercase(),
            row: 0,
            col: 0,
            end: stem.chars().count() as i32,
            area_a: false,
            free: false,
        };
        let mut d = new_def(stem, format!("{COPYBOOK_SIG}{stem}"), &at, None);
        d.kind = "type";
        d.span = [0, 0, last_row, 1000];
        out.defs.push(d);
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
        out.calls.push(Call {
            name: c.name,
            qualifier: c.qualifier,
            member: false,
            recv: None,
            args: None,
            within: Vec::new(),
            file: 0,
            range: [c.row, c.col, c.row, c.end],
            in_macro: false,
            is_new: false,
            module_alias: None,
            decl: false,
            ns: String::new(),
        });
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
                out.calls.push(Call {
                    name: tgt,
                    qualifier: PROPAGATED_CALL.into(),
                    member: false,
                    recv: None,
                    args: None,
                    within: Vec::new(),
                    file: 0,
                    range: [dc.row, dc.col, dc.row, dc.end],
                    in_macro: false,
                    is_new: false,
                    module_alias: None,
                    decl: false,
                    ns: String::new(),
                });
            }
        } else {
            out.calls.push(Call {
                name: format!("dynamic:{}", dc.var),
                qualifier: DYNAMIC_UNRESOLVED.into(),
                member: false,
                recv: None,
                args: None,
                within: Vec::new(),
                file: 0,
                range: [dc.row, dc.col, dc.row, dc.end],
                in_macro: false,
                is_new: false,
                module_alias: None,
                decl: false,
                ns: String::new(),
            });
        }
    }
}

fn format_pic_tokens(toks: &[Tok]) -> String {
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

fn parse_data_item(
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
    let name_tok = toks
        .get(1)
        .filter(|n| n.kind == Kind::Word && !n.is("FILLER") && !is_data_clause_keyword(&n.up));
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

fn emit_subscript_reads(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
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
fn parse_field_ref<'a>(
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

fn collect_descendants(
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

fn collect_move_refs(toks: &[Tok], st: &ProgState, prog: &str, refs: &mut Vec<FieldRef>) {
    let Some(first) = toks.get(1) else {
        return;
    };
    if first.is("CORR") || first.is("CORRESPONDING") {
        let Some(src_tok) = toks.get(2).filter(|t| t.kind == Kind::Word) else {
            return;
        };
        let mut j = skip_qualification(toks, 3);
        if !toks.get(j).is_some_and(|x| x.is("TO")) {
            return;
        }
        j = j.saturating_add(1);
        let Some(dst_tok) = toks.get(j).filter(|t| t.kind == Kind::Word) else {
            return;
        };
        let Some(src_idx) = st
            .data_by_name
            .get(&src_tok.up)
            .and_then(|v| v.first().copied())
        else {
            return;
        };
        let Some(dst_idx) = st
            .data_by_name
            .get(&dst_tok.up)
            .and_then(|v| v.first().copied())
        else {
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

fn is_stmt_end(toks: &[Tok], j: usize) -> bool {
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

fn collect_expr_reads(toks: &[Tok], mut j: usize, prog: &str, refs: &mut Vec<FieldRef>) {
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

fn collect_compute_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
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

fn collect_add_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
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
                if !has_giving {
                    let _ = parse_field_ref(toks, j, prog, FieldRefKind::Write, refs);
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

fn collect_if_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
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

fn collect_read_refs(toks: &[Tok], prog: &str, refs: &mut Vec<FieldRef>) {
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

/// What the tokens from a candidate name on make of it: 1 for `NAME .`, 2 for `NAME SECTION [n] .`, else `None`. The number is
/// how many tokens the label takes.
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

/// The programs, labels, copybooks and data items of a project, by upper-case name.
pub(super) struct Index {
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
    /// File -> upper-case copybook names `COPY`'d by this file.
    copied_by: HashMap<usize, Vec<String>>,
}

impl Index {
    /// Look up a unique COBOL `PROGRAM-ID` definition by upper-case name.
    pub(super) fn program(&self, name: &str) -> Option<usize> {
        match self.programs.get(&name.to_uppercase())?.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }

    /// Look up a unique COBOL copybook definition by upper-case stem.
    pub(super) fn copybook(&self, name: &str) -> Option<usize> {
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

pub(super) fn index<'a>(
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
    let mut stands: HashMap<usize, (usize, bool)> = HashMap::new();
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
                stands.entry(d.file).or_insert((i, false));
            }
            None if d.signature.starts_with(COPYBOOK_SIG) => {
                stands.insert(d.file, (i, true));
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
            ix.copied_by.entry(c.file).or_default().push(stem);
        }
    }
    for (file, (def, _)) in stands {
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
                ext: matches!(ext.as_str(), "cpy" | "copy"),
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
pub(super) fn target(c: &Call, ix: &Index) -> Option<(usize, &'static str)> {
    if c.qualifier == COPY {
        let all = copybook_files(&c.name, ix);
        let mut found: Vec<&Copybook> = all.iter().filter(|x| x.file != c.file).collect();
        if let Some(lib) = c.within.first() {
            let lib = lib.rsplit(['/', '\\']).next().unwrap_or(lib);
            let named: Vec<&Copybook> = found
                .iter()
                .copied()
                .filter(|x| x.dirs.iter().any(|d| d == lib))
                .collect();
            if !named.is_empty() {
                found = named;
            }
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
pub(super) fn target_field(r: &FieldRef, ix: &Index) -> Option<usize> {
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
    if let Some(copies) = ix.copied_by.get(&r.file) {
        let mut cands = Vec::new();
        for stem in copies {
            if let Some(cbs) = ix.copybooks.get(stem) {
                for cb in cbs {
                    if let Some(items) = ix.copybook_items.get(&(cb.file, r.name.clone())) {
                        cands.extend(items.iter().copied());
                    }
                }
            }
        }
        if let Some(one) = pick_field_candidate(&cands, r.within.as_deref(), ix) {
            return Some(one);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(src: &str, ext: &str) -> FileFacts {
        let mut f = FileFacts::default();
        extract(src.as_bytes(), &format!("src/demo.{ext}"), &mut f);
        f
    }

    /// The program, section and paragraph definitions (the copybook definition of a file is `copybook_def`).
    fn names(f: &FileFacts) -> Vec<String> {
        f.defs
            .iter()
            .filter(|d| !d.signature.starts_with(COPYBOOK_SIG) && d.kind != "value")
            .map(|d| d.name.clone())
            .collect()
    }

    fn calls(f: &FileFacts) -> Vec<(String, i32)> {
        f.calls
            .iter()
            .map(|c| (c.name.clone(), c.range[0] + 1))
            .collect()
    }

    #[test]
    fn fixed_format_ignores_sequence_numbers_and_comment_lines() {
        let src = "\
000100 IDENTIFICATION DIVISION.                                         00010000
000200 PROGRAM-ID.    DEMO.
000300 PROCEDURE DIVISION.
000400* PERFORM GHOST.
000500/ GO TO GHOST.
000600     PERFORM MAIN-PARA.                                           PERFORM GHOST
000700     STOP RUN.
000800 MAIN-PARA.
000900     DISPLAY 'X'.
";
        let f = scan(src, "cbl");
        assert_eq!(names(&f), ["DEMO", "MAIN-PARA"]);
        assert_eq!(calls(&f), [("MAIN-PARA".to_string(), 6)]);
        assert_eq!(f.calls[0].qualifier, "DEMO");
    }

    #[test]
    fn sections_paragraphs_and_flat_spans() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION USING A B.
       MAIN SECTION 50.
       START-IT.
           PERFORM WORK THRU WORK-EXIT.
           GO TO FINISH.
       WORK.
           EXIT.
       WORK-EXIT.
           EXIT.
       FINISH.
           GOBACK.
       End-Program.
           END-IF.
";
        let f = scan(src, "CBL");
        assert_eq!(
            names(&f),
            [
                "DEMO",
                "MAIN",
                "START-IT",
                "WORK",
                "WORK-EXIT",
                "FINISH",
                "End-Program"
            ]
        );
        // `THRU`'s end is no call; `EXIT.` and `GOBACK.` are statements.
        assert_eq!(calls(&f), [("WORK".into(), 6), ("FINISH".into(), 7)]);
        let span = |n: &str| f.defs.iter().find(|d| d.name == n).unwrap().span;
        assert_eq!((span("START-IT")[0], span("START-IT")[2]), (4, 6));
        assert_eq!(span("DEMO")[0], 1);
        assert_eq!(f.defs[0].signature, "PROGRAM-ID. DEMO");
        assert_eq!(f.defs[1].signature, "MAIN SECTION.");
    }

    #[test]
    fn perform_clauses_and_inline_bodies_are_not_calls() {
        let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           PERFORM UNTIL DONE = 'Y'
               PERFORM STEP
           END-PERFORM
           PERFORM VARYING I FROM 1 BY 1 UNTIL I > 3
               DISPLAY I
           END-PERFORM
           PERFORM 3 TIMES
               DISPLAY 'x'
           END-PERFORM
           PERFORM N TIMES
           PERFORM
               DISPLAY 'y'
           END-PERFORM
           PERFORM STEP UNTIL DONE = 'Y'
           PERFORM N.
       STEP.
           EXIT.
       N.
           EXIT.
";
        let f = scan(src, "cbl");
        assert_eq!(
            calls(&f),
            [
                ("STEP".to_string(), 5),
                ("STEP".into(), 17),
                ("N".into(), 18)
            ]
        );
    }

    #[test]
    fn go_to_depending_lists_every_target() {
        let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           GO TO A B C DEPENDING ON IDX.
           GO TO A.
       A.
           EXIT.
       B.
           EXIT.
       C.
           EXIT.
";
        let f = scan(src, "cbl");
        let got: Vec<&str> = f.calls.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(got, ["A", "B", "C", "A"]);
    }

    #[test]
    fn go_to_takes_no_label_from_the_statements_after_it() {
        let src = "       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           IF X
               GO TO A
           END-IF
           PERFORM B THRU B-EXIT
           GO TO A
           IF Y GO TO B ELSE GO TO A.
           GO TO B
       A.
           EXIT.
       B.
           EXIT.
       B-EXIT.
           EXIT.
";
        let f = scan(src, "cbl");
        assert_eq!(
            calls(&f),
            [
                ("A".to_string(), 5),
                ("B".into(), 7),
                ("A".into(), 8),
                ("B".into(), 9),
                ("A".into(), 9),
                ("B".into(), 10)
            ]
        );
    }

    #[test]
    fn call_literal_is_a_call_and_dynamic_identifier_is_tagged_unresolved() {
        let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
           CALL 'Sub-Prog' USING X.
           CALL \"OTHER\".
           CALL WS-NAME USING X.
";
        let f = scan(src, "cbl");
        assert_eq!(
            f.calls
                .iter()
                .map(|c| (c.name.as_str(), c.qualifier.as_str()))
                .collect::<Vec<_>>(),
            [
                ("SUB-PROG", "CALL"),
                ("OTHER", "CALL"),
                ("dynamic:WS-NAME", DYNAMIC_UNRESOLVED),
            ]
        );
    }

    #[test]
    fn exec_blocks_are_skipped_and_not_parsed() {
        let src = "\
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           EXEC CICS LINK PROGRAM('GHOST')
                PERFORM GHOST
           END-EXEC.
           EXEC SQL
              CALL 'GHOST2'
           END-EXEC
           PERFORM REAL.
       REAL.
           EXIT.
";
        let f = scan(src, "cbl");
        assert_eq!(
            calls(&f),
            [("GHOST".to_string(), 4), ("REAL".to_string(), 10)]
        );
        assert_eq!(f.calls[0].qualifier, CICS_CALL);
    }

    #[test]
    fn exec_cics_link_xctl_start_extracts_program_literals() {
        let src = "       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
       MAIN.
           EXEC CICS LINK PROGRAM('LGSTSQ') COMMAREA(X) END-EXEC.
           EXEC CICS XCTL PROGRAM ('CoAdm01c') END-EXEC.
           EXEC CICS START TRANSID('TRN1') PROGRAM(\"NEXTPGM\") END-EXEC.
           EXEC CICS LINK PROGRAM(WS-DYN) END-EXEC.
           EXEC CICS SEND MAP('M1') END-EXEC.
";
        let f = scan(src, "cbl");
        assert_eq!(
            f.calls
                .iter()
                .map(|c| (c.name.as_str(), c.qualifier.as_str(), c.range[0] + 1))
                .collect::<Vec<_>>(),
            [
                ("LGSTSQ", CICS_CALL, 4),
                ("COADM01C", CICS_CALL, 5),
                ("NEXTPGM", CICS_CALL, 6),
                ("dynamic:WS-DYN", DYNAMIC_UNRESOLVED, 7),
            ]
        );
    }

    #[test]
    fn dynamic_calls_resolve_from_data_value_and_move_propagation() {
        let src = "       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       05  LIT-MENU PIC X(8)
           VALUE 'COMEN01C'.
       77  WS-CICS  PIC X(8) VALUE 'LGACVS01'.
       01  WS-NEXT  PIC X(8).
       01  WS-OTHER PIC X(8).
       01  WS-FLAG  PIC X VALUE 'N'.
           88 FLAG-OK VALUE 'OKPGM'.
       PROCEDURE DIVISION.
       MAIN.
           EXEC CICS XCTL PROGRAM(WS-NEXT) END-EXEC.
           EXEC CICS LINK PROGRAM(WS-CICS) END-EXEC.
           CALL WS-OTHER USING X.
           CALL TBL(WS-IDX) USING X.
           GOBACK.
       ROUTING.
           MOVE LIT-MENU TO WS-NEXT.
           MOVE 'COSGN00C' TO WS-NEXT WS-OTHER.
           MOVE SPACES TO WS-NEXT.
";
        let f = scan(src, "cbl");
        assert_eq!(
            f.calls
                .iter()
                .map(|c| (c.name.as_str(), c.qualifier.as_str(), c.range[0] + 1))
                .collect::<Vec<_>>(),
            [
                ("COMEN01C", PROPAGATED_CALL, 14),
                ("COSGN00C", PROPAGATED_CALL, 14),
                ("LGACVS01", PROPAGATED_CALL, 15),
                ("COSGN00C", PROPAGATED_CALL, 16),
                ("dynamic:TBL(WS-IDX)", DYNAMIC_UNRESOLVED, 17),
            ]
        );
    }

    #[test]
    fn free_format_labels_are_one_word_sentences() {
        let src = "\
>>SOURCE FORMAT IS FREE
identification division.
program-id. demo.
procedure division.
main-para.
    perform helper *> not a ghost: PERFORM GHOST
    goback.
helper section.
    exit.
";
        let f = scan(src, "cob");
        assert_eq!(names(&f), ["DEMO", "main-para", "helper"]);
        assert_eq!(calls(&f), [("helper".to_string(), 6)]);
    }

    #[test]
    fn free_format_is_found_from_the_layout() {
        let src = "\
IDENTIFICATION DIVISION.
PROGRAM-ID. DEMO.
PROCEDURE DIVISION.
MAIN-PARA.
    PERFORM HELPER.
    STOP RUN.
HELPER.
    DISPLAY 'x'.
";
        let f = scan(src, "cbl");
        assert_eq!(names(&f), ["DEMO", "MAIN-PARA", "HELPER"]);
        assert_eq!(calls(&f), [("HELPER".to_string(), 5)]);
    }

    #[test]
    fn continued_literal_and_two_programs_in_a_file() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. OUTER.
       PROCEDURE DIVISION.
       MAIN.
           CALL 'AB
      -    'CD'.
           PERFORM SHARED.
       SHARED.
           EXIT.
       END PROGRAM OUTER.
       IDENTIFICATION DIVISION.
       PROGRAM-ID. ABCD.
       PROCEDURE DIVISION.
       SHARED.
           EXIT.
       END PROGRAM ABCD.
";
        let f = scan(src, "cbl");
        assert_eq!(names(&f), ["OUTER", "MAIN", "SHARED", "ABCD", "SHARED"]);
        assert_eq!(
            f.calls
                .iter()
                .map(|c| (c.name.as_str(), c.qualifier.as_str()))
                .collect::<Vec<_>>(),
            [("ABCD", "CALL"), ("SHARED", "OUTER")]
        );
    }

    #[test]
    fn procedure_copybook_gives_labels_and_data_copybook_none() {
        let proc = "      * date checks\n       EDIT-DATE.\n           EXIT.\n       EDIT-DATE-EXIT.\n           EXIT.\n";
        assert_eq!(names(&scan(proc, "CPY")), ["EDIT-DATE", "EDIT-DATE-EXIT"]);
        let data = "       01  WS-REC.\n           05 A PIC X.\n";
        let d = scan(data, "cpy");
        assert!(names(&d).is_empty());
        // The file stands for a copybook by its stem, whatever its case.
        let cb: Vec<&Def> = d.defs.iter().filter(|x| x.kind == "type").collect();
        assert_eq!(cb.len(), 1);
        assert_eq!(cb[0].name, "demo");
        let items: Vec<&str> = d
            .defs
            .iter()
            .filter(|x| x.kind == "value")
            .map(|x| x.name.as_str())
            .collect();
        assert_eq!(items, ["WS-REC", "A"]);
    }

    /// (name, qualifier, library, line) of each copybook call.
    fn copies(f: &FileFacts) -> Vec<(String, String, Vec<String>, i32)> {
        f.calls
            .iter()
            .filter(|c| c.qualifier == COPY)
            .map(|c| {
                (
                    c.name.clone(),
                    c.qualifier.clone(),
                    c.within.clone(),
                    c.range[0] + 1,
                )
            })
            .collect()
    }

    fn copy_names(f: &FileFacts) -> Vec<String> {
        copies(f).into_iter().map(|c| c.0).collect()
    }

    #[test]
    fn copy_forms_name_a_copybook_with_library_quotes_and_replacing_ignored() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       COPY CUSTREC.
       COPY ACCTREC OF MYLIB.
       COPY 'QUOTED' IN \"lib2\".
       COPY \"DQUOTE\".
       COPY Mixed-Case
           REPLACING ==:TAG:== BY ==WS==
                     ==COPY INNER== BY ==X==.
       COPY AFTERREP.
       01  COPYRIGHT PIC X.
      * COPY COMMENTED.
       PROCEDURE DIVISION.
       MAIN-PARA.
           PERFORM MAIN-PARA.
";
        let f = scan(src, "cbl");
        assert_eq!(
            copies(&f),
            [
                ("CUSTREC".to_string(), "COPY".to_string(), vec![], 5),
                ("ACCTREC".into(), "COPY".into(), vec!["MYLIB".into()], 6),
                ("QUOTED".into(), "COPY".into(), vec!["LIB2".into()], 7),
                ("DQUOTE".into(), "COPY".into(), vec![], 8),
                ("Mixed-Case".into(), "COPY".into(), vec![], 9),
                ("AFTERREP".into(), "COPY".into(), vec![], 12),
            ]
        );
        // The words of a `REPLACING` text are no statements, and a copy does not disturb the labels and calls around it.
        assert_eq!(names(&f), ["DEMO", "MAIN-PARA"]);
        assert_eq!(calls(&f).len(), 7);
        assert_eq!(f.calls.iter().filter(|c| c.qualifier == "DEMO").count(), 1);
    }

    #[test]
    fn exec_sql_include_is_a_copy_and_other_exec_blocks_are_not() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
           EXEC SQL INCLUDE SQLCA END-EXEC.
           EXEC SQL
               INCLUDE lgpolicy
           END-EXEC.
           EXEC SQL DECLARE C1 CURSOR FOR SELECT A FROM T END-EXEC.
           EXEC CICS INCLUDE NOTSQL END-EXEC.
           EXEC SQL INCLUDE A B END-EXEC.
       PROCEDURE DIVISION.
       MAIN-PARA.
           EXEC SQL SELECT 1 INTO :X FROM SYSIBM.SYSDUMMY1 END-EXEC.
           PERFORM MAIN-PARA.
";
        let f = scan(src, "cbl");
        assert_eq!(
            copies(&f)
                .into_iter()
                .map(|c| (c.0, c.3))
                .collect::<Vec<_>>(),
            [("SQLCA".to_string(), 5), ("lgpolicy".into(), 7)]
        );
        assert_eq!(names(&f), ["DEMO", "MAIN-PARA"]);
    }

    #[test]
    fn copy_in_free_format_and_in_a_procedure_copybook() {
        let free = ">>SOURCE FORMAT IS FREE\nidentification division.\nprogram-id. DEMO.\ndata division.\nworking-storage section.\ncopy custrec.\ncopy \"acct\" of lib.\n";
        assert_eq!(copy_names(&scan(free, "cbl")), ["custrec", "acct"]);
        // A procedure copybook that copies another one.
        let proc = "       EDIT-DATE.\n           COPY EDITBODY.\n       EDIT-DATE-EXIT.\n           EXIT.\n";
        let f = scan(proc, "cpy");
        assert_eq!(copy_names(&f), ["EDITBODY"]);
        assert_eq!(names(&f), ["EDIT-DATE", "EDIT-DATE-EXIT"]);
    }

    #[test]
    fn a_program_file_defines_a_copybook_only_when_it_has_no_program() {
        let with_prog = scan("       PROGRAM-ID. DEMO.\n", "cbl");
        assert!(
            with_prog
                .defs
                .iter()
                .all(|d| !d.signature.starts_with(COPYBOOK_SIG))
        );
        let fragment = scan("           MOVE 1 TO X.\n", "cob");
        assert!(fragment.defs.iter().any(|d| d.signature == "COPYBOOK demo"));
    }

    #[test]
    fn data_division_extracts_items_metadata_redefines_and_ignores_filler() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. DATADEMO.
       DATA DIVISION.
       FILE SECTION.
       FD  IN-FILE.
       01  IN-REC.
           05 IN-KEY          PIC X(10).
           05 FILLER          PIC X(70).
       WORKING-STORAGE SECTION.
       77  WS-TOTAL           PIC S9(7)V99 VALUE ZEROS.
       01  WS-RAW             PIC X(20).
       01  WS-PARSED REDEFINES WS-RAW.
           05 WS-PART-A       PIC X(10).
           05 WS-PART-B       PIC 9(5) OCCURS 2 TIMES.
       01  WS-FLAG            PIC X VALUE 'N'.
           88 FLAG-OK         VALUE 'Y'.
       66  WS-ALIAS           RENAMES WS-PART-A.
       LOCAL-STORAGE SECTION.
       01  LS-TMP             PICTURE IS 9(4).
       LINKAGE SECTION.
       01  LK-PARM            PIC X(100).
       PROCEDURE DIVISION.
           GOBACK.
";
        let f = scan(src, "cbl");
        let items: Vec<(&str, &str, &str)> = f
            .defs
            .iter()
            .filter(|d| d.kind == "value")
            .map(|d| {
                (
                    d.name.as_str(),
                    d.signature.as_str(),
                    d.owner.as_deref().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            items,
            [
                ("IN-REC", "01 IN-REC", "DATADEMO"),
                ("IN-KEY", "05 IN-KEY PIC X(10)", "DATADEMO"),
                ("WS-TOTAL", "77 WS-TOTAL PIC S9(7)V99", "DATADEMO"),
                ("WS-RAW", "01 WS-RAW PIC X(20)", "DATADEMO"),
                ("WS-PARSED", "01 WS-PARSED REDEFINES WS-RAW", "DATADEMO"),
                ("WS-PART-A", "05 WS-PART-A PIC X(10)", "DATADEMO"),
                ("WS-PART-B", "05 WS-PART-B PIC 9(5) OCCURS 2", "DATADEMO"),
                ("WS-FLAG", "01 WS-FLAG PIC X", "DATADEMO"),
                ("FLAG-OK", "88 FLAG-OK", "DATADEMO"),
                ("WS-ALIAS", "66 WS-ALIAS", "DATADEMO"),
                ("LS-TMP", "01 LS-TMP PIC 9(4)", "DATADEMO"),
                ("LK-PARM", "01 LK-PARM PIC X(100)", "DATADEMO"),
            ]
        );
        let redefs: Vec<(&str, i32)> = f
            .cobol_field_refs
            .iter()
            .filter(|r| r.kind == FieldRefKind::Redefines)
            .map(|r| (r.name.as_str(), r.range[0] + 1))
            .collect();
        assert_eq!(redefs, [("WS-RAW", 12)]);
    }

    #[test]
    fn procedure_division_emits_read_and_write_edges() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. FLDUSAGE.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01  WS-A               PIC 9(4).
       01  WS-B               PIC 9(4).
       01  WS-C               PIC 9(4).
       01  WS-D               PIC 9(4).
       01  WS-E               PIC 9(4).
       01  WS-IDX             PIC 9(2).
       01  WS-TBL.
           05 WS-CELL         PIC 9(4) OCCURS 10.
       01  WS-REC             PIC X(80).
       01  WS-FLAG            PIC X.
           88 FLAG-DONE       VALUE 'Y'.
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE WS-A TO WS-B WS-C.
           COMPUTE WS-D ROUNDED = WS-A + WS-B * 2.
           ADD WS-A 10 TO WS-B.
           ADD WS-A TO WS-B GIVING WS-E.
           IF WS-A > 0 AND FLAG-DONE
               MOVE WS-CELL(WS-IDX) TO WS-C
           END-IF.
           READ IN-FILE INTO WS-REC.
           GOBACK.
";
        let f = scan(src, "cbl");
        let refs: Vec<(&str, FieldRefKind, i32)> = f
            .cobol_field_refs
            .iter()
            .map(|r| (r.name.as_str(), r.kind, r.range[0] + 1))
            .collect();
        assert_eq!(
            refs,
            [
                // MOVE WS-A TO WS-B WS-C
                ("WS-A", FieldRefKind::Read, 18),
                ("WS-B", FieldRefKind::Write, 18),
                ("WS-C", FieldRefKind::Write, 18),
                // COMPUTE WS-D ROUNDED = WS-A + WS-B * 2
                ("WS-D", FieldRefKind::Write, 19),
                ("WS-A", FieldRefKind::Read, 19),
                ("WS-B", FieldRefKind::Read, 19),
                // ADD WS-A 10 TO WS-B (without GIVING: WS-B read & written)
                ("WS-A", FieldRefKind::Read, 20),
                ("WS-B", FieldRefKind::Read, 20),
                ("WS-B", FieldRefKind::Write, 20),
                // ADD WS-A TO WS-B GIVING WS-E (with GIVING: WS-B read only, WS-E written)
                ("WS-A", FieldRefKind::Read, 21),
                ("WS-B", FieldRefKind::Read, 21),
                ("WS-E", FieldRefKind::Write, 21),
                // IF WS-A > 0 AND FLAG-DONE
                ("WS-A", FieldRefKind::Read, 22),
                ("FLAG-DONE", FieldRefKind::Read, 22),
                // MOVE WS-CELL(WS-IDX) TO WS-C
                ("WS-IDX", FieldRefKind::Read, 23),
                ("WS-CELL", FieldRefKind::Read, 23),
                ("WS-C", FieldRefKind::Write, 23),
                // READ IN-FILE INTO WS-REC
                ("WS-REC", FieldRefKind::Write, 25),
            ]
        );
    }

    #[test]
    fn move_corresponding_expands_matching_child_fields() {
        let src = "\
       IDENTIFICATION DIVISION.
       PROGRAM-ID. CORRDEMO.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       01  WS-IN-REC.
           05 CUST-ID         PIC 9(6).
           05 CUST-NAME       PIC X(20).
           05 IN-ONLY         PIC X(5).
       01  WS-OUT-REC.
           05 CUST-NAME       PIC X(20).
           05 OUT-ONLY        PIC X(5).
           05 CUST-ID         PIC 9(6).
       PROCEDURE DIVISION.
       MAIN-PARA.
           MOVE CORRESPONDING WS-IN-REC TO WS-OUT-REC.
           MOVE CORR WS-IN-REC TO WS-OUT-REC.
           GOBACK.
";
        let f = scan(src, "cbl");
        let refs: Vec<(&str, Option<&str>, FieldRefKind, i32)> = f
            .cobol_field_refs
            .iter()
            .map(|r| (r.name.as_str(), r.within.as_deref(), r.kind, r.range[0] + 1))
            .collect();
        assert_eq!(
            refs,
            [
                ("CUST-ID", Some("WS-IN-REC"), FieldRefKind::Read, 15),
                ("CUST-ID", Some("WS-OUT-REC"), FieldRefKind::Write, 15),
                ("CUST-NAME", Some("WS-IN-REC"), FieldRefKind::Read, 15),
                ("CUST-NAME", Some("WS-OUT-REC"), FieldRefKind::Write, 15),
                ("CUST-ID", Some("WS-IN-REC"), FieldRefKind::Read, 16),
                ("CUST-ID", Some("WS-OUT-REC"), FieldRefKind::Write, 16),
                ("CUST-NAME", Some("WS-IN-REC"), FieldRefKind::Read, 16),
                ("CUST-NAME", Some("WS-OUT-REC"), FieldRefKind::Write, 16),
            ]
        );
    }
}
