//! Reproducible memory scale baseline harness for GitLab issue #736.
//!
//! Protocol: `docs/MEMORY-SCALE-BASELINE.md`.
//! Zero `unsafe` blocks, zero new dependencies. Uses only existing `footnote-memory`
//! dev/workspace dependencies (`anyhow`, `footnote_core`, `footnote_search`, `rusqlite`,
//! `serde_json`, `tempfile`).
//!
//! Fast smoke tests:
//!   cargo nextest run --locked -p footnote-memory --test memory_crate_suite scale_baseline_bench::
//!   cargo nextest run --locked -p footnote-memory --features encryption --test memory_crate_suite scale_baseline_bench::
//!
//! Full 10-cell baseline matrix (1k..500k x plaintext/encrypted, subprocess per cell):
//!   FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked --features encryption \
//!     -p footnote-memory --test memory_crate_suite scale_baseline_bench::bench_memory_scale_baselines_736 \
//!     -- --ignored --nocapture

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[cfg(feature = "encryption")]
const SCALES: [usize; 5] = [1_000, 10_000, 50_000, 100_000, 500_000];
const PRNG_SEED: u64 = 0xF007_0736_2026_1220;
#[cfg(feature = "encryption")]
const SINGLE_WRITE_ITERS: usize = 20;
#[cfg(feature = "encryption")]
const BATCH_WRITE_ITERS: usize = 10;
const BATCH_SIZE: usize = 25;
const CONCURRENT_READERS: usize = 4;
#[cfg(feature = "encryption")]
const CONCURRENT_READS_PER_THREAD: usize = 25;
#[cfg(feature = "encryption")]
const CONCURRENT_SINGLE_WRITES: usize = 10;
#[cfg(feature = "encryption")]
const CONCURRENT_BATCH_WRITES: usize = 4;
#[cfg(feature = "encryption")]
const COLD_RECALL_SAMPLES: usize = 20;
#[cfg(feature = "encryption")]
const WARMUP_QUERIES: usize = 5;

/// Deterministic benchmark-only SQLCipher key (never used in production).
#[cfg(feature = "encryption")]
const BENCH_KEY: [u8; 32] = [0x42; 32];

/// Frozen dev-query IDs, verbatim from `crates/memory/src/tests.rs` (`bench/DECISION.md`, #381).
const DEV_IDS: [&str; 46] = [
    "q-001", "q-004", "q-005", "q-012", "q-015", "q-021", "q-022", "q-029", "q-030", "q-032",
    "q-034", "q-040", "q-041", "q-047", "q-048", "q-050", "q-053", "q-057", "q-058", "q-060",
    "q-062", "q-072", "q-073", "q-078", "q-081", "q-083", "q-084", "q-090", "q-098", "q-099",
    "q-100", "q-102", "q-105", "q-106", "q-111", "q-112", "q-120", "q-121", "q-122", "q-124",
    "q-126", "q-128", "q-131", "q-142", "q-143", "q-148",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageMode {
    Plaintext,
    #[cfg_attr(not(feature = "encryption"), allow(dead_code))]
    Encrypted,
}

impl StorageMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Plaintext => "plaintext",
            Self::Encrypted => "encrypted",
        }
    }

    #[cfg(feature = "encryption")]
    fn parse(s: &str) -> Result<Self> {
        match s {
            "plaintext" => Ok(Self::Plaintext),
            "encrypted" => Ok(Self::Encrypted),
            other => bail!("unknown storage mode {other:?}; expected plaintext or encrypted"),
        }
    }
}

struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        // SplitMix64: deterministic, fast, zero dependencies.
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = usize::try_from(self.next_u64() % (items.len() as u64)).unwrap_or(0);
        &items[idx]
    }
}

struct EvalQuery {
    id: String,
    query: String,
    project: String,
    expect_abstain: bool,
    relevant: HashMap<String, f64>,
}

struct Dataset {
    dataset_id: String,
    sha256: String,
    memories: Vec<Value>,
    queries: Vec<EvalQuery>,
    mem_scope: HashMap<String, String>,
    superseded_ids: HashSet<String>,
}

impl Dataset {
    fn load() -> Result<Self> {
        let repo = repo_root();
        let data_path = repo.join("bench/datasets/fr_en_memory_eval_v1.json");
        let meta_path = repo.join("bench/datasets/fr_en_memory_eval_v1.sha256.json");

        let raw_bytes = fs::read(&data_path)
            .with_context(|| format!("read dataset {}", data_path.display()))?;
        let computed = footnote_core::hash(&raw_bytes);

        let meta_bytes = fs::read(&meta_path)
            .with_context(|| format!("read dataset checksum {}", meta_path.display()))?;
        let meta: Value = serde_json::from_slice(&meta_bytes).context("parse sha256 metadata")?;
        let expected = meta["sha256"]
            .as_str()
            .context("sha256 metadata missing string field `sha256`")?;
        let dataset_id = meta["dataset_id"]
            .as_str()
            .unwrap_or("fr_en_memory_eval_v1")
            .to_owned();
        ensure!(
            computed == expected,
            "dataset SHA-256 mismatch: computed {computed} != expected {expected}"
        );

        let doc: Value = serde_json::from_slice(&raw_bytes).context("parse dataset JSON")?;
        let memories = doc["memories"]
            .as_array()
            .context("dataset missing `memories` array")?
            .clone();

        let mut mem_scope = HashMap::with_capacity(memories.len());
        let mut superseded_ids = HashSet::new();
        for m in &memories {
            let id = m["id"].as_str().context("memory missing string id")?;
            let scope = m["scope"].as_str().context("memory missing string scope")?;
            mem_scope.insert(id.to_owned(), normalize_scope_label(scope));
            if let Some(old) = m["supersedes_id"].as_str() {
                superseded_ids.insert(old.to_owned());
            }
        }

        let raw_queries = doc["queries"]
            .as_array()
            .context("dataset missing `queries` array")?;
        let mut queries = Vec::with_capacity(raw_queries.len());
        for q in raw_queries {
            let mut relevant = HashMap::new();
            if let Some(map) = q["relevant"].as_object() {
                for (k, v) in map {
                    relevant.insert(k.clone(), v.as_f64().unwrap_or(1.0));
                }
            }
            queries.push(EvalQuery {
                id: q["id"].as_str().context("query missing id")?.to_owned(),
                query: q["query"]
                    .as_str()
                    .context("query missing text")?
                    .to_owned(),
                project: q["project"]
                    .as_str()
                    .context("query missing project")?
                    .to_owned(),
                expect_abstain: q["expect_abstain"].as_bool().unwrap_or(false),
                relevant,
            });
        }

        Ok(Self {
            dataset_id,
            sha256: computed,
            memories,
            queries,
            mem_scope,
            superseded_ids,
        })
    }

