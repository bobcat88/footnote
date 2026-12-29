//! Lean hook decision telemetry and usage-ledger aggregation (`lean_ledger`).
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Default)]
pub(super) struct HookTotals {
    pub(super) rewrites: u64,
    pub(super) passes: u64,
    pub(super) errors: u64,
    pub(super) pass_reasons: BTreeMap<String, u64>,
}

/// The fields of one hook-decision row that `hook_decisions` reads (see [`LedgerRow`]).
#[derive(Deserialize)]
pub(super) struct HookRow {
    #[serde(default)]
    pub(super) t: Value,
    #[serde(default)]
    pub(super) agent: Value,
    #[serde(default)]
    pub(super) decision: Value,
    #[serde(default)]
    pub(super) reason: Value,
}

pub(super) fn hook_decisions(state: &Path, first: &str) -> Value {
    let path = state.join("usage").join(crate::run::LEAN_HOOK_LOG);
    let mut by_agent: BTreeMap<String, HookTotals> = BTreeMap::new();
    let mut by_reason = BTreeMap::new();
    for path in [path.with_extension("jsonl.old"), path] {
        let Ok(log) = footnote_core::no_links(&path)
            .and_then(|()| footnote_core::bounded_read(&path))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
        else {
            continue;
        };
        for row in log.lines().filter_map(ledger_row::<HookRow>) {
            if !ledger_date_of(&row.t).is_some_and(|day| day.as_str() >= first) {
                continue;
            }
            let Some(agent) = row.agent.as_str() else {
                continue;
            };
            let total = by_agent.entry(agent.into()).or_default();
            match row.decision.as_str() {
                Some("rewrite") => total.rewrites += 1,
                Some("pass") => {
                    total.passes += 1;
                    if let Some(reason) = row.reason.as_str() {
                        *total.pass_reasons.entry(reason.into()).or_default() += 1;
                        *by_reason.entry(reason.to_owned()).or_insert(0u64) += 1;
                    }
                }
                Some("error") => total.errors += 1,
                _ => {}
            }
        }
    }
    let agents: BTreeMap<_, _> = by_agent
        .into_iter()
        .map(|(agent, v)| {
            let calls = v.rewrites + v.passes + v.errors;
            (
                agent,
                json!({
                    "calls": calls, "rewrites": v.rewrites, "passes": v.passes, "errors": v.errors,
                    "rewrite_rate": if calls == 0 { 0.0 } else { v.rewrites as f64 / calls as f64 },
                    "pass_reasons": v.pass_reasons,
                }),
            )
        })
        .collect();
    let mut ranked: Vec<_> = by_reason.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let reasons: Vec<_> = ranked
        .into_iter()
        .map(|(reason, calls)| {
            json!({
                "reason": reason, "calls": calls,
            })
        })
        .collect();
    json!({
        "source": "actual hook calls (usage/lean-hooks.jsonl)",
        "by_agent": agents,
        "top_pass_reasons": reasons,
    })
}

/// The fields of one usage-ledger row that the reports read. Each keeps `Value` semantics (`as_u64().unwrap_or(0)` and
/// so on), so a field of an unexpected type reads as it did from a whole-row `Value`; the keys no report reads are
/// skipped while parsing instead of being built into a map.
#[derive(Deserialize)]
pub(super) struct LedgerRow {
    #[serde(default)]
    pub(super) t: Value,
    #[serde(default)]
    pub(super) tool: Value,
    #[serde(default)]
    pub(super) before: Value,
    #[serde(default)]
    pub(super) after: Value,
    #[serde(default)]
    pub(super) stored: Value,
    #[serde(default)]
    pub(super) family: Value,
    #[serde(default)]
    pub(super) miss: Value,
}

/// Parse a ledger line as a JSON object (a bare array would otherwise match the struct as a sequence).
pub(super) fn ledger_row<'a, T: Deserialize<'a>>(line: &'a str) -> Option<T> {
    line.trim_start()
        .starts_with('{')
        .then(|| serde_json::from_str(line).ok())
        .flatten()
}

pub(super) fn ledger_date_of(t: &Value) -> Option<String> {
    t.as_i64()
        .and_then(|ms| time::OffsetDateTime::from_unix_timestamp(ms / 1000).ok())
        .map(|t| t.date().to_string())
}

