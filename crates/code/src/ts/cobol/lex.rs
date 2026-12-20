use super::COPY;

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

/// A line with tabs spread to the next multiple of 8 columns; borrows directly when tab-free.
fn expand_str(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.as_bytes().contains(&b'\t') {
        return std::borrow::Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len() + 8);
    let mut col = 0usize;
    for c in line.chars() {
        if c == '\t' {
            out.push(' ');
            col += 1;
            while !col.is_multiple_of(8) {
                out.push(' ');
                col += 1;
            }
        } else {
            out.push(c);
            col += 1;
        }
    }
    std::borrow::Cow::Owned(out)
}

fn contains_ascii_ci(hay: &str, needle: &str) -> bool {
    hay.len() >= needle.len()
        && hay
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// Parse a `>>SOURCE FORMAT IS FREE|FIXED` directive anywhere from col 1 or after fixed cols 1-6.
fn source_directive_str(s: &str) -> Option<bool> {
    let parse_at = |slice: &str| -> Option<bool> {
        let d = slice.trim_start().strip_prefix(">>")?;
        if contains_ascii_ci(d, "SOURCE") {
            Some(contains_ascii_ci(d, "FREE"))
        } else {
            None
        }
    };
    parse_at(s).or_else(|| {
        if s.is_ascii() {
            (s.len() > 6).then(|| parse_at(&s[6..])).flatten()
        } else {
            s.char_indices()
                .nth(6)
                .and_then(|(idx, _)| parse_at(&s[idx..]))
        }
    })
}

/// Free format when a file says so (`>>SOURCE FORMAT IS FREE`), else when a tenth of its lines break the fixed layout (a
/// seventh column that is not blank, `*`, `/`, `-`, `D` or `$`).
fn starts_free_str(text: &str) -> bool {
    let mut seen = 0;
    let mut broken = 0;
    for raw in text.lines().take(2000) {
        let l = expand_str(raw);
        if let Some(is_free) = source_directive_str(&l) {
            return is_free;
        }
        if l.trim().is_empty() {
            continue;
        }
        seen += 1;
        let col6 = if l.is_ascii() {
            l.as_bytes().get(6).map(|&b| b as char)
        } else {
            l.chars().nth(6)
        };
        if let Some(c) = col6
            && !" */-dD$".contains(c)
        {
            broken += 1;
        }
    }
    broken >= 3 && broken * 10 > seen
}

/// Zero-allocation line view for ASCII lines; falls back to `Vec<char>` only on non-ASCII lines.
enum LineView<'a> {
    Ascii(&'a [u8]),
    Unicode(Vec<char>),
}

impl<'a> LineView<'a> {
    fn from_str(s: &'a str) -> Self {
        if s.is_ascii() {
            Self::Ascii(s.as_bytes())
        } else {
            Self::Unicode(s.chars().collect())
        }
    }
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Ascii(b) => b.len(),
            Self::Unicode(c) => c.len(),
        }
    }
    #[inline]
    fn at(&self, i: usize) -> char {
        match self {
            Self::Ascii(b) => b[i] as char,
            Self::Unicode(c) => c[i],
        }
    }
    #[inline]
    fn all_spaces(&self, start: usize, end: usize) -> bool {
        match self {
            Self::Ascii(b) => b[start..end].iter().all(|&x| x == b' '),
            Self::Unicode(c) => c[start..end].iter().all(|&x| x == ' '),
        }
    }
    #[inline]
    fn push_slice(&self, start: usize, end: usize, dst: &mut String) {
        match self {
            Self::Ascii(b) => dst.push_str(std::str::from_utf8(&b[start..end]).unwrap_or("")),
            Self::Unicode(c) => dst.extend(&c[start..end]),
        }
    }
    #[inline]
    fn slice_string(&self, start: usize, end: usize) -> String {
        match self {
            Self::Ascii(b) => std::str::from_utf8(&b[start..end])
                .unwrap_or("")
                .to_string(),
            Self::Unicode(c) => c[start..end].iter().collect(),
        }
    }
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