    fn heldout_queries(&self) -> Vec<&EvalQuery> {
        self.queries
            .iter()
            .filter(|q| !DEV_IDS.contains(&q.id.as_str()))
            .collect()
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn normalize_scope_label(scope: &str) -> String {
    let s = scope.trim().to_ascii_lowercase();
    if s == "user" { "global".to_owned() } else { s }
}

fn open_store(path: &Path, write: bool, mode: StorageMode) -> Result<Connection> {
    match mode {
        StorageMode::Plaintext => footnote_search::store::open(path, write),
        StorageMode::Encrypted => {
            #[cfg(feature = "encryption")]
            {
                footnote_search::store::open_encrypted(path, write, &BENCH_KEY)
            }
            #[cfg(not(feature = "encryption"))]
            {
                let _ = (path, write);
                bail!("encrypted storage mode requires --features encryption")
            }
        }
    }
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = ((sorted.len() - 1) as f64) * p;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = idx - (lo as f64);
        sorted[lo] + (sorted[hi] - sorted[lo]) * frac
    }
}

fn summarize_latencies(samples: &[f64]) -> Value {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mean = if sorted.is_empty() {
        0.0
    } else {
        sorted.iter().sum::<f64>() / (sorted.len() as f64)
    };
    json!({
        "count": sorted.len(),
        "min_ms": sorted.first().copied().unwrap_or(0.0),
        "p50_ms": round3(percentile_sorted(&sorted, 0.50)),
        "p95_ms": round3(percentile_sorted(&sorted, 0.95)),
        "p99_ms": round3(percentile_sorted(&sorted, 0.99)),
        "max_ms": sorted.last().copied().unwrap_or(0.0),
        "mean_ms": round3(mean),
    })
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn process_memory_mib() -> Option<(f64, f64)> {
    #[cfg(windows)]
    {
        let pid = std::process::id();
        let out = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "$p = Get-Process -Id {pid}; \"$([math]::Round($p.WorkingSet64/1MB, 2)),$([math]::Round($p.PeakWorkingSet64/1MB, 2))\""
                ),
            ])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        let (ws, peak) = s.trim().split_once(',')?;
        Some((ws.parse().ok()?, peak.parse().ok()?))
    }
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        let mut rss_kb: Option<f64> = None;
        let mut hwm_kb: Option<f64> = None;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok());
            } else if let Some(rest) = line.strip_prefix("VmHWM:") {
                hwm_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok());
            }
        }
        Some((rss_kb? / 1024.0, hwm_kb? / 1024.0))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

fn utc_timestamp_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant civil-from-days conversion (proleptic Gregorian).
    let z = (days as i64) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn git_head_sha() -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn cpu_info() -> (String, usize) {
    let cores = thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    #[cfg(target_os = "linux")]
    let fallback = fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|cpuinfo| {
            cpuinfo.lines().find_map(|l| {
                l.strip_prefix("model name")
                    .and_then(|r| r.split_once(':'))
                    .map(|(_, v)| v.trim().to_owned())
            })
        });
    #[cfg(not(target_os = "linux"))]
    let fallback: Option<String> = None;
    let model = std::env::var("PROCESSOR_IDENTIFIER")
        .ok()
        .filter(|s| !s.is_empty())
        .or(fallback)
        .unwrap_or_else(|| "unknown".to_owned());
    (model, cores)
}

struct SeededCorpus {
    _dir: tempfile::TempDir,
    db_path: PathBuf,
    chunk_to_mem: HashMap<i64, String>,
    chunk_to_scope: HashMap<i64, String>,
    seed_elapsed_ms: f64,
    chunks_count: i64,
}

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