pub(crate) fn lean_ledger(state: &Path, first: &str) -> Value {
    let dir = state.join("usage");
    let texts: Vec<String> = ["lean.jsonl.old", "lean.jsonl"]
        .iter()
        .filter_map(|file| {
            let path = dir.join(file);
            footnote_core::no_links(&path)
                .and_then(|()| footnote_core::bounded_read(&path))
                .ok()
        })
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .collect();
    lean_ledger_from_lines(texts.iter().flat_map(|text| text.lines()), first)
}

fn net_saved(before: u64, after: u64) -> i64 {
    (i128::from(before) - i128::from(after)).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
        as i64
}

pub(super) fn lean_ledger_from_lines<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    first: &str,
) -> Value {
    // MCP search trimming: date -> (calls, before, after)
    let mut mcp_by_day: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    // Shell (`footnote run`): date -> (commands, before, after, stored, retrieved)
    let mut sh_by_day: BTreeMap<String, (u64, u64, u64, u64, u64)> = BTreeMap::new();
    // Shell per command family: family -> (commands, before, after)
    let mut sh_by_family: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();

    for raw in lines {
        let Some(v) = ledger_row::<LedgerRow>(raw) else {
            continue;
        };
        let date = ledger_date_of(&v.t);
        let Some(date) = date.filter(|d| d.as_str() >= first) else {
            continue;
        };
        match v.tool.as_str().unwrap_or("") {
            "run" => {
                let before = v.before.as_u64().unwrap_or(0);
                let after = v.after.as_u64().unwrap_or(0);
                let stored = u64::from(v.stored.as_bool().unwrap_or(false));
                let e = sh_by_day.entry(date).or_default();
                e.0 = e.0.saturating_add(1);
                e.1 = e.1.saturating_add(before);
                e.2 = e.2.saturating_add(after);
                e.3 = e.3.saturating_add(stored);
                let fam = v.family.as_str().unwrap_or("generic").to_string();
                let f = sh_by_family.entry(fam).or_default();
                f.0 = f.0.saturating_add(1);
                f.1 = f.1.saturating_add(before);
                f.2 = f.2.saturating_add(after);
            }
            "output" => {
                let before = v.before.as_u64().unwrap_or(0);
                let after = v.after.as_u64().unwrap_or(0);
                let e = sh_by_day.entry(date).or_default();
                e.1 = e.1.saturating_add(before);
                e.2 = e.2.saturating_add(after);
                if v.miss.as_bool().unwrap_or(true) {
                    e.4 = e.4.saturating_add(1);
                }
                if before > 0 || after > 0 {
                    let fam = v.family.as_str().unwrap_or("output").to_string();
                    let f = sh_by_family.entry(fam).or_default();
                    f.1 = f.1.saturating_add(before);
                    f.2 = f.2.saturating_add(after);
                }
            }
            _ => {
                let e = mcp_by_day.entry(date).or_default();
                e.0 = e.0.saturating_add(1);
                e.1 = e.1.saturating_add(v.before.as_u64().unwrap_or(0));
                e.2 = e.2.saturating_add(v.after.as_u64().unwrap_or(0));
            }
        }
    }

    let (sh_cmds, sh_before, sh_after, sh_stored, sh_retrieved) =
        sh_by_day
            .values()
            .fold((0u64, 0u64, 0u64, 0u64, 0u64), |a, d| {
                (
                    a.0.saturating_add(d.0),
                    a.1.saturating_add(d.1),
                    a.2.saturating_add(d.2),
                    a.3.saturating_add(d.3),
                    a.4.saturating_add(d.4),
                )
            });
    let sh_saved = net_saved(sh_before, sh_after);
    let sh_share = if sh_before > 0 {
        ((sh_saved as f64 / sh_before as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };
    let miss_rate = if sh_stored > 0 {
        ((sh_retrieved as f64 / sh_stored as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };

    let (mcp_calls, mcp_before, mcp_after) =
        mcp_by_day.values().fold((0u64, 0u64, 0u64), |a, d| {
            (
                a.0.saturating_add(d.0),
                a.1.saturating_add(d.1),
                a.2.saturating_add(d.2),
            )
        });
    let mcp_saved = net_saved(mcp_before, mcp_after);
    let total_saved = sh_saved.saturating_add(mcp_saved);

    let by_family: Vec<Value> = sh_by_family
        .into_iter()
        .map(|(family, (commands, before, after))| {
            let saved = net_saved(before, after);
            let share = if before > 0 {
                ((saved as f64 / before as f64) * 1000.0).round() / 1000.0
            } else {
                0.0
            };
            json!({
                "family": family,
                "commands": commands,
                "before_bytes": before,
                "after_bytes": after,
                "saved_bytes": saved,
                "saved_tokens_estimate": saved / 4,
                "saved_share": share,
            })
        })
        .collect();

    let shell_days: Vec<Value> = sh_by_day
        .into_iter()
        .map(|(d, (commands, before, after, stored, retrieved))| {
            json!({
                "date": d,
                "commands": commands,
                "before_bytes": before,
                "after_bytes": after,
                "saved_bytes": net_saved(before, after),
                "handles_stored": stored,
                "handles_retrieved": retrieved,
            })
        })
        .collect();

    let mcp_days: Vec<Value> = mcp_by_day
        .into_iter()
        .map(|(d, (c, b, a))| json!({"date": d, "calls": c, "before_bytes": b, "after_bytes": a}))
        .collect();

    json!({
        "shell": {
            "source": "Footnote Lean shell output filters (`footnote run`, usage/lean.jsonl)",
            "commands": sh_cmds,
            "before_bytes": sh_before,
            "after_bytes": sh_after,
            "saved_bytes": sh_saved,
            "saved_tokens_estimate": sh_saved / 4,
            "saved_share": sh_share,
            "handles_stored": sh_stored,
            "handles_retrieved": sh_retrieved,
            "miss_rate": miss_rate,
            "by_family": by_family,
            "by_day": shell_days,
        },
        "footnote": {
            "source": "Footnote's lean search results, measured on each agent call (usage.lean_log)",
            "calls": mcp_calls,
            "before_bytes": mcp_before,
            "after_bytes": mcp_after,
            "saved_bytes": mcp_saved,
            "saved_tokens_estimate": mcp_saved / 4,
            "by_day": mcp_days,
        },
        "total_saved_bytes": total_saved,
        "total_saved_tokens_estimate": total_saved / 4,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lean_ledger_counts_rows_after_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let usage = dir.path().join("usage");
        std::fs::create_dir_all(&usage).unwrap();
        let row = r#"{"t":1000,"tool":"run","before":10,"after":4}"#;
        let log = [row.as_bytes(), b"\n\xff\xfe\n", row.as_bytes(), b"\n"].concat();
        std::fs::write(usage.join("lean.jsonl"), log).unwrap();

        let got = lean_ledger(dir.path(), "1970-01-01");
        assert_eq!(got, lean_ledger_from_lines([row, row], "1970-01-01"));
        assert_ne!(got, lean_ledger_from_lines([row], "1970-01-01"));
    }

    #[test]
    fn lean_ledger_saturates_extreme_values() {
        let max = u64::MAX;
        let sh1 = format!(r#"{{"t":1000,"tool":"run","before":{max},"after":0,"stored":true}}"#);
        let sh2 = format!(r#"{{"t":87400,"tool":"run","before":{max},"after":0,"stored":true}}"#);
        let out = format!(r#"{{"t":87400,"tool":"output","before":{max},"after":0,"miss":true}}"#);
        let mcp1 = format!(r#"{{"t":1000,"tool":"search","before":{max},"after":0}}"#);
        let mcp2 = format!(r#"{{"t":87400,"tool":"search","before":{max},"after":0}}"#);
        let got = lean_ledger_from_lines(
            [
                sh1.as_str(),
                sh2.as_str(),
                out.as_str(),
                mcp1.as_str(),
                mcp2.as_str(),
            ],
            "1970-01-01",
        );
        assert_eq!(got["shell"]["before_bytes"], max);
        assert_eq!(got["shell"]["saved_bytes"], i64::MAX);
        assert_eq!(got["footnote"]["before_bytes"], max);
        assert_eq!(got["footnote"]["saved_bytes"], i64::MAX);
        assert_eq!(got["total_saved_bytes"], i64::MAX);
    }
}
