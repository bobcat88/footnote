//! Runs the phrase rules and the structural checks over one document.

use crate::markdown::{self, Block, Document, Kind};
use crate::pattern::{Rule, Severity, Tok};
use crate::profile::Profile;
use crate::rulefile::{LoadedRule, sanitize};
use crate::tokens::{self, Token};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

mod builtin {
    use crate::pattern::{Pattern, Rule, Severity, Tok};
    use std::borrow::Cow;
    include!(concat!(env!("OUT_DIR"), "/rules.rs"));
}

pub use builtin::RULES;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub id: String,
    pub severity: Severity,
    pub verb: String,
    pub file: String,
    pub line: usize,
    pub message: String,
    pub text: String,
}

/// Whether `selector` (`P6` or `P6-dash`) names the rule `id`.
pub fn names(selector: &str, id: &str) -> bool {
    id.strip_prefix(selector)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

pub fn excerpt(line: &str) -> String {
    sanitize(line.trim()).chars().take(120).collect()
}

pub struct Linter {
    pub profile: Profile,
    pub disabled: Vec<String>,
    custom: Vec<Rule>,
    custom_index: HashMap<String, Vec<(usize, usize)>>,
}

/// The end of a match of `pattern` that starts at `at`.
fn matches(pattern: &[Tok], tokens: &[Token], at: usize) -> Option<usize> {
    let Some((head, rest)) = pattern.split_first() else {
        return Some(at);
    };
    match head {
        Tok::Anchor => {
            let starts = at
                .checked_sub(1)
                .and_then(|i| tokens.get(i))
                .is_none_or(|t| t.terminal);
            starts.then(|| matches(rest, tokens, at)).flatten()
        }
        Tok::Word(alternatives) => {
            let token = tokens.get(at)?;
            alternatives
                .iter()
                .any(|a| a.as_ref() == token.norm)
                .then(|| matches(rest, tokens, at + 1))
                .flatten()
        }
        Tok::Gap(max) => {
            for skip in 0..=usize::from(*max) {
                if let Some(end) = matches(rest, tokens, at + skip) {
                    return Some(end);
                }
                if tokens
                    .get(at + skip)
                    .is_none_or(|t| t.terminal || t.norm == ";")
                {
                    break;
                }
            }
            None
        }
        Tok::NextSentence => {
            let end = tokens.iter().skip(at).take(24).position(|t| t.terminal)?;
            matches(rest, tokens, at + end + 1)
        }
    }
}

fn excluded(rule: &Rule, tokens: &[Token], start: usize, end: usize) -> bool {
    !rule.exclude_near.is_empty()
        && tokens
            .iter()
            .take(end + 3)
            .skip(start.saturating_sub(3))
            .any(|t| rule.exclude_near.iter().any(|w| w.as_ref() == t.norm))
}

const LABEL_STOPWORDS: [&str; 12] = [
    "what", "when", "where", "which", "with", "from", "that", "this", "more", "into", "your",
    "their",
];

/// `**Speed:** speed improved`: a content word of the label opens the text after it.
fn restates_label(line: &str) -> bool {
    let Some(body) = markdown::item_body(line.trim()).and_then(|b| b.strip_prefix("**")) else {
        return false;
    };
    let Some((label, after)) = body.split_once("**") else {
        return false;
    };
    if !label.ends_with(':') && !after.starts_with(':') {
        return false;
    }
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let opening: Vec<String> = words(after).into_iter().take(6).collect();
    words(label)
        .iter()
        .filter(|w| w.len() >= 4 && !LABEL_STOPWORDS.contains(&w.as_str()))
        .any(|w| opening.iter().any(|o| o.starts_with(w.as_str())))
}

fn is_emoji(c: char) -> bool {
    matches!(c, '\u{1f300}'..='\u{1faff}' | '\u{2600}'..='\u{27bf}')
}

/// Non-overlapping `one, two, and three` runs of one to three words each; returns the line of each.
fn triads(tokens: &[Token]) -> Vec<usize> {
    let is = |i: usize, s: &str| tokens.get(i).is_some_and(|t| t.norm == s);
    let word = |i: usize| tokens.get(i).is_some_and(|t| t.word);
    let mut out = Vec::new();
    let mut next = 0;
    for (i, token) in tokens.iter().enumerate() {
        if i < next || token.norm != "," || !i.checked_sub(1).is_some_and(word) {
            continue;
        }
        for n in 1..=3 {
            let second = i + 1 + n;
            if (i + 1..second).all(word)
                && is(second, ",")
                && is(second + 1, "and")
                && word(second + 2)
            {
                out.push(token.line);
                next = second + 3;
                break;
            }
        }
    }
    out
}

/// Findings of one document, with the counts its budgets need.
struct Run<'a> {
    linter: &'a Linter,
    file: &'a str,
    lines: Vec<&'a str>,
    out: Vec<Finding>,
    seen: BTreeSet<(String, usize)>,
    words: usize,
    dashes: usize,
    first_dash: usize,
    triads: usize,
    bold_run: usize,
    bold_start: usize,
    rhythm: Vec<usize>,
}

