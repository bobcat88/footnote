// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Fresh held-out paired evaluation suite for issue #746.
//!
//! Runs against the real, unchanged `crates/memory` recall engine (`crate::recall`)
//! on a self-contained temporary SQLite database populated with realistic English and
//! French agent memories across multiple scopes.
//!
//! The calibration thresholds ([`CalibrationConfig::DEFAULT`]) and pre-registered
//! adoption rule ([`PREREGISTERED_RULE`]) are frozen BEFORE running [`FROZEN_HELD_OUT_PROMPTS`]
//! and results are reported honestly without post-hoc threshold tuning.

use super::{
    AbstentionMode, CalibrationConfig, ConfidenceBand, ConfidenceSignalSource,
    HARD_MAX_RESCUE_ATTEMPTS, RescueOutcome, recall_with_abstention,
};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

/// Default recall limit used in the paired evaluation suite.
pub const DEFAULT_EVAL_LIMIT: usize = 5;

/// Frozen pre-registered adoption rule checked against the held-out suite (#746).
pub const PREREGISTERED_RULE: PreregisteredRule = PreregisteredRule {
    min_irrelevant_injection_relative_reduction_pct: 30.0,
    max_answerable_recall_loss_pp: 2.0,
    max_rescue_attempts_per_query: HARD_MAX_RESCUE_ATTEMPTS,
};

/// Frozen numeric thresholds for deciding adoption on the held-out evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreregisteredRule {
    pub min_irrelevant_injection_relative_reduction_pct: f64,
    pub max_answerable_recall_loss_pp: f64,
    pub max_rescue_attempts_per_query: usize,
}

impl PreregisteredRule {
    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "min_irrelevant_injection_relative_reduction_pct": round2(self.min_irrelevant_injection_relative_reduction_pct),
            "max_answerable_recall_loss_pp": round2(self.max_answerable_recall_loss_pp),
            "max_rescue_attempts_per_query": self.max_rescue_attempts_per_query,
        })
    }
}

/// One memory seeded into the fresh evaluation database.
#[derive(Debug, Clone, Copy)]
pub struct MemorySpec {
    pub id_tag: &'static str,
    pub text: &'static str,
    pub kind: &'static str,
    pub scope: &'static str,
    pub observed_at: &'static str,
    pub session: &'static str,
    pub tags: &'static [&'static str],
}

/// Category of a held-out paired prompt for transparent breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCategory {
    DirectTechnical,
    VerboseConversational,
    BilingualFrench,
    OffTopicUnanswerable,
    GenericOverlapDistractor,
    NearMissIdentifierDistractor,
    WrongScopeUnanswerable,
}

impl PromptCategory {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectTechnical => "direct_technical",
            Self::VerboseConversational => "verbose_conversational",
            Self::BilingualFrench => "bilingual_french",
            Self::OffTopicUnanswerable => "off_topic_unanswerable",
            Self::GenericOverlapDistractor => "generic_overlap_distractor",
            Self::NearMissIdentifierDistractor => "near_miss_identifier_distractor",
            Self::WrongScopeUnanswerable => "wrong_scope_unanswerable",
        }
    }
}

/// One fresh held-out prompt paired against the unchanged recall engine.
#[derive(Debug, Clone, Copy)]
pub struct PromptSpec {
    pub id: &'static str,
    pub query: &'static str,
    pub project: Option<&'static str>,
    /// `Some(tag)` for answerable prompts matching `MemorySpec::id_tag`; `None` for unanswerable.
    pub expected_memory_tag: Option<&'static str>,
    pub category: PromptCategory,
}

