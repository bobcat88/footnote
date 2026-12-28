//! `footnote activity`: what memory did, day by day (the launcher's Activity screen; the visibility principle).
//! Saves come from the memory database and `save` events in the hook's activity log; sessions and prompts given memories
//! come from the hook's activity log, which holds ids, counts and projects only, never what was asked.
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Recalls listed in `recent`, newest first.
const RECENT: usize = 20;

/// Whether `db` is the memory database configured in `state`. A path that cannot be made absolute never matches.
pub(crate) fn is_state_db(state: &Path, db: &Path) -> bool {
    crate::status::memory_db(state).is_ok_and(|mem| {
        matches!(
            (std::path::absolute(db), std::path::absolute(mem)),
            (Ok(a), Ok(b)) if a == b
        )
    })
}

/// Record a memory save (`t` in ms and `n` live memories stored) in `<state>/memory-hook/activity.jsonl` so
/// `footnote activity` can report saves per hour (#635). Skipped for ad-hoc `--db` databases outside the state folder.
pub(crate) fn log_save(db: &Path, report: &Value) {
    let n = report["stored"].as_array().map_or(0, |a| {
        a.iter()
            .filter(|r| r["pending_review"] != true && r["scope"] != "personal")
            .count()
    });
    if n == 0 {
        return;
    }
    let Ok(state) = crate::state::state_dir() else {
        return;
    };
    if !is_state_db(&state, db) {
        return;
    }
    let on = footnote_core::config::policy_bool_switch(&state, "memory.activity", true);
    if !on {
        return;
    }
    let dir = state.join("memory-hook");
    if crate::state::ensure_private_dir(&dir).is_err() {
        return;
    }
    crate::hook::append_activity(
        &dir,
        &json!({
            "t": footnote_core::audit::now_ms(),
            "event": "save",
            "n": n,
        }),
    );
}

#[derive(Default)]
struct LocalDay {
    saved_db: i64,
    recalls: u64,
    sessions: u64,
    hours: [(u64, u64); 24],
}

pub fn activity(db: Option<&Path>, days: u16) -> Result<Value> {
    let state = crate::state::state_dir()?;
    let now_utc = time::OffsetDateTime::now_utc();
    let offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    activity_in(&state, db, days, now_utc, offset)
}

