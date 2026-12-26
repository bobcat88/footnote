use super::cascade::{
    CascadeMode, CascadeTriggerReason, LicensePolicy, LicenseVerdict, RECEIPT_REL_PATH,
    UncertaintyTriggerConfig, apply_bounded_rerank, candidate_catalog,
    evaluate_uncertainty_trigger, frozen_held_out_suite, maybe_write_receipt, run_eval,
};
use super::*;
use crate::semantic::{DIM, identity, unload};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::{Duration, Instant};

const COMMITTED_RECEIPT: &str =
    include_str!("../../../../../docs/benchmarks/search-740-cascade.json");

#[test]
fn model_identity_changed_between_request_and_response_is_refused() {
    let encoded = Encoded {
        vectors: crate::encoder::Vectors::default(),
        model_sha256: "other-manifest".into(),
        truncated_at_limit: 0,
        dimension: DIM,
    };
    assert!(check_identity("pinned-manifest", &encoded).is_err());
    assert!(check_identity("other-manifest", &encoded).is_ok());
}

#[test]
fn query_vectors_encodes_multiple_models_in_parallel_and_uses_cache() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models");
    let models = [root.join("minilm"), root.join("e5-small")];
    if models.iter().any(|m| !m.join("manifest.json").is_file()) {
        return;
    }
    unload();
    let recipes: Vec<(PathBuf, String, String)> = models
        .iter()
        .map(|m| {
            let (id, man) = identity(m).unwrap();
            (m.clone(), id, man)
        })
        .collect();
    let q = "parallel multi model query encoding";
    let par = query_vectors(&recipes, q).unwrap();
    assert_eq!(par.len(), 2);

    // Warm cache hit matches exact bit-for-bit values.
    let cached = query_vectors(&recipes, q).unwrap();
    assert_eq!(par, cached);

    unload();
    let seq0 = query_vector(&recipes[0].0, &recipes[0].1, q).unwrap();
    let seq1 = query_vector(&recipes[1].0, &recipes[1].1, q).unwrap();
    assert_eq!(par[0], seq0);
    assert_eq!(par[1], seq1);
}

#[test]
fn query_vector_single_flight_encodes_once_under_concurrency() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    unload();
    let id = "single-flight-test-model";
    let q = "single flight concurrent query encoding";
    let calls = AtomicUsize::new(0);
    let barrier = std::sync::Barrier::new(6);
    let vecs: Vec<Arc<[f32]>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..6)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    query_vector_with(id, q, || {
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(Arc::from([n as f32, 0.5, -0.25]))
                    })
                    .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "concurrent misses for the same (identity, query) must encode once"
    );
    let recipes = [(PathBuf::new(), id.to_owned(), String::new())];
    let cached = query_vectors(&recipes, q).unwrap();
    for v in &vecs {
        assert!(Arc::ptr_eq(v, &cached[0]));
        assert_eq!(v.as_ref(), &[1.0, 0.5, -0.25]);
    }
}

type Pool = Mutex<HashMap<PathBuf, (String, usize)>>;

/// #219: a slow load of model A must not stop a cache hit on model B (the pool lock used to be held across the load).
#[test]
fn slow_load_does_not_block_a_hit_on_another_model() {
    let pool = Pool::default();
    let gates = LoadGates::default();
    let (a, b) = (Path::new("a"), Path::new("b"));
    assert_eq!(get_or_load(&pool, &gates, b, "sb", || Ok(2)).unwrap(), 2);
    let (started_tx, started_rx) = mpsc::channel();
    let started_tx = Mutex::new(started_tx);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    std::thread::scope(|s| {
        let slow = s.spawn(|| {
            get_or_load(&pool, &gates, a, "sa", || {
                started_tx.lock().unwrap().send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                Ok(1)
            })
            .unwrap()
        });
        started_rx.recv().unwrap(); // A is now inside its load
        let hit = get_or_load(&pool, &gates, b, "sb", || panic!("B is cached"));
        let other = get_or_load(&pool, &gates, Path::new("c"), "sc", || Ok(3));
        // These returned while A's load is still parked: neither waited on A.
        assert_eq!((hit.unwrap(), other.unwrap()), (2, 3));
        release_tx.send(()).unwrap();
        assert_eq!(slow.join().unwrap(), 1);
    });
}

