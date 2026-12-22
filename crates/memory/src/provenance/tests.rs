// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use super::eval::{
    DEFAULT_EVAL_MAX_CHARS, EvalSplit, FROZEN_CASES, PREREGISTERED_RULE, check_preregistered_rule,
    run_eval,
};
use super::{
    ConditionKind, ProvenanceSpan, baseline_truncate, extract_conditions, render_with_provenance,
    retrieve_source_excerpt,
};
use footnote_core::hash;
use std::path::PathBuf;

fn has_kind(text: &str, kind: ConditionKind, expected: &str) -> bool {
    extract_conditions(1, text)
        .iter()
        .any(|c| c.kind == kind && c.text == expected)
}

#[test]
fn non_destructive_source_preservation_and_exact_span_roundtrip() {
    let source = "Déploiement critique : validation requise avant le 2027-01-15 — ne jamais pousser sans accord de la responsable (#744, v1.2.3, crates/a/b.rs, <= 500 ms, 16 GiB, sauf si incident).";
    let original_snapshot = source.to_string();
    let expected_sha = hash(source.as_bytes());

    let conditions = extract_conditions(42, source);
    assert_eq!(source, original_snapshot, "source text must never mutate");
    assert!(!conditions.is_empty());

    for cond in &conditions {
        assert_eq!(cond.span.source_id, 42);
        assert_eq!(cond.span.source_sha256, expected_sha);
        let excerpt = retrieve_source_excerpt(source, &cond.span)
            .unwrap_or_else(|err| panic!("failed to retrieve {cond:?}: {err}"));
        assert_eq!(excerpt, cond.text);
    }

    let rendered = render_with_provenance(42, source, 120);
    assert_eq!(source, original_snapshot);
    assert!(rendered.rendered.chars().count() <= 120);
    assert!(rendered.truncated);
}

#[test]
fn utf8_french_accented_spans_are_exact_char_boundaries() {
    let source = "À moins que l'échéance avant le 2027-02-28 ne soit repoussée, toute opération exige une approbation obligatoire — sans sauvegarde vérifiée, c'est interdit de lancer la bascule.";
    let conditions = extract_conditions(7, source);

    for cond in &conditions {
        assert!(source.is_char_boundary(cond.span.byte_start));
        assert!(source.is_char_boundary(cond.span.byte_end));
        let excerpt = retrieve_source_excerpt(source, &cond.span)
            .unwrap_or_else(|err| panic!("utf8 excerpt failed: {err}"));
        assert_eq!(excerpt, cond.text);
    }

    assert!(has_kind(source, ConditionKind::Exception, "À moins que"));
    assert!(has_kind(
        source,
        ConditionKind::DateOrDeadline,
        "avant le 2027-02-28"
    ));
    assert!(has_kind(
        source,
        ConditionKind::ApprovalRequirement,
        "approbation obligatoire"
    ));
    assert!(has_kind(source, ConditionKind::Negation, "sans sauvegarde"));
    assert!(has_kind(source, ConditionKind::Negation, "interdit de"));
}

#[test]
fn retrieve_source_excerpt_fails_closed_on_corrupted_or_stale_spans() {
    let source = "Déploiement bloqué: ne jamais supprimer les données.";
    let good_sha = hash(source.as_bytes());
    let valid = ProvenanceSpan {
        source_id: 9,
        byte_start: 0,
        byte_end: "Déploiement".len(),
        source_sha256: good_sha.clone(),
    };
    assert_eq!(
        retrieve_source_excerpt(source, &valid).ok(),
        Some("Déploiement")
    );

    // 1. Stale hash (source modified).
    let mutated = "Déploiement modifié: ne jamais supprimer les données.";
    assert!(retrieve_source_excerpt(mutated, &valid).is_err());

    // 2. Wrong hash (uppercase or truncated).
    let upper = ProvenanceSpan {
        source_sha256: good_sha.to_ascii_uppercase(),
        ..valid.clone()
    };
    assert!(retrieve_source_excerpt(source, &upper).is_err());

    let short = ProvenanceSpan {
        source_sha256: good_sha[..16].to_string(),
        ..valid.clone()
    };
    assert!(retrieve_source_excerpt(source, &short).is_err());

    // 3. Reversed bounds.
    let reversed = ProvenanceSpan {
        byte_start: 5,
        byte_end: 2,
        ..valid.clone()
    };
    assert!(retrieve_source_excerpt(source, &reversed).is_err());

    // 4. Out-of-bounds end.
    let oob = ProvenanceSpan {
        byte_end: source.len() + 1,
        ..valid.clone()
    };
    assert!(retrieve_source_excerpt(source, &oob).is_err());

    // 5. Mid-UTF-8 codepoint boundary (`é` starts at byte 1, ends at byte 3).
    let mid_char_start = ProvenanceSpan {
        byte_start: 2,
        byte_end: "Déploiement".len(),
        ..valid.clone()
    };
    assert!(retrieve_source_excerpt(source, &mid_char_start).is_err());

    let mid_char_end = ProvenanceSpan {
        byte_start: 0,
        byte_end: 2,
        ..valid
    };
    assert!(retrieve_source_excerpt(source, &mid_char_end).is_err());
}