pub(super) fn activity_in(
    state: &Path,
    db_override: Option<&Path>,
    days: u16,
    now_utc: time::OffsetDateTime,
    _offset: time::UtcOffset,
) -> Result<Value> {
    let settings = footnote_core::config::product_settings(state, "memory")?;
    let db = match db_override {
        Some(p) => p.to_path_buf(),
        None => settings["db"]
            .as_str()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| state.join("memory.db")),
    };
    let today = now_utc.date();
    let first = today - time::Duration::days(i64::from(days) - 1);
    let week_first = today - time::Duration::days(6);

    let mut by_day: BTreeMap<String, Value> = BTreeMap::new();
    for d in 0..days {
        let date = (first + time::Duration::days(i64::from(d))).to_string();
        by_day.insert(
            date.clone(),
            json!({
                "date": date,
                "saved": 0,
                "sessions": 0,
                "prompts_given_memories": 0,
                "recall_misses": 0,
                "recall_skips": 0,
            }),
        );
    }
    let mut week: BTreeMap<String, LocalDay> = BTreeMap::new();
    for d in 0..7 {
        let date = (week_first + time::Duration::days(d)).to_string();
        week.insert(date, LocalDay::default());
    }

    let conn = if db.exists() {
        Some(crate::app::open(&db, false)?)
    } else {
        None
    };
    let public = footnote_search::store::PUBLIC_MEMORY;
    let private_ids = if let Some(c) = &conn {
        let earliest = first.min(week_first).to_string();
        let mut s = c.prepare(&format!(
            "SELECT m.observed_at, count(*) FROM memories m JOIN sources s ON s.id=m.source_id WHERE s.status='indexed' AND {public} AND m.observed_at >= ?1 GROUP BY m.observed_at",
        ))?;
        for row in s.query_map([earliest], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (date, n) = row?;
            if let Some(day) = by_day.get_mut(&date) {
                day["saved"] = json!(n);
            }
            if let Some(w) = week.get_mut(&date) {
                w.saved_db = n;
            }
        }
        footnote_search::store::personal_chunk_ids(c)?
    } else {
        Default::default()
    };

    let utc_since = (first.midnight().assume_utc().unix_timestamp() * 1000).max(0) as u64;
    let week_since = (week_first.midnight().assume_utc().unix_timestamp() * 1000).max(0) as u64;
    let since_ms = utc_since.min(week_since);
    let mut used: HashMap<i64, u64> = HashMap::new();
    let mut recent: Vec<Value> = Vec::new();
    let (mut total_hits, mut total_misses, mut total_skips) = (0u64, 0u64, 0u64);
    let log_path = state.join("memory-hook/activity.jsonl");
    let log = footnote_core::no_links(&log_path)
        .and_then(|()| footnote_core::bounded_read(&log_path))
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    for mut v in log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let Some(t) = v["t"].as_u64().filter(|t| *t >= since_ms) else {
            continue;
        };
        let Ok(dt) = time::OffsetDateTime::from_unix_timestamp((t / 1000) as i64) else {
            continue;
        };
        let date = dt.date().to_string();
        if t >= week_since {
            let h = usize::from(dt.hour());
            if let Some(w) = week.get_mut(&date) {
                match v["event"].as_str() {
                    Some("save") => w.hours[h].0 += v["n"].as_u64().unwrap_or(1),
                    Some("recall") => {
                        w.hours[h].1 += 1;
                        w.recalls += 1;
                    }
                    Some("pack") => w.sessions += 1,
                    _ => {}
                }
            }
        }
        if t < utc_since {
            continue;
        }
        let Some(day) = by_day.get_mut(&date) else {
            continue;
        };
        if let Some(ids) = v["ids"].as_array_mut() {
            ids.retain(|id| id.as_i64().is_some_and(|id| !private_ids.contains(&id)));
        }
        match v["event"].as_str() {
            Some("pack") => {
                recent.push(
                    json!({"t": t, "event": v["event"], "project": v["project"], "ids": v["ids"]}),
                );
                day["sessions"] = json!(day["sessions"].as_u64().unwrap_or(0) + 1);
            }
            Some("recall") => {
                recent.push(
                    json!({"t": t, "event": v["event"], "project": v["project"], "ids": v["ids"]}),
                );
                day["prompts_given_memories"] =
                    json!(day["prompts_given_memories"].as_u64().unwrap_or(0) + 1);
                total_hits += 1;
            }
            Some("recall_miss") => {
                day["recall_misses"] = json!(day["recall_misses"].as_u64().unwrap_or(0) + 1);
                total_misses += 1;
                continue;
            }
            Some("recall_skip") => {
                day["recall_skips"] = json!(day["recall_skips"].as_u64().unwrap_or(0) + 1);
                total_skips += 1;
                continue;
            }
            _ => continue,
        }
        for id in v["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
        {
            *used.entry(id).or_default() += 1;
        }
    }

    let hours: Vec<Value> = week
        .into_iter()
        .map(|(date, w)| {
            let hourly_saved: u64 = w.hours.iter().map(|(s, _)| *s).sum();
            let cells: Vec<Value> = w
                .hours
                .iter()
                .map(|(s, r)| json!({"saved": s, "recalls": r}))
                .collect();
            if let Some(day) = by_day.get_mut(&date) {
                day["hours"] = json!(cells);
            }
            let saved = if w.saved_db > 0 {
                w.saved_db as u64
            } else {
                hourly_saved
            };
            json!({
                "date": date,
                "saved": saved,
                "recalls": w.recalls,
                "sessions": w.sessions,
                "hours": cells,
            })
        })
        .collect();

    // The newest recalls first, each with what reached the agent (never the prompt, which is not recorded).
    recent.reverse();
    recent.truncate(RECENT);
    let mut top: Vec<(i64, u64)> = used.into_iter().collect();
    let cmp = |a: &(i64, u64), b: &(i64, u64)| b.1.cmp(&a.1).then(a.0.cmp(&b.0));
    if top.len() > 10 {
        top.select_nth_unstable_by(9, cmp);
        top.truncate(10);
    }
    top.sort_unstable_by(cmp);

    let mut needed_ids: Vec<i64> = recent
        .iter()
        .flat_map(|r| {
            r["ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
        })
        .chain(top.iter().map(|(id, _)| *id))
        .collect();
    needed_ids.sort_unstable();
    needed_ids.dedup();

    let mut meta_by_id: HashMap<i64, (String, String, String, String)> = HashMap::new();
    if let Some(c) = &conn
        && !needed_ids.is_empty()
    {
        let ids_json = serde_json::to_string(&needed_ids)?;
        let mut stmt = c.prepare(&format!(
            "SELECT c.id, m.kind, m.scope, m.observed_at, c.text FROM chunks c JOIN memories m ON m.source_id=c.source_id WHERE c.id IN (SELECT value FROM json_each(?1)) AND {public}"
        ))?;
        for row in stmt.query_map([ids_json], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ),
            ))
        })? {
            let (id, info) = row?;
            meta_by_id.insert(id, info);
        }
    }

    for r in &mut recent {
        let ids: Vec<i64> = r["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();
        let memories: Vec<Value> = ids
            .into_iter()
            .map(|id| match meta_by_id.get(&id) {
                Some((kind, scope, observed_at, text)) => json!({
                    "id": id,
                    "kind": kind,
                    "scope": scope,
                    "observed_at": observed_at,
                    "text": text.chars().take(120).collect::<String>(),
                }),
                None => json!({"id": id, "gone": true}),
            })
            .collect();
        r["memories"] = json!(memories);
    }
    let mut most_used = Vec::new();
    for (id, times) in top {
        let memory = meta_by_id.get(&id).map(|(kind, scope, _, text)| {
            json!({
                "kind": kind,
                "scope": scope,
                "text": text.chars().take(160).collect::<String>(),
            })
        });
        most_used.push(json!({"id": id, "times": times, "memory": memory}));
    }
    Ok(json!({
        "days": by_day.into_values().collect::<Vec<_>>(),
        "hours": hours,
        "most_used": most_used,
        "recent": recent,
        "recall": {"hits": total_hits, "misses": total_misses, "skips": total_skips},
        "activity_log": settings
            .get("activity")
            .is_none_or(|v| v.as_bool().unwrap_or(false)),
        "note": "dates in UTC; saves by the date the agent observed; prompt text is never recorded",
    }))
}