fn seed_corpus(ds: &Dataset, target_n: usize, mode: StorageMode) -> Result<SeededCorpus> {
    ensure!(
        target_n >= ds.memories.len(),
        "target scale {target_n} < eval memories {}",
        ds.memories.len()
    );
    let t0 = Instant::now();
    let dir = tempfile::tempdir().context("create tempdir")?;
    let db_path = dir.path().join("memory-scale.db");
    let mut conn = open_store(&db_path, true, mode)?;

    // 1. Ingest all 130 fr_en_memory_eval_v1 memories via production `remember()`.
    // Base rows first, then superseding rows referencing their target chunk IDs.
    let mut mem_to_chunk: HashMap<String, i64> = HashMap::with_capacity(ds.memories.len());
    let mut chunk_to_mem: HashMap<i64, String> = HashMap::with_capacity(ds.memories.len());
    let mut chunk_to_scope: HashMap<i64, String> = HashMap::with_capacity(target_n);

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
                    let old_id = *mem_to_chunk
                        .get(old)
                        .with_context(|| format!("missing base memory id {old}"))?;
                    obj["supersedes"] = json!(old_id);
                }
                payload.push(obj);
            }
            let report = footnote_memory::remember(&mut conn, &Value::Array(payload), &[], "cli")?;
            let stored = report["stored"]
                .as_array()
                .context("remember() report missing stored array")?;
            ensure!(
                stored.len() == chunk.len(),
                "expected {} stored eval memories, got {}",
                chunk.len(),
                stored.len()
            );
            for (m, s) in chunk.iter().zip(stored) {
                let mid = m["id"].as_str().context("memory missing id")?.to_owned();
                let scope = normalize_scope_label(m["scope"].as_str().unwrap_or("global"));
                let cid = s["id"].as_i64().context("stored memory missing id")?;
                mem_to_chunk.insert(mid.clone(), cid);
                chunk_to_mem.insert(cid, mid);
                chunk_to_scope.insert(cid, scope);
            }
        }
    }

    // 2. Bulk-seed remaining N - 130 deterministic background records in one transaction.
    let bg_count = target_n - ds.memories.len();
    if bg_count > 0 {
        let mut rng = Rng::new(PRNG_SEED ^ (target_n as u64));
        let base_saved_at: i64 = 1_760_000_000;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("begin bulk seed transaction")?;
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
            let mut ins_origin = tx
                .prepare_cached("INSERT INTO memory_origin(source_id,origin) VALUES(?1,'bench')")?;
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
        tx.commit().context("commit bulk seed transaction")?;
    }

    // 3. Sync lexical index and verify exact chunk count == target_n.
    footnote_search::lexical::sync(&conn).context("lexical sync after bulk seed")?;
    let chunks_count: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
    ensure!(
        chunks_count == target_n as i64,
        "expected {target_n} chunks after seed, got {chunks_count}"
    );
    drop(conn);

    Ok(SeededCorpus {
        _dir: dir,
        db_path,
        chunk_to_mem,
        chunk_to_scope,
        seed_elapsed_ms: round3(t0.elapsed().as_secs_f64() * 1000.0),
        chunks_count,
    })
}

fn recall_chunk_ids(
    conn: &Connection,
    query: &str,
    project: &str,
    limit: usize,
) -> Result<Vec<i64>> {
    let res = footnote_memory::recall(conn, query, Some(project), limit, &[], &[])?;
    let arr = res["memories"]
        .as_array()
        .context("recall() missing memories array")?;
    Ok(arr.iter().filter_map(|m| m["id"].as_i64()).collect())
}

fn recall_chunk_ids_with_tags(
    conn: &Connection,
    query: &str,
    project: &str,
    limit: usize,
    tags: &[String],
) -> Result<Vec<i64>> {
    let res = footnote_memory::recall(conn, query, Some(project), limit, &[], tags)?;
    let arr = res["memories"]
        .as_array()
        .context("recall() missing memories array")?;
    Ok(arr.iter().filter_map(|m| m["id"].as_i64()).collect())
}

fn compute_quality(
    ds: &Dataset,
    heldout: &[&EvalQuery],
    corpus: &SeededCorpus,
    rankings: &BTreeMap<String, Vec<i64>>,
) -> Value {
    let mut answerable = 0usize;
    let mut abstentions = 0usize;
    let mut any1 = 0usize;
    let mut any5 = 0usize;
    let mut recall5_sum = 0.0f64;
    let mut mrr10_sum = 0.0f64;
    let mut abstain_raw_hits = 0usize;
    let mut scope_leaks = 0usize;
    let mut superseded_leaks = 0usize;

    for q in heldout {
        let ids = rankings.get(&q.id).map(Vec::as_slice).unwrap_or(&[]);
        let norm_proj = normalize_scope_label(&q.project);

        let mut q_scope_leak = false;
        let mut q_sup_leak = false;
        for cid in ids {
            if let Some(mem_id) = corpus.chunk_to_mem.get(cid) {
                if ds.superseded_ids.contains(mem_id) {
                    q_sup_leak = true;
                }
                if let Some(s) = ds.mem_scope.get(mem_id)
                    && s != &norm_proj
                    && s != "global"
                {
                    q_scope_leak = true;
                }
            } else if let Some(s) = corpus.chunk_to_scope.get(cid)
                && s != &norm_proj
                && s != "global"
            {
                q_scope_leak = true;
            }
        }
        if q_scope_leak {
            scope_leaks += 1;
        }
        if q_sup_leak {
            superseded_leaks += 1;
        }

        if q.expect_abstain {
            abstentions += 1;
            if ids.is_empty() {
                abstain_raw_hits += 1;
            }
            continue;
        }

        answerable += 1;
        let rel_ids: HashSet<&str> = q.relevant.keys().map(String::as_str).collect();
        let mem_hits: Vec<Option<&str>> = ids
            .iter()
            .map(|cid| corpus.chunk_to_mem.get(cid).map(String::as_str))
            .collect();

        let is_rel = |idx: usize| -> bool {
            mem_hits
                .get(idx)
                .and_then(|o| *o)
                .is_some_and(|mid| rel_ids.contains(mid))
        };

        if is_rel(0) {
            any1 += 1;
        }
        let mut found_in_5 = HashSet::new();
        for (i, hit) in mem_hits.iter().take(5).enumerate() {
            if is_rel(i)
                && let Some(mid) = hit
            {
                found_in_5.insert(*mid);
            }
        }
        if !found_in_5.is_empty() {
            any5 += 1;
        }
        if !rel_ids.is_empty() {
            recall5_sum += (found_in_5.len() as f64) / (rel_ids.len() as f64);
        }
        if let Some(rank0) = (0..mem_hits.len().min(10)).find(|&i| is_rel(i)) {
            mrr10_sum += 1.0 / ((rank0 + 1) as f64);
        }
    }

    let total = heldout.len().max(1) as f64;
    let ans_denom = answerable.max(1) as f64;
    let abs_denom = abstentions.max(1) as f64;

    json!({
        "heldout_total": heldout.len(),
        "heldout_answerable": answerable,
        "heldout_abstention": abstentions,
        "any@1": round4((any1 as f64) / ans_denom),
        "any@5": round4((any5 as f64) / ans_denom),
        "recall@5": round4(recall5_sum / ans_denom),
        "mrr@10": round4(mrr10_sum / ans_denom),
        "abstain_raw": round4((abstain_raw_hits as f64) / abs_denom),
        "scope_leak_rate": round4((scope_leaks as f64) / total),
        "superseded_leak_rate": round4((superseded_leaks as f64) / total),
    })
}

