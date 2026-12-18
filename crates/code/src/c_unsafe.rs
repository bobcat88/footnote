//! C/C++ unsafe-pattern hot-spot analysis (#299).
//!
//! Scans indexed C and C++ function spans from `code.db` and counts unsafe
//! patterns per function (ignoring comments and string/char literals):
//! - `manual_alloc`: `malloc`, `calloc`, `realloc`, `free`, `alloca`
//! - `unbounded_str_mem`: `strcpy`, `strcat`, `sprintf`, `vsprintf`, `gets`,
//!   `scanf`, `sscanf`, `memcpy`, `memmove`, `memset`
//! - `casts`: C-style pointer/type casts and `reinterpret_cast` / `const_cast`
//! - `unions`: `union` declarations and usages
//! - `gotos`: `goto` statements
//! - `setjmp_longjmp`: `setjmp`, `longjmp`, `sigsetjmp`, `siglongjmp`
//! - `inline_asm`: `asm`, `__asm`, `__asm__`
//!
//! Functions are ranked deterministically by unsafe pattern count and caller
//! count from `refs` in `code.db`, and a `safest_first` ordering is provided to
//! help pick low-unsafe, high-impact functions for incremental migration.

use crate::c_boundary::is_c_cpp_ext;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

const MANUAL_ALLOC_FNS: &[&str] = &["malloc", "calloc", "realloc", "free", "alloca"];
const UNBOUNDED_STR_MEM_FNS: &[&str] = &[
    "strcpy", "strcat", "sprintf", "vsprintf", "gets", "scanf", "sscanf", "memcpy", "memmove",
    "memset",
];
const SETJMP_LONGJMP_FNS: &[&str] = &["setjmp", "longjmp", "sigsetjmp", "siglongjmp"];
const INLINE_ASM_KWS: &[&str] = &["asm", "__asm", "__asm__"];

const C_TYPE_KEYWORDS: &[&str] = &[
    "void",
    "char",
    "short",
    "int",
    "long",
    "float",
    "double",
    "signed",
    "unsigned",
    "bool",
    "_Bool",
    "struct",
    "union",
    "enum",
    "const",
    "volatile",
    "restrict",
    "size_t",
    "ssize_t",
    "ptrdiff_t",
    "intptr_t",
    "uintptr_t",
    "int8_t",
    "uint8_t",
    "int16_t",
    "uint16_t",
    "int32_t",
    "uint32_t",
    "int64_t",
    "uint64_t",
];

const CAST_PREFIX_KWS: &[&str] = &[
    "return",
    "case",
    "else",
    "do",
    "throw",
    "co_return",
    "delete",
];

/// Counts of unsafe C/C++ patterns within a single function body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsafeCounts {
    pub manual_alloc: usize,
    pub unbounded_str_mem: usize,
    pub casts: usize,
    pub unions: usize,
    pub gotos: usize,
    pub setjmp_longjmp: usize,
    pub inline_asm: usize,
    pub total_unsafe: usize,
}

/// Unsafe-pattern hot-spot record for one indexed C/C++ function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsafeHotspot {
    pub name: String,
    pub path: String,
    /// 1-based start line in the source file.
    pub line: usize,
    /// 1-based end line in the source file.
    pub end_line: usize,
    pub signature: String,
    pub caller_count: usize,
    pub total_unsafe: usize,
    pub counts: UnsafeCounts,
}

/// Workspace-wide C/C++ unsafe-pattern hot-spot report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsafeHotspotReport {
    pub total_functions: usize,
    pub total_unsafe_patterns: usize,
    /// Ranked descending by `total_unsafe`, then descending by `caller_count`,
    /// then ascending by `path`, `line`, `name`.
    pub hotspots: Vec<UnsafeHotspot>,
    /// Migration ordering: ascending by `total_unsafe`, then descending by
    /// `caller_count`, then ascending by `path`, `line`, `name`.
    pub safest_first: Vec<UnsafeHotspot>,
}

