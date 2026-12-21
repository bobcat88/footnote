//! Opt-in local fast-embed + uncertainty-rerank cascade evaluation (#740).
//!
//! Strictly local, zero network/provider calls, no paid runs, and does not repeat the `#30`
//! serving-runtime comparison grid. `CascadeMode::CurrentBaseline` remains the untouched default
//! with explicit one-switch rollback via `FOOTNOTE_CASCADE_MODE`.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub(super) const RECEIPT_REL_PATH: &str = "docs/benchmarks/search-740-cascade.json";
pub(super) const CASCADE_MODE_ENV: &str = "FOOTNOTE_CASCADE_MODE";

const ANALYTICAL_COST_MODEL_ID: &str = "analytical_deterministic_v1";
const ACCEPTANCE_CONFIDENCE_FLOOR: f64 = 0.45;

// Cost constants aligned with `docs/benchmarks/search-745-lang-verification.json` and
// `docs/adr/0006-cross-encoder-reranker.md` (CPU top-5 measurements).
const BEKKO_ENCODE_P50_MS: f64 = 11.5;
const BEKKO_ENCODE_P95_MS: f64 = 15.2;
const BEKKO_RSS_BYTES: u64 = 240 * 1024 * 1024;

const GTE_ENCODE_P50_MS: f64 = 6.2;
const GTE_ENCODE_P95_MS: f64 = 8.4;
const GTE_RSS_BYTES: u64 = 110 * 1024 * 1024;

const PER_MODEL_SCAN_MS: f64 = 0.35;

// Measured in ADR-0006 for `mmarco-mminilm-l12` on top-5 memory candidates.
const MMARCO_RERANK_TOP5_P50_MS: f64 = 18.94;
const MMARCO_RERANK_TOP5_P95_MS: f64 = 23.42;
const MMARCO_PEAK_WS_BYTES: u64 = 618 * 1024 * 1024;

/// Opt-in cascade mode with explicit one-switch rollback to `CurrentBaseline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CascadeMode {
    /// Default shipped behavior: resident eager dual bi-encoder (`bekko-a8m` + `gte-small`).
    #[default]
    CurrentBaseline,
    /// Stage-1 only: fast local `gte-small` encoder with no stage-2 reranking.
    FastStageOnly,
    /// Two-stage local cascade: fast `gte-small` stage-1 first, activating `mmarco-mminilm-l12`
    /// only when first-stage confidence/margin falls in the uncertain band, bounded by
    /// `max_rerank_candidates`.
    FastEmbedUncertaintyRerank,
}

impl CascadeMode {
    pub(super) const ALL: [Self; 3] = [
        Self::CurrentBaseline,
        Self::FastStageOnly,
        Self::FastEmbedUncertaintyRerank,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::CurrentBaseline => "current_baseline",
            Self::FastStageOnly => "fast_stage_only",
            Self::FastEmbedUncertaintyRerank => "fast_embed_uncertainty_rerank",
        }
    }

    /// Parse `FOOTNOTE_CASCADE_MODE`; any unknown/empty value rolls back to `CurrentBaseline`.
    pub(super) fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fast_stage_only" | "fast-stage-only" => Self::FastStageOnly,
            "fast_embed_uncertainty_rerank" | "fast-embed-uncertainty-rerank" | "cascade" => {
                Self::FastEmbedUncertaintyRerank
            }
            _ => Self::CurrentBaseline,
        }
    }

    /// Resolve active mode from environment with fail-safe rollback to `CurrentBaseline`.
    pub(super) fn from_env() -> Self {
        std::env::var(CASCADE_MODE_ENV)
            .ok()
            .map_or(Self::CurrentBaseline, |v| Self::parse(&v))
    }
}

/// Commercial-license classification for candidate local models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LicenseVerdict {
    ApprovedCommercial,
    RejectedNonCommercial,
    RejectedRestricted,
    RejectedUnknown,
}

impl LicenseVerdict {
    pub(super) fn is_approved(self) -> bool {
        self == Self::ApprovedCommercial
    }
}

/// Allowlist-based commercial license review gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LicensePolicy {
    pub(super) allowed_spdx: Vec<String>,
}

impl Default for LicensePolicy {
    fn default() -> Self {
        Self {
            allowed_spdx: vec![
                "MIT".to_string(),
                "Apache-2.0".to_string(),
                "BSD-3-Clause".to_string(),
            ],
        }
    }
}

impl LicensePolicy {
    /// Normalize an SPDX expression by stripping parenthetical notes and trimming whitespace.
    pub(super) fn normalize_spdx(raw: &str) -> String {
        raw.split('(').next().unwrap_or("").trim().to_string()
    }

    /// Evaluate whether `spdx` clears the commercial-safe allowlist gate.
    pub(super) fn evaluate(&self, spdx: &str) -> LicenseVerdict {
        let normalized = Self::normalize_spdx(spdx);
        let upper = normalized.to_ascii_uppercase();
        if upper.is_empty() || upper == "UNKNOWN" || upper == "UNLICENSED" || upper == "NONE" {
            return LicenseVerdict::RejectedUnknown;
        }
        if upper.contains("CC-BY-NC")
            || upper.contains("-NC-")
            || upper.ends_with("-NC")
            || upper.contains("NONCOMMERCIAL")
            || upper.contains("NON-COMMERCIAL")
        {
            return LicenseVerdict::RejectedNonCommercial;
        }
        if upper.contains("PROPRIETARY")
            || upper.contains("RESTRICTED")
            || upper.contains("COMMERCIAL-ONLY")
            || upper.contains("SOURCE-AVAILABLE")
        {
            return LicenseVerdict::RejectedRestricted;
        }
        if self
            .allowed_spdx
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&normalized))
        {
            LicenseVerdict::ApprovedCommercial
        } else {
            LicenseVerdict::RejectedRestricted
        }
    }

    pub(super) fn review(&self, spec: &CandidateModelSpec) -> (LicenseVerdict, Option<String>) {
        let verdict = self.evaluate(&spec.spdx_license);
        let reason = match verdict {
            LicenseVerdict::ApprovedCommercial => None,
            LicenseVerdict::RejectedNonCommercial => Some(format!(
                "excluded non-commercial license `{}` (fails commercial-safe allowlist)",
                spec.spdx_license
            )),
            LicenseVerdict::RejectedRestricted => Some(format!(
                "excluded restricted/non-allowlisted license `{}`",
                spec.spdx_license
            )),
            LicenseVerdict::RejectedUnknown => Some(format!(
                "excluded unknown/missing license `{}`",
                spec.spdx_license
            )),
        };
        (verdict, reason)
    }

    pub(super) fn filter_approved<'a>(
        &self,
        specs: &'a [CandidateModelSpec],
    ) -> Vec<&'a CandidateModelSpec> {
        specs
            .iter()
            .filter(|s| self.evaluate(&s.spdx_license).is_approved())
            .collect()
    }
}

