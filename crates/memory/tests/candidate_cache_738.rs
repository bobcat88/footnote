//! Parity, isolation, invalidation, and 50k paired benchmark tests for GitLab issue #738
//! (`perf(memory): reuse generation-keyed scope and tag candidates`).

#![allow(clippy::expect_used)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use footnote_memory::{
    CandidatePool, candidate_pool, candidate_pool_uncached, clear_candidate_cache, forget, recall,
    remember, rescope_ids, retag,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const DEV_IDS: [&str; 46] = [
    "q-001", "q-004", "q-005", "q-012", "q-015", "q-021", "q-022", "q-029", "q-030", "q-032",
    "q-034", "q-040", "q-041", "q-047", "q-048", "q-050", "q-053", "q-057", "q-058", "q-060",
    "q-062", "q-072", "q-073", "q-078", "q-081", "q-083", "q-084", "q-090", "q-098", "q-099",
    "q-100", "q-102", "q-105", "q-106", "q-111", "q-112", "q-120", "q-121", "q-122", "q-124",
    "q-126", "q-128", "q-131", "q-142", "q-143", "q-148",
];

fn assert_pool_eq(actual: &CandidatePool, expected: &CandidatePool, label: &str) {
    assert_eq!(actual.ids, expected.ids, "{label}: ids mismatch");
    assert_eq!(actual.newest, expected.newest, "{label}: newest mismatch");
    assert_eq!(
        actual.memories, expected.memories,
        "{label}: memories count mismatch"
    );
}

fn tag_vec(tags: &[&str]) -> Vec<String> {
    tags.iter().map(|s| (*s).to_owned()).collect()
}

fn save_one(
    c: &mut Connection,
    scope: &str,
    kind: &str,
    observed: &str,
    text: &str,
    tags: &[&str],
) -> i64 {
    let mut item = json!({
        "kind": kind,
        "scope": scope,
        "observed_at": observed,
        "text": text,
    });
    if !tags.is_empty() {
        item["tags"] = json!(tags);
    }
    let out = remember(c, &json!([item]), &[], "cli").expect("remember");
    out["stored"][0]["id"].as_i64().expect("stored chunk id")
}

#[test]
fn candidate_pool_exact_parity_across_scopes_tags_and_chunks() {
    let _cache = crate::cache_lock();
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("parity.db");
    let mut c = footnote_search::store::open(&db_path, true).expect("open rw");

    let scopes: [Option<&str>; 6] = [
        None,
        Some("global"),
        Some("user"),
        Some(" Alpha "),
        Some("alpha"),
        Some("beta"),
    ];
    let tag_sets: [&[&str]; 5] = [
        &[],
        &["rust"],
        &["sql", "rust"],
        &["rust", "sql", "rust"],
        &["nonexistent"],
    ];

    // Empty DB parity before any writes.
    for scope in scopes {
        for tags in tag_sets {
            let tv = tag_vec(tags);
            let uncached = candidate_pool_uncached(&c, scope, &tv).expect("uncached empty");
            let cached = candidate_pool(&c, scope, &tv).expect("cached empty");
            assert_pool_eq(&cached, &uncached, &format!("empty {scope:?} {tags:?}"));
        }
    }

    // Seed diverse records.
    let _g = save_one(
        &mut c,
        "global",
        "fact",
        "2026-10-01",
        "global rust fact",
        &["rust"],
    );
    let _u = save_one(
        &mut c,
        "global",
        "fact",
        "2026-10-02",
        "legacy user sql fact",
        &["sql"],
    );
    c.execute(
        "UPDATE memories SET scope='user' WHERE source_id=(SELECT source_id FROM chunks WHERE text='legacy user sql fact')",
        [],
    )
    .expect("legacy user scope");
    let alpha_id = save_one(
        &mut c,
        "alpha",
        "fact",
        "2026-10-03",
        "alpha tagged rust and sql",
        &["rust", "sql"],
    );
    let _alpha_untagged = save_one(
        &mut c,
        "alpha",
        "fact",
        "2026-10-04",
        "alpha untagged fact",
        &[],
    );
    let _alpha_locked = save_one(
        &mut c,
        "alpha",
        "fact",
        "2026-10-05",
        "alpha meta-tagged locked fact",
        &["locked"],
    );
    let _beta = save_one(
        &mut c,
        "beta",
        "fix",
        "2026-10-06",
        "beta fix sql",
        &["sql"],
    );
    let _personal = save_one(
        &mut c,
        "personal",
        "fact",
        "2026-12-31",
        "top secret personal fact",
        &["rust", "sql"],
    );

    // Add a second chunk to `alpha_id`'s source to verify multi-chunk counting.
    let alpha_src: i64 = c
        .query_row(
            "SELECT source_id FROM chunks WHERE id=?1",
            [alpha_id],
            |r| r.get(0),
        )
        .expect("alpha src");
    c.execute(
        "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,'extra',NULL,2,'alpha second chunk','')",
        [alpha_src],
    )
    .expect("second chunk");

    // Add a chunkless memory to verify distinct memory count and `newest`.
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory:alpha','memory:chunkless-738','abc',1,'indexed','memory-v1')",
        [],
    )
    .expect("chunkless source");
    let chunkless_src = c.last_insert_rowid();
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at,session,supersedes) VALUES(?1,'fact','alpha','2026-11-20',NULL,NULL)",
        [chunkless_src],
    )
    .expect("chunkless memory");

    for pass in ["cold", "warm"] {
        for scope in scopes {
            for tags in tag_sets {
                let tv = tag_vec(tags);
                let uncached = candidate_pool_uncached(&c, scope, &tv).expect("uncached");
                let cached = candidate_pool(&c, scope, &tv).expect("cached");
                assert_pool_eq(&cached, &uncached, &format!("{pass} {scope:?} {tags:?}"));
            }
        }
    }

    // Tag permutation must hit the same normalized entry and produce identical results.
    let a = candidate_pool(&c, Some(" Alpha "), &tag_vec(&["sql", "rust"])).expect("perm a");
    let b = candidate_pool(&c, Some("alpha"), &tag_vec(&["rust", "sql", "rust"])).expect("perm b");
    assert_pool_eq(&a, &b, "normalized scope + tag permutation");
    assert!(a.ids.contains(&alpha_id));
}

