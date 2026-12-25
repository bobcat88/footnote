use crate::{common, support};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

const MINILM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/artifacts/models/minilm");
const E5: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/artifacts/models/e5-small");
const RECIPE: &str = "d69ec768e02c6700472d7d8fed979fa67f576b276f939eee792a9d392ecfcccb";

fn run_json(db: &Path, args: &[&str]) -> Value {
    let output = common::cli_cmd_for_db(db)
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&output).unwrap()
}

fn run_err(db: &Path, args: &[&str]) -> String {
    let output = common::cli_cmd_for_db(db)
        .args(args)
        .assert()
        .failure()
        .get_output()
        .clone();
    if let Ok(v) = serde_json::from_slice::<Value>(&output.stdout)
        && let Some(msg) = v["error"].as_str()
    {
        return msg.to_string();
    }
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn make_synthetic_model(dir: &Path, name: &str, dim: usize) -> PathBuf {
    let m = dir.join(name);
    fs::create_dir_all(&m).unwrap();
    let manifest = serde_json::json!({
        "runtime": "onnx",
        "dimension": dim,
        "pooling": "mean",
        "query_prefix": format!("{name}: "),
        "passage_prefix": "",
        "max_length": 512,
    });
    fs::write(m.join("manifest.json"), manifest.to_string()).unwrap();
    m
}

fn seed_corpus_db(db: &Path) -> i64 {
    let c = footnote_search::store::open(db, true).unwrap();
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'notes','wal.md','sha-wal',1,'indexed','md')",
        [],
    )
    .unwrap();
    footnote_search::store::add_chunk(
        &c,
        1,
        "WAL",
        None,
        1,
        "SQLite write-ahead logging lets readers and writers run concurrently.",
        "WAL",
    )
    .unwrap();
    c.query_row("SELECT id FROM chunks WHERE source_id=1", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn strict_hybrid_rejects_lexical_mode_empty_models_zero_vectors_and_mixed_ensemble() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("strict.db");
    let chunk_id = seed_corpus_db(&db);
    let model_a = make_synthetic_model(t.path(), "model-a", 384);
    let model_b = make_synthetic_model(t.path(), "model-b", 384);
    let model_a_str = model_a.to_str().unwrap();
    let model_b_str = model_b.to_str().unwrap();

    // 1. --strict-hybrid combined with --mode lexical exits non-zero.
    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "lexical",
            "--strict-hybrid",
        ],
    );
    assert!(
        err.contains("--strict-hybrid") && err.contains("--mode lexical"),
        "unexpected error: {err}"
    );

    // 2. --strict-hybrid in auto mode with no installed/embedded models exits non-zero.
    let err = run_err(&db, &["search", "write-ahead", "--strict-hybrid"]);
    assert!(
        err.contains("strict hybrid") || err.contains("rebuild-embeddings"),
        "unexpected error: {err}"
    );

    // 3. Never-embedded DB fails --strict-hybrid naming the model.
    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            model_a_str,
        ],
    );
    assert!(
        err.contains(model_a_str) && err.contains("found 0"),
        "never-embedded error should name model-a: {err}"
    );

    // 4. Model row present in embedding_models, but vectors deleted (0 rows in embeddings):
    // non-strict succeeds with lexical_fallback=true; --strict-hybrid fails naming the model.
    let (id_a, manifest_a) = footnote_search::semantic::identity(&model_a).unwrap();
    let (id_b, manifest_b) = footnote_search::semantic::identity(&model_b).unwrap();
    {
        let c = Connection::open(&db).unwrap();
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,?3,384)",
            params![id_a, manifest_a, RECIPE],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,?3,384)",
            params![id_b, manifest_b, RECIPE],
        )
        .unwrap();
    }

    let non_strict = run_json(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--model",
            model_a_str,
        ],
    );
    assert_eq!(non_strict["mode"], "hybrid_cc");
    assert_eq!(non_strict["dense_strategy"], "empty_skip");
    assert_eq!(non_strict["with_vectors"], 0);
    assert_eq!(non_strict["lexical_fallback"], true);
    assert!(!non_strict["results"].as_array().unwrap().is_empty());

    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            model_a_str,
        ],
    );
    assert!(
        err.contains(model_a_str) && err.contains("found 0"),
        "deleted-vector error should name model-a: {err}"
    );

    // 5. Mixed 2-model ensemble: model_a has a live vector, model_b has 0 live vectors.
    // --strict-hybrid must check each model individually and fail naming model_b.
    {
        let c = Connection::open(&db).unwrap();
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',?2,'sig',X'0000803f01')",
            params![id_a, chunk_id],
        )
        .unwrap();
    }
    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            model_a_str,
            "--model",
            model_b_str,
        ],
    );
    assert!(
        err.contains(model_b_str) && err.contains("found 0"),
        "mixed ensemble error must name empty model-b: {err}"
    );

    // 6. Orphan-only vectors (source superseded): model_a has 0 live vectors -> fails strict.
    {
        let c = Connection::open(&db).unwrap();
        c.execute("UPDATE sources SET status='superseded' WHERE id=1", [])
            .unwrap();
    }
    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            model_a_str,
        ],
    );
    assert!(
        err.contains(model_a_str) && err.contains("found 0"),
        "orphan-only vectors must fail strict hybrid: {err}"
    );
}