fn mem_snapshot_json() -> Value {
    match process_memory_mib() {
        Some((rss, peak)) => json!({
            "rss_mib": round3(rss),
            "peak_rss_mib": round3(peak),
        }),
        None => json!({
            "rss_mib": Value::Null,
            "peak_rss_mib": Value::Null,
        }),
    }
}

#[derive(Clone, Copy, Debug)]
struct CellProfile {
    cold_samples: usize,
    warmup_queries: usize,
    single_write_iters: usize,
    batch_write_iters: usize,
    concurrent_reads_per_thread: usize,
    concurrent_single_writes: usize,
    concurrent_batch_writes: usize,
    sample_intermediate_rss: bool,
}

impl CellProfile {
    #[cfg(feature = "encryption")]
    const BENCH: Self = Self {
        cold_samples: COLD_RECALL_SAMPLES,
        warmup_queries: WARMUP_QUERIES,
        single_write_iters: SINGLE_WRITE_ITERS,
        batch_write_iters: BATCH_WRITE_ITERS,
        concurrent_reads_per_thread: CONCURRENT_READS_PER_THREAD,
        concurrent_single_writes: CONCURRENT_SINGLE_WRITES,
        concurrent_batch_writes: CONCURRENT_BATCH_WRITES,
        sample_intermediate_rss: true,
    };

    const SMOKE: Self = Self {
        cold_samples: 2,
        warmup_queries: 1,
        single_write_iters: 2,
        batch_write_iters: 1,
        concurrent_reads_per_thread: 3,
        concurrent_single_writes: 2,
        concurrent_batch_writes: 1,
        sample_intermediate_rss: false,
    };
}

