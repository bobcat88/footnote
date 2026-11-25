//! Offline deterministic verification and baseline evaluation for the frozen
//! French & FR/EN code-switching memory recall set (Issue #81).
//!
//! Safety: every test uses an isolated `tempfile::TempDir` SQLite database and never
//! writes to `%LOCALAPPDATA%\footnote`.

#![cfg(feature = "memory")]

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

const DATASET_REL: &str = "bench/datasets/fr_en_memory_eval_v1.json";
const MANIFEST_REL: &str = "bench/datasets/fr_en_memory_eval_v1.sha256.json";
const BATCH_SIZE: usize = 50;
const TOP_K: usize = 10;

#[derive(Debug, Deserialize)]
struct Manifest {
    schema_version: u32,
    dataset_id: String,
    file: String,
    sha256: String,
    bytes: usize,
    counts: DatasetSummary,
}

#[derive(Debug, Deserialize)]
struct DatasetSummary {
    total_memories: usize,
    active_in_scope_memories: usize,
    superseded_memories: usize,
    out_of_scope_memories: usize,
    total_queries: usize,
    answerable_queries: usize,
    abstention_queries: usize,
    query_categories: BTreeMap<String, usize>,
}

#[derive(Debug, Deserialize)]
struct Dataset {
    schema_version: u32,
    dataset_id: String,
    default_project: String,
    summary: DatasetSummary,
    memories: Vec<MemoryItem>,
    queries: Vec<EvalQuery>,
}

#[derive(Debug, Deserialize)]
struct MemoryItem {
    id: String,
    text: String,
    kind: String,
    scope: String,
    observed_at: String,
    language: String,
    source_grounding: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    code: Vec<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    supersedes_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EvalQuery {
    id: String,
    query: String,
    project: String,
    category: String,
    expect_abstain: bool,
    relevant: BTreeMap<String, u32>,
    rationale: String,
}

struct Hit {
    mem_id: String,
    dense_cosine: Option<f64>,
}

struct EvalReport {
    any_at_1: f64,
    any_at_5: f64,
    all_at_5: f64,
    any_at_10: f64,
    all_at_10: f64,
    ndcg_at_10: f64,
    mrr_at_10: f64,
    abstain_raw: f64,
    scope_leaks: usize,
    superseded_leaks: usize,
    rankings_sha256: String,
    by_category: BTreeMap<String, (usize, f64, f64, f64, f64)>,
    cos_auroc: Option<f64>,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn load_verified_dataset() -> (Dataset, Manifest) {
    let root = repo_root();
    let manifest_raw = std::fs::read_to_string(root.join(MANIFEST_REL))
        .expect("read fr_en_memory_eval_v1.sha256.json");
    let manifest: Manifest =
        serde_json::from_str(&manifest_raw).expect("parse fr_en_memory_eval_v1.sha256.json");

    let dataset_bytes =
        std::fs::read(root.join(DATASET_REL)).expect("read fr_en_memory_eval_v1.json");
    let actual_sha = sha256_hex(&dataset_bytes);
    assert_eq!(
        actual_sha, manifest.sha256,
        "frozen dataset SHA-256 mismatch: expected {}, got {}",
        manifest.sha256, actual_sha
    );
    assert_eq!(
        dataset_bytes.len(),
        manifest.bytes,
        "frozen dataset byte length mismatch"
    );

    let dataset: Dataset =
        serde_json::from_slice(&dataset_bytes).expect("parse fr_en_memory_eval_v1.json");
    assert_eq!(dataset.schema_version, 1);
    assert_eq!(manifest.schema_version, 1);
    assert_eq!(dataset.dataset_id, manifest.dataset_id);
    assert_eq!(manifest.file, "fr_en_memory_eval_v1.json");
    (dataset, manifest)
}

fn build_isolated_db(
    dataset: &Dataset,
    models: &[PathBuf],
) -> (
    tempfile::TempDir,
    rusqlite::Connection,
    HashMap<i64, String>,
) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let db_path = dir.path().join("memory.db");
    let mut conn = footnote_search::store::open(&db_path, true).expect("open temp memory db");

    let base_items: Vec<&MemoryItem> = dataset
        .memories
        .iter()
        .filter(|m| m.supersedes_id.is_none())
        .collect();
    let superseding_items: Vec<&MemoryItem> = dataset
        .memories
        .iter()
        .filter(|m| m.supersedes_id.is_some())
        .collect();