#[test]
fn candidate_pool_strict_privacy_and_scope_isolation() {
    let _cache = crate::cache_lock();
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("privacy.db");
    let mut c = footnote_search::store::open(&db_path, true).expect("open rw");

    let alpha_id = save_one(&mut c, "alpha", "fact", "2026-10-01", "alpha secret", &[]);
    let beta_id = save_one(&mut c, "beta", "fact", "2026-10-02", "beta secret", &[]);
    let personal_id = save_one(
        &mut c,
        "personal",
        "fact",
        "2026-12-30",
        "personal private note",
        &[],
    );

    let alpha_pool = candidate_pool(&c, Some("alpha"), &[]).expect("alpha pool");
    let beta_pool = candidate_pool(&c, Some("beta"), &[]).expect("beta pool");
    let global_pool = candidate_pool(&c, Some("global"), &[]).expect("global pool");
    let any_pool = candidate_pool(&c, None, &[]).expect("any pool");

    assert!(alpha_pool.ids.contains(&alpha_id));
    assert!(!alpha_pool.ids.contains(&beta_id));
    assert!(!alpha_pool.ids.contains(&personal_id));

    assert!(beta_pool.ids.contains(&beta_id));
    assert!(!beta_pool.ids.contains(&alpha_id));
    assert!(!beta_pool.ids.contains(&personal_id));

    assert!(!global_pool.ids.contains(&alpha_id));
    assert!(!global_pool.ids.contains(&beta_id));
    assert!(!global_pool.ids.contains(&personal_id));

    assert!(!any_pool.ids.contains(&personal_id));
    assert_ne!(any_pool.newest.as_deref(), Some("2026-12-30"));
}

#[test]
fn candidate_pool_cross_process_invalidation_child() {
    let Ok(op) = std::env::var("FOOTNOTE_738_CHILD_OP") else {
        return;
    };
    let db_path = std::env::var("FOOTNOTE_738_DB_PATH").expect("FOOTNOTE_738_DB_PATH");
    let mut c = footnote_search::store::open(Path::new(&db_path), true).expect("child open rw");
    match op.as_str() {
        "remember" => {
            save_one(
                &mut c,
                "alpha",
                "fact",
                "2026-11-01",
                "child remembered alpha rust fact",
                &["rust"],
            );
        }
        "retag" => {
            let id: i64 = std::env::var("FOOTNOTE_738_TARGET_ID")
                .expect("target id")
                .parse()
                .expect("parse id");
            retag(&mut c, id, &tag_vec(&["sql"]), &tag_vec(&["rust"]), false).expect("retag");
        }
        "rescope" => {
            let id: i64 = std::env::var("FOOTNOTE_738_TARGET_ID")
                .expect("target id")
                .parse()
                .expect("parse id");
            rescope_ids(&mut c, &[id], "beta").expect("rescope_ids");
        }
        "forget" => {
            let id: i64 = std::env::var("FOOTNOTE_738_TARGET_ID")
                .expect("target id")
                .parse()
                .expect("parse id");
            forget(&mut c, id).expect("forget");
        }
        other => panic!("unknown FOOTNOTE_738_CHILD_OP: {other}"),
    }
}

