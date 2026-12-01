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
//! from `parse` (`ts.rs`).
//!
//! Copybooks (#290): `COPY name [OF|IN library] [REPLACING ..]` and `EXEC SQL INCLUDE name END-EXEC` are calls to the copybook
//! (qualifier `COPY`, the library in `within`), and a file that is a copybook defines one `type` named by its file stem, so
//! "who includes this copybook" is the callers of that definition and `file_dependents` lists the including files. A name with
//! no file in the project, or with several and no way to tell, stays unresolved: never guessed.
use super::{Call, Def, FileFacts, Link};
use std::collections::{HashMap, HashSet};

/// What a call qualifier holds for a `CALL 'literal'` (a reserved word, so no program is called that).
const CALL: &str = "CALL";

/// What a copybook call's qualifier holds (a reserved word, so no program is named that).
const COPY: &str = "COPY";

/// The signature prefix that marks the definition standing for a copybook file.
const COPYBOOK_SIG: &str = "COPYBOOK ";

/// The signature prefix that marks a program among the definitions (a label's signature is `NAME.` or `NAME SECTION.`).
const PROGRAM_SIG: &str = "PROGRAM-ID. ";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Word,
    Lit,
    Period,
    Other,
}

struct Tok {
    kind: Kind,
    /// The word as written, or a literal's text without its quotes.
    raw: String,
    /// `raw` in upper case (words only).
    up: String,
    row: i32,
    col: i32,
    end: i32,
    /// First token of its line, and starting in area A (columns 8-11) of a fixed-format line.
    area_a: bool,
    /// Read as free format.
    free: bool,
}

impl Tok {
    fn is(&self, w: &str) -> bool {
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

/// The tokens of a source file, comments, `EXEC` blocks and continuation lines handled.
fn tokens(text: &str) -> (Vec<Tok>, i32) {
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
                    out.push(t);
                }
            }
        } else if let Some((_, t)) = open.take() {
            out.push(t);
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
                        push(&mut out, t, &mut exec);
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
                i += 1;
            } else {
                i += 1;
            }
            push(&mut out, t, &mut exec);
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

/// Where the token pass is relative to an `EXEC .. END-EXEC` block, and the words read inside it.
#[derive(Default)]
struct Exec {
    on: bool,
    words: Vec<Tok>,
}

/// Keep a token unless it is inside an `EXEC .. END-EXEC` block (the block's own words are dropped, not its closing period).
/// `EXEC SQL INCLUDE name END-EXEC` is kept as the two tokens `COPY name`, as the precompiler reads it.
fn push(out: &mut Vec<Tok>, t: Tok, exec: &mut Exec) {
    if t.kind == Kind::Word {
        if exec.on {
            if t.up == "END-EXEC" {
                exec.on = false;
                let mut w = std::mem::take(&mut exec.words).into_iter();
                if let (Some(sql), Some(inc), Some(name), None) =
                    (w.next(), w.next(), w.next(), w.next())
                    && sql.kind == Kind::Word
                    && sql.up.starts_with("SQL")
                    && inc.is("INCLUDE")
                    && matches!(name.kind, Kind::Word | Kind::Lit)
                {
                    out.push(Tok {
                        kind: Kind::Word,
                        raw: "COPY".into(),
                        up: "COPY".into(),
                        row: name.row,
                        col: name.col,
                        end: name.col,
                        area_a: false,
                        free: name.free,
                    });
                    out.push(name);
                }
            } else if exec.words.len() < 4 {
                exec.words.push(t);
            }
            return;
        }
        if t.up == "EXEC" {
            exec.on = true;
            exec.words.clear();
            return;
        }
    } else if exec.on {
        if t.kind == Kind::Lit && exec.words.len() < 4 {
            exec.words.push(t);
        }
        return;
    }
    out.push(t);
}

