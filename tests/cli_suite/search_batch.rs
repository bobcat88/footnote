//! Integration tests for `footnote search --batch -` (#1049).
use crate::{common, support};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const MINILM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/artifacts/models/minilm");

fn seed_db(path: &Path, docs: &[(&str, &str, &str)]) {
    let c = footnote_search::store::open(path, true).unwrap();
    for (idx, (doc_path, heading, text)) in docs.iter().enumerate() {
        let source_id = i64::try_from(idx + 1).unwrap();
        let sha = format!("sha-{source_id}");
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'notes',?2,?3,1,'indexed','md')",
            rusqlite::params![source_id, doc_path, sha],
        )
        .unwrap();
        footnote_search::store::add_chunk(&c, source_id, heading, None, 1, text, heading).unwrap();
    }
}

fn make_synthetic_model(dir: &Path, name: &str) -> PathBuf {
    let m = dir.join(name);
    fs::create_dir_all(&m).unwrap();
    let manifest = json!({
        "runtime": "onnx",
        "dimension": 384,
        "pooling": "mean",
        "query_prefix": format!("{name}: "),
        "passage_prefix": "",
        "max_length": 512,
    });
    fs::write(m.join("manifest.json"), manifest.to_string()).unwrap();
    m
}

fn run_batch_cmd(state: &Path, stdin: &str) -> std::process::Output {
    common::cli_cmd(state)
        .args(["search", "--batch", "-"])
        .write_stdin(stdin.to_string())
        .output()
        .unwrap()
}

fn parse_jsonl(bytes: &[u8]) -> Vec<Value> {
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad JSON line {l:?}: {e}")))
        .collect()
}

#[test]
fn multi_db_isolation_and_per_source_return_only_each_dbs_hits() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let db_alpha = t.path().join("alpha.db");
    let db_beta = t.path().join("beta.db");

    // Seed alpha with 2 chunks in the same source to exercise per_source too.
    let c = footnote_search::store::open(&db_alpha, true).unwrap();
    c.execute(
        "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'notes','alpha.md','sha-a',1,'indexed','md')",
        [],
    )
    .unwrap();
    footnote_search::store::add_chunk(
        &c,
        1,
        "Alpha WAL 1",
        None,
        1,
        "SQLite write-ahead logging checkpoint keeps quasarflux readers fast.",
        "Alpha WAL 1",
    )
    .unwrap();
    footnote_search::store::add_chunk(
        &c,
        1,
        "Alpha WAL 2",
        None,
        20,
        "Second chunk about write-ahead logging checkpoint in quasarflux.",
        "Alpha WAL 2",
    )
    .unwrap();
    drop(c);

    seed_db(
        &db_beta,
        &[(
            "beta.md",
            "Beta WAL",
            "SQLite write-ahead logging checkpoint enables nebulaquartz recovery.",
        )],
    );

    let stdin = format!(
        "{}\n\n   \n{}\n{}\n{}\n",
        json!({"db": db_alpha, "query": "write-ahead logging checkpoint", "mode": "lexical"}),
        json!({"db": db_beta, "query": "write-ahead logging checkpoint", "mode": "lexical"}),
        json!({"db": db_beta, "query": "quasarflux", "mode": "lexical"}),
        json!({"db": db_alpha, "query": "write-ahead logging checkpoint", "mode": "lexical", "per_source": 1, "limit": 5}),
    );

    let out = run_batch_cmd(&state, &stdin);
    assert!(
        out.status.success(),
        "stderr={} stdout={}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let lines = parse_jsonl(&out.stdout);
    assert_eq!(lines.len(), 4, "expected 4 response lines: {lines:?}");

    let alpha_hits = lines[0]["results"].as_array().unwrap();
    assert_eq!(alpha_hits.len(), 2, "{lines:?}");
    assert!(
        alpha_hits
            .iter()
            .all(|h| h["path"].as_str().unwrap().contains("alpha.md"))
    );
    assert!(!lines[0].to_string().contains("beta.md"));

    let beta_hits = lines[1]["results"].as_array().unwrap();
    assert_eq!(beta_hits.len(), 1, "{lines:?}");
    assert!(beta_hits[0]["path"].as_str().unwrap().contains("beta.md"));
    assert!(!lines[1].to_string().contains("alpha.md"));

    let cross_hits = lines[2]["results"].as_array().unwrap();
    assert!(
        cross_hits.is_empty(),
        "alpha token leaked into beta DB: {cross_hits:?}"
    );

    let capped_hits = lines[3]["results"].as_array().unwrap();
    assert_eq!(capped_hits.len(), 1, "per_source=1 must cap alpha.md hits");
}

