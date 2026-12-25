//! The rule file format, shared by the built-in rules (`build.rs`) and custom rule packs.

use crate::pattern::{self, Rule, Severity};
use crate::toml::{self, Table, Value};
use std::borrow::Cow;

pub const SCHEMA: i64 = 1;
pub const MAX_RULES: usize = 200;
pub const MAX_PHRASES: usize = 500;

#[derive(Debug)]
pub struct LoadedRule {
    pub rule: Rule,
    /// Texts the rule must flag.
    pub positive: Vec<String>,
    /// Texts the rule must not flag.
    pub negative: Vec<String>,
}

#[derive(Debug)]
pub struct RuleFile {
    pub name: String,
    pub rules: Vec<LoadedRule>,
}

const KEYS: [&str; 10] = [
    "id",
    "severity",
    "verb",
    "message",
    "phrases",
    "exclude_near",
    "positive",
    "negative",
    "bad",
    "good",
];

fn string(table: &Table, key: &str) -> Result<String, String> {
    match table.get(key) {
        Some(Value::Str(s)) => Ok(s.clone()),
        None => Ok(String::new()),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn list(table: &Table, key: &str) -> Result<Vec<String>, String> {
    match table.get(key) {
        Some(Value::List(items)) => Ok(items.clone()),
        None => Ok(Vec::new()),
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

/// Drop terminal escape sequences, control characters and bidirectional overrides.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next_if_eq(&'[').is_some() {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else if matches!(c, '\t' | '\n') {
            out.push(' ');
        } else if !(c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        {
            out.push(c);
        }
    }
    out
}

fn rule(table: &Table) -> Result<LoadedRule, String> {
    if let Some((key, _)) = table
        .entries
        .iter()
        .find(|(k, _)| !KEYS.contains(&k.as_str()))
    {
        return Err(format!("unknown rule key `{}`", sanitize(key)));
    }
    let id = string(table, "id")?;
    let id_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if id.is_empty() || id.len() > 48 || !id.chars().all(id_char) {
        return Err("`id` must be 1 to 48 letters, digits, `-` or `_`".to_owned());
    }
    let severity = match string(table, "severity")?.as_str() {
        "fail" => Severity::Fail,
        "warn" | "" => Severity::Warn,
        _ => return Err(format!("{id}: `severity` must be \"fail\" or \"warn\"")),
    };
    let verb = string(table, "verb")?;
    if !pattern::VERBS.contains(&verb.as_str()) {
        let verbs = pattern::VERBS.join(", ");
        return Err(format!("{id}: `verb` must be one of {verbs}"));
    }
    let phrases = list(table, "phrases")?;
    if phrases.len() > MAX_PHRASES {
        return Err(format!("{id}: more than {MAX_PHRASES} phrases"));
    }
    let patterns = phrases
        .iter()
        .map(|p| pattern::compile(p).map_err(|e| format!("{id}: {}", sanitize(&e))))
        .collect::<Result<Vec<_>, _>>()?;
    let exclude: Vec<Cow<'static, str>> = list(table, "exclude_near")?
        .iter()
        .map(|w| Cow::Owned(w.to_lowercase()))
        .collect();
    Ok(LoadedRule {
        positive: list(table, "positive")?,
        negative: list(table, "negative")?,
        rule: Rule {
            severity,
            verb: Cow::Owned(verb),
            message: Cow::Owned(sanitize(&string(table, "message")?)),
            patterns: Cow::Owned(patterns),
            exclude_near: Cow::Owned(exclude),
            bad: Cow::Owned(sanitize(&string(table, "bad")?)),
            good: Cow::Owned(sanitize(&string(table, "good")?)),
            id: Cow::Owned(id),
        },
    })
}

pub fn parse(text: &str) -> Result<RuleFile, String> {
    let doc = toml::parse(text).map_err(|e| sanitize(&e))?;
    if doc.root.get("schema") != Some(&Value::Int(SCHEMA)) {
        return Err(format!("rule pack needs `schema = {SCHEMA}`"));
    }
    if doc.tables.len() > MAX_RULES {
        return Err(format!("more than {MAX_RULES} rules"));
    }
    let mut rules: Vec<LoadedRule> = Vec::with_capacity(doc.tables.len());
    for (name, table) in &doc.tables {
        if name != "rule" {
            return Err(format!("unknown table `[[{}]]`", sanitize(name)));
        }
        let loaded = rule(table)?;
        if rules.iter().any(|r| r.rule.id == loaded.rule.id) {
            return Err(format!("duplicate rule id {}", loaded.rule.id));
        }
        rules.push(loaded);
    }
    Ok(RuleFile {
        name: sanitize(&string(&doc.root, "name")?),
        rules,
    })
}
