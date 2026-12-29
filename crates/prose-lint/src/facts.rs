//! `--against <old>`: facts a revision dropped or negations it flipped.

use crate::engine::{Finding, RULES, excerpt};
use crate::markdown::Document;
use crate::tokens::{self, Token};
use std::collections::{BTreeMap, BTreeSet};

/// `(rule id, fact) -> line`, first occurrence.
type Facts = BTreeMap<(&'static str, String), usize>;

const UNITS: [&str; 26] = [
    "ns", "us", "ms", "s", "sec", "seconds", "min", "minutes", "h", "hours", "days", "weeks", "b",
    "kb", "mb", "gb", "tb", "kib", "mib", "gib", "x", "%", "tokens", "words", "lines", "files",
];

fn numbers(line: &str, number: usize, facts: &mut Facts) {
    // The `3.` of an ordered list item is layout, not a fact.
    let line = match crate::markdown::item_body(line.trim()) {
        Some(body) => body,
        None => line,
    };
    let mut rest = line;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        let tail = rest.get(start..).unwrap_or_default();
        let len = tail
            .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
            .unwrap_or(tail.len());
        let (digits, after) = tail.split_at_checked(len).unwrap_or((tail, ""));
        let value = digits.trim_end_matches(['.', ',']).replace(',', "");
        let spaced = after.strip_prefix(' ').unwrap_or(after);
        let unit_len = spaced
            .find(|c: char| !(c.is_ascii_alphabetic() || c == '%'))
            .unwrap_or(spaced.len());
        let unit = spaced.get(..unit_len).unwrap_or_default().to_lowercase();
        let unit = if UNITS.contains(&unit.as_str()) {
            unit.as_str()
        } else {
            ""
        };
        facts
            .entry(("D1-number", format!("{value}{unit}")))
            .or_insert(number);
        rest = after;
    }
}

fn spans(line: &str, number: usize, facts: &mut Facts) {
    for (i, span) in line.split('`').enumerate() {
        if i % 2 == 1 && !span.trim().is_empty() {
            facts
                .entry(("D2-code", span.trim().to_owned()))
                .or_insert(number);
        }
    }
}

fn identifier(word: &str) -> bool {
    let flag = word
        .strip_prefix("--")
        .is_some_and(|w| w.starts_with(|c: char| c.is_ascii_alphabetic()) && !w.contains("--"));
    let inner = word.trim_matches('_');
    let camel = word
        .chars()
        .zip(word.chars().skip(1))
        .any(|(a, b)| a.is_lowercase() && b.is_uppercase());
    flag || inner.contains('_') || word.contains("::") || camel
}

fn words(line: &str, number: usize, facts: &mut Facts) {
    let separator = |c: char| c.is_whitespace() || "`()[]{}<>\"'*,;|".contains(c);
    for word in line.split(separator) {
        if let Some(start) = word.find("http://").or_else(|| word.find("https://")) {
            let url = word.get(start..).unwrap_or_default();
            let url = url.trim_end_matches(['.', ':', '!', '?']);
            facts.entry(("D3-url", url.to_owned())).or_insert(number);
            continue;
        }
        let word = word.trim_end_matches(['.', ':', '!', '?', '=']);
        let word = word.split('=').next().unwrap_or(word);
        if identifier(word) {
            facts
                .entry(("D4-identifier", word.to_owned()))
                .or_insert(number);
        }
    }
}

fn extract(doc: &Document) -> Facts {
    let mut facts = Facts::new();
    for (number, line) in &doc.lines {
        numbers(line, *number, &mut facts);
        spans(line, *number, &mut facts);
        words(line, *number, &mut facts);
    }
    facts
}

const STOPWORDS: [&str; 24] = [
    "a", "an", "the", "is", "are", "was", "were", "be", "it", "its", "this", "that", "and", "or",
    "to", "of", "in", "on", "for", "with", "do", "does", "did", "will",
];

fn negator(word: &str) -> bool {
    matches!(
        word,
        "not" | "no" | "never" | "none" | "cannot" | "without" | "nor" | "neither" | "nothing"
    ) || word.ends_with("n't")
}

struct Sentence {
    line: usize,
    words: BTreeSet<String>,
    negated: bool,
}