/// Several threads wanting the same uncached model load it once and all get that one value.
#[test]
fn concurrent_loads_of_one_model_run_once() {
    let pool = Pool::default();
    let gates = LoadGates::default();
    let loads = AtomicUsize::new(0);
    let barrier = Barrier::new(4);
    let got: Vec<usize> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    get_or_load(&pool, &gates, Path::new("m"), "sha", || {
                        std::thread::sleep(Duration::from_millis(50));
                        Ok(loads.fetch_add(1, Ordering::SeqCst) + 100)
                    })
                    .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    assert_eq!(got, vec![100; 4]);
}

/// A failed load puts nothing in the pool, and a changed manifest hash reloads.
#[test]
fn failed_load_caches_no_value_and_a_new_hash_reloads() {
    let pool = Pool::default();
    let gates = LoadGates::default();
    let m = Path::new("m");
    assert!(get_or_load(&pool, &gates, m, "s1", || anyhow::bail!("boom")).is_err());
    assert!(pool.lock().unwrap().is_empty());
    let zero = Duration::ZERO;
    let retry = get_or_load_at(&pool, &gates, m, "s1", zero, Instant::now, || Ok(1));
    assert_eq!(retry.unwrap(), 1);
    assert_eq!(get_or_load(&pool, &gates, m, "s1", || Ok(9)).unwrap(), 1);
    assert_eq!(get_or_load(&pool, &gates, m, "s2", || Ok(2)).unwrap(), 2);
}

/// #1072: a model that just failed to load is not loaded again by the next query.
#[test]
fn cooldown_skips_a_second_load_after_a_failure() {
    let pool = Pool::default();
    let gates = LoadGates::default();
    let m = Path::new("m");
    let loads = AtomicUsize::new(0);
    let fail = || {
        loads.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("boom")
    };
    assert!(get_or_load(&pool, &gates, m, "s1", fail).is_err());
    let again = get_or_load(&pool, &gates, m, "s1", fail).unwrap_err();
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    assert!(format!("{again:#}").contains("boom"), "{again:#}");
}

/// A changed manifest hash is a different model: the cooldown of the old one does not apply.
#[test]
fn changed_identity_bypasses_the_cooldown() {
    let pool = Pool::default();
    let gates = LoadGates::default();
    let m = Path::new("m");
    assert!(get_or_load(&pool, &gates, m, "s1", || anyhow::bail!("boom")).is_err());
    assert_eq!(get_or_load(&pool, &gates, m, "s2", || Ok(2)).unwrap(), 2);
    // The success cleared the failure: the old hash is loaded again at once.
    assert_eq!(get_or_load(&pool, &gates, m, "s1", || Ok(1)).unwrap(), 1);
}

/// The load is retried once the cooldown has passed; success clears the failure.
#[test]
fn expired_cooldown_retries_and_recovers() {
    let pool = Pool::default();
    let gates = LoadGates::default();
    let m = Path::new("m");
    let cooldown = Duration::from_secs(30);
    let start = Instant::now();
    let at = |secs, result: anyhow::Result<usize>| {
        let now = start + Duration::from_secs(secs);
        get_or_load_at(&pool, &gates, m, "s1", cooldown, || now, || result)
    };
    assert!(at(0, Err(anyhow::anyhow!("boom"))).is_err());
    assert!(at(29, Ok(1)).is_err(), "still cooling down");
    // A retry that fails starts a new cooldown.
    assert!(at(30, Err(anyhow::anyhow!("boom"))).is_err());
    assert!(at(59, Ok(1)).is_err());
    assert_eq!(at(60, Ok(1)).unwrap(), 1);
    assert!(gates.lock().unwrap()[m].lock().unwrap().is_none());
}

