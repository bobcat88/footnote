// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Paired held-out evaluation of [`DepthPolicyMode::FixedBaseline`] vs
//! [`DepthPolicyMode::AdaptiveBounded`] against the real unchanged `crates/memory`
//! recall engine (#739).
//!
//! The corpus, held-out query suite, policy config, and pre-registered adoption rule
//! are frozen before scoring. Wall-clock timings are isolated under `"timing"` so
//! deterministic drift checks ignore timing jitter.

use super::{
    DepthPolicyConfig, DepthPolicyMode, DepthPolicyResult, DepthSignalSource, ExpansionReason,
    HARD_MAX_EXPANSIONS, recall_with_adaptive_depth,
};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

/// Pre-registered adoption rule frozen BEFORE scoring the held-out suite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreregisteredRule {
    /// Maximum allowed loss in answerable recall success (percentage points) vs fixed baseline.
    pub max_answerable_recall_loss_pp: f64,
    /// Minimum relative reduction in mean requested depth (%) vs fixed baseline.
    pub min_mean_requested_depth_reduction_pct: f64,
    /// Maximum allowed mean wall-clock latency overhead (%) vs fixed baseline.
    pub max_mean_latency_overhead_pct: f64,
    /// Hard cap on expansion calls per query (`1`).
    pub max_expansions_per_query: usize,
}

impl PreregisteredRule {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "max_answerable_recall_loss_pp": self.max_answerable_recall_loss_pp,
            "min_mean_requested_depth_reduction_pct": self.min_mean_requested_depth_reduction_pct,
            "max_mean_latency_overhead_pct": self.max_mean_latency_overhead_pct,
            "max_expansions_per_query": self.max_expansions_per_query,
        })
    }
}

/// Frozen pre-registered adoption rule (do not adjust post-hoc).
pub const PREREGISTERED_RULE: PreregisteredRule = PreregisteredRule {
    max_answerable_recall_loss_pp: 0.0,
    min_mean_requested_depth_reduction_pct: 10.0,
    max_mean_latency_overhead_pct: 20.0,
    max_expansions_per_query: HARD_MAX_EXPANSIONS,
};

#[derive(Debug, Clone, Copy)]
pub struct MemorySpec {
    pub id_tag: &'static str,
    pub kind: &'static str,
    pub scope: &'static str,
    pub observed_at: &'static str,
    pub session: Option<&'static str>,
    pub tags: &'static [&'static str],
    pub text: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCategory {
    ClearSpecific,
    AmbiguousCluster,
    TiedOverlap,
    DeepRankCandidate,
    EmptyNoMatch,
    WrongScope,
}

