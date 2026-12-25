#![allow(clippy::unwrap_used)]

use super::*;
use crate::{facts, markdown, profile, rulefile};

fn lint_as(profile_name: &str, text: &str) -> Vec<String> {
    Linter::new(profile::find(profile_name).unwrap())
        .lint(text, "")
        .iter()
        .map(|f| format!("{}@{}", f.id, f.line))
        .collect()
}

fn ids(text: &str) -> Vec<String> {
    lint_as("general", text)
}

#[test]
fn plain_text_is_clean() {
    assert_eq!(
        ids("The loader parses the file.\nA column rename fails the build.\n"),
        [""; 0]
    );
}

#[test]
fn tells_are_caught_with_their_line_numbers() {
    let text = [
        "Great question! Let us delve into it.",
        "We use a cache in order to save time \u{2014} a lot.",
        "It is not just fast, but reliable.",
        "- **Speed:** speed went up.",
        "This could potentially break.",
        "\u{201c}Quoted\u{201d}",
    ]
    .join("\n");
    assert_eq!(
        ids(&text),
        [
            "P1-chatbot@1",
            "P2-ai-word@1",
            "P3-filler@2",
            "P6-dash@2",
            "P4-framing@3",
            "P7-label@4",
            "P5-hedge@5",
            "P8-quotes@6"
        ]
    );
}

#[test]
fn skipped_regions_report_nothing() {
    let text = [
        "---",
        "description: leverage it",
        "---",
        "```",
        "delve()",
        "```",
        "Run `leverage --now`.",
        "[docs](https://x.y/delve) and https://x.y/leverage",
        "",
        "| a | delve |",
        "|---|---|",
        "| seamless \u{2014} | pivotal |",
        "",
        "Column | delve",
        "---|---",
        "seamless | pivotal",
        "",
        "> We leverage a seamless tapestry",
        "that continues the quote and delves.",
        "",
        "We delve here. <!-- prose-ok -->",
        "<!-- we delve",
        "across lines -->",
        "Avoid \"I hope this helps\".",
        "",
        "    delve --indented",
        "",
        "~~~~md",
        "```",
        "pivotal",
        "~~~~",
    ]
    .join("\n");
    assert_eq!(ids(&text), [""; 0]);
}

#[test]
fn context_guards_keep_technical_terms() {
    let text = "The bank reports its leverage ratio.\nType the underscore character.\n";
    assert_eq!(ids(text), [""; 0]);
    assert_eq!(ids("We leverage the cache.\n"), ["P2-ai-word@1"]);
}

#[test]
fn a_sentence_is_measured_across_soft_wrapped_lines() {
    let text = format!("{}\n{}end.\n", "word ".repeat(20), "word ".repeat(20));
    assert_eq!(ids(&text), ["P9-long@1"]);
    assert_eq!(lint_as("changelog", &text), [""; 0]);
    assert_eq!(lint_as("readme", &text), [""; 0]);
}

#[test]
fn pivot_is_matched_across_sentences() {
    assert_eq!(
        ids("It's not about speed. It's about trust.\n"),
        ["P4-framing@1"]
    );
    assert_eq!(ids("It is not ready. It is still building.\n"), [""; 0]);
}

#[test]
fn dash_density_and_profiles() {
    let three = "First \u{2014} second.\nThird \u{2014} fourth.\nFifth \u{2014} sixth.\n";
    assert_eq!(
        ids(three),
        ["P6-dash@1", "P6-dash-density@1", "P6-dash@2", "P6-dash@3"]
    );
    assert_eq!(lint_as("readme", three), ["P6-dash-density@1"]);
}

#[test]
fn repeated_triads_are_flagged_and_one_list_is_not() {
    assert_eq!(ids("We support Rust, Python, and Go.\n"), [""; 0]);
    let text = "We support Rust, Python, and Go.\nIt offers speed, safety, and clarity.\n";
    assert_eq!(ids(text), ["P10-triad@2"]);
}

#[test]
fn headings_bullets_and_budgets() {
    assert_eq!(ids("## Launch \u{1f680}\n"), ["P14-emoji@1"]);
    let bullets = "- **Alpha:** one.\n".repeat(8);
    assert_eq!(ids(&bullets), ["P15-bold-bullets@1"]);
    assert_eq!(lint_as("agent", &bullets), [""; 0]);
    let flat = "The cat sat on the mat. ".repeat(8);
    assert_eq!(ids(&flat), ["P16-rhythm@1"]);
}

