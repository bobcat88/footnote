use super::super::fuse::{Dense, DenseMeta, OwnedMeta};
use super::eval::{
    EVAL_V1_SHA256, RECEIPT_REL_PATH, maybe_write_receipt, mit_pair_recipes, run_eval,
};
use super::*;
use std::path::PathBuf;

const COMMITTED_RECEIPT: &str =
    include_str!("../../../../../docs/benchmarks/search-745-lang-verification.json");

#[test]
fn stop_word_tables_are_sorted_unique_and_fit_buffer() {
    assert_eq!(FR_STOPS.len(), 75);
    for (name, table) in [
        ("FR_STOPS", FR_STOPS),
        ("DE_STOPS", DE_STOPS),
        ("ES_STOPS", ES_STOPS),
        ("PT_STOPS", PT_STOPS),
        ("EN_STOPS", EN_STOPS),
    ] {
        assert!(!table.is_empty(), "{name} must not be empty");
        for &word in table {
            assert!(
                word.len() <= 12 && word.is_ascii(),
                "{name} word {word:?} must be ASCII and <= 12 bytes"
            );
        }
        for w in table.windows(2) {
            assert!(w[0] < w[1], "{name} must be strictly sorted: {w:?}");
        }
    }
}

#[test]
fn non_english_query_detector_matches_mem35_and_multiscript_rules() {
    // French diacritics, stops, and elisions (#398)
    assert!(is_non_english_query("système de cache mémoire"));
    assert!(is_non_english_query("À propos du modèle"));
    assert!(is_non_english_query("Œuvre et cœur"));
    assert!(is_non_english_query(
        "comment configurer le filtre sans casser"
    ));
    assert!(is_non_english_query("C'est un test pour la memoire"));
    assert!(is_non_english_query("l’API et les erreurs"));
    assert!(is_non_english_query("qu'on garde le seuil"));
    assert!(is_non_english_query("d'une session"));

    // Non-Latin scripts (#401)
    assert!(is_non_english_query("как настроить локальный кеш")); // Cyrillic
    assert!(is_non_english_query("ローカル検索のキャッシュ設定")); // Japanese Kana + CJK
    assert!(is_non_english_query("本地向量检索缓存配置")); // Chinese CJK
    assert!(is_non_english_query("إعدادات ذاكرة التخزين المؤقت")); // Arabic
    assert!(is_non_english_query("로컬 검색 캐시 설정")); // Hangul
    assert!(is_non_english_query("स्थानीय खोज कैश सेटिंग्स")); // Devanagari
    assert!(is_non_english_query("הגדרות מטמון חיפוש")); // Hebrew
    assert!(is_non_english_query("การตั้งค่าแคชการค้นหา")); // Thai
    assert!(is_non_english_query("քեշի կարգավորում")); // Armenian
    assert!(is_non_english_query("ქეშის პარამეტრები")); // Georgian
    assert!(is_non_english_query("የፍለጋ ቅንብሮች")); // Ethiopic
    assert!(is_non_english_query("ការកំណត់ឃ្លាំងសម្ងាត់")); // Khmer

    // Accented and unaccented DE / ES / PT (#401)
    assert!(is_non_english_query(
        "Wie funktioniert die Speichersuche für große Dateien?"
    ));
    assert!(is_non_english_query(
        "wie kann ich den cache ohne fehler leeren"
    ));
    assert!(is_non_english_query(
        "¿Cómo funciona la búsqueda semántica?"
    ));
    assert!(is_non_english_query(
        "como puedo configurar los filtros desde aqui"
    ));
    assert!(is_non_english_query("Como configurar a memória semântica?"));
    assert!(is_non_english_query("como fazer uma busca sem perder nada"));

    // English queries, single-word non-triggers, cross-language singles, and Greek/math symbols
    assert!(!is_non_english_query("don't fail on it's path"));
    assert!(!is_non_english_query("user's hook recall latency"));
    assert!(!is_non_english_query(
        "how does resident daemon unload work"
    ));
    assert!(!is_non_english_query("l'API"));
    assert!(!is_non_english_query("uber driver config"));
    assert!(!is_non_english_query("oder latency"));
    assert!(!is_non_english_query("como status"));
    assert!(!is_non_english_query("agora deploy"));
    // 1 DE stop ('oder') + 1 ES stop ('como') must NOT sum across languages
    assert!(!is_non_english_query("oder como"));
    // Greek & math/scientific symbols must stay on 0.50/0.50 (SciFact EN)
    assert!(!is_non_english_query(
        "β-cells produce α × β insulin ÷ glucose"
    ));
    assert!(!is_non_english_query(
        "ΔG ≤ 0 and σ ≥ 1.5 µm → steady state — note…"
    ));
}

