//! `footnote frame` (#311): how ready a new project is to start building. A readiness score from 0 to 100 is the sum of
//! weighted, named checks; each says why it matters and the one action that fixes it. Open questions (goal, users,
//! constraints, how to run tests) are answered with `--set key=value`, stored in project memory as facts and counted on the
//! next run. Local and deterministic: it reads files, the docs cache and project memory; no network, no model.
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// Verdict bands: `ready` from 80, `almost` from 50, else `not yet`.
const READY: u32 = 80;
const ALMOST: u32 = 50;

/// `(key, question)`; the answer to each is stored as a memory fact.
const QUESTIONS: &[(&str, &str)] = &[
    ("goal", "What are you building, in one sentence?"),
    ("users", "Who uses it?"),
    (
        "constraints",
        "Any constraints: deadline, platform, performance, licence, things it must not do?",
    ),
    ("tests", "How do you run the tests?"),
];

/// Answers parsed from `key=value`; unknown keys and empty values are errors, not silently dropped.
fn parse(set: &[String]) -> Result<Vec<(&'static str, String)>> {
    set.iter()
        .map(|s| {
            let (k, v) = s.split_once('=').unwrap_or((s, ""));
            let Some((key, _)) = QUESTIONS.iter().find(|(q, _)| *q == k.trim()) else {
                bail!("--set takes goal, users, constraints or tests as key=value, not {s:?}");
            };
            let v = v.trim();
            if v.is_empty() || v.chars().count() > 500 {
                bail!("--set {key}=... needs an answer of 1 to 500 characters");
            }
            Ok((*key, v.to_string()))
        })
        .collect()
}

fn text_of(root: &Path, names: &[&str]) -> Option<String> {
    let mut entries: Vec<_> = std::fs::read_dir(root).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let e = entries.into_iter().find(|e| {
        let n = e.file_name().to_string_lossy().to_lowercase();
        e.path().is_file()
            && names
                .iter()
                .any(|w| n == *w || n.strip_prefix(w).is_some_and(|rest| rest.starts_with('.')))
    })?;
    std::fs::read_to_string(e.path()).ok()
}

/// A test command found in the project's own files, else None.
fn test_command(root: &Path) -> Option<&'static str> {
    let has = |f: &str| root.join(f).is_file();
    let mentions =
        |f: &str, w: &str| std::fs::read_to_string(root.join(f)).is_ok_and(|t| t.contains(w));
    // Only the Python branch reads it, so the folder is scanned only when the earlier markers miss.
    let py_tests = || {
        std::fs::read_dir(root.join("tests"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("test_") && n.ends_with(".py")
            })
    };
    if has("Cargo.toml") {
        Some("cargo test")
    } else if mentions("package.json", "\"test\"") {
        Some("npm test")
    } else if has("go.mod") {
        Some("go test ./...")
    } else if has("pytest.ini")
        || has("tox.ini")
        || mentions("pyproject.toml", "pytest")
        || py_tests()
    {
        Some("pytest")
    } else if std::fs::read_to_string(root.join("Makefile"))
        .is_ok_and(|t| t.lines().any(|l| l.starts_with("test:")))
    {
        Some("make test")
    } else {
        None
    }
}

/// "docs ready n/m": libraries whose docs are searchable with vectors, out of the project's libraries.
pub(crate) fn progress_line(ready: usize, total: usize) -> Option<String> {
    (total > 0).then(|| format!("docs ready {ready}/{total}"))
}