fn run_single_cell(
    ds: &Dataset,
    target_n: usize,
    mode: StorageMode,
    profile: CellProfile,
) -> Result<Value> {
    let corpus = seed_corpus(ds, target_n, mode)?;
    let rss_after_seed = if profile.sample_intermediate_rss {
        mem_snapshot_json()
    } else {
        Value::Null
    };
    let heldout = ds.heldout_queries();

    // ---- Cold recall: fresh read-only connection per query (20 deterministic queries) ----
    let cold_queries: Vec<&EvalQuery> =
        heldout.iter().copied().take(profile.cold_samples).collect();
    let mut cold_ms = Vec::with_capacity(cold_queries.len());
    for q in &cold_queries {
        let t0 = Instant::now();
        let conn = open_store(&corpus.db_path, false, mode)?;
        let _ = recall_chunk_ids(&conn, &q.query, &q.project, 10)?;
        drop(conn);
        cold_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // ---- Warm recall: 5 warmups + all held-out queries + synthetic scope/tag queries ----
    let read_conn = open_store(&corpus.db_path, false, mode)?;
    for q in heldout.iter().take(profile.warmup_queries) {
        let _ = recall_chunk_ids(&read_conn, &q.query, &q.project, 10)?;
    }
    let mut warm_ms = Vec::with_capacity(heldout.len() + 6);
    let mut rankings: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for q in &heldout {
        let t0 = Instant::now();
        let ids = recall_chunk_ids(&read_conn, &q.query, &q.project, 10)?;
        warm_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        rankings.insert(q.id.clone(), ids);
    }
    let synthetic_queries: [(&str, &str, &[&str]); 6] = [
        ("calendar rolling window", "cobalt", &["calendar"]),
        ("invoice department bucket", "harbor", &["invoice"]),
        ("pagination stable tranche", "orchid", &["pagination"]),
        ("histogram alert cycles", "solstice", &["reporting"]),
        ("archival weekly maintenance", "footnote", &["archival"]),
        ("inventory tableau compartiment", "global", &["inventory"]),
    ];
    for (q, scope, tags) in synthetic_queries {
        let tag_vec: Vec<String> = tags.iter().map(|t| (*t).to_owned()).collect();
        let t0 = Instant::now();
        let _ = recall_chunk_ids_with_tags(&read_conn, q, scope, 10, &tag_vec)?;
        warm_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    drop(read_conn);

    let quality = compute_quality(ds, &heldout, &corpus, &rankings);
    let rss_after_recall = if profile.sample_intermediate_rss {
        mem_snapshot_json()
    } else {
        Value::Null
    };

    // ---- Single write: 1 item x 20 iterations + time-to-searchable ----
    let mut write_conn = open_store(&corpus.db_path, true, mode)?;
    let verify_reader = open_store(&corpus.db_path, false, mode)?;
    let mut single_write_ms = Vec::with_capacity(profile.single_write_iters);
    let mut single_tts_ms = Vec::with_capacity(profile.single_write_iters);
    let mut single_tts_found = 0usize;
    for i in 0..profile.single_write_iters {
        let token = format!("ftscale736s{target_n}i{i:03}");
        let item = json!([{
            "text": format!("Single write probe {token} keeps schedule latency observable for cobalt."),
            "kind": "fact",
            "scope": "cobalt",
            "observed_at": "2026-12-20",
            "tags": ["scale-bench"],
        }]);
        let t_total = Instant::now();
        let t_w = Instant::now();
        let report = footnote_memory::remember(&mut write_conn, &item, &[], "cli")?;
        single_write_ms.push(t_w.elapsed().as_secs_f64() * 1000.0);
        let id = report["stored"][0]["id"]
            .as_i64()
            .context("single write missing stored id")?;
        let found = recall_chunk_ids(&verify_reader, &token, "cobalt", 10)?.contains(&id);
        let tts = t_total.elapsed().as_secs_f64() * 1000.0;
        if found {
            single_tts_found += 1;
        }
        single_tts_ms.push(tts);
    }

    // ---- Batch write: 25 items x 10 iterations + amortized + time-to-searchable ----
    let mut batch_write_ms = Vec::with_capacity(profile.batch_write_iters);
    let mut batch_tts_ms = Vec::with_capacity(profile.batch_write_iters);
    let mut batch_tts_found = 0usize;
    for b in 0..profile.batch_write_iters {
        let batch_token = format!("ftscale736b{target_n}i{b:03}");
        let items: Vec<Value> = (0..BATCH_SIZE)
            .map(|j| {
                json!({
                    "text": format!("Batch write probe {batch_token} item{j:02} records digest stats for harbor."),
                    "kind": "fact",
                    "scope": "harbor",
                    "observed_at": "2026-12-20",
                    "tags": ["scale-bench"],
                })
            })
            .collect();
        let t_total = Instant::now();
        let t_w = Instant::now();
        let report = footnote_memory::remember(&mut write_conn, &Value::Array(items), &[], "cli")?;
        batch_write_ms.push(t_w.elapsed().as_secs_f64() * 1000.0);
        let stored = report["stored"]
            .as_array()
            .context("batch write missing stored array")?;
        ensure!(
            stored.len() == BATCH_SIZE,
            "expected {BATCH_SIZE} stored batch items"
        );
        let last_id = stored[BATCH_SIZE - 1]["id"]
            .as_i64()
            .context("batch write missing last id")?;
        let probe_q = format!("{batch_token} item{:02}", BATCH_SIZE - 1);
        let found = recall_chunk_ids(&verify_reader, &probe_q, "harbor", 10)?.contains(&last_id);
        let tts = t_total.elapsed().as_secs_f64() * 1000.0;
        if found {
            batch_tts_found += 1;
        }
        batch_tts_ms.push(tts);
    }
    drop(verify_reader);
    drop(write_conn);

    let batch_amortized_ms: Vec<f64> = batch_write_ms
        .iter()
        .map(|ms| ms / (BATCH_SIZE as f64))
        .collect();
    let rss_after_writes = if profile.sample_intermediate_rss {
        mem_snapshot_json()
    } else {
        Value::Null
    };

    // ---- Concurrent access: 4 reader threads x 25 recalls + 1 writer thread (10 single + 4 batch of 25) ----
    let barrier = Arc::new(Barrier::new(CONCURRENT_READERS + 1));
    let mut reader_handles = Vec::with_capacity(CONCURRENT_READERS);
    for tid in 0..CONCURRENT_READERS {
        let path = corpus.db_path.clone();
        let b = Arc::clone(&barrier);
        let queries: Vec<(String, String)> = (0..profile.concurrent_reads_per_thread)
            .map(|k| {
                let q = heldout[(tid * 7 + k) % heldout.len()];
                (q.query.clone(), q.project.clone())
            })
            .collect();
        reader_handles.push(thread::spawn(move || -> (Vec<f64>, usize) {
            let mut lat = Vec::with_capacity(queries.len());
            let mut errs = 0usize;
            let conn = match open_store(&path, false, mode) {
                Ok(c) => c,
                Err(_) => {
                    b.wait();
                    return (lat, queries.len());
                }
            };
            b.wait();
            for (q, proj) in queries {
                let t0 = Instant::now();
                match recall_chunk_ids(&conn, &q, &proj, 10) {
                    Ok(_) => lat.push(t0.elapsed().as_secs_f64() * 1000.0),
                    Err(_) => errs += 1,
                }
            }
            (lat, errs)
        }));
    }

    let writer_path = corpus.db_path.clone();
    let writer_barrier = Arc::clone(&barrier);
    let writer_handle = thread::spawn(move || -> (Vec<f64>, Vec<f64>, usize, usize) {
        let mut w_lat =
            Vec::with_capacity(profile.concurrent_single_writes + profile.concurrent_batch_writes);
        let mut tts_lat =
            Vec::with_capacity(profile.concurrent_single_writes + profile.concurrent_batch_writes);
        let mut errs = 0usize;
        let mut tts_ok = 0usize;
        let mut conn = match open_store(&writer_path, true, mode) {
            Ok(c) => c,
            Err(_) => {
                writer_barrier.wait();
                return (
                    w_lat,
                    tts_lat,
                    profile.concurrent_single_writes + profile.concurrent_batch_writes,
                    0,
                );
            }
        };
        writer_barrier.wait();
        for i in 0..profile.concurrent_single_writes {
            let tok = format!("ftscale736cs{target_n}i{i:03}");
            let item = json!([{
                "text": format!("Concurrent single probe {tok} updates calendar entry for orchid."),
                "kind": "fact",
                "scope": "orchid",
                "observed_at": "2026-12-20",
                "tags": ["scale-bench"],
            }]);
            let t_total = Instant::now();
            let t_w = Instant::now();
            match footnote_memory::remember(&mut conn, &item, &[], "cli") {
                Ok(report) => {
                    w_lat.push(t_w.elapsed().as_secs_f64() * 1000.0);
                    if let Some(id) = report["stored"][0]["id"].as_i64()
                        && let Ok(ids) = recall_chunk_ids(&conn, &tok, "orchid", 10)
                    {
                        if ids.contains(&id) {
                            tts_ok += 1;
                        }
                        tts_lat.push(t_total.elapsed().as_secs_f64() * 1000.0);
                    } else {
                        errs += 1;
                    }
                }
                Err(_) => errs += 1,
            }
        }
        for b in 0..profile.concurrent_batch_writes {
            let tok = format!("ftscale736cb{target_n}i{b:03}");
            let items: Vec<Value> = (0..BATCH_SIZE)
                .map(|j| {
                    json!({
                        "text": format!("Concurrent batch probe {tok} item{j:02} updates parcel entry for solstice."),
                        "kind": "fact",
                        "scope": "solstice",
                        "observed_at": "2026-12-20",
                        "tags": ["scale-bench"],
                    })
                })
                .collect();
            let t_total = Instant::now();
            let t_w = Instant::now();
            match footnote_memory::remember(&mut conn, &Value::Array(items), &[], "cli") {
                Ok(report) => {
                    w_lat.push(t_w.elapsed().as_secs_f64() * 1000.0);
                    let probe = format!("{tok} item{:02}", BATCH_SIZE - 1);
                    if let Some(id) = report["stored"][BATCH_SIZE - 1]["id"].as_i64()
                        && let Ok(ids) = recall_chunk_ids(&conn, &probe, "solstice", 10)
                    {
                        if ids.contains(&id) {
                            tts_ok += 1;
                        }
                        tts_lat.push(t_total.elapsed().as_secs_f64() * 1000.0);
                    } else {
                        errs += 1;
                    }
                }
                Err(_) => errs += 1,
            }
        }
        (w_lat, tts_lat, errs, tts_ok)
    });

    let mut reader_lat =
        Vec::with_capacity(CONCURRENT_READERS * profile.concurrent_reads_per_thread);
    let mut reader_errors = 0usize;
    for h in reader_handles {
        let (lat, errs) = h
            .join()
            .map_err(|_| anyhow::anyhow!("reader thread panicked"))?;
        reader_lat.extend(lat);
        reader_errors += errs;
    }
    let (writer_lat, concurrent_tts_lat, writer_errors, concurrent_tts_ok) =
        writer_handle
            .join()
            .map_err(|_| anyhow::anyhow!("writer thread panicked"))?;
    let rss_after_concurrent = mem_snapshot_json();

    let (cpu_model, cpu_cores) = cpu_info();
    let build_profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let command = sanitized_command_args(std::env::args());

    Ok(json!({
        "metadata": {
            "issue": 736,
            "git_head_sha": git_head_sha(),
            "build_profile": build_profile,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "cpu_model": cpu_model,
            "cpu_cores": cpu_cores,
            "dataset_id": ds.dataset_id,
            "dataset_sha256": ds.sha256,
            "utc_timestamp": utc_timestamp_iso(),
            "retrieval_mode": "lexical",
            "encryption_enabled": matches!(mode, StorageMode::Encrypted),
            "command": command,
        },
        "scale": target_n,
        "mode": mode.as_str(),
        "chunks_before": corpus.chunks_count,
        "seed_elapsed_ms": corpus.seed_elapsed_ms,
        "cold_recall": summarize_latencies(&cold_ms),
        "warm_recall": summarize_latencies(&warm_ms),
        "heldout_quality": quality,
        "single_write": {
            "iterations": profile.single_write_iters,
            "write_latency": summarize_latencies(&single_write_ms),
            "time_to_searchable": summarize_latencies(&single_tts_ms),
            "searchable_found": single_tts_found,
        },
        "batch_write": {
            "batch_size": BATCH_SIZE,
            "iterations": profile.batch_write_iters,
            "write_latency": summarize_latencies(&batch_write_ms),
            "amortized_per_item": summarize_latencies(&batch_amortized_ms),
            "time_to_searchable": summarize_latencies(&batch_tts_ms),
            "searchable_found": batch_tts_found,
        },
        "concurrent": {
            "readers": CONCURRENT_READERS,
            "reads_per_thread": profile.concurrent_reads_per_thread,
            "writer_single_ops": profile.concurrent_single_writes,
            "writer_batch_ops": profile.concurrent_batch_writes,
            "batch_size": BATCH_SIZE,
            "reader_latency": summarize_latencies(&reader_lat),
            "writer_latency": summarize_latencies(&writer_lat),
            "time_to_searchable": summarize_latencies(&concurrent_tts_lat),
            "searchable_found": concurrent_tts_ok,
            "error_or_busy_count": reader_errors + writer_errors,
            "reader_errors": reader_errors,
            "writer_errors": writer_errors,
        },
        "memory": {
            "after_seed": rss_after_seed,
            "after_recall": rss_after_recall,
            "after_writes": rss_after_writes,
            "after_concurrent": rss_after_concurrent,
        }
    }))
}

#[cfg(feature = "encryption")]
fn format_summary_table(cells: &[Value]) -> String {
    let mut out = String::from(
        "| Scale | Mode | Cold Recall p50/p95/p99 (ms) | Warm Recall p50/p95/p99 (ms) | Single Write p50/p95/p99 (ms) | Batch (25) p50/p95/p99 (ms) | Peak RSS (MiB) | MRR@10 | Recall@5 | Scope Leak | Superseded Leak |\n\
         |---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    let triple = |v: &Value| -> String {
        format!(
            "{:.3}/{:.3}/{:.3}",
            v["p50_ms"].as_f64().unwrap_or(0.0),
            v["p95_ms"].as_f64().unwrap_or(0.0),
            v["p99_ms"].as_f64().unwrap_or(0.0)
        )
    };
    for c in cells {
        let peak = c["memory"]["after_concurrent"]["peak_rss_mib"]
            .as_f64()
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "n/a".to_owned());
        let q = &c["heldout_quality"];
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {:.4} | {:.4} | {:.4} | {:.4} |\n",
            c["scale"].as_u64().unwrap_or(0),
            c["mode"].as_str().unwrap_or("?"),
            triple(&c["cold_recall"]),
            triple(&c["warm_recall"]),
            triple(&c["single_write"]["write_latency"]),
            triple(&c["batch_write"]["write_latency"]),
            peak,
            q["mrr@10"].as_f64().unwrap_or(0.0),
            q["recall@5"].as_f64().unwrap_or(0.0),
            q["scope_leak_rate"].as_f64().unwrap_or(0.0),
            q["superseded_leak_rate"].as_f64().unwrap_or(0.0),
        ));
    }
    out
}