/// Fresh memory corpus for #746 (distinct from `MEM-39` in `crates/memory/src/tests.rs`).
pub const FROZEN_CORPUS: &[MemorySpec] = &[
    // Project: atlas (EN)
    MemorySpec {
        id_tag: "atlas-grpc-port",
        text: "atlas gateway gRPC server listens on port 50051 with TLSv1.3 mutual authentication enabled",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-02",
        session: "s-atlas-1",
        tags: &["grpc", "gateway", "tls"],
    },
    MemorySpec {
        id_tag: "atlas-redis-ttl",
        text: "atlas session cache in Redis uses a 900s sliding TTL and maxmemory policy allkeys-lru",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-03",
        session: "s-atlas-1",
        tags: &["redis", "cache", "ttl"],
    },
    MemorySpec {
        id_tag: "atlas-retry-fix",
        text: "Fixed atlas webhook worker duplicate deliveries by enforcing idempotency_key checks with a 24h dedup window",
        kind: "fix",
        scope: "atlas",
        observed_at: "2026-12-05",
        session: "s-atlas-2",
        tags: &["webhook", "idempotency"],
    },
    MemorySpec {
        id_tag: "atlas-batch-size",
        text: "atlas ingestion pipeline commits Parquet micro-batches every 4000 records or 15 seconds, whichever comes first",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-06",
        session: "s-atlas-2",
        tags: &["parquet", "ingestion"],
    },
    MemorySpec {
        id_tag: "atlas-canary-rule",
        text: "atlas canary rollouts stay at 5 percent traffic for 20 minutes and abort if error rate exceeds 0.5 percent",
        kind: "preference",
        scope: "atlas",
        observed_at: "2026-12-07",
        session: "s-atlas-3",
        tags: &["canary", "rollout"],
    },
    MemorySpec {
        id_tag: "atlas-sqlite-wal",
        text: "atlas local queue switches SQLite to WAL mode with synchronous NORMAL and busy_timeout 5000ms",
        kind: "fix",
        scope: "atlas",
        observed_at: "2026-12-08",
        session: "s-atlas-3",
        tags: &["sqlite", "wal"],
    },
    MemorySpec {
        id_tag: "atlas-metrics-path",
        text: "atlas Prometheus exporter serves runtime metrics on /internal/metrics using port 9102",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-09",
        session: "s-atlas-4",
        tags: &["prometheus", "metrics"],
    },
    MemorySpec {
        id_tag: "atlas-backup-fr",
        text: "La sauvegarde nocturne atlas chiffre les snapshots PostgreSQL avec age avant l'envoi vers le bucket froid europe-west9",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-10",
        session: "s-atlas-4",
        tags: &["sauvegarde", "postgresql", "age"],
    },
    // Project: cobalt (EN + FR)
    MemorySpec {
        id_tag: "cobalt-oauth-pkce",
        text: "cobalt CLI login requires OAuth PKCE S256 challenge and stores refresh tokens in the OS keyring",
        kind: "fact",
        scope: "cobalt",
        observed_at: "2026-12-04",
        session: "s-cobalt-1",
        tags: &["oauth", "pkce", "keyring"],
    },
    MemorySpec {
        id_tag: "cobalt-pdf-limit",
        text: "cobalt document parser caps uploaded PDF size at 25 MiB and 200 pages per synchronous request",
        kind: "fact",
        scope: "cobalt",
        observed_at: "2026-12-05",
        session: "s-cobalt-1",
        tags: &["pdf", "parser", "limits"],
    },
    MemorySpec {
        id_tag: "cobalt-worker-panic",
        text: "Fixed cobalt thumbnail worker panic by rejecting zero-width PNG headers before allocating the RGBA buffer",
        kind: "fix",
        scope: "cobalt",
        observed_at: "2026-12-08",
        session: "s-cobalt-2",
        tags: &["png", "worker", "panic"],
    },
    MemorySpec {
        id_tag: "cobalt-deploiement-fr",
        text: "Le déploiement cobalt exige deux validations humaines et un gel des migrations SQLite le vendredi après 16h",
        kind: "preference",
        scope: "cobalt",
        observed_at: "2026-12-11",
        session: "s-cobalt-2",
        tags: &["deploiement", "sqlite", "validation"],
    },
    MemorySpec {
        id_tag: "cobalt-smtp-relay",
        text: "cobalt notification service sends alerts through the internal Postfix relay on host mail-int.local port 2525",
        kind: "fact",
        scope: "cobalt",
        observed_at: "2026-12-12",
        session: "s-cobalt-3",
        tags: &["smtp", "postfix", "alerts"],
    },
    MemorySpec {
        id_tag: "cobalt-rate-limit",
        text: "cobalt public API enforces 120 requests per minute per tenant token bucket with burst 20",
        kind: "fact",
        scope: "cobalt",
        observed_at: "2026-12-12",
        session: "s-cobalt-3",
        tags: &["api", "rate-limit"],
    },
    // Global (EN + FR)
    MemorySpec {
        id_tag: "global-cargo-jobs",
        text: "On Windows workstations keep CARGO_BUILD_JOBS set to 2 to avoid saturating memory during parallel LTO links",
        kind: "preference",
        scope: "global",
        observed_at: "2026-12-01",
        session: "s-global-1",
        tags: &["cargo", "windows", "lto"],
    },
    MemorySpec {
        id_tag: "global-commit-style",
        text: "Always format repository commits using Conventional Commits with explicit issue references like (#746)",
        kind: "preference",
        scope: "global",
        observed_at: "2026-12-02",
        session: "s-global-1",
        tags: &["git", "commits"],
    },
    MemorySpec {
        id_tag: "global-python-path",
        text: "Invoke Python tooling directly without prepending Git usr bin to PATH so native Windows Python 3.12 runs",
        kind: "fix",
        scope: "global",
        observed_at: "2026-12-03",
        session: "s-global-2",
        tags: &["python", "windows", "path"],
    },
    MemorySpec {
        id_tag: "global-revue-fr",
        text: "Les revues techniques exigent une mesure reproductible avant toute modification des valeurs par défaut en production",
        kind: "preference",
        scope: "global",
        observed_at: "2026-12-06",
        session: "s-global-2",
        tags: &["revue", "benchmark", "production"],
    },
];