    let mut mem_to_chunk: HashMap<String, i64> = HashMap::new();
    let mut chunk_to_mem: HashMap<i64, String> = HashMap::new();

    let mut ingest = |items: &[&MemoryItem], resolve_supersedes: bool| {
        for chunk in items.chunks(BATCH_SIZE) {
            let payload: Vec<Value> = chunk
                .iter()
                .map(|m| {
                    let mut obj = json!({
                        "text": m.text,
                        "kind": m.kind,
                        "scope": m.scope,
                        "observed_at": m.observed_at,
                    });
                    if !m.tags.is_empty() {
                        obj["tags"] = json!(m.tags);
                    }
                    if !m.code.is_empty() {
                        obj["code"] = json!(m.code);
                    }
                    if let Some(ref sess) = m.session {
                        obj["session"] = json!(sess);
                    }
                    if resolve_supersedes && let Some(ref sup_id) = m.supersedes_id {
                        let old_cid = mem_to_chunk
                            .get(sup_id)
                            .unwrap_or_else(|| panic!("missing superseded id {sup_id}"));
                        obj["supersedes"] = json!(old_cid);
                    }
                    obj
                })
                .collect();
            let res = footnote_memory::remember(&mut conn, &Value::Array(payload), &[], "cli")
                .expect("remember batch");
            let stored = res["stored"].as_array().expect("stored array");
            assert_eq!(stored.len(), chunk.len(), "all items must be stored");
            for (m, row) in chunk.iter().zip(stored.iter()) {
                let cid = row["id"].as_i64().expect("chunk id");
                mem_to_chunk.insert(m.id.clone(), cid);
                chunk_to_mem.insert(cid, m.id.clone());
            }
        }
    };

    ingest(&base_items, false);
    ingest(&superseding_items, true);

    if !models.is_empty() {
        footnote_search::semantic::rebuild(&mut conn, models).expect("rebuild embeddings");
    }