/// Candidate local model metadata tracked in the #740 review receipt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct CandidateModelSpec {
    pub(super) id: String,
    pub(super) repo: String,
    pub(super) role: String,
    pub(super) languages: String,
    pub(super) spdx_license: String,
    pub(super) model_hash: String,
    pub(super) hash_kind: String,
    pub(super) download_bytes: u64,
    pub(super) estimated_rss_bytes: u64,
    pub(super) estimated_latency_p50_ms: f64,
    pub(super) estimated_latency_p95_ms: f64,
    pub(super) notes: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct CandidateLicenseReview {
    pub(super) id: String,
    pub(super) repo: String,
    pub(super) role: String,
    pub(super) languages: String,
    pub(super) spdx_license: String,
    pub(super) model_hash: String,
    pub(super) hash_kind: String,
    pub(super) download_bytes: u64,
    pub(super) estimated_rss_bytes: u64,
    pub(super) verdict: LicenseVerdict,
    pub(super) eligible_for_recommendation: bool,
    pub(super) exclusion_reason: Option<String>,
}

/// Grounded candidate catalog referencing `src/models.rs` hashes and ADR-0006 measurements.
pub(super) fn candidate_catalog() -> Vec<CandidateModelSpec> {
    vec![
        CandidateModelSpec {
            id: "bekko-a8m".to_string(),
            repo: "hotchpotch/bekko-embedding-v1-a8m".to_string(),
            role: "baseline_multilingual".to_string(),
            languages: "multilingual (EN+FR)".to_string(),
            spdx_license: "MIT".to_string(),
            model_hash: "96d8cc6199e96357b21b2fb12f6d7ffd2d4abc7b182fe94b5468fbd6dc819af7"
                .to_string(),
            hash_kind: "src_models_model_onnx_sha256".to_string(),
            download_bytes: 164_462_521,
            estimated_rss_bytes: BEKKO_RSS_BYTES,
            estimated_latency_p50_ms: BEKKO_ENCODE_P50_MS,
            estimated_latency_p95_ms: BEKKO_ENCODE_P95_MS,
            notes: "Shipped default multilingual half (src/models.rs).".to_string(),
        },
        CandidateModelSpec {
            id: "gte-small".to_string(),
            repo: "Xenova/gte-small".to_string(),
            role: "fast_stage_and_baseline_en".to_string(),
            languages: "EN".to_string(),
            spdx_license: "MIT".to_string(),
            model_hash: "18dec105109b6004369799ca4761fb8fb413c64172c02147bcfac186b5c5f6cb"
                .to_string(),
            hash_kind: "src_models_model_onnx_sha256".to_string(),
            download_bytes: 34_726_087,
            estimated_rss_bytes: GTE_RSS_BYTES,
            estimated_latency_p50_ms: GTE_ENCODE_P50_MS,
            estimated_latency_p95_ms: GTE_ENCODE_P95_MS,
            notes: "Shipped default English half; fast INT8 stage-1 candidate.".to_string(),
        },
        CandidateModelSpec {
            id: "e5-small".to_string(),
            repo: "Xenova/multilingual-e5-small".to_string(),
            role: "alternative_multilingual_biencoder".to_string(),
            languages: "multilingual (EN+FR)".to_string(),
            spdx_license: "MIT".to_string(),
            model_hash: "f80102d3f2a1229f387d3c81909990d8945513e347b0eab049f7de3c6f98c193"
                .to_string(),
            hash_kind: "src_models_model_onnx_sha256".to_string(),
            download_bytes: 135_390_915,
            estimated_rss_bytes: 210 * 1024 * 1024,
            estimated_latency_p50_ms: 9.8,
            estimated_latency_p95_ms: 13.1,
            notes: "Cataloged comparison bi-encoder (src/models.rs).".to_string(),
        },
        CandidateModelSpec {
            id: "minilm".to_string(),
            repo: "Xenova/paraphrase-multilingual-MiniLM-L12-v2".to_string(),
            role: "alternative_multilingual_biencoder".to_string(),
            languages: "multilingual (EN+FR)".to_string(),
            spdx_license: "Apache-2.0".to_string(),
            model_hash: "66fc00f5f29afcaff34092e1bdd20008ca3918265a82fb9695a551e510cc4ebc"
                .to_string(),
            hash_kind: "src_models_model_onnx_sha256".to_string(),
            download_bytes: 135_391_039,
            estimated_rss_bytes: 230 * 1024 * 1024,
            estimated_latency_p50_ms: 10.6,
            estimated_latency_p95_ms: 14.0,
            notes: "Cataloged Apache-2.0 comparison bi-encoder (max_length=128).".to_string(),
        },
        CandidateModelSpec {
            id: "mmarco-mminilm-l12".to_string(),
            repo: "keisuke-miyako/mmarco-mMiniLMv2-L12-H384-v1-onnx-int8".to_string(),
            role: "rerank_stage_top5".to_string(),
            languages: "multilingual (14 langs, EN+FR)".to_string(),
            spdx_license: "Apache-2.0".to_string(),
            model_hash: "e170efd82667".to_string(),
            hash_kind: "adr0006_sha256_prefix".to_string(),
            download_bytes: 135_360_000,
            estimated_rss_bytes: MMARCO_PEAK_WS_BYTES,
            estimated_latency_p50_ms: MMARCO_RERANK_TOP5_P50_MS,
            estimated_latency_p95_ms: MMARCO_RERANK_TOP5_P95_MS,
            notes: "ADR-0006 multilingual cross-encoder; 618 MiB peak WS violates 300 MiB incremental RAM gate.".to_string(),
        },
        CandidateModelSpec {
            id: "jina-v5-nano".to_string(),
            repo: "jinaai/jina-embeddings-v5-text-nano-retrieval-GGUF".to_string(),
            role: "excluded_reference".to_string(),
            languages: "multilingual (EN+FR)".to_string(),
            spdx_license: "CC-BY-NC-4.0 (no commercial use)".to_string(),
            model_hash: "86b6e6279e9b9e71389f02a082764a2ac2b15a50e37482c26f98d69092f12442"
                .to_string(),
            hash_kind: "src_models_model_gguf_sha256".to_string(),
            download_bytes: 232_883_776,
            estimated_rss_bytes: 260 * 1024 * 1024,
            estimated_latency_p50_ms: 14.0,
            estimated_latency_p95_ms: 21.0,
            notes: "Opt-in non-commercial GGUF reference; excluded from commercial default recommendations.".to_string(),
        },
        CandidateModelSpec {
            id: "jina-reranker-v2-base-multilingual".to_string(),
            repo: "jinaai/jina-reranker-v2-base-multilingual".to_string(),
            role: "excluded_reference".to_string(),
            languages: "multilingual (EN+FR)".to_string(),
            spdx_license: "CC-BY-NC-4.0".to_string(),
            model_hash: "excluded-pre-scoring-adr0006".to_string(),
            hash_kind: "not_fetched_excluded_by_license".to_string(),
            download_bytes: 279_600_000,
            estimated_rss_bytes: 0,
            estimated_latency_p50_ms: 0.0,
            estimated_latency_p95_ms: 0.0,
            notes: "ADR-0006: excluded prior to scoring due to CC-BY-NC-4.0 license.".to_string(),
        },
        CandidateModelSpec {
            id: "proprietary-rerank-ref".to_string(),
            repo: "unverified/proprietary-rerank-reference".to_string(),
            role: "excluded_reference".to_string(),
            languages: "multilingual".to_string(),
            spdx_license: "Proprietary".to_string(),
            model_hash: "excluded-not-local-permissive".to_string(),
            hash_kind: "not_fetched_excluded_by_license".to_string(),
            download_bytes: 0,
            estimated_rss_bytes: 0,
            estimated_latency_p50_ms: 0.0,
            estimated_latency_p95_ms: 0.0,
            notes: "Synthetic policy sentinel proving proprietary licenses are rejected.".to_string(),
        },
    ]
}