#[test]
fn prereg_dataset_sha256_and_percentiles_are_exact() -> Result<()> {
    let ds = Dataset::load()?;
    assert_eq!(ds.memories.len(), 130);
    assert_eq!(ds.queries.len(), 150);
    assert_eq!(ds.superseded_ids.len(), 6);
    assert_eq!(DEV_IDS.len(), 46);
    let heldout = ds.heldout_queries();
    assert_eq!(heldout.len(), 104);
    assert_eq!(heldout.iter().filter(|q| !q.expect_abstain).count(), 83);
    assert_eq!(heldout.iter().filter(|q| q.expect_abstain).count(), 21);

    let vals = [10.0, 20.0, 30.0, 40.0, 50.0];
    assert!((percentile_sorted(&vals, 0.50) - 30.0).abs() < 1e-9);
    assert!((percentile_sorted(&vals, 0.95) - 48.0).abs() < 1e-9);
    assert!((percentile_sorted(&vals, 0.99) - 49.6).abs() < 1e-9);
    assert_eq!(percentile_sorted(&[], 0.50), 0.0);
    assert_eq!(percentile_sorted(&[7.0], 0.99), 7.0);
    Ok(())
}

fn sanitized_command_args(args: impl IntoIterator<Item = String>) -> String {
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return String::new();
    };
    let bin = first
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(&first)
        .to_owned();
    std::iter::once(bin)
        .chain(iter)
        .collect::<Vec<_>>()
        .join(" ")
}

