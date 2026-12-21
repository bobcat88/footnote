//! Frozen deterministic bilingual evaluation harness for language-aware verification (#745).
//!
//! Two complementary evaluations run with zero randomness, zero wall-clock drift, and zero live
//! ONNX weight dependency:
//! 1. Retrieval-quality simulation through Footnote's real `Dense::blend_weighted` + `fuse`
//!    pipeline on a frozen bilingual suite (French, English, FR/EN code-switched + edge cases:
//!    unknown language, mixed language, empty query, unavailable model).
//! 2. Routing and encoder-call accounting over the real SHA-256-pinned 150-query #79 dataset
//!    (`bench/datasets/fr_en_memory_eval_v1.json`).
use super::super::fuse::{Cand, Dense, DenseMeta, OwnedMeta, fuse};
use super::super::search::ResolvedModel;
use super::super::{ALPHA, POOL};
use super::{
    LAZY_VERIFY_MARGIN_THRESHOLD, QueryLanguage, VerificationPolicy, classify_query_language,
    plan_verification_with_availability,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) const RECEIPT_REL_PATH: &str = "docs/benchmarks/search-745-lang-verification.json";
pub(super) const EVAL_V1_REL_PATH: &str = "bench/datasets/fr_en_memory_eval_v1.json";
pub(super) const EVAL_V1_SHA256: &str =
    "e6a67f4948d3d91db0043f59f534bf0526e7783fb4b50c30b295a91cb27cc743";

/// Analytical cost model constants (resident helper encode + int8 shortlist scan, dim=384).
const BEKKO_ENCODE_MS: f64 = 11.5;
const GTE_ENCODE_MS: f64 = 6.2;
const PER_MODEL_SCAN_MS: f64 = 0.35;
const BEKKO_RSS_BYTES: u64 = 240 * 1024 * 1024;
const GTE_RSS_BYTES: u64 = 110 * 1024 * 1024;
const WORKING_BYTES_PER_MODEL: u64 = 384 * 20;

const CANDIDATES_PER_QUERY: usize = 20;

/// Pre-registered adoption rule frozen BEFORE scoring held-out queries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct PreregisteredRule {
    pub(super) id: String,
    pub(super) require_unweighted_cosine_invariant: bool,
    pub(super) min_mean_mrr_delta_vs_current: f64,
    pub(super) max_per_language_mrr_regression: f64,
    pub(super) max_per_language_recall_at_5_regression: f64,
    pub(super) min_encoder_call_reduction_pct: f64,
    pub(super) require_zero_edge_case_failures: bool,
}

