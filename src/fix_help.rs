//! Join failed-command fix recalls with test recoveries in the same session and project (#332).

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

struct Recall {
    id: i64,
    session: String,
    project: String,
    t: i64,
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
    let mut recalls: Vec<Recall> = Vec::new();
    let mut recoveries: HashMap<(String, String), Vec<i64>> = HashMap::new();

    let activity_path = state.join("memory-hook").join("activity.jsonl");
    if let Ok(bytes) = footnote_core::no_links(&activity_path)
        .and_then(|()| footnote_core::bounded_read(&activity_path))
    {
        for line in String::from_utf8_lossy(&bytes).lines() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(t) = row["t"].as_i64() else {
                continue;
            };
            if t < first_ms {
                continue;
            }
            let Some(event) = row["event"].as_str() else {
                continue;
            };
            let Some(project) = row["project"].as_str() else {
                continue;
            };
            let Some(session) = row["session"].as_str() else {
                continue;
            };
            match event {
                "tool_moment" => {
                    if let Some(reason) = row["reason"].as_str()
                        && reason != "failed_command"
                    {
                        continue;
                    }
                    let Some(ids) = row["ids"].as_array() else {
                        continue;
                    };
                    if ids.is_empty() {
                        continue;
                    }
                    for id_val in ids {
                        if let Some(id) = id_val.as_i64() {
                            recalls.push(Recall {
                                id,
                                session: session.to_owned(),
                                project: project.to_owned(),
                                t,
                            });
                        }
                    }
                }
                "fix_recovery" => {
                    recoveries
                        .entry((session.to_owned(), project.to_owned()))
                        .or_default()
                        .push(t);
                }
                _ => {}
            }
        }
    }

    for (session, project, transcript_path, cwd) in transcripts {
        let times = crate::fix_capture::scan_recovery_timestamps(transcript_path, cwd);
        let entry = recoveries
            .entry((session.clone(), project.clone()))
            .or_default();
        for rt in times {
            if rt >= first_ms {
                entry.push(rt);
            }
        }
    }

    let mut helped: u64 = 0;
    let mut not_helped: u64 = 0;
    let mut by_id: HashMap<i64, (u64, u64)> = HashMap::new();

    for r in &recalls {
        let matched = recoveries
            .get(&(r.session.clone(), r.project.clone()))
            .is_some_and(|times| times.iter().any(|&rt| rt >= r.t));
        let counts = by_id.entry(r.id).or_insert((0, 0));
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

    json!({
        "recalls": total,
        "helped": helped,
        "not_helped": not_helped,
        "help_rate": help_rate,
        "by_memory": by_memory_json,
    })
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
}