#[test]
fn strict_hybrid_succeeds_on_populated_db_and_exposes_metadata() {
    if !support::model("minilm") {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("populated.db");
    seed_corpus_db(&db);

    // Never-embedded real model fails strict hybrid.
    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            MINILM,
        ],
    );
    assert!(
        err.contains(MINILM) && err.contains("found 0"),
        "expected missing vectors error for minilm: {err}"
    );

    // After rebuild-embeddings, --strict-hybrid succeeds with lexical_fallback=false.
    let rebuilt = run_json(&db, &["rebuild-embeddings", "--model", MINILM]);
    assert_eq!(rebuilt["embedded"], 1);
    let ok = run_json(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            MINILM,
            "--limit",
            "1",
        ],
    );
    assert_eq!(ok["mode"], "hybrid_cc");
    assert_eq!(ok["strategy"], "exact_int8_scan");
    assert_eq!(ok["dense_strategy"], "exact_int8_scan");
    assert_eq!(ok["lexical_fallback"], false);
    assert!(ok["with_vectors"].as_u64().unwrap() >= 1);

    // Deleting embeddings rows breaks --strict-hybrid while default non-strict falls back cleanly.
    {
        let c = Connection::open(&db).unwrap();
        c.execute("DELETE FROM embeddings", []).unwrap();
    }
    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            MINILM,
        ],
    );
    assert!(
        err.contains(MINILM) && err.contains("found 0"),
        "expected zero-vector error after DELETE FROM embeddings: {err}"
    );
    let fallback = run_json(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--model",
            MINILM,
        ],
    );
    assert_eq!(fallback["mode"], "hybrid_cc");
    assert_eq!(fallback["dense_strategy"], "empty_skip");
    assert_eq!(fallback["with_vectors"], 0);
    assert_eq!(fallback["lexical_fallback"], true);
}

#[test]
fn strict_hybrid_two_model_ensemble_requires_both_models_populated() {
    if !(support::model("minilm") && support::model("e5-small")) {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("ensemble.db");
    seed_corpus_db(&db);

    // Only minilm is embedded; e5-small has zero live vectors -> strict fails naming e5-small.
    run_json(&db, &["rebuild-embeddings", "--model", MINILM]);
    let err = run_err(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            MINILM,
            "--model",
            E5,
        ],
    );
    assert!(
        err.contains(E5) && err.contains("found 0"),
        "mixed ensemble must fail naming e5-small: {err}"
    );

    // After embedding both models, strict hybrid succeeds with lexical_fallback=false.
    run_json(
        &db,
        &["rebuild-embeddings", "--model", MINILM, "--model", E5],
    );
    let ok = run_json(
        &db,
        &[
            "search",
            "write-ahead",
            "--mode",
            "hybrid",
            "--strict-hybrid",
            "--model",
            MINILM,
            "--model",
            E5,
            "--limit",
            "1",
        ],
    );
    assert_eq!(ok["mode"], "hybrid_cc");
    assert_eq!(ok["dense_strategy"], "exact_int8_scan");
    assert_eq!(ok["lexical_fallback"], false);
    assert!(ok["with_vectors"].as_u64().unwrap() >= 1);
}

#[cfg(feature = "memory")]
#[test]
fn memory_recall_exposes_dense_usage_on_fallback_and_populated_db() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("memory.db");
    let input = serde_json::json!([
        {"scope": "alpha", "kind": "fact", "observed_at": "2026-12-01", "text": "Write-ahead logging checkpoint details for SQLite."}
    ]);
    common::cli_cmd_for_db(&db)
        .args(["remember"])
        .write_stdin(input.to_string())
        .assert()
        .success();

    // Synthetic model registered in embedding_models with 0 vectors -> lexical_fallback=true.
    let synth = make_synthetic_model(t.path(), "synth-mem", 384);
    let (id, manifest) = footnote_search::semantic::identity(&synth).unwrap();
    {
        let c = Connection::open(&db).unwrap();
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,?3,384)",
            params![id, manifest, RECIPE],
        )
        .unwrap();
    }
    let fallback = run_json(
        &db,
        &[
            "memory-recall",
            "write-ahead checkpoint",
            "--project",
            "alpha",
            "--model",
            synth.to_str().unwrap(),
        ],
    );
    assert_eq!(fallback["mode"], "hybrid_cc");
    assert_eq!(fallback["dense_strategy"], "empty_skip");
    assert_eq!(fallback["with_vectors"], 0);
    assert_eq!(fallback["lexical_fallback"], true);
    assert!(!fallback["memories"].as_array().unwrap().is_empty());

    // When minilm is installed, populated memory recall reports with_vectors >= 1 and lexical_fallback=false.
    if support::model("minilm") {
        run_json(&db, &["rebuild-embeddings", "--model", MINILM]);
        let populated = run_json(
            &db,
            &[
                "memory-recall",
                "write-ahead checkpoint",
                "--project",
                "alpha",
                "--model",
                MINILM,
            ],
        );
        assert_eq!(populated["mode"], "hybrid_cc");
        assert_eq!(populated["dense_strategy"], "exact_int8_scan");
        assert_eq!(populated["lexical_fallback"], false);
        assert!(populated["with_vectors"].as_u64().unwrap() >= 1);
    }
}