#[test]
fn stet_silences_one_rule_with_a_reason() {
    let same_line = "We delve in. <!-- stet P2: the product is called Delve -->\n";
    assert_eq!(ids(same_line), [""; 0]);
    let block = "<!-- stet P2-ai-word: quoting the brief -->\n\nWe delve in order to see.\n";
    assert_eq!(ids(block), ["P3-filler@3"]);
    let unexplained = "We delve in. <!-- stet P2: -->\n";
    assert_eq!(ids(unexplained), ["P2-ai-word@1"]);
    let other_rule = "We delve in. <!-- stet P3: not this one -->\n";
    assert_eq!(ids(other_rule), ["P2-ai-word@1"]);
}

fn dropped(old: &str, new: &str) -> Vec<String> {
    facts::compare(old, &markdown::parse(old), &markdown::parse(new), "old.md")
        .iter()
        .map(|f| f.id.clone())
        .collect()
}

#[test]
fn a_revision_must_keep_facts() {
    let old = "Recall takes 8 ms on 1,200 files.\nRun `footnote status` with --dry-run.\n\
               See https://example.org/a for MAX_WORDS.\n";
    assert_eq!(dropped(old, old), [""; 0]);
    let moved = "On 1200 files, recall takes 8ms. Use footnote status, --dry-run and MAX_WORDS: \
                 https://example.org/a.\n";
    assert_eq!(dropped(old, moved), [""; 0]);
    assert_eq!(
        dropped(old, "Recall is fast.\n"),
        [
            "D1-number",
            "D1-number",
            "D2-code",
            "D3-url",
            "D4-identifier",
            "D4-identifier"
        ]
    );
    assert_eq!(
        dropped("It takes 8 ms.\n", "It takes 8 s.\n"),
        ["D1-number"]
    );
}

#[test]
fn a_revision_must_keep_negations() {
    let old = "The daemon does not retry failed writes.\n";
    assert_eq!(
        dropped(old, "The daemon retries failed writes.\n"),
        ["D5-negation"]
    );
    assert_eq!(
        dropped(old, "The daemon never retries failed writes.\n"),
        [""; 0]
    );
    let framed = "The cache is not just fast but durable.\n";
    assert_eq!(dropped(framed, "The cache is fast and durable.\n"), [""; 0]);
}

#[test]
fn packs_need_a_schema_and_passing_fixtures() {
    assert!(rulefile::parse("[[rule]]\nid = \"X1\"\n").is_err());
    assert!(rulefile::parse("schema = 2\n").is_err());
    let pack = "schema = 1\n[[rule]]\nid = \"X1\"\nverb = \"cut\"\nmessage = \"\\u001b[31mred\\u202e\"\n\
                phrases = [\"circle back\"]\n";
    let parsed = rulefile::parse(pack).unwrap();
    assert_eq!(parsed.rules.len(), 1);
    assert_eq!(parsed.rules[0].rule.message, "red");
    let mut linter = Linter::new(profile::find("general").unwrap());
    linter.add_rules(parsed.rules).unwrap();
    assert_eq!(linter.lint("We circle back.\n", "")[0].id, "X1");
    let clash =
        rulefile::parse("schema = 1\n[[rule]]\nid = \"P2-ai-word\"\nverb = \"cut\"\n").unwrap();
    assert!(linter.add_rules(clash.rules).is_err());
}

#[test]
fn every_built_in_rule_has_a_bad_example_it_can_explain() {
    for rule in crate::engine::RULES {
        assert!(
            !rule.message.is_empty() && !rule.bad.is_empty(),
            "{}",
            rule.id
        );
        assert!(pattern::VERBS.contains(&rule.verb.as_ref()), "{}", rule.id);
        if !rule.patterns.is_empty() {
            let flagged = ids(&rule.bad);
            assert!(
                flagged.iter().any(|f| f.starts_with(rule.id.as_ref())),
                "{}: {flagged:?}",
                rule.id
            );
        }
        if !rule.id.starts_with('D') {
            assert!(
                !ids(&rule.good)
                    .iter()
                    .any(|f| f.starts_with(rule.id.as_ref())),
                "{}",
                rule.id
            );
        }
    }
}

#[test]
fn brief_is_short() {
    for profile in profile::PROFILES {
        let brief = brief(Some(profile.name)).unwrap().stdout;
        let words = brief.split_whitespace().count();
        assert!((90..=150).contains(&words), "{words} words");
    }
}
