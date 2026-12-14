//! Human-readable text rendering for `footnote readiness`.

use std::fmt::Write as _;

use super::{CriterionReport, LEVEL_NAMES, Report, area_rank};

#[must_use]
pub(super) fn render_text(report: &Report) -> String {
    let mut out = String::new();
    let level_name = LEVEL_NAMES
        .get(usize::from(report.level.saturating_sub(1)))
        .copied()
        .unwrap_or("basic");
    let _ = writeln!(
        out,
        "Agent readiness: level {}/5 ({level_name}) for {}",
        report.level, report.root
    );
    if report.summary.truncated {
        let _ = writeln!(
            out,
            "Note: scan truncated (scanned {} files; results may be incomplete)",
            report.summary.files_scanned
        );
    }
    for l in &report.levels {
        let tag = if l.achieved { "  achieved" } else { "" };
        let _ = writeln!(
            out,
            "  L{} {:<12}  {}/{}{}",
            l.level, l.name, l.passed, l.total, tag
        );
    }

    let _ = writeln!(out, "Areas:");
    for a in &report.areas {
        let _ = writeln!(out, "  [{}] {:<24} {}/{}", a.level, a.id, a.passed, a.total);
    }

    let mut failed: Vec<&CriterionReport> = report.criteria.iter().filter(|c| !c.passed).collect();
    failed.sort_by_key(|c| (c.level, area_rank(c.area)));
    if !failed.is_empty() {
        let _ = writeln!(out, "Failed ({}):", failed.len());
        for c in &failed {
            match c.evidence.as_deref() {
                Some(ev) => {
                    let _ = writeln!(out, "  [ ] L{} {}  {ev}", c.level, c.id);
                }
                None => {
                    let _ = writeln!(out, "  [ ] L{} {}", c.level, c.id);
                }
            }
            let _ = writeln!(out, "      {}", c.detail);
            if let Some(fix) = c.fix.as_deref() {
                let _ = writeln!(out, "      fix: {fix}");
            }
        }
    }

    let passed: Vec<&CriterionReport> = report.criteria.iter().filter(|c| c.passed).collect();
    if !passed.is_empty() {
        let _ = writeln!(out, "Passed ({}):", passed.len());
        for c in &passed {
            match c.evidence.as_deref() {
                Some(ev) => {
                    let _ = writeln!(out, "  [x] L{} {}  {ev}", c.level, c.id);
                }
                None => {
                    let _ = writeln!(out, "  [x] L{} {}", c.level, c.id);
                }
            }
        }
    }

    if let Some(next_id) = report.summary.next
        && let Some(next_item) = report.criteria.iter().find(|c| c.id == next_id)
        && let Some(fix) = next_item.fix.as_deref()
    {
        let _ = writeln!(out, "Next ({next_id}): {fix}");
    }
    out
}
