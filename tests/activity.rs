use assert_cmd::Command;
use serde_json::{Value, json};
use std::{ffi::OsString, fs, path::Path, sync::OnceLock, time::Duration};

/// PATH without the folders that hold Footnote Code's compiler indexers. `footnote status` runs each one it finds with
/// `--version` (Node behind both scip ones) and a fresh state folder has no probe cache, so under a parallel cold build that
/// alone outlasted the per-command limit (#320). This test is about memory activity, not about the machine's indexers.
fn path_without_indexers() -> &'static OsString {
    static PATH: OnceLock<OsString> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let has_indexer = |dir: &Path| {
            fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                ["rust-analyzer", "scip-typescript", "scip-python"]
                    .iter()
                    .any(|t| {
                        name.strip_prefix(t)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                    })
            })
        };
        std::env::join_paths(std::env::split_paths(&path).filter(|d| !has_indexer(d))).unwrap()
    })
}

/// Run the engine on `state` and return its JSON output. A failed command fails here, naming itself with its exit status and
/// output: a command that failed silently used to surface later as an unrelated error, such as `memory-list` reporting
/// "unable to open database file" after `remember` had not created the database (#320).
fn footnote(state: &Path, args: &[&str], stdin: Option<Value>) -> Value {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    c.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", path_without_indexers())
        .args(args)
        // Only a guard against a hang: under parallel cold builds starting one process has taken over 10 s (#320).
        .timeout(Duration::from_secs(120));
    if let Some(v) = stdin {
        c.write_stdin(v.to_string());
    }
    let out = c.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let value = if text.trim().is_empty() {
        Some(Value::Null)
    } else {
        serde_json::from_str(&text).ok()
    };
    match value {
        Some(v) if out.status.success() && v.get("error").is_none() => v,
        _ => panic!(
            "footnote {args:?} failed: {}\nstdout: {text}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

#[test]
fn browse_activity_and_jobs_show_what_memory_did_without_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let db = state.join("memory.db");
    let db_arg = db.to_str().unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let m = |text: &str, scope: &str| json!({"text": text, "kind": "fact", "scope": scope, "observed_at": today});
    let saved = footnote(
        state,
        &["--db", db_arg, "remember"],
        Some(json!([
            m("Releases are tagged on Fridays.", "alpha"),
            m("Alpha deploys with blue-green.", "alpha"),
            m("Beta uses SQLite.", "beta"),
            m("Deploys happen after releases are tagged.", "global"),
            m("Synthetic personal deploy note.", "personal")
        ])),
    );

    // Browse: one project, paged, ids usable by forget.
    let list = footnote(
        state,
        &[
            "--db",
            db_arg,
            "memory-list",
            "--project",
            "alpha",
            "--limit",
            "1",
        ],
        None,
    );
    assert_eq!(list["total"], 2, "{list}");
    assert_eq!(list["memories"].as_array().unwrap().len(), 1);
    assert_eq!(list["scopes"].as_array().unwrap().len(), 3);
    let id = list["memories"][0]["id"].as_i64().unwrap().to_string();
    footnote(state, &["--db", db_arg, "forget", &id], None);
    assert_eq!(
        footnote(
            state,
            &["--db", db_arg, "memory-list", "--project", "alpha"],
            None
        )["total"],
        1
    );

    // The hook records ids and projects, never the prompt.
    let secret = "deploys tagged releases zebra-secret-phrase";
    footnote(
        state,
        &["hook"],
        Some(
            json!({"hook_event_name": "UserPromptSubmit", "session_id": "s", "cwd": state, "prompt": secret}),
        ),
    );
    let log_path = state.join("memory-hook/activity.jsonl");
    let old = fs::read_to_string(&log_path).unwrap();
    assert!(
        old.contains("\"recall\"") && old.contains("\"save\"") && !old.contains("zebra"),
        "{old}"
    );
    // A log written by an older binary can still carry a private ID.
    let private = &saved["stored"][4]["id"];
    let log: String = old
        .lines()
        .map(|line| {
            let mut event: Value = serde_json::from_str(line).unwrap();
            if event["event"] == "recall" {
                event["ids"].as_array_mut().unwrap().push(private.clone());
            }
            format!("{event}\n")
        })
        .collect();
    fs::write(&log_path, &log).unwrap();
    let st = footnote(state, &["status"], None);
    assert_eq!(st["products"]["memory"]["recalls_last_7_days"], 1, "{st}");
    let act = footnote(state, &["activity", "--days", "3"], None);
    let days = act["days"].as_array().unwrap();
    assert_eq!(days.len(), 3);
    let day = days.iter().find(|d| d["date"] == today.as_str()).unwrap();
    assert_eq!(day["saved"], 3, "{act}"); // four public saves, one forgotten
    assert_eq!(day["prompts_given_memories"], 1, "{act}");
    let hours = act["hours"].as_array().unwrap();
    assert_eq!(hours.len(), 7, "7-day hourly grid: {act}");
    let today_hours = hours.last().unwrap()["hours"].as_array().unwrap();
    assert_eq!(today_hours.len(), 24, "24 cells per day: {act}");
    let hourly_saved: u64 = today_hours
        .iter()
        .map(|c| c["saved"].as_u64().unwrap())
        .sum();
    let hourly_recalls: u64 = today_hours
        .iter()
        .map(|c| c["recalls"].as_u64().unwrap())
        .sum();
    assert_eq!(
        (hourly_saved, hourly_recalls),
        (4, 1),
        "per-hour saves and recalls: {act}"
    );
    assert!(act["most_used"][0]["memory"]["text"].is_string(), "{act}");
    // Recent recalls, newest first, name the memories that reached the agent (never the prompt).
    let recent = act["recent"].as_array().unwrap();
    assert!(
        !recent.is_empty() && recent[0]["memories"][0]["id"].is_i64(),
        "{act}"
    );
    assert!(
        recent[0]["memories"][0]["scope"].is_string() || recent[0]["memories"][0]["gone"] == true,
        "{act}"
    );
    assert!(
        !act["recent"].to_string().contains("prompt\":"),
        "no prompt text: {act}"
    );
    assert!(
        !recent[0]["ids"].as_array().unwrap().contains(private),
        "{act}"
    );
    assert!(
        !act.to_string().contains("Synthetic personal deploy note"),
        "{act}"
    );

    // Switched off: nothing more is logged.
    footnote(state, &["config", "set", "memory.activity", "false"], None);
    footnote(
        state,
        &["hook"],
        Some(
            json!({"hook_event_name": "UserPromptSubmit", "session_id": "s", "cwd": state, "prompt": "deploys releases"}),
        ),
    );
    assert_eq!(
        fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap(),
        log
    );

    // Jobs: an indexing run is listed, finished, with its count.
    let docs = state.join("docs");
    fs::create_dir_all(&docs).unwrap();
    fs::write(docs.join("a.md"), "# A\nalpha\n").unwrap();
    fs::write(docs.join("b.md"), "# B\nbeta\n").unwrap();
    let corpus = state.join("corpus.db");
    let d = docs.to_str().unwrap();
    footnote(
        state,
        &[
            "--db",
            corpus.to_str().unwrap(),
            "index",
            "--root",
            d,
            "--allow",
            d,
        ],
        None,
    );
    let jobs = footnote(state, &["jobs"], None);
    let job = &jobs["jobs"][0];
    assert_eq!(
        (job["kind"].as_str(), job["state"].as_str()),
        (Some("library.index"), Some("done")),
        "{jobs}"
    );
    assert_eq!(job["done"], 2, "{jobs}");
}
