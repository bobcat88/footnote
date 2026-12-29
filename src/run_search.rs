//! Search inside a stored output handle (#644): `footnote output <id> --search <pattern>`.
//!
//! The pattern is a plain substring, or a regular expression with `--regex`. The stored text is cut into error blocks, a
//! block that holds a matching line is a hit, and identical hits are returned once with a repeat count, newest first.
//!
//! Blocks recognised (everything else is a block of one line):
//! - `test-output`: a libtest `---- <test> stdout ----` section, up to the next section, `failures:` or `test result:`;
//! - `pytest-failure`: a pytest `____ <test> ____` section, up to the next one or the `==== summary ====` rule;
//! - `rust-panic`: `thread '<name>' panicked at …` with the message, `note:` and backtrace lines, up to a blank line,
//!   a dated log line or the next block;
//! - `compiler-diagnostic`: a rustc/cargo `error…:` or `warning…:` with its `-->`, `|`, `= note`, `= help` lines;
//! - `python-traceback`: `Traceback (most recent call last):`, the indented frames and the exception line.
//!
//! Two hits are identical when they match after the volatile parts are normalised (see [`normalize_line`]): ANSI colour
//! codes, timestamps and clock times, durations (`0.12s`, `35ms`), thread ids (`ThreadId(7)`, `thread 'x' (4121)`),
//! process ids, hexadecimal addresses and 16-or-more-digit hashes (including `::h<16 hex>` symbol hashes), temp-dir names
//! (`.tmpAb12Cd`) and trailing white space. Other numbers are kept, so a panic at another line is another block.
//!
//! Safety, as for every read of a handle: a text over the 8 MiB store cap, or one the credential scan flags, is refused,
//! and only lines of the stored text come back (cut at 300 characters, at most 40 lines per block, 16 KiB per page).
use crate::run::{MAX_STORE_BYTES, contains_secrets, strip_ansi_cow};
use anyhow::{Context, Result, bail};
use regex::{Captures, Regex};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::HashMap, sync::OnceLock};

/// Most bytes of block text in one page of results. A page always holds at least one block.
pub const RESULT_MAX_BYTES: usize = 16 * 1024;
/// Most lines shown for one block; the line range is printed so the rest can be read with `--lines`.
const BLOCK_MAX_LINES: usize = 40;
/// Longest line shown, in characters.
const LINE_MAX_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    TestOutput,
    PytestFailure,
    RustPanic,
    Diagnostic,
    PyTraceback,
    Line,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::TestOutput => "test-output",
            Self::PytestFailure => "pytest-failure",
            Self::RustPanic => "rust-panic",
            Self::Diagnostic => "compiler-diagnostic",
            Self::PyTraceback => "python-traceback",
            Self::Line => "line",
        }
    }
}

/// How the pattern is compared with a line.
pub enum Matcher {
    Plain(String),
    Regex(Regex),
}

impl Matcher {
    pub fn new(pattern: &str, regex: bool) -> Result<Self> {
        if pattern.is_empty() {
            bail!("--search needs a non-empty pattern");
        }
        if regex {
            let re = Regex::new(pattern).with_context(|| format!("invalid --regex `{pattern}`"))?;
            Ok(Self::Regex(re))
        } else {
            Ok(Self::Plain(pattern.to_string()))
        }
    }

    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Plain(p) => line.contains(p.as_str()),
            Self::Regex(re) => re.is_match(line),
        }
    }
}

/// One group of identical hits.
struct Group {
    kind: Kind,
    count: usize,
    first_line: usize,
    /// Newest occurrence, as a half-open range of 0-based line indexes.
    last: (usize, usize),
}

#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("static pattern"))
}

fn leading_spaces(s: &str) -> usize {
    s.len() - s.trim_start_matches([' ', '\t']).len()
}

fn is_test_section_start(l: &str) -> bool {
    l.starts_with("---- ")
        && l.ends_with(" ----")
        && (l.ends_with(" stdout ----") || l.ends_with(" stderr ----"))
}

fn is_test_section_end(l: &str) -> bool {
    (l.starts_with("---- ") && l.ends_with(" ----"))
        || l == "failures:"
        || l.starts_with("test result:")
}

fn is_pytest_header(l: &str) -> bool {
    l.len() > 6 && l.starts_with("__") && l.ends_with("__") && l.trim_matches('_').starts_with(' ')
}

fn is_pytest_rule(l: &str) -> bool {
    l.starts_with("==") && l.ends_with("==")
}

fn is_panic_start(l: &str) -> bool {
    l.starts_with("thread '") && l.contains("panicked at ")
}