/// Words a sentence of one word can be without being a paragraph name.
fn statement_word(up: &str) -> bool {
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
fn perform_clause(up: &str) -> bool {
    matches!(
        up,
        "UNTIL" | "VARYING" | "WITH" | "TEST" | "FOREVER" | "AFTER"
    ) || up.chars().all(|c| c.is_ascii_digit())
}

struct Prog {
    /// The upper-case `PROGRAM-ID`, empty before the first one (a copybook, or text with no header).
    name: String,
    def: Option<usize>,
    in_proc: bool,
    /// The label that is open (its index in `defs`), until the next label or the end of the program closes it.
    label: Option<usize>,
}

/// A call found on the way, resolved to a label of its program once every label is known.
struct Pending {
    name: String,
    prog: String,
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
    let mut progs: Vec<Prog> = vec![Prog {
        name: String::new(),
        def: None,
        in_proc: procedure_copybook(&ext, &toks),
        label: None,
    }];
    let mut pending: Vec<Pending> = Vec::new();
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
                        progs.push(Prog {
                            name,
                            def: Some(out.defs.len() - 1),
                            in_proc: false,
                            label: None,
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
                        });
                        i = j;
                        continue;
                    }
                }
                "PROCEDURE" if next.is_some_and(|n| n.is("DIVISION")) => {
                    progs[top].in_proc = true;
                    header = true;
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if !progs[top].in_proc {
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
        let mut call = |tok: &Tok, to_label: bool, name: String, chain: usize, follow: bool| {
            pending.push(Pending {
                name,
                prog: prog.clone(),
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
                call(n, true, n.raw.clone(), 0, false);
            }
        } else if t.is("GO") && next.is_some_and(|n| n.is("TO")) {
            // `GO TO a [b c] [DEPENDING ON x]`: the first name is a target, and so is each name that follows it
            // while all of them are labels (the words after `a` are the next statement's, once one is not).
            let mut j = i + 2;
            while let Some(n) = toks.get(j).filter(|n| n.kind == Kind::Word) {
                if n.is("DEPENDING") || (j > i + 2 && (n.area_a || n.is("ON"))) {
                    break;
                }
                call(n, true, n.raw.clone(), i + 1, j > i + 2);
                j += 1;
            }
        } else if t.is("CALL")
            && let Some(n) = next.filter(|n| n.kind == Kind::Lit)
            && !n.raw.trim().is_empty()
        {
            call(n, false, n.raw.trim().to_uppercase(), 0, false);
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
            let label = known.contains_key(&(c.prog.clone(), c.name.to_uppercase()));
            if !label || (c.follow && cut.contains(&c.chain)) {
                if c.chain != 0 {
                    cut.insert(c.chain);
                }
                continue;
            }
        }
        out.calls.push(Call {
            name: c.name,
            qualifier: if c.to_label { c.prog } else { CALL.into() },
            member: false,
            recv: None,
            args: None,
            within: Vec::new(),
            file: 0,
            range: [c.row, c.col, c.row, c.end],
            in_macro: false,
            is_new: false,
            module_alias: None,
        });
    }
}

/// What the tokens from a candidate name on make of it: 1 for `NAME .`, 2 for `NAME SECTION [n] .`, else `None`. The number is
/// how many tokens the label takes.
fn label_kind(toks: &[Tok]) -> Option<usize> {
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

/// The programs, labels and copybooks of a project, by upper-case name.
pub(super) struct Index {
    programs: HashMap<String, Vec<usize>>,
    /// (file, program, label) -> definitions.
    labels: HashMap<(usize, String, String), Vec<usize>>,
    /// File stem -> the files of that name: their copybook definition (or first program), folders and extension kind.
    copybooks: HashMap<String, Vec<Copybook>>,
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
    is_cobol: impl Fn(usize) -> bool,
    path_of: impl Fn(usize) -> &'a str,
) -> Index {
    let mut ix = Index {
        programs: HashMap::new(),
        labels: HashMap::new(),
        copybooks: HashMap::new(),
    };
    // Per file, the definition a `COPY` of it reaches: its copybook definition, else its first program.
    let mut stands: HashMap<usize, (usize, bool)> = HashMap::new();
    for (i, d) in defs.iter().enumerate() {
        if !is_cobol(d.file) {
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
    let name = c.name.to_uppercase();
    let found = if c.qualifier == CALL {
        ix.programs.get(&name)
    } else {
        ix.labels.get(&(c.file, c.qualifier.clone(), name))
    };
    match found?.as_slice() {
        [one] => Some((
            *one,
            if c.qualifier == CALL {
                "program"
            } else {
                "label"
            },
        )),
        _ => None,
    }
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
            .filter(|d| !d.signature.starts_with(COPYBOOK_SIG))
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
    fn call_literal_is_a_call_and_call_identifier_is_not() {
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
            [("SUB-PROG", "CALL"), ("OTHER", "CALL")]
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
        assert_eq!(calls(&f), [("REAL".to_string(), 10)]);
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
        assert_eq!(d.defs.len(), 1);
        assert_eq!(d.defs[0].name, "demo");
        assert_eq!(d.defs[0].kind, "type");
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
}