impl Run<'_> {
    fn push(&mut self, rule: &Rule, line: usize, message: Option<String>) {
        if !self.seen.insert((rule.id.to_string(), line)) {
            return;
        }
        self.out.push(Finding {
            id: rule.id.to_string(),
            severity: rule.severity,
            verb: rule.verb.to_string(),
            file: self.file.to_owned(),
            line,
            message: message.unwrap_or_else(|| rule.message.to_string()),
            text: self
                .lines
                .get(line.saturating_sub(1))
                .map_or_else(String::new, |l| excerpt(l)),
        });
    }

    fn builtin(&mut self, id: &str, line: usize, message: Option<String>) {
        if let Some(rule) = RULES.iter().find(|r| r.id == id) {
            self.push(rule, line, message);
        }
    }

    fn phrases(&mut self, tokens: &[Token]) {
        let linter = self.linter;
        for (at, token) in tokens.iter().enumerate() {
            let word = token.norm.as_str();
            let from = builtin::INDEX.partition_point(|(w, _, _)| *w < word);
            let core = builtin::INDEX
                .iter()
                .skip(from)
                .take_while(|(w, _, _)| *w == word)
                .map(|&(_, r, p)| (RULES.get(usize::from(r)), usize::from(p)));
            let custom = linter
                .custom_index
                .get(word)
                .into_iter()
                .flatten()
                .map(|&(r, p)| (linter.custom.get(r), p));
            for (rule, p) in core.chain(custom) {
                let Some(rule) = rule else { continue };
                let Some(pattern) = rule.patterns.get(p) else {
                    continue;
                };
                if let Some(end) = matches(&pattern.0, tokens, at)
                    && !excluded(rule, tokens, at, end)
                {
                    self.push(rule, token.line, None);
                }
            }
        }
    }

    fn punctuation(&mut self, block: &Block) {
        for (offset, text) in block.text.split('\n').enumerate() {
            let line = block.first_line + offset;
            let dashes = text.matches('\u{2014}').count() + text.matches(" \u{2013} ").count();
            if dashes > 0 {
                self.dashes += dashes;
                if self.first_dash == 0 {
                    self.first_dash = line;
                }
                if self.linter.profile.each_dash {
                    self.builtin("P6-dash", line, None);
                }
            }
            if text.contains(['\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}']) {
                self.builtin("P8-quotes", line, None);
            }
        }
    }

    fn lengths(&mut self, block: &Block, tokens: &[Token]) {
        let max = self.linter.profile.max_words;
        for sentence in tokens::sentences(tokens) {
            let words = tokens::word_count(sentence);
            let line = sentence.first().map_or(block.first_line, |t| t.line);
            if max > 0 && words > max {
                let message = format!("{words}-word sentence: split it");
                self.builtin("P9-long", line, Some(message));
            }
            if self.linter.profile.rhythm && block.kind == Kind::Paragraph && words >= 4 {
                self.rhythm.push(words);
                let window = self.rhythm.iter().rev().take(8);
                let (low, high) = window.fold((usize::MAX, 0), |(l, h), &n| (l.min(n), h.max(n)));
                if self.rhythm.len() >= 8 && high - low <= 4 {
                    self.builtin("P16-rhythm", line, None);
                    self.rhythm.clear();
                }
            }
        }
    }

    fn block(&mut self, block: &Block) {
        let tokens = tokens::tokenize(&block.text, block.first_line);
        self.words += tokens::word_count(&tokens);
        self.phrases(&tokens);
        self.punctuation(block);
        self.lengths(block, &tokens);
        let first = block.raw.split('\n').next().unwrap_or_default();
        // Without inline code and URLs: a command that repeats the label's word is not prose restating it.
        let prose = block.text.split('\n').next().unwrap_or_default();
        if block.kind != Kind::Paragraph && prose.contains(is_emoji) {
            self.builtin("P14-emoji", block.first_line, None);
        }
        if block.kind == Kind::Heading {
            self.rhythm.clear();
        }
        if block.kind == Kind::Item && self.linter.profile.labels && restates_label(prose) {
            self.builtin("P7-label", block.first_line, None);
        }
        if block.kind == Kind::Item
            && markdown::item_body(first.trim()).is_some_and(|b| b.starts_with("**"))
        {
            if self.bold_run == 0 {
                self.bold_start = block.first_line;
            }
            self.bold_run += 1;
            if self.bold_run == self.linter.profile.bold_run {
                self.builtin("P15-bold-bullets", self.bold_start, None);
            }
        } else {
            self.bold_run = 0;
        }
        if block.kind == Kind::Paragraph && self.linter.profile.triads {
            for (in_block, line) in triads(&tokens).into_iter().enumerate() {
                self.triads += 1;
                if in_block >= 1 || self.triads >= 3 {
                    self.builtin("P10-triad", line, None);
                }
            }
        }
    }
}