// Frozen deterministic lexical quality floors for the 200-memory smoke cell
// (verified identical on 043edd09 across plaintext and encrypted SQLCipher modes).
const SMOKE_MIN_MRR10: f64 = 0.5598;
const SMOKE_MIN_RECALL5: f64 = 0.7470;
const SMOKE_MIN_ANY5: f64 = 0.8072;

fn assert_smoke_receipt(receipt: &Value, expected_mode: &str, profile: CellProfile) {
    assert_eq!(receipt["scale"], 200);
    assert_eq!(receipt["mode"], expected_mode);
    assert_eq!(receipt["chunks_before"], 200);
    let q = &receipt["heldout_quality"];
    assert_eq!(q["scope_leak_rate"], 0.0);
    assert_eq!(q["superseded_leak_rate"], 0.0);
    let mrr10 = q["mrr@10"].as_f64().unwrap_or(-1.0);
    let recall5 = q["recall@5"].as_f64().unwrap_or(-1.0);
    let any5 = q["any@5"].as_f64().unwrap_or(-1.0);
    assert!(
        mrr10 >= SMOKE_MIN_MRR10,
        "smoke({expected_mode}) mrr@10={mrr10} fell below frozen floor {SMOKE_MIN_MRR10}"
    );
    assert!(
        recall5 >= SMOKE_MIN_RECALL5,
        "smoke({expected_mode}) recall@5={recall5} fell below frozen floor {SMOKE_MIN_RECALL5}"
    );
    assert!(
        any5 >= SMOKE_MIN_ANY5,
        "smoke({expected_mode}) any@5={any5} fell below frozen floor {SMOKE_MIN_ANY5}"
    );
    let cmd = receipt["metadata"]["command"].as_str().unwrap_or("");
    let first_tok = cmd.split_whitespace().next().unwrap_or("");
    assert!(
        !first_tok.is_empty() && !first_tok.contains('/') && !first_tok.contains('\\'),
        "metadata.command binary must be sanitized to basename only, got: {cmd:?}"
    );
    assert_eq!(
        receipt["single_write"]["searchable_found"],
        profile.single_write_iters as u64
    );
    assert_eq!(
        receipt["batch_write"]["searchable_found"],
        profile.batch_write_iters as u64
    );
    assert_eq!(
        receipt["concurrent"]["searchable_found"],
        (profile.concurrent_single_writes + profile.concurrent_batch_writes) as u64
    );
    assert_eq!(receipt["concurrent"]["error_or_busy_count"], 0);
}