#[test]
fn query_vector_gates_drop_to_zero_after_completion() {
    let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let prefix = "test-query-gate-cleanup";
    for i in 0..105 {
        let q = format!("{prefix}-q-{i}");
        let v = query_vector_with(prefix, &q, || Ok(Arc::from([i as f32]))).unwrap();
        assert_eq!(v.as_ref(), &[i as f32]);
    }
    let err = query_vector_with(prefix, "err-q", || anyhow::bail!("encode failed"));
    assert!(err.is_err());

    let gates_len = QUERY_VECTOR_GATES.get().map_or(0, |g| {
        g.lock()
            .unwrap()
            .keys()
            .filter(|(id, _)| id == prefix)
            .count()
    });
    assert_eq!(
        gates_len, 0,
        "QUERY_VECTOR_GATES should drop test keys after completion"
    );

    // Concurrent callers on the same (identity, q) serialize and call encode only once.
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let barrier = std::sync::Barrier::new(4);
    let q_conc = format!("{prefix}-concurrent");
    let results: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    query_vector_with(prefix, &q_conc, || {
                        std::thread::sleep(Duration::from_millis(30));
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        Ok(Arc::from([42.0 + n as f32]))
                    })
                    .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for r in results {
        assert_eq!(r.as_ref(), &[42.0]);
    }
    let gates_len_after = QUERY_VECTOR_GATES.get().map_or(0, |g| {
        g.lock()
            .unwrap()
            .keys()
            .filter(|(id, _)| id == prefix)
            .count()
    });
    assert_eq!(gates_len_after, 0);
}

// ------------------------------------------------------------------ #740 cascade tests

#[test]
fn cascade_mode_defaults_to_current_baseline_and_rolls_back_safely() {
    assert_eq!(CascadeMode::default(), CascadeMode::CurrentBaseline);
    assert_eq!(CascadeMode::parse(""), CascadeMode::CurrentBaseline);
    assert_eq!(
        CascadeMode::parse("current_baseline"),
        CascadeMode::CurrentBaseline
    );
    assert_eq!(
        CascadeMode::parse("unknown_future_mode"),
        CascadeMode::CurrentBaseline
    );
    assert_eq!(
        CascadeMode::parse("fast_stage_only"),
        CascadeMode::FastStageOnly
    );
    assert_eq!(
        CascadeMode::parse("fast-stage-only"),
        CascadeMode::FastStageOnly
    );
    assert_eq!(
        CascadeMode::parse("fast_embed_uncertainty_rerank"),
        CascadeMode::FastEmbedUncertaintyRerank
    );
    assert_eq!(
        CascadeMode::parse("cascade"),
        CascadeMode::FastEmbedUncertaintyRerank
    );
}