impl Linter {
    pub fn new(profile: Profile) -> Self {
        Linter {
            profile,
            disabled: Vec::new(),
            custom: Vec::new(),
            custom_index: HashMap::new(),
        }
    }

    /// Add a rule pack's rules. Built-in ids and ids already added are refused.
    pub fn add_rules(&mut self, rules: Vec<LoadedRule>) -> Result<(), String> {
        for LoadedRule { rule, .. } in rules {
            if RULES.iter().chain(&self.custom).any(|r| r.id == rule.id) {
                return Err(format!("rule id {} is already taken", rule.id));
            }
            let r = self.custom.len();
            for (p, pattern) in rule.patterns.iter().enumerate() {
                let first = pattern.0.iter().find(|t| !matches!(t, Tok::Anchor));
                if let Some(Tok::Word(alternatives)) = first {
                    for word in alternatives.iter().map(Cow::as_ref) {
                        let entry = self.custom_index.entry(word.to_owned()).or_default();
                        entry.push((r, p));
                    }
                }
            }
            self.custom.push(rule);
        }
        Ok(())
    }

    pub fn rule(&self, id: &str) -> impl Iterator<Item = &Rule> {
        RULES
            .iter()
            .chain(&self.custom)
            .filter(move |r| names(id, &r.id))
    }

    /// Drop disabled and `stet` findings, then sort.
    pub fn settle(&self, doc: &Document, findings: &mut Vec<Finding>) {
        findings.retain(|f| {
            !self.disabled.iter().any(|d| names(d, &f.id))
                && !doc
                    .stets
                    .iter()
                    .any(|s| (s.from..=s.to).contains(&f.line) && names(&s.rule, &f.id))
        });
        findings.sort_by(|a, b| (a.line, &a.id).cmp(&(b.line, &b.id)));
    }

    pub fn lint_document(&self, source: &str, doc: &Document, file: &str) -> Vec<Finding> {
        let mut run = Run {
            linter: self,
            file,
            lines: source.lines().collect(),
            out: Vec::new(),
            seen: BTreeSet::new(),
            words: 0,
            dashes: 0,
            first_dash: 0,
            triads: 0,
            bold_run: 0,
            bold_start: 0,
            rhythm: Vec::new(),
        };
        for block in &doc.blocks {
            run.block(block);
        }
        let (dashes, words) = (run.dashes, run.words);
        let dashes_u64 = u64::try_from(dashes).unwrap_or(u64::MAX);
        let words_u64 = u64::try_from(words).unwrap_or(u64::MAX);
        if dashes >= 3
            && (words < 500 || dashes_u64.saturating_mul(1000) > words_u64.saturating_mul(2))
        {
            let tenths = dashes_u64.saturating_mul(10_000) / words_u64.max(1);
            let (whole, tenth) = (tenths / 10, tenths % 10);
            let message =
                format!("em-dash density: {dashes} in {words} words ({whole}.{tenth}/1k)");
            run.builtin("P6-dash-density", run.first_dash, Some(message));
        }
        let mut findings = run.out;
        self.settle(doc, &mut findings);
        findings
    }

    pub fn lint(&self, source: &str, file: &str) -> Vec<Finding> {
        self.lint_document(source, &markdown::parse(source), file)
    }
}