#[test]
fn top_level_db_and_invalid_batch_cli_flags_fail() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let db = t.path().join("x.db");

    let out = common::cli_cmd(&state)
        .arg("--db")
        .arg(&db)
        .args(["search", "--batch", "-"])
        .write_stdin("")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v["error"].as_str().unwrap().contains("--db"),
        "unexpected error: {v}"
    );

    let bad_src = common::cli_cmd(&state)
        .args(["search", "--batch", "requests.jsonl"])
        .output()
        .unwrap();
    assert!(!bad_src.status.success());

    let no_query = common::cli_cmd(&state).args(["search"]).output().unwrap();
    assert!(!no_query.status.success());
}

#[test]
fn per_line_errors_emit_structured_json_continue_and_exit_one() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let valid_db = t.path().join("valid.db");
    seed_db(
        &valid_db,
        &[(
            "valid.md",
            "Valid",
            "Write-ahead logging survives subsequent lines.",
        )],
    );

    let missing_db = t.path().join("does-not-exist.db");

    // Mock encrypted personal store (memory.db + ready + key.id).
    let personal_dir = t.path().join("personal");
    fs::create_dir_all(&personal_dir).unwrap();
    let personal_db = personal_dir.join("memory.db");
    seed_db(&personal_db, &[("secret.md", "Secret", "personal note")]);
    fs::write(personal_dir.join("ready"), "1").unwrap();
    fs::write(personal_dir.join("key.id"), "test-key-id").unwrap();

    // Standalone mock encrypted file (non-SQLite header bytes).
    let mock_enc_db = t.path().join("mock_encrypted.db");
    let mut enc_bytes = vec![0xA5u8; 4096];
    enc_bytes[..16].copy_from_slice(b"MOCK-ENCRYPTED!\0");
    fs::write(&mock_enc_db, enc_bytes).unwrap();

    // Line 3: > 64 KiB line (70,000 bytes).
    let oversized = format!(
        "{{\"db\":{},\"query\":\"{}\"}}",
        serde_json::to_string(&valid_db).unwrap(),
        "x".repeat(70_000)
    );
    assert!(oversized.len() > 65_536);

    let stdin = [
        "{not valid json".to_string(),
        json!({"db": valid_db, "query": "wal", "unknown_field": true}).to_string(),
        oversized,
        json!({"db": valid_db, "query": "wal", "per_source": 0}).to_string(),
        json!({"db": valid_db, "query": "wal", "per_source": 21}).to_string(),
        json!({"db": valid_db, "query": "wal", "mode": "bogus"}).to_string(),
        json!({"db": missing_db, "query": "wal"}).to_string(),
        json!({"db": personal_db, "query": "wal"}).to_string(),
        json!({"db": mock_enc_db, "query": "wal"}).to_string(),
        String::new(), // Line 10: blank line skipped; must not shift line 11.
        json!({"db": valid_db, "query": "write-ahead logging", "mode": "lexical"}).to_string(),
    ]
    .join("\n")
        + "\n";

    let out = run_batch_cmd(&state, &stdin);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit code 1 when any line fails; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let lines = parse_jsonl(&out.stdout);
    assert_eq!(lines.len(), 10, "expected 9 errors + 1 success: {lines:?}");
    for (idx, expected_line) in (1..=9).enumerate() {
        assert_eq!(
            lines[idx]["line"], expected_line,
            "line entry: {}",
            lines[idx]
        );
        assert!(
            lines[idx]["error"].as_str().is_some_and(|s| !s.is_empty()),
            "missing error string on line {expected_line}: {}",
            lines[idx]
        );
    }
    assert!(
        lines[2]["error"].as_str().unwrap().contains("65536"),
        "oversized line error: {}",
        lines[2]
    );
    assert!(
        lines[3]["error"].as_str().unwrap().contains("per_source"),
        "per_source=0 error: {}",
        lines[3]
    );
    assert!(
        lines[4]["error"].as_str().unwrap().contains("per_source"),
        "per_source=21 error: {}",
        lines[4]
    );
    assert!(
        lines[7]["error"]
            .as_str()
            .unwrap()
            .contains("encrypted personal store"),
        "personal store refusal error: {}",
        lines[7]
    );

    // Line 11 (index 9) succeeded after all earlier errors.
    let ok_hits = lines[9]["results"].as_array().unwrap();
    assert_eq!(ok_hits.len(), 1, "expected valid hit: {}", lines[9]);
    assert!(ok_hits[0]["path"].as_str().unwrap().contains("valid.md"));
}