/// Fresh held-out paired prompt suite (20 answerable + 20 unanswerable = 40 prompts).
pub const FROZEN_HELD_OUT_PROMPTS: &[PromptSpec] = &[
    // --- Answerable: Direct Technical (10) ---
    PromptSpec {
        id: "ans-01",
        query: "atlas gateway gRPC server port TLSv1.3",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-grpc-port"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-02",
        query: "atlas Redis session cache TTL maxmemory policy",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-redis-ttl"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-03",
        query: "atlas webhook worker idempotency_key dedup window",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-retry-fix"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-04",
        query: "atlas Parquet micro-batches records ingestion pipeline",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-batch-size"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-05",
        query: "atlas SQLite WAL mode busy_timeout 5000ms",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-sqlite-wal"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-06",
        query: "cobalt OAuth PKCE S256 keyring login",
        project: Some("cobalt"),
        expected_memory_tag: Some("cobalt-oauth-pkce"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-07",
        query: "cobalt PDF size limit 25 MiB pages",
        project: Some("cobalt"),
        expected_memory_tag: Some("cobalt-pdf-limit"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-08",
        query: "cobalt thumbnail worker panic zero-width PNG",
        project: Some("cobalt"),
        expected_memory_tag: Some("cobalt-worker-panic"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-09",
        query: "cobalt Postfix relay port 2525 notification",
        project: Some("cobalt"),
        expected_memory_tag: Some("cobalt-smtp-relay"),
        category: PromptCategory::DirectTechnical,
    },
    PromptSpec {
        id: "ans-10",
        query: "Windows CARGO_BUILD_JOBS parallel LTO links",
        project: Some("atlas"),
        expected_memory_tag: Some("global-cargo-jobs"),
        category: PromptCategory::DirectTechnical,
    },
    // --- Answerable: Verbose Conversational (6) ---
    PromptSpec {
        id: "ans-11",
        query: "Quick question before we ship today — can you remind me where the atlas Prometheus exporter serves runtime metrics?",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-metrics-path"),
        category: PromptCategory::VerboseConversational,
    },
    PromptSpec {
        id: "ans-12",
        query: "Earlier we talked about canary rollouts — could you confirm what error rate aborts atlas canary traffic?",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-canary-rule"),
        category: PromptCategory::VerboseConversational,
    },
    PromptSpec {
        id: "ans-13",
        query: "Please help me verify the cobalt public API tenant token bucket rate limit before continuing.",
        project: Some("cobalt"),
        expected_memory_tag: Some("cobalt-rate-limit"),
        category: PromptCategory::VerboseConversational,
    },
    PromptSpec {
        id: "ans-14",
        query: "Just checking right now: how should we format repository commits with Conventional Commits?",
        project: Some("cobalt"),
        expected_memory_tag: Some("global-commit-style"),
        category: PromptCategory::VerboseConversational,
    },
    PromptSpec {
        id: "ans-15",
        query: "I am currently debugging Python tooling on Windows — please remind me about PATH and Python 3.12.",
        project: Some("atlas"),
        expected_memory_tag: Some("global-python-path"),
        category: PromptCategory::VerboseConversational,
    },
    PromptSpec {
        id: "ans-16",
        query: "Before reviewing the queue change, can you tell me about atlas SQLite synchronous NORMAL mode?",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-sqlite-wal"),
        category: PromptCategory::VerboseConversational,
    },
    // --- Answerable: Bilingual French (4) ---
    PromptSpec {
        id: "ans-17",
        query: "sauvegarde nocturne atlas snapshots PostgreSQL europe-west9",
        project: Some("atlas"),
        expected_memory_tag: Some("atlas-backup-fr"),
        category: PromptCategory::BilingualFrench,
    },
    PromptSpec {
        id: "ans-18",
        query: "Peux-tu me rappeler les validations humaines pour le déploiement cobalt le vendredi?",
        project: Some("cobalt"),
        expected_memory_tag: Some("cobalt-deploiement-fr"),
        category: PromptCategory::BilingualFrench,
    },
    PromptSpec {
        id: "ans-19",
        query: "revues techniques mesure reproductible production",
        project: Some("atlas"),
        expected_memory_tag: Some("global-revue-fr"),
        category: PromptCategory::BilingualFrench,
    },
    PromptSpec {
        id: "ans-20",
        query: "Avant le lancement, peux-tu vérifier le gel des migrations SQLite pour cobalt?",
        project: Some("cobalt"),
        expected_memory_tag: Some("cobalt-deploiement-fr"),
        category: PromptCategory::BilingualFrench,
    },
    // --- Unanswerable: Off-Topic (6) ---
    PromptSpec {
        id: "unans-01",
        query: "sourdough bread hydration percentage fermentation schedule",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::OffTopicUnanswerable,
    },
    PromptSpec {
        id: "unans-02",
        query: "kubernetes helm chart autoscaler HPA memory target",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::OffTopicUnanswerable,
    },
    PromptSpec {
        id: "unans-03",
        query: "graphql federation subgraph caching directive",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::OffTopicUnanswerable,
    },
    PromptSpec {
        id: "unans-04",
        query: "recette ratatouille provencale temps cuisson four",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::OffTopicUnanswerable,
    },
    PromptSpec {
        id: "unans-05",
        query: "terraform backend dynamodb state locking region",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::OffTopicUnanswerable,
    },
    PromptSpec {
        id: "unans-06",
        query: "ios coreanimation metal shader frame pacing",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::OffTopicUnanswerable,
    },
    // --- Unanswerable: Generic Overlap Distractors (7) ---
    PromptSpec {
        id: "unans-07",
        query: "atlas server port configuration for Kafka consumer group broker",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::GenericOverlapDistractor,
    },
    PromptSpec {
        id: "unans-08",
        query: "atlas cache eviction policy for Memcached cluster sharding",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::GenericOverlapDistractor,
    },
    PromptSpec {
        id: "unans-09",
        query: "atlas worker queue retry schedule using Celery RabbitMQ broker",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::GenericOverlapDistractor,
    },
    PromptSpec {
        id: "unans-10",
        query: "cobalt public API GraphQL schema deprecation timeline",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::GenericOverlapDistractor,
    },
    PromptSpec {
        id: "unans-11",
        query: "cobalt worker crash handling for WebAssembly audio decoder",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::GenericOverlapDistractor,
    },
    PromptSpec {
        id: "unans-12",
        query: "Windows production deployment Docker swarm overlay network",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::GenericOverlapDistractor,
    },
    PromptSpec {
        id: "unans-13",
        query: "cobalt notification service Slack webhook signing secret rotation",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::GenericOverlapDistractor,
    },
    // --- Unanswerable: Near-Miss Identifier / Version Distractors (5) ---
    PromptSpec {
        id: "unans-14",
        query: "atlas gateway HTTP3 QUIC listener port 59999 TLSv1.2",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::NearMissIdentifierDistractor,
    },
    PromptSpec {
        id: "unans-15",
        query: "atlas webhook worker retry_budget_ms 86400s",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::NearMissIdentifierDistractor,
    },
    PromptSpec {
        id: "unans-16",
        query: "cobalt document parser JPEG limit 99 MiB 1200 dpi",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::NearMissIdentifierDistractor,
    },
    PromptSpec {
        id: "unans-17",
        query: "atlas PostgreSQL backup destination ap-northeast-1 S3 glacier",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::NearMissIdentifierDistractor,
    },
    PromptSpec {
        id: "unans-18",
        query: "cobalt SMTP relay sendgrid.net port 587 STARTTLS",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::NearMissIdentifierDistractor,
    },
    // --- Unanswerable: Wrong Scope (2) ---
    PromptSpec {
        id: "unans-19",
        query: "cobalt OAuth PKCE S256 keyring login",
        project: Some("atlas"),
        expected_memory_tag: None,
        category: PromptCategory::WrongScopeUnanswerable,
    },
    PromptSpec {
        id: "unans-20",
        query: "atlas Prometheus exporter metrics port 9102",
        project: Some("cobalt"),
        expected_memory_tag: None,
        category: PromptCategory::WrongScopeUnanswerable,
    },
];

/// Non-overlap micro-prompt sanity checks mirroring closed `#671`.
pub const MICRO_PROMPT_CHECKS: &[(&str, Option<&str>)] = &[
    ("ok", Some("atlas")),
    ("thanks!", Some("cobalt")),
    ("oui, merci", Some("atlas")),
    ("go ahead", Some("cobalt")),
];

/// One mode's aggregated metrics across the held-out suite.
#[derive(Debug, Clone, PartialEq)]
pub struct ModeMetrics {
    pub mode: AbstentionMode,
    pub total_prompts: usize,
    pub answerable_count: usize,
    pub unanswerable_count: usize,
    pub answerable_hits: usize,
    pub answerable_recall_success_pct: f64,
    pub irrelevant_injections: usize,
    pub irrelevant_injection_rate_pct: f64,
    pub band_high: usize,
    pub band_uncertain: usize,
    pub band_low: usize,
    pub rescue_attempts_total: usize,
    pub rescue_frequency_pct: f64,
    pub rescue_succeeded: usize,
    pub rescue_failed_abstain: usize,
    pub rescue_unavailable: usize,
    pub rescue_empty: usize,
    pub max_rescue_attempts_observed: usize,
    pub max_rescue_candidates_observed: usize,
    pub signal_dense_cosine: usize,
    pub signal_hybrid_activation: usize,
    pub signal_lexical_fallback: usize,
    pub signal_none: usize,
    pub total_latency_us: u64,
    pub mean_latency_us: f64,
    pub p95_latency_us: u64,
}

impl ModeMetrics {
    #[must_use]
    pub fn to_deterministic_json(&self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "total_prompts": self.total_prompts,
            "answerable_count": self.answerable_count,
            "unanswerable_count": self.unanswerable_count,
            "answerable_hits": self.answerable_hits,
            "answerable_recall_success_pct": round2(self.answerable_recall_success_pct),
            "irrelevant_injections": self.irrelevant_injections,
            "irrelevant_injection_rate_pct": round2(self.irrelevant_injection_rate_pct),
            "bands": {
                "high": self.band_high,
                "uncertain": self.band_uncertain,
                "low": self.band_low,
            },
            "rescue": {
                "attempts_total": self.rescue_attempts_total,
                "frequency_pct": round2(self.rescue_frequency_pct),
                "succeeded": self.rescue_succeeded,
                "failed_abstain": self.rescue_failed_abstain,
                "unavailable": self.rescue_unavailable,
                "empty_candidates": self.rescue_empty,
                "max_attempts_observed": self.max_rescue_attempts_observed,
                "max_candidates_observed": self.max_rescue_candidates_observed,
            },
            "signal_sources": {
                "dense_cosine": self.signal_dense_cosine,
                "hybrid_activation": self.signal_hybrid_activation,
                "lexical_overlap_fallback": self.signal_lexical_fallback,
                "none": self.signal_none,
            },
        })
    }
}

/// Comparison and honest verdict against [`PREREGISTERED_RULE`].
#[derive(Debug, Clone, PartialEq)]
pub struct RuleVerdict {
    pub irrelevant_injection_relative_reduction_pct: f64,
    pub answerable_recall_loss_pp: f64,
    pub irrelevant_reduction_ge_30pct: bool,
    pub answerable_loss_le_2pp: bool,
    pub rescue_attempts_bounded_le_1: bool,
    pub meets_preregistered_rule: bool,
}

impl RuleVerdict {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "irrelevant_injection_relative_reduction_pct": round2(self.irrelevant_injection_relative_reduction_pct),
            "answerable_recall_loss_pp": round2(self.answerable_recall_loss_pp),
            "irrelevant_reduction_ge_30pct": self.irrelevant_reduction_ge_30pct,
            "answerable_loss_le_2pp": self.answerable_loss_le_2pp,
            "rescue_attempts_bounded_le_1": self.rescue_attempts_bounded_le_1,
            "meets_preregistered_rule": self.meets_preregistered_rule,
        })
    }
}