/// How many of the libraries have a cached docs entry (the site name is, or contains, the library name), and how many of
/// those have every vector ("docs ready n/m").
fn cached(libs: &[String]) -> (usize, usize) {
    #[cfg(feature = "library")]
    if let Ok(state) = crate::state::state_dir() {
        let entries = crate::docs::entries(&state);
        // shortcut: substring match on the site name; exact library-to-site mapping would need the docs index to store it.
        let mine = |l: &String| {
            let l = l.to_lowercase();
            entries
                .iter()
                .filter(move |e| e.0 == l || e.0.contains(&l))
                .map(|e| &e.2)
                .collect::<Vec<_>>()
        };
        let cur = crate::docs::now_with_queue(&state, false);
        // One match per library, and one readiness check per docs db even when several libraries share it.
        let mut checked: std::collections::HashMap<&_, bool> = std::collections::HashMap::new();
        let (mut have, mut ready) = (0, 0);
        for l in libs {
            let dbs = mine(l);
            if dbs.is_empty() {
                continue;
            }
            have += 1;
            let any = dbs.into_iter().any(|db| {
                *checked
                    .entry(db)
                    .or_insert_with(|| crate::docs::status(db, &cur).0 == "ready")
            });
            ready += usize::from(any);
        }
        return (have, ready);
    }
    let _ = libs;
    (0, 0)
}

#[cfg(feature = "memory")]
fn head(root: &str, key: &str) -> String {
    format!("Frame answer {key} of {root}: ")
}

/// The stored answers of this folder as `key -> (chunk ids, value)` using an open connection.
#[cfg(feature = "memory")]
fn stored_in(
    c: &rusqlite::Connection,
    root: &str,
    scope: &str,
) -> Result<BTreeMap<&'static str, (Vec<i64>, String)>> {
    let mut out = BTreeMap::new();
    let scope_expr = footnote_search::store::MEMORY_SCOPE;
    let public_mem = footnote_search::store::PUBLIC_MEMORY;
    let mut q = c.prepare(&format!(
        "SELECT ch.id, ch.text FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks ch ON ch.source_id=s.id \
         WHERE {scope_expr}=?1 AND {public_mem} AND s.status='indexed' AND substr(ch.text,1,length(?2))=?2 ORDER BY ch.id",
    ))?;
    for (key, _) in QUESTIONS {
        let h = head(root, key);
        let rows = q.query_map(rusqlite::params![scope, h], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, text) = row?;
            let Some(value) = text.strip_prefix(&h) else {
                continue;
            };
            let e = out.entry(*key).or_insert((vec![], String::new()));
            e.0.push(id);
            e.1 = value.to_string();
        }
    }
    Ok(out)
}

/// The stored answers of this folder as `key -> (chunk ids, value)`.
#[cfg(feature = "memory")]
fn stored(root: &str) -> Result<BTreeMap<&'static str, (Vec<i64>, String)>> {
    let db = crate::status::memory_db(&crate::state::state_dir()?)?;
    if !db.exists() {
        return Ok(BTreeMap::new());
    }
    let c = crate::app::open(&db, false)?;
    let scope = crate::hook::project_of(root);
    stored_in(&c, root, &scope)
}

#[cfg(feature = "memory")]
fn apply_answers(
    mem_db: &Path,
    root_s: &str,
    scope: &str,
    answers: &[(&'static str, String)],
    known: &mut BTreeMap<&'static str, (Vec<i64>, String)>,
) -> Result<()> {
    let mut c = crate::app::open(mem_db, true)?;
    let today = time::OffsetDateTime::now_utc().date().to_string();
    for (key, value) in answers {
        let old_ids = known.get(key).map(|k| k.0.clone()).unwrap_or_default();
        let text = format!("{}{value}", head(root_s, key));
        let mut keep_id = None;
        for &id in &old_ids {
            let existing: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
                "SELECT ch.text FROM chunks ch JOIN sources s ON s.id=ch.source_id JOIN memories m ON m.source_id=s.id \
                 WHERE ch.id=?1 AND s.status='indexed' AND m.kind='fact'",
                [id],
                |r| r.get(0),
            ))?;
            if existing.as_deref() == Some(text.as_str()) {
                keep_id = Some(id);
            }
        }
        let new_ids = if let Some(id) = keep_id {
            vec![id]
        } else {
            let report = crate::memory::remember(
                &mut c,
                &json!([{"text": text, "kind": "fact", "scope": scope, "observed_at": today}]),
                &[],
                "cli",
            )?;
            let ids: Vec<i64> = report["stored"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v["id"].as_i64())
                .collect();
            if ids.is_empty() {
                bail!("could not store updated frame answer for {key}; previous entries were kept");
            }
            crate::activity::log_save(mem_db, &report);
            ids
        };
        for id in old_ids {
            if Some(id) != keep_id {
                crate::memory::forget(&mut c, id)?;
            }
        }
        known.insert(key, (new_ids, value.clone()));
    }
    Ok(())
}