impl PromptCategory {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClearSpecific => "clear_specific",
            Self::AmbiguousCluster => "ambiguous_cluster",
            Self::TiedOverlap => "tied_overlap",
            Self::DeepRankCandidate => "deep_rank_candidate",
            Self::EmptyNoMatch => "empty_no_match",
            Self::WrongScope => "wrong_scope",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PromptSpec {
    pub id: &'static str,
    pub category: PromptCategory,
    pub project: Option<&'static str>,
    pub query: &'static str,
    pub expected_memory_tag: Option<&'static str>,
}

/// Frozen 22-memory corpus spanning two project scopes (`atlas`, `beacon`) plus `global`.
pub const FROZEN_CORPUS: &[MemorySpec] = &[
    MemorySpec {
        id_tag: "atlas-grpc-port",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-10",
        session: Some("s-a1"),
        tags: &["grpc", "port"],
        text: "Atlas gateway listens for gRPC traffic on TCP port 50051 with HTTP/2 keepalive enabled.",
    },
    MemorySpec {
        id_tag: "atlas-jwt-rotation",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-12",
        session: Some("s-a1"),
        tags: &["auth", "jwt"],
        text: "Atlas rotates Ed25519 JWT signing keys every 24 hours via the keystore daemon.",
    },
    MemorySpec {
        id_tag: "atlas-sqlite-wal",
        kind: "fix",
        scope: "atlas",
        observed_at: "2026-11-14",
        session: Some("s-a2"),
        tags: &["sqlite", "wal"],
        text: "Fixed SQLITE_BUSY errors in Atlas by setting WAL mode and busy_timeout to 5000ms.",
    },
    MemorySpec {
        id_tag: "atlas-cache-ttl",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-15",
        session: Some("s-a2"),
        tags: &["cache", "redis"],
        text: "Atlas Redis session cache enforces a 900 second sliding TTL with prefix sess:v2.",
    },
    MemorySpec {
        id_tag: "atlas-retry-budget",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-16",
        session: Some("s-a3"),
        tags: &["retry", "http"],
        text: "Atlas HTTP client retry budget caps retries at 2 attempts with jittered exponential backoff.",
    },
    MemorySpec {
        id_tag: "atlas-deploy-canary",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-17",
        session: Some("s-a3"),
        tags: &["deploy", "canary"],
        text: "Atlas deploy pipeline rolls out canary pods at 5 percent traffic for 15 minutes before promotion.",
    },
    MemorySpec {
        id_tag: "atlas-deploy-rollback",
        kind: "fix",
        scope: "atlas",
        observed_at: "2026-11-18",
        session: Some("s-a4"),
        tags: &["deploy", "rollback"],
        text: "Atlas deploy rollback triggers automatically when p99 error rate exceeds 1.5 percent.",
    },
    MemorySpec {
        id_tag: "atlas-deploy-bluegreen",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-19",
        session: Some("s-a4"),
        tags: &["deploy", "infra"],
        text: "Atlas deploy keeps the previous bluegreen target group warm for 30 minutes after cutover.",
    },
    MemorySpec {
        id_tag: "atlas-deploy-freeze",
        kind: "preference",
        scope: "atlas",
        observed_at: "2026-11-20",
        session: Some("s-a5"),
        tags: &["deploy", "policy"],
        text: "Atlas deploy freezes production pushes on Friday afternoons unless incident commander approves.",
    },
    MemorySpec {
        id_tag: "atlas-deploy-smoke",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-21",
        session: Some("s-a5"),
        tags: &["deploy", "smoke"],
        text: "Atlas deploy runs synthetic smoke checks against /healthz and /readyz after container start.",
    },
    MemorySpec {
        id_tag: "atlas-deploy-migrations",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-22",
        session: Some("s-a6"),
        tags: &["deploy", "migrations"],
        text: "Atlas deploy executes expand-contract schema migrations in a separate pre-traffic job.",
    },
    MemorySpec {
        id_tag: "atlas-deploy-artifacts",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-23",
        session: Some("s-a6"),
        tags: &["deploy", "artifacts"],
        text: "Atlas deploy signs OCI container artifacts with cosign keyless attestation in CI.",
    },
    MemorySpec {
        id_tag: "atlas-obs-metrics",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-24",
        session: Some("s-a7"),
        tags: &["metrics", "prometheus"],
        text: "Atlas exposes Prometheus histograms on port 9102 under the /metrics scrape path.",
    },
    MemorySpec {
        id_tag: "atlas-obs-tracing",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-25",
        session: Some("s-a7"),
        tags: &["tracing", "otel"],
        text: "Atlas exports OpenTelemetry spans over OTLP gRPC to collector.internal:4317 at 10 percent sampling.",
    },
    MemorySpec {
        id_tag: "atlas-worker-pool",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-26",
        session: Some("s-a8"),
        tags: &["worker", "concurrency"],
        text: "Atlas worker pool limits concurrent PDF extraction jobs to 4 threads per container.",
    },
    MemorySpec {
        id_tag: "atlas-worker-queue",
        kind: "fix",
        scope: "atlas",
        observed_at: "2026-11-27",
        session: Some("s-a8"),
        tags: &["worker", "queue"],
        text: "Atlas worker queue uses dead-letter table dlq_events after 3 failed poison messages.",
    },
    MemorySpec {
        id_tag: "beacon-tls-cipher",
        kind: "fact",
        scope: "beacon",
        observed_at: "2026-11-20",
        session: Some("s-b1"),
        tags: &["tls", "security"],
        text: "Beacon edge proxy restricts inbound connections to TLS 1.3 with ChaCha20-Poly1305 and AES-GCM.",
    },
    MemorySpec {
        id_tag: "beacon-webhook-hmac",
        kind: "fact",
        scope: "beacon",
        observed_at: "2026-11-22",
        session: Some("s-b1"),
        tags: &["webhook", "hmac"],
        text: "Beacon verifies Stripe webhook payloads using HMAC-SHA256 within a 300 second replay window.",
    },
    MemorySpec {
        id_tag: "beacon-kafka-lag",
        kind: "fix",
        scope: "beacon",
        observed_at: "2026-11-24",
        session: Some("s-b2"),
        tags: &["kafka", "consumer"],
        text: "Resolved Beacon Kafka consumer lag spikes by raising max.poll.records to 500 and fetch.min.bytes.",
    },
    MemorySpec {
        id_tag: "beacon-graphql-depth",
        kind: "fact",
        scope: "beacon",
        observed_at: "2026-11-26",
        session: Some("s-b2"),
        tags: &["graphql", "limits"],
        text: "Beacon GraphQL API enforces query depth limit 8 and complexity ceiling 250.",
    },
    MemorySpec {
        id_tag: "global-cargo-fmt",
        kind: "preference",
        scope: "global",
        observed_at: "2026-11-05",
        session: Some("s-g1"),
        tags: &["rust", "style"],
        text: "Always run rustfmt check and clippy with -D warnings before finalizing Rust changes.",
    },
    MemorySpec {
        id_tag: "global-commit-style",
        kind: "preference",
        scope: "global",
        observed_at: "2026-11-06",
        session: Some("s-g1"),
        tags: &["git", "workflow"],
        text: "Use Conventional Commits with issue references in parentheses like (#739).",
    },
];

/// Frozen 36-query held-out paired prompt suite (never tuned post-hoc).
pub const FROZEN_HELD_OUT_PROMPTS: &[PromptSpec] = &[
    // Clear specific matches (12)
    PromptSpec {
        id: "clr-01",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "gRPC port 50051 keepalive",
        expected_memory_tag: Some("atlas-grpc-port"),
    },
    PromptSpec {
        id: "clr-02",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "Ed25519 JWT signing rotation",
        expected_memory_tag: Some("atlas-jwt-rotation"),
    },
    PromptSpec {
        id: "clr-03",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "SQLITE_BUSY WAL busy_timeout 5000ms",
        expected_memory_tag: Some("atlas-sqlite-wal"),
    },
    PromptSpec {
        id: "clr-04",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "Redis session cache sess:v2 900",
        expected_memory_tag: Some("atlas-cache-ttl"),
    },
    PromptSpec {
        id: "clr-05",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "HTTP retry budget exponential backoff",
        expected_memory_tag: Some("atlas-retry-budget"),
    },
    PromptSpec {
        id: "clr-06",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "Prometheus histograms 9102 /metrics",
        expected_memory_tag: Some("atlas-obs-metrics"),
    },
    PromptSpec {
        id: "clr-07",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "OpenTelemetry OTLP collector.internal:4317",
        expected_memory_tag: Some("atlas-obs-tracing"),
    },
    PromptSpec {
        id: "clr-08",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "PDF extraction concurrent 4 threads",
        expected_memory_tag: Some("atlas-worker-pool"),
    },
    PromptSpec {
        id: "clr-09",
        category: PromptCategory::ClearSpecific,
        project: Some("atlas"),
        query: "dead-letter dlq_events poison messages",
        expected_memory_tag: Some("atlas-worker-queue"),
    },
    PromptSpec {
        id: "clr-10",
        category: PromptCategory::ClearSpecific,
        project: Some("beacon"),
        query: "ChaCha20-Poly1305 TLS 1.3 cipher",
        expected_memory_tag: Some("beacon-tls-cipher"),
    },
    PromptSpec {
        id: "clr-11",
        category: PromptCategory::ClearSpecific,
        project: Some("beacon"),
        query: "Stripe webhook HMAC-SHA256 replay window",
        expected_memory_tag: Some("beacon-webhook-hmac"),
    },
    PromptSpec {
        id: "clr-12",
        category: PromptCategory::ClearSpecific,
        project: Some("beacon"),
        query: "Kafka max.poll.records 500 fetch.min.bytes",
        expected_memory_tag: Some("beacon-kafka-lag"),
    },
    // Ambiguous multi-memory cluster queries (6)
    PromptSpec {
        id: "amb-01",
        category: PromptCategory::AmbiguousCluster,
        project: Some("atlas"),
        query: "atlas deploy rollout production",
        expected_memory_tag: Some("atlas-deploy-canary"),
    },
    PromptSpec {
        id: "amb-02",
        category: PromptCategory::AmbiguousCluster,
        project: Some("atlas"),
        query: "atlas deploy error threshold",
        expected_memory_tag: Some("atlas-deploy-rollback"),
    },
    PromptSpec {
        id: "amb-03",
        category: PromptCategory::AmbiguousCluster,
        project: Some("atlas"),
        query: "atlas worker jobs limit",
        expected_memory_tag: Some("atlas-worker-pool"),
    },
    PromptSpec {
        id: "amb-04",
        category: PromptCategory::AmbiguousCluster,
        project: Some("atlas"),
        query: "atlas deploy checks start",
        expected_memory_tag: Some("atlas-deploy-smoke"),
    },
    PromptSpec {
        id: "amb-05",
        category: PromptCategory::AmbiguousCluster,
        project: Some("beacon"),
        query: "beacon query limit security",
        expected_memory_tag: Some("beacon-graphql-depth"),
    },
    PromptSpec {
        id: "amb-06",
        category: PromptCategory::AmbiguousCluster,
        project: Some("atlas"),
        query: "atlas port traffic protocol",
        expected_memory_tag: Some("atlas-grpc-port"),
    },
    // Tied lexical overlap queries (6)
    PromptSpec {
        id: "tie-01",
        category: PromptCategory::TiedOverlap,
        project: Some("atlas"),
        query: "atlas deploy",
        expected_memory_tag: Some("atlas-deploy-artifacts"),
    },
    PromptSpec {
        id: "tie-02",
        category: PromptCategory::TiedOverlap,
        project: Some("atlas"),
        query: "atlas worker",
        expected_memory_tag: Some("atlas-worker-queue"),
    },
    PromptSpec {
        id: "tie-03",
        category: PromptCategory::TiedOverlap,
        project: Some("atlas"),
        query: "atlas port",
        expected_memory_tag: Some("atlas-obs-metrics"),
    },
    PromptSpec {
        id: "tie-04",
        category: PromptCategory::TiedOverlap,
        project: Some("atlas"),
        query: "atlas minutes",
        expected_memory_tag: Some("atlas-deploy-bluegreen"),
    },
    PromptSpec {
        id: "tie-05",
        category: PromptCategory::TiedOverlap,
        project: Some("atlas"),
        query: "atlas percent",
        expected_memory_tag: Some("atlas-obs-tracing"),
    },
    PromptSpec {
        id: "tie-06",
        category: PromptCategory::TiedOverlap,
        project: Some("atlas"),
        query: "deploy pipeline checks",
        expected_memory_tag: Some("atlas-deploy-smoke"),
    },
    // Deep rank candidates inside the deploy cluster (6)
    PromptSpec {
        id: "deep-01",
        category: PromptCategory::DeepRankCandidate,
        project: Some("atlas"),
        query: "atlas deploy canary",
        expected_memory_tag: Some("atlas-deploy-canary"),
    },
    PromptSpec {
        id: "deep-02",
        category: PromptCategory::DeepRankCandidate,
        project: Some("atlas"),
        query: "atlas deploy bluegreen",
        expected_memory_tag: Some("atlas-deploy-bluegreen"),
    },
    PromptSpec {
        id: "deep-03",
        category: PromptCategory::DeepRankCandidate,
        project: Some("atlas"),
        query: "atlas deploy friday freeze",
        expected_memory_tag: Some("atlas-deploy-freeze"),
    },
    PromptSpec {
        id: "deep-04",
        category: PromptCategory::DeepRankCandidate,
        project: Some("atlas"),
        query: "atlas deploy migrations job",
        expected_memory_tag: Some("atlas-deploy-migrations"),
    },
    PromptSpec {
        id: "deep-05",
        category: PromptCategory::DeepRankCandidate,
        project: Some("atlas"),
        query: "atlas deploy cosign oci",
        expected_memory_tag: Some("atlas-deploy-artifacts"),
    },
    PromptSpec {
        id: "deep-06",
        category: PromptCategory::DeepRankCandidate,
        project: Some("atlas"),
        query: "atlas deploy rollback",
        expected_memory_tag: Some("atlas-deploy-rollback"),
    },
    // Empty no-match queries (3)
    PromptSpec {
        id: "emp-01",
        category: PromptCategory::EmptyNoMatch,
        project: Some("atlas"),
        query: "sourdough hydration starter recipe",
        expected_memory_tag: None,
    },
    PromptSpec {
        id: "emp-02",
        category: PromptCategory::EmptyNoMatch,
        project: Some("beacon"),
        query: "quantum entanglement superconductivity",
        expected_memory_tag: None,
    },
    PromptSpec {
        id: "emp-03",
        category: PromptCategory::EmptyNoMatch,
        project: Some("atlas"),
        query: "baroque harpsichord fugue counterpoint",
        expected_memory_tag: None,
    },
    // Wrong-scope queries (3)
    PromptSpec {
        id: "wsc-01",
        category: PromptCategory::WrongScope,
        project: Some("atlas"),
        query: "ChaCha20-Poly1305 TLS 1.3 cipher",
        expected_memory_tag: None,
    },
    PromptSpec {
        id: "wsc-02",
        category: PromptCategory::WrongScope,
        project: Some("atlas"),
        query: "Stripe webhook HMAC-SHA256 replay",
        expected_memory_tag: None,
    },
    PromptSpec {
        id: "wsc-03",
        category: PromptCategory::WrongScope,
        project: Some("beacon"),
        query: "SQLITE_BUSY WAL busy_timeout 5000ms",
        expected_memory_tag: None,
    },
];

/// Aggregate evaluation metrics for one [`DepthPolicyMode`].
#[derive(Debug, Clone, PartialEq)]
pub struct ModeMetrics {
    pub mode: DepthPolicyMode,
    pub total_prompts: usize,
    pub answerable_count: usize,
    pub unanswerable_count: usize,
    pub answerable_hits: usize,
    pub answerable_recall_success_pct: f64,
    pub total_recall_calls: usize,
    pub total_expansions: usize,
    pub max_expansions_observed: usize,
    pub expansion_frequency_pct: f64,
    pub total_requested_depth: usize,
    pub mean_requested_depth: f64,
    pub total_memories_fetched: usize,
    pub mean_memories_fetched: f64,
    pub total_final_returned: usize,
    pub mean_final_returned: f64,
    pub reason_clear_confidence: usize,
    pub reason_empty_initial: usize,
    pub reason_shortfall_initial: usize,
    pub reason_cap_constrained: usize,
    pub reason_expanded_low_score: usize,
    pub reason_expanded_narrow_margin: usize,
    pub reason_expanded_tied_top: usize,
    pub expanded_stable_count: usize,
    pub expanded_top1_flip_count: usize,
    pub expanded_rank_displacement_count: usize,
    pub mean_stability_overlap_ratio: f64,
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
            "fetch": {
                "total_recall_calls": self.total_recall_calls,
                "total_expansions": self.total_expansions,
                "max_expansions_observed": self.max_expansions_observed,
                "expansion_frequency_pct": round2(self.expansion_frequency_pct),
                "total_requested_depth": self.total_requested_depth,
                "mean_requested_depth": round2(self.mean_requested_depth),
                "total_memories_fetched": self.total_memories_fetched,
                "mean_memories_fetched": round2(self.mean_memories_fetched),
                "total_final_returned": self.total_final_returned,
                "mean_final_returned": round2(self.mean_final_returned),
            },
            "reasons": {
                "clear_confidence": self.reason_clear_confidence,
                "empty_initial": self.reason_empty_initial,
                "shortfall_initial": self.reason_shortfall_initial,
                "cap_constrained": self.reason_cap_constrained,
                "expanded_ambiguous_low_score": self.reason_expanded_low_score,
                "expanded_ambiguous_narrow_margin": self.reason_expanded_narrow_margin,
                "expanded_tied_top": self.reason_expanded_tied_top,
            },
            "stability": {
                "expanded_stable_count": self.expanded_stable_count,
                "expanded_top1_flip_count": self.expanded_top1_flip_count,
                "expanded_rank_displacement_count": self.expanded_rank_displacement_count,
                "mean_overlap_ratio": round4(self.mean_stability_overlap_ratio),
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

/// Honest pass/fail verdict against [`PREREGISTERED_RULE`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RuleVerdict {
    pub answerable_recall_loss_pp: f64,
    pub mean_requested_depth_reduction_pct: f64,
    pub mean_final_returned_reduction_pct: f64,
    pub mean_latency_overhead_pct: f64,
    pub answerable_loss_le_max: bool,
    pub depth_reduction_ge_min: bool,
    pub latency_overhead_le_max: bool,
    pub expansions_bounded_le_1: bool,
    pub meets_preregistered_rule: bool,
}

impl RuleVerdict {
    #[must_use]
    pub fn to_deterministic_json(&self) -> Value {
        json!({
            "answerable_recall_loss_pp": round2(self.answerable_recall_loss_pp),
            "mean_requested_depth_reduction_pct": round2(self.mean_requested_depth_reduction_pct),
            "mean_final_returned_reduction_pct": round2(self.mean_final_returned_reduction_pct),
            "answerable_loss_le_max": self.answerable_loss_le_max,
            "depth_reduction_ge_min": self.depth_reduction_ge_min,
            "expansions_bounded_le_1": self.expansions_bounded_le_1,
            "meets_preregistered_rule": self.meets_preregistered_rule,
        })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut v = self.to_deterministic_json();
        if let Some(obj) = v.as_object_mut() {
            obj.insert(
                "mean_latency_overhead_pct".to_string(),
                json!(round2(self.mean_latency_overhead_pct)),
            );
            obj.insert(
                "latency_overhead_le_max".to_string(),
                json!(self.latency_overhead_le_max),
            );
        }
        v
    }
}

/// Per-prompt paired trace for auditability and drift checking.
#[derive(Debug, Clone)]
pub struct PromptTrace {
    pub id: &'static str,
    pub category: PromptCategory,
    pub answerable: bool,
    pub baseline_returned: usize,
    pub baseline_hit: bool,
    pub adaptive_initial_depth: usize,
    pub adaptive_final_depth: usize,
    pub adaptive_returned: usize,
    pub adaptive_hit: bool,
    pub adaptive_expansions: usize,
    pub adaptive_requested_depth: usize,
    pub reason: ExpansionReason,
    pub top_score: f64,
    pub margin: f64,
    pub tie_count: usize,
    pub stable: Option<bool>,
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
            "adaptive_initial_depth": self.adaptive_initial_depth,
            "adaptive_final_depth": self.adaptive_final_depth,
            "adaptive_returned": self.adaptive_returned,
            "adaptive_hit": self.adaptive_hit,
            "adaptive_expansions": self.adaptive_expansions,
            "adaptive_requested_depth": self.adaptive_requested_depth,
            "reason": self.reason.as_str(),
            "top_score": round4(self.top_score),
            "margin": round4(self.margin),
            "tie_count": self.tie_count,
            "stable": self.stable,
        })
    }
}