fn spawn_child_op(db_path: &Path, op: &str, target_id: Option<i64>) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "candidate_cache_738::candidate_pool_cross_process_invalidation_child",
        "--nocapture",
    ])
    .env("FOOTNOTE_738_CHILD_OP", op)
    .env("FOOTNOTE_738_DB_PATH", db_path);
    if let Some(id) = target_id {
        cmd.env("FOOTNOTE_738_TARGET_ID", id.to_string());
    }
    let out = cmd.output().expect("spawn child");
    assert!(
        out.status.success(),
        "child op {op} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn candidate_pool_cross_connection_and_cross_process_invalidation() {
    let _cache = crate::cache_lock();
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("xproc.db");
    let mut rw = footnote_search::store::open(&db_path, true).expect("open rw");
    let seed_id = save_one(
        &mut rw,
        "alpha",
        "fact",
        "2026-10-01",
        "parent seeded alpha",
        &["rust"],
    );
    drop(rw);

    // Keep one read-only connection open across all child OS process writes.
    let ro = footnote_search::store::open(&db_path, false).expect("open ro");
    let rust = tag_vec(&["rust"]);
    let sql = tag_vec(&["sql"]);

    let p0 = candidate_pool(&ro, Some("alpha"), &rust).expect("warm alpha rust");
    assert_eq!(p0.ids, HashSet::from([seed_id]));

    // 1. Child remember.
    spawn_child_op(&db_path, "remember", None);
    let p1 = candidate_pool(&ro, Some("alpha"), &rust).expect("after remember");
    let p1_ref = candidate_pool_uncached(&ro, Some("alpha"), &rust).expect("ref remember");
    assert_pool_eq(&p1, &p1_ref, "after child remember");
    assert_eq!(p1.memories, 2);

    // 2. Child retag seed_id: rust -> sql.
    spawn_child_op(&db_path, "retag", Some(seed_id));
    let p2_rust = candidate_pool(&ro, Some("alpha"), &rust).expect("after retag rust");
    let p2_sql = candidate_pool(&ro, Some("alpha"), &sql).expect("after retag sql");
    assert_pool_eq(
        &p2_rust,
        &candidate_pool_uncached(&ro, Some("alpha"), &rust).expect("ref retag rust"),
        "after child retag rust",
    );
    assert_pool_eq(
        &p2_sql,
        &candidate_pool_uncached(&ro, Some("alpha"), &sql).expect("ref retag sql"),
        "after child retag sql",
    );
    assert!(!p2_rust.ids.contains(&seed_id));
    assert!(p2_sql.ids.contains(&seed_id));

    // 3. Child rescope seed_id: alpha -> beta.
    spawn_child_op(&db_path, "rescope", Some(seed_id));
    let p3_alpha = candidate_pool(&ro, Some("alpha"), &[]).expect("after rescope alpha");
    let p3_beta = candidate_pool(&ro, Some("beta"), &[]).expect("after rescope beta");
    assert_pool_eq(
        &p3_alpha,
        &candidate_pool_uncached(&ro, Some("alpha"), &[]).expect("ref rescope alpha"),
        "after child rescope alpha",
    );
    assert_pool_eq(
        &p3_beta,
        &candidate_pool_uncached(&ro, Some("beta"), &[]).expect("ref rescope beta"),
        "after child rescope beta",
    );
    assert!(!p3_alpha.ids.contains(&seed_id));
    assert!(p3_beta.ids.contains(&seed_id));

    // 4. Child forget seed_id.
    spawn_child_op(&db_path, "forget", Some(seed_id));
    let p4_beta = candidate_pool(&ro, Some("beta"), &[]).expect("after forget beta");
    assert_pool_eq(
        &p4_beta,
        &candidate_pool_uncached(&ro, Some("beta"), &[]).expect("ref forget beta"),
        "after child forget beta",
    );
    assert!(!p4_beta.ids.contains(&seed_id));
}

#[test]
fn candidate_pool_same_path_replacement_and_tx_isolation() {
    let _cache = crate::cache_lock();
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("replace.db");

    // Part A: uncommitted transaction isolation.
    {
        let mut rw = footnote_search::store::open(&db_path, true).expect("open rw");
        let base_id = save_one(&mut rw, "alpha", "fact", "2026-10-01", "base fact", &[]);
        let ro = footnote_search::store::open(&db_path, false).expect("open ro");
        let warm = candidate_pool(&ro, Some("alpha"), &[]).expect("warm base");
        assert_eq!(warm.ids, HashSet::from([base_id]));

        rw.execute_batch("BEGIN IMMEDIATE").expect("begin");
        let src_id: i64 = {
            rw.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory:alpha','memory:uncommitted-738','u',1,'indexed','memory-v1')",
                [],
            )
            .expect("ins src");
            rw.last_insert_rowid()
        };
        rw.execute(
            "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,'h',NULL,1,'uncommitted text','')",
            [src_id],
        )
        .expect("ins chk");
        rw.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at,session,supersedes) VALUES(?1,'fact','alpha','2026-12-20',NULL,NULL)",
            [src_id],
        )
        .expect("ins mem");

        // Writer inside uncommitted tx sees 2 memories without poisoning cache.
        let tx_pool = candidate_pool(&rw, Some("alpha"), &[]).expect("tx pool");
        assert_eq!(tx_pool.memories, 2);

        // Separate reader still sees 1 memory.
        let ro_during = candidate_pool(&ro, Some("alpha"), &[]).expect("ro during tx");
        assert_eq!(ro_during.memories, 1);

        rw.execute_batch("ROLLBACK").expect("rollback");

        let after_rb = candidate_pool(&ro, Some("alpha"), &[]).expect("after rollback");
        assert_pool_eq(
            &after_rb,
            &candidate_pool_uncached(&ro, Some("alpha"), &[]).expect("ref after rb"),
            "after rollback",
        );
        assert_eq!(after_rb.memories, 1);
    }

    // Part B: delete and recreate DB at the exact same path with the exact same write count.
    for suffix in ["", "-wal", "-shm"] {
        let p = format!("{}{suffix}", db_path.display());
        let _ = fs::remove_file(p);
    }
    {
        let mut rw2 = footnote_search::store::open(&db_path, true).expect("recreate rw");
        let new_id = save_one(
            &mut rw2,
            "alpha",
            "fact",
            "2026-12-25",
            "replacement db fact",
            &[],
        );
        let ro2 = footnote_search::store::open(&db_path, false).expect("reopen ro");
        let got = candidate_pool(&ro2, Some("alpha"), &[]).expect("after replace");
        let expected = candidate_pool_uncached(&ro2, Some("alpha"), &[]).expect("ref replace");
        assert_pool_eq(&got, &expected, "same-path replacement");
        assert_eq!(got.ids, HashSet::from([new_id]));
        assert_eq!(got.newest.as_deref(), Some("2026-12-25"));
    }
}