fn is_diag_start(l: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    (l.starts_with("error") || l.starts_with("warning"))
        && re(&RE, r"^(?:error|warning)(?:\[[A-Za-z0-9]+\])?: ").is_match(l)
}

fn is_diag_continuation(l: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(
        &RE,
        r"^(?:\s*-->|\s*:::|\s*\.\.\.|\s*\d*\s*\||\s*=\s|(?:note|help)(?:\[[A-Za-z0-9_-]+\])?: )",
    )
    .is_match(l)
}

fn is_traceback_start(l: &str) -> bool {
    l.starts_with("Traceback (most recent call last):")
}

/// A service log line that begins with a date, with or without a leading `[`: it ends a panic that has no blank line after it.
fn is_log_line(l: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"^\[?\d{4}-\d{2}-\d{2}").is_match(l)
}

fn is_block_start(l: &str) -> bool {
    is_test_section_start(l)
        || is_pytest_header(l)
        || is_panic_start(l)
        || is_diag_start(l)
        || is_traceback_start(l)
}

/// Drop blank lines at the end of `start..end`.
fn trim_end(lines: &[Cow<str>], start: usize, mut end: usize) -> usize {
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    end
}

/// The block that begins at line `i`, as `(kind, end)`; `end` is exclusive. A line that starts nothing is a block of one.
fn block_at(lines: &[Cow<str>], i: usize) -> (Kind, usize) {
    let n = lines.len();
    let l: &str = &lines[i];
    if is_test_section_start(l) {
        let mut j = i + 1;
        while j < n && !is_test_section_end(&lines[j]) {
            j += 1;
        }
        return (Kind::TestOutput, trim_end(lines, i, j));
    }
    if is_pytest_header(l) {
        let mut j = i + 1;
        while j < n && !is_pytest_header(&lines[j]) && !is_pytest_rule(&lines[j]) {
            j += 1;
        }
        return (Kind::PytestFailure, trim_end(lines, i, j));
    }
    if is_panic_start(l) {
        let mut j = i + 1;
        while j < n
            && !lines[j].trim().is_empty()
            && !is_block_start(&lines[j])
            && !is_log_line(&lines[j])
        {
            j += 1;
        }
        return (Kind::RustPanic, j);
    }
    if is_traceback_start(l) {
        let mut j = i + 1;
        while j < n && (lines[j].starts_with(' ') || lines[j].starts_with('\t')) {
            j += 1;
        }
        // The exception line, flush left, closes the traceback.
        if j < n && !lines[j].trim().is_empty() && !is_traceback_start(&lines[j]) {
            j += 1;
        }
        return (Kind::PyTraceback, j);
    }
    if is_diag_start(l) {
        let mut j = i + 1;
        let mut wrapped = false;
        while j < n {
            let next: &str = &lines[j];
            if is_diag_continuation(next) {
                wrapped = next.trim_start().starts_with('=');
            } else if wrapped && leading_spaces(next) >= 5 && !next.trim().is_empty() {
                // A `= note:` text that wraps onto an indented line.
            } else {
                break;
            }
            j += 1;
        }
        return (Kind::Diagnostic, j);
    }
    (Kind::Line, i + 1)
}

/// Replace the parts of a line that change from one run to the next (see the module notes for the list).
fn normalize_line(line: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let rx = re(
        &RE,
        concat!(
            r"(?P<ts>\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?)",
            r"|(?P<clock>\b\d{2}:\d{2}:\d{2}(?:\.\d+)?\b)",
            r"|(?P<sym>\bh[0-9a-f]{16}\b)",
            r"|(?P<hex>\b0x[0-9a-fA-F]+\b)",
            r"|(?P<tid>ThreadId\(\d+\))",
            r"|(?P<tpan>\(\d+\) panicked at)",
            r"|(?P<pid>\b(?:pid|PID)[ :=]+)\d+",
            r"|(?P<dur>\b\d+(?:\.\d+)?\s?(?:ns|\u{b5}s|us|ms|s|secs?|seconds?|min)\b)",
            r"|(?P<tmp>\.tmp[A-Za-z0-9]{6,})",
            r"|(?P<hash>\b[0-9a-f]{16,}\b)",
        ),
    );
    rx.replace_all(line.trim_end(), |c: &Captures| {
        if c.name("ts").is_some() || c.name("clock").is_some() {
            "<time>".to_string()
        } else if c.name("sym").is_some() {
            "h<hash>".to_string()
        } else if c.name("hex").is_some() {
            "<addr>".to_string()
        } else if c.name("tid").is_some() {
            "ThreadId(<id>)".to_string()
        } else if c.name("tpan").is_some() {
            "(<id>) panicked at".to_string()
        } else if let Some(p) = c.name("pid") {
            format!("{}<n>", p.as_str())
        } else if c.name("dur").is_some() {
            "<dur>".to_string()
        } else if c.name("tmp").is_some() {
            ".tmp<id>".to_string()
        } else {
            "<hash>".to_string()
        }
    })
    .into_owned()
}