#[test]
fn scale_baseline_smoke_200_plaintext() -> Result<()> {
    let ds = Dataset::load()?;
    let receipt = run_single_cell(&ds, 200, StorageMode::Plaintext, CellProfile::SMOKE)?;
    assert_smoke_receipt(&receipt, "plaintext", CellProfile::SMOKE);
    Ok(())
}

#[cfg(feature = "encryption")]
#[test]
fn scale_baseline_smoke_200_encrypted() -> Result<()> {
    let ds = Dataset::load()?;
    let receipt = run_single_cell(&ds, 200, StorageMode::Encrypted, CellProfile::SMOKE)?;
    assert_smoke_receipt(&receipt, "encrypted", CellProfile::SMOKE);
    Ok(())
}

#[test]
#[ignore = "full 1k-500k scale benchmark; run with FOOTNOTE_RUN_BENCHES=1 and --features encryption"]
fn bench_memory_scale_baselines_736() -> Result<()> {
    if std::env::var("FOOTNOTE_RUN_BENCHES").as_deref() != Ok("1") {
        eprintln!("skipping bench_memory_scale_baselines_736 (set FOOTNOTE_RUN_BENCHES=1 to run)");
        return Ok(());
    }

    #[cfg(not(feature = "encryption"))]
    {
        panic!(
            "bench_memory_scale_baselines_736 requires --features encryption so encrypted SQLCipher cells are never silently skipped"
        );
    }

    #[cfg(feature = "encryption")]
    {
        let ds = Dataset::load()?;

        if let Ok(spec) = std::env::var("FOOTNOTE_SCALE_ONLY") {
            let (scale_str, mode_str) = spec
                .split_once(':')
                .context("FOOTNOTE_SCALE_ONLY must be <N>:<plaintext|encrypted>")?;
            let target_n: usize = scale_str
                .parse()
                .with_context(|| format!("invalid scale {scale_str:?}"))?;
            let mode = StorageMode::parse(mode_str)?;
            let cell = run_single_cell(&ds, target_n, mode, CellProfile::BENCH)?;
            if let Ok(out_path) = std::env::var("FOOTNOTE_CELL_OUT") {
                let p = PathBuf::from(out_path);
                if let Some(parent) = p.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&p, serde_json::to_string_pretty(&cell)?)?;
            } else {
                println!("{}", serde_json::to_string_pretty(&cell)?);
            }
            return Ok(());
        }

        let exe = std::env::current_exe().context("resolve current test binary")?;
        let work_dir = tempfile::tempdir().context("create cell output tempdir")?;
        let mut cells = Vec::with_capacity(SCALES.len() * 2);

        for scale in SCALES {
            for mode in [StorageMode::Plaintext, StorageMode::Encrypted] {
                let out_path = work_dir
                    .path()
                    .join(format!("cell-{scale}-{}.json", mode.as_str()));
                let spec = format!("{scale}:{}", mode.as_str());
                eprintln!("[#736] running isolated cell {spec}...");
                let status = Command::new(&exe)
                    .args([
                        "--exact",
                        "scale_baseline_bench::bench_memory_scale_baselines_736",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env("FOOTNOTE_RUN_BENCHES", "1")
                    .env("FOOTNOTE_SCALE_ONLY", &spec)
                    .env("FOOTNOTE_CELL_OUT", &out_path)
                    .status()
                    .with_context(|| format!("spawn isolated cell {spec}"))?;
                ensure!(status.success(), "cell {spec} exited with {status}");
                let bytes = fs::read(&out_path)
                    .with_context(|| format!("read cell output {}", out_path.display()))?;
                let cell: Value = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse cell output {}", out_path.display()))?;
                cells.push(cell);
            }
        }

        let (cpu_model, cpu_cores) = cpu_info();
        let build_profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let combined = json!({
            "schema_version": 1,
            "issue": 736,
            "preregistration_commit": git_head_sha(),
            "build_profile": build_profile,
            "retrieval_mode": "lexical",
            "hardware": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "cpu_model": cpu_model,
                "cpu_cores": cpu_cores,
            },
            "reproducible_command": "FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked --features encryption -p footnote-memory --test memory_crate_suite scale_baseline_bench::bench_memory_scale_baselines_736 -- --ignored --nocapture",
            "dataset_id": ds.dataset_id,
            "dataset_sha256": ds.sha256,
            "utc_timestamp": utc_timestamp_iso(),
            "cells": cells,
        });

        let out_path = std::env::var("FOOTNOTE_BENCH_OUT")
            .map(PathBuf::from)
            .unwrap_or_else(|_| repo_root().join("docs/benchmarks/memory-scale-baseline.json"));
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(&out_path, serde_json::to_string_pretty(&combined)?)?;
        eprintln!(
            "[#736] wrote combined receipt to {}\n\n{}",
            out_path.display(),
            format_summary_table(
                combined["cells"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            )
        );
        Ok(())
    }
}