impl PreregisteredRule {
    pub(super) fn frozen() -> Self {
        Self {
            id: "preregistered_rule_v1".to_string(),
            require_unweighted_cosine_invariant: true,
            min_mean_mrr_delta_vs_current: -0.005,
            max_per_language_mrr_regression: 0.02,
            max_per_language_recall_at_5_regression: 0.02,
            min_encoder_call_reduction_pct: 20.0,
            require_zero_edge_case_failures: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct AnalyticalCostModel {
    pub(super) kind: String,
    pub(super) bekko_encode_ms: f64,
    pub(super) gte_encode_ms: f64,
    pub(super) per_model_scan_ms: f64,
    pub(super) bekko_rss_bytes: u64,
    pub(super) gte_rss_bytes: u64,
    pub(super) working_bytes_per_model: u64,
    pub(super) note: String,
}

impl AnalyticalCostModel {
    fn deterministic_v1() -> Self {
        Self {
            kind: "analytical_deterministic_v1".to_string(),
            bekko_encode_ms: BEKKO_ENCODE_MS,
            gte_encode_ms: GTE_ENCODE_MS,
            per_model_scan_ms: PER_MODEL_SCAN_MS,
            bekko_rss_bytes: BEKKO_RSS_BYTES,
            gte_rss_bytes: GTE_RSS_BYTES,
            working_bytes_per_model: WORKING_BYTES_PER_MODEL,
            note: "Deterministic analytical estimates so receipts stay byte-reproducible without live ONNX weights; wall-clock inference latency requires live model benchmarks.".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct LanguageMetrics {
    pub(super) queries: usize,
    pub(super) mrr: f64,
    pub(super) recall_at_1: f64,
    pub(super) recall_at_5: f64,
    pub(super) mean_encoder_calls: f64,
    pub(super) mean_models_verified: f64,
    pub(super) mean_estimated_latency_ms: f64,
    pub(super) mean_top1_cos: f64,
    pub(super) mean_top1_cos_delta_vs_current: f64,
    pub(super) mrr_delta_vs_current: f64,
    pub(super) recall_at_5_delta_vs_current: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct RuleEvaluation {
    pub(super) meets_preregistered_rule: bool,
    pub(super) unweighted_cosine_invariant_holds: bool,
    pub(super) mean_mrr_delta_ok: bool,
    pub(super) per_language_mrr_ok: bool,
    pub(super) per_language_recall_at_5_ok: bool,
    pub(super) encoder_call_reduction_ok: bool,
    pub(super) zero_edge_case_failures: bool,
    pub(super) failing_gates: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct PolicyReport {
    pub(super) policy: String,
    pub(super) total_primary_queries: usize,
    pub(super) total_edge_cases: usize,
    pub(super) mean_mrr: f64,
    pub(super) mean_mrr_delta_vs_current: f64,
    pub(super) mean_recall_at_1: f64,
    pub(super) mean_recall_at_5: f64,
    pub(super) encoder_calls: usize,
    pub(super) encoder_calls_per_query: f64,
    pub(super) encoder_call_reduction_pct: f64,
    pub(super) vector_scans: usize,
    pub(super) skipped_english_only_calls: usize,
    pub(super) lazy_fallback_triggers: usize,
    pub(super) unavailable_fallbacks: usize,
    pub(super) edge_case_failures: usize,
    pub(super) unweighted_cosine_invariant_holds: bool,
    pub(super) mean_estimated_latency_ms: f64,
    pub(super) total_estimated_latency_ms: f64,
    pub(super) peak_estimated_rss_bytes: u64,
    pub(super) total_estimated_working_bytes: u64,
    pub(super) per_language: BTreeMap<String, LanguageMetrics>,
    pub(super) rule_evaluation: RuleEvaluation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct RealDatasetPolicyRouting {
    pub(super) policy: String,
    pub(super) total_queries: usize,
    pub(super) encoder_calls_min: usize,
    pub(super) encoder_calls_max: usize,
    pub(super) reduction_pct_min: f64,
    pub(super) reduction_pct_max: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct RealDatasetRoutingSummary {
    pub(super) dataset_path: String,
    pub(super) dataset_sha256: String,
    pub(super) sha256_verified: bool,
    pub(super) total_queries: usize,
    pub(super) detected_language_counts: BTreeMap<String, usize>,
    pub(super) category_counts: BTreeMap<String, usize>,
    pub(super) policy_routing: Vec<RealDatasetPolicyRouting>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct SuiteSummary {
    pub(super) dataset_kind: String,
    pub(super) calibration_queries: usize,
    pub(super) held_out_primary_queries: usize,
    pub(super) held_out_edge_cases: usize,
    pub(super) candidates_per_query: usize,
    pub(super) lazy_verify_margin_threshold: f64,
    pub(super) primary_buckets: BTreeMap<String, usize>,
    pub(super) edge_case_buckets: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct EvalReceipt {
    pub(super) schema_version: u32,
    pub(super) issue: u32,
    pub(super) default_policy: String,
    pub(super) default_changed: bool,
    pub(super) preregistered_rule: PreregisteredRule,
    pub(super) cost_model: AnalyticalCostModel,
    pub(super) suite: SuiteSummary,
    pub(super) calibration_mrr: BTreeMap<String, f64>,
    pub(super) held_out_policies: Vec<PolicyReport>,
    pub(super) real_dataset_routing: RealDatasetRoutingSummary,
    pub(super) recommended_action: String,
    pub(super) honest_caveats: Vec<String>,
}

impl EvalReceipt {
    pub(super) fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("EvalReceipt must serialize");
        s.push('\n');
        s
    }
}

#[derive(Clone, Copy)]
enum SimBucket {
    French,
    English,
    FrEnCodeSwitch,
    UnknownLanguage,
    MixedLanguage,
    EmptyQuery,
    UnavailableModel,
}

impl SimBucket {
    fn key(self) -> &'static str {
        match self {
            Self::French => "french",
            Self::English => "english",
            Self::FrEnCodeSwitch => "fr_en_code_switch",
            Self::UnknownLanguage => "unknown_language",
            Self::MixedLanguage => "mixed_language",
            Self::EmptyQuery => "empty_query",
            Self::UnavailableModel => "unavailable_model",
        }
    }

    fn is_primary(self) -> bool {
        matches!(self, Self::French | Self::English | Self::FrEnCodeSwitch)
    }
}

struct EvalCase {
    id: &'static str,
    split: &'static str,
    bucket: SimBucket,
    query: &'static str,
    available: [bool; 2],
    /// When true, the top distractor lies close to the primary relevant doc under `bekko-a8m`
    /// so margin-gated lazy verification is genuinely exercised.
    ambiguous_stage1: bool,
    seed: u64,
}

pub(super) fn mit_pair_recipes() -> [ResolvedModel; 2] {
    [
        (
            PathBuf::from("bekko-a8m"),
            "id-bekko".to_string(),
            r#"{"repository":"hotchpotch/bekko-embedding-v1-a8m","dimension":384}"#.to_string(),
        ),
        (
            PathBuf::from("gte-small"),
            "id-gte".to_string(),
            r#"{"repository":"Xenova/gte-small","dimension":384}"#.to_string(),
        ),
    ]
}

fn calibration_cases() -> Vec<EvalCase> {
    vec![
        EvalCase {
            id: "cal-fr-1",
            split: "calibration",
            bucket: SimBucket::French,
            query: "comment configurer le cache local sans casser la mémoire",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 101,
        },
        EvalCase {
            id: "cal-fr-2",
            split: "calibration",
            bucket: SimBucket::French,
            query: "pourquoi la recherche vectorielle filtre les résultats anciens",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 102,
        },
        EvalCase {
            id: "cal-en-1",
            split: "calibration",
            bucket: SimBucket::English,
            query: "how does resident daemon unload drop cached matrices",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 201,
        },
        EvalCase {
            id: "cal-en-2",
            split: "calibration",
            bucket: SimBucket::English,
            query: "why does shortlist fallback stay below scan limit",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 202,
        },
        EvalCase {
            id: "cal-cs-1",
            split: "calibration",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "comment régler `cos_floor` dans src/hook.rs pour éviter les faux positifs",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 301,
        },
        EvalCase {
            id: "cal-cs-2",
            split: "calibration",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "pourquoi `dense_cosine` reste non pondéré avec model_z_weights",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 302,
        },
    ]
}

fn held_out_cases() -> Vec<EvalCase> {
    vec![
        // 12 pure French held-out queries
        EvalCase {
            id: "ho-fr-01",
            split: "held_out",
            bucket: SimBucket::French,
            query: "quelle règle de découpage est retenue pour les documents courts",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1001,
        },
        EvalCase {
            id: "ho-fr-02",
            split: "held_out",
            bucket: SimBucket::French,
            query: "comment préserver la mémoire sémantique lors de la réindexation",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 1002,
        },
        EvalCase {
            id: "ho-fr-03",
            split: "held_out",
            bucket: SimBucket::French,
            query: "pourquoi les anciens souvenirs sont écartés avant la fusion",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1003,
        },
        EvalCase {
            id: "ho-fr-04",
            split: "held_out",
            bucket: SimBucket::French,
            query: "quel seuil minimal évite le bruit sur les requêtes françaises",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 1004,
        },
        EvalCase {
            id: "ho-fr-05",
            split: "held_out",
            bucket: SimBucket::French,
            query: "comment fonctionne le filtre de confidentialité sur les extraits",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1005,
        },
        EvalCase {
            id: "ho-fr-06",
            split: "held_out",
            bucket: SimBucket::French,
            query: "quand le démon libère les vecteurs inutilisés en mémoire",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1006,
        },
        EvalCase {
            id: "ho-fr-07",
            split: "held_out",
            bucket: SimBucket::French,
            query: "quelle est la différence entre la recherche lexicale et vectorielle",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 1007,
        },
        EvalCase {
            id: "ho-fr-08",
            split: "held_out",
            bucket: SimBucket::French,
            query: "comment vérifier la signature des vecteurs avant le classement",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1008,
        },
        EvalCase {
            id: "ho-fr-09",
            split: "held_out",
            bucket: SimBucket::French,
            query: "pourquoi un seul modèle multilingue suffit sur le français pur",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1009,
        },
        EvalCase {
            id: "ho-fr-10",
            split: "held_out",
            bucket: SimBucket::French,
            query: "comment éviter les doublons de mémoire pendant une longue session",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 1010,
        },
        EvalCase {
            id: "ho-fr-11",
            split: "held_out",
            bucket: SimBucket::French,
            query: "quelles sont les étapes de validation après une mise à jour",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1011,
        },
        EvalCase {
            id: "ho-fr-12",
            split: "held_out",
            bucket: SimBucket::French,
            query: "comment limiter la taille de la fenêtre d'indexation sur disque",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 1012,
        },
        // 12 pure English held-out queries
        EvalCase {
            id: "ho-en-01",
            split: "held_out",
            bucket: SimBucket::English,
            query: "how does exact int8 scan keep corpus wide z score parity",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 2001,
        },
        EvalCase {
            id: "ho-en-02",
            split: "held_out",
            bucket: SimBucket::English,
            query: "when should adaptive search select eligible direct scan over shortlist",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 2002,
        },
        EvalCase {
            id: "ho-en-03",
            split: "held_out",
            bucket: SimBucket::English,
            query: "why must raw cosine stay unweighted across active embedding models",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 2003,
        },
        EvalCase {
            id: "ho-en-04",
            split: "held_out",
            bucket: SimBucket::English,
            query: "what triggers resident matrix invalidation after sqlite writes",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 2004,
        },
        EvalCase {
            id: "ho-en-05",
            split: "held_out",
            bucket: SimBucket::English,
            query: "how are stale chunks pruned before convex combination fusion",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 2005,
        },
        EvalCase {
            id: "ho-en-06",
            split: "held_out",
            bucket: SimBucket::English,
            query: "which cache lock protects matrix reads during unload tests",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 2006,
        },
        EvalCase {
            id: "ho-en-07",
            split: "held_out",
            bucket: SimBucket::English,
            query: "how does tantivy bm25 shortlist interact with dense reranking",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 2007,
        },
        EvalCase {
            id: "ho-en-08",
            split: "held_out",
            bucket: SimBucket::English,
            query: "why do greek symbols stay on balanced fifty fifty weights",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 2008,
        },
        EvalCase {
            id: "ho-en-09",
            split: "held_out",
            bucket: SimBucket::English,
            query: "what budget caps startup pack injection during session start",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 2009,
        },
        EvalCase {
            id: "ho-en-10",
            split: "held_out",
            bucket: SimBucket::English,
            query: "how does rabitq rerank avoid scanning every stored vector",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 2010,
        },
        EvalCase {
            id: "ho-en-11",
            split: "held_out",
            bucket: SimBucket::English,
            query: "where is the recipe hash checked before hybrid search runs",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 2011,
        },
        EvalCase {
            id: "ho-en-12",
            split: "held_out",
            bucket: SimBucket::English,
            query: "how do resident helpers serialize concurrent query encoding safely",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 2012,
        },
        // 12 FR/EN code-switched held-out queries
        EvalCase {
            id: "ho-cs-01",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "quel est le duo par défaut (`bekko-a8m` + `gte-small`) et comment sont fusionnés leurs scores",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 3001,
        },
        EvalCase {
            id: "ho-cs-02",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "comment `passes_floors` utilise `cos_floor` dans src/hook.rs",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 3002,
        },
        EvalCase {
            id: "ho-cs-03",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "pourquoi `Dense::blend_weighted` garde `dense_cosine` non pondéré",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 3003,
        },
        EvalCase {
            id: "ho-cs-04",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "comment activer `FOOTNOTE_DENSE_STRATEGY=adaptive` et rollback vite",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 3004,
        },
        EvalCase {
            id: "ho-cs-05",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "où est vérifié `helper_sha256` dans `embedding_models` avant le scan",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 3005,
        },
        EvalCase {
            id: "ho-cs-06",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "comment `verified_with_fp` évite de rehacher chaque chunk à chaque requête",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 3006,
        },
        EvalCase {
            id: "ho-cs-07",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "pourquoi `SCAN_LIMIT` bloque `Dense::scan` above fifty thousand rows",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 3007,
        },
        EvalCase {
            id: "ho-cs-08",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "comment le cache `RABITQ_INDICES` est vidé lors de `semantic::unload()`",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 3008,
        },
        EvalCase {
            id: "ho-cs-09",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "quand `lexical_shortlist` prend le relais sur `EligibleDirectScan`",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 3009,
        },
        EvalCase {
            id: "ho-cs-10",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "comment `model_z_weights` traite `Xenova/gte-small` when query is French",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 3010,
        },
        EvalCase {
            id: "ho-cs-11",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "quelle différence entre `any@5` et `ndcg@10` dans fr_en_memory_eval_v1.json",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 3011,
        },
        EvalCase {
            id: "ho-cs-12",
            split: "held_out",
            bucket: SimBucket::FrEnCodeSwitch,
            query: "comment `check_recipes` refuse un modèle si `dimension` diffère",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 3012,
        },
        // 8 deterministic edge cases
        EvalCase {
            id: "ho-edge-unk-1",
            split: "held_out",
            bucket: SimBucket::UnknownLanguage,
            query: "α β ΔG ≤ 0",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 4001,
        },
        EvalCase {
            id: "ho-edge-unk-2",
            split: "held_out",
            bucket: SimBucket::UnknownLanguage,
            query: "42 ???",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 4002,
        },
        EvalCase {
            id: "ho-edge-mix-1",
            split: "held_out",
            bucket: SimBucket::MixedLanguage,
            query: "comment le cache und das fehler ohne pause pour les sessions",
            available: [true, true],
            ambiguous_stage1: true,
            seed: 4003,
        },
        EvalCase {
            id: "ho-edge-mix-2",
            split: "held_out",
            bucket: SimBucket::MixedLanguage,
            query: "pourquoi la búsqueda funciona desde aqui sans filtre",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 4004,
        },
        EvalCase {
            id: "ho-edge-empty-1",
            split: "held_out",
            bucket: SimBucket::EmptyQuery,
            query: "",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 4005,
        },
        EvalCase {
            id: "ho-edge-empty-2",
            split: "held_out",
            bucket: SimBucket::EmptyQuery,
            query: "   \t  ",
            available: [true, true],
            ambiguous_stage1: false,
            seed: 4006,
        },
        EvalCase {
            id: "ho-edge-unavail-1",
            split: "held_out",
            bucket: SimBucket::UnavailableModel,
            query: "comment configurer le cache mémoire sans erreur",
            available: [true, false],
            ambiguous_stage1: false,
            seed: 4007,
        },
        EvalCase {
            id: "ho-edge-unavail-2",
            split: "held_out",
            bucket: SimBucket::UnavailableModel,
            query: "how does resident daemon unload work safely",
            available: [false, true],
            ambiguous_stage1: false,
            seed: 4008,
        },
    ]
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Deterministic uniform value in `[-1.0, 1.0]`.
fn det_signed(seed: u64, stream: u64) -> f64 {
    let bits = splitmix64(seed ^ stream.wrapping_mul(0xD6E8_FEB8_6659_FD93)) >> 11;
    (bits as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

fn clamp_cos(v: f64) -> f32 {
    v.clamp(-1.0, 1.0) as f32
}

struct CaseScores {
    bekko_cos: Vec<f32>,
    gte_cos: Vec<f32>,
    lex_scores: Vec<f64>,
    relevant: [bool; CANDIDATES_PER_QUERY],
}

/// Deterministic simulated dual-encoder cosines reflecting MEM-31 / #398 / #401 behavior:
/// - `bekko-a8m` (multilingual) ranks FR, EN, and FR/EN code-switch well.
/// - `gte-small` (English-only) is slightly sharper on pure EN, noisy on pure FR, and moderately
///   helpful on FR/EN code-switched prompts (especially ambiguous stage-1 cases).
/// - Candidate 0 = primary relevant, candidate 1 = supporting relevant, candidate 2 = hard distractor.
fn simulate_case_scores(case: &EvalCase) -> CaseScores {
    let mut bekko = Vec::with_capacity(CANDIDATES_PER_QUERY);
    let mut gte = Vec::with_capacity(CANDIDATES_PER_QUERY);
    let mut lex = Vec::with_capacity(CANDIDATES_PER_QUERY);
    let mut relevant = [false; CANDIDATES_PER_QUERY];
    relevant[0] = true;
    relevant[1] = true;

    for i in 0..CANDIDATES_PER_QUERY {
        let nb = det_signed(case.seed, 10 + i as u64);
        let ng = det_signed(case.seed, 500 + i as u64);
        let nl = det_signed(case.seed, 900 + i as u64);

        let (b_base, g_base, l_base) = match (case.bucket, i) {
            // Pure French: bekko strong, gte weak/noisy (inverted hard distractor hurts gte if weighted)
            (SimBucket::French, 0) => (0.79 + 0.03 * nb, 0.42 + 0.08 * ng, 2.2 + 0.3 * nl),
            (SimBucket::French, 1) => (0.70 + 0.03 * nb, 0.39 + 0.08 * ng, 1.7 + 0.3 * nl),
            (SimBucket::French, 2) => (
                if case.ambiguous_stage1 { 0.77 } else { 0.63 } + 0.02 * nb,
                0.68 + 0.06 * ng,
                2.0 + 0.25 * nl,
            ),
            (SimBucket::French, _) => (0.34 + 0.14 * nb, 0.37 + 0.16 * ng, 0.5 + 0.4 * nl),

            // Pure English: both strong; gte slightly sharper on EN phrasing and beats hard distractor
            (SimBucket::English, 0) => (
                if case.ambiguous_stage1 { 0.74 } else { 0.80 } + 0.025 * nb,
                0.83 + 0.025 * ng,
                2.3 + 0.25 * nl,
            ),
            (SimBucket::English, 1) => (0.69 + 0.03 * nb, 0.73 + 0.025 * ng, 1.6 + 0.25 * nl),
            (SimBucket::English, 2) => (
                if case.ambiguous_stage1 { 0.77 } else { 0.62 } + 0.02 * nb,
                0.61 + 0.025 * ng,
                2.1 + 0.25 * nl,
            ),
            (SimBucket::English, _) => (0.36 + 0.14 * nb, 0.33 + 0.12 * ng, 0.5 + 0.35 * nl),

            // FR/EN code-switch: bekko solid, gte helps break ties on English-symbol-heavy hard distractors
            (SimBucket::FrEnCodeSwitch, 0) => (
                if case.ambiguous_stage1 { 0.73 } else { 0.80 } + 0.02 * nb,
                0.76 + 0.04 * ng,
                2.1 + 0.3 * nl,
            ),
            (SimBucket::FrEnCodeSwitch, 1) => (0.67 + 0.03 * nb, 0.65 + 0.04 * ng, 1.5 + 0.3 * nl),
            (SimBucket::FrEnCodeSwitch, 2) => (
                if case.ambiguous_stage1 { 0.76 } else { 0.62 } + 0.02 * nb,
                if case.ambiguous_stage1 { 0.55 } else { 0.61 } + 0.04 * ng,
                2.0 + 0.3 * nl,
            ),
            (SimBucket::FrEnCodeSwitch, _) => (0.35 + 0.14 * nb, 0.38 + 0.15 * ng, 0.55 + 0.4 * nl),

            // Edge cases: keep bounded realistic scores
            (_, 0) => (0.72 + 0.03 * nb, 0.62 + 0.05 * ng, 1.8 + 0.25 * nl),
            (_, 1) => (0.65 + 0.03 * nb, 0.58 + 0.05 * ng, 1.3 + 0.25 * nl),
            (_, 2) => (0.61 + 0.03 * nb, 0.57 + 0.05 * ng, 1.4 + 0.25 * nl),
            (_, _) => (0.34 + 0.12 * nb, 0.35 + 0.12 * ng, 0.4 + 0.3 * nl),
        };
        bekko.push(clamp_cos(b_base));
        gte.push(clamp_cos(g_base));
        lex.push(l_base.max(0.0));
    }

    CaseScores {
        bekko_cos: bekko,
        gte_cos: gte,
        lex_scores: lex,
        relevant,
    }
}

fn round6(v: f64) -> f64 {
    let r = (v * 1_000_000.0).round() / 1_000_000.0;
    if r == 0.0 { 0.0 } else { r }
}

fn round4(v: f64) -> f64 {
    let r = (v * 10_000.0).round() / 10_000.0;
    if r == 0.0 { 0.0 } else { r }
}

fn top1_margin(cos: &[f32]) -> Option<f64> {
    if cos.len() < 2 {
        return None;
    }
    let mut best = f64::NEG_INFINITY;
    let mut second = f64::NEG_INFINITY;
    for &c in cos {
        let v = c as f64;
        if v.is_nan() {
            continue;
        }
        if v >= best {
            second = best;
            best = v;
        } else if v > second {
            second = v;
        }
    }
    if best.is_finite() && second.is_finite() {
        Some(best - second)
    } else {
        None
    }
}

struct CaseOutcome {
    mrr: f64,
    recall_at_1: f64,
    recall_at_5: f64,
    encoder_calls: usize,
    models_verified: usize,
    skipped_english_only: usize,
    lazy_triggered: bool,
    unavailable_fallback: bool,
    edge_failed: bool,
    cos_invariant_ok: bool,
    estimated_latency_ms: f64,
    peak_rss_bytes: u64,
    working_bytes: u64,
    top1_cos: f64,
}

fn evaluate_case(
    policy: VerificationPolicy,
    case: &EvalCase,
    recipes: &[ResolvedModel; 2],
) -> CaseOutcome {
    let scores = simulate_case_scores(case);
    let plan = plan_verification_with_availability(policy, recipes, &case.available, case.query);
    let stage1_margin = if plan.primary_indices.len() == 1 && plan.primary_indices[0] == 0 {
        top1_margin(&scores.bekko_cos)
    } else {
        None
    };
    let lazy_triggered = plan.should_trigger_lazy(stage1_margin);
    let active_indices = plan.resolved_indices(stage1_margin);
    let full_z_weights = plan.resolved_z_weights(stage1_margin);

    let active_cos: Vec<Vec<f32>> = active_indices
        .iter()
        .map(|&idx| {
            if idx == 0 {
                scores.bekko_cos.clone()
            } else {
                scores.gte_cos.clone()
            }
        })
        .collect();
    let active_z_weights: Vec<f64> = active_indices
        .iter()
        .map(|&idx| full_z_weights[idx])
        .collect();

    let keys: Vec<(u8, i64)> = (0..CANDIDATES_PER_QUERY).map(|i| (0u8, i as i64)).collect();
    let sigs: Vec<Box<str>> = (0..CANDIDATES_PER_QUERY)
        .map(|i| format!("{}-{}-{i}", case.split, case.id).into_boxed_str())
        .collect();
    let meta = DenseMeta::Owned(Box::new(OwnedMeta {
        keys: keys.clone(),
        sigs: sigs.clone(),
    }));
    let dense = Dense::blend_weighted(meta, active_cos.clone(), &active_z_weights);

    // Explicitly verify the unweighted raw cosine invariant across active models.
    let inv_n = 1.0 / active_cos.len().max(1) as f64;
    let cos_invariant_ok = (0..CANDIDATES_PER_QUERY).all(|i| {
        let mut expected = 0.0f64;
        for per_model in &active_cos {
            expected += per_model[i] as f64 * inv_n;
        }
        dense.cos[i].to_bits() == (expected as f32).to_bits()
    });

    let cands: Vec<Cand> = (0..CANDIDATES_PER_QUERY)
        .map(|i| Cand {
            kind: 0,
            id: i as i64,
            lex: Some(scores.lex_scores[i]),
            dense: Some(dense.z[i] as f64),
            dense_cos: Some(dense.cos[i] as f64),
        })
        .collect();
    let ranked = fuse(&cands, POOL, ALPHA);

    let mut first_rel_rank: Option<usize> = None;
    let mut hits_at_1 = 0usize;
    let mut hits_at_5 = 0usize;
    let total_rel = scores.relevant.iter().filter(|&&r| r).count().max(1);
    for (rank0, &(idx, _)) in ranked.iter().enumerate() {
        if scores.relevant[idx] {
            if first_rel_rank.is_none() {
                first_rel_rank = Some(rank0 + 1);
            }
            if rank0 == 0 {
                hits_at_1 += 1;
            }
            if rank0 < 5 {
                hits_at_5 += 1;
            }
        }
    }
    let mrr = first_rel_rank.map_or(0.0, |r| 1.0 / r as f64);
    let recall_at_1 = hits_at_1 as f64 / total_rel as f64;
    let recall_at_5 = hits_at_5 as f64 / total_rel as f64;

    let top1_cos = ranked
        .first()
        .map_or(0.0, |&(idx, _)| dense.cos[idx] as f64);

    let encoder_calls = active_indices.len();
    let skipped_english_only = usize::from(case.available[1] && !active_indices.contains(&1));
    let mut est_ms = 0.0;
    let mut rss = 0u64;
    for &idx in &active_indices {
        if idx == 0 {
            est_ms += BEKKO_ENCODE_MS + PER_MODEL_SCAN_MS;
            rss += BEKKO_RSS_BYTES;
        } else {
            est_ms += GTE_ENCODE_MS + PER_MODEL_SCAN_MS;
            rss += GTE_RSS_BYTES;
        }
    }
    let working_bytes = encoder_calls as u64 * WORKING_BYTES_PER_MODEL;

    // Edge cases fail if any score is non-finite, active set is empty when a model was available,
    // or an unavailable model was scheduled.
    let scheduled_unavailable = active_indices.iter().any(|&i| !case.available[i]);
    let non_finite_output =
        ranked.iter().any(|&(_, s)| !s.is_finite()) || dense.cos.iter().any(|c| !c.is_finite());
    let edge_failed = scheduled_unavailable
        || non_finite_output
        || active_indices.is_empty()
        || !cos_invariant_ok;

    CaseOutcome {
        mrr,
        recall_at_1,
        recall_at_5,
        encoder_calls,
        models_verified: encoder_calls,
        skipped_english_only,
        lazy_triggered,
        unavailable_fallback: plan.fallback_used,
        edge_failed,
        cos_invariant_ok,
        estimated_latency_ms: est_ms,
        peak_rss_bytes: rss,
        working_bytes,
        top1_cos,
    }
}

fn evaluate_policy_held_out(
    policy: VerificationPolicy,
    cases: &[EvalCase],
    recipes: &[ResolvedModel; 2],
    baseline: Option<&PolicyReport>,
    rule: &PreregisteredRule,
) -> PolicyReport {
    let mut primary_outcomes: Vec<(&EvalCase, CaseOutcome)> = Vec::new();
    let mut edge_outcomes: Vec<(&EvalCase, CaseOutcome)> = Vec::new();
    for case in cases {
        let out = evaluate_case(policy, case, recipes);
        if case.bucket.is_primary() {
            primary_outcomes.push((case, out));
        } else {
            edge_outcomes.push((case, out));
        }
    }

    let n_primary = primary_outcomes.len();
    let n_edge = edge_outcomes.len();
    let mean_mrr = primary_outcomes.iter().map(|(_, o)| o.mrr).sum::<f64>() / n_primary as f64;
    let mean_recall_at_1 = primary_outcomes
        .iter()
        .map(|(_, o)| o.recall_at_1)
        .sum::<f64>()
        / n_primary as f64;
    let mean_recall_at_5 = primary_outcomes
        .iter()
        .map(|(_, o)| o.recall_at_5)
        .sum::<f64>()
        / n_primary as f64;

    let encoder_calls: usize = primary_outcomes.iter().map(|(_, o)| o.encoder_calls).sum();
    let vector_scans = encoder_calls;
    let skipped_english_only_calls: usize = primary_outcomes
        .iter()
        .map(|(_, o)| o.skipped_english_only)
        .sum();
    let lazy_fallback_triggers = primary_outcomes
        .iter()
        .filter(|(_, o)| o.lazy_triggered)
        .count();
    let unavailable_fallbacks = edge_outcomes
        .iter()
        .filter(|(_, o)| o.unavailable_fallback)
        .count();
    let edge_case_failures = edge_outcomes.iter().filter(|(_, o)| o.edge_failed).count();
    let cos_ok = primary_outcomes
        .iter()
        .chain(edge_outcomes.iter())
        .all(|(_, o)| o.cos_invariant_ok);
    let total_estimated_latency_ms: f64 = primary_outcomes
        .iter()
        .map(|(_, o)| o.estimated_latency_ms)
        .sum();
    let mean_estimated_latency_ms = total_estimated_latency_ms / n_primary as f64;
    let peak_estimated_rss_bytes = primary_outcomes
        .iter()
        .map(|(_, o)| o.peak_rss_bytes)
        .max()
        .unwrap_or(0);
    let total_estimated_working_bytes: u64 =
        primary_outcomes.iter().map(|(_, o)| o.working_bytes).sum();

    let mut by_bucket: BTreeMap<String, Vec<&CaseOutcome>> = BTreeMap::new();
    for (case, out) in &primary_outcomes {
        by_bucket
            .entry(case.bucket.key().to_string())
            .or_default()
            .push(out);
    }

    let mut per_language = BTreeMap::new();
    for (bucket, items) in by_bucket {
        let count = items.len();
        let mrr = items.iter().map(|o| o.mrr).sum::<f64>() / count as f64;
        let r1 = items.iter().map(|o| o.recall_at_1).sum::<f64>() / count as f64;
        let r5 = items.iter().map(|o| o.recall_at_5).sum::<f64>() / count as f64;
        let enc = items.iter().map(|o| o.encoder_calls).sum::<usize>() as f64 / count as f64;
        let ver = items.iter().map(|o| o.models_verified).sum::<usize>() as f64 / count as f64;
        let lat = items.iter().map(|o| o.estimated_latency_ms).sum::<f64>() / count as f64;
        let top1 = items.iter().map(|o| o.top1_cos).sum::<f64>() / count as f64;

        let (mrr_delta, r5_delta, cos_delta) =
            match baseline.and_then(|b| b.per_language.get(&bucket)) {
                Some(base_lang) => (
                    mrr - base_lang.mrr,
                    r5 - base_lang.recall_at_5,
                    top1 - base_lang.mean_top1_cos,
                ),
                None => (0.0, 0.0, 0.0),
            };

        per_language.insert(
            bucket,
            LanguageMetrics {
                queries: count,
                mrr: round6(mrr),
                recall_at_1: round6(r1),
                recall_at_5: round6(r5),
                mean_encoder_calls: round4(enc),
                mean_models_verified: round4(ver),
                mean_estimated_latency_ms: round4(lat),
                mean_top1_cos: round6(top1),
                mean_top1_cos_delta_vs_current: round6(cos_delta),
                mrr_delta_vs_current: round6(mrr_delta),
                recall_at_5_delta_vs_current: round6(r5_delta),
            },
        );
    }

    let base_mean_mrr = baseline.map_or(round6(mean_mrr), |b| b.mean_mrr);
    let base_encoder_calls = baseline.map_or(encoder_calls, |b| b.encoder_calls);
    let mean_mrr_delta = round6(round6(mean_mrr) - base_mean_mrr);
    let reduction_pct = if base_encoder_calls > 0 {
        round4(
            (base_encoder_calls as f64 - encoder_calls as f64) / base_encoder_calls as f64 * 100.0,
        )
    } else {
        0.0
    };

    let per_lang_mrr_ok = per_language
        .values()
        .all(|m| m.mrr_delta_vs_current >= -rule.max_per_language_mrr_regression);
    let per_lang_r5_ok = per_language
        .values()
        .all(|m| m.recall_at_5_delta_vs_current >= -rule.max_per_language_recall_at_5_regression);
    let mean_mrr_delta_ok = mean_mrr_delta >= rule.min_mean_mrr_delta_vs_current;
    let encoder_call_reduction_ok = reduction_pct >= rule.min_encoder_call_reduction_pct;
    let zero_edge_case_failures = edge_case_failures == 0;

    let mut failing_gates = Vec::new();
    if rule.require_unweighted_cosine_invariant && !cos_ok {
        failing_gates.push("unweighted_cosine_invariant".to_string());
    }
    if !mean_mrr_delta_ok {
        failing_gates.push("min_mean_mrr_delta_vs_current".to_string());
    }
    if !per_lang_mrr_ok {
        failing_gates.push("max_per_language_mrr_regression".to_string());
    }
    if !per_lang_r5_ok {
        failing_gates.push("max_per_language_recall_at_5_regression".to_string());
    }
    if !encoder_call_reduction_ok {
        failing_gates.push("min_encoder_call_reduction_pct".to_string());
    }
    if rule.require_zero_edge_case_failures && !zero_edge_case_failures {
        failing_gates.push("zero_edge_case_failures".to_string());
    }

    let rule_evaluation = RuleEvaluation {
        meets_preregistered_rule: failing_gates.is_empty(),
        unweighted_cosine_invariant_holds: cos_ok,
        mean_mrr_delta_ok,
        per_language_mrr_ok: per_lang_mrr_ok,
        per_language_recall_at_5_ok: per_lang_r5_ok,
        encoder_call_reduction_ok,
        zero_edge_case_failures,
        failing_gates,
    };

    PolicyReport {
        policy: policy.as_str().to_string(),
        total_primary_queries: n_primary,
        total_edge_cases: n_edge,
        mean_mrr: round6(mean_mrr),
        mean_mrr_delta_vs_current: mean_mrr_delta,
        mean_recall_at_1: round6(mean_recall_at_1),
        mean_recall_at_5: round6(mean_recall_at_5),
        encoder_calls,
        encoder_calls_per_query: round4(encoder_calls as f64 / n_primary as f64),
        encoder_call_reduction_pct: reduction_pct,
        vector_scans,
        skipped_english_only_calls,
        lazy_fallback_triggers,
        unavailable_fallbacks,
        edge_case_failures,
        unweighted_cosine_invariant_holds: cos_ok,
        mean_estimated_latency_ms: round4(mean_estimated_latency_ms),
        total_estimated_latency_ms: round4(total_estimated_latency_ms),
        peak_estimated_rss_bytes,
        total_estimated_working_bytes,
        per_language,
        rule_evaluation,
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .to_path_buf()
}

fn compute_real_dataset_routing(recipes: &[ResolvedModel; 2]) -> RealDatasetRoutingSummary {
    let path = repo_root().join(EVAL_V1_REL_PATH);
    let bytes = fs::read(&path).expect("bench/datasets/fr_en_memory_eval_v1.json must be readable");
    let sha256 = footnote_core::hash(&bytes);
    let sha256_verified = sha256 == EVAL_V1_SHA256;
    let doc: serde_json::Value =
        serde_json::from_slice(&bytes).expect("fr_en_memory_eval_v1.json must be valid JSON");
    let queries = doc["queries"]
        .as_array()
        .expect("fr_en_memory_eval_v1.json must have queries array");

    let mut lang_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut cat_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut min_calls = [0usize; 3];
    let mut max_calls = [0usize; 3];

    for q in queries {
        let text = q["query"].as_str().unwrap_or("");
        let cat = q["category"].as_str().unwrap_or("unknown");
        *cat_counts.entry(cat.to_string()).or_insert(0) += 1;
        let lang: QueryLanguage = classify_query_language(text);
        *lang_counts.entry(lang.as_str().to_string()).or_insert(0) += 1;
        for (pi, &policy) in VerificationPolicy::ALL.iter().enumerate() {
            let plan = plan_verification_with_availability(policy, recipes, &[true, true], text);
            min_calls[pi] += plan.primary_indices.len();
            max_calls[pi] += plan.primary_indices.len() + plan.lazy_verify_indices.len();
        }
    }

    let base_calls = max_calls[0].max(1) as f64;
    let policy_routing = VerificationPolicy::ALL
        .iter()
        .enumerate()
        .map(|(pi, &policy)| RealDatasetPolicyRouting {
            policy: policy.as_str().to_string(),
            total_queries: queries.len(),
            encoder_calls_min: min_calls[pi],
            encoder_calls_max: max_calls[pi],
            reduction_pct_min: round4((base_calls - max_calls[pi] as f64) / base_calls * 100.0),
            reduction_pct_max: round4((base_calls - min_calls[pi] as f64) / base_calls * 100.0),
        })
        .collect();

    RealDatasetRoutingSummary {
        dataset_path: EVAL_V1_REL_PATH.to_string(),
        dataset_sha256: sha256,
        sha256_verified,
        total_queries: queries.len(),
        detected_language_counts: lang_counts,
        category_counts: cat_counts,
        policy_routing,
    }
}

/// Run the full frozen deterministic evaluation suite and return the receipt.
pub(super) fn run_eval() -> EvalReceipt {
    let recipes = mit_pair_recipes();
    let rule = PreregisteredRule::frozen();
    let cal_cases = calibration_cases();
    let ho_cases = held_out_cases();

    let mut calibration_mrr = BTreeMap::new();
    for policy in VerificationPolicy::ALL {
        let sum: f64 = cal_cases
            .iter()
            .map(|c| evaluate_case(policy, c, &recipes).mrr)
            .sum();
        calibration_mrr.insert(
            policy.as_str().to_string(),
            round6(sum / cal_cases.len() as f64),
        );
    }

    // Score baseline first, then evaluate candidate policies against frozen pre-registered rule.
    let current = evaluate_policy_held_out(
        VerificationPolicy::CurrentEnsemble,
        &ho_cases,
        &recipes,
        None,
        &rule,
    );
    let lazy = evaluate_policy_held_out(
        VerificationPolicy::LazyVerification,
        &ho_cases,
        &recipes,
        Some(&current),
        &rule,
    );
    let single = evaluate_policy_held_out(
        VerificationPolicy::RecalibratedSingleModel,
        &ho_cases,
        &recipes,
        Some(&current),
        &rule,
    );

    let mut primary_buckets = BTreeMap::new();
    let mut edge_case_buckets = BTreeMap::new();
    for c in &ho_cases {
        if c.bucket.is_primary() {
            *primary_buckets
                .entry(c.bucket.key().to_string())
                .or_insert(0) += 1;
        } else {
            *edge_case_buckets
                .entry(c.bucket.key().to_string())
                .or_insert(0) += 1;
        }
    }

    let real_dataset_routing = compute_real_dataset_routing(&recipes);

    let any_candidate_meets_rule = lazy.rule_evaluation.meets_preregistered_rule
        || single.rule_evaluation.meets_preregistered_rule;
    let recommended_action = if any_candidate_meets_rule {
        "keep_current_default_until_live_onnx_validation".to_string()
    } else {
        "keep_current_default_rule_not_met".to_string()
    };

    // Reconcile baseline top1-cos deltas cleanly (baseline delta vs itself is 0.0).
    EvalReceipt {
        schema_version: 1,
        issue: 745,
        default_policy: VerificationPolicy::CurrentEnsemble.as_str().to_string(),
        default_changed: false,
        preregistered_rule: rule,
        cost_model: AnalyticalCostModel::deterministic_v1(),
        suite: SuiteSummary {
            dataset_kind: "synthetic_deterministic_simulation_plus_real_eval_v1_routing".to_string(),
            calibration_queries: cal_cases.len(),
            held_out_primary_queries: ho_cases.iter().filter(|c| c.bucket.is_primary()).count(),
            held_out_edge_cases: ho_cases.iter().filter(|c| !c.bucket.is_primary()).count(),
            candidates_per_query: CANDIDATES_PER_QUERY,
            lazy_verify_margin_threshold: LAZY_VERIFY_MARGIN_THRESHOLD,
            primary_buckets,
            edge_case_buckets,
        },
        calibration_mrr,
        held_out_policies: vec![current, lazy, single],
        real_dataset_routing,
        recommended_action,
        honest_caveats: vec![
            "Retrieval MRR and Recall@k are scored through real Dense::blend_weighted + fuse over deterministic simulated dual-encoder cosines, not live ONNX model inference.".to_string(),
            "Latency and RSS fields use analytical_deterministic_v1 constants so the receipt stays byte-reproducible across machines; live timing requires running with downloaded model weights.".to_string(),
            "Real #79 dataset (bench/datasets/fr_en_memory_eval_v1.json) contributes exact SHA-256-verified query-routing and encoder-call bounds across all 150 queries; it contains no pure-English bucket.".to_string(),
            "Skipping gte-small on French or code-switched queries changes the active model set from {bekko, gte} to {bekko}, which shifts raw dense_cosine relative to the calibrated 0.65 MIT-pair cos_floor even though the unweighted-mean invariant over active models still holds.".to_string(),
            "Default VerificationPolicy::CurrentEnsemble remains unchanged pending live ONNX held-out validation.".to_string(),
        ],
    }
}

/// Optional writer helper strictly gated behind `FOOTNOTE_RUN_BENCHES=1`.
pub(super) fn maybe_write_receipt(receipt: &EvalReceipt) -> std::io::Result<bool> {
    if std::env::var("FOOTNOTE_RUN_BENCHES").as_deref() != Ok("1") {
        return Ok(false);
    }
    let path = repo_root().join(RECEIPT_REL_PATH);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, receipt.to_json())?;
    Ok(true)
}