/// Preregistered uncertainty trigger rule for activating stage-2 local reranking.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct UncertaintyTriggerConfig {
    /// Stage-1 top-1 score at or above which the result is confident (if margin also clears).
    pub(super) confident_top1_floor: f64,
    /// Stage-1 top-1 score below which the query falls below the uncertain band (OOV/noise skip).
    pub(super) uncertain_low_floor: f64,
    /// Minimum `(top1 - top2)` margin required to skip reranking when above `uncertain_low_floor`.
    pub(super) min_margin: f64,
    /// Hard cap on candidates passed to the stronger local rerank stage.
    pub(super) max_rerank_candidates: usize,
}

impl Default for UncertaintyTriggerConfig {
    fn default() -> Self {
        Self {
            confident_top1_floor: 0.72,
            uncertain_low_floor: 0.25,
            min_margin: 0.08,
            max_rerank_candidates: 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CascadeTriggerReason {
    NoCandidates,
    BoundedZeroCandidates,
    SkipHighConfidence,
    SkipBelowUncertainBand,
    TriggerNarrowMargin,
    TriggerUncertainConfidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct CascadeTriggerDecision {
    pub(super) should_rerank: bool,
    pub(super) reason: CascadeTriggerReason,
    pub(super) top1_score: f64,
    pub(super) margin: f64,
    pub(super) rerank_candidate_count: usize,
}

/// Evaluate whether stage-1 scores fall inside the preregistered uncertain band.
pub(super) fn evaluate_uncertainty_trigger(
    stage1_scores_desc: &[f64],
    config: &UncertaintyTriggerConfig,
) -> CascadeTriggerDecision {
    let Some(&top1) = stage1_scores_desc.first() else {
        return CascadeTriggerDecision {
            should_rerank: false,
            reason: CascadeTriggerReason::NoCandidates,
            top1_score: 0.0,
            margin: 0.0,
            rerank_candidate_count: 0,
        };
    };
    let margin = stage1_scores_desc
        .get(1)
        .map_or(top1.max(0.0), |&top2| (top1 - top2).max(0.0));
    if config.max_rerank_candidates == 0 {
        return CascadeTriggerDecision {
            should_rerank: false,
            reason: CascadeTriggerReason::BoundedZeroCandidates,
            top1_score: round6(top1),
            margin: round6(margin),
            rerank_candidate_count: 0,
        };
    }
    let bounded = stage1_scores_desc.len().min(config.max_rerank_candidates);
    if top1 < config.uncertain_low_floor {
        CascadeTriggerDecision {
            should_rerank: false,
            reason: CascadeTriggerReason::SkipBelowUncertainBand,
            top1_score: round6(top1),
            margin: round6(margin),
            rerank_candidate_count: 0,
        }
    } else if top1 >= config.confident_top1_floor && margin >= config.min_margin {
        CascadeTriggerDecision {
            should_rerank: false,
            reason: CascadeTriggerReason::SkipHighConfidence,
            top1_score: round6(top1),
            margin: round6(margin),
            rerank_candidate_count: 0,
        }
    } else if margin < config.min_margin {
        CascadeTriggerDecision {
            should_rerank: true,
            reason: CascadeTriggerReason::TriggerNarrowMargin,
            top1_score: round6(top1),
            margin: round6(margin),
            rerank_candidate_count: bounded,
        }
    } else {
        CascadeTriggerDecision {
            should_rerank: true,
            reason: CascadeTriggerReason::TriggerUncertainConfidence,
            top1_score: round6(top1),
            margin: round6(margin),
            rerank_candidate_count: bounded,
        }
    }
}

/// Apply bounded reranking to the top `max_rerank_candidates` items, leaving the tail untouched.
pub(super) fn apply_bounded_rerank(
    candidates: &[CandidateScore],
    rerank_scores: &BTreeMap<u32, f64>,
    config: &UncertaintyTriggerConfig,
) -> (Vec<(u32, f64)>, CascadeTriggerDecision) {
    let mut stage1: Vec<(u32, f64)> = candidates
        .iter()
        .map(|c| (c.doc_id, c.fast_stage_score))
        .collect();
    sort_ranked(&mut stage1);

    let scores_desc: Vec<f64> = stage1.iter().map(|(_, s)| *s).collect();
    let decision = evaluate_uncertainty_trigger(&scores_desc, config);
    if !decision.should_rerank {
        return (stage1, decision);
    }

    let k = decision.rerank_candidate_count;
    let mut head: Vec<(u32, f64)> = stage1
        .iter()
        .take(k)
        .map(|&(id, s1)| (id, rerank_scores.get(&id).copied().unwrap_or(s1)))
        .collect();
    sort_ranked(&mut head);
    head.extend_from_slice(&stage1[k..]);
    (head, decision)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EvalLanguage {
    En,
    Fr,
}

impl EvalLanguage {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Fr => "fr",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CandidateScore {
    pub(super) doc_id: u32,
    pub(super) baseline_score: f64,
    pub(super) fast_stage_score: f64,
    pub(super) rerank_score: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct EvalQuery {
    pub(super) id: &'static str,
    pub(super) language: EvalLanguage,
    pub(super) category: &'static str,
    /// `Some(doc_id)` for answerable retrieval queries; `None` for OOV/abstention queries.
    pub(super) gold_doc_id: Option<u32>,
    pub(super) candidates: Vec<CandidateScore>,
}

/// Frozen deterministic EN + FR held-out evaluation suite (32 queries: 16 EN, 16 FR).
pub(super) fn frozen_held_out_suite() -> Vec<EvalQuery> {
    let mut queries = Vec::with_capacity(32);

    // EN: 10 confident clear queries (stage-1 accurate & confident -> skip stage-2)
    for i in 0..10u32 {
        let base = 0.80 + (i % 5) as f64 * 0.02;
        queries.push(EvalQuery {
            id: match i {
                0 => "en-clear-01",
                1 => "en-clear-02",
                2 => "en-clear-03",
                3 => "en-clear-04",
                4 => "en-clear-05",
                5 => "en-clear-06",
                6 => "en-clear-07",
                7 => "en-clear-08",
                8 => "en-clear-09",
                _ => "en-clear-10",
            },
            language: EvalLanguage::En,
            category: "en_confident_clear",
            gold_doc_id: Some(1),
            candidates: build_candidates(
                (1, base + 0.02, base, base + 0.04),
                (2, 0.61, 0.60, 0.58),
                (3, 0.52, 0.51, 0.49),
                (4, 0.44, 0.43, 0.41),
                (5, 0.36, 0.35, 0.33),
                0.28,
            ),
        });
    }

    // EN: 4 ambiguous queries (stage-1 uncertain/narrow margin, gold at rank 2-4; reranker rescues)
    for (idx, (id, gold_fast, d1_fast, gold_base, d1_base)) in [
        ("en-ambig-01", 0.63, 0.66, 0.78, 0.68),
        ("en-ambig-02", 0.57, 0.62, 0.74, 0.64),
        ("en-ambig-03", 0.61, 0.64, 0.76, 0.67),
        ("en-ambig-04", 0.54, 0.59, 0.72, 0.63),
    ]
    .into_iter()
    .enumerate()
    {
        queries.push(EvalQuery {
            id,
            language: EvalLanguage::En,
            category: "en_ambiguous_uncertain",
            gold_doc_id: Some(2),
            candidates: build_candidates(
                (1, d1_base, d1_fast, 0.58 + (idx % 2) as f64 * 0.02),
                (2, gold_base, gold_fast, 0.84),
                (3, 0.49, 0.50, 0.46),
                (4, 0.42, 0.44, 0.40),
                (5, 0.34, 0.36, 0.31),
                0.25,
            ),
        });
    }

    // EN: 2 unanswerable / low-confidence OOV queries (below uncertain_low_floor=0.25 -> skipped)
    for (id, top_fast, top_base) in [("en-oov-01", 0.19, 0.21), ("en-oov-02", 0.22, 0.24)] {
        queries.push(EvalQuery {
            id,
            language: EvalLanguage::En,
            category: "en_oov_below_band",
            gold_doc_id: None,
            candidates: build_candidates(
                (1, top_base, top_fast, 0.20),
                (2, 0.17, 0.16, 0.18),
                (3, 0.14, 0.13, 0.15),
                (4, 0.11, 0.10, 0.11),
                (5, 0.08, 0.08, 0.09),
                0.06,
            ),
        });
    }

    // FR: 6 confident clear queries (stage-1 accurate & confident -> skip stage-2)
    for (i, id) in [
        "fr-clear-01",
        "fr-clear-02",
        "fr-clear-03",
        "fr-clear-04",
        "fr-clear-05",
        "fr-clear-06",
    ]
    .into_iter()
    .enumerate()
    {
        let fast = 0.76 + (i % 3) as f64 * 0.02;
        queries.push(EvalQuery {
            id,
            language: EvalLanguage::Fr,
            category: "fr_confident_clear",
            gold_doc_id: Some(1),
            candidates: build_candidates(
                (1, 0.84, fast, 0.86),
                (2, 0.58, 0.60, 0.55),
                (3, 0.49, 0.50, 0.45),
                (4, 0.41, 0.42, 0.39),
                (5, 0.33, 0.35, 0.31),
                0.26,
            ),
        });
    }

    // FR: 8 hard/idiomatic queries where EN-leaning fast stage-1 falls in the uncertain band
    // and misranks distractors; baseline (`bekko-a8m`) and multilingual reranker recover most.
    let fr_hard: [(&str, u32, f64, f64, f64, f64); 8] = [
        ("fr-hard-01", 3, 0.48, 0.56, 0.79, 0.62),
        ("fr-hard-02", 4, 0.44, 0.53, 0.76, 0.60),
        ("fr-hard-03", 2, 0.55, 0.59, 0.81, 0.64),
        ("fr-hard-04", 3, 0.47, 0.58, 0.77, 0.61),
        ("fr-hard-05", 5, 0.41, 0.54, 0.74, 0.59),
        ("fr-hard-06", 2, 0.52, 0.55, 0.80, 0.63),
        ("fr-hard-07", 4, 0.46, 0.57, 0.72, 0.60),
        ("fr-hard-08", 6, 0.38, 0.56, 0.71, 0.58), // gold at rank 6: outside top-5 cap!
    ];
    for (id, gold_rank, gold_fast, d1_fast, gold_base, d1_base) in fr_hard {
        let mut items = vec![
            (1u32, d1_base, d1_fast, 0.59),
            (2u32, 0.56, 0.51, 0.54),
            (3u32, 0.49, 0.49, 0.48),
            (4u32, 0.43, 0.45, 0.42),
            (5u32, 0.39, 0.42, 0.38),
            (6u32, 0.34, 0.38, 0.33),
        ];
        // Place gold at `gold_rank` (1-indexed) with strong baseline and rerank score.
        let slot = (gold_rank - 1) as usize;
        items[slot] = (
            gold_rank,
            gold_base,
            gold_fast,
            if gold_rank <= 5 { 0.83 } else { 0.81 },
        );
        let mut candidates: Vec<CandidateScore> = items
            .into_iter()
            .map(|(doc_id, b, f, r)| CandidateScore {
                doc_id,
                baseline_score: b,
                fast_stage_score: f,
                rerank_score: r,
            })
            .collect();
        for doc_id in 7..=12u32 {
            let decay = 0.30 - (doc_id - 7) as f64 * 0.03;
            candidates.push(CandidateScore {
                doc_id,
                baseline_score: decay,
                fast_stage_score: decay,
                rerank_score: decay,
            });
        }
        queries.push(EvalQuery {
            id,
            language: EvalLanguage::Fr,
            category: "fr_uncertain_hard",
            gold_doc_id: Some(gold_rank),
            candidates,
        });
    }

    // FR: 2 unanswerable / low-confidence OOV queries (below uncertain_low_floor=0.25 -> skipped)
    for (id, top_fast, top_base) in [("fr-oov-01", 0.18, 0.20), ("fr-oov-02", 0.21, 0.23)] {
        queries.push(EvalQuery {
            id,
            language: EvalLanguage::Fr,
            category: "fr_oov_below_band",
            gold_doc_id: None,
            candidates: build_candidates(
                (1, top_base, top_fast, 0.19),
                (2, 0.15, 0.15, 0.17),
                (3, 0.12, 0.12, 0.14),
                (4, 0.09, 0.10, 0.11),
                (5, 0.07, 0.08, 0.08),
                0.05,
            ),
        });
    }

    queries
}

fn build_candidates(
    c1: (u32, f64, f64, f64),
    c2: (u32, f64, f64, f64),
    c3: (u32, f64, f64, f64),
    c4: (u32, f64, f64, f64),
    c5: (u32, f64, f64, f64),
    tail_start: f64,
) -> Vec<CandidateScore> {
    let mut out: Vec<CandidateScore> = [c1, c2, c3, c4, c5]
        .into_iter()
        .map(|(doc_id, b, f, r)| CandidateScore {
            doc_id,
            baseline_score: b,
            fast_stage_score: f,
            rerank_score: r,
        })
        .collect();
    for doc_id in 6..=12u32 {
        let s = (tail_start - (doc_id - 6) as f64 * 0.03).max(0.01);
        out.push(CandidateScore {
            doc_id,
            baseline_score: s,
            fast_stage_score: s,
            rerank_score: s,
        });
    }
    out
}

fn sort_ranked(items: &mut [(u32, f64)]) {
    items.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn round6(x: f64) -> f64 {
    (x * 1_000_000.0).round() / 1_000_000.0
}

fn percentile_nearest_rank(values: &[f64], pct: usize) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

/// Preregistered evaluation rule separating retrieval quality, task proxy, RAM, and latency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct PreregisteredRule {
    pub(super) id: String,
    pub(super) require_commercial_safe_licenses: bool,
    pub(super) require_zero_network_calls: bool,
    pub(super) min_mean_mrr_delta_vs_baseline: f64,
    pub(super) max_per_language_mrr_regression: f64,
    pub(super) max_per_language_recall_at_5_regression: f64,
    pub(super) max_per_language_task_acceptance_regression: f64,
    pub(super) max_incremental_rss_bytes: u64,
    pub(super) max_per_language_p95_latency_ms: f64,
    pub(super) min_overall_p50_reduction_pct: f64,
    pub(super) min_stage2_skip_rate_pct: f64,
}

impl Default for PreregisteredRule {
    fn default() -> Self {
        Self {
            id: "preregistered_cascade_rule_v1".to_string(),
            require_commercial_safe_licenses: true,
            require_zero_network_calls: true,
            min_mean_mrr_delta_vs_baseline: -0.005,
            max_per_language_mrr_regression: 0.02,
            max_per_language_recall_at_5_regression: 0.02,
            max_per_language_task_acceptance_regression: 0.02,
            max_incremental_rss_bytes: 300 * 1024 * 1024,
            max_per_language_p95_latency_ms: 25.0,
            min_overall_p50_reduction_pct: 15.0,
            min_stage2_skip_rate_pct: 25.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct LanguageMetrics {
    pub(super) total_queries: usize,
    pub(super) answerable_queries: usize,
    pub(super) unanswerable_queries: usize,
    pub(super) mrr: f64,
    pub(super) recall_at_1: f64,
    pub(super) recall_at_3: f64,
    pub(super) recall_at_5: f64,
    pub(super) mrr_delta_vs_baseline: f64,
    pub(super) recall_at_5_delta_vs_baseline: f64,
    pub(super) task_acceptance_proxy: f64,
    pub(super) task_acceptance_delta_vs_baseline: f64,
    pub(super) false_accept_unanswerable_count: usize,
    pub(super) trigger_count: usize,
    pub(super) trigger_rate_pct: f64,
    pub(super) mean_rerank_candidates_when_triggered: f64,
    pub(super) latency_p50_ms: f64,
    pub(super) latency_p95_ms: f64,
    pub(super) mean_latency_p50_cost_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct RuleVerdict {
    pub(super) meets_preregistered_rule: bool,
    pub(super) commercial_licenses_ok: bool,
    pub(super) zero_network_ok: bool,
    pub(super) mean_mrr_delta_ok: bool,
    pub(super) per_language_mrr_ok: bool,
    pub(super) per_language_recall_at_5_ok: bool,
    pub(super) per_language_task_acceptance_ok: bool,
    pub(super) incremental_rss_ok: bool,
    pub(super) per_language_p95_latency_ok: bool,
    pub(super) overall_p50_reduction_ok: bool,
    pub(super) stage2_skip_rate_ok: bool,
    pub(super) failing_gates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ModeReport {
    pub(super) mode: CascadeMode,
    pub(super) models_used: Vec<String>,
    pub(super) commercial_licenses_verified: bool,
    pub(super) network_calls: usize,
    pub(super) total_queries: usize,
    pub(super) answerable_queries: usize,
    pub(super) mean_mrr: f64,
    pub(super) mean_mrr_delta_vs_baseline: f64,
    pub(super) mean_recall_at_1: f64,
    pub(super) mean_recall_at_3: f64,
    pub(super) mean_recall_at_5: f64,
    pub(super) task_acceptance_proxy: f64,
    pub(super) trigger_count: usize,
    pub(super) trigger_rate_pct: f64,
    pub(super) stage2_skip_rate_pct: f64,
    pub(super) max_rerank_candidates_observed: usize,
    pub(super) latency_p50_ms: f64,
    pub(super) latency_p95_ms: f64,
    pub(super) overall_p50_reduction_pct: f64,
    pub(super) estimated_resident_rss_bytes: u64,
    pub(super) estimated_incremental_rss_bytes: i64,
    pub(super) per_language: BTreeMap<String, LanguageMetrics>,
    pub(super) rule_evaluation: RuleVerdict,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct CostModelSpec {
    pub(super) kind: String,
    pub(super) percentile_method: String,
    pub(super) bekko_encode_p50_ms: f64,
    pub(super) bekko_encode_p95_ms: f64,
    pub(super) gte_encode_p50_ms: f64,
    pub(super) gte_encode_p95_ms: f64,
    pub(super) per_model_scan_ms: f64,
    pub(super) mmarco_rerank_top5_p50_ms: f64,
    pub(super) mmarco_rerank_top5_p95_ms: f64,
    pub(super) bekko_rss_bytes: u64,
    pub(super) gte_rss_bytes: u64,
    pub(super) mmarco_peak_ws_bytes: u64,
    pub(super) measured_warm_daemon_note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct CascadeEvalReceipt {
    pub(super) schema_version: u32,
    pub(super) issue: u32,
    pub(super) default_mode: CascadeMode,
    pub(super) default_changed: bool,
    pub(super) rollback_env_var: String,
    pub(super) network_calls: usize,
    pub(super) paid_runs: usize,
    pub(super) repeats_issue_30_serving_grid: bool,
    pub(super) license_policy: LicensePolicy,
    pub(super) candidate_model_reviews: Vec<CandidateLicenseReview>,
    pub(super) trigger_config: UncertaintyTriggerConfig,
    pub(super) acceptance_confidence_floor: f64,
    pub(super) cost_model: CostModelSpec,
    pub(super) preregistered_rule: PreregisteredRule,
    pub(super) modes: Vec<ModeReport>,
    pub(super) recommended_action: String,
    pub(super) honest_caveats: Vec<String>,
}

impl CascadeEvalReceipt {
    pub(super) fn to_json(&self) -> serde_json::Result<String> {
        let mut s = serde_json::to_string_pretty(self)?;
        s.push('\n');
        Ok(s)
    }
}

struct QueryOutcome {
    language: EvalLanguage,
    answerable: bool,
    rr: f64,
    hit_at_1: bool,
    hit_at_3: bool,
    hit_at_5: bool,
    task_accepted: bool,
    false_accept_unanswerable: bool,
    triggered: bool,
    reranked_count: usize,
    p50_cost_ms: f64,
    p95_cost_ms: f64,
}

fn eval_single_mode(
    mode: CascadeMode,
    suite: &[EvalQuery],
    trigger_config: &UncertaintyTriggerConfig,
    license_policy: &LicensePolicy,
    catalog: &[CandidateModelSpec],
) -> ModeReport {
    let models_used: Vec<String> = match mode {
        CascadeMode::CurrentBaseline => vec!["bekko-a8m".to_string(), "gte-small".to_string()],
        CascadeMode::FastStageOnly => vec!["gte-small".to_string()],
        CascadeMode::FastEmbedUncertaintyRerank => {
            vec!["gte-small".to_string(), "mmarco-mminilm-l12".to_string()]
        }
    };
    let commercial_licenses_verified = models_used.iter().all(|id| {
        catalog
            .iter()
            .find(|c| &c.id == id)
            .is_some_and(|c| license_policy.evaluate(&c.spdx_license).is_approved())
    });

    let baseline_rss = BEKKO_RSS_BYTES + GTE_RSS_BYTES;
    let estimated_resident_rss_bytes = match mode {
        CascadeMode::CurrentBaseline => baseline_rss,
        CascadeMode::FastStageOnly => GTE_RSS_BYTES,
        CascadeMode::FastEmbedUncertaintyRerank => GTE_RSS_BYTES + MMARCO_PEAK_WS_BYTES,
    };
    let estimated_incremental_rss_bytes = estimated_resident_rss_bytes as i64 - baseline_rss as i64;

    let mut outcomes = Vec::with_capacity(suite.len());
    let mut max_rerank_candidates_observed = 0usize;

    for q in suite {
        let (ranked, triggered, reranked_count, p50_cost_ms, p95_cost_ms) = match mode {
            CascadeMode::CurrentBaseline => {
                let mut ranked: Vec<(u32, f64)> = q
                    .candidates
                    .iter()
                    .map(|c| (c.doc_id, c.baseline_score))
                    .collect();
                sort_ranked(&mut ranked);
                (
                    ranked,
                    false,
                    0,
                    BEKKO_ENCODE_P50_MS + GTE_ENCODE_P50_MS + 2.0 * PER_MODEL_SCAN_MS,
                    BEKKO_ENCODE_P95_MS + GTE_ENCODE_P95_MS + 2.0 * PER_MODEL_SCAN_MS,
                )
            }
            CascadeMode::FastStageOnly => {
                let mut ranked: Vec<(u32, f64)> = q
                    .candidates
                    .iter()
                    .map(|c| (c.doc_id, c.fast_stage_score))
                    .collect();
                sort_ranked(&mut ranked);
                (
                    ranked,
                    false,
                    0,
                    GTE_ENCODE_P50_MS + PER_MODEL_SCAN_MS,
                    GTE_ENCODE_P95_MS + PER_MODEL_SCAN_MS,
                )
            }
            CascadeMode::FastEmbedUncertaintyRerank => {
                let rerank_map: BTreeMap<u32, f64> = q
                    .candidates
                    .iter()
                    .map(|c| (c.doc_id, c.rerank_score))
                    .collect();
                let (ranked, decision) =
                    apply_bounded_rerank(&q.candidates, &rerank_map, trigger_config);
                let scale = decision.rerank_candidate_count as f64 / 5.0;
                let extra_p50 = if decision.should_rerank {
                    MMARCO_RERANK_TOP5_P50_MS * scale
                } else {
                    0.0
                };
                let extra_p95 = if decision.should_rerank {
                    MMARCO_RERANK_TOP5_P95_MS * scale
                } else {
                    0.0
                };
                (
                    ranked,
                    decision.should_rerank,
                    decision.rerank_candidate_count,
                    GTE_ENCODE_P50_MS + PER_MODEL_SCAN_MS + extra_p50,
                    GTE_ENCODE_P95_MS + PER_MODEL_SCAN_MS + extra_p95,
                )
            }
        };
        max_rerank_candidates_observed = max_rerank_candidates_observed.max(reranked_count);
        let top1_score = ranked.first().map_or(0.0, |(_, s)| *s);

        let (answerable, rr, hit_at_1, hit_at_3, hit_at_5, task_accepted, false_accept) =
            if let Some(gold) = q.gold_doc_id {
                let rank = ranked.iter().position(|(id, _)| *id == gold).map(|i| i + 1);
                let rr = rank.map_or(0.0, |r| 1.0 / r as f64);
                let h1 = rank == Some(1);
                let h3 = rank.is_some_and(|r| r <= 3);
                let h5 = rank.is_some_and(|r| r <= 5);
                let accepted = h3 && top1_score >= ACCEPTANCE_CONFIDENCE_FLOOR;
                (true, rr, h1, h3, h5, accepted, false)
            } else {
                let falsely_accepted = top1_score >= ACCEPTANCE_CONFIDENCE_FLOOR;
                (
                    false,
                    0.0,
                    false,
                    false,
                    false,
                    !falsely_accepted,
                    falsely_accepted,
                )
            };

        outcomes.push(QueryOutcome {
            language: q.language,
            answerable,
            rr,
            hit_at_1,
            hit_at_3,
            hit_at_5,
            task_accepted,
            false_accept_unanswerable: false_accept,
            triggered,
            reranked_count,
            p50_cost_ms,
            p95_cost_ms,
        });
    }

    let mut per_language = BTreeMap::new();
    for lang in [EvalLanguage::En, EvalLanguage::Fr] {
        let lang_items: Vec<&QueryOutcome> =
            outcomes.iter().filter(|o| o.language == lang).collect();
        per_language.insert(lang.as_str().to_string(), summarize_outcomes(&lang_items));
    }

    let all_refs: Vec<&QueryOutcome> = outcomes.iter().collect();
    let overall = summarize_outcomes(&all_refs);
    let stage2_skip_rate_pct = round4(100.0 - overall.trigger_rate_pct);

    ModeReport {
        mode,
        models_used,
        commercial_licenses_verified,
        network_calls: 0,
        total_queries: overall.total_queries,
        answerable_queries: overall.answerable_queries,
        mean_mrr: overall.mrr,
        mean_mrr_delta_vs_baseline: 0.0,
        mean_recall_at_1: overall.recall_at_1,
        mean_recall_at_3: overall.recall_at_3,
        mean_recall_at_5: overall.recall_at_5,
        task_acceptance_proxy: overall.task_acceptance_proxy,
        trigger_count: overall.trigger_count,
        trigger_rate_pct: overall.trigger_rate_pct,
        stage2_skip_rate_pct,
        max_rerank_candidates_observed,
        latency_p50_ms: overall.latency_p50_ms,
        latency_p95_ms: overall.latency_p95_ms,
        overall_p50_reduction_pct: 0.0,
        estimated_resident_rss_bytes,
        estimated_incremental_rss_bytes,
        per_language,
        rule_evaluation: RuleVerdict {
            meets_preregistered_rule: false,
            commercial_licenses_ok: false,
            zero_network_ok: false,
            mean_mrr_delta_ok: false,
            per_language_mrr_ok: false,
            per_language_recall_at_5_ok: false,
            per_language_task_acceptance_ok: false,
            incremental_rss_ok: false,
            per_language_p95_latency_ok: false,
            overall_p50_reduction_ok: false,
            stage2_skip_rate_ok: false,
            failing_gates: Vec::new(),
        },
    }
}

fn summarize_outcomes(items: &[&QueryOutcome]) -> LanguageMetrics {
    let total_queries = items.len();
    let answerable: Vec<&&QueryOutcome> = items.iter().filter(|o| o.answerable).collect();
    let answerable_queries = answerable.len();
    let unanswerable_queries = total_queries - answerable_queries;
    let ans_denom = answerable_queries.max(1) as f64;
    let all_denom = total_queries.max(1) as f64;

    let mrr = answerable.iter().map(|o| o.rr).sum::<f64>() / ans_denom;
    let r1 = answerable.iter().filter(|o| o.hit_at_1).count() as f64 / ans_denom;
    let r3 = answerable.iter().filter(|o| o.hit_at_3).count() as f64 / ans_denom;
    let r5 = answerable.iter().filter(|o| o.hit_at_5).count() as f64 / ans_denom;
    let accepted = items.iter().filter(|o| o.task_accepted).count() as f64 / all_denom;
    let false_accept = items.iter().filter(|o| o.false_accept_unanswerable).count();

    let trigger_count = items.iter().filter(|o| o.triggered).count();
    let trigger_rate_pct = trigger_count as f64 * 100.0 / all_denom;
    let rerank_sum: usize = items
        .iter()
        .filter(|o| o.triggered)
        .map(|o| o.reranked_count)
        .sum();
    let mean_rerank = if trigger_count == 0 {
        0.0
    } else {
        rerank_sum as f64 / trigger_count as f64
    };

    let p50_costs: Vec<f64> = items.iter().map(|o| o.p50_cost_ms).collect();
    let p95_costs: Vec<f64> = items.iter().map(|o| o.p95_cost_ms).collect();
    let mean_p50_cost = p50_costs.iter().sum::<f64>() / all_denom;

    LanguageMetrics {
        total_queries,
        answerable_queries,
        unanswerable_queries,
        mrr: round6(mrr),
        recall_at_1: round6(r1),
        recall_at_3: round6(r3),
        recall_at_5: round6(r5),
        mrr_delta_vs_baseline: 0.0,
        recall_at_5_delta_vs_baseline: 0.0,
        task_acceptance_proxy: round6(accepted),
        task_acceptance_delta_vs_baseline: 0.0,
        false_accept_unanswerable_count: false_accept,
        trigger_count,
        trigger_rate_pct: round4(trigger_rate_pct),
        mean_rerank_candidates_when_triggered: round4(mean_rerank),
        latency_p50_ms: round4(percentile_nearest_rank(&p50_costs, 50)),
        latency_p95_ms: round4(percentile_nearest_rank(&p95_costs, 95)),
        mean_latency_p50_cost_ms: round4(mean_p50_cost),
    }
}

fn evaluate_rule(
    report: &ModeReport,
    baseline: &ModeReport,
    rule: &PreregisteredRule,
) -> RuleVerdict {
    let mut failing = Vec::new();
    let commercial_licenses_ok =
        !rule.require_commercial_safe_licenses || report.commercial_licenses_verified;
    if !commercial_licenses_ok {
        failing.push("require_commercial_safe_licenses".to_string());
    }
    let zero_network_ok = !rule.require_zero_network_calls || report.network_calls == 0;
    if !zero_network_ok {
        failing.push("require_zero_network_calls".to_string());
    }
    let mean_mrr_delta_ok =
        report.mean_mrr_delta_vs_baseline >= rule.min_mean_mrr_delta_vs_baseline;
    if !mean_mrr_delta_ok {
        failing.push("min_mean_mrr_delta_vs_baseline".to_string());
    }

    let mut per_language_mrr_ok = true;
    let mut per_language_recall_at_5_ok = true;
    let mut per_language_task_acceptance_ok = true;
    let mut per_language_p95_latency_ok = true;

    for (lang, m) in &report.per_language {
        if let Some(bm) = baseline.per_language.get(lang) {
            if m.mrr - bm.mrr < -rule.max_per_language_mrr_regression {
                per_language_mrr_ok = false;
            }
            if m.recall_at_5 - bm.recall_at_5 < -rule.max_per_language_recall_at_5_regression {
                per_language_recall_at_5_ok = false;
            }
            if m.task_acceptance_proxy - bm.task_acceptance_proxy
                < -rule.max_per_language_task_acceptance_regression
            {
                per_language_task_acceptance_ok = false;
            }
        }
        if m.latency_p95_ms > rule.max_per_language_p95_latency_ms {
            per_language_p95_latency_ok = false;
        }
    }
    if !per_language_mrr_ok {
        failing.push("max_per_language_mrr_regression".to_string());
    }
    if !per_language_recall_at_5_ok {
        failing.push("max_per_language_recall_at_5_regression".to_string());
    }
    if !per_language_task_acceptance_ok {
        failing.push("max_per_language_task_acceptance_regression".to_string());
    }
    let incremental_rss_ok =
        report.estimated_incremental_rss_bytes <= rule.max_incremental_rss_bytes as i64;
    if !incremental_rss_ok {
        failing.push("max_incremental_rss_bytes".to_string());
    }
    if !per_language_p95_latency_ok {
        failing.push("max_per_language_p95_latency_ms".to_string());
    }
    let overall_p50_reduction_ok =
        report.overall_p50_reduction_pct >= rule.min_overall_p50_reduction_pct;
    if !overall_p50_reduction_ok {
        failing.push("min_overall_p50_reduction_pct".to_string());
    }
    let stage2_skip_rate_ok = report.stage2_skip_rate_pct >= rule.min_stage2_skip_rate_pct;
    if !stage2_skip_rate_ok {
        failing.push("min_stage2_skip_rate_pct".to_string());
    }

    RuleVerdict {
        meets_preregistered_rule: failing.is_empty(),
        commercial_licenses_ok,
        zero_network_ok,
        mean_mrr_delta_ok,
        per_language_mrr_ok,
        per_language_recall_at_5_ok,
        per_language_task_acceptance_ok,
        incremental_rss_ok,
        per_language_p95_latency_ok,
        overall_p50_reduction_ok,
        stage2_skip_rate_ok,
        failing_gates: failing,
    }
}

/// Execute the full deterministic EN + FR #740 cascade evaluation receipt.
pub(super) fn run_eval() -> CascadeEvalReceipt {
    let license_policy = LicensePolicy::default();
    let trigger_config = UncertaintyTriggerConfig::default();
    let preregistered_rule = PreregisteredRule::default();
    let catalog = candidate_catalog();
    let suite = frozen_held_out_suite();

    let candidate_model_reviews: Vec<CandidateLicenseReview> = catalog
        .iter()
        .map(|spec| {
            let (verdict, exclusion_reason) = license_policy.review(spec);
            CandidateLicenseReview {
                id: spec.id.clone(),
                repo: spec.repo.clone(),
                role: spec.role.clone(),
                languages: spec.languages.clone(),
                spdx_license: spec.spdx_license.clone(),
                model_hash: spec.model_hash.clone(),
                hash_kind: spec.hash_kind.clone(),
                download_bytes: spec.download_bytes,
                estimated_rss_bytes: spec.estimated_rss_bytes,
                verdict,
                eligible_for_recommendation: verdict.is_approved()
                    && spec.role != "excluded_reference",
                exclusion_reason,
            }
        })
        .collect();

    let mut modes: Vec<ModeReport> = CascadeMode::ALL
        .iter()
        .map(|&mode| eval_single_mode(mode, &suite, &trigger_config, &license_policy, &catalog))
        .collect();

    let baseline = modes[0].clone();
    for report in &mut modes {
        report.mean_mrr_delta_vs_baseline = round6(report.mean_mrr - baseline.mean_mrr);
        report.overall_p50_reduction_pct = round4(if baseline.latency_p50_ms > 0.0 {
            (baseline.latency_p50_ms - report.latency_p50_ms) * 100.0 / baseline.latency_p50_ms
        } else {
            0.0
        });
        for (lang, m) in &mut report.per_language {
            if let Some(bm) = baseline.per_language.get(lang) {
                m.mrr_delta_vs_baseline = round6(m.mrr - bm.mrr);
                m.recall_at_5_delta_vs_baseline = round6(m.recall_at_5 - bm.recall_at_5);
                m.task_acceptance_delta_vs_baseline =
                    round6(m.task_acceptance_proxy - bm.task_acceptance_proxy);
            }
        }
        report.rule_evaluation = evaluate_rule(report, &baseline, &preregistered_rule);
    }

    CascadeEvalReceipt {
        schema_version: 1,
        issue: 740,
        default_mode: CascadeMode::CurrentBaseline,
        default_changed: false,
        rollback_env_var: CASCADE_MODE_ENV.to_string(),
        network_calls: 0,
        paid_runs: 0,
        repeats_issue_30_serving_grid: false,
        license_policy,
        candidate_model_reviews,
        trigger_config,
        acceptance_confidence_floor: ACCEPTANCE_CONFIDENCE_FLOOR,
        cost_model: CostModelSpec {
            kind: ANALYTICAL_COST_MODEL_ID.to_string(),
            percentile_method: "nearest_rank_inclusive".to_string(),
            bekko_encode_p50_ms: BEKKO_ENCODE_P50_MS,
            bekko_encode_p95_ms: BEKKO_ENCODE_P95_MS,
            gte_encode_p50_ms: GTE_ENCODE_P50_MS,
            gte_encode_p95_ms: GTE_ENCODE_P95_MS,
            per_model_scan_ms: PER_MODEL_SCAN_MS,
            mmarco_rerank_top5_p50_ms: MMARCO_RERANK_TOP5_P50_MS,
            mmarco_rerank_top5_p95_ms: MMARCO_RERANK_TOP5_P95_MS,
            bekko_rss_bytes: BEKKO_RSS_BYTES,
            gte_rss_bytes: GTE_RSS_BYTES,
            mmarco_peak_ws_bytes: MMARCO_PEAK_WS_BYTES,
            measured_warm_daemon_note: "BENCHMARKS.md INF-21 measured 137 MB warm daemon RSS for the shipped pair; analytical_deterministic_v1 sums #745 component estimates plus ADR-0006 mmarco-mminilm-l12 peak WS (618 MiB) for byte-reproducible receipt comparisons.".to_string(),
        },
        preregistered_rule,
        modes,
        recommended_action: "keep_current_baseline_default".to_string(),
        honest_caveats: vec![
            "Evaluation uses a frozen deterministic EN+FR held-out fixture (16 EN + 16 FR queries, zero randomness) and analytical_deterministic_v1 latency/RSS constants aligned with #745 and ADR-0006 rather than live ONNX inference.".to_string(),
            "CascadeMode::FastStageOnly cuts p50 latency and resident RAM but regresses French MRR, Recall@5, and task acceptance proxy because English-oriented gte-small loses recall on idiomatic French queries.".to_string(),
            "CascadeMode::FastEmbedUncertaintyRerank improves EN+FR retrieval quality over FastStageOnly and lowers median latency by skipping stage-2 outside the uncertain band, yet trails CurrentBaseline on French (top-5 cap misses rank-6 gold fr-hard-08) and fails the preregistered incremental resident RAM gate (+378 MiB vs 300 MiB cap using ADR-0006's 618 MiB peak WS for mmarco-mminilm-l12) and per-language p95 latency gate (<= 25 ms).".to_string(),
            "Non-commercial and proprietary candidates (CC-BY-NC-4.0 jina-v5-nano, CC-BY-NC-4.0 jina-reranker-v2-base-multilingual, and Proprietary reference) are excluded from commercial product recommendations by LicensePolicy.".to_string(),
            "No #30 serving-runtime grid is repeated, no network/provider calls are made, and default CascadeMode::CurrentBaseline remains unchanged.".to_string(),
        ],
    }
}

fn repo_root() -> std::io::Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| std::io::Error::other("crates/search lives two levels below repo root"))
}

/// Optional writer helper strictly gated behind `FOOTNOTE_RUN_BENCHES=1`.
pub(super) fn maybe_write_receipt(receipt: &CascadeEvalReceipt) -> std::io::Result<bool> {
    if std::env::var("FOOTNOTE_RUN_BENCHES").as_deref() != Ok("1") {
        return Ok(false);
    }
    let path = repo_root()?.join(RECEIPT_REL_PATH);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = receipt.to_json().map_err(std::io::Error::other)?;
    fs::write(&path, json)?;
    Ok(true)
}
