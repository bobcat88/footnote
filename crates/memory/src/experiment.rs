// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! SQLite Experiment Ledger (#668): structured scientific continuity across compactions,
//! worktrees, and model switches.

use super::{Connection, Context, Result, Value, bail, has_table, json, now_secs, params};
use rusqlite::OptionalExtension;
use rusqlite::types::ToSql;

const EXPERIMENTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS experiments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project TEXT NOT NULL,
    slot TEXT NOT NULL,
    branch TEXT,
    commit_sha TEXT,
    params_json TEXT,
    metrics_json TEXT,
    primary_metric TEXT,
    primary_value REAL,
    status TEXT NOT NULL CHECK (status IN ('kept', 'rejected', 'crashed')),
    why TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS experiments_by_project_slot
    ON experiments(project, slot, created_at DESC, id DESC);
";

const MAX_SHORT_FIELD: usize = 200;
const MAX_WHY_CHARS: usize = 4000;
const MAX_JSON_BYTES: usize = 64 * 1024;
const DEFAULT_LIST_LIMIT: usize = 20;
const DEFAULT_COMPARE_LAST: usize = 5;
const MAX_QUERY_LIMIT: usize = 500;

/// Input payload for recording one experiment run in the SQLite ledger.
#[derive(Debug, Clone)]
pub struct NewExperiment<'a> {
    pub project: &'a str,
    pub slot: &'a str,
    pub branch: Option<&'a str>,
    pub commit_sha: Option<&'a str>,
    pub params_json: Option<&'a str>,
    pub metrics_json: Option<&'a str>,
    pub primary_metric: Option<&'a str>,
    pub primary_value: Option<f64>,
    pub status: &'a str,
    pub why: &'a str,
}

/// Ensure the `experiments` table exists (idempotent; called on first write).
pub fn ensure_experiments_table(c: &Connection) -> Result<()> {
    if has_table(c, "experiments")? {
        return Ok(());
    }
    c.execute_batch(EXPERIMENTS_SCHEMA)
        .context("create experiments table")
}

fn clean_required<'a>(val: &'a str, field: &str, max: usize) -> Result<&'a str> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        bail!("`{field}` must not be empty");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("`{field}` must not contain control characters");
    }
    if trimmed.chars().count() > max {
        bail!("`{field}` exceeds {max} characters");
    }
    Ok(trimmed)
}

fn clean_optional(val: Option<&str>, field: &str, max: usize) -> Result<Option<String>> {
    let Some(raw) = val else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(char::is_control) {
        bail!("`{field}` must not contain control characters");
    }
    if trimmed.chars().count() > max {
        bail!("`{field}` exceeds {max} characters");
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_json_field(val: Option<&str>, field: &str) -> Result<Option<String>> {
    let Some(raw) = val else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_JSON_BYTES {
        bail!("`{field}` exceeds {MAX_JSON_BYTES} bytes");
    }
    serde_json::from_str::<Value>(trimmed)
        .with_context(|| format!("`{field}` must be valid JSON"))?;
    Ok(Some(trimmed.to_string()))
}

fn normalize_project_filter(project: Option<&str>) -> Result<Option<String>> {
    let Some(p) = project
        .map(super::normalize_scope)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    anyhow::ensure!(p != "personal", "experiments cannot use the personal scope");
    Ok(Some(p))
}

fn validate_status(status: &str) -> Result<&'static str> {
    match status.trim().to_ascii_lowercase().as_str() {
        "kept" => Ok("kept"),
        "rejected" => Ok("rejected"),
        "crashed" => Ok("crashed"),
        other => bail!("invalid status `{other}`; expected kept, rejected, or crashed"),
    }
}

fn lower_is_better(metric: Option<&str>) -> bool {
    let Some(name) = metric else {
        return false;
    };
    let m = name.to_ascii_lowercase();
    let has_ms_word = m
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "ms");
    has_ms_word
        || [
            "latency", "loss", "error", "p50", "p95", "p99", "duration", "bytes", "cost", "time",
        ]
        .iter()
        .any(|kw| m.contains(kw))
}