#[test]
fn model_z_weights_gates_english_only_model_in_any_order_and_falls_back_safely() {
    let bekko = (
        PathBuf::from("bekko-a8m"),
        "id-bekko".to_string(),
        r#"{"repository":"hotchpotch/bekko-embedding-v1-a8m","dimension":384}"#.to_string(),
    );
    let gte = (
        PathBuf::from("gte-small"),
        "id-gte".to_string(),
        r#"{"repository":"Xenova/gte-small","dimension":384}"#.to_string(),
    );
    let minilm = (
        PathBuf::from("minilm"),
        "id-minilm".to_string(),
        r#"{"repository":"Xenova/paraphrase-multilingual-MiniLM-L12-v2","languages":["en","fr"],"dimension":384}"#.to_string(),
    );
    let custom_en = (
        PathBuf::from("custom-en"),
        "id-custom-en".to_string(),
        r#"{"language":"en","dimension":384}"#.to_string(),
    );

    assert_eq!(
        model_z_weights(&[bekko.clone(), gte.clone()], "resident daemon unload"),
        vec![0.5, 0.5]
    );
    assert_eq!(
        model_z_weights(
            &[bekko.clone(), gte.clone()],
            "mémoire interlingue du projet"
        ),
        vec![1.0, 0.0]
    );
    assert_eq!(
        model_z_weights(
            &[gte.clone(), bekko.clone()],
            "comment garde-t-on le filtre sans casser"
        ),
        vec![0.0, 1.0]
    );
    assert_eq!(
        model_z_weights(
            &[bekko.clone(), minilm.clone(), custom_en.clone()],
            "requête de test"
        ),
        vec![0.5, 0.5, 0.0]
    );
    assert_eq!(
        model_z_weights(std::slice::from_ref(&gte), "mémoire du projet"),
        vec![1.0]
    );
    assert_eq!(
        model_z_weights(&[bekko.clone(), minilm.clone()], "mémoire du projet"),
        vec![0.5, 0.5]
    );
    assert_eq!(
        model_z_weights(&[gte, custom_en], "mémoire du projet"),
        vec![0.5, 0.5]
    );
}