#[test]
fn candidate_pool_legacy_and_partial_schema_fail_closed() {
    let _cache = crate::cache_lock();
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy.db");
    let mut c = footnote_search::store::open(&db_path, true).expect("open rw");
    let _id = save_one(&mut c, "alpha", "fact", "2026-10-01", "initial legacy", &[]);

    // Drop generation table and triggers to simulate a legacy DB created before #738.
    c.execute_batch(
        "DROP TRIGGER IF EXISTS trg_cand_gen_mem_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_mem_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_mem_del;
         DROP TRIGGER IF EXISTS trg_cand_gen_src_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_src_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_src_del;
         DROP TRIGGER IF EXISTS trg_cand_gen_chk_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_chk_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_chk_del;
         DROP TRIGGER IF EXISTS trg_cand_gen_tag_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_tag_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_tag_del;
         DROP TABLE memory_candidate_generation;",
    )
    .expect("drop gen table and triggers");
    let p1 = candidate_pool(&c, Some("alpha"), &[]).expect("legacy pool");
    assert_eq!(p1.memories, 1);

    // Mutate directly without triggers; fail-closed bypass must reflect it immediately.
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory:alpha','memory:legacy-direct','x',1,'indexed','memory-v1')",
        [],
    )
    .expect("ins src");
    let s = c.last_insert_rowid();
    c.execute(
        "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,'h',NULL,1,'legacy direct','')",
        [s],
    )
    .expect("ins chk");
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at,session,supersedes) VALUES(?1,'fact','alpha','2026-11-11',NULL,NULL)",
        [s],
    )
    .expect("ins mem");

    let p2 = candidate_pool(&c, Some("alpha"), &[]).expect("legacy after direct write");
    assert_pool_eq(
        &p2,
        &candidate_pool_uncached(&c, Some("alpha"), &[]).expect("ref legacy"),
        "legacy direct write",
    );
    assert_eq!(p2.memories, 2);

    // Trigger repair via remember(), then drop one trigger to simulate partial schema.
    save_one(
        &mut c,
        "alpha",
        "fact",
        "2026-11-12",
        "repair triggers",
        &[],
    );
    c.execute_batch("DROP TRIGGER trg_cand_gen_mem_ins")
        .expect("drop one trigger");
    c.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory:alpha','memory:partial-direct','y',1,'indexed','memory-v1')",
        [],
    )
    .expect("ins partial src");
    let s2 = c.last_insert_rowid();
    c.execute(
        "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,'h',NULL,1,'partial direct','')",
        [s2],
    )
    .expect("ins partial chk");
    c.execute(
        "INSERT INTO memories(source_id,kind,scope,observed_at,session,supersedes) VALUES(?1,'fact','alpha','2026-11-13',NULL,NULL)",
        [s2],
    )
    .expect("ins partial mem");
    let p3 = candidate_pool(&c, Some("alpha"), &[]).expect("partial schema");
    assert_pool_eq(
        &p3,
        &candidate_pool_uncached(&c, Some("alpha"), &[]).expect("ref partial"),
        "partial schema direct write",
    );
    assert_eq!(p3.memories, 4);
}

// ---------- Paired 50k benchmark (#738) ----------

struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        &slice[(self.next_u64() as usize) % slice.len()]
    }
}

struct EvalQuery {
    id: String,
    project: String,
    query: String,
    expect_abstain: bool,
    relevant: HashMap<String, i64>,
}

struct Dataset {
    memories: Vec<Value>,
    queries: Vec<EvalQuery>,
    mem_scope: HashMap<String, String>,
    superseded_ids: HashSet<String>,
}

fn normalize_scope_label(s: &str) -> String {
    footnote_memory::normalize_scope(s)
}

fn load_dataset() -> Result<Dataset> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ds_path = manifest_dir
        .join("..")
        .join("..")
        .join("bench")
        .join("datasets")
        .join("fr_en_memory_eval_v1.json");
    let raw = fs::read_to_string(&ds_path).context("read fr_en_memory_eval_v1.json")?;
    let val: Value = serde_json::from_str(&raw).context("parse dataset json")?;
    let memories = val["memories"]
        .as_array()
        .context("memories array")?
        .clone();
    let mut mem_scope = HashMap::new();
    let mut superseded_ids = HashSet::new();
    for m in &memories {
        let id = m["id"].as_str().context("mem id")?.to_owned();
        let scope = normalize_scope_label(m["scope"].as_str().unwrap_or("global"));
        mem_scope.insert(id, scope);
        if let Some(old) = m["supersedes_id"].as_str() {
            superseded_ids.insert(old.to_owned());
        }
    }
    let mut queries = Vec::new();
    for q in val["queries"].as_array().context("queries array")? {
        let mut relevant = HashMap::new();
        if let Some(obj) = q["relevant"].as_object() {
            for (k, v) in obj {
                relevant.insert(k.clone(), v.as_i64().unwrap_or(1));
            }
        }
        queries.push(EvalQuery {
            id: q["id"].as_str().context("q id")?.to_owned(),
            project: q["project"].as_str().unwrap_or("global").to_owned(),
            query: q["query"].as_str().context("q text")?.to_owned(),
            expect_abstain: q["expect_abstain"].as_bool().unwrap_or(false),
            relevant,
        });
    }
    Ok(Dataset {
        memories,
        queries,
        mem_scope,
        superseded_ids,
    })
}