/// Per-prompt diagnostic trace stored for transparent reporting.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptTrace {
    pub id: &'static str,
    pub category: PromptCategory,
    pub answerable: bool,
    pub baseline_returned: usize,
    pub baseline_hit: bool,
    pub calibrated_returned: usize,
    pub calibrated_hit: bool,
    pub band: ConfidenceBand,
    pub top_score: f64,
    pub margin: f64,
    pub rescue_outcome: RescueOutcome,
    pub rescue_attempts: usize,
}

impl PromptTrace {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "category": self.category.as_str(),
            "answerable": self.answerable,
            "baseline_returned": self.baseline_returned,
            "baseline_hit": self.baseline_hit,
            "calibrated_returned": self.calibrated_returned,
            "calibrated_hit": self.calibrated_hit,
            "band": self.band.as_str(),
            "top_score": round4(self.top_score),
            "margin": round4(self.margin),
            "rescue_outcome": self.rescue_outcome.as_str(),
            "rescue_attempts": self.rescue_attempts,
        })
    }
}

/// Complete paired evaluation report for issue #746.
#[derive(Debug, Clone)]
pub struct EvalReport {
    pub issue: u32,
    pub eval_limit: usize,
    pub config: CalibrationConfig,
    pub preregistered_rule: PreregisteredRule,
    pub baseline: ModeMetrics,
    pub calibrated: ModeMetrics,
    pub micro_prompts_excluded: usize,
    pub micro_prompts_total: usize,
    pub verdict: RuleVerdict,
    pub prompt_traces: Vec<PromptTrace>,
}

