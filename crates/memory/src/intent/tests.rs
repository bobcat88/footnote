// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use super::eval::{
    BucketMetrics, FROZEN_CORPUS, FROZEN_HELD_OUT_PROMPTS, PREREGISTERED_RULE,
    check_preregistered_rule, run_eval,
};
use super::{
    IntentRankingConfig, IntentRankingMode, QueryIntent, classify_intent, recall_with_intent,
    rerank_candidates,
};
use serde_json::{Value, json};
use std::path::PathBuf;

fn benchmark_json_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("benchmarks")
        .join("memory-741-query-intent.json")
}

fn strip_timing(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("timing");
    }
    v
}

#[test]
fn default_mode_is_baseline_unchanged_passthrough() {
    assert_eq!(
        IntentRankingMode::default(),
        IntentRankingMode::BaselineUnchanged
    );

    let dir = tempfile::tempdir().unwrap();
    let mut conn = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    crate::remember(
        &mut conn,
        &json!([
            {
                "kind": "fact",
                "scope": "boreal",
                "text": "boreal queue chose NATS JetStream instead of Kafka",
                "observed_at": "2026-11-10",
                "tags": ["queue", "decision"],
            },
            {
                "kind": "fix",
                "scope": "boreal",
                "text": "Fixed boreal queue consumer timeout error",
                "observed_at": "2026-11-18",
                "tags": ["queue", "fix"],
            }
        ]),
        &[],
        "test",
    )
    .unwrap();

    let raw = crate::recall(
        &conn,
        "why did boreal queue fail?",
        Some("boreal"),
        5,
        &[],
        &[],
    )
    .unwrap();
    let wrapped = recall_with_intent(
        &conn,
        "why did boreal queue fail?",
        Some("boreal"),
        5,
        &[],
        &[],
        IntentRankingMode::default(),
        &IntentRankingConfig::DEFAULT,
    )
    .unwrap();

    assert_eq!(wrapped.mode, IntentRankingMode::BaselineUnchanged);
    assert!(!wrapped.reranked);
    assert_eq!(wrapped.classification.intent, QueryIntent::Neutral);
    assert_eq!(wrapped.raw_recall, raw);
    assert_eq!(
        json!(wrapped.memories),
        raw["memories"],
        "baseline mode must return untouched crate::recall memories"
    );
}