fn percentile_ms(samples: &mut [f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((samples.len() as f64 - 1.0) * p)
        .round()
        .clamp(0.0, (samples.len() - 1) as f64) as usize;
    samples[idx]
}

fn seed_50k(
    ds: &Dataset,
    db_path: &Path,
    encrypted: bool,
) -> Result<(HashMap<i64, String>, HashMap<i64, String>)> {
    const TARGET_N: usize = 50_000;
    const PRNG_SEED: u64 = 0xF007_0736_2026_1220;
    const BG_SCOPES: [&str; 6] = [
        "cobalt", "harbor", "orchid", "solstice", "footnote", "global",
    ];
    const BG_KINDS: [&str; 4] = ["fact", "fix", "preference", "session"];
    const BG_TAGS: [&str; 12] = [
        "scheduler",
        "pagination",
        "telemetry",
        "invoice",
        "archival",
        "calendar",
        "locale",
        "inventory",
        "reporting",
        "onboarding",
        "digest",
        "formatting",
    ];
    const BG_TEMPLATES_EN: [&str; 6] = [
        "The {topic} service keeps a rolling {unit} window of {num} entries for {scope} dashboards.",
        "During weekly maintenance, {scope} rotates {topic} summaries after {num} calendar days.",
        "Export jobs for {scope} format {topic} timestamps using ISO week numbering ({unit} #{num}).",
        "Operator checklist notes that {topic} alerts settle within {num} {unit} cycles on {scope}.",
        "Billing preview caches {topic} totals per department bucket {num} inside {scope}.",
        "Verification run confirmed {topic} pagination stays deterministic at page size {num} for {scope}.",
    ];
    const BG_TEMPLATES_FR: [&str; 6] = [
        "Le module {topic} conserve une fenetre glissante de {num} entrees {unit} pour {scope}.",
        "Pendant la maintenance hebdomadaire, {scope} archive les resumes {topic} apres {num} jours.",
        "Les exports de {scope} horodatent les journaux {topic} en lot {unit} numero {num}.",
        "La note operateur confirme que la ventilation {topic} converge en {num} cycles {unit} sur {scope}.",
        "Le tableau inventaire de {scope} regroupe les totaux {topic} par compartiment {num}.",
        "La verification valide une pagination {topic} stable par tranche de {num} elements dans {scope}.",
    ];
    const BG_TOPICS: [&str; 10] = [
        "calendar",
        "invoice",
        "histogram",
        "inventory",
        "schedule",
        "digest",
        "archival",
        "bulletin",
        "parcel",
        "ledger",
    ];
    const BG_UNITS: [&str; 6] = ["minute", "hour", "batch", "window", "slice", "segment"];

    #[cfg(feature = "encryption")]
    let mut conn = if encrypted {
        footnote_search::store::open_encrypted(db_path, true, &[0x42; 32])?
    } else {
        footnote_search::store::open(db_path, true)?
    };
    #[cfg(not(feature = "encryption"))]
    let mut conn = {
        ensure!(!encrypted, "encryption feature not enabled");
        footnote_search::store::open(db_path, true)?
    };

    let mut mem_to_chunk = HashMap::new();
    let mut chunk_to_mem = HashMap::new();
    let mut chunk_to_scope = HashMap::new();
    for superseding in [false, true] {
        let batch: Vec<&Value> = ds
            .memories
            .iter()
            .filter(|m| m["supersedes_id"].is_string() == superseding)
            .collect();
        for chunk in batch.chunks(50) {
            let mut payload = Vec::with_capacity(chunk.len());
            for m in chunk {
                let mut obj = json!({
                    "text": m["text"],
                    "kind": m["kind"],
                    "scope": m["scope"],
                    "observed_at": m["observed_at"],
                });
                for key in ["tags", "code"] {
                    if m[key].as_array().is_some_and(|a| !a.is_empty()) {
                        obj[key] = m[key].clone();
                    }
                }
                if m["session"].is_string() {
                    obj["session"] = m["session"].clone();
                }
                if let Some(old) = m["supersedes_id"].as_str() {
                    obj["supersedes"] = json!(mem_to_chunk[old]);
                }
                payload.push(obj);
            }
            let report = remember(&mut conn, &Value::Array(payload), &[], "cli")?;
            let stored = report["stored"].as_array().context("stored")?;
            for (m, s) in chunk.iter().zip(stored) {
                let mid = m["id"].as_str().context("mid")?.to_owned();
                let scope = normalize_scope_label(m["scope"].as_str().unwrap_or("global"));
                let cid = s["id"].as_i64().context("cid")?;
                mem_to_chunk.insert(mid.clone(), cid);
                chunk_to_mem.insert(cid, mid);
                chunk_to_scope.insert(cid, scope);
            }
        }
    }

    let bg_count = TARGET_N - ds.memories.len();
    let mut rng = Rng::new(PRNG_SEED ^ (TARGET_N as u64));
    let base_saved_at: i64 = 1_760_000_000;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut ins_src = tx.prepare_cached(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) \
             VALUES(?1,?2,?3,1,'indexed','memory-v1')",
        )?;
        let mut ins_chunk = tx.prepare_cached(
            "INSERT INTO chunks(source_id,heading,page,line,text,title) \
             VALUES(?1,?2,NULL,1,?3,'')",
        )?;
        let mut ins_mem = tx.prepare_cached(
            "INSERT INTO memories(source_id,kind,scope,observed_at,session,supersedes) \
             VALUES(?1,?2,?3,?4,?5,NULL)",
        )?;
        let mut ins_tag =
            tx.prepare_cached("INSERT INTO memory_tags(source_id,tag) VALUES(?1,?2)")?;
        let mut ins_origin =
            tx.prepare_cached("INSERT INTO memory_origin(source_id,origin) VALUES(?1,'bench')")?;
        let mut ins_saved =
            tx.prepare_cached("INSERT INTO memory_saved_at(source_id,saved_at) VALUES(?1,?2)")?;
        for i in 0..bg_count {
            let scope = *rng.pick(&BG_SCOPES);
            let kind = *rng.pick(&BG_KINDS);
            let topic = *rng.pick(&BG_TOPICS);
            let unit = *rng.pick(&BG_UNITS);
            let tag1 = *rng.pick(&BG_TAGS);
            let tag2 = *rng.pick(&BG_TAGS);
            let num = 10 + (rng.next_u64() % 890);
            let day = 1 + (i % 28);
            let month = 1 + ((i / 28) % 12);
            let observed = format!("2026-{month:02}-{day:02}");
            let session = format!("bg-sess-{:04}", i % 512);
            let template = if i % 2 == 0 {
                *rng.pick(&BG_TEMPLATES_EN)
            } else {
                *rng.pick(&BG_TEMPLATES_FR)
            };
            let body = template
                .replace("{topic}", topic)
                .replace("{unit}", unit)
                .replace("{num}", &num.to_string())
                .replace("{scope}", scope);
            let text = format!("[bg-{i:06}] {body}");
            let root = format!("memory:{scope}");
            let path_hash = footnote_core::hash(format!("{scope}\n{kind}\n{text}").as_bytes());
            let path = format!("memory:{}", &path_hash[..32]);
            let text_sha = footnote_core::hash(text.as_bytes());
            let heading = format!("{kind} · {scope} · {observed}");
            ins_src.execute(params![root, path, text_sha])?;
            let source_id = tx.last_insert_rowid();
            ins_chunk.execute(params![source_id, heading, text])?;
            let chunk_id = tx.last_insert_rowid();
            ins_mem.execute(params![source_id, kind, scope, observed, session])?;
            ins_tag.execute(params![source_id, tag1])?;
            if tag2 != tag1 && i % 3 == 0 {
                ins_tag.execute(params![source_id, tag2])?;
            }
            ins_origin.execute(params![source_id])?;
            ins_saved.execute(params![source_id, base_saved_at + (i as i64)])?;
            chunk_to_scope.insert(chunk_id, normalize_scope_label(scope));
        }
    }
    tx.commit()?;
    footnote_search::lexical::sync(&conn)?;
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    ensure!(n == TARGET_N as i64, "expected {TARGET_N} chunks, got {n}");
    Ok((chunk_to_mem, chunk_to_scope))
}