impl UnsafeHotspotReport {
    /// Return references to functions in incremental migration order
    /// (lowest `total_unsafe` first, then highest `caller_count`).
    #[must_use]
    pub fn migration_order(&self) -> Vec<&UnsafeHotspot> {
        self.safest_first.iter().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Number,
    StringOrChar,
    LParen,
    RParen,
    Star,
    Amp,
    Dot,
    Arrow,
    ColonColon,
    TildeOrBang,
    PlusPlusOrMinusMinus,
    Other(char),
}

fn is_c_cpp_path(path: &str) -> bool {
    let Some(ext) = path.rsplit('.').next() else {
        return false;
    };
    is_c_cpp_ext(ext)
}

/// Tokenize C/C++ source while stripping line comments, block comments, string
/// literals, and character literals.
fn tokenize_c(src: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut chars = src.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if ch.is_ascii_whitespace() {
            continue;
        }

        // Line or block comment.
        if ch == '/' {
            if let Some(&(_, '/')) = chars.peek() {
                for (_, c) in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            if let Some(&(_, '*')) = chars.peek() {
                chars.next();
                let mut prev = '\0';
                for (_, c) in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
                continue;
            }
            toks.push(Tok::Other('/'));
            continue;
        }

        // String or char literal.
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let mut escaped = false;
            for (_, c) in chars.by_ref() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if c == '\\' {
                    escaped = true;
                    continue;
                }
                if c == quote {
                    break;
                }
            }
            toks.push(Tok::StringOrChar);
            continue;
        }

        // C++11 raw string literal: R"delim(...)delim" (or u8R"...", uR"...", UR"...", LR"...")
        if matches!(ch, 'R' | 'u' | 'U' | 'L')
            && let Some(rest) = src.get(idx..)
        {
            let prefix_len = if rest.starts_with("R\"") {
                Some(2)
            } else if rest.starts_with("u8R\"") {
                Some(4)
            } else if rest.starts_with("uR\"")
                || rest.starts_with("UR\"")
                || rest.starts_with("LR\"")
            {
                Some(3)
            } else {
                None
            };
            if let Some(plen) = prefix_len
                && let Some(after_quote) = rest.get(plen..)
                && let Some(paren_off) = after_quote.find('(')
                && paren_off <= 16
                && let Some(delim) = after_quote.get(..paren_off)
                && !delim
                    .bytes()
                    .any(|b| b == b')' || b == b'\\' || b.is_ascii_whitespace())
            {
                let close_pat = format!("){delim}\"");
                let body_start = idx + plen + paren_off + 1;
                let end_pos = src
                    .get(body_start..)
                    .and_then(|body| body.find(&close_pat))
                    .map_or(src.len(), |off| body_start + off + close_pat.len());
                while let Some(&(next_idx, _)) = chars.peek() {
                    if next_idx < end_pos {
                        chars.next();
                    } else {
                        break;
                    }
                }
                toks.push(Tok::StringOrChar);
                continue;
            }
        }