#[derive(Debug, Clone)]
struct ExperimentRow {
    id: i64,
    project: String,
    slot: String,
    branch: Option<String>,
    commit_sha: Option<String>,
    params_json: Option<String>,
    metrics_json: Option<String>,
    primary_metric: Option<String>,
    primary_value: Option<f64>,
    status: String,
    why: String,
    created_at: i64,
}

impl ExperimentRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            project: row.get(1)?,
            slot: row.get(2)?,
            branch: row.get(3)?,
            commit_sha: row.get(4)?,
            params_json: row.get(5)?,
            metrics_json: row.get(6)?,
            primary_metric: row.get(7)?,
            primary_value: row.get(8)?,
            status: row.get(9)?,
            why: row.get(10)?,
            created_at: row.get(11)?,
        })
    }

    fn to_json(&self) -> Value {
        let params = self
            .params_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let metrics = self
            .metrics_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        json!({
            "id": self.id,
            "project": self.project,
            "slot": self.slot,
            "branch": self.branch,
            "commit_sha": self.commit_sha,
            "params": params,
            "metrics": metrics,
            "primary_metric": self.primary_metric,
            "primary_value": self.primary_value,
            "status": self.status,
            "why": self.why,
            "created_at": self.created_at,
        })
    }
}

/// Record one experiment entry in the SQLite `experiments` table.
pub fn record_experiment(c: &Connection, exp: &NewExperiment<'_>) -> Result<Value> {
    let project = super::normalize_scope(clean_required(exp.project, "project", MAX_SHORT_FIELD)?);
    anyhow::ensure!(
        project != "personal",
        "experiments cannot use the personal scope"
    );
    let slot = clean_required(exp.slot, "slot", MAX_SHORT_FIELD)?;
    let branch = clean_optional(exp.branch, "branch", MAX_SHORT_FIELD)?;
    let commit_sha = clean_optional(exp.commit_sha, "commit", MAX_SHORT_FIELD)?;
    let params_json = validate_json_field(exp.params_json, "params")?;
    let metrics_json = validate_json_field(exp.metrics_json, "metrics")?;
    let primary_metric = clean_optional(exp.primary_metric, "metric", MAX_SHORT_FIELD)?;
    if let Some(v) = exp.primary_value
        && !v.is_finite()
    {
        bail!("`value` must be a finite number");
    }
    let status = validate_status(exp.status)?;
    let why = clean_required(exp.why, "why", MAX_WHY_CHARS)?;
    let created_at = now_secs();

    ensure_experiments_table(c)?;
    c.prepare_cached(
        "INSERT INTO experiments
         (project, slot, branch, commit_sha, params_json, metrics_json, primary_metric, primary_value, status, why, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?
    .execute(params![
        project,
        slot,
        branch,
        commit_sha,
        params_json,
        metrics_json,
        primary_metric,
        exp.primary_value,
        status,
        why,
        created_at,
    ])
    .context("insert experiment")?;
    let id = c.last_insert_rowid();
    Ok(json!({
        "id": id,
        "project": project,
        "slot": slot,
        "branch": branch,
        "commit_sha": commit_sha,
        "primary_metric": primary_metric,
        "primary_value": exp.primary_value,
        "status": status,
        "why": why,
        "created_at": created_at,
    }))
}

fn query_experiments(
    c: &Connection,
    project: Option<&str>,
    slot: Option<&str>,
    limit: usize,
) -> Result<Vec<ExperimentRow>> {
    if !has_table(c, "experiments")? || limit == 0 {
        return Ok(Vec::new());
    }
    let limit = limit.min(MAX_QUERY_LIMIT) as i64;
    let mut clauses: Vec<&str> = Vec::new();
    let mut owned: Vec<String> = Vec::new();
    if let Some(p) = normalize_project_filter(project)? {
        clauses.push("project = ?");
        owned.push(p);
    }
    if let Some(s) = slot.map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("slot = ?");
        owned.push(s.to_string());
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT id, project, slot, branch, commit_sha, params_json, metrics_json,
                primary_metric, primary_value, status, why, created_at
         FROM experiments
         {where_sql}
         ORDER BY created_at DESC, id DESC
         LIMIT ?"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let mut bind: Vec<&dyn ToSql> = owned.iter().map(|s| s as &dyn ToSql).collect();
    bind.push(&limit);
    let rows = stmt
        .query_map(bind.as_slice(), ExperimentRow::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// List recent experiments, optionally filtered by `project` and `slot`.
pub fn list_experiments(
    c: &Connection,
    project: Option<&str>,
    slot: Option<&str>,
    last: Option<usize>,
) -> Result<Value> {
    let limit = last.unwrap_or(DEFAULT_LIST_LIMIT);
    let rows = query_experiments(c, project, slot, limit)?;
    let items: Vec<Value> = rows.iter().map(ExperimentRow::to_json).collect();
    Ok(json!({
        "count": items.len(),
        "experiments": items,
    }))
}

fn find_best_kept(
    c: &Connection,
    project: Option<&str>,
    slot: Option<&str>,
) -> Result<Option<ExperimentRow>> {
    let mut clauses = vec!["status = 'kept'"];
    let mut owned: Vec<String> = Vec::new();
    if let Some(p) = normalize_project_filter(project)? {
        clauses.push("project = ?");
        owned.push(p);
    }
    if let Some(s) = slot.map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("slot = ?");
        owned.push(s.to_string());
    }
    let sql = format!(
        "SELECT id, project, slot, branch, commit_sha, params_json, metrics_json,
                primary_metric, primary_value, status, why, created_at
         FROM experiments
         WHERE {}
         ORDER BY created_at DESC, id DESC",
        clauses.join(" AND ")
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let bind: Vec<&dyn ToSql> = owned.iter().map(|s| s as &dyn ToSql).collect();
    let mut rows = stmt.query_map(bind.as_slice(), ExperimentRow::from_row)?;

    let mut fallback_latest: Option<ExperimentRow> = None;
    let mut target_metric: Option<Option<String>> = None;
    let mut lower = false;
    let mut best: Option<ExperimentRow> = None;

    while let Some(row) = rows.next().transpose()? {
        if fallback_latest.is_none() && best.is_none() {
            fallback_latest = Some(row.clone());
        }
        let Some(val) = row.primary_value else {
            continue;
        };
        match &target_metric {
            None => {
                lower = lower_is_better(row.primary_metric.as_deref());
                target_metric = Some(row.primary_metric.clone());
                best = Some(row);
            }
            Some(metric) if row.primary_metric.as_deref() == metric.as_deref() => {
                if let Some(cur) = &best {
                    let cur_val = cur.primary_value.unwrap_or(0.0);
                    let ord = if lower {
                        val.total_cmp(&cur_val)
                    } else {
                        cur_val.total_cmp(&val)
                    };
                    if ord.then_with(|| cur.id.cmp(&row.id)).is_lt() {
                        best = Some(row);
                    }
                }
            }
            Some(_) => {}
        }
    }
    Ok(best.or(fallback_latest))
}

fn find_by_id(
    c: &Connection,
    id: i64,
    project: Option<&str>,
    slot: Option<&str>,
) -> Result<Option<ExperimentRow>> {
    let mut clauses = vec!["id = ?"];
    let mut owned: Vec<String> = Vec::new();
    if let Some(p) = normalize_project_filter(project)? {
        clauses.push("project = ?");
        owned.push(p);
    }
    if let Some(s) = slot.map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("slot = ?");
        owned.push(s.to_string());
    }
    let sql = format!(
        "SELECT id, project, slot, branch, commit_sha, params_json, metrics_json,
                primary_metric, primary_value, status, why, created_at
         FROM experiments WHERE {}",
        clauses.join(" AND ")
    );
    let mut bind: Vec<&dyn ToSql> = vec![&id];
    for s in &owned {
        bind.push(s);
    }
    c.prepare_cached(&sql)?
        .query_row(bind.as_slice(), ExperimentRow::from_row)
        .optional()
        .map_err(Into::into)
}

/// Compare the `last_n` experiments against a `baseline` (`"best"` or a numeric experiment ID).
pub fn compare_experiments(
    c: &Connection,
    project: Option<&str>,
    baseline: &str,
    last_n: usize,
) -> Result<Value> {
    compare_experiments_in_slot(c, project, None, baseline, last_n)
}

/// Compare the `last_n` experiments (optionally scoped by `project` and `slot`) against `baseline`.
pub fn compare_experiments_in_slot(
    c: &Connection,
    project: Option<&str>,
    slot: Option<&str>,
    baseline: &str,
    last_n: usize,
) -> Result<Value> {
    let project = normalize_project_filter(project)?;
    let last_n = if last_n == 0 {
        DEFAULT_COMPARE_LAST
    } else {
        last_n.min(MAX_QUERY_LIMIT)
    };
    if !has_table(c, "experiments")? {
        return Ok(json!({
            "project": project,
            "slot": slot,
            "baseline": Value::Null,
            "last": last_n,
            "entries": [],
            "counts": { "kept": 0, "rejected": 0, "crashed": 0 },
            "summary": "no experiments recorded yet",
        }));
    }

    let baseline_spec = baseline.trim();
    let baseline_row = if baseline_spec.eq_ignore_ascii_case("best") || baseline_spec.is_empty() {
        find_best_kept(c, project.as_deref(), slot)?
    } else if let Ok(id) = baseline_spec.parse::<i64>() {
        let Some(row) = find_by_id(c, id, project.as_deref(), slot)? else {
            bail!("baseline experiment id={id} not found");
        };
        Some(row)
    } else {
        bail!("`baseline` must be \"best\" or a numeric experiment id");
    };

    let recent = query_experiments(c, project.as_deref(), slot, last_n)?;
    let direction = if lower_is_better(
        baseline_row
            .as_ref()
            .and_then(|b| b.primary_metric.as_deref())
            .or_else(|| recent.iter().find_map(|r| r.primary_metric.as_deref())),
    ) {
        "lower_is_better"
    } else {
        "higher_is_better"
    };

    let base_val = baseline_row.as_ref().and_then(|b| b.primary_value);
    let base_id = baseline_row.as_ref().map(|b| b.id);

    let mut kept = 0usize;
    let mut rejected = 0usize;
    let mut crashed = 0usize;
    let entries: Vec<Value> = recent
        .iter()
        .map(|row| {
            match row.status.as_str() {
                "kept" => kept += 1,
                "rejected" => rejected += 1,
                "crashed" => crashed += 1,
                _ => {}
            }
            let delta = match (row.primary_value, base_val) {
                (Some(v), Some(b)) => Some(v - b),
                _ => None,
            };
            let delta_pct = match (delta, base_val) {
                (Some(d), Some(b)) if b.abs() > f64::EPSILON => Some((d / b.abs()) * 100.0),
                _ => None,
            };
            let mut obj = row.to_json();
            obj["is_baseline"] = json!(base_id == Some(row.id));
            obj["delta"] = json!(delta);
            obj["delta_pct"] = json!(delta_pct);
            obj
        })
        .collect();

    let summary = match &baseline_row {
        Some(b) => format!(
            "baseline #{} ({}, {}={}): {} recent ({kept} kept, {rejected} rejected, {crashed} crashed)",
            b.id,
            b.status,
            b.primary_metric.as_deref().unwrap_or("metric"),
            b.primary_value
                .map_or_else(|| "none".into(), |v| format!("{v:.4}")),
            entries.len()
        ),
        None => format!(
            "no kept baseline found; {} recent ({kept} kept, {rejected} rejected, {crashed} crashed)",
            entries.len()
        ),
    };

    Ok(json!({
        "project": project,
        "slot": slot,
        "direction": direction,
        "baseline": baseline_row.as_ref().map(ExperimentRow::to_json),
        "last": last_n,
        "entries": entries,
        "counts": {
            "kept": kept,
            "rejected": rejected,
            "crashed": crashed,
        },
        "summary": summary,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Connection {
        Connection::open_in_memory().expect("in-memory sqlite")
    }

    #[test]
    fn record_and_filter_by_project_and_slot() {
        let conn = mem_db();
        let r1 = record_experiment(
            &conn,
            &NewExperiment {
                project: "footnote",
                slot: "reranker",
                branch: Some("feat/rerank"),
                commit_sha: Some("abc1234"),
                params_json: Some(r#"{"top_k":10}"#),
                metrics_json: Some(r#"{"ndcg":0.74}"#),
                primary_metric: Some("ndcg"),
                primary_value: Some(0.74),
                status: "kept",
                why: "baseline reranker",
            },
        )
        .unwrap();
        assert_eq!(r1["id"], 1);

        let r2 = record_experiment(
            &conn,
            &NewExperiment {
                project: "footnote",
                slot: "chunker",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("ndcg"),
                primary_value: Some(0.68),
                status: "rejected",
                why: "regressed recall",
            },
        )
        .unwrap();
        assert_eq!(r2["id"], 2);

        let r3 = record_experiment(
            &conn,
            &NewExperiment {
                project: "other-proj",
                slot: "reranker",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("ndcg"),
                primary_value: Some(0.50),
                status: "crashed",
                why: "oom on large batch",
            },
        )
        .unwrap();
        assert_eq!(r3["id"], 3);

        let by_proj = list_experiments(&conn, Some("footnote"), None, None).unwrap();
        assert_eq!(by_proj["count"], 2);

        let by_slot = list_experiments(&conn, Some("footnote"), Some("reranker"), None).unwrap();
        assert_eq!(by_slot["count"], 1);
        assert_eq!(by_slot["experiments"][0]["id"], 1);
        assert_eq!(by_slot["experiments"][0]["params"]["top_k"], 10);
    }

    #[test]
    fn compare_baseline_best_and_explicit_id_with_statuses() {
        let conn = mem_db();
        let entries = [
            ("kept", Some(0.70), "initial"),
            ("kept", Some(0.82), "best so far"),
            ("rejected", Some(0.79), "slightly worse"),
            ("crashed", None, "panic on empty input"),
            ("kept", Some(0.80), "simpler variant"),
            ("rejected", Some(0.75), "too slow"),
        ];
        for (status, val, why) in entries {
            record_experiment(
                &conn,
                &NewExperiment {
                    project: "footnote",
                    slot: "bench",
                    branch: Some("main"),
                    commit_sha: None,
                    params_json: None,
                    metrics_json: None,
                    primary_metric: Some("ndcg"),
                    primary_value: val,
                    status,
                    why,
                },
            )
            .unwrap();
        }

        let cmp_best = compare_experiments(&conn, Some("footnote"), "best", 5).unwrap();
        assert_eq!(cmp_best["baseline"]["id"], 2);
        assert_eq!(cmp_best["direction"], "higher_is_better");
        assert_eq!(cmp_best["entries"].as_array().unwrap().len(), 5);
        assert_eq!(cmp_best["counts"]["kept"], 2);
        assert_eq!(cmp_best["counts"]["rejected"], 2);
        assert_eq!(cmp_best["counts"]["crashed"], 1);

        // First entry in descending order is id=6 (0.75 vs baseline 0.82 -> delta -0.07)
        let first = &cmp_best["entries"][0];
        assert_eq!(first["id"], 6);
        let delta = first["delta"].as_f64().unwrap();
        assert!((delta - (-0.07)).abs() < 1e-9);

        let cmp_id = compare_experiments(&conn, Some("footnote"), "1", 5).unwrap();
        assert_eq!(cmp_id["baseline"]["id"], 1);
    }

    #[test]
    fn rejects_invalid_status_and_invalid_json() {
        let conn = mem_db();
        let bad_status = record_experiment(
            &conn,
            &NewExperiment {
                project: "p",
                slot: "s",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: None,
                primary_value: None,
                status: "unknown",
                why: "test",
            },
        );
        assert!(bad_status.is_err());

        let bad_json = record_experiment(
            &conn,
            &NewExperiment {
                project: "p",
                slot: "s",
                branch: None,
                commit_sha: None,
                params_json: Some("{not json"),
                metrics_json: None,
                primary_metric: None,
                primary_value: None,
                status: "kept",
                why: "test",
            },
        );
        assert!(bad_json.is_err());
    }

    #[test]
    fn empty_db_list_and_compare_do_not_fail() {
        let conn = mem_db();
        let listed = list_experiments(&conn, None, None, None).unwrap();
        assert_eq!(listed["count"], 0);
        let compared = compare_experiments(&conn, Some("p"), "best", 5).unwrap();
        assert!(compared["baseline"].is_null());
        assert_eq!(compared["entries"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn compare_numeric_baseline_is_scoped_to_project_and_slot() {
        let conn = mem_db();
        let secret = record_experiment(
            &conn,
            &NewExperiment {
                project: "secret",
                slot: "eval",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("recall"),
                primary_value: Some(0.9),
                status: "kept",
                why: "secret baseline",
            },
        )
        .unwrap();
        let public_recall = record_experiment(
            &conn,
            &NewExperiment {
                project: "public",
                slot: "recall",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("recall"),
                primary_value: Some(0.5),
                status: "kept",
                why: "public recall",
            },
        )
        .unwrap();
        let public_other = record_experiment(
            &conn,
            &NewExperiment {
                project: "public",
                slot: "other",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("recall"),
                primary_value: Some(0.6),
                status: "kept",
                why: "public other slot",
            },
        )
        .unwrap();

        let cross_proj = compare_experiments_in_slot(
            &conn,
            Some("public"),
            Some("recall"),
            &secret["id"].to_string(),
            5,
        );
        assert!(
            cross_proj.is_err(),
            "cross-project baseline must be rejected"
        );

        let cross_slot = compare_experiments_in_slot(
            &conn,
            Some("public"),
            Some("recall"),
            &public_other["id"].to_string(),
            5,
        );
        assert!(cross_slot.is_err(), "cross-slot baseline must be rejected");

        let same = compare_experiments_in_slot(
            &conn,
            Some("public"),
            Some("recall"),
            &public_recall["id"].to_string(),
            5,
        )
        .unwrap();
        assert_eq!(same["baseline"]["id"], public_recall["id"]);
    }

    #[test]
    fn find_best_kept_handles_over_500_rows_and_metric_scoping_and_ms_boundary() {
        assert!(!lower_is_better(Some("items")));
        assert!(!lower_is_better(Some("params")));
        assert!(!lower_is_better(Some("checksums")));
        assert!(!lower_is_better(Some("systems")));
        assert!(lower_is_better(Some("latency_ms")));
        assert!(lower_is_better(Some("ms")));

        let conn = mem_db();
        let first = record_experiment(
            &conn,
            &NewExperiment {
                project: "p500",
                slot: "s",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("recall"),
                primary_value: Some(0.99),
                status: "kept",
                why: "early best",
            },
        )
        .unwrap();
        for _ in 0..505 {
            record_experiment(
                &conn,
                &NewExperiment {
                    project: "p500",
                    slot: "s",
                    branch: None,
                    commit_sha: None,
                    params_json: None,
                    metrics_json: None,
                    primary_metric: Some("recall"),
                    primary_value: Some(0.50),
                    status: "kept",
                    why: "later lower",
                },
            )
            .unwrap();
        }
        let cmp = compare_experiments_in_slot(&conn, Some("p500"), Some("s"), "best", 5).unwrap();
        assert_eq!(cmp["baseline"]["id"], first["id"]);

        // Mixed metrics when slot is None: must not compare recall (0.10) as if it were latency_ms.
        record_experiment(
            &conn,
            &NewExperiment {
                project: "mixed",
                slot: "recall",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("recall"),
                primary_value: Some(0.10),
                status: "kept",
                why: "old recall",
            },
        )
        .unwrap();
        let lat = record_experiment(
            &conn,
            &NewExperiment {
                project: "mixed",
                slot: "latency",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: Some("latency_ms"),
                primary_value: Some(25.0),
                status: "kept",
                why: "new latency",
            },
        )
        .unwrap();
        let cmp_mixed = compare_experiments_in_slot(&conn, Some("mixed"), None, "best", 5).unwrap();
        assert_eq!(cmp_mixed["baseline"]["id"], lat["id"]);
    }

    #[test]
    fn normalizes_project_guards_personal_rejects_control_chars_and_bounds_json() {
        let conn = mem_db();
        let rec = record_experiment(
            &conn,
            &NewExperiment {
                project: "  MyProj  ",
                slot: "s",
                branch: None,
                commit_sha: None,
                params_json: None,
                metrics_json: None,
                primary_metric: None,
                primary_value: None,
                status: "kept",
                why: "ok",
            },
        )
        .unwrap();
        assert_eq!(rec["project"], "myproj");
        let listed = list_experiments(&conn, Some("MYPROJ"), None, None).unwrap();
        assert_eq!(listed["count"], 1);

        for bad_proj in ["personal", " Personal "] {
            assert!(
                record_experiment(
                    &conn,
                    &NewExperiment {
                        project: bad_proj,
                        slot: "s",
                        branch: None,
                        commit_sha: None,
                        params_json: None,
                        metrics_json: None,
                        primary_metric: None,
                        primary_value: None,
                        status: "kept",
                        why: "ok",
                    },
                )
                .is_err()
            );
            assert!(list_experiments(&conn, Some(bad_proj), None, None).is_err());
            assert!(compare_experiments_in_slot(&conn, Some(bad_proj), None, "best", 5).is_err());
        }

        assert!(
            record_experiment(
                &conn,
                &NewExperiment {
                    project: "proj\nnext",
                    slot: "s",
                    branch: None,
                    commit_sha: None,
                    params_json: None,
                    metrics_json: None,
                    primary_metric: None,
                    primary_value: None,
                    status: "kept",
                    why: "ok",
                },
            )
            .is_err()
        );
        assert!(
            record_experiment(
                &conn,
                &NewExperiment {
                    project: "proj",
                    slot: "s",
                    branch: Some("main\0"),
                    commit_sha: None,
                    params_json: None,
                    metrics_json: None,
                    primary_metric: None,
                    primary_value: None,
                    status: "kept",
                    why: "ok",
                },
            )
            .is_err()
        );

        let huge_json = format!(r#"{{"k":"{}"}}"#, "a".repeat(70_000));
        assert!(
            record_experiment(
                &conn,
                &NewExperiment {
                    project: "proj",
                    slot: "s",
                    branch: None,
                    commit_sha: None,
                    params_json: Some(&huge_json),
                    metrics_json: None,
                    primary_metric: None,
                    primary_value: None,
                    status: "kept",
                    why: "ok",
                },
            )
            .is_err()
        );
    }
}