fn eval_mode(ds: &Dataset, encrypted: bool) -> Result<()> {
    let label = if encrypted { "encrypted" } else { "plaintext" };
    let dev_set: HashSet<&str> = DEV_IDS.into_iter().collect();
    let heldout: Vec<&EvalQuery> = ds
        .queries
        .iter()
        .filter(|q| !dev_set.contains(q.id.as_str()))
        .collect();

    let dir = tempfile::tempdir()?;
    let cached_path = dir.path().join(format!("cached-{label}.db"));
    let uncached_path = dir.path().join(format!("uncached-{label}.db"));
    let (chunk_to_mem, chunk_to_scope) = seed_50k(ds, &cached_path, encrypted)?;

    // Copy the exact 50k DB and drop `memory_candidate_generation` + triggers so `recall()` naturally
    // bypasses caching via the fail-closed path for an apples-to-apples paired baseline.
    let drop_gen_sql = "DROP TRIGGER IF EXISTS trg_cand_gen_mem_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_mem_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_mem_del;
         DROP TRIGGER IF EXISTS trg_cand_gen_src_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_src_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_src_del;
         DROP TRIGGER IF EXISTS trg_cand_gen_chk_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_chk_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_chk_del;
         DROP TRIGGER IF EXISTS trg_cand_gen_tag_ins;
         DROP TRIGGER IF EXISTS trg_cand_gen_tag_upd;
         DROP TRIGGER IF EXISTS trg_cand_gen_tag_del;
         DROP TABLE memory_candidate_generation;";
    fs::copy(&cached_path, &uncached_path)?;
    #[cfg(feature = "encryption")]
    let (ro_cached, ro_uncached) = if encrypted {
        let rw_uncached =
            footnote_search::store::open_encrypted(&uncached_path, true, &[0x42; 32])?;
        rw_uncached.execute_batch(drop_gen_sql)?;
        drop(rw_uncached);
        (
            footnote_search::store::open_encrypted(&cached_path, false, &[0x42; 32])?,
            footnote_search::store::open_encrypted(&uncached_path, false, &[0x42; 32])?,
        )
    } else {
        let rw_uncached = footnote_search::store::open(&uncached_path, true)?;
        rw_uncached.execute_batch(drop_gen_sql)?;
        footnote_search::lexical::sync(&rw_uncached)?;
        drop(rw_uncached);
        (
            footnote_search::store::open(&cached_path, false)?,
            footnote_search::store::open(&uncached_path, false)?,
        )
    };
    #[cfg(not(feature = "encryption"))]
    let (ro_cached, ro_uncached) = {
        let rw_uncached = footnote_search::store::open(&uncached_path, true)?;
        rw_uncached.execute_batch(drop_gen_sql)?;
        footnote_search::lexical::sync(&rw_uncached)?;
        drop(rw_uncached);
        (
            footnote_search::store::open(&cached_path, false)?,
            footnote_search::store::open(&uncached_path, false)?,
        )
    };

    // Warmup both connections.
    clear_candidate_cache();
    for q in heldout.iter().take(5) {
        let _ = recall(&ro_uncached, &q.query, Some(&q.project), 10, &[], &[])?;
        let _ = recall(&ro_cached, &q.query, Some(&q.project), 10, &[], &[])?;
    }

    let mut uncached_ms = Vec::with_capacity(heldout.len());
    let mut cached_ms = Vec::with_capacity(heldout.len());
    let mut rankings: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for q in &heldout {
        let t0 = Instant::now();
        let u = recall(&ro_uncached, &q.query, Some(&q.project), 10, &[], &[])?;
        uncached_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

        let t1 = Instant::now();
        let c = recall(&ro_cached, &q.query, Some(&q.project), 10, &[], &[])?;
        cached_ms.push(t1.elapsed().as_secs_f64() * 1000.0);

        let u_ids: Vec<i64> = u["memories"]
            .as_array()
            .context("u memories")?
            .iter()
            .filter_map(|m| m["id"].as_i64())
            .collect();
        let c_ids: Vec<i64> = c["memories"]
            .as_array()
            .context("c memories")?
            .iter()
            .filter_map(|m| m["id"].as_i64())
            .collect();
        ensure!(u_ids == c_ids, "recall parity mismatch on query {}", q.id);
        rankings.insert(q.id.clone(), c_ids);
    }

    // Quality check.
    let mut answerable = 0usize;
    let mut recall5_sum = 0.0f64;
    let mut mrr10_sum = 0.0f64;
    let mut scope_leaks = 0usize;
    let mut superseded_leaks = 0usize;
    for q in &heldout {
        let ids = &rankings[&q.id];
        let norm_proj = normalize_scope_label(&q.project);
        if ids.iter().any(|cid| {
            chunk_to_mem
                .get(cid)
                .and_then(|mid| ds.mem_scope.get(mid))
                .or_else(|| chunk_to_scope.get(cid))
                .is_some_and(|s| s != &norm_proj && s != "global")
        }) {
            scope_leaks += 1;
        }
        if ids.iter().any(|cid| {
            chunk_to_mem
                .get(cid)
                .is_some_and(|mid| ds.superseded_ids.contains(mid))
        }) {
            superseded_leaks += 1;
        }
        if q.expect_abstain {
            continue;
        }
        answerable += 1;
        let rel_ids: HashSet<&str> = q.relevant.keys().map(String::as_str).collect();
        let mem_hits: Vec<Option<&str>> = ids
            .iter()
            .map(|cid| chunk_to_mem.get(cid).map(String::as_str))
            .collect();
        let mut found_in_5 = HashSet::new();
        for hit in mem_hits.iter().take(5).flatten() {
            if rel_ids.contains(*hit) {
                found_in_5.insert(*hit);
            }
        }
        if !rel_ids.is_empty() {
            recall5_sum += (found_in_5.len() as f64) / (rel_ids.len() as f64);
        }
        if let Some(rank0) =
            (0..mem_hits.len().min(10)).find(|&i| mem_hits[i].is_some_and(|m| rel_ids.contains(m)))
        {
            mrr10_sum += 1.0 / ((rank0 + 1) as f64);
        }
    }
    let mrr10 = mrr10_sum / (answerable.max(1) as f64);
    let recall5 = recall5_sum / (answerable.max(1) as f64);
    let scope_leak_rate = (scope_leaks as f64) / (heldout.len().max(1) as f64);
    let superseded_leak_rate = (superseded_leaks as f64) / (heldout.len().max(1) as f64);

    let (u50, u95, u99) = (
        percentile_ms(&mut uncached_ms, 0.50),
        percentile_ms(&mut uncached_ms, 0.95),
        percentile_ms(&mut uncached_ms, 0.99),
    );
    let (c50, c95, c99) = (
        percentile_ms(&mut cached_ms, 0.50),
        percentile_ms(&mut cached_ms, 0.95),
        percentile_ms(&mut cached_ms, 0.99),
    );
    let p95_reduction_pct = if u95 > 0.0 {
        ((u95 - c95) / u95) * 100.0
    } else {
        0.0
    };

    // Direct candidate_pool micro-benchmark (scope + tag).
    let scope = Some("cobalt");
    let tags = tag_vec(&["scheduler", "pagination"]);
    let mut cp_u = Vec::with_capacity(50);
    let mut cp_c = Vec::with_capacity(50);
    let _ = candidate_pool(&ro_cached, scope, &tags)?;
    for _ in 0..50 {
        let t0 = Instant::now();
        let u = candidate_pool_uncached(&ro_cached, scope, &tags)?;
        cp_u.push(t0.elapsed().as_secs_f64() * 1000.0);
        let t1 = Instant::now();
        let c = candidate_pool(&ro_cached, scope, &tags)?;
        cp_c.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert_pool_eq(&c, &u, "50k candidate_pool");
    }
    let (cpu50, cpu95, cpu99) = (
        percentile_ms(&mut cp_u, 0.50),
        percentile_ms(&mut cp_u, 0.95),
        percentile_ms(&mut cp_u, 0.99),
    );
    let (cpc50, cpc95, cpc99) = (
        percentile_ms(&mut cp_c, 0.50),
        percentile_ms(&mut cp_c, 0.95),
        percentile_ms(&mut cp_c, 0.99),
    );
    let cp_p95_red = if cpu95 > 0.0 {
        ((cpu95 - cpc95) / cpu95) * 100.0
    } else {
        0.0
    };

    println!(
        "{}",
        json!({
            "mode": label,
            "scale": 50_000,
            "recall_uncached_ms": {"p50": u50, "p95": u95, "p99": u99},
            "recall_cached_ms": {"p50": c50, "p95": c95, "p99": c99},
            "recall_p95_reduction_pct": p95_reduction_pct,
            "candidate_pool_uncached_ms": {"p50": cpu50, "p95": cpu95, "p99": cpu99},
            "candidate_pool_cached_ms": {"p50": cpc50, "p95": cpc95, "p99": cpc99},
            "candidate_pool_p95_reduction_pct": cp_p95_red,
            "mrr@10": mrr10,
            "recall@5": recall5,
            "scope_leak_rate": scope_leak_rate,
            "superseded_leak_rate": superseded_leak_rate,
        })
    );
    ensure!(scope_leak_rate == 0.0, "scope_leak_rate > 0");
    ensure!(superseded_leak_rate == 0.0, "superseded_leak_rate > 0");
    Ok(())
}

