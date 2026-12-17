//! `footnote memory-clean --merge` (#694): recall non-regression check run on a fixture database in a temporary state folder (never the
//! real `memory.db`). The model is scripted: the proposal file a dry run would save is written by hand, with lossless text.
use assert_cmd::Command;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }
    fn db(&self) -> PathBuf {
        self.dir.path().join("memory.db")
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", self.dir.path())
            .env(
                "FOOTNOTE_POLICY_FILE",
                self.dir.path().join("no-policy.json"),
            )
            .env("PATH", self.dir.path().join("no-agents"))
            .args(args)
            .timeout(Duration::from_secs(60));
        c
    }
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.cmd(args).assert().success().get_output().stdout).unwrap()
    }
    #[cfg(feature = "memory")]
    fn remember(&self, items: &[Value]) -> Vec<i64> {
        let mut c = footnote_search::store::open(&self.db(), true).unwrap();
        let mut ids = vec![];
        for batch in items.chunks(40) {
            let v = footnote_memory::remember(&mut c, &json!(batch), &[], "cli").unwrap();
            ids.extend(
                v["stored"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["id"].as_i64().unwrap()),
            );
        }
        ids
    }
    #[cfg(not(feature = "memory"))]
    fn remember(&self, items: &[Value]) -> Vec<i64> {
        let mut ids = vec![];
        for batch in items.chunks(40) {
            let mut c = self.cmd(&["--db", self.db().to_str().unwrap(), "remember"]);
            let out = c
                .write_stdin(json!(batch).to_string())
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            let v: Value = serde_json::from_slice(&out).unwrap();
            ids.extend(
                v["stored"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["id"].as_i64().unwrap()),
            );
        }
        ids
    }
    /// The texts an in-process recall of `query` in `project` returns, best first.
    #[cfg(feature = "memory")]
    fn recall(&self, query: &str, project: &str) -> Vec<String> {
        let c = footnote_search::store::open(&self.db(), false).unwrap();
        let v = footnote_memory::recall(&c, query, Some(project), 4, &[], &[]).unwrap();
        v["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    }
    #[cfg(not(feature = "memory"))]
    fn recall(&self, query: &str, project: &str) -> Vec<String> {
        self.recall_cli(query, project)
    }
    /// CLI smoke helper for `memory-recall`.
    fn recall_cli(&self, query: &str, project: &str) -> Vec<String> {
        let v = self.json(&[
            "--db",
            self.db().to_str().unwrap(),
            "memory-recall",
            query,
            "--project",
            project,
            "--limit",
            "4",
        ]);
        v["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    }
    fn sql<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        rusqlite::Connection::open(self.db())
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}

fn mem(text: &str, kind: &str, scope: &str, tags: &[&str], code: &[&str]) -> Value {
    json!({"text": text, "kind": kind, "scope": scope, "observed_at": "2026-11-20", "tags": tags, "code": code})
}

const NOUNS: [&str; 3] = ["timeout", "retries", "cache"];
/// Three words per topic, none sharing its first six letters with another topic's (the cleaner compares six-letter stems).
const WORDS: [&str; 4] = [
    "quokka lattice harbor",
    "marmot prism glacier",
    "walrus turbine canyon",
    "ocelot vertex meadow",
];

/// One topic of the fixture: three near-duplicates of `alpha`, each stating one fact the others do not.
fn topic(t: usize) -> [Value; 3] {
    let words = WORDS[t];
    std::array::from_fn(|c| {
        mem(
            &format!("{words}: {} is val{t}x{c}", NOUNS[c]),
            "fact",
            "alpha",
            &[["net", "ops", "rust"][c]],
            &[["src/a.rs", "src/b.rs", "Net::new"][c]],
        )
    })
}

/// 4 topics (12 near-duplicates) among 70 unrelated `alpha` memories, 8 in `beta` that reuse the topics' words, 4 `global`.
fn fixture(env: &Env) -> (Vec<Vec<i64>>, usize) {
    let mut items: Vec<Value> = (0..4).flat_map(topic).collect();
    for i in 0..70 {
        items.push(mem(
            &format!("w{i:05} v{i:05} u{i:05}: budget is s{i:05}"),
            "fact",
            "alpha",
            &[],
            &[],
        ));
    }
    for (t, words) in WORDS.iter().enumerate() {
        for c in 0..2 {
            items.push(mem(
                &format!("{words}: elsewhere is beta-val{t}x{c}"),
                "fact",
                "beta",
                &[],
                &[],
            ));
        }
    }
    for (i, words) in WORDS.iter().enumerate() {
        items.push(mem(
            &format!("global habit {i} about {words}"),
            "preference",
            "global",
            &[],
            &[],
        ));
    }
    let count = items.len();
    let ids = env.remember(&items);
    assert_eq!(ids.len(), count);
    (ids[..12].chunks(3).map(<[i64]>::to_vec).collect(), count)
}

/// The queries of the check: one per fact of a near-duplicate, and one per 5th single; each with the string that answers it.
fn queries() -> Vec<(String, String, bool)> {
    let mut q = vec![];
    for (t, words) in WORDS.iter().enumerate() {
        for (c, noun) in NOUNS.iter().enumerate() {
            q.push((
                format!("{} {noun}", words.split(' ').next().unwrap()),
                format!("val{t}x{c}"),
                true,
            ));
        }
    }
    for i in (0..70).step_by(5) {
        q.push((format!("w{i:05} budget"), format!("s{i:05}"), false));
    }
    q
}

/// any@4 over `queries`: the share whose answer string is in a recalled text; for the merged ones and for all.
fn any_at_4(env: &Env) -> (f64, f64) {
    let (mut hit_merged, mut n_merged, mut hit, mut n) = (0u32, 0u32, 0u32, 0u32);
    for (query, answer, merged) in queries() {
        let found = env
            .recall(&query, "alpha")
            .iter()
            .any(|t| t.contains(&answer));
        n += 1;
        hit += u32::from(found);
        if merged {
            n_merged += 1;
            hit_merged += u32::from(found);
        }
    }
    (
        f64::from(hit_merged) / f64::from(n_merged),
        f64::from(hit) / f64::from(n),
    )
}

fn write_proposal(state: &Path, groups: &[(Vec<i64>, String)]) {
    let list: Vec<Value> = groups
        .iter()
        .map(|(ids, text)| json!({"ids": ids, "text": text, "reason": "scripted"}))
        .collect();
    std::fs::write(
        state.join("memory-clean-merge.json"),
        json!({"groups": list}).to_string(),
    )
    .unwrap();
}

/// A lossless replacement: the sources' sentences, the shared words once.
fn lossless(t: usize) -> String {
    format!(
        "{}: {}",
        WORDS[t],
        (0..3)
            .map(|c| format!("{} is val{t}x{c}", NOUNS[c]))
            .collect::<Vec<_>>()
            .join("; ")
    )
}

#[test]
fn merging_near_duplicates_keeps_recall_changes_nothing_else_and_restore_undoes_it() {
    let env = Env::new();
    let (topics, total) = fixture(&env);
    let live = || env.sql::<i64>("SELECT count(*) FROM sources WHERE status='indexed'");
    assert_eq!(live(), total as i64);
    let (merged_before, all_before) = any_at_4(&env);
    assert_eq!(
        (merged_before, all_before),
        (1.0, 1.0),
        "every fact is findable before"
    );
    // CLI `memory-recall` smoke check before merge.
    assert!(
        env.recall_cli("quokka timeout", "alpha")
            .iter()
            .any(|t| t.contains("val0x0"))
    );
    const OUTSIDE: &str = "SELECT group_concat(x) FROM (SELECT s.id||':'||s.status||':'||s.revision AS x FROM sources s JOIN memories m ON m.source_id=s.id
         WHERE m.scope IN ('beta','global') ORDER BY s.id)";
    let outside: String = env.sql(OUTSIDE);
    let live_set: String = env.sql(
        "SELECT group_concat(id) FROM (SELECT id FROM sources WHERE status='indexed' ORDER BY id)",
    );

    // Dry run with an agent that has no tool-free mode: the candidate clusters are found, no model is asked, nothing changes.
    let dry = env.json(&["memory-clean", "--merge", "--dry-run", "--agent", "codex"]);
    assert_eq!(
        dry["merge"]["clusters"],
        4 + 4,
        "four alpha topics and four beta pairs"
    );
    assert_eq!(dry["merge"]["proposed"], json!([]));
    assert_eq!(live(), total as i64);

    // Approve the four alpha topics (12 sources, under the 15% cap of 94 live memories).
    let groups: Vec<(Vec<i64>, String)> = topics
        .iter()
        .enumerate()
        .map(|(t, ids)| (ids.clone(), lossless(t)))
        .collect();
    write_proposal(env.dir.path(), &groups);
    let applied = env.json(&["memory-clean", "--merge", "--approve", "1,2,3,4"]);
    assert_eq!(applied["over_cap"], false);
    assert_eq!(applied["merged"].as_array().unwrap().len(), 4);
    assert_eq!(live(), total as i64 - 12 + 4);

    // Rule 1: recall does not drop.
    let (merged_after, all_after) = any_at_4(&env);
    assert!(
        merged_after >= merged_before && all_after >= all_before,
        "{merged_after} {all_after}"
    );
    assert_eq!((merged_after, all_after), (1.0, 1.0));
    // CLI `memory-recall` smoke check after merge.
    assert!(
        env.recall_cli("quokka timeout", "alpha")
            .iter()
            .any(|t| t.contains("val0x0"))
    );
    // Rule 2: nothing outside the groups changed.
    assert_eq!(env.sql::<String>(OUTSIDE), outside);
    // Rule 3: each merged memory carries the union of its sources' tags and anchors.
    let merged_id = applied["merged"][0]["merged"].as_i64().unwrap();
    let tags: String = env.sql(&format!(
        "SELECT group_concat(tag) FROM (SELECT t.tag FROM memory_tags t JOIN chunks c ON c.source_id=t.source_id WHERE c.id={merged_id} ORDER BY 1)"
    ));
    let anchors: String = env.sql(&format!(
        "SELECT group_concat(anchor) FROM (SELECT t.anchor FROM memory_anchors t JOIN chunks c ON c.source_id=t.source_id WHERE c.id={merged_id} ORDER BY 1)"
    ));
    assert_eq!(
        (tags.as_str(), anchors.as_str()),
        ("net,ops,rust", "Net::new,src/a.rs,src/b.rs")
    );

    // Rule 4: `memory-restore` of any source undoes the merge; the live set and recall are what they were.
    for topic in &topics {
        env.json(&["memory-restore", &topic[1].to_string()]);
    }
    assert_eq!(live(), total as i64);
    assert_eq!(env.sql::<String>("SELECT group_concat(id) FROM (SELECT id FROM sources WHERE status='indexed' ORDER BY id)"), live_set);
    assert_eq!(any_at_4(&env), (merged_before, all_before));
}

#[test]
fn a_merge_run_over_the_15_percent_cap_changes_nothing() {
    let env = Env::new();
    // 10 live memories: the cap is 1, a group of two is over it.
    let mut items: Vec<Value> = topic(0).into_iter().take(2).collect();
    for i in 0..8 {
        items.push(mem(
            &format!("filler{i} words{i}"),
            "fact",
            "alpha",
            &[],
            &[],
        ));
    }
    let ids = env.remember(&items);
    // Approving before any merge proposal exists fails cleanly (flag conflicts are in src/cli.rs).
    let missing = env
        .cmd(&["memory-clean", "--merge", "--approve", "all"])
        .assert()
        .failure();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&missing.get_output().stdout),
        String::from_utf8_lossy(&missing.get_output().stderr)
    );
    assert!(said.contains("no saved merge proposal"), "{said}");

    write_proposal(env.dir.path(), &[(ids[..2].to_vec(), lossless(0))]);
    let report = env.json(&["memory-clean", "--merge", "--approve", "all"]);
    assert_eq!(report["over_cap"], true);
    assert_eq!(report["would_merge"].as_array().unwrap().len(), 1);
    assert_eq!(
        env.sql::<i64>("SELECT count(*) FROM sources WHERE status='indexed'"),
        10
    );
    assert!(
        env.dir.path().join("memory-clean-merge.json").exists(),
        "the proposal stays for a smaller approval"
    );
}