#[test]
fn classifier_handles_en_and_fr_intents_with_explanations() {
    let cfg = IntentRankingConfig::DEFAULT;

    let cases = [
        (
            "why did we choose NATS instead of Kafka?",
            QueryIntent::Decision,
            "en:decision_why_did_we",
        ),
        (
            "pourquoi a-t-on choisi zstd au lieu de gzip ?",
            QueryIntent::Decision,
            "fr:decision_au_lieu_de",
        ),
        (
            "how did we fix the ECONNREFUSED crash?",
            QueryIntent::ErrorFix,
            "signal:error_code",
        ),
        (
            "comment corriger cette erreur plantage ?",
            QueryIntent::ErrorFix,
            "fr:error_comment_corriger",
        ),
        (
            "what is our naming convention for queue subjects?",
            QueryIntent::Preference,
            "en:pref_naming_convention",
        ),
        (
            "regle d'equipe: ne jamais ecraser un snapshot",
            QueryIntent::Preference,
            "fr:pref_ne_jamais",
        ),
        (
            "what changed in the previous session?",
            QueryIntent::History,
            "en:hist_previous_session",
        ),
        (
            "chronologie de la session anterieure",
            QueryIntent::History,
            "fr:hist_session_anterieure",
        ),
    ];

    for (query, want_intent, want_feature) in cases {
        let cls = classify_intent(query, &cfg);
        assert_eq!(cls.intent, want_intent, "query={query:?} cls={cls:?}");
        assert!(!cls.ambiguous, "query={query:?} should not be ambiguous");
        assert!(
            cls.confidence >= cfg.min_confidence,
            "query={query:?} confidence={} < min={}",
            cls.confidence,
            cfg.min_confidence
        );
        assert!(
            cls.matched_features
                .iter()
                .any(|f| f.feature == want_feature),
            "query={query:?} missing expected feature {want_feature:?} in {:?}",
            cls.matched_features
        );
        let j = cls.to_json();
        assert_eq!(j["intent"], want_intent.as_str());
        assert!(
            j["matched_features"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        );
    }
}

#[test]
fn ambiguous_and_mixed_prompts_fall_back_to_neutral_without_reranking() {
    let cfg = IntentRankingConfig::DEFAULT;
    let mixed = [
        "previous rule for boreal tls proxy",
        "historique et convention cobalt cache",
        "pourquoi cette erreur sur cobalt webhook ?",
        "decision and error on boreal queue",
    ];

    let candidates = vec![
        json!({"id": 1, "kind": "fact", "tags": ["decision"], "text": "alpha decision", "observed_at": "2026-11-01", "score": Value::Null}),
        json!({"id": 2, "kind": "fix", "tags": ["fix"], "text": "alpha fix error", "observed_at": "2026-11-02", "score": Value::Null}),
        json!({"id": 3, "kind": "preference", "tags": ["rule"], "text": "alpha rule", "observed_at": "2026-11-03", "score": Value::Null}),
    ];

    for query in mixed {
        let cls = classify_intent(query, &cfg);
        assert_eq!(
            cls.intent,
            QueryIntent::Neutral,
            "query={query:?} cls={cls:?}"
        );
        assert!(cls.ambiguous, "query={query:?} should be flagged ambiguous");
        assert!(
            !cls.matched_features.is_empty(),
            "ambiguous prompt should still explain competing matched features"
        );
        let (out, reranked, _) = rerank_candidates(&candidates, &cls, 3, &cfg);
        assert!(!reranked, "ambiguous prompt must not rerank");
        assert_eq!(
            out, candidates,
            "ambiguous prompt must preserve baseline order"
        );
    }

    // Document observed additive-scoring limitation (honestly reflected in the held-out eval):
    // two cues from one intent outscore a single competing cue while still exposing both intents
    // in `matched_features`.
    let skewed = classify_intent("why did the queue timeout crash?", &cfg);
    assert_eq!(skewed.intent, QueryIntent::ErrorFix);
    assert!(!skewed.ambiguous);
    assert!(
        skewed
            .matched_features
            .iter()
            .any(|f| f.intent == QueryIntent::Decision)
    );
    assert!(
        skewed
            .matched_features
            .iter()
            .any(|f| f.intent == QueryIntent::ErrorFix)
    );

    let empty = classify_intent("   ", &cfg);
    assert_eq!(empty.intent, QueryIntent::Neutral);
    assert!(!empty.ambiguous);
    assert_eq!(empty.confidence, 0.0);
    assert!(empty.matched_features.is_empty());

    let plain = classify_intent("boreal admin metrics port", &cfg);
    assert_eq!(plain.intent, QueryIntent::Neutral);
    assert!(!plain.ambiguous);
    assert!(plain.matched_features.is_empty());
}

#[test]
fn repeated_runs_produce_stable_labels_and_rankings() {
    let cfg = IntentRankingConfig::DEFAULT;
    let query = "how did we fix the queue timeout error?";
    let first_cls = classify_intent(query, &cfg);
    for _ in 0..5 {
        assert_eq!(classify_intent(query, &cfg), first_cls);
    }

    let candidates = vec![
        json!({"id": 10, "kind": "fact", "tags": ["queue"], "text": "queue architecture", "observed_at": "2026-11-01", "score": Value::Null}),
        json!({"id": 11, "kind": "fix", "tags": ["queue", "fix", "timeout"], "text": "fixed queue timeout error", "observed_at": "2026-11-05", "score": Value::Null}),
        json!({"id": 12, "kind": "session", "tags": ["queue", "session"], "text": "previous queue session", "observed_at": "2026-11-09", "score": Value::Null}),
    ];

    let (first_out, first_reranked, first_expl) =
        rerank_candidates(&candidates, &first_cls, 3, &cfg);
    assert!(first_reranked);
    assert_eq!(first_out[0]["id"], json!(11));
    for _ in 0..5 {
        let (out, reranked, expl) = rerank_candidates(&candidates, &first_cls, 3, &cfg);
        assert_eq!(reranked, first_reranked);
        assert_eq!(out, first_out);
        assert_eq!(expl, first_expl);
    }
}

#[test]
fn invalid_config_is_rejected() {
    let bad = IntentRankingConfig {
        min_confidence: 1.5,
        ..IntentRankingConfig::DEFAULT
    };
    assert!(bad.validate().is_err());

    let bad_mult = IntentRankingConfig {
        candidate_multiplier: 0,
        ..IntentRankingConfig::DEFAULT
    };
    assert!(bad_mult.validate().is_err());

    let bad_boost = IntentRankingConfig {
        kind_boost: -0.1,
        ..IntentRankingConfig::DEFAULT
    };
    assert!(bad_boost.validate().is_err());
}

#[test]
fn preregistered_rule_enforces_strict_per_intent_non_regression() {
    let overall_pass = BucketMetrics {
        bucket: "overall",
        total: 40,
        classified_correct: 36,
        classifier_accuracy_pct: 90.0,
        baseline_mrr: 0.60,
        intent_mrr: 0.72,
        mrr_delta: 0.12,
        baseline_hit_at_1_pct: 40.0,
        intent_hit_at_1_pct: 60.0,
        hit_at_1_delta_pp: 20.0,
        baseline_hit_at_3_pct: 80.0,
        intent_hit_at_3_pct: 85.0,
        hit_at_3_delta_pp: 5.0,
        baseline_hit_at_5_pct: 95.0,
        intent_hit_at_5_pct: 95.0,
        hit_at_5_delta_pp: 0.0,
        reranked_count: 32,
        passthrough_count: 8,
    };
    let buckets_ok = vec![
        BucketMetrics {
            bucket: "decision",
            total: 8,
            mrr_delta: 0.15,
            hit_at_3_delta_pp: 0.0,
            hit_at_5_delta_pp: 0.0,
            reranked_count: 8,
            passthrough_count: 0,
            ..overall_pass.clone()
        },
        BucketMetrics {
            bucket: "neutral",
            total: 8,
            mrr_delta: 0.0,
            hit_at_3_delta_pp: 0.0,
            hit_at_5_delta_pp: 0.0,
            reranked_count: 0,
            passthrough_count: 8,
            ..overall_pass.clone()
        },
    ];
    let pass_verdict = check_preregistered_rule(&overall_pass, &buckets_ok, PREREGISTERED_RULE);
    assert!(pass_verdict.meets_preregistered_rule);

    let mut buckets_regressed = buckets_ok;
    buckets_regressed[0].mrr_delta = -0.05;
    let fail_verdict =
        check_preregistered_rule(&overall_pass, &buckets_regressed, PREREGISTERED_RULE);
    assert!(!fail_verdict.per_intent_mrr_non_regression);
    assert!(!fail_verdict.meets_preregistered_rule);
}

#[test]
fn held_out_eval_is_deterministic_and_matches_benchmark_json() {
    assert_eq!(FROZEN_CORPUS.len(), 26);
    assert_eq!(FROZEN_HELD_OUT_PROMPTS.len(), 40);

    let dir1 = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    let p1 = dir1.path().join("eval1.db");
    let p2 = dir2.path().join("eval2.db");
    let (run1, run2) = std::thread::scope(|s| {
        let h1 = s.spawn(|| run_eval(&p1, &IntentRankingConfig::DEFAULT).unwrap());
        let h2 = s.spawn(|| run_eval(&p2, &IntentRankingConfig::DEFAULT).unwrap());
        (h1.join().unwrap(), h2.join().unwrap())
    });

    // Strict determinism of all non-timing fields across independent databases.
    assert_eq!(run1.to_deterministic_json(), run2.to_deterministic_json());

    let json_path = benchmark_json_path();
    let write_bench = std::env::var("FOOTNOTE_RUN_BENCHES").as_deref() == Ok("1");
    if write_bench {
        if let Some(parent) = json_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let pretty = serde_json::to_string_pretty(&run1.to_json()).unwrap();
        std::fs::write(&json_path, format!("{pretty}\n")).unwrap();
        return;
    }

    if json_path.exists() {
        let raw = std::fs::read_to_string(&json_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", json_path.display()));
        let normalized = raw.replace("\r\n", "\n");
        let on_disk: Value = serde_json::from_str(&normalized)
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", json_path.display()));
        assert_eq!(
            strip_timing(on_disk),
            run1.to_deterministic_json(),
            "docs/benchmarks/memory-741-query-intent.json drifted from eval::run_eval()"
        );
    } else {
        panic!(
            "missing {}; generate once with FOOTNOTE_RUN_BENCHES=1",
            json_path.display()
        );
    }
}