impl EvalReport {
    /// Deterministic JSON without non-deterministic wall-clock latency fields.
    #[must_use]
    pub fn to_deterministic_json(&self) -> Value {
        let traces: Vec<Value> = self
            .prompt_traces
            .iter()
            .map(PromptTrace::to_json)
            .collect();
        json!({
            "issue": self.issue,
            "experiment": "memory-calibrated-abstention-bounded-rescue",
            "engine_mode": "lexical_no_models_unchanged_recall",
            "default_paths_changed": false,
            "non_overlap": {
                "reranker_78": "none_no_cross_encoder_model_loaded",
                "micro_prompt_671": "excluded_never_rescued",
                "micro_prompts_excluded": self.micro_prompts_excluded,
                "micro_prompts_total": self.micro_prompts_total,
            },
            "eval_limit": self.eval_limit,
            "corpus_size": FROZEN_CORPUS.len(),
            "calibration_config": self.config.to_json(),
            "preregistered_rule": self.preregistered_rule.to_json(),
            "baseline": self.baseline.to_deterministic_json(),
            "calibrated": self.calibrated.to_deterministic_json(),
            "verdict": self.verdict.to_json(),
            "prompt_traces": traces,
        })
    }

    /// Full JSON report including measured wall-clock latency under `"timing"`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut out = self.to_deterministic_json();
        let overhead_pct = if self.baseline.mean_latency_us > 0.0 {
            (self.calibrated.mean_latency_us - self.baseline.mean_latency_us) * 100.0
                / self.baseline.mean_latency_us
        } else {
            0.0
        };
        out["timing"] = json!({
            "note": "wall-clock microseconds; ignored by deterministic drift-check unit test",
            "baseline_total_us": self.baseline.total_latency_us,
            "baseline_mean_us": round2(self.baseline.mean_latency_us),
            "baseline_p95_us": self.baseline.p95_latency_us,
            "calibrated_total_us": self.calibrated.total_latency_us,
            "calibrated_mean_us": round2(self.calibrated.mean_latency_us),
            "calibrated_p95_us": self.calibrated.p95_latency_us,
            "mean_overhead_pct": round2(overhead_pct),
        });
        out
    }
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