#[cfg(test)]
mod w4b_activity_tests {
    use super::*;

    #[test]
    fn only_the_configured_memory_db_counts_as_the_state_db() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        assert!(is_state_db(state, &state.join("memory.db")));
        assert!(!is_state_db(state, &state.join("adhoc.db")));
        // Two paths that both fail to resolve are not equal.
        std::fs::write(state.join("memory.json"), r#"{"db":""}"#).unwrap();
        assert!(!is_state_db(state, Path::new("")));
    }

    #[test]
    fn activity_aligns_hours_and_by_day_in_utc_when_local_date_differs() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        std::fs::create_dir_all(state.join("memory-hook")).unwrap();
        // 2026-12-17T23:30:00Z is 2026-12-17 in UTC, but 2026-12-18 in UTC+2.
        let now_utc = time::OffsetDateTime::parse(
            "2026-12-17T23:30:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let offset = time::UtcOffset::from_hms(2, 0, 0).unwrap();
        let t_ms = (now_utc.unix_timestamp() * 1000) as u64;
        std::fs::write(
            state.join("memory-hook/activity.jsonl"),
            format!("{{\"t\":{t_ms},\"event\":\"save\",\"n\":3}}\n"),
        )
        .unwrap();

        let out = activity_in(state, None, 7, now_utc, offset).unwrap();
        let days = out["days"].as_array().unwrap();
        let utc_today_row = days.iter().find(|d| d["date"] == "2026-12-17").unwrap();
        assert!(
            utc_today_row.get("hours").is_some(),
            "UTC today row in `days` must have `hours` even when local date is ahead"
        );
        let hours = out["hours"].as_array().unwrap();
        let utc_hour_row = hours.iter().find(|h| h["date"] == "2026-12-17").unwrap();
        assert_eq!(utc_hour_row["hours"][23]["saved"], 3);
    }

    #[test]
    fn activity_uses_explicit_db_override_for_saved_counts() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let other = state.join("other.db");
        let mut c = crate::app::open(&other, true).unwrap();
        let items = json!([
            {"text": "Saved in override db.", "kind": "fact", "scope": "demo", "observed_at": "2026-12-17"}
        ]);
        crate::memory::remember(&mut c, &items, &[], "cli").unwrap();
        drop(c);

        let now_utc = time::OffsetDateTime::parse(
            "2026-12-17T12:00:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let default_out = activity_in(state, None, 7, now_utc, time::UtcOffset::UTC).unwrap();
        let default_today = default_out["days"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["date"] == "2026-12-17")
            .unwrap();
        assert_eq!(default_today["saved"], 0, "{default_out}");

        let override_out =
            activity_in(state, Some(&other), 7, now_utc, time::UtcOffset::UTC).unwrap();
        let override_today = override_out["days"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["date"] == "2026-12-17")
            .unwrap();
        assert_eq!(override_today["saved"], 1, "{override_out}");
    }
}