        // Identifier or keyword.
        if ch.is_ascii_alphabetic() || ch == '_' {
            let mut end = idx + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = chars.peek() {
                if next_ch.is_ascii_alphanumeric() || next_ch == '_' {
                    end = next_idx + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            if let Some(word) = src.get(idx..end) {
                toks.push(Tok::Ident(word.to_string()));
            }
            continue;
        }

        // Numeric literal (including C++14 `'` digit separators).
        if ch.is_ascii_digit() {
            while let Some(&(_, next_ch)) = chars.peek() {
                if next_ch.is_ascii_alphanumeric()
                    || next_ch == '_'
                    || next_ch == '.'
                    || next_ch == '\''
                {
                    chars.next();
                } else {
                    break;
                }
            }
            toks.push(Tok::Number);
            continue;
        }

        match ch {
            '(' => toks.push(Tok::LParen),
            ')' => toks.push(Tok::RParen),
            '*' => toks.push(Tok::Star),
            '&' => toks.push(Tok::Amp),
            '.' => toks.push(Tok::Dot),
            '~' | '!' => toks.push(Tok::TildeOrBang),
            '-' => {
                if let Some(&(_, '>')) = chars.peek() {
                    chars.next();
                    toks.push(Tok::Arrow);
                } else if let Some(&(_, '-')) = chars.peek() {
                    chars.next();
                    toks.push(Tok::PlusPlusOrMinusMinus);
                } else {
                    toks.push(Tok::Other('-'));
                }
            }
            '+' => {
                if let Some(&(_, '+')) = chars.peek() {
                    chars.next();
                    toks.push(Tok::PlusPlusOrMinusMinus);
                } else {
                    toks.push(Tok::Other('+'));
                }
            }
            ':' => {
                if let Some(&(_, ':')) = chars.peek() {
                    chars.next();
                    toks.push(Tok::ColonColon);
                } else {
                    toks.push(Tok::Other(':'));
                }
            }
            other => toks.push(Tok::Other(other)),
        }
    }

    toks
}

fn is_member_access(prev: Option<&Tok>) -> bool {
    matches!(prev, Some(Tok::Dot | Tok::Arrow))
}

fn is_expr_start(tok: Option<&Tok>) -> bool {
    matches!(
        tok,
        Some(
            Tok::Ident(_)
                | Tok::Number
                | Tok::StringOrChar
                | Tok::LParen
                | Tok::TildeOrBang
                | Tok::PlusPlusOrMinusMinus
        )
    )
}

const MAX_CAST_TOKENS: usize = 128;

fn is_cast_paren(toks: &[Tok], open_idx: usize, close_idx: Option<usize>) -> Option<usize> {
    let prev = open_idx.checked_sub(1).and_then(|i| toks.get(i));
    if let Some(Tok::Ident(word)) = prev
        && !CAST_PREFIX_KWS.contains(&word.as_str())
    {
        // Preceded by a function name (`foo(...)`) or non-cast keyword (`if (...)`, `sizeof(...)`).
        return None;
    }

    let close_idx = close_idx?;
    if close_idx.saturating_sub(open_idx) > MAX_CAST_TOKENS {
        return None;
    }
    let inner = toks.get(open_idx + 1..close_idx)?;
    if inner.is_empty() {
        return None;
    }

    let after = toks.get(close_idx + 1);

    // Function pointer cast: e.g. `(int (*)(void *))fn`
    let has_fn_ptr_inner = inner
        .windows(3)
        .any(|w| matches!(w, [Tok::LParen, Tok::Star, Tok::RParen]));
    if has_fn_ptr_inner && (is_expr_start(after) || matches!(after, Some(Tok::Star | Tok::Amp))) {
        return Some(close_idx);
    }

    // Pointer/reference cast: `(type *) expr` or `(type * const) expr`.
    // Reject binary expressions like `(a * b)` where `*` is followed by a value.
    let ends_with_ptr_or_qual = (matches!(inner.last(), Some(Tok::Star | Tok::Amp))
        || matches!(
            inner.last(),
            Some(Tok::Ident(w)) if matches!(w.as_str(), "const" | "volatile" | "restrict")
        ))
        && inner.iter().any(|t| matches!(t, Tok::Star | Tok::Amp));
    if ends_with_ptr_or_qual
        && inner.iter().all(|t| {
            matches!(
                t,
                Tok::Ident(_)
                    | Tok::Star
                    | Tok::Amp
                    | Tok::ColonColon
                    | Tok::Other('<' | '>' | ',')
            )
        })
        && (is_expr_start(after)
            || matches!(after, Some(Tok::Star | Tok::Amp | Tok::Other('-' | '+'))))
    {
        return Some(close_idx);
    }

    // Non-pointer type cast: `(int)x`, `(uint32_t)val`, `(const char)c`.
    let all_type_tokens = inner
        .iter()
        .all(|t| matches!(t, Tok::Ident(_) | Tok::ColonColon));
    if !all_type_tokens {
        return None;
    }

    let has_type_kw = inner.iter().any(|t| match t {
        Tok::Ident(w) => C_TYPE_KEYWORDS.contains(&w.as_str()),
        _ => false,
    });
    let single_ident = inner.len() == 1 && matches!(inner.first(), Some(Tok::Ident(_)));

    let is_postfix_inc_dec =
        matches!(after, Some(Tok::PlusPlusOrMinusMinus)) && !is_expr_start(toks.get(close_idx + 2));
    if is_postfix_inc_dec {
        return None;
    }
    // `(fn)(arg)` without a type keyword is a parenthesized function call, not a cast.
    if !has_type_kw && single_ident && matches!(after, Some(Tok::LParen)) {
        return None;
    }

    if (has_type_kw || single_ident)
        && (is_expr_start(after)
            || (has_type_kw && matches!(after, Some(Tok::Star | Tok::Amp | Tok::Other('-' | '+')))))
    {
        return Some(close_idx);
    }

    None
}

/// Analyze a C/C++ function body (or snippet) and count unsafe patterns.
/// Comments and string/character literals are ignored.
#[must_use]
pub fn analyze_c_function_body(src: &str) -> UnsafeCounts {
    let toks = tokenize_c(src);
    let mut match_close: Vec<Option<usize>> = vec![None; toks.len()];
    let mut paren_stack: Vec<usize> = Vec::new();
    for (idx, tok) in toks.iter().enumerate() {
        match tok {
            Tok::LParen => paren_stack.push(idx),
            Tok::RParen => {
                if let Some(open) = paren_stack.pop() {
                    match_close[open] = Some(idx);
                }
            }
            _ => {}
        }
    }
    let mut counts = UnsafeCounts::default();

    let mut i = 0usize;
    while i < toks.len() {
        let prev = i.checked_sub(1).and_then(|idx| toks.get(idx));
        let next = toks.get(i + 1);

        match &toks[i] {
            Tok::Ident(word) => {
                let w = word.as_str();
                if !is_member_access(prev) && matches!(next, Some(Tok::LParen)) {
                    if MANUAL_ALLOC_FNS.contains(&w) {
                        counts.manual_alloc += 1;
                    } else if UNBOUNDED_STR_MEM_FNS.contains(&w) {
                        counts.unbounded_str_mem += 1;
                    }
                }

                if !is_member_access(prev) && SETJMP_LONGJMP_FNS.contains(&w) {
                    counts.setjmp_longjmp += 1;
                }

                if matches!(w, "reinterpret_cast" | "const_cast")
                    && !is_member_access(prev)
                    && matches!(next, Some(Tok::Other('<')))
                {
                    counts.casts += 1;
                }

                if w == "union" && !is_member_access(prev) {
                    counts.unions += 1;
                }

                if w == "goto" && !is_member_access(prev) {
                    counts.gotos += 1;
                }

                if INLINE_ASM_KWS.contains(&w) && !is_member_access(prev) {
                    counts.inline_asm += 1;
                }
            }
            Tok::LParen => {
                let close = match_close.get(i).copied().flatten();
                if let Some(close_idx) = is_cast_paren(&toks, i, close) {
                    counts.casts += 1;
                    i = close_idx + 1;
                    continue;
                }
            }
            _ => {}
        }

        i += 1;
    }

    counts.total_unsafe = counts.manual_alloc
        + counts.unbounded_str_mem
        + counts.casts
        + counts.unions
        + counts.gotos
        + counts.setjmp_longjmp
        + counts.inline_asm;
    counts
}

/// Report unsafe-pattern hot spots across all indexed C and C++ functions in `db_path` under `root`.
pub fn c_unsafe_hotspots(root: &Path, db_path: &Path) -> Result<UnsafeHotspotReport> {
    let conn = crate::open_reader(db_path)?;
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.name, f.id, f.path, COALESCE(s.line, 1), COALESCE(s.end_line, 1), s.signature
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE s.kind IN ('function', 'method')
             ORDER BY f.path, s.line, s.name",
        )
        .context("failed to query functions from code graph")?;