#[test]
fn extracts_all_six_categories_in_english_and_french() {
    // Approvals
    assert!(has_kind(
        "This change must be approved by the owner.",
        ConditionKind::ApprovalRequirement,
        "must be approved"
    ));
    assert!(has_kind(
        "Production edits require approval and sign-off.",
        ConditionKind::ApprovalRequirement,
        "require approval"
    ));
    assert!(has_kind(
        "Production edits require approval and sign-off.",
        ConditionKind::ApprovalRequirement,
        "sign-off"
    ));
    assert!(has_kind(
        "Validation requise et accord de l'équipe sécurité.",
        ConditionKind::ApprovalRequirement,
        "Validation requise"
    ));
    assert!(has_kind(
        "Validation requise et accord de l'équipe sécurité.",
        ConditionKind::ApprovalRequirement,
        "accord de"
    ));

    // Negations
    assert!(has_kind(
        "Never drop tables; do not skip audits; must not push; cannot delete; except no mocks.",
        ConditionKind::Negation,
        "Never"
    ));
    assert!(has_kind(
        "Never drop tables; do not skip audits; must not push; cannot delete; except no mocks.",
        ConditionKind::Negation,
        "do not"
    ));
    assert!(has_kind(
        "Never drop tables; do not skip audits; must not push; cannot delete; except no mocks.",
        ConditionKind::Negation,
        "must not"
    ));
    assert!(has_kind(
        "Never drop tables; do not skip audits; must not push; cannot delete; except no mocks.",
        ConditionKind::Negation,
        "cannot"
    ));
    assert!(has_kind(
        "Never drop tables; do not skip audits; must not push; cannot delete; except no mocks.",
        ConditionKind::Negation,
        "except no"
    ));
    assert!(has_kind(
        "Ne jamais effacer et ne pas ignorer; interdit de forcer sans sauvegarde.",
        ConditionKind::Negation,
        "Ne jamais"
    ));
    assert!(has_kind(
        "Ne jamais effacer et ne pas ignorer; interdit de forcer sans sauvegarde.",
        ConditionKind::Negation,
        "ne pas"
    ));
    assert!(has_kind(
        "Ne jamais effacer et ne pas ignorer; interdit de forcer sans sauvegarde.",
        ConditionKind::Negation,
        "interdit de"
    ));
    assert!(has_kind(
        "Ne jamais effacer et ne pas ignorer; interdit de forcer sans sauvegarde.",
        ConditionKind::Negation,
        "sans sauvegarde"
    ));

    // Thresholds / numbers
    let nums = "Keep p99 <= 500 ms, recall >= 95%, at most 3 attempts, au moins 2 workers, 16 GiB RAM, and 3 retries.";
    assert!(has_kind(
        nums,
        ConditionKind::ThresholdOrNumber,
        "<= 500 ms"
    ));
    assert!(has_kind(nums, ConditionKind::ThresholdOrNumber, ">= 95%"));
    assert!(has_kind(
        nums,
        ConditionKind::ThresholdOrNumber,
        "at most 3 attempts"
    ));
    assert!(has_kind(
        nums,
        ConditionKind::ThresholdOrNumber,
        "au moins 2 workers"
    ));
    assert!(has_kind(nums, ConditionKind::ThresholdOrNumber, "16 GiB"));
    assert!(has_kind(
        nums,
        ConditionKind::ThresholdOrNumber,
        "3 retries"
    ));

    // Exceptions
    assert!(has_kind(
        "Ship unless blocked, except staging, only when green, only if signed.",
        ConditionKind::Exception,
        "unless"
    ));
    assert!(has_kind(
        "Ship unless blocked, except staging, only when green, only if signed.",
        ConditionKind::Exception,
        "except"
    ));
    assert!(has_kind(
        "Ship unless blocked, except staging, only when green, only if signed.",
        ConditionKind::Exception,
        "only when"
    ));
    assert!(has_kind(
        "Ship unless blocked, except staging, only when green, only if signed.",
        ConditionKind::Exception,
        "only if"
    ));
    assert!(has_kind(
        "Déployer sauf incident, à moins que gelé, uniquement si validé, tant que stable.",
        ConditionKind::Exception,
        "sauf"
    ));
    assert!(has_kind(
        "Déployer sauf incident, à moins que gelé, uniquement si validé, tant que stable.",
        ConditionKind::Exception,
        "à moins que"
    ));
    assert!(has_kind(
        "Déployer sauf incident, à moins que gelé, uniquement si validé, tant que stable.",
        ConditionKind::Exception,
        "uniquement si"
    ));
    assert!(has_kind(
        "Déployer sauf incident, à moins que gelé, uniquement si validé, tant que stable.",
        ConditionKind::Exception,
        "tant que"
    ));

    // Dates / deadlines
    assert!(has_kind(
        "Ship on 2026-12-21 and migrate before 2027-01-15.",
        ConditionKind::DateOrDeadline,
        "2026-12-21"
    ));
    assert!(has_kind(
        "Ship on 2026-12-21 and migrate before 2027-01-15.",
        ConditionKind::DateOrDeadline,
        "before 2027-01-15"
    ));
    assert!(has_kind(
        "Terminer avant le 2027-01-15.",
        ConditionKind::DateOrDeadline,
        "avant le 2027-01-15"
    ));

    // Identifiers (URLs ignored)
    let ids = "See #123, !45, FOOTNOTE_TEST_TIMEOUT, v1.2.3, src/foo.rs, crates/a/b.rs and https://example.com/a/b.html.";
    assert!(has_kind(ids, ConditionKind::Identifier, "#123"));
    assert!(has_kind(ids, ConditionKind::Identifier, "!45"));
    assert!(has_kind(
        ids,
        ConditionKind::Identifier,
        "FOOTNOTE_TEST_TIMEOUT"
    ));
    assert!(has_kind(ids, ConditionKind::Identifier, "v1.2.3"));
    assert!(has_kind(ids, ConditionKind::Identifier, "src/foo.rs"));
    assert!(has_kind(ids, ConditionKind::Identifier, "crates/a/b.rs"));
    assert!(
        !extract_conditions(1, ids)
            .iter()
            .any(|c| c.text.contains("example.com"))
    );
}

