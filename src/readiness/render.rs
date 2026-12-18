//! Human-readable text rendering for `footnote readiness`.

use std::fmt::{self, Write as _};

use super::{CriterionReport, LEVEL_NAMES, Report, area_rank};

fn line(out: &mut String, args: fmt::Arguments<'_>) {
    let wrote = out.write_fmt(args);
    debug_assert!(wrote.is_ok(), "writing to String is infallible");
    out.push('\n');
}

#[must_use]
pub(super) fn render_text(report: &Report) -> String {
    let mut out = String::new();
    let level_name = LEVEL_NAMES
        .get(usize::from(report.level.saturating_sub(1)))
        .copied()
        .unwrap_or("basic");
    line(
        &mut out,
        format_args!(
            "Agent readiness: level {}/5 ({level_name}) for {}",
            report.level, report.root
        ),
    );
    if report.summary.truncated {
        line(
            &mut out,
            format_args!(
                "Note: scan truncated (scanned {} files; results may be incomplete)",
                report.summary.files_scanned
            ),
        );
    }
    for l in &report.levels {
        let tag = if l.achieved { "  achieved" } else { "" };
        line(
            &mut out,
            format_args!(
                "  L{} {:<12}  {}/{}{}",
                l.level, l.name, l.passed, l.total, tag
            ),
        );
    }

    line(&mut out, format_args!("Areas:"));
    for a in &report.areas {
        line(
            &mut out,
            format_args!("  [{}] {:<24} {}/{}", a.level, a.id, a.passed, a.total),
        );
    }

    let mut failed: Vec<&CriterionReport> = report.criteria.iter().filter(|c| !c.passed).collect();
    failed.sort_by_key(|c| (c.level, area_rank(c.area)));
    if !failed.is_empty() {
        line(&mut out, format_args!("Failed ({}):", failed.len()));
        for c in &failed {
            match c.evidence.as_deref() {
                Some(ev) => {
                    line(&mut out, format_args!("  [ ] L{} {}  {ev}", c.level, c.id));
                }
                None => {
                    line(&mut out, format_args!("  [ ] L{} {}", c.level, c.id));
                }
            }
            line(&mut out, format_args!("      {}", c.detail));
            if let Some(fix) = c.fix.as_deref() {
                line(&mut out, format_args!("      fix: {fix}"));
            }
        }
    }

    let passed: Vec<&CriterionReport> = report.criteria.iter().filter(|c| c.passed).collect();
    if !passed.is_empty() {
        line(&mut out, format_args!("Passed ({}):", passed.len()));
        for c in &passed {
            match c.evidence.as_deref() {
                Some(ev) => {
                    line(&mut out, format_args!("  [x] L{} {}  {ev}", c.level, c.id));
                }
                None => {
                    line(&mut out, format_args!("  [x] L{} {}", c.level, c.id));
                }
            }
        }
    }

    if let Some(next_id) = report.summary.next
        && let Some(next_item) = report.criteria.iter().find(|c| c.id == next_id)
        && let Some(fix) = next_item.fix.as_deref()
    {
        line(&mut out, format_args!("Next ({next_id}): {fix}"));
    }
    out
}