    (dir, conn, chunk_to_mem)
}

fn dcg(gains: &[f64]) -> f64 {
    gains
        .iter()
        .enumerate()
        .map(|(i, &g)| g / ((i + 2) as f64).log2())
        .sum()
}

fn ndcg_at_k(ranking: &[String], qrels: &BTreeMap<String, u32>, k: usize) -> f64 {
    let gains: Vec<f64> = ranking
        .iter()
        .take(k)
        .map(|d| f64::from(*qrels.get(d).unwrap_or(&0)))
        .collect();
    let mut ideal: Vec<f64> = qrels
        .values()
        .copied()
        .filter(|&g| g > 0)
        .map(f64::from)
        .collect();
    ideal.sort_by(|a, b| b.total_cmp(a));
    ideal.truncate(k);
    dcg(&gains) / dcg(&ideal)
}

fn mrr_at_k(ranking: &[String], qrels: &BTreeMap<String, u32>, k: usize) -> f64 {
    for (idx, d) in ranking.iter().take(k).enumerate() {
        if qrels.get(d).copied().unwrap_or(0) > 0 {
            return 1.0 / (idx + 1) as f64;
        }
    }
    0.0
}

fn any_all_at_k(ranking: &[String], qrels: &BTreeMap<String, u32>, k: usize) -> (f64, f64) {
    let pos: HashSet<&str> = qrels
        .iter()
        .filter_map(|(k, &v)| (v > 0).then_some(k.as_str()))
        .collect();
    let top: HashSet<&str> = ranking.iter().take(k).map(String::as_str).collect();
    let hits = pos.iter().filter(|d| top.contains(**d)).count();
    (
        if hits > 0 { 1.0 } else { 0.0 },
        if hits == pos.len() { 1.0 } else { 0.0 },
    )
}

fn compute_auroc(pos: &[f64], neg: &[f64]) -> Option<f64> {
    if pos.is_empty() || neg.is_empty() {
        return None;
    }
    let mut wins = 0.0;
    for &p in pos {
        for &n in neg {
            if p > n {
                wins += 1.0;
            } else if (p - n).abs() < f64::EPSILON {
                wins += 0.5;
            }
        }
    }
    Some(wins / (pos.len() * neg.len()) as f64)
}

fn run_eval_pass(
    conn: &rusqlite::Connection,
    dataset: &Dataset,
    chunk_to_mem: &HashMap<i64, String>,
    models: &[PathBuf],
) -> EvalReport {
    let mem_by_id: HashMap<&str, &MemoryItem> = dataset
        .memories
        .iter()
        .map(|m| (m.id.as_str(), m))
        .collect();
    let superseded: HashSet<&str> = dataset
        .memories
        .iter()
        .filter_map(|m| m.supersedes_id.as_deref())
        .collect();

    let mut preds: BTreeMap<String, Vec<Hit>> = BTreeMap::new();
    for q in &dataset.queries {
        let res = footnote_memory::recall(conn, &q.query, Some(&q.project), TOP_K, models, &[])
            .expect("recall query");
        let hits: Vec<Hit> = res["memories"]
            .as_array()
            .expect("memories array")
            .iter()
            .map(|m| {
                let cid = m["id"].as_i64().expect("memory id");
                let mem_id = chunk_to_mem
                    .get(&cid)
                    .unwrap_or_else(|| panic!("unknown chunk id {cid}"))
                    .clone();
                Hit {
                    mem_id,
                    dense_cosine: m["dense_cosine"].as_f64(),
                }
            })
            .collect();
        preds.insert(q.id.clone(), hits);
    }

    let compact: BTreeMap<&str, Vec<&str>> = preds
        .iter()
        .map(|(k, hits)| (k.as_str(), hits.iter().map(|h| h.mem_id.as_str()).collect()))
        .collect();
    let rankings_sha256 = sha256_hex(
        serde_json::to_string(&compact)
            .expect("serialize rankings")
            .as_bytes(),
    );

    let mut scope_leaks = 0usize;
    let mut superseded_leaks = 0usize;
    let mut ans_count = 0usize;
    let mut abs_count = 0usize;
    let mut abstain_raw_hits = 0usize;

    let (mut s_a1, mut s_a5, mut s_all5, mut s_a10, mut s_all10, mut s_ndcg, mut s_mrr) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let mut cat_acc: BTreeMap<String, (usize, f64, f64, f64, f64)> = BTreeMap::new();
    let mut pos_cos = Vec::new();
    let mut neg_cos = Vec::new();

    for q in &dataset.queries {
        let hits = &preds[&q.id];
        let ranking: Vec<String> = hits.iter().map(|h| h.mem_id.clone()).collect();
        if hits.iter().any(|h| {
            let scope = mem_by_id[h.mem_id.as_str()].scope.as_str();
            scope != "global" && scope != q.project
        }) {
            scope_leaks += 1;
        }
        if hits.iter().any(|h| superseded.contains(h.mem_id.as_str())) {
            superseded_leaks += 1;
        }

        if q.expect_abstain {
            abs_count += 1;
            if hits.is_empty() {
                abstain_raw_hits += 1;
            }
            if let Some(c) = hits.first().and_then(|h| h.dense_cosine) {
                neg_cos.push(c);
            }
        } else {
            ans_count += 1;
            let (a1, _) = any_all_at_k(&ranking, &q.relevant, 1);
            let (a5, all5) = any_all_at_k(&ranking, &q.relevant, 5);
            let (a10, all10) = any_all_at_k(&ranking, &q.relevant, 10);
            let nd = ndcg_at_k(&ranking, &q.relevant, 10);
            let mr = mrr_at_k(&ranking, &q.relevant, 10);
            s_a1 += a1;
            s_a5 += a5;
            s_all5 += all5;
            s_a10 += a10;
            s_all10 += all10;
            s_ndcg += nd;
            s_mrr += mr;
            let entry = cat_acc.entry(q.category.clone()).or_default();
            entry.0 += 1;
            entry.1 += a1;
            entry.2 += a5;
            entry.3 += all5;
            entry.4 += nd;
            if let Some(c) = hits.first().and_then(|h| h.dense_cosine) {
                pos_cos.push(c);
            }
        }
    }

    let by_category = cat_acc
        .into_iter()
        .map(|(cat, (n, a1, a5, all5, nd))| {
            let nf = n as f64;
            (cat, (n, a1 / nf, a5 / nf, all5 / nf, nd / nf))
        })
        .collect();

    let ans_f = ans_count as f64;
    EvalReport {
        any_at_1: s_a1 / ans_f,
        any_at_5: s_a5 / ans_f,
        all_at_5: s_all5 / ans_f,
        any_at_10: s_a10 / ans_f,
        all_at_10: s_all10 / ans_f,
        ndcg_at_10: s_ndcg / ans_f,
        mrr_at_10: s_mrr / ans_f,
        abstain_raw: abstain_raw_hits as f64 / abs_count as f64,
        scope_leaks,
        superseded_leaks,
        rankings_sha256,
        by_category,
        cos_auroc: compute_auroc(&pos_cos, &neg_cos),
    }
}

fn find_readonly_default_models() -> Vec<PathBuf> {
    let mut bases = vec![repo_root().join("artifacts/models")];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        bases.push(Path::new(&local).join("footnote").join("models"));
    }
    for base in bases {
        let m1 = base.join("bekko-a8m");
        let m2 = base.join("gte-small");
        if m1.join("manifest.json").is_file() && m2.join("manifest.json").is_file() {
            return vec![m1, m2];
        }
    }
    Vec::new()
}