#[test]
#[ignore = "50k paired benchmark; run with FOOTNOTE_RUN_BENCHES=1"]
fn bench_candidate_cache_50k_738() {
    let _cache = crate::cache_lock();
    if std::env::var("FOOTNOTE_RUN_BENCHES").as_deref() != Ok("1") {
        eprintln!("skipping bench_candidate_cache_50k_738 (set FOOTNOTE_RUN_BENCHES=1)");
        return;
    }
    let ds = load_dataset().expect("load dataset");
    eval_mode(&ds, false).expect("plaintext 50k bench");
    #[cfg(feature = "encryption")]
    eval_mode(&ds, true).expect("encrypted 50k bench");
}

#[test]
fn conn_checks_deduplicate_per_connection_and_preserve_sibling_fast_path() {
    let _cache = crate::cache_lock();
    clear_candidate_cache();
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("conn-dedupe.db");
    let mut writer = footnote_search::store::open(&db_path, true).expect("open rw");
    save_one(
        &mut writer,
        "alpha",
        "fact",
        "2026-12-01",
        "shared alpha memory",
        &["rust"],
    );
    writer
        .execute_batch("CREATE TABLE IF NOT EXISTS aux_churn(id INTEGER PRIMARY KEY, v INTEGER);")
        .expect("aux table");

    let c1 = footnote_search::store::open(&db_path, false).expect("open c1");
    let c2 = footnote_search::store::open(&db_path, false).expect("open c2");
    let c1_rw = footnote_search::store::open(&db_path, true).expect("open c1_rw");
    let tags = tag_vec(&["rust"]);

    // Warm both c1_rw and c2 on the same cache entry.
    candidate_pool(&c1_rw, Some("alpha"), &tags).expect("warm c1_rw");
    candidate_pool(&c2, Some("alpha"), &tags).expect("warm c2");
    let checks_before =
        footnote_memory::candidate_cache_conn_checks_for_test(&c2, Some("alpha"), &tags)
            .expect("checks before");
    assert_eq!(checks_before.len(), 2, "expected c1_rw and c2 tokens");
    let c2_token = checks_before[1].0;
    assert_ne!(checks_before[0].0, c2_token);

    // Churn c1_rw with 12 untracked writes (> MAX_CONN_CHECKS = 8).
    for i in 0..12_i64 {
        c1_rw
            .execute("INSERT INTO aux_churn(v) VALUES(?1)", params![i])
            .expect("untracked insert");
        candidate_pool(&c1_rw, Some("alpha"), &tags).expect("refresh c1_rw");
    }

    let checks_after =
        footnote_memory::candidate_cache_conn_checks_for_test(&c2, Some("alpha"), &tags)
            .expect("checks after");
    assert_eq!(checks_after.len(), 2, "c1_rw must dedupe its own token");
    assert!(
        checks_after.iter().any(|k| k.0 == c2_token),
        "sibling c2 fast-path token must survive c1_rw churn: {checks_after:?}"
    );
    drop(c1);
}