#[test]
fn distractors_produce_zero_false_conditions() {
    let benign = [
        "Coffee chat notes: everyone appreciated calmer planning and clearer docs.",
        "The build finished without error and without delay before lunch.",
        "The only change was fixing wording across CI/CD onboarding guides.",
        "La réunion s'est déroulée sans erreur et sans délai en version en/fr.",
        "Nous sommes d'accord avec la présentation générale du guide d'accueil.",
    ];
    for text in benign {
        let got = extract_conditions(1, text);
        assert!(got.is_empty(), "unexpected condition in {text:?}: {got:?}");
    }
}

#[test]
fn action_reversing_exception_survives_truncation() {
    let source = "Nightly cleanup removes stale preview artifacts older than the retention window once archiving jobs emit green status checks across every regional storage bucket. Keep the snapshot directory intact only when debugging an incident.";
    let base = baseline_truncate(source, DEFAULT_EVAL_MAX_CHARS);
    assert!(!base.contains("only when"));

    let prov = render_with_provenance(55, source, DEFAULT_EVAL_MAX_CHARS);
    assert!(prov.truncated);
    assert!(prov.rendered.chars().count() <= DEFAULT_EVAL_MAX_CHARS);
    assert!(prov.rendered.contains("only when"));
    assert!(prov.baseline_dropped_conditions >= 1);
}