/// An odd number of negations, leaving out contrast framing (`not just X`, `not X but Y`) that a revision should drop.
fn negated(sentence: &[Token]) -> bool {
    let mut count = 0usize;
    for (i, token) in sentence.iter().enumerate() {
        if !negator(&token.norm) {
            continue;
        }
        let after = sentence.get(i + 1..).unwrap_or_default();
        let framing = after
            .first()
            .is_some_and(|t| matches!(t.norm.as_str(), "just" | "only" | "merely" | "about"))
            || after
                .iter()
                .take(12)
                .take_while(|t| !matches!(t.norm.as_str(), "," | ";" | ":"))
                .any(|t| t.norm == "but");
        if !framing {
            count += 1;
        }
    }
    count % 2 == 1
}

/// The stem that lets `retry` and `retries` match.
fn stem(word: &str) -> String {
    let stem = ["ies", "ing", "ed", "es", "s", "y"]
        .iter()
        .find_map(|suffix| word.strip_suffix(suffix).filter(|s| s.len() >= 3));
    stem.unwrap_or(word).to_owned()
}

fn sentences(doc: &Document) -> Vec<Sentence> {
    let mut out = Vec::new();
    for block in &doc.blocks {
        let tokens = tokens::tokenize(&block.text, block.first_line);
        for sentence in tokens::sentences(&tokens) {
            let words = sentence
                .iter()
                .filter(|t| t.word && !negator(&t.norm) && !STOPWORDS.contains(&t.norm.as_str()))
                .map(|t| stem(&t.norm))
                .collect();
            out.push(Sentence {
                line: sentence.first().map_or(block.first_line, |t| t.line),
                words,
                negated: negated(sentence),
            });
        }
    }
    out
}

/// At least 60% of the two sentences' content words are shared.
fn alike(a: &BTreeSet<String>, b: &BTreeSet<String>) -> bool {
    let shared = a.intersection(b).count();
    let all = a.len() + b.len() - shared;
    shared * 5 >= all * 3
}

fn finding(id: &str, file: &str, line: usize, detail: &str, text: &str) -> Option<Finding> {
    let rule = RULES.iter().find(|r| r.id == id)?;
    Some(Finding {
        id: id.to_owned(),
        severity: rule.severity,
        verb: rule.verb.to_string(),
        file: file.to_owned(),
        line,
        message: excerpt(&format!("{}: {detail} (old line {line})", rule.message)),
        text: excerpt(text),
    })
}

/// Lines in the findings are lines of the old revision, where the dropped fact is.
pub fn compare(old_source: &str, old: &Document, new: &Document, old_file: &str) -> Vec<Finding> {
    let lines: Vec<&str> = old_source.lines().collect();
    let text = |line: usize| {
        lines
            .get(line.saturating_sub(1))
            .copied()
            .unwrap_or_default()
    };
    let kept = extract(new);
    let new_text: Vec<&str> = new.lines.iter().map(|(_, l)| l.as_str()).collect();
    let new_text = new_text.join("\n");
    let mut out = Vec::new();
    for ((id, fact), line) in extract(old) {
        // Code and identifiers may move in or out of backticks; numbers must match as numbers.
        let present = kept.contains_key(&(id, fact.clone()))
            || (matches!(id, "D2-code" | "D4-identifier") && new_text.contains(&fact));
        if !present {
            out.extend(finding(
                id,
                old_file,
                line,
                &format!("`{fact}`"),
                text(line),
            ));
        }
    }
    let revised = sentences(new);
    for sentence in sentences(old).iter().filter(|s| !s.words.is_empty()) {
        let mut matching = revised
            .iter()
            .filter(|r| alike(&sentence.words, &r.words))
            .peekable();
        if matching.peek().is_some() && matching.all(|r| r.negated != sentence.negated) {
            out.extend(finding(
                "D5-negation",
                old_file,
                sentence.line,
                if sentence.negated {
                    "a negation is gone"
                } else {
                    "a negation appeared"
                },
                text(sentence.line),
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::negated;
    use crate::tokens;

    fn is_negated(text: &str) -> bool {
        negated(&tokens::tokenize(text, 1))
    }

    #[test]
    fn negation_with_but_after_comma_stays_negated() {
        assert!(is_negated(
            "The daemon does not retry failed writes, but logs the error."
        ));
        assert!(is_negated(
            "The daemon does not retry failed writes; but it logs the error."
        ));
        assert!(!is_negated("It is not just a cache, but a database."));
        assert!(!is_negated("It is not a bug but a feature."));
    }
}