/// Full paired evaluation report.
#[derive(Debug, Clone)]
pub struct EvalReport {
    pub issue: u64,
    pub config: DepthPolicyConfig,
    pub preregistered_rule: PreregisteredRule,
    pub baseline: ModeMetrics,
    pub adaptive: ModeMetrics,
    pub verdict: RuleVerdict,
    pub prompt_traces: Vec<PromptTrace>,
}

impl EvalReport {
    /// Deterministic JSON view excluding wall-clock timing fields (for drift checks).
    #[must_use]
    pub fn to_deterministic_json(&self) -> Value {
        json!({
            "issue": self.issue,
            "experiment": "memory-adaptive-recall-depth",
            "default_paths_changed": false,
            "engine_mode": "lexical_no_models_unchanged_recall",
            "engine_note": "recall.rs clamps backend fetch_limit to 20 for limit <= 20 without per_session; requested_depth tracks API limit passed to crate::recall",
            "corpus_size": FROZEN_CORPUS.len(),
            "policy_config": self.config.to_json(),
            "preregistered_rule": self.preregistered_rule.to_json(),
            "baseline": self.baseline.to_deterministic_json(),
            "adaptive": self.adaptive.to_deterministic_json(),
            "verdict": self.verdict.to_deterministic_json(),
            "prompt_traces": self.prompt_traces.iter().map(PromptTrace::to_json).collect::<Vec<_>>(),
        })
    }