/// Single-pass extraction of both COBOL tokens and `EXEC CICS`/`EXEC SQL` blocks.
pub(crate) fn tokens_and_exec_blocks(text: &str) -> (Vec<Tok>, i32, Vec<ExecBlock>) {
    let mut blocks = Vec::new();
    let (toks, lines) = tokens_inner(text, Some(&mut blocks));
    (toks, lines, blocks)
}

fn tokens_inner(text: &str, mut blocks: Option<&mut Vec<ExecBlock>>) -> (Vec<Tok>, i32) {
    let mut free = starts_free_str(text);
    let mut out: Vec<Tok> = Vec::new();
    // A literal or word left open at a line's end, to be continued by a `-` line in fixed format.
    let mut open: Option<(char, Tok)> = None;
    let mut open_word: Option<Tok> = None;
    let mut exec = Exec::default();
    let mut line_count: i32 = 0;
    for (row, raw_line) in text.lines().enumerate() {
        line_count += 1;
        let row = row as i32;
        let expanded = expand_str(raw_line);
        if let Some(is_free) = source_directive_str(&expanded) {
            free = is_free;
            continue;
        }
        let l = LineView::from_str(&expanded);
        let (start, cont) = if free {
            if expanded.trim_start().starts_with("*>") {
                continue;
            }
            (0, false)
        } else {
            if l.len() < 7 {
                continue;
            }
            match l.at(6) {
                '*' | '/' | 'D' | 'd' | '$' => continue,
                '-' => (7, true),
                _ => (7, false),
            }
        };
        let end = if free { l.len() } else { l.len().min(72) };
        let mut i = start;
        // A continuation line resumes the open literal after its own opening quote, or joins an open word.
        let mut lit: Option<(char, Tok)> = None;
        if cont {
            if let Some((q, t)) = open.take() {
                while i < end && l.at(i) == ' ' {
                    i += 1;
                }
                if i < end && l.at(i) == q {
                    i += 1;
                    lit = Some((q, t));
                } else {
                    push(&mut out, t, &mut exec, blocks.as_deref_mut());
                }
            } else if let Some(mut wt) = open_word.take() {
                while i < end && l.at(i) == ' ' {
                    i += 1;
                }
                if i < end && is_word_char(l.at(i)) {
                    let s = i;
                    while i < end && is_word_char(l.at(i)) {
                        i += 1;
                    }
                    l.push_slice(s, i, &mut wt.raw);
                    wt.up = wt.raw.to_uppercase();
                    if !free && l.all_spaces(i, end) {
                        open_word = Some(wt);
                    } else {
                        push(&mut out, wt, &mut exec, blocks.as_deref_mut());
                    }
                } else {
                    push(&mut out, wt, &mut exec, blocks.as_deref_mut());
                }
            }
        } else {
            if let Some((_, t)) = open.take() {
                push(&mut out, t, &mut exec, blocks.as_deref_mut());
            }
            if let Some(wt) = open_word.take() {
                push(&mut out, wt, &mut exec, blocks.as_deref_mut());
            }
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
                    if l.at(i) == q {
                        if i + 1 < end && l.at(i + 1) == q {
                            t.raw.push(q);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        t.end = i as i32;
                        push(&mut out, t, &mut exec, blocks.as_deref_mut());
                        break;
                    }
                    t.raw.push(l.at(i));
                    i += 1;
                }
                continue;
            }
            let c = l.at(i);
            if c == ' ' {
                i += 1;
                continue;
            }
            // `*>` starts a comment that runs to the end of the line, in either format.
            if c == '*' && i + 1 < end && l.at(i + 1) == '>' {
                break;
            }
            // `--` starts an inline DB2 comment inside `EXEC SQL ... END-EXEC`.
            if exec.on
                && exec.words.first().is_some_and(|w| w.up.starts_with("SQL"))
                && c == '-'
                && i + 1 < end
                && l.at(i + 1) == '-'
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
                    && (is_word_char(l.at(i))
                        // `1.5`: a point between digits is part of the number.
                        || (l.at(i) == '.'
                            && i > s
                            && l.at(i - 1).is_ascii_digit()
                            && i + 1 < end
                            && l.at(i + 1).is_ascii_digit()))
                {
                    i += 1;
                }
                t.kind = Kind::Word;
                t.raw = l.slice_string(s, i);
                t.up = t.raw.to_uppercase();
                t.end = i as i32;
                if !free && l.all_spaces(i, end) {
                    open_word = Some(t);
                    break;
                }
            } else if c == '.'
                && (i + 1 >= end
                    || l.at(i + 1) == ' '
                    || (l.at(i + 1) == '*' && i + 2 < end && l.at(i + 2) == '>'))
            {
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
    if let Some(wt) = open_word.take() {
        push(&mut out, wt, &mut exec, blocks);
    }
    abort_exec(&mut out, &mut exec);
    (out, line_count)
}

/// Where the token pass is relative to an `EXEC .. END-EXEC` block, and the tokens read inside it.
#[derive(Default)]
struct Exec {
    on: bool,
    start_row: i32,
    words: Vec<Tok>,
    /// Tokens collected while `on` so an unclosed `EXEC` without `END-EXEC` can be replayed safely.
    pending: Vec<Tok>,
}

fn clone_tok(t: &Tok) -> Tok {
    Tok {
        kind: t.kind,
        raw: t.raw.clone(),
        up: t.up.clone(),
        row: t.row,
        col: t.col,
        end: t.end,
        area_a: t.area_a,
        free: t.free,
    }
}

fn abort_exec(out: &mut Vec<Tok>, exec: &mut Exec) {
    if exec.on {
        exec.on = false;
        exec.words.clear();
        out.append(&mut exec.pending);
    }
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
    if let [sql, inc, lib, slash, mem] = words.as_slice()
        && sql.kind == Kind::Word
        && sql.up.starts_with("SQL")
        && inc.is("INCLUDE")
        && matches!(lib.kind, Kind::Word | Kind::Lit)
        && slash.kind == Kind::Other
        && slash.raw == "/"
        && matches!(mem.kind, Kind::Word | Kind::Lit)
    {
        let combined = format!("{}/{}", lib.raw, mem.raw);
        let up = combined.to_uppercase();
        out.push(Tok {
            kind: Kind::Word,
            raw: COPY.into(),
            up: COPY.into(),
            row: lib.row,
            col: lib.col,
            end: lib.col,
            area_a: false,
            free: lib.free,
        });
        out.push(Tok {
            kind: Kind::Word,
            raw: combined,
            up,
            row: lib.row,
            col: lib.col,
            end: mem.end,
            area_a: lib.area_a,
            free: lib.free,
        });
        return;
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
pub(super) fn is_prog_lit(raw: &str) -> bool {
    let t = raw.trim();
    !t.is_empty() && t.len() <= 32 && t.chars().all(is_word_char)
}

/// Reconstruct an uppercase COBOL expression inside balanced `PROGRAM(...)` parentheses (#292).
pub(super) fn expr_text(toks: &[Tok]) -> String {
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
    let cap = 1024;
    if t.kind == Kind::Word {
        if exec.on {
            if t.up == "END-EXEC" {
                exec.on = false;
                exec.pending.clear();
                let end_row = t.row;
                finish_exec(out, exec, blocks, end_row);
                return;
            }
            if t.up == "EXEC" || exec.pending.len() >= cap {
                abort_exec(out, exec);
                if t.up == "EXEC" {
                    exec.on = true;
                    exec.start_row = t.row;
                    exec.words.clear();
                    return;
                }
                out.push(t);
                return;
            }
            exec.pending.push(clone_tok(&t));
            if exec.words.len() < cap {
                exec.words.push(t);
            }
            return;
        }
        if t.up == "EXEC" {
            exec.on = true;
            exec.start_row = t.row;
            exec.words.clear();
            exec.pending.clear();
            return;
        }
    } else if exec.on {
        if exec.pending.len() >= cap {
            abort_exec(out, exec);
            out.push(t);
            return;
        }
        exec.pending.push(clone_tok(&t));
        let keep = if blocks.is_some() {
            matches!(t.kind, Kind::Lit | Kind::Other | Kind::Period)
        } else {
            t.kind == Kind::Lit
                || (t.kind == Kind::Other && matches!(t.raw.as_str(), "(" | ")" | "/"))
        };
        if keep && exec.words.len() < cap {
            exec.words.push(t);
        }
        return;
    }
    out.push(t);
}