#[test]
fn license_policy_approves_permissive_spdx_and_rejects_non_commercial_and_proprietary() {
    let policy = LicensePolicy::default();
    assert_eq!(policy.evaluate("MIT"), LicenseVerdict::ApprovedCommercial);
    assert_eq!(
        policy.evaluate("Apache-2.0"),
        LicenseVerdict::ApprovedCommercial
    );
    assert_eq!(
        policy.evaluate("BSD-3-Clause"),
        LicenseVerdict::ApprovedCommercial
    );
    assert_eq!(
        policy.evaluate("mit"),
        LicenseVerdict::ApprovedCommercial,
        "SPDX matching is case-insensitive"
    );
    assert_eq!(
        policy.evaluate("CC-BY-NC-4.0"),
        LicenseVerdict::RejectedNonCommercial
    );
    assert_eq!(
        policy.evaluate("CC-BY-NC-4.0 (no commercial use)"),
        LicenseVerdict::RejectedNonCommercial
    );
    assert_eq!(
        policy.evaluate("Proprietary"),
        LicenseVerdict::RejectedRestricted
    );
    assert_eq!(
        policy.evaluate("GPL-3.0"),
        LicenseVerdict::RejectedRestricted
    );
    assert_eq!(policy.evaluate(""), LicenseVerdict::RejectedUnknown);
    assert_eq!(policy.evaluate("unknown"), LicenseVerdict::RejectedUnknown);

    let catalog = candidate_catalog();
    let approved_ids: Vec<&str> = policy
        .filter_approved(&catalog)
        .into_iter()
        .map(|m| m.id.as_str())
        .collect();
    assert!(approved_ids.contains(&"bekko-a8m"));
    assert!(approved_ids.contains(&"gte-small"));
    assert!(approved_ids.contains(&"mmarco-mminilm-l12"));
    assert!(!approved_ids.contains(&"jina-v5-nano"));
    assert!(!approved_ids.contains(&"jina-reranker-v2-base-multilingual"));
    assert!(!approved_ids.contains(&"proprietary-rerank-ref"));
}

#[test]
fn uncertainty_trigger_activates_only_in_band_and_bounds_rerank_candidates() {
    let cfg = UncertaintyTriggerConfig::default();

    let empty = evaluate_uncertainty_trigger(&[], &cfg);
    assert!(!empty.should_rerank);
    assert_eq!(empty.reason, CascadeTriggerReason::NoCandidates);

    let zero_cap = UncertaintyTriggerConfig {
        max_rerank_candidates: 0,
        ..cfg
    };
    let capped = evaluate_uncertainty_trigger(&[0.55, 0.52, 0.40], &zero_cap);
    assert!(!capped.should_rerank);
    assert_eq!(capped.reason, CascadeTriggerReason::BoundedZeroCandidates);

    let below = evaluate_uncertainty_trigger(&[0.21, 0.19, 0.10], &cfg);
    assert!(!below.should_rerank);
    assert_eq!(below.reason, CascadeTriggerReason::SkipBelowUncertainBand);

    let high = evaluate_uncertainty_trigger(&[0.84, 0.62, 0.50], &cfg);
    assert!(!high.should_rerank);
    assert_eq!(high.reason, CascadeTriggerReason::SkipHighConfidence);

    // High top-1 but narrow margin -> triggers bounded rerank.
    let narrow = evaluate_uncertainty_trigger(&[0.78, 0.74, 0.60, 0.55, 0.40, 0.30, 0.20], &cfg);
    assert!(narrow.should_rerank);
    assert_eq!(narrow.reason, CascadeTriggerReason::TriggerNarrowMargin);
    assert_eq!(narrow.rerank_candidate_count, cfg.max_rerank_candidates);

    // Comfortable margin but score inside uncertain band -> triggers bounded rerank.
    let mid_band = evaluate_uncertainty_trigger(&[0.60, 0.48, 0.35], &cfg);
    assert!(mid_band.should_rerank);
    assert_eq!(
        mid_band.reason,
        CascadeTriggerReason::TriggerUncertainConfidence
    );
    assert_eq!(mid_band.rerank_candidate_count, 3);
}

#[test]
fn bounded_rerank_leaves_tail_candidates_untouched_outside_cap() {
    let cfg = UncertaintyTriggerConfig::default();
    let suite = frozen_held_out_suite();
    let fr_rank6 = suite
        .iter()
        .find(|q| q.id == "fr-hard-08")
        .expect("fr-hard-08 fixture present");
    let rerank_map: BTreeMap<u32, f64> = fr_rank6
        .candidates
        .iter()
        .map(|c| (c.doc_id, c.rerank_score))
        .collect();
    let (ranked, decision) = apply_bounded_rerank(&fr_rank6.candidates, &rerank_map, &cfg);
    assert!(decision.should_rerank);
    assert_eq!(decision.rerank_candidate_count, 5);
    // Gold doc 6 started outside top-5, so bounded top-5 reranking must NOT promote it into 1..=5.
    let pos_doc6 = ranked.iter().position(|(id, _)| *id == 6).unwrap() + 1;
    assert_eq!(pos_doc6, 6);
}

