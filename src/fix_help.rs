//! Join failed-command fix recalls with test recoveries in the same session and project (#332).

use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(serde::Deserialize)]
struct ActivityRow<'a> {
    t: Option<i64>,
    #[serde(borrow)]
    event: Option<Cow<'a, str>>,
    #[serde(borrow)]
    project: Option<Cow<'a, str>>,
    #[serde(borrow)]
    session: Option<Cow<'a, str>>,
    #[serde(borrow)]
    reason: Option<Cow<'a, str>>,
    ids: Option<Vec<i64>>,
}

#[derive(Default)]
struct KeyInterner {
    by_session: HashMap<String, HashMap<String, u32>>,
    next: u32,
}

impl KeyInterner {
    fn intern(&mut self, session: &str, project: &str) -> u32 {
        if let Some(&id) = self.by_session.get(session).and_then(|m| m.get(project)) {
            return id;
        }
        let id = self.next;
        self.next += 1;
        let inner = match self.by_session.get_mut(session) {
            Some(m) => m,
            None => self.by_session.entry(session.to_owned()).or_default(),
        };
        inner.insert(project.to_owned(), id);
        id
    }
}

fn day_start_ms(first_day: &str) -> i64 {
    time::Date::parse(
        first_day,
        &time::format_description::well_known::Iso8601::DATE,
    )
    .map(|d| d.midnight().assume_utc().unix_timestamp() * 1_000)
    .unwrap_or(0)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Reports whether recalled fixes were followed by a test recovery in the same session and project,
/// reading `<state>/memory-hook/activity.jsonl` from UTC midnight of `first_day`.
pub(crate) fn report(state: &Path, first_day: &str) -> Value {
    report_with_transcripts(state, day_start_ms(first_day), &[])
}

/// Same as [`report`], but also scans `transcripts` (`(session, project, transcript_path, cwd)`)
/// for test recoveries starting at `first_ms` (Unix milliseconds).
pub(crate) fn report_with_transcripts(
    state: &Path,
    first_ms: i64,
    transcripts: &[(String, String, PathBuf, PathBuf)],
) -> Value {
    let mut keys = KeyInterner::default();
    // (key_id, memory_id, t)
    let mut recalls: Vec<(u32, i64, i64)> = Vec::new();
    let mut max_recovery_t: HashMap<u32, i64> = HashMap::new();

    let activity_path = state.join("memory-hook").join("activity.jsonl");
    let mut read_error: Option<String> = None;
    let activity_bytes = match footnote_core::bounded_read_optional(&activity_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            read_error = Some(format!("{err:#}"));
            None
        }
    };
    if let Some(bytes) = activity_bytes {
        for line in String::from_utf8_lossy(&bytes).lines() {
            if !line.contains("\"tool_moment\"") && !line.contains("\"fix_recovery\"") {
                continue;
            }
            let Ok(row) = serde_json::from_str::<ActivityRow<'_>>(line) else {
                continue;
            };
            let Some(t) = row.t else {
                continue;
            };
            if t < first_ms {
                continue;
            }
            let (Some(event), Some(project), Some(session)) = (
                row.event.as_deref(),
                row.project.as_deref(),
                row.session.as_deref(),
            ) else {
                continue;
            };
            match event {
                "tool_moment" => {
                    if row
                        .reason
                        .as_deref()
                        .is_some_and(|reason| reason != "failed_command")
                    {
                        continue;
                    }
                    let Some(ids) = row.ids.as_deref() else {
                        continue;
                    };
                    if ids.is_empty() {
                        continue;
                    }
                    let key_id = keys.intern(session, project);
                    for &id in ids {
                        recalls.push((key_id, id, t));
                    }
                }
                "fix_recovery" => {
                    let key_id = keys.intern(session, project);
                    max_recovery_t
                        .entry(key_id)
                        .and_modify(|cur| *cur = (*cur).max(t))
                        .or_insert(t);
                }
                _ => {}
            }
        }
    }

    for (session, project, transcript_path, cwd) in transcripts {
        let times = crate::fix_capture::scan_recovery_timestamps(transcript_path, cwd);
        let mut best: Option<i64> = None;
        for rt in times {
            if rt >= first_ms {
                best = Some(best.map_or(rt, |cur| cur.max(rt)));
            }
        }
        if let Some(rt) = best {
            let key_id = keys.intern(session, project);
            max_recovery_t
                .entry(key_id)
                .and_modify(|cur| *cur = (*cur).max(rt))
                .or_insert(rt);
        }
    }

    let mut helped: u64 = 0;
    let mut not_helped: u64 = 0;
    let mut by_id: HashMap<i64, (u64, u64)> = HashMap::new();

    for &(key_id, memory_id, t) in &recalls {
        let matched = max_recovery_t.get(&key_id).is_some_and(|&max_t| max_t >= t);
        let counts = by_id.entry(memory_id).or_insert((0, 0));
        if matched {
            helped += 1;
            counts.0 += 1;
        } else {
            not_helped += 1;
            counts.1 += 1;
        }
    }

    let total = helped + not_helped;
    let help_rate = if total == 0 {
        Value::Null
    } else {
        json!(round3(helped as f64 / total as f64))
    };

    let mut by_memory: Vec<(i64, u64, u64)> =
        by_id.into_iter().map(|(id, (h, nh))| (id, h, nh)).collect();
    by_memory.sort_by(|a, b| {
        (b.1 + b.2)
            .cmp(&(a.1 + a.2))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    let by_memory_json: Vec<Value> = by_memory
        .into_iter()
        .map(|(id, h, nh)| {
            let t = h + nh;
            let rate = if t == 0 {
                Value::Null
            } else {
                json!(round3(h as f64 / t as f64))
            };
            json!({
                "id": id,
                "helped": h,
                "not_helped": nh,
                "help_rate": rate,
            })
        })
        .collect();

    let mut out = json!({
        "recalls": total,
        "helped": helped,
        "not_helped": not_helped,
        "help_rate": help_rate,
        "by_memory": by_memory_json,
    });
    if let Some(err) = read_error {
        out["error"] = json!(err);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn invalid_utf8_line_does_not_hide_later_rows() {
        let dir = tempfile::tempdir().unwrap();
        let hook_dir = dir.path().join("memory-hook");
        fs::create_dir_all(&hook_dir).unwrap();
        let log = [
            &br#"{"t":2000,"event":"tool_moment","project":"p","session":"s","ids":[1]}"#[..],
            b"\n\xff\xfe\n",
            br#"{"t":3000,"event":"fix_recovery","project":"p","session":"s"}"#,
            b"\n",
        ]
        .concat();
        fs::write(hook_dir.join("activity.jsonl"), log).unwrap();

        let res = report_with_transcripts(dir.path(), 1000, &[]);
        assert_eq!(res["recalls"], 1);
        assert_eq!(res["helped"], 1);
    }

    #[test]
    fn empty_activity_returns_zero_recalls_and_null_rate() {
        let dir = tempfile::tempdir().unwrap();
        let res = report(dir.path(), "2026-11-25");
        assert_eq!(res["recalls"], 0);
        assert_eq!(res["helped"], 0);
        assert_eq!(res["not_helped"], 0);
        assert!(res["help_rate"].is_null());
        assert_eq!(res["by_memory"], json!([]));
        assert!(res.get("error").is_none());
    }

    #[test]
    fn non_not_found_activity_read_error_is_flagged_in_json() {
        let dir = tempfile::tempdir().unwrap();
        let hook_dir = dir.path().join("memory-hook");
        fs::create_dir_all(hook_dir.join("activity.jsonl")).unwrap();

        let res = report(dir.path(), "2026-11-25");
        assert_eq!(res["recalls"], 0);
        assert_eq!(res["helped"], 0);
        assert_eq!(res["not_helped"], 0);
        assert!(res["help_rate"].is_null());
        assert_eq!(res["by_memory"], json!([]));
        let err = res["error"]
            .as_str()
            .expect("non-NotFound read error must be exposed");
        assert!(!err.is_empty());
    }

    #[test]
    fn joins_activity_recalls_with_recoveries_scoped_by_session_project_and_time() {
        let dir = tempfile::tempdir().unwrap();
        let hook_dir = dir.path().join("memory-hook");
        fs::create_dir_all(&hook_dir).unwrap();
        let activity = [
            // Before first_ms (1000) -> ignored
            r#"{"t":500,"event":"tool_moment","project":"p1","session":"s1","ids":[99],"reason":"failed_command"}"#,
            // Recalled in (p1, s1) at t=2000, recovered at t=3000 -> helped
            r#"{"t":2000,"event":"tool_moment","project":"p1","session":"s1","ids":[12,15],"reason":"failed_command"}"#,
            r#"{"t":3000,"event":"fix_recovery","project":"p1","session":"s1"}"#,
            // Recalled in (p1, s1) at t=4000, no recovery >= 4000 -> not_helped
            r#"{"t":4000,"event":"tool_moment","project":"p1","session":"s1","ids":[12]}"#,
            // Different session (s2) -> not helped by s1's recovery
            r#"{"t":2000,"event":"tool_moment","project":"p1","session":"s2","ids":[12],"reason":"failed_command"}"#,
            // Different project (p2) -> not helped by p1's recovery
            r#"{"t":2000,"event":"tool_moment","project":"p2","session":"s1","ids":[15],"reason":"failed_command"}"#,
            // Other reason -> ignored
            r#"{"t":2000,"event":"tool_moment","project":"p1","session":"s1","ids":[77],"reason":"other"}"#,
        ]
        .join("\n");
        fs::write(hook_dir.join("activity.jsonl"), activity).unwrap();

        let res = report_with_transcripts(dir.path(), 1000, &[]);
        assert_eq!(res["recalls"], 5);
        assert_eq!(res["helped"], 2);
        assert_eq!(res["not_helped"], 3);
        assert_eq!(res["help_rate"], 0.4);
        assert_eq!(
            res["by_memory"],
            json!([
                {"id": 12, "helped": 1, "not_helped": 2, "help_rate": 0.333},
                {"id": 15, "helped": 1, "not_helped": 1, "help_rate": 0.5}
            ])
        );
    }

    #[test]
    fn joins_activity_recall_with_transcript_test_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join("lib.rs"), "fn f() {}\n").unwrap();

        let hook_dir = dir.path().join("memory-hook");
        fs::create_dir_all(&hook_dir).unwrap();
        let recall_ms = time::OffsetDateTime::parse(
            "2026-11-25T10:00:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
        .unix_timestamp()
            * 1_000;
        fs::write(
            hook_dir.join("activity.jsonl"),
            format!(
                r#"{{"t":{recall_ms},"event":"tool_moment","project":"proj","session":"sess1","ids":[42],"reason":"failed_command"}}"#
            ),
        )
        .unwrap();

        let transcript = dir.path().join("transcript.jsonl");
        let cwd_str = repo.to_string_lossy().replace('\\', "\\\\");
        let file_str = repo.join("lib.rs").to_string_lossy().replace('\\', "\\\\");
        let lines = [
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-25T09:59:50Z","cwd":"{cwd_str}","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"cargo test"}}}}]}}}}"#
            ),
            format!(
                r#"{{"type":"user","timestamp":"2026-11-25T09:59:55Z","cwd":"{cwd_str}","message":{{"content":[{{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"Exit code 1\nfailed"}}]}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-25T10:00:05Z","cwd":"{cwd_str}","message":{{"content":[{{"type":"tool_use","id":"e1","name":"Edit","input":{{"file_path":"{file_str}"}}}}]}}}}"#
            ),
            format!(
                r#"{{"type":"user","timestamp":"2026-11-25T10:00:06Z","cwd":"{cwd_str}","toolUseResult":{{"filePath":"{file_str}"}},"message":{{"content":[{{"type":"tool_result","tool_use_id":"e1","is_error":false,"content":"ok"}}]}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-25T10:00:10Z","cwd":"{cwd_str}","message":{{"content":[{{"type":"tool_use","id":"t2","name":"Bash","input":{{"command":"cargo test"}}}}]}}}}"#
            ),
            format!(
                r#"{{"type":"user","timestamp":"2026-11-25T10:00:15Z","cwd":"{cwd_str}","toolUseResult":{{"interrupted":false,"stdout":"ok"}},"message":{{"content":[{{"type":"tool_result","tool_use_id":"t2","is_error":false,"content":"ok"}}]}}}}"#
            ),
        ]
        .join("\n");
        fs::write(&transcript, lines).unwrap();

        let res = report_with_transcripts(
            dir.path(),
            recall_ms - 60_000,
            &[("sess1".to_owned(), "proj".to_owned(), transcript, repo)],
        );
        assert_eq!(res["recalls"], 1);
        assert_eq!(res["helped"], 1);
        assert_eq!(res["not_helped"], 0);
        assert_eq!(res["help_rate"], 1.0);
        assert_eq!(
            res["by_memory"],
            json!([{"id": 42, "helped": 1, "not_helped": 0, "help_rate": 1.0}])
        );
    }

    #[test]
    fn skips_unrelated_events_and_tracks_max_recovery_timestamp_per_session_project() {
        let dir = tempfile::tempdir().unwrap();
        let hook_dir = dir.path().join("memory-hook");
        fs::create_dir_all(&hook_dir).unwrap();
        let activity = [
            r#"{"t":1500,"event":"recall","project":"p\"1","session":"s\"1","ids":[1,2]}"#,
            r#"{"t":1600,"event":"pack","project":"p\"1","session":"s\"1","ids":[3]}"#,
            r#"{"t":2000,"event":"tool_moment","project":"p\"1","session":"s\"1","ids":[10,11]}"#,
            // Earlier recovery first, then later recovery, then an even earlier out-of-order one.
            r#"{"t":2500,"event":"fix_recovery","project":"p\"1","session":"s\"1"}"#,
            r#"{"t":5000,"event":"fix_recovery","project":"p\"1","session":"s\"1"}"#,
            r#"{"t":1800,"event":"fix_recovery","project":"p\"1","session":"s\"1"}"#,
            // Recall between the two recoveries: still matched by max_recovery_t=5000.
            r#"{"t":4500,"event":"tool_moment","project":"p\"1","session":"s\"1","ids":[10]}"#,
            // Recall after max_recovery_t=5000: not helped.
            r#"{"t":5001,"event":"tool_moment","project":"p\"1","session":"s\"1","ids":[11]}"#,
        ]
        .join("\n");
        fs::write(hook_dir.join("activity.jsonl"), activity).unwrap();

        let res = report_with_transcripts(dir.path(), 1000, &[]);
        assert_eq!(res["recalls"], 4);
        assert_eq!(res["helped"], 3);
        assert_eq!(res["not_helped"], 1);
        assert_eq!(res["help_rate"], 0.75);
        assert_eq!(
            res["by_memory"],
            json!([
                {"id": 10, "helped": 2, "not_helped": 0, "help_rate": 1.0},
                {"id": 11, "helped": 1, "not_helped": 1, "help_rate": 0.5}
            ])
        );
    }
}