/// `footnote frame`. `set`: answers to store (the CLI); the MCP tool passes none and only reads.
pub fn run(root: &Path, set: &[String], _record: bool) -> Result<Value> {
    run_inner(root, set)
}

fn run_inner(root: &Path, set: &[String]) -> Result<Value> {
    let root = std::path::absolute(root)?;
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    let root_s = root.to_string_lossy().to_string();
    let answers = parse(set)?;
    #[cfg(feature = "memory")]
    let mut known = stored(&root_s)?;
    #[cfg(not(feature = "memory"))]
    let known: BTreeMap<&'static str, (Vec<i64>, String)> = BTreeMap::new();
    #[cfg(feature = "memory")]
    if !answers.is_empty() {
        let state = crate::state::state_dir()?;
        std::fs::create_dir_all(&state)?;
        let mem_db = crate::status::memory_db(&state)?;
        let scope = crate::hook::project_of(&root_s);
        apply_answers(&mem_db, &root_s, &scope, &answers, &mut known)?;
    }
    #[cfg(not(feature = "memory"))]
    if !answers.is_empty() {
        bail!("--set needs a build with the memory feature");
    }

    let libs = crate::stack::detected(&root)?;
    let names: Vec<String> = libs
        .iter()
        .filter_map(|l| l["name"].as_str().map(String::from))
        .collect();
    let have_manifest = libs.iter().any(|l| l["source"] == "manifest");
    let (docs, docs_ready) = cached(&names);
    let tests = test_command(&root);
    let readme =
        text_of(&root, &["readme", "goal", "product"]).is_some_and(|t| t.trim().len() >= 40);
    let answered = |k: &str| known.contains_key(k);
    let docs_next = match names.first() {
        Some(n) => format!("footnote docs add <docs URL of {n}> --site {n}"),
        None => "footnote stack <path> --library <ecosystem>:<name>, then footnote docs add <docs URL> --site <name>".into(),
    };
    // (name, weight, earned, why it matters, next action)
    let checks: Vec<(&str, u32, u32, &str, String)> = vec![
        (
            "stack",
            15,
            if names.is_empty() { 0 } else { 15 },
            "Knowing the libraries lets Footnote fetch the right docs and lets you pick compatible versions.",
            "footnote stack <path> --library <ecosystem>:<name>".into(),
        ),
        (
            "dependency_file",
            10,
            if have_manifest { 10 } else { 0 },
            "A dependency file makes the project reproducible and gives Footnote exact versions.",
            "footnote stack write <path> --yes".into(),
        ),
        (
            "docs_cached",
            20,
            if names.is_empty() {
                0
            } else {
                (20 * docs / names.len()) as u32
            },
            "Cached docs let the agent answer from the real documentation of your versions, not from memory.",
            docs_next,
        ),
        (
            "readme",
            5,
            if readme { 5 } else { 0 },
            "A README or goal file tells a new reader or agent what the project is.",
            "write a README.md with the goal, how to install and how to run it".into(),
        ),
        (
            "goal",
            20,
            if answered("goal") { 20 } else { 0 },
            "Without a one-sentence goal the work has no way to be judged finished.",
            "footnote frame <path> --set goal=\"...\"".into(),
        ),
        (
            "users",
            10,
            if answered("users") { 10 } else { 0 },
            "Who uses it decides what to build first and what can wait.",
            "footnote frame <path> --set users=\"...\"".into(),
        ),
        (
            "constraints",
            5,
            if answered("constraints") { 5 } else { 0 },
            "Deadlines, platform limits or things it must not do change the design early and are costly later.",
            "footnote frame <path> --set constraints=\"...\"".into(),
        ),
        (
            "tests",
            10,
            if tests.is_some() || answered("tests") {
                10
            } else {
                0
            },
            "A test command is how the agent checks its own work.",
            "footnote frame <path> --set tests=\"<command>\"".into(),
        ),
        (
            "git",
            5,
            if root.join(".git").exists() { 5 } else { 0 },
            "A git repository gives every change a history you can review and undo.",
            "git init".into(),
        ),
    ];
    let score: u32 = checks.iter().map(|c| c.2).sum();
    let band = if score >= READY {
        "ready"
    } else if score >= ALMOST {
        "almost"
    } else {
        "not yet"
    };
    let rows: Vec<Value> = checks
        .iter()
        .map(|(name, weight, earned, why, next)| {
            json!({"name": name, "weight": weight, "earned": earned, "passed": earned == weight, "why": why,
                "next": if earned == weight { Value::Null } else { json!(next) }})
        })
        .collect();
    let questions: Vec<Value> = QUESTIONS
        .iter()
        .filter(|(k, _)| !answered(k) && !(*k == "tests" && tests.is_some()))
        .map(|(k, q)| json!({"key": k, "question": q}))
        .collect();
    let given: BTreeMap<&str, &String> = known.iter().map(|(k, v)| (*k, &v.1)).collect();
    let open = checks
        .iter()
        .filter(|c| c.2 < c.1)
        .max_by_key(|c| c.1 - c.2);
    let mut text =
        format!("Readiness {score}/100: {band} (ready from {READY}, almost from {ALMOST}).");
    for (name, weight, earned, ..) in &checks {
        text += &format!(
            "\n  [{}] {name} {earned}/{weight}",
            if earned == weight { "x" } else { " " }
        );
    }
    if let Some(l) = progress_line(docs_ready, names.len()) {
        text += &format!("\n{l}");
    }
    if !questions.is_empty() {
        text += "\nStill to answer:";
        for q in &questions {
            text += &format!(
                "\n  {}: {}",
                q["key"].as_str().unwrap_or_default(),
                q["question"].as_str().unwrap_or_default()
            );
        }
    }
    if let Some((name, _, _, _, next)) = open {
        text += &format!("\nNext ({name}): {next}");
    }
    Ok(json!({"root": root_s, "score": score, "band": band,
        "thresholds": {"ready": READY, "almost": ALMOST}, "checks": rows, "questions": questions,
        "docs_ready": {"ready": docs_ready, "total": names.len()}, "answers": given, "next": open.map(|c| c.4.clone()), "text": text}))
}