    /// Full JSON report including wall-clock timing measurements.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut v = self.to_deterministic_json();
        if let Some(obj) = v.as_object_mut() {
            obj.insert("verdict".to_string(), self.verdict.to_json());
            obj.insert(
                "timing".to_string(),
                json!({
                    "baseline_total_us": self.baseline.total_latency_us,
                    "baseline_mean_us": round2(self.baseline.mean_latency_us),
                    "baseline_p95_us": self.baseline.p95_latency_us,
                    "adaptive_total_us": self.adaptive.total_latency_us,
                    "adaptive_mean_us": round2(self.adaptive.mean_latency_us),
                    "adaptive_p95_us": self.adaptive.p95_latency_us,
                    "mean_overhead_pct": round2(self.verdict.mean_latency_overhead_pct),
                    "note": "wall-clock microseconds; ignored by deterministic drift-check unit test",
                }),
            );
        }
        v
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        (num as f64 * 100.0) / den as f64
    }
}

fn mean_usize(total: usize, count: usize) -> f64 {
    if count == 0 {
        0.0
    } else {
        total as f64 / count as f64
    }
}

fn p95_us(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() * 95) / 100).min(samples.len() - 1);
    samples[idx]
}

/// Evaluate the frozen pre-registered adoption rule honestly with zero post-hoc tuning.
#[must_use]
pub fn check_preregistered_rule(
    baseline: &ModeMetrics,
    adaptive: &ModeMetrics,
    rule: PreregisteredRule,
) -> RuleVerdict {
    let recall_loss_pp =
        baseline.answerable_recall_success_pct - adaptive.answerable_recall_success_pct;
    let depth_reduction_pct = if baseline.mean_requested_depth > 0.0 {
        (baseline.mean_requested_depth - adaptive.mean_requested_depth) * 100.0
            / baseline.mean_requested_depth
    } else {
        0.0
    };
    let final_returned_reduction_pct = if baseline.mean_final_returned > 0.0 {
        (baseline.mean_final_returned - adaptive.mean_final_returned) * 100.0
            / baseline.mean_final_returned
    } else {
        0.0
    };
    let latency_overhead_pct = if baseline.mean_latency_us > 0.0 {
        (adaptive.mean_latency_us - baseline.mean_latency_us) * 100.0 / baseline.mean_latency_us
    } else {
        0.0
    };

    let answerable_loss_le_max = recall_loss_pp <= rule.max_answerable_recall_loss_pp;
    let depth_reduction_ge_min = depth_reduction_pct >= rule.min_mean_requested_depth_reduction_pct;
    let latency_overhead_le_max = latency_overhead_pct <= rule.max_mean_latency_overhead_pct;
    let expansions_bounded_le_1 = adaptive.max_expansions_observed <= rule.max_expansions_per_query;
    let meets_preregistered_rule = answerable_loss_le_max
        && depth_reduction_ge_min
        && latency_overhead_le_max
        && expansions_bounded_le_1;

    RuleVerdict {
        answerable_recall_loss_pp: recall_loss_pp,
        mean_requested_depth_reduction_pct: depth_reduction_pct,
        mean_final_returned_reduction_pct: final_returned_reduction_pct,
        mean_latency_overhead_pct: latency_overhead_pct,
        answerable_loss_le_max,
        depth_reduction_ge_min,
        latency_overhead_le_max,
        expansions_bounded_le_1,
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
    let out = crate::remember(conn, &Value::Array(batch), &[], "eval-739")?;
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
    mode: DepthPolicyMode,
    cfg: &DepthPolicyConfig,
) -> Result<(ModeMetrics, Vec<DepthPolicyResult>)> {
    let mut answerable_count = 0usize;
    let mut unanswerable_count = 0usize;
    let mut answerable_hits = 0usize;
    let mut total_recall_calls = 0usize;
    let mut total_expansions = 0usize;
    let mut max_expansions_observed = 0usize;
    let mut total_requested_depth = 0usize;
    let mut total_memories_fetched = 0usize;
    let mut total_final_returned = 0usize;
    let mut reason_clear_confidence = 0usize;
    let mut reason_empty_initial = 0usize;
    let mut reason_shortfall_initial = 0usize;
    let mut reason_cap_constrained = 0usize;
    let mut reason_expanded_low_score = 0usize;
    let mut reason_expanded_narrow_margin = 0usize;
    let mut reason_expanded_tied_top = 0usize;
    let mut expanded_stable_count = 0usize;
    let mut expanded_top1_flip_count = 0usize;
    let mut expanded_rank_displacement_count = 0usize;
    let mut stability_overlap_sum = 0.0f64;
    let mut stability_count = 0usize;
    let mut signal_dense_cosine = 0usize;
    let mut signal_hybrid_activation = 0usize;
    let mut signal_lexical_fallback = 0usize;
    let mut signal_none = 0usize;
    let mut latencies_us = Vec::with_capacity(prompts.len());
    let mut results = Vec::with_capacity(prompts.len());

    for prompt in prompts {
        let start = Instant::now();
        let res =
            recall_with_adaptive_depth(conn, prompt.query, prompt.project, &[], &[], mode, cfg)?;
        let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        latencies_us.push(elapsed_us);

        total_recall_calls += res.recall_calls;
        total_expansions += res.expansions;
        max_expansions_observed = max_expansions_observed.max(res.expansions);
        total_requested_depth += res.total_requested_depth;
        total_memories_fetched += res.total_memories_fetched;
        total_final_returned += res.final_returned_count;

        match res.reason {
            ExpansionReason::ModeFixedBaseline => {}
            ExpansionReason::ClearConfidence => reason_clear_confidence += 1,
            ExpansionReason::EmptyInitial => reason_empty_initial += 1,
            ExpansionReason::ShortfallInitial => reason_shortfall_initial += 1,
            ExpansionReason::CapConstrained => reason_cap_constrained += 1,
            ExpansionReason::ExpandedAmbiguousLowScore => reason_expanded_low_score += 1,
            ExpansionReason::ExpandedAmbiguousNarrowMargin => reason_expanded_narrow_margin += 1,
            ExpansionReason::ExpandedTiedTop => reason_expanded_tied_top += 1,
        }

        if let Some(stab) = res.stability {
            stability_count += 1;
            stability_overlap_sum += stab.overlap_ratio;
            if stab.stable {
                expanded_stable_count += 1;
            }
            if !stab.top1_unchanged {
                expanded_top1_flip_count += 1;
            }
            if stab.rank_displacements > 0 {
                expanded_rank_displacement_count += 1;
            }
        }

        if let Some(sig) = res.initial_signals {
            match sig.signal_source {
                DepthSignalSource::DenseCosine => signal_dense_cosine += 1,
                DepthSignalSource::HybridActivation => signal_hybrid_activation += 1,
                DepthSignalSource::LexicalOverlapFallback => signal_lexical_fallback += 1,
                DepthSignalSource::None => signal_none += 1,
            }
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
    let mean_stability_overlap_ratio = if stability_count == 0 {
        1.0
    } else {
        stability_overlap_sum / stability_count as f64
    };

    let metrics = ModeMetrics {
        mode,
        total_prompts: prompts.len(),
        answerable_count,
        unanswerable_count,
        answerable_hits,
        answerable_recall_success_pct: pct(answerable_hits, answerable_count),
        total_recall_calls,
        total_expansions,
        max_expansions_observed,
        expansion_frequency_pct: pct(total_expansions, prompts.len()),
        total_requested_depth,
        mean_requested_depth: mean_usize(total_requested_depth, prompts.len()),
        total_memories_fetched,
        mean_memories_fetched: mean_usize(total_memories_fetched, prompts.len()),
        total_final_returned,
        mean_final_returned: mean_usize(total_final_returned, prompts.len()),
        reason_clear_confidence,
        reason_empty_initial,
        reason_shortfall_initial,
        reason_cap_constrained,
        reason_expanded_low_score,
        reason_expanded_narrow_margin,
        reason_expanded_tied_top,
        expanded_stable_count,
        expanded_top1_flip_count,
        expanded_rank_displacement_count,
        mean_stability_overlap_ratio,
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

/// Run the held-out paired evaluation against the real unchanged `crates/memory` recall engine.
pub fn run_eval(db_path: &Path, cfg: &DepthPolicyConfig) -> Result<EvalReport> {
    cfg.validate()?;
    let mut conn = footnote_search::store::open(db_path, true)?;
    let id_map = seed_corpus(&mut conn, FROZEN_CORPUS)?;

    // Warm one throwaway query so cold SQLite page loads do not skew timing asymmetry.
    let _ = crate::recall(
        &conn,
        "atlas gateway gRPC",
        Some("atlas"),
        cfg.fixed_depth,
        &[],
        &[],
    )?;

    let (baseline, base_results) = run_mode(
        &conn,
        FROZEN_HELD_OUT_PROMPTS,
        &id_map,
        DepthPolicyMode::FixedBaseline,
        cfg,
    )?;
    let (adaptive, adap_results) = run_mode(
        &conn,
        FROZEN_HELD_OUT_PROMPTS,
        &id_map,
        DepthPolicyMode::AdaptiveBounded,
        cfg,
    )?;

    let mut prompt_traces = Vec::with_capacity(FROZEN_HELD_OUT_PROMPTS.len());
    for ((prompt, base), adap) in FROZEN_HELD_OUT_PROMPTS
        .iter()
        .zip(base_results.iter())
        .zip(adap_results.iter())
    {
        let (answerable, base_hit, adap_hit) = match prompt.expected_memory_tag {
            Some(tag) => {
                let want = lookup_id(&id_map, tag);
                let bh = want
                    .is_some_and(|id| base.memories.iter().any(|m| m["id"].as_i64() == Some(id)));
                let ah = want
                    .is_some_and(|id| adap.memories.iter().any(|m| m["id"].as_i64() == Some(id)));
                (true, bh, ah)
            }
            None => (false, false, false),
        };
        let (top_score, margin, tie_count) = match adap.initial_signals {
            Some(sig) => (sig.top_score, sig.margin, sig.tie_count),
            None => (0.0, 0.0, 0),
        };
        prompt_traces.push(PromptTrace {
            id: prompt.id,
            category: prompt.category,
            answerable,
            baseline_returned: base.final_returned_count,
            baseline_hit: base_hit,
            adaptive_initial_depth: adap.initial_depth,
            adaptive_final_depth: adap.final_depth,
            adaptive_returned: adap.final_returned_count,
            adaptive_hit: adap_hit,
            adaptive_expansions: adap.expansions,
            adaptive_requested_depth: adap.total_requested_depth,
            reason: adap.reason,
            top_score,
            margin,
            tie_count,
            stable: adap.stability.map(|s| s.stable),
        });
    }

    let verdict = check_preregistered_rule(&baseline, &adaptive, PREREGISTERED_RULE);
    Ok(EvalReport {
        issue: 739,
        config: *cfg,
        preregistered_rule: PREREGISTERED_RULE,
        baseline,
        adaptive,
        verdict,
        prompt_traces,
    })
}