fn clip(line: &str) -> Cow<'_, str> {
    match line.char_indices().nth(LINE_MAX_CHARS) {
        Some((cut, _)) => Cow::Owned(format!("{}...", &line[..cut])),
        None => Cow::Borrowed(line),
    }
}

fn render_group(g: &Group, lines: &[Cow<str>], id: &str, out: &mut String) {
    let (start, end) = g.last;
    let repeat = if g.count > 1 {
        format!(" x{} (first at line {})", g.count, g.first_line + 1)
    } else {
        String::new()
    };
    let range = if end - start > 1 {
        format!("lines {}-{}", start + 1, end)
    } else {
        format!("line {}", start + 1)
    };
    out.push_str(&format!(
        "== {}{repeat}, newest at {range} ==\n",
        g.kind.as_str()
    ));
    for (k, line) in lines[start..end].iter().enumerate().take(BLOCK_MAX_LINES) {
        out.push_str(&format!("{}: {}\n", start + k + 1, clip(line)));
    }
    if end - start > BLOCK_MAX_LINES {
        let shown_to = start + BLOCK_MAX_LINES;
        out.push_str(&format!(
            "... {} more lines: footnote output {id} --lines {}:{}\n",
            end - shown_to,
            shown_to + 1,
            end
        ));
    }
}