fn round4(val: f64) -> f64 {
    (val * 10_000.0).round() / 10_000.0
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        (num as f64) * 100.0 / (den as f64)
    }
}

fn p95_us(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() - 1) * 95) / 100;
    samples[idx]
}

/// Check the frozen pre-registered adoption rule without post-hoc adjustment.
#[must_use]
pub fn check_preregistered_rule(
    baseline: &ModeMetrics,
    calibrated: &ModeMetrics,
    rule: PreregisteredRule,
) -> RuleVerdict {
    let rel_reduction = if baseline.irrelevant_injection_rate_pct > 0.0 {
        (baseline.irrelevant_injection_rate_pct - calibrated.irrelevant_injection_rate_pct) * 100.0
            / baseline.irrelevant_injection_rate_pct
    } else {
        0.0
    };
    let recall_loss_pp =
        baseline.answerable_recall_success_pct - calibrated.answerable_recall_success_pct;
    let irrelevant_reduction_ge_30pct =
        rel_reduction >= rule.min_irrelevant_injection_relative_reduction_pct;
    let answerable_loss_le_2pp = recall_loss_pp <= rule.max_answerable_recall_loss_pp;
    let rescue_attempts_bounded_le_1 =
        calibrated.max_rescue_attempts_observed <= rule.max_rescue_attempts_per_query;
    let meets_preregistered_rule =
        irrelevant_reduction_ge_30pct && answerable_loss_le_2pp && rescue_attempts_bounded_le_1;
    RuleVerdict {
        irrelevant_injection_relative_reduction_pct: rel_reduction,
        answerable_recall_loss_pp: recall_loss_pp,
        irrelevant_reduction_ge_30pct,
        answerable_loss_le_2pp,
        rescue_attempts_bounded_le_1,
        meets_preregistered_rule,
    }
}