#[cfg(test)]
mod progress_tests {
    #[test]
    fn docs_ready_line() {
        assert_eq!(
            super::progress_line(5, 8).as_deref(),
            Some("docs ready 5/8")
        );
        assert_eq!(super::progress_line(0, 0), None);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn updating_frame_answer_forgets_chunk_id_not_source_id() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let proj = dir.path().join("demo");
        std::fs::create_dir_all(&proj).unwrap();
        let root_s = proj.to_string_lossy().to_string();
        let scope = crate::hook::project_of(&root_s);

        let unrelated_chunk = {
            let mut c = crate::app::open(&mem_db, true).unwrap();
            let u1 = crate::memory::remember(
                &mut c,
                &serde_json::json!([
                    {"text": "First unrelated note.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"},
                    {"text": "Revived note shifts chunks.id past sources.id.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}
                ]),
                &[],
                "cli",
            )
            .unwrap();
            let u2_chunk = u1["stored"][1]["id"].as_i64().unwrap();
            crate::memory::forget(&mut c, u2_chunk).unwrap();
            // Revive u2 so chunks.id advances while sources.id is reused, then save u3.
            crate::memory::remember(
                &mut c,
                &serde_json::json!([
                    {"text": "Revived note shifts chunks.id past sources.id.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}
                ]),
                &[],
                "cli",
            )
            .unwrap();
            let u3 = crate::memory::remember(
                &mut c,
                &serde_json::json!([
                    {"text": "Unrelated memory whose chunk.id matches frame source.id.", "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}
                ]),
                &[],
                "cli",
            )
            .unwrap();
            u3["stored"][0]["id"].as_i64().unwrap()
        };

        let mut known = {
            let c = crate::app::open(&mem_db, false).unwrap();
            super::stored_in(&c, &root_s, &scope).unwrap()
        };
        super::apply_answers(
            &mem_db,
            &root_s,
            &scope,
            &[("goal", "Initial frame goal".to_string())],
            &mut known,
        )
        .unwrap();

        let (frame_ids, first_chunk_id, first_source_id) = {
            let c = crate::app::open(&mem_db, false).unwrap();
            let k = super::stored_in(&c, &root_s, &scope).unwrap();
            let ids = k["goal"].0.clone();
            let (sid, cid): (i64, i64) = c
                .query_row(
                    "SELECT s.id, ch.id FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.text LIKE 'Frame answer goal%' AND s.status='indexed'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            (ids, cid, sid)
        };
        assert_eq!(first_source_id, unrelated_chunk);
        assert_ne!(first_chunk_id, first_source_id);
        assert_eq!(frame_ids, vec![first_chunk_id]);

        // Updating `goal` must forget `first_chunk_id` and leave `unrelated_chunk` indexed.
        let mut known_before_update = {
            let c = crate::app::open(&mem_db, false).unwrap();
            super::stored_in(&c, &root_s, &scope).unwrap()
        };
        super::apply_answers(
            &mem_db,
            &root_s,
            &scope,
            &[("goal", "Updated frame goal".to_string())],
            &mut known_before_update,
        )
        .unwrap();

        let c = crate::app::open(&mem_db, false).unwrap();
        let status_of = |chunk_id: i64| -> String {
            c.query_row(
                "SELECT s.status FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.id=?1",
                [chunk_id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            status_of(unrelated_chunk),
            "indexed",
            "unrelated memory must not be forgotten"
        );
        assert_eq!(
            status_of(first_chunk_id),
            "deleted",
            "old frame answer must be forgotten"
        );
        let after = super::stored_in(&c, &root_s, &scope).unwrap();
        assert_eq!(after["goal"].0.len(), 1);
        assert_eq!(after["goal"].1, "Updated frame goal");
    }

    #[cfg(feature = "memory")]
    #[test]
    fn frame_parse_rejects_unknown_key_and_apply_persists_updates() {
        assert!(super::parse(&["colour=red".to_string()]).is_err());

        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let proj = dir.path().join("app");
        std::fs::create_dir_all(&proj).unwrap();
        let root_s = proj.to_string_lossy().to_string();
        let scope = crate::hook::project_of(&root_s);

        let mut known = std::collections::BTreeMap::new();
        super::apply_answers(
            &mem_db,
            &root_s,
            &scope,
            &[
                ("goal", "track team bookmarks".to_string()),
                ("users", "the support team".to_string()),
            ],
            &mut known,
        )
        .unwrap();
        let c = crate::app::open(&mem_db, false).unwrap();
        let persisted = super::stored_in(&c, &root_s, &scope).unwrap();
        assert_eq!(persisted["goal"].1, "track team bookmarks");
        assert_eq!(persisted["users"].1, "the support team");

        let mut known2 = persisted;
        super::apply_answers(
            &mem_db,
            &root_s,
            &scope,
            &[("goal", "track bookmarks".to_string())],
            &mut known2,
        )
        .unwrap();
        let updated = super::stored_in(&c, &root_s, &scope).unwrap();
        assert_eq!(updated["goal"].1, "track bookmarks");
    }

    #[cfg(feature = "memory")]
    #[test]
    fn stored_in_ignores_personal_and_matches_normalized_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let root_s = "/tmp/demo";
        let scope = "demo";
        let mut c = crate::app::open(&mem_db, true).unwrap();
        let personal_text = format!("{}private goal", super::head(root_s, "goal"));
        crate::memory::remember(
            &mut c,
            &serde_json::json!([{"text": personal_text, "kind": "fact", "scope": "personal", "observed_at": "2026-11-26"}]),
            &[],
            "cli",
        )
        .unwrap();
        assert!(super::stored_in(&c, root_s, "personal").unwrap().is_empty());

        let legacy_text = format!("{}ship v1", super::head(root_s, "goal"));
        let saved = crate::memory::remember(
            &mut c,
            &serde_json::json!([{"text": legacy_text, "kind": "fact", "scope": scope, "observed_at": "2026-11-26"}]),
            &[],
            "cli",
        )
        .unwrap();
        let legacy_chunk = saved["stored"][0]["id"].as_i64().unwrap();
        c.execute(
            "UPDATE memories SET scope=' Demo ' WHERE source_id=(SELECT source_id FROM chunks WHERE id=?1)",
            [legacy_chunk],
        )
        .unwrap();

        let found = super::stored_in(&c, root_s, scope).unwrap();
        assert_eq!(found["goal"].0, vec![legacy_chunk]);
        assert_eq!(found["goal"].1, "ship v1");
    }

    #[cfg(feature = "memory")]
    #[test]
    fn apply_answers_keeps_previous_when_remember_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let root_s = "/tmp/demo";
        let scope = "demo";
        let mut known = std::collections::BTreeMap::new();
        super::apply_answers(
            &mem_db,
            root_s,
            scope,
            &[("goal", "initial goal".to_string())],
            &mut known,
        )
        .unwrap();

        let old_ids = known["goal"].0.clone();
        assert_eq!(old_ids.len(), 1);
        {
            let c = crate::app::open(&mem_db, true).unwrap();
            c.execute_batch(
                "CREATE TRIGGER fail_chunk_insert BEFORE INSERT ON chunks BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )
            .unwrap();
        }

        assert!(
            super::apply_answers(
                &mem_db,
                root_s,
                scope,
                &[("goal", "new goal".to_string())],
                &mut known,
            )
            .is_err()
        );
        let c = crate::app::open(&mem_db, false).unwrap();
        let after = super::stored_in(&c, root_s, scope).unwrap();
        assert_eq!(after["goal"].0, old_ids);
        assert_eq!(after["goal"].1, "initial goal");
    }

    #[cfg(feature = "memory")]
    #[test]
    fn apply_answers_with_same_value_keeps_answer_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let mem_db = dir.path().join("memory.db");
        let root_s = "/tmp/demo";
        let scope = "demo";
        let mut known = std::collections::BTreeMap::new();
        super::apply_answers(
            &mem_db,
            root_s,
            scope,
            &[("goal", "unchanged goal".to_string())],
            &mut known,
        )
        .unwrap();
        let original_id = known["goal"].0[0];

        super::apply_answers(
            &mem_db,
            root_s,
            scope,
            &[("goal", "unchanged goal".to_string())],
            &mut known,
        )
        .unwrap();
        let c = crate::app::open(&mem_db, false).unwrap();
        let after = super::stored_in(&c, root_s, scope).unwrap();
        assert_eq!(after["goal"].0, vec![original_id]);
        assert_eq!(after["goal"].1, "unchanged goal");
    }

    #[test]
    fn parse_counts_utf8_characters_not_bytes() {
        let four_hundred = format!("goal={}", "é".repeat(400));
        assert!(four_hundred.len() > 500);
        let parsed = super::parse(&[four_hundred]).unwrap();
        assert_eq!(parsed[0].0, "goal");
        assert_eq!(parsed[0].1.chars().count(), 400);

        let five_hundred = format!("goal={}", "é".repeat(500));
        assert!(super::parse(&[five_hundred]).is_ok());

        let five_hundred_one = format!("goal={}", "é".repeat(501));
        assert!(super::parse(&[five_hundred_one]).is_err());
    }
}
