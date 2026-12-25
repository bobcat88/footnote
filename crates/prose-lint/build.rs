//! Compiles `rules/builtin.toml` into static tables, so the linter parses no rule file and builds no index at startup.

#[allow(dead_code)]
#[path = "src/pattern.rs"]
mod pattern;
#[allow(dead_code)]
#[path = "src/rulefile.rs"]
mod rulefile;
#[allow(dead_code)]
#[path = "src/toml.rs"]
mod toml;

use pattern::{Severity, Tok};
use std::borrow::Cow;
use std::fmt::Write;

fn words(list: &[Cow<'static, str>]) -> String {
    let items: Vec<String> = list
        .iter()
        .map(|w| format!("Cow::Borrowed({:?})", w.as_ref()))
        .collect();
    format!("Cow::Borrowed(&[{}])", items.join(","))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for path in [
        "build.rs",
        "rules/builtin.toml",
        "src/pattern.rs",
        "src/rulefile.rs",
        "src/toml.rs",
    ] {
        println!("cargo::rerun-if-changed={path}");
    }
    let manifest = std::env::var("CARGO_MANIFEST_DIR")?;
    let out_dir = std::env::var("OUT_DIR")?;
    let source = std::fs::read_to_string(format!("{manifest}/rules/builtin.toml"))?;
    let pack = rulefile::parse(&source)?;

    let mut rules = String::from("pub static RULES: &[Rule] = &[\n");
    let mut index: Vec<(String, usize, usize)> = Vec::new();
    for (r, loaded) in pack.rules.iter().enumerate() {
        let rule = &loaded.rule;
        let mut patterns = Vec::new();
        for (p, compiled) in rule.patterns.iter().enumerate() {
            let mut toks = Vec::new();
            let mut first = true;
            for tok in compiled.0.iter() {
                toks.push(match tok {
                    Tok::Word(alternatives) => {
                        if first {
                            first = false;
                            index.extend(alternatives.iter().map(|w| (w.to_string(), r, p)));
                        }
                        format!("Tok::Word({})", words(alternatives))
                    }
                    Tok::Gap(n) => format!("Tok::Gap({n})"),
                    Tok::Anchor => "Tok::Anchor".to_owned(),
                    Tok::NextSentence => "Tok::NextSentence".to_owned(),
                });
            }
            patterns.push(format!("Pattern(Cow::Borrowed(&[{}]))", toks.join(",")));
        }
        let severity = match rule.severity {
            Severity::Fail => "Severity::Fail",
            Severity::Warn => "Severity::Warn",
        };
        writeln!(
            rules,
            "Rule {{ id: Cow::Borrowed({:?}), severity: {severity}, verb: Cow::Borrowed({:?}), \
             message: Cow::Borrowed({:?}), patterns: Cow::Borrowed(&[{}]), exclude_near: {}, \
             bad: Cow::Borrowed({:?}), good: Cow::Borrowed({:?}) }},",
            rule.id.as_ref(),
            rule.verb.as_ref(),
            rule.message.as_ref(),
            patterns.join(","),
            words(&rule.exclude_near),
            rule.bad.as_ref(),
            rule.good.as_ref(),
        )?;
    }
    rules.push_str("];\n");
    index.sort();
    index.dedup();
    rules.push_str("/// `(first word, rule, pattern)`, sorted by word for binary search.\n");
    rules.push_str("pub static INDEX: &[(&str, u16, u16)] = &[\n");
    for (word, r, p) in index {
        writeln!(rules, "({word:?}, {r}, {p}),")?;
    }
    rules.push_str("];\n");
    std::fs::write(format!("{out_dir}/rules.rs"), rules)?;
    Ok(())
}
