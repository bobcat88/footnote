//! Text, JSON and SARIF 2.1.0 reports. The same findings always give the same bytes.

use crate::engine::Finding;
use crate::pattern::Severity;
use std::fmt::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    Sarif,
}

fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn text(findings: &[Finding]) -> String {
    let mut out = String::new();
    for f in findings {
        let Finding {
            id,
            severity,
            verb,
            file,
            line,
            message,
            text,
        } = f;
        let severity = severity.name();
        let short: String = text.chars().take(70).collect();
        out.push_str(&format!(
            "{severity} {id:<12} {file}:{line}  {message} [{verb}]  | {short}\n"
        ));
    }
    let fails = findings
        .iter()
        .filter(|f| f.severity == Severity::Fail)
        .count();
    out.push_str(&format!(
        "{} findings, {fails} FAIL. Words only: empty or vague sentences still need a read-through.\n",
        findings.len()
    ));
    out
}

fn json(findings: &[Finding]) -> String {
    let items: Vec<String> = findings
        .iter()
        .map(|f| {
            format!(
                "  {{\"id\":{},\"severity\":{},\"verb\":{},\"file\":{},\"line\":{},\"msg\":{},\"text\":{}}}",
                quote(&f.id),
                quote(f.severity.name()),
                quote(&f.verb),
                quote(&f.file),
                f.line,
                quote(&f.message),
                quote(&f.text),
            )
        })
        .collect();
    if items.is_empty() {
        "[]\n".to_owned()
    } else {
        format!("[\n{}\n]\n", items.join(",\n"))
    }
}

fn sarif(findings: &[Finding]) -> String {
    let results: Vec<String> = findings
        .iter()
        .map(|f| {
            let level = match f.severity {
                Severity::Fail => "error",
                Severity::Warn => "warning",
            };
            format!(
                "{{\"ruleId\":{},\"level\":\"{level}\",\"message\":{{\"text\":{}}},\"locations\":[{{\"physicalLocation\":\
                 {{\"artifactLocation\":{{\"uri\":{}}},\"region\":{{\"startLine\":{}}}}}}}]}}",
                quote(&f.id),
                quote(&f.message),
                quote(&f.file.replace('\\', "/")),
                f.line.max(1),
            )
        })
        .collect();
    let mut ids: Vec<&str> = findings.iter().map(|f| f.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut rules = String::new();
    for (i, id) in ids.iter().enumerate() {
        let comma = if i == 0 { "" } else { "," };
        if write!(rules, "{comma}{{\"id\":{}}}", quote(id)).is_err() {
            break;
        }
    }
    format!(
        "{{\"$schema\":\"https://json.schemastore.org/sarif-2.1.0.json\",\"version\":\"2.1.0\",\"runs\":[{{\"tool\":\
         {{\"driver\":{{\"name\":\"footnote prose-lint\",\"version\":{},\"rules\":[{rules}]}}}},\"results\":[{}]}}]}}\n",
        quote(env!("CARGO_PKG_VERSION")),
        results.join(",")
    )
}

pub fn render(findings: &[Finding], format: Format) -> String {
    match format {
        Format::Text => text(findings),
        Format::Json => json(findings),
        Format::Sarif => sarif(findings),
    }
}