#[test]
fn verification_policy_defaults_to_current_ensemble_and_handles_edge_cases() {
    assert_eq!(
        VerificationPolicy::default(),
        VerificationPolicy::CurrentEnsemble
    );
    let recipes = mit_pair_recipes();

    // Unknown, empty, mixed, FR, EN, code-switch classifications
    assert_eq!(classify_query_language(""), QueryLanguage::Empty);
    assert_eq!(classify_query_language("   \t\n "), QueryLanguage::Empty);
    assert_eq!(classify_query_language("42 ???"), QueryLanguage::Unknown);
    assert_eq!(
        classify_query_language("α β ΔG ≤ 0"),
        QueryLanguage::Unknown
    );
    assert_eq!(
        classify_query_language("how does resident daemon unload work"),
        QueryLanguage::English
    );
    assert_eq!(
        classify_query_language("comment configurer le cache sans casser"),
        QueryLanguage::French
    );
    assert_eq!(
        classify_query_language("quel est le duo (`bekko-a8m` + `gte-small`) par défaut"),
        QueryLanguage::CodeSwitchedFrEn
    );
    assert_eq!(
        classify_query_language("comment le cache und das fehler ohne pause pour les sessions"),
        QueryLanguage::MixedLanguage
    );
    assert_eq!(
        classify_query_language("wie kann ich den cache ohne fehler leeren"),
        QueryLanguage::OtherNonEnglish
    );

    // CurrentEnsemble stays identical to model_z_weights
    for q in [
        "resident daemon unload",
        "comment configurer le cache sans casser",
        "comment régler `cos_floor` dans src/hook.rs",
        "α β ΔG ≤ 0",
        "",
    ] {
        let plan = plan_verification(VerificationPolicy::CurrentEnsemble, &recipes, q);
        assert_eq!(plan.primary_indices, vec![0, 1]);
        assert!(plan.lazy_verify_indices.is_empty());
        assert!(plan.skipped_indices.is_empty());
        assert_eq!(plan.active_z_weights, model_z_weights(&recipes, q));
        assert!(!plan.fallback_used);
    }

    // LazyVerification skips English-only on pure FR, defers lazily on code-switch
    let fr_plan = plan_verification(
        VerificationPolicy::LazyVerification,
        &recipes,
        "comment configurer le cache sans casser",
    );
    assert_eq!(fr_plan.primary_indices, vec![0]);
    assert!(fr_plan.lazy_verify_indices.is_empty());
    assert_eq!(fr_plan.skipped_indices, vec![1]);

    let cs_plan = plan_verification(
        VerificationPolicy::LazyVerification,
        &recipes,
        "comment régler `cos_floor` dans src/hook.rs",
    );
    assert_eq!(cs_plan.primary_indices, vec![0]);
    assert_eq!(cs_plan.lazy_verify_indices, vec![1]);
    assert!(!cs_plan.should_trigger_lazy(Some(0.15)));
    assert!(cs_plan.should_trigger_lazy(Some(0.03)));
    assert!(cs_plan.should_trigger_lazy(None));
    assert_eq!(cs_plan.resolved_indices(Some(0.15)), vec![0]);
    assert_eq!(cs_plan.resolved_indices(Some(0.03)), vec![0, 1]);

    // RecalibratedSingleModel picks EN specialist on EN, multilingual on FR/unknown/empty
    let single_en = plan_verification(
        VerificationPolicy::RecalibratedSingleModel,
        &recipes,
        "how does resident daemon unload work",
    );
    assert_eq!(single_en.primary_indices, vec![1]);
    assert_eq!(single_en.skipped_indices, vec![0]);

    let single_fr = plan_verification(
        VerificationPolicy::RecalibratedSingleModel,
        &recipes,
        "comment configurer le cache sans casser",
    );
    assert_eq!(single_fr.primary_indices, vec![0]);
    assert_eq!(single_fr.skipped_indices, vec![1]);

    let single_empty = plan_verification(VerificationPolicy::RecalibratedSingleModel, &recipes, "");
    assert_eq!(single_empty.primary_indices, vec![0]);

    // Unavailable model fallback across all policies (single available and none available)
    for policy in VerificationPolicy::ALL {
        let only_bekko = plan_verification_with_availability(
            policy,
            &recipes,
            &[true, false],
            "how does resident daemon unload work",
        );
        assert_eq!(only_bekko.resolved_indices(Some(0.0)), vec![0]);
        assert!(only_bekko.fallback_used);

        let only_gte = plan_verification_with_availability(
            policy,
            &recipes,
            &[false, true],
            "comment configurer le cache sans casser",
        );
        assert_eq!(only_gte.resolved_indices(Some(0.0)), vec![1]);
        assert!(only_gte.fallback_used);

        let none = plan_verification_with_availability(
            policy,
            &recipes,
            &[false, false],
            "comment configurer le cache sans casser",
        );
        assert!(none.resolved_indices(Some(0.0)).is_empty());
        assert!(none.fallback_used);
        assert_eq!(none.active_z_weights, vec![0.0, 0.0]);
    }
}