#[test]
fn cascade_eval_receipt_matches_committed_json_without_drift() {
    let receipt = run_eval();
    assert_eq!(receipt.default_mode, CascadeMode::CurrentBaseline);
    assert!(!receipt.default_changed);
    assert_eq!(receipt.network_calls, 0);
    assert_eq!(receipt.paid_runs, 0);
    assert!(!receipt.repeats_issue_30_serving_grid);
    assert_eq!(receipt.modes.len(), 3);

    // Every mode used only commercial-safe approved models and respected the top-5 cap.
    for mode in &receipt.modes {
        assert!(mode.commercial_licenses_verified);
        assert_eq!(mode.network_calls, 0);
        assert!(
            mode.max_rerank_candidates_observed <= receipt.trigger_config.max_rerank_candidates
        );
        assert!(mode.per_language.contains_key("en"));
        assert!(mode.per_language.contains_key("fr"));
    }

    // Honest verdict: none clears every preregistered gate (RAM / FR p95 / FR quality / baseline).
    for mode in &receipt.modes {
        assert!(
            !mode.rule_evaluation.meets_preregistered_rule,
            "mode {:?} unexpectedly passed all preregistered gates: {:?}",
            mode.mode, mode.rule_evaluation.failing_gates
        );
    }

    let wrote = maybe_write_receipt(&receipt).expect("receipt write when FOOTNOTE_RUN_BENCHES=1");
    if wrote {
        return;
    }

    let actual = receipt
        .to_json()
        .expect("receipt serializes")
        .replace("\r\n", "\n");
    let expected = COMMITTED_RECEIPT.replace("\r\n", "\n");
    assert_eq!(
        actual, expected,
        "{RECEIPT_REL_PATH} drifted from deterministic run_eval(); regenerate with FOOTNOTE_RUN_BENCHES=1"
    );
}

#[test]
fn prewarm_loads_models_side_by_side_once() {
    let pool: Mutex<HashMap<PathBuf, (String, u8)>> = Mutex::default();
    let gates = LoadGates::default();
    let recipes = [
        (Path::new("a"), "sha-a".to_string()),
        (Path::new("b"), "sha-b".to_string()),
    ];
    // Each load waits for the other to start: one after the other, they would both time out and keep nothing.
    let (to_a, at_a) = mpsc::channel();
    let (to_b, at_b) = mpsc::channel();
    let at_a = Mutex::new(at_a);
    let at_b = Mutex::new(at_b);
    prewarm_with(&pool, &gates, &recipes, |model| {
        let (to_other, mine) = if model == Path::new("a") {
            (&to_b, &at_a)
        } else {
            (&to_a, &at_b)
        };
        to_other.send(())?;
        mine.lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .recv_timeout(Duration::from_secs(10))?;
        Ok(1)
    });
    assert_eq!(pool.lock().unwrap().len(), 2);
    prewarm_with(&pool, &gates, &recipes, |_| {
        anyhow::bail!("already resident")
    });
    for (model, expected) in &recipes {
        let hit = get_or_load(&pool, &gates, model, expected, || Ok(9)).unwrap();
        assert_eq!(hit, 1);
    }
}

#[test]
fn a_failed_prewarm_starts_no_cooldown() {
    let pool: Mutex<HashMap<PathBuf, (String, u8)>> = Mutex::default();
    let gates = LoadGates::default();
    let recipes = [(Path::new("a"), "sha-a".to_string())];
    prewarm_with(&pool, &gates, &recipes, |_| anyhow::bail!("broken"));
    let err = get_or_load(&pool, &gates, Path::new("a"), "sha-a", || {
        anyhow::bail!("the real reason")
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "the real reason");
}