/// Search the stored text of handle `id`. `skip` is the number of result blocks of earlier pages.
pub fn search(id: &str, text: &str, matcher: &Matcher, skip: usize) -> Result<Value> {
    if text.len() > MAX_STORE_BYTES {
        bail!(
            "output handle `{id}` is over the {} MiB store cap; read it with --grep and --tail instead",
            MAX_STORE_BYTES / (1024 * 1024)
        );
    }
    if contains_secrets(text) {
        bail!(
            "output handle `{id}` holds text that looks like a credential; refusing to return any of it"
        );
    }
    let lines: Vec<Cow<str>> = text.lines().map(strip_ansi_cow).collect();
    if lines.iter().any(|l| contains_secrets(l)) {
        bail!(
            "output handle `{id}` holds text that looks like a credential; refusing to return any of it"
        );
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut occurrences = 0usize;
    let mut i = 0;
    while i < lines.len() {
        let (kind, end) = block_at(&lines, i);
        if lines[i..end].iter().any(|l| matcher.is_match(l)) {
            occurrences += 1;
            let key = format!(
                "{}\n{}",
                kind.as_str(),
                lines[i..end]
                    .iter()
                    .map(|l| normalize_line(l))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            if let Some(&g) = index.get(&key) {
                groups[g].count += 1;
                groups[g].last = (i, end);
            } else {
                index.insert(key, groups.len());
                groups.push(Group {
                    kind,
                    count: 1,
                    first_line: i,
                    last: (i, end),
                });
            }
        }
        i = end;
    }
    // Newest first: the group whose latest occurrence is lowest in the file comes last.
    groups.sort_by_key(|g| std::cmp::Reverse(g.last.0));
    let total_blocks = groups.len();

    let mut content = String::new();
    let mut returned = 0usize;
    for g in groups.iter().skip(skip) {
        let before = content.len();
        render_group(g, &lines, id, &mut content);
        if returned > 0 && content.len() > RESULT_MAX_BYTES {
            content.truncate(before);
            break;
        }
        returned += 1;
    }
    let next_skip = (skip + returned < total_blocks).then_some(skip + returned);
    let pattern = match matcher {
        Matcher::Plain(p) => p.as_str(),
        Matcher::Regex(r) => r.as_str(),
    };
    Ok(json!({
        "id": id,
        "search": pattern,
        "regex": matches!(matcher, Matcher::Regex(_)),
        "total_lines": lines.len(),
        "matches": occurrences,
        "blocks": total_blocks,
        "skip": skip,
        "returned_blocks": returned,
        "next_skip": next_skip,
        "content": content.trim_end(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, pat: &str) -> Value {
        search("h-test", text, &Matcher::new(pat, false).unwrap(), 0).unwrap()
    }

    #[test]
    fn normalises_volatile_parts() {
        let a = normalize_line(
            "thread 'main' (4121) panicked at src/a.rs:5:9: ok in 0.12s ThreadId(3) 0x7ff6a1b2",
        );
        let b = normalize_line(
            "thread 'main' (88) panicked at src/a.rs:5:9: ok in 31ms ThreadId(12) 0x1234",
        );
        assert_eq!(a, b);
        assert_ne!(
            normalize_line("src/a.rs:5:9"),
            normalize_line("src/a.rs:6:9")
        );
        assert_eq!(
            normalize_line("2026-11-24T10:11:12.345Z  at core::panic::h0123456789abcdef"),
            normalize_line("2025-01-02 03:04:05  at core::panic::hfedcba9876543210")
        );
    }

    #[test]
    fn diagnostic_block_keeps_its_notes_and_stops_at_blank() {
        let text = "error[E0308]: mismatched types\n  --> src/a.rs:3:5\n   |\n3  |     x\n   |     ^ expected `u8`\n   = note: expected type `u8`\n           found type `i32`\n   = help: try .into()\n\nnext line\n";
        let v = run(text, "mismatched");
        let c = v["content"].as_str().unwrap();
        assert!(c.contains("compiler-diagnostic"), "{c}");
        assert!(
            c.contains("found type `i32`") && c.contains("= help"),
            "{c}"
        );
        assert!(!c.contains("next line"), "{c}");
    }

    #[test]
    fn python_traceback_ends_at_the_exception_line_and_repeats_group() {
        let tb = |addr: &str, secs: &str| {
            format!(
                "Traceback (most recent call last):
  File \"a.py\", line 3, in f
    g()
ValueError: bad <obj at {addr}> after {secs}
"
            )
        };
        let text = format!(
            "{}ok
{}trailing line
",
            tb("0x7f12ab", "1.5s"),
            tb("0x55d0c1", "20ms")
        );
        let v = run(&text, "ValueError");
        assert_eq!(v["blocks"], 1, "{v}");
        let c = v["content"].as_str().unwrap();
        assert!(
            c.starts_with("== python-traceback x2 (first at line 1), newest at lines 6-9 =="),
            "{c}"
        );
        assert!(!c.contains("trailing line"), "{c}");
    }

    #[test]
    fn pages_with_skip_and_reports_next() {
        let mut text = String::new();
        for i in 0..50 {
            text.push_str(&format!("error: failure number {i} {}\n", "x".repeat(900)));
        }
        let first = run(&text, "failure number");
        assert_eq!(first["blocks"], 50);
        let next = first["next_skip"].as_u64().unwrap() as usize;
        assert!((1..50).contains(&next), "{first}");
        assert!(first["content"].as_str().unwrap().len() <= RESULT_MAX_BYTES + 400);
        let second = search(
            "h-test",
            &text,
            &Matcher::new("failure number", false).unwrap(),
            next,
        )
        .unwrap();
        assert!(
            second["content"]
                .as_str()
                .unwrap()
                .contains(&format!("failure number {}", 49 - next))
        );
    }

    #[test]
    fn long_blocks_are_cut_with_a_pointer_to_lines() {
        let mut text = String::from("thread 'main' panicked at src/a.rs:1:1:\nboom\n");
        for i in 0..100 {
            text.push_str(&format!("  {i}: frame_{i}\n"));
        }
        let c = run(&text, "boom")["content"].as_str().unwrap().to_string();
        assert!(c.contains("--lines 41:102"), "{c}");
        assert!(!c.contains("frame_90"), "{c}");
    }

    #[test]
    fn refuses_a_credential_and_an_oversize_text() {
        let m = Matcher::new("x", false).unwrap();
        assert!(search("h-t", "x ghp_1234567890abcdef1234567890abcdef\n", &m, 0).is_err());
        assert!(search("h-t", &"x\n".repeat(MAX_STORE_BYTES), &m, 0).is_err());
    }

    #[test]
    fn refuses_ansi_split_credential() {
        let m = Matcher::new("token", false).unwrap();
        let text = "token ghp_\x1b[31m1234567890abcdef1234567890abcdef\x1b[0m\n";
        assert!(search("h-t", text, &m, 0).is_err());
    }

    #[test]
    fn rows_across_blocks_are_returned_in_descending_line_order() {
        let text = "test a ... FAILED\nline\ntest b ... FAILED\nline\ntest c ... FAILED\nline\ntest d ... FAILED\n";
        let v = run(text, "... FAILED");
        assert_eq!(v["blocks"], 4, "{v}");
        let rows: Vec<usize> = v["content"]
            .as_str()
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("=="))
            .filter_map(|l| l.split_once(": ")?.0.parse().ok())
            .collect();
        assert_eq!(rows, vec![7, 5, 3, 1]);
    }
}