#[test]
fn dense_cosine_stays_unweighted_mean_across_languages_and_policies() {
    let bekko = (
        PathBuf::from("bekko-a8m"),
        "id-bekko".to_string(),
        r#"{"repository":"hotchpotch/bekko-embedding-v1-a8m","dimension":384}"#.to_string(),
    );
    let gte = (
        PathBuf::from("gte-small"),
        "id-gte".to_string(),
        r#"{"repository":"Xenova/gte-small","dimension":384}"#.to_string(),
    );
    let minilm = (
        PathBuf::from("minilm"),
        "id-minilm".to_string(),
        r#"{"repository":"Xenova/paraphrase-multilingual-MiniLM-L12-v2","languages":["en","fr"],"dimension":384}"#.to_string(),
    );

    let make_meta = |n: usize| {
        DenseMeta::Owned(Box::new(OwnedMeta {
            keys: (0..n).map(|i| (0u8, i as i64)).collect(),
            sigs: (0..n)
                .map(|i| format!("sig-{i}").into_boxed_str())
                .collect(),
        }))
    };

    let c0 = vec![0.91f32, 0.63, 0.25, f32::NAN, -0.10];
    let c1 = vec![0.11f32, 0.81, 0.75, 0.40, 0.50];
    let c2 = vec![0.52f32, 0.44, 0.15, 0.30, 0.20];

    let queries = [
        ("EN", "how does resident daemon unload work"),
        ("FR", "mémoire sémantique du projet sans erreur"),
        ("DE", "wie kann ich den cache ohne fehler leeren"),
        ("ES", "como puedo configurar los filtros desde aqui"),
        ("PT", "como fazer uma busca sem perder nada"),
        ("FR_EN_CS", "comment régler `cos_floor` dans src/hook.rs"),
        ("UNKNOWN", "α β ΔG ≤ 0"),
        ("EMPTY", ""),
    ];

    // 2-model pair in both orders, across all policies
    for (label, q) in queries {
        for recipes in [[bekko.clone(), gte.clone()], [gte.clone(), bekko.clone()]] {
            let w_current = model_z_weights(&recipes, q);
            let equal_2 = Dense::blend(make_meta(c0.len()), vec![c0.clone(), c1.clone()]);
            let weighted_2 = Dense::blend_weighted(
                make_meta(c0.len()),
                vec![c0.clone(), c1.clone()],
                &w_current,
            );
            for i in 0..c0.len() {
                if equal_2.cos[i].is_nan() {
                    assert!(
                        weighted_2.cos[i].is_nan(),
                        "{label} NaN cos must remain NaN"
                    );
                    assert!(weighted_2.z[i].is_nan(), "{label} NaN z must remain NaN");
                } else {
                    assert_eq!(
                        weighted_2.cos[i].to_bits(),
                        equal_2.cos[i].to_bits(),
                        "{label} dense_cosine must match unweighted 50/50 mean bit-for-bit (w={w_current:?})"
                    );
                }
            }

            // Even with arbitrary skewed weights under policy plans, dense_cosine stays unweighted
            for policy in VerificationPolicy::ALL {
                let plan = plan_verification(policy, &recipes, q);
                for margin in [Some(0.02), Some(0.20)] {
                    let active = plan.resolved_indices(margin);
                    let w_all = plan.resolved_z_weights(margin);
                    let cos_active: Vec<Vec<f32>> = active
                        .iter()
                        .map(|&idx| if idx == 0 { c0.clone() } else { c1.clone() })
                        .collect();
                    let w_active: Vec<f64> = active.iter().map(|&idx| w_all[idx]).collect();
                    let eq = Dense::blend(make_meta(c0.len()), cos_active.clone());
                    let wt = Dense::blend_weighted(make_meta(c0.len()), cos_active, &w_active);
                    for i in 0..c0.len() {
                        if eq.cos[i].is_nan() {
                            assert!(wt.cos[i].is_nan());
                        } else {
                            assert_eq!(
                                wt.cos[i].to_bits(),
                                eq.cos[i].to_bits(),
                                "{label} policy={} must keep unweighted mean over active models",
                                policy.as_str()
                            );
                        }
                    }
                }
            }
        }
    }

    // 3-model ensemble with 1 English-only model gated to z_weight=0.0 on FR
    let recipes_3 = [bekko.clone(), minilm, gte.clone()];
    let w3 = model_z_weights(&recipes_3, "mémoire sémantique du projet");
    assert_eq!(w3, vec![0.5, 0.5, 0.0]);
    let eq3 = Dense::blend(
        make_meta(c0.len()),
        vec![c0.clone(), c1.clone(), c2.clone()],
    );
    let wt3 = Dense::blend_weighted(make_meta(c0.len()), vec![c0.clone(), c1.clone(), c2], &w3);
    for i in 0..c0.len() {
        if eq3.cos[i].is_nan() {
            assert!(wt3.cos[i].is_nan());
        } else {
            assert_eq!(
                wt3.cos[i].to_bits(),
                eq3.cos[i].to_bits(),
                "3-model dense_cosine must remain unweighted 1/3 mean"
            );
        }
    }

    // Unavailable model: only 1 active model -> dense_cosine equals that model's raw cosine
    let single = Dense::blend_weighted(make_meta(c0.len()), vec![c1.clone()], &[1.0]);
    for (i, &expected) in c1.iter().enumerate() {
        assert_eq!(single.cos[i].to_bits(), expected.to_bits());
    }
}

#[test]
fn eval_receipt_matches_committed_json_without_drift() {
    let receipt = run_eval();
    assert_eq!(receipt.default_policy, "current_ensemble");
    assert!(!receipt.default_changed);
    assert!(receipt.real_dataset_routing.sha256_verified);
    assert_eq!(receipt.real_dataset_routing.dataset_sha256, EVAL_V1_SHA256);
    assert_eq!(receipt.real_dataset_routing.total_queries, 150);
    assert_eq!(receipt.held_out_policies.len(), 3);
    for report in &receipt.held_out_policies {
        assert!(report.unweighted_cosine_invariant_holds);
        assert_eq!(report.edge_case_failures, 0);
    }

    let wrote = maybe_write_receipt(&receipt).expect("receipt write when FOOTNOTE_RUN_BENCHES=1");
    if wrote {
        return;
    }

    let actual = receipt.to_json().replace("\r\n", "\n");
    let expected = COMMITTED_RECEIPT.replace("\r\n", "\n");
    assert_eq!(
        actual, expected,
        "{RECEIPT_REL_PATH} drifted from deterministic run_eval(); regenerate with FOOTNOTE_RUN_BENCHES=1"
    );
}