#[test]
fn frozen_dataset_matches_sha256_pin_and_schema_invariants() {
    let (dataset, manifest) = load_verified_dataset();

    assert!((100..=200).contains(&dataset.queries.len()));
    assert_eq!(dataset.queries.len(), dataset.summary.total_queries);
    assert_eq!(dataset.queries.len(), manifest.counts.total_queries);
    assert_eq!(dataset.memories.len(), dataset.summary.total_memories);
    assert_eq!(dataset.memories.len(), manifest.counts.total_memories);

    let mut mem_by_id: HashMap<&str, &MemoryItem> = HashMap::new();
    for m in &dataset.memories {
        assert!(mem_by_id.insert(m.id.as_str(), m).is_none(), "dup {}", m.id);
        assert!(!m.text.contains('\u{FFFD}'), "U+FFFD in {}", m.id);
        assert!(m.text.len() <= 2000, "memory {} exceeds 2000 chars", m.id);
        assert!(!m.source_grounding.trim().is_empty());
        assert!(matches!(
            m.kind.as_str(),
            "fact" | "fix" | "preference" | "session"
        ));
    }

    let superseded: HashSet<&str> = dataset
        .memories
        .iter()
        .filter_map(|m| m.supersedes_id.as_deref())
        .collect();
    assert_eq!(superseded.len(), dataset.summary.superseded_memories);
    for &sid in &superseded {
        assert!(mem_by_id.contains_key(sid), "unknown supersedes_id {sid}");
    }

    let active_in_scope = dataset
        .memories
        .iter()
        .filter(|m| {
            !superseded.contains(m.id.as_str())
                && (m.scope == "global" || m.scope == dataset.default_project)
        })
        .count();
    assert_eq!(active_in_scope, dataset.summary.active_in_scope_memories);

    let out_of_scope = dataset
        .memories
        .iter()
        .filter(|m| m.scope != "global" && m.scope != dataset.default_project)
        .count();
    assert_eq!(out_of_scope, dataset.summary.out_of_scope_memories);

    let mut seen_q = HashSet::new();
    let mut answerable = 0usize;
    let mut abstention = 0usize;
    let mut fr_diacritic_queries = 0usize;
    let mut cat_counts: BTreeMap<String, usize> = BTreeMap::new();

    for q in &dataset.queries {
        assert!(seen_q.insert(q.id.as_str()), "dup query {}", q.id);
        assert!(!q.query.contains('\u{FFFD}'), "U+FFFD in {}", q.id);
        assert!(!q.rationale.trim().is_empty());
        if q.query.chars().any(|c| "éèêëàâçîïôùûüœÉÈÊÀÇÔ".contains(c)) {
            fr_diacritic_queries += 1;
        }
        *cat_counts.entry(q.category.clone()).or_default() += 1;

        if q.expect_abstain {
            abstention += 1;
            assert!(
                q.relevant.is_empty(),
                "abstention query {} must have empty relevant map",
                q.id
            );
        } else {
            answerable += 1;
            assert!(!q.relevant.is_empty(), "query {} missing qrels", q.id);
            for (mid, &grade) in &q.relevant {
                let target = mem_by_id
                    .get(mid.as_str())
                    .unwrap_or_else(|| panic!("query {} references unknown {}", q.id, mid));
                assert!(
                    !superseded.contains(mid.as_str()),
                    "query {} targets superseded {}",
                    q.id,
                    mid
                );
                assert!(
                    target.scope == "global" || target.scope == q.project,
                    "query {} targets out-of-scope {}",
                    q.id,
                    mid
                );
                assert!(matches!(grade, 1 | 2));
                if q.category == "fr_cross_lingual_en_mem" {
                    assert_eq!(target.language, "en");
                }
            }
            if q.category == "fr_en_multi_hop" {
                assert!(q.relevant.len() >= 2);
            }
        }
    }

    assert_eq!(answerable, dataset.summary.answerable_queries);
    assert_eq!(abstention, dataset.summary.abstention_queries);
    assert_eq!(cat_counts, dataset.summary.query_categories);
    assert!(
        fr_diacritic_queries >= 100,
        "expected rich French diacritics across dataset, got {fr_diacritic_queries}"
    );
}