#[test]
fn strict_hybrid_in_batch_fails_on_empty_vectors_and_succeeds_on_populated_dbs() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let empty_db = t.path().join("empty_vec.db");
    seed_db(
        &empty_db,
        &[(
            "empty.md",
            "Empty",
            "Write-ahead logging without stored vectors.",
        )],
    );
    let synth_model = make_synthetic_model(t.path(), "synth-a");

    let fail_stdin = format!(
        "{}\n{}\n{}\n",
        json!({"db": empty_db, "query": "write-ahead", "mode": "lexical", "strict_hybrid": true}),
        json!({"db": empty_db, "query": "write-ahead", "strict_hybrid": true}),
        json!({"db": empty_db, "query": "write-ahead", "mode": "hybrid", "model": [synth_model], "strict_hybrid": true}),
    );
    let fail_out = run_batch_cmd(&state, &fail_stdin);
    assert_eq!(fail_out.status.code(), Some(1));
    let fail_lines = parse_jsonl(&fail_out.stdout);
    assert_eq!(fail_lines.len(), 3, "{fail_lines:?}");
    assert_eq!(fail_lines[0]["line"], 1);
    assert!(
        fail_lines[0]["error"]
            .as_str()
            .unwrap()
            .contains("--strict-hybrid")
    );
    assert_eq!(fail_lines[1]["line"], 2);
    assert!(
        fail_lines[1]["error"]
            .as_str()
            .unwrap()
            .contains("strict hybrid")
    );
    assert_eq!(fail_lines[2]["line"], 3);
    assert!(
        fail_lines[2]["error"].as_str().unwrap().contains("found 0"),
        "expected zero-vector error: {}",
        fail_lines[2]
    );

    if !support::model("minilm") {
        return;
    }

    let db1 = t.path().join("hybrid_one.db");
    let db2 = t.path().join("hybrid_two.db");
    seed_db(
        &db1,
        &[(
            "one.md",
            "One",
            "Write-ahead logging allows concurrent readers in corpus one.",
        )],
    );
    seed_db(
        &db2,
        &[(
            "two.md",
            "Two",
            "Write-ahead logging provides crash recovery in corpus two.",
        )],
    );
    let minilm = PathBuf::from(MINILM);
    for db in [&db1, &db2] {
        let mut c = footnote_search::store::open(db, true).unwrap();
        footnote_search::semantic::rebuild(&mut c, std::slice::from_ref(&minilm)).unwrap();
    }

    let alt_minilm = minilm.join(".");
    let ok_stdin = format!(
        "{}\n{}\n",
        json!({"db": db1, "query": "write-ahead logging", "mode": "hybrid", "model": [minilm], "strict_hybrid": true}),
        json!({"db": db2, "query": "write-ahead logging", "mode": "hybrid", "model": [alt_minilm], "strict_hybrid": true}),
    );
    let ok_out = run_batch_cmd(&state, &ok_stdin);
    assert!(
        ok_out.status.success(),
        "stderr={} stdout={}",
        String::from_utf8_lossy(&ok_out.stderr),
        String::from_utf8_lossy(&ok_out.stdout)
    );
    let ok_lines = parse_jsonl(&ok_out.stdout);
    assert_eq!(ok_lines.len(), 2, "{ok_lines:?}");
    for line in &ok_lines {
        assert_eq!(line["mode"], "hybrid_cc", "{line}");
        assert_eq!(line["lexical_fallback"], false, "{line}");
        assert!(line["with_vectors"].as_u64().unwrap_or(0) >= 1, "{line}");
    }
    assert!(
        ok_lines[0]["results"][0]["path"]
            .as_str()
            .unwrap()
            .contains("one.md")
    );
    assert!(
        ok_lines[1]["results"][0]["path"]
            .as_str()
            .unwrap()
            .contains("two.md")
    );
}