#[test]
fn render_with_provenance_respects_all_character_caps() {
    let source = "Routine maintenance rotates read replicas every morning after telemetry looks calm across all clusters and caches finish warming. Never force-push main; requires approval; unless rollback is active; before 2027-01-15; <= 500 ms; #744.";
    for cap in [0usize, 1, 10, 24, 40, 80, 120, 180, 500] {
        let r = render_with_provenance(3, source, cap);
        assert!(
            r.rendered.chars().count() <= cap,
            "cap {cap} exceeded: len={} text={:?}",
            r.rendered.chars().count(),
            r.rendered
        );
        if cap == 0 {
            assert!(r.rendered.is_empty());
            assert!(r.truncated);
        }
        if source.chars().count() <= cap {
            assert_eq!(r.rendered, source);
            assert!(!r.truncated);
            assert_eq!(r.omitted_conditions, 0);
        }
    }
}

#[test]
fn evaluation_split_is_clean_and_deterministic() {
    let dev_count = FROZEN_CASES
        .iter()
        .filter(|c| c.split == EvalSplit::Dev)
        .count();
    let ho_count = FROZEN_CASES
        .iter()
        .filter(|c| c.split == EvalSplit::HeldOut)
        .count();
    assert!(dev_count >= 10);
    assert!(ho_count >= 20);

    // Every ground-truth substring must exist verbatim inside its source text.
    for case in FROZEN_CASES {
        for exp in case.expected_conditions {
            assert!(
                case.source_text.contains(exp.verbatim),
                "case {} expected substring {:?} not found in source_text",
                case.id,
                exp.verbatim
            );
        }
    }

    // Strict determinism across repeated runs.
    let run1 = run_eval();
    let run2 = run_eval();
    assert_eq!(run1.to_json(), run2.to_json());

    // Direct helper parity.
    assert_eq!(
        check_preregistered_rule(&run1.held_out, PREREGISTERED_RULE),
        run1.verdict
    );

    // Print report when run with --nocapture; assert committed JSON stays in sync.
    let report_json = run1.to_json();
    let json_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("benchmarks")
        .join("memory-744-provenance.json");
    if json_path.exists() {
        let raw = std::fs::read_to_string(&json_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", json_path.display()));
        let on_disk: serde_json::Value = serde_json::from_str(&raw)
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", json_path.display()));
        assert_eq!(
            on_disk, report_json,
            "docs/benchmarks/memory-744-provenance.json drifted from run_eval()"
        );
    } else if let Ok(pretty) = serde_json::to_string_pretty(&report_json) {
        println!("EVAL_JSON_BEGIN\n{pretty}\nEVAL_JSON_END");
    }
}

#[test]
fn folded_text_ascii_fast_path_and_unicode_fallback() {
    let ascii = super::FoldedText::new("MAX_RETRY_COUNT <= 500 ms before 2027-01-15");
    assert!(ascii.is_ascii_fast_path());
    assert_eq!(
        ascii.len(),
        "MAX_RETRY_COUNT <= 500 ms before 2027-01-15".len()
    );
    assert_eq!(ascii.orig_slice(0, 15), Some("MAX_RETRY_COUNT"));

    let unicode = super::FoldedText::new("Échéance avant le 2027-02-28 ≤ 5 μs");
    assert!(!unicode.is_ascii_fast_path());

    // Verify exact extraction on ASCII fast path including attached units and UPPER_SNAKE.
    let conds = extract_conditions(11, "Set MAX_RETRIES <= 500ms unless 2 attempts fail.");
    assert!(
        conds
            .iter()
            .any(|c| c.kind == ConditionKind::Identifier && c.text == "MAX_RETRIES")
    );
    assert!(
        conds
            .iter()
            .any(|c| c.kind == ConditionKind::ThresholdOrNumber && c.text == "<= 500ms")
    );
    assert!(
        conds
            .iter()
            .any(|c| c.kind == ConditionKind::Exception && c.text == "unless")
    );
    assert!(
        conds
            .iter()
            .any(|c| c.kind == ConditionKind::ThresholdOrNumber && c.text == "2 attempts")
    );

    // Untruncated render preserves exact text and SHA without truncating.
    let text = "Keep latency <= 200ms before 2027-03-01.";
    let r = render_with_provenance(12, text, text.len());
    assert!(!r.truncated);
    assert_eq!(r.rendered, text);
    assert_eq!(r.source_sha256, hash(text.as_bytes()));
    assert_eq!(r.baseline_dropped_conditions, 0);
}
