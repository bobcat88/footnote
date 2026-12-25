//! Rule types and the phrase pattern syntax. Also compiled into `build.rs`, so it uses `std` only.
//!
//! A pattern is space-separated: `word|other` (alternatives), `,` or `!` (punctuation), `~8` (skip up to eight
//! words inside the sentence), `^` (sentence start) and `.` (the sentence ends and the next one starts here).

use std::borrow::Cow;

pub const MAX_TOKENS: usize = 16;
pub const MAX_GAP: u8 = 32;
/// Each gap multiplies the positions tried, so a rule pack cannot stack them.
pub const MAX_GAPS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Fail,
    Warn,
}

impl Severity {
    pub fn name(self) -> &'static str {
        match self {
            Severity::Fail => "FAIL",
            Severity::Warn => "WARN",
        }
    }
}

/// What the writer should do about a finding.
pub const VERBS: [&str; 6] = [
    "cut",
    "state-directly",
    "add-specific",
    "merge",
    "specify",
    "vary",
];

#[derive(Debug, Clone)]
pub enum Tok {
    Word(Cow<'static, [Cow<'static, str>]>),
    Gap(u8),
    Anchor,
    NextSentence,
}

#[derive(Debug, Clone)]
pub struct Pattern(pub Cow<'static, [Tok]>);

#[derive(Debug, Clone)]
pub struct Rule {
    pub id: Cow<'static, str>,
    pub severity: Severity,
    pub verb: Cow<'static, str>,
    pub message: Cow<'static, str>,
    /// Empty for the structural rules the engine implements itself.
    pub patterns: Cow<'static, [Pattern]>,
    /// A match with one of these words within three words of it is not reported.
    pub exclude_near: Cow<'static, [Cow<'static, str>]>,
    pub bad: Cow<'static, str>,
    pub good: Cow<'static, str>,
}

pub fn compile(source: &str) -> Result<Pattern, String> {
    let mut toks = Vec::new();
    for part in source.split_whitespace() {
        let tok = if part == "^" {
            Tok::Anchor
        } else if part == "." {
            Tok::NextSentence
        } else if let Some(n) = part.strip_prefix('~') {
            let n: u8 = n.parse().map_err(|_| format!("bad gap `{part}`"))?;
            if n == 0 || n > MAX_GAP {
                return Err(format!("gap `{part}` outside 1..={MAX_GAP}"));
            }
            Tok::Gap(n)
        } else {
            let words: Vec<Cow<'static, str>> = part
                .split('|')
                .filter(|w| !w.is_empty())
                .map(|w| Cow::Owned(w.to_lowercase().replace('\u{2019}', "'")))
                .collect();
            if words.is_empty() {
                return Err(format!("empty alternative in `{source}`"));
            }
            Tok::Word(Cow::Owned(words))
        };
        toks.push(tok);
        if toks.len() > MAX_TOKENS {
            return Err(format!(
                "pattern longer than {MAX_TOKENS} parts: `{source}`"
            ));
        }
    }
    if toks.iter().filter(|t| matches!(t, Tok::Gap(_))).count() > MAX_GAPS {
        return Err(format!("more than {MAX_GAPS} gaps: `{source}`"));
    }
    let first_word = toks.iter().find(|t| !matches!(t, Tok::Anchor));
    if !matches!(first_word, Some(Tok::Word(_))) {
        return Err(format!("pattern must start with a word: `{source}`"));
    }
    Ok(Pattern(Cow::Owned(toks)))
}