    let rows: Vec<(i64, String, i64, String, usize, usize, String)> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get::<_, i64>(4)?.max(1) as usize,
                r.get::<_, i64>(5)?.max(1) as usize,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let c_rows: Vec<(i64, String, i64, String, usize, usize, String)> = rows
        .into_iter()
        .filter(|(_, _, _, rel_path, _, _, _)| is_c_cpp_path(rel_path))
        .collect();

    let mut caller_counts: HashMap<i64, usize> = HashMap::with_capacity(c_rows.len());
    if !c_rows.is_empty() {
        let mut sym_ids: Vec<i64> = c_rows.iter().map(|r| r.0).collect();
        sym_ids.sort_unstable();
        sym_ids.dedup();
        let mut caller_stmt = conn.prepare(
            "SELECT r.symbol_id, COUNT(DISTINCT r.caller_id)
             FROM refs r
             WHERE r.symbol_id IN (SELECT value FROM json_each(?1))
               AND r.caller_id IS NOT NULL
               AND r.caller_id != r.symbol_id
             GROUP BY r.symbol_id",
        )?;
        for chunk in sym_ids.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let mut qrows = caller_stmt.query([json])?;
            while let Some(r) = qrows.next()? {
                let id: i64 = r.get(0)?;
                let cnt: i64 = r.get(1)?;
                caller_counts.insert(id, cnt.max(0) as usize);
            }
        }
    }

    let guard = crate::read::GuardCtx::new(root);
    let mut file_cache: HashMap<String, (String, Vec<usize>)> = HashMap::new();
    let mut hotspots = Vec::new();

    for (sym_id, name, _file_id, rel_path, line, raw_end_line, signature) in c_rows {
        let end_line = raw_end_line.max(line);
        let caller_count = caller_counts.get(&sym_id).copied().unwrap_or(0);

        if !file_cache.contains_key(&rel_path) {
            let text = match guard.read(&rel_path) {
                Ok(g) => g.text,
                Err(reason) => {
                    bail!("refused to read {rel_path}: {}", reason.code());
                }
            };
            let mut starts = vec![0usize];
            for (i, b) in text.bytes().enumerate() {
                if b == b'\n' {
                    starts.push(i + 1);
                }
            }
            file_cache.insert(rel_path.clone(), (text, starts));
        }

        let Some((file_text, starts)) = file_cache.get(&rel_path) else {
            continue;
        };
        let s_idx = line.saturating_sub(1);
        let body = if s_idx >= starts.len() {
            ""
        } else {
            let from = starts[s_idx];
            let to = starts.get(end_line).copied().unwrap_or(file_text.len());
            &file_text[from..to.max(from)]
        };
        let counts = analyze_c_function_body(body);

        hotspots.push(UnsafeHotspot {
            name,
            path: rel_path,
            line,
            end_line,
            signature,
            caller_count,
            total_unsafe: counts.total_unsafe,
            counts,
        });
    }

    hotspots.sort_by(|a, b| {
        b.total_unsafe
            .cmp(&a.total_unsafe)
            .then_with(|| b.caller_count.cmp(&a.caller_count))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut safest_first = hotspots.clone();
    safest_first.sort_by(|a, b| {
        a.total_unsafe
            .cmp(&b.total_unsafe)
            .then_with(|| b.caller_count.cmp(&a.caller_count))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.name.cmp(&b.name))
    });

    let total_unsafe_patterns = hotspots.iter().map(|h| h.total_unsafe).sum();

    Ok(UnsafeHotspotReport {
        total_functions: hotspots.len(),
        total_unsafe_patterns,
        hotspots,
        safest_first,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_all_seven_unsafe_categories() {
        let src = r#"
void risky(void *raw, const char *in) {
    char *buf = (char *)malloc(64);
    void *more = calloc(2, 16);
    more = realloc(more, 128);
    void *stk = alloca(32);
    strcpy(buf, in);
    strcat(buf, "x");
    sprintf(buf, "%s", in);
    memcpy(more, buf, 10);
    memmove(more, buf, 10);
    memset(buf, 0, 64);
    int n = (int)raw;
    int *p = reinterpret_cast<int *>(raw);
    char *m = const_cast<char *>(in);
    union Data { int i; float f; } u;
    jmp_buf env;
    if (setjmp(env) != 0) {
        goto fail;
    }
    __asm__ volatile("nop");
    asm("nop");
    longjmp(env, 1);
fail:
    free(buf);
    free(more);
    (void)stk;
    (void)n;
    (void)p;
    (void)m;
    (void)u;
}
"#;
        let c = analyze_c_function_body(src);
        assert_eq!(c.manual_alloc, 6); // malloc, calloc, realloc, alloca, 2x free
        assert_eq!(c.unbounded_str_mem, 6); // strcpy, strcat, sprintf, memcpy, memmove, memset
        assert_eq!(c.casts, 9); // (char *), (int), reinterpret_cast, const_cast, 5x (void)
        assert_eq!(c.unions, 1);
        assert_eq!(c.gotos, 1);
        assert_eq!(c.setjmp_longjmp, 2); // setjmp, longjmp
        assert_eq!(c.inline_asm, 2); // __asm__, asm
        assert_eq!(c.total_unsafe, 27);
    }

    #[test]
    fn ignores_comments_and_string_literals() {
        let src = r#"
int safe_fn(int a, int b) {
    // malloc(10); strcpy(dst, src); goto err; asm("nop");
    /*
     * (char *)ptr; union U { int x; }; setjmp(env); longjmp(env, 1);
     * reinterpret_cast<int *>(p); const_cast<char *>(s);
     */
    const char *msg = "malloc free strcpy memcpy goto union asm setjmp (char *)";
    char ch = '"';
    int prod = (a * b);
    if (prod > 0) {
        return (prod);
    }
    (void)msg;
    (void)ch;
    return 0;
}
"#;
        let c = analyze_c_function_body(src);
        assert_eq!(c.manual_alloc, 0);
        assert_eq!(c.unbounded_str_mem, 0);
        assert_eq!(c.casts, 2); // two (void) casts
        assert_eq!(c.unions, 0);
        assert_eq!(c.gotos, 0);
        assert_eq!(c.setjmp_longjmp, 0);
        assert_eq!(c.inline_asm, 0);
        assert_eq!(c.total_unsafe, 2);
    }

    #[test]
    fn ignores_member_names_and_sizeof() {
        let src = r#"
int clean(struct Ops *ops, int x) {
    int sz = sizeof(int);
    ops->free(ops);
    return (x + sz);
}
"#;
        let c = analyze_c_function_body(src);
        assert_eq!(c.total_unsafe, 0);
    }

    #[test]
    fn e2e_indexed_c_workspace_reports_hotspots_callers_and_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        std::fs::write(
            repo.join("util.h"),
            "void safe_leaf(int x);\nvoid medium_fn(void *p, const char *s);\nvoid hot_fn(void *p, const char *s);\n",
        )
        .unwrap();

        std::fs::write(
            repo.join("util.c"),
            r#"#include "util.h"
#include <stdlib.h>
#include <string.h>

void safe_leaf(int x) {
    int y = x + 1;
    if (y > 0) {
        return;
    }
}

void medium_fn(void *p, const char *s) {
    char *buf = (char *)malloc(32);
    strcpy(buf, s);
    free(buf);
}

void hot_fn(void *p, const char *s) {
    char *a = (char *)malloc(64);
    char *b = (char *)calloc(1, 32);
    memcpy(a, s, 8);
    memset(b, 0, 32);
    union Box { int i; long l; } box;
    jmp_buf jb;
    if (setjmp(jb)) {
        goto done;
    }
    __asm__("nop");
done:
    free(a);
    free(b);
    (void)p;
    (void)box;
}
"#,
        )
        .unwrap();

        std::fs::write(
            repo.join("main.c"),
            r#"#include "util.h"

int caller_one(void *p, const char *s) {
    safe_leaf(1);
    medium_fn(p, s);
    return 0;
}

int caller_two(void *p, const char *s) {
    safe_leaf(2);
    hot_fn(p, s);
    return 0;
}
"#,
        )
        .unwrap();

        let db = dir.path().join("code.db");
        crate::index_fast(&repo, &db).unwrap();

        let report = c_unsafe_hotspots(&repo, &db).unwrap();
        assert_eq!(report.total_functions, 5);
        assert!(report.total_unsafe_patterns > 0);

        // Highest unsafe count must be `hot_fn`.
        assert_eq!(report.hotspots[0].name, "hot_fn");
        assert_eq!(report.hotspots[0].path, "util.c");
        assert_eq!(report.hotspots[0].caller_count, 1);
        assert_eq!(report.hotspots[0].counts.manual_alloc, 4); // malloc, calloc, 2x free
        assert_eq!(report.hotspots[0].counts.unbounded_str_mem, 2); // memcpy, memset
        assert_eq!(report.hotspots[0].counts.casts, 4); // 2x (char *), 2x (void)
        assert_eq!(report.hotspots[0].counts.unions, 1);
        assert_eq!(report.hotspots[0].counts.gotos, 1);
        assert_eq!(report.hotspots[0].counts.setjmp_longjmp, 1);
        assert_eq!(report.hotspots[0].counts.inline_asm, 1);
        assert_eq!(report.hotspots[0].total_unsafe, 14);

        // Second highest must be `medium_fn`.
        assert_eq!(report.hotspots[1].name, "medium_fn");
        assert_eq!(report.hotspots[1].caller_count, 1);
        assert_eq!(report.hotspots[1].counts.manual_alloc, 2); // malloc, free
        assert_eq!(report.hotspots[1].counts.unbounded_str_mem, 1); // strcpy
        assert_eq!(report.hotspots[1].counts.casts, 1); // (char *)
        assert_eq!(report.hotspots[1].total_unsafe, 4);

        // `safest_first` places 0-unsafe functions first, with higher caller_count first (`safe_leaf` has 2 callers).
        assert_eq!(report.safest_first[0].name, "safe_leaf");
        assert_eq!(report.safest_first[0].total_unsafe, 0);
        assert_eq!(report.safest_first[0].caller_count, 2);
        assert_eq!(report.migration_order().last().unwrap().name, "hot_fn");

        // Report serializes cleanly to JSON.
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"hot_fn\""));
        assert!(json.contains("\"safest_first\""));
    }

    #[test]
    fn includes_cpp_extensions_from_db() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("widget.cpp"),
            "void cast_it(const void *p) {\n    int *x = reinterpret_cast<int *>(const_cast<void *>(p));\n    (void)x;\n}\n",
        )
        .unwrap();

        let db = dir.path().join("code.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
             CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
                 signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);
             CREATE TABLE refs(symbol_id INTEGER NOT NULL REFERENCES symbols(id), file_id INTEGER NOT NULL REFERENCES files(id),
                 line INTEGER NOT NULL, caller_id INTEGER REFERENCES symbols(id), origin TEXT NOT NULL);
             INSERT INTO files(id, path, sha256) VALUES (1, 'widget.cpp', 'h1');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                 (1, 's1', 'cast_it', 'function', 'void cast_it(const void *p)', 1, 1, 4);",
        )
        .unwrap();
        drop(conn);

        let report = c_unsafe_hotspots(&repo, &db).unwrap();
        assert_eq!(report.total_functions, 1);
        assert_eq!(report.hotspots[0].name, "cast_it");
        assert_eq!(report.hotspots[0].counts.casts, 3); // reinterpret_cast, const_cast, (void)
    }

    #[test]
    fn cast_prefix_keyword_check_handles_cast_and_non_cast_prefixes() {
        let src = r#"
int *f(void *p, int x) {
    if (x)
        return (int *)p;
    else (void)x;
    switch (x) {
    case (int)1:
        break;
    }
    int n = sizeof(int);
    foo(int);
    return (int *)0;
}
"#;
        let c = analyze_c_function_body(src);
        // Counts: `return (int *)p`, `else (void)x`, `case (int)1`, `return (int *)0` = 4 casts.
        // Does NOT count `if (x)`, `sizeof(int)`, or `foo(int)`.
        assert_eq!(c.casts, 4, "{c:?}");
    }

    #[test]
    fn pathological_open_parens_is_linear() {
        let src = "(".repeat(60_000);
        let start = std::time::Instant::now();
        let c = analyze_c_function_body(&src);
        let elapsed = start.elapsed();
        assert_eq!(c.casts, 0);
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "pathological parens took {elapsed:?}"
        );
    }

    #[test]
    fn handles_cpp14_digit_separators_raw_strings_and_non_casts() {
        let src = r#"
            int x = 1'000'000;
            const char *s = R"(hello "world" (int)p)";
            (fn)(arg);
            (x)++;
            int y = (int)z;
        "#;
        let c = analyze_c_function_body(src);
        assert_eq!(c.casts, 1, "only `(int)z` should count as a cast: {c:?}");
    }

    #[test]
    fn includes_cpp_method_symbols_and_extra_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        std::fs::write(
            repo.join("widget.c++"),
            "struct W { void run(void *p) { int *q = (int *)p; } };\n",
        )
        .unwrap();
        let db = repo.join(".footnote.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(crate::SCHEMA).unwrap();
        conn.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'widget.c++', 'h1');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                 (1, 's1', 'W::run', 'method', 'void W::run(void *p)', 1, 1, 1);",
        )
        .unwrap();
        let report = c_unsafe_hotspots(repo, &db).unwrap();
        assert_eq!(report.total_functions, 1);
    }
}