fn seed_corpus(conn: &mut Connection, corpus: &[MemorySpec]) -> Result<Vec<(&'static str, i64)>> {
    let batch: Vec<Value> = corpus
        .iter()
        .map(|spec| {
            json!({
                "kind": spec.kind,
                "scope": spec.scope,
                "text": spec.text,
                "observed_at": spec.observed_at,
                "session": spec.session,
                "tags": spec.tags,
            })
        })
        .collect();
    let out = crate::remember(conn, &Value::Array(batch), &[], "eval-746")?;
    let stored = out["stored"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing stored array in remember output: {out}"))?;
    anyhow::ensure!(
        stored.len() == corpus.len(),
        "expected {} stored rows, got {}: {out}",
        corpus.len(),
        stored.len()
    );
    corpus
        .iter()
        .zip(stored)
        .map(|(spec, item)| {
            let id = item["id"].as_i64().ok_or_else(|| {
                anyhow::anyhow!("failed to extract stored id for {}: {item}", spec.id_tag)
            })?;
            Ok((spec.id_tag, id))
        })
        .collect()
}

fn lookup_id(map: &[(&'static str, i64)], tag: &str) -> Option<i64> {
    map.iter().find(|(k, _)| *k == tag).map(|(_, id)| *id)
}

fn run_mode(
    conn: &Connection,
    prompts: &[PromptSpec],
    id_map: &[(&'static str, i64)],
    mode: AbstentionMode,
    cfg: &CalibrationConfig,
    limit: usize,
) -> Result<(ModeMetrics, Vec<super::AbstentionResult>)> {
    let mut answerable_count = 0usize;
    let mut unanswerable_count = 0usize;
    let mut answerable_hits = 0usize;
    let mut irrelevant_injections = 0usize;
    let mut band_high = 0usize;
    let mut band_uncertain = 0usize;
    let mut band_low = 0usize;
    let mut rescue_attempts_total = 0usize;
    let mut rescue_succeeded = 0usize;
    let mut rescue_failed_abstain = 0usize;
    let mut rescue_unavailable = 0usize;
    let mut rescue_empty = 0usize;
    let mut max_rescue_attempts_observed = 0usize;
    let mut max_rescue_candidates_observed = 0usize;
    let mut signal_dense_cosine = 0usize;
    let mut signal_hybrid_activation = 0usize;
    let mut signal_lexical_fallback = 0usize;
    let mut signal_none = 0usize;
    let mut latencies_us = Vec::with_capacity(prompts.len());
    let mut results = Vec::with_capacity(prompts.len());

    for prompt in prompts {
        let start = Instant::now();
        let res = recall_with_abstention(
            conn,
            prompt.query,
            prompt.project,
            limit,
            &[],
            &[],
            mode,
            cfg,
        )?;
        let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        latencies_us.push(elapsed_us);

        match res.confidence.band {
            ConfidenceBand::High => band_high += 1,
            ConfidenceBand::Uncertain => band_uncertain += 1,
            ConfidenceBand::Low => band_low += 1,
        }
        match res.confidence.signal_source {
            ConfidenceSignalSource::DenseCosine => signal_dense_cosine += 1,
            ConfidenceSignalSource::HybridActivation => signal_hybrid_activation += 1,
            ConfidenceSignalSource::LexicalOverlapFallback => signal_lexical_fallback += 1,
            ConfidenceSignalSource::None => signal_none += 1,
        }
        rescue_attempts_total += res.rescue_attempts;
        max_rescue_attempts_observed = max_rescue_attempts_observed.max(res.rescue_attempts);
        max_rescue_candidates_observed =
            max_rescue_candidates_observed.max(res.rescue_candidates_inspected);
        match res.rescue_outcome {
            RescueOutcome::NotAttempted => {}
            RescueOutcome::Succeeded => rescue_succeeded += 1,
            RescueOutcome::FailedAbstain => rescue_failed_abstain += 1,
            RescueOutcome::Unavailable => rescue_unavailable += 1,
            RescueOutcome::EmptyCandidates => rescue_empty += 1,
        }

        match prompt.expected_memory_tag {
            Some(tag) => {
                answerable_count += 1;
                let expected_id = lookup_id(id_map, tag);
                let hit = expected_id.is_some_and(|want| {
                    res.memories.iter().any(|m| m["id"].as_i64() == Some(want))
                });
                if hit {
                    answerable_hits += 1;
                }
            }
            None => {
                unanswerable_count += 1;
                if !res.memories.is_empty() {
                    irrelevant_injections += 1;
                }
            }
        }
        results.push(res);
    }

    let total_latency_us: u64 = latencies_us.iter().sum();
    let mean_latency_us = if latencies_us.is_empty() {
        0.0
    } else {
        total_latency_us as f64 / latencies_us.len() as f64
    };
    let p95 = p95_us(&mut latencies_us);

    let metrics = ModeMetrics {
        mode,
        total_prompts: prompts.len(),
        answerable_count,
        unanswerable_count,
        answerable_hits,
        answerable_recall_success_pct: pct(answerable_hits, answerable_count),
        irrelevant_injections,
        irrelevant_injection_rate_pct: pct(irrelevant_injections, unanswerable_count),
        band_high,
        band_uncertain,
        band_low,
        rescue_attempts_total,
        rescue_frequency_pct: pct(rescue_attempts_total, prompts.len()),
        rescue_succeeded,
        rescue_failed_abstain,
        rescue_unavailable,
        rescue_empty,
        max_rescue_attempts_observed,
        max_rescue_candidates_observed,
        signal_dense_cosine,
        signal_hybrid_activation,
        signal_lexical_fallback,
        signal_none,
        total_latency_us,
        mean_latency_us,
        p95_latency_us: p95,
    };
    Ok((metrics, results))
}

/// Run the fresh held-out paired evaluation against the real unchanged `crates/memory` recall engine.
pub fn run_eval(db_path: &Path, cfg: &CalibrationConfig) -> Result<EvalReport> {
    cfg.validate()?;
    let mut conn = footnote_search::store::open(db_path, true)?;
    let id_map = seed_corpus(&mut conn, FROZEN_CORPUS)?;

    // Warm one throwaway query so cold SQLite page loads don't skew timing asymmetry.
    let _ = crate::recall(
        &conn,
        "atlas gateway gRPC",
        Some("atlas"),
        DEFAULT_EVAL_LIMIT,
        &[],
        &[],
    )?;

    let (baseline, base_results) = run_mode(
        &conn,
        FROZEN_HELD_OUT_PROMPTS,
        &id_map,
        AbstentionMode::Baseline,
        cfg,
        DEFAULT_EVAL_LIMIT,
    )?;
    let (calibrated, cal_results) = run_mode(
        &conn,
        FROZEN_HELD_OUT_PROMPTS,
        &id_map,
        AbstentionMode::CalibratedWithBoundedRescue,
        cfg,
        DEFAULT_EVAL_LIMIT,
    )?;

    let mut micro_prompts_excluded = 0usize;
    for &(query, project) in MICRO_PROMPT_CHECKS {
        let res = recall_with_abstention(
            &conn,
            query,
            project,
            DEFAULT_EVAL_LIMIT,
            &[],
            &[],
            AbstentionMode::CalibratedWithBoundedRescue,
            cfg,
        )?;
        if res.eligibility == super::RescueEligibility::MicroQueryExcluded
            && res.rescue_attempts == 0
        {
            micro_prompts_excluded += 1;
        }
    }

    let mut prompt_traces = Vec::with_capacity(FROZEN_HELD_OUT_PROMPTS.len());
    for ((prompt, base), cal) in FROZEN_HELD_OUT_PROMPTS
        .iter()
        .zip(base_results.iter())
        .zip(cal_results.iter())
    {
        let (answerable, base_hit, cal_hit) = match prompt.expected_memory_tag {
            Some(tag) => {
                let want = lookup_id(&id_map, tag);
                let bh = want
                    .is_some_and(|id| base.memories.iter().any(|m| m["id"].as_i64() == Some(id)));
                let ch = want
                    .is_some_and(|id| cal.memories.iter().any(|m| m["id"].as_i64() == Some(id)));
                (true, bh, ch)
            }
            None => (false, false, false),
        };
        prompt_traces.push(PromptTrace {
            id: prompt.id,
            category: prompt.category,
            answerable,
            baseline_returned: base.memories.len(),
            baseline_hit: base_hit,
            calibrated_returned: cal.memories.len(),
            calibrated_hit: cal_hit,
            band: cal.confidence.band,
            top_score: cal.confidence.top_score,
            margin: cal.confidence.margin,
            rescue_outcome: cal.rescue_outcome,
            rescue_attempts: cal.rescue_attempts,
        });
    }

    let verdict = check_preregistered_rule(&baseline, &calibrated, PREREGISTERED_RULE);
    Ok(EvalReport {
        issue: 746,
        eval_limit: DEFAULT_EVAL_LIMIT,
        config: *cfg,
        preregistered_rule: PREREGISTERED_RULE,
        baseline,
        calibrated,
        micro_prompts_excluded,
        micro_prompts_total: MICRO_PROMPT_CHECKS.len(),
        verdict,
        prompt_traces,
    })
}