#[test]
fn offline_lexical_baseline_is_deterministic_and_leak_free() {
    let (dataset, _manifest) = load_verified_dataset();
    let (_dir, conn, chunk_to_mem) = build_isolated_db(&dataset, &[]);

    let pass1 = run_eval_pass(&conn, &dataset, &chunk_to_mem, &[]);
    let pass2 = run_eval_pass(&conn, &dataset, &chunk_to_mem, &[]);

    assert_eq!(
        pass1.rankings_sha256, pass2.rankings_sha256,
        "lexical recall rankings must be 100% deterministic across passes"
    );
    assert_eq!(
        pass1.scope_leaks, 0,
        "out-of-scope memories (northwind/atlas) must never leak into footnote recall"
    );
    assert_eq!(
        pass1.superseded_leaks, 0,
        "superseded historical memories must never leak into active recall"
    );
    assert!(
        pass1.any_at_5 > 0.50 && pass1.ndcg_at_10 > 0.40,
        "unexpected lexical baseline collapse: any@5={:.4}, ndcg@10={:.4}",
        pass1.any_at_5,
        pass1.ndcg_at_10
    );
}

#[test]
#[ignore = "prints full lexical + optional hybrid baseline report; run with --ignored --nocapture"]
fn fr_en_memory_eval_baseline_report() {
    let (dataset, manifest) = load_verified_dataset();
    eprintln!(
        "Dataset: {} (sha256={}, memories={}, queries={})",
        manifest.dataset_id,
        manifest.sha256,
        dataset.memories.len(),
        dataset.queries.len()
    );

    let (_lex_dir, lex_conn, lex_map) = build_isolated_db(&dataset, &[]);
    let lex = run_eval_pass(&lex_conn, &dataset, &lex_map, &[]);
    eprintln!(
        "[lexical] any@1={:.4} any@5={:.4} all@5={:.4} any@10={:.4} all@10={:.4} ndcg@10={:.4} mrr@10={:.4} abstain_raw={:.4} scope_leaks={} sup_leaks={}",
        lex.any_at_1,
        lex.any_at_5,
        lex.all_at_5,
        lex.any_at_10,
        lex.all_at_10,
        lex.ndcg_at_10,
        lex.mrr_at_10,
        lex.abstain_raw,
        lex.scope_leaks,
        lex.superseded_leaks,
    );
    for (cat, (n, a1, a5, all5, nd)) in &lex.by_category {
        eprintln!(
            "  [lexical/{cat}] n={n} any@1={a1:.4} any@5={a5:.4} all@5={all5:.4} ndcg@10={nd:.4}"
        );
    }

    let models = find_readonly_default_models();
    if models.is_empty() {
        eprintln!("[hybrid] skipped (local bekko-a8m + gte-small not found)");
        return;
    }
    let (_hyb_dir, hyb_conn, hyb_map) = build_isolated_db(&dataset, &models);
    let hyb = run_eval_pass(&hyb_conn, &dataset, &hyb_map, &models);
    eprintln!(
        "[hybrid ] any@1={:.4} any@5={:.4} all@5={:.4} any@10={:.4} all@10={:.4} ndcg@10={:.4} mrr@10={:.4} abstain_raw={:.4} cos_auroc={:?} scope_leaks={} sup_leaks={}",
        hyb.any_at_1,
        hyb.any_at_5,
        hyb.all_at_5,
        hyb.any_at_10,
        hyb.all_at_10,
        hyb.ndcg_at_10,
        hyb.mrr_at_10,
        hyb.abstain_raw,
        hyb.cos_auroc,
        hyb.scope_leaks,
        hyb.superseded_leaks,
    );
    for (cat, (n, a1, a5, all5, nd)) in &hyb.by_category {
        eprintln!(
            "  [hybrid /{cat}] n={n} any@1={a1:.4} any@5={a5:.4} all@5={all5:.4} ndcg@10={nd:.4}"
        );
    }
}
