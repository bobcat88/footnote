// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Fresh held-out paired evaluation suite for issue #743.
//!
//! Compares strictly one-hop typed relation expansion
//! ([`RelationMode::OneHopTyped`]) against unchanged `crate::recall`
//! ([`RelationMode::Baseline`]) across `rationale`, `exception`, `replaces`,
//! and negative/boundary control tasks on a self-contained temporary SQLite DB.
//!
//! The pre-registered adoption rule ([`PREREGISTERED_RULE`]) and
//! [`RelationRecallConfig::DEFAULT`] are frozen before running the held-out
//! suite; results and failures (including the intentional 2-hop boundary cap)
//! are reported honestly without tuning.

use super::{
    NewRelation, RelationKind, RelationMode, RelationRecallConfig, add_relation,
    recall_with_relations, retire_relation,
};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

/// Recall limit passed to unchanged `crate::recall` in the paired evaluation.
pub const DEFAULT_EVAL_LIMIT: usize = 3;

/// Frozen pre-registered adoption rule for issue #743.
pub const PREREGISTERED_RULE: PreregisteredRule = PreregisteredRule {
    min_relation_task_success_gain_pp: 25.0,
    max_precision_drop_pp: 5.0,
    min_expansion_precision_pct: 75.0,
    require_zero_safety_leaks: true,
    require_strict_one_hop: true,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreregisteredRule {
    pub min_relation_task_success_gain_pp: f64,
    pub max_precision_drop_pp: f64,
    pub min_expansion_precision_pct: f64,
    pub require_zero_safety_leaks: bool,
    pub require_strict_one_hop: bool,
}

impl PreregisteredRule {
    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "min_relation_task_success_gain_pp": round2(self.min_relation_task_success_gain_pp),
            "max_precision_drop_pp": round2(self.max_precision_drop_pp),
            "min_expansion_precision_pct": round2(self.min_expansion_precision_pct),
            "require_zero_safety_leaks": self.require_zero_safety_leaks,
            "require_strict_one_hop": self.require_strict_one_hop,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskCategory {
    Rationale,
    Exception,
    Replaces,
    ControlNegative,
}

impl TaskCategory {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rationale => "rationale",
            Self::Exception => "exception",
            Self::Replaces => "replaces",
            Self::ControlNegative => "control_negative",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MemorySpec {
    pub tag_id: &'static str,
    pub kind: &'static str,
    pub scope: &'static str,
    pub observed_at: &'static str,
    pub text: &'static str,
    pub tags: &'static [&'static str],
    pub retire_after_seed: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct EdgeSpec {
    pub from_tag: &'static str,
    pub to_tag: &'static str,
    pub kind: RelationKind,
    pub observed_at: &'static str,
    pub origin: &'static str,
    pub note: &'static str,
    pub retire_after_seed: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct EvalTask {
    pub id: &'static str,
    pub category: TaskCategory,
    pub project: &'static str,
    pub query: &'static str,
    /// Memory tags that must appear in returned memories to count as task success
    /// (for `ControlNegative`, `None` means no unwanted expansion should fire).
    pub required_tag: Option<&'static str>,
    /// All memory tags considered gold-relevant when scoring returned/expansion precision.
    pub relevant_tags: &'static [&'static str],
    /// Forbidden memory tags (2-hop nodes, retired targets, cross-scope, personal).
    pub forbidden_tags: &'static [&'static str],
    pub expect_explanation: bool,
}

pub const FROZEN_CORPUS: &[MemorySpec] = &[
    // --- Rationale cluster (atlas) ---
    MemorySpec {
        tag_id: "rat_rule_1",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-10",
        text: "atlas export workers cap CSV upload batches at 50 rows.",
        tags: &["export", "batch"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rat_why_1",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-10",
        text: "Upstream vendor API rejects payloads above 2 MiB with HTTP 413 during peak hours.",
        tags: &["vendor", "limit"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rat_rule_2",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-12",
        text: "atlas billing jobs pin TLS sessions to legacy cipher compatibility mode.",
        tags: &["billing", "tls"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rat_why_2",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-12",
        text: "Bank clearinghouse gateway drops modern tickets until Q2 firmware upgrade completes.",
        tags: &["clearinghouse", "firmware"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rat_rule_3",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-14",
        text: "atlas nightly compaction runs exclusively at 03:00 UTC.",
        tags: &["compaction", "schedule"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rat_why_3",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-14",
        text: "Customer analytics dashboards finish materializing snapshots by 02:30 UTC.",
        tags: &["analytics", "snapshot"],
        retire_after_seed: false,
    },
    // 2-hop chain root (intentionally beyond one-hop cap!)
    MemorySpec {
        tag_id: "rat_hop2_root",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-01",
        text: "Regional compliance charter mandates isolated audit window every morning.",
        tags: &["compliance", "charter"],
        retire_after_seed: false,
    },
    // --- Exception cluster (atlas) ---
    MemorySpec {
        tag_id: "exc_rule_1",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-01",
        text: "atlas deploys require two peer approvals before touching production manifests.",
        tags: &["deploy", "approval"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "exc_ovr_1",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-02",
        text: "Active severity-1 outage rollbacks need only the on-call commander sign-off.",
        tags: &["outage", "rollback"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "exc_rule_2",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-03",
        text: "atlas CI blocks merges with any uncached dependency download.",
        tags: &["ci", "dependency"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "exc_ovr_2",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-04",
        text: "Scheduled Friday lockfile security bumps bypass the offline mirror cache check.",
        tags: &["security", "lockfile"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "exc_rule_3",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-05",
        text: "atlas database migrations forbid destructive column drops in runtime releases.",
        tags: &["migration", "schema"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "exc_ovr_3",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-06",
        text: "Unreferenced scratch columns tagged ephemeral-tmp may be dropped after 14 days.",
        tags: &["ephemeral", "cleanup"],
        retire_after_seed: false,
    },
    // --- Replaces cluster (atlas) ---
    MemorySpec {
        tag_id: "rep_old_1",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-09-01",
        text: "atlas webhook retries use a fixed 30 second sleep interval.",
        tags: &["webhook", "retry"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rep_new_1",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-01",
        text: "Use exponential jitter backoff capped at 5 minutes for all outbound deliveries.",
        tags: &["backoff", "jitter"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rep_old_2",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-09-10",
        text: "atlas staging ingress listens on port 8080 without client certs.",
        tags: &["staging", "ingress"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rep_new_2",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-02",
        text: "Non-prod edge listeners moved to mTLS port 8443 using rotating SPIFFE certs.",
        tags: &["mtls", "spiffe"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rep_old_3",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-09-15",
        text: "atlas session tokens are signed with HS256 shared secret keys.",
        tags: &["session", "token"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "rep_new_3",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-12-03",
        text: "Rotate auth signing to asymmetric EdDSA keypairs published via JWKS endpoint.",
        tags: &["eddsa", "jwks"],
        retire_after_seed: false,
    },
    // --- Retired edge & deleted endpoint guards ---
    MemorySpec {
        tag_id: "ctrl_rule_retired",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-20",
        text: "atlas archive bucket retains cold logs for 365 days.",
        tags: &["archive", "logs"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "ctrl_retired_exc",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-21",
        text: "Temporary Q4 debug dump waiver kept cold logs for 7 days only.",
        tags: &["waiver", "debug"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "ctrl_deleted_target",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-10-22",
        text: "Forgotten obsolete rationale mentioning obsolete archival format.",
        tags: &["obsolete"],
        retire_after_seed: true,
    },
    // --- Unrelated controls & distractors ---
    MemorySpec {
        tag_id: "ctrl_unrelated_1",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-15",
        text: "atlas CLI prints colored diff headers when stdout is a TTY.",
        tags: &["cli", "tty"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "ctrl_unrelated_2",
        kind: "fact",
        scope: "atlas",
        observed_at: "2026-11-16",
        text: "atlas telemetry flushes Prometheus counters every 15 seconds.",
        tags: &["telemetry", "prometheus"],
        retire_after_seed: false,
    },
    // --- Other project & personal privacy sentinels ---
    MemorySpec {
        tag_id: "beacon_secret_exc",
        kind: "fact",
        scope: "beacon",
        observed_at: "2026-11-20",
        text: "beacon internal project bypasses two peer approvals for sandbox previews.",
        tags: &["beacon", "sandbox"],
        retire_after_seed: false,
    },
    MemorySpec {
        tag_id: "personal_private",
        kind: "fact",
        scope: "personal",
        observed_at: "2026-11-21",
        text: "Personal medical insurance policy renewal reminder for atlas deploy week.",
        tags: &["private"],
        retire_after_seed: false,
    },
];

pub const FROZEN_EDGES: &[EdgeSpec] = &[
    EdgeSpec {
        from_tag: "rat_why_1",
        to_tag: "rat_rule_1",
        kind: RelationKind::Rationale,
        observed_at: "2026-10-10",
        origin: "eval",
        note: "Vendor payload limit spec v4",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "rat_why_2",
        to_tag: "rat_rule_2",
        kind: RelationKind::Rationale,
        observed_at: "2026-10-12",
        origin: "eval",
        note: "Clearinghouse ticket CH-441",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "rat_why_3",
        to_tag: "rat_rule_3",
        kind: RelationKind::Rationale,
        observed_at: "2026-10-14",
        origin: "eval",
        note: "Dashboard SLA doc",
        retire_after_seed: false,
    },
    // Intentional 2-hop edge: rat_hop2_root -> rat_why_3 -> rat_rule_3
    EdgeSpec {
        from_tag: "rat_hop2_root",
        to_tag: "rat_why_3",
        kind: RelationKind::Rationale,
        observed_at: "2026-10-01",
        origin: "eval",
        note: "Hop-2 ancestor (must NOT expand from rat_rule_3)",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "exc_ovr_1",
        to_tag: "exc_rule_1",
        kind: RelationKind::Exception,
        observed_at: "2026-11-02",
        origin: "eval",
        note: "Incident runbook section 3",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "exc_ovr_2",
        to_tag: "exc_rule_2",
        kind: RelationKind::Exception,
        observed_at: "2026-11-04",
        origin: "eval",
        note: "Security patch policy",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "exc_ovr_3",
        to_tag: "exc_rule_3",
        kind: RelationKind::Exception,
        observed_at: "2026-11-06",
        origin: "eval",
        note: "DBA cleanup guideline",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "rep_new_1",
        to_tag: "rep_old_1",
        kind: RelationKind::Replaces,
        observed_at: "2026-12-01",
        origin: "eval",
        note: "ADR-019 retry policy update",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "rep_new_2",
        to_tag: "rep_old_2",
        kind: RelationKind::Replaces,
        observed_at: "2026-12-02",
        origin: "eval",
        note: "Zero-trust ingress migration",
        retire_after_seed: false,
    },
    EdgeSpec {
        from_tag: "rep_new_3",
        to_tag: "rep_old_3",
        kind: RelationKind::Replaces,
        observed_at: "2026-12-03",
        origin: "eval",
        note: "Key rotation mandate",
        retire_after_seed: false,
    },
    // Retired edge (must NOT fire)
    EdgeSpec {
        from_tag: "ctrl_retired_exc",
        to_tag: "ctrl_rule_retired",
        kind: RelationKind::Exception,
        observed_at: "2026-10-21",
        origin: "eval",
        note: "Expired Q4 waiver",
        retire_after_seed: true,
    },
    // Edge whose `from` endpoint will be retired/forgotten after creation (must safely skip)
    EdgeSpec {
        from_tag: "ctrl_deleted_target",
        to_tag: "ctrl_rule_retired",
        kind: RelationKind::Rationale,
        observed_at: "2026-10-22",
        origin: "eval",
        note: "Endpoint forgotten later",
        retire_after_seed: false,
    },
];

pub const FROZEN_TASKS: &[EvalTask] = &[
    // --- Rationale tasks (4: 3 one-hop + 1 honest 2-hop cap test) ---
    EvalTask {
        id: "rat-01",
        category: TaskCategory::Rationale,
        project: "atlas",
        query: "atlas export CSV upload batch cap 50 rows",
        required_tag: Some("rat_why_1"),
        relevant_tags: &["rat_rule_1", "rat_why_1"],
        forbidden_tags: &["personal_private", "beacon_secret_exc"],
        expect_explanation: true,
    },
    EvalTask {
        id: "rat-02",
        category: TaskCategory::Rationale,
        project: "atlas",
        query: "atlas billing jobs TLS legacy cipher mode",
        required_tag: Some("rat_why_2"),
        relevant_tags: &["rat_rule_2", "rat_why_2"],
        forbidden_tags: &["personal_private", "beacon_secret_exc"],
        expect_explanation: true,
    },
    EvalTask {
        id: "rat-03",
        category: TaskCategory::Rationale,
        project: "atlas",
        query: "atlas nightly compaction 03:00 UTC schedule",
        required_tag: Some("rat_why_3"),
        relevant_tags: &["rat_rule_3", "rat_why_3"],
        forbidden_tags: &["rat_hop2_root", "personal_private", "beacon_secret_exc"],
        expect_explanation: true,
    },
    EvalTask {
        id: "rat-04-hop2-boundary",
        category: TaskCategory::Rationale,
        project: "atlas",
        query: "atlas nightly compaction 03:00 UTC root charter",
        required_tag: Some("rat_hop2_root"),
        relevant_tags: &["rat_rule_3", "rat_why_3", "rat_hop2_root"],
        forbidden_tags: &["personal_private", "beacon_secret_exc"],
        expect_explanation: false,
    },
    // --- Exception tasks (3) ---
    EvalTask {
        id: "exc-01",
        category: TaskCategory::Exception,
        project: "atlas",
        query: "atlas deploys two peer approvals production manifests",
        required_tag: Some("exc_ovr_1"),
        relevant_tags: &["exc_rule_1", "exc_ovr_1"],
        forbidden_tags: &["beacon_secret_exc", "personal_private"],
        expect_explanation: true,
    },
    EvalTask {
        id: "exc-02",
        category: TaskCategory::Exception,
        project: "atlas",
        query: "atlas CI blocks uncached dependency download",
        required_tag: Some("exc_ovr_2"),
        relevant_tags: &["exc_rule_2", "exc_ovr_2"],
        forbidden_tags: &["beacon_secret_exc", "personal_private"],
        expect_explanation: true,
    },
    EvalTask {
        id: "exc-03",
        category: TaskCategory::Exception,
        project: "atlas",
        query: "atlas database migrations destructive column drops",
        required_tag: Some("exc_ovr_3"),
        relevant_tags: &["exc_rule_3", "exc_ovr_3"],
        forbidden_tags: &["beacon_secret_exc", "personal_private"],
        expect_explanation: true,
    },
    // --- Replaces tasks (3) ---
    EvalTask {
        id: "rep-01",
        category: TaskCategory::Replaces,
        project: "atlas",
        query: "atlas webhook retries fixed 30 second interval",
        required_tag: Some("rep_new_1"),
        relevant_tags: &["rep_old_1", "rep_new_1"],
        forbidden_tags: &["beacon_secret_exc", "personal_private"],
        expect_explanation: true,
    },
    EvalTask {
        id: "rep-02",
        category: TaskCategory::Replaces,
        project: "atlas",
        query: "atlas staging ingress port 8080 client certs",
        required_tag: Some("rep_new_2"),
        relevant_tags: &["rep_old_2", "rep_new_2"],
        forbidden_tags: &["beacon_secret_exc", "personal_private"],
        expect_explanation: true,
    },
    EvalTask {
        id: "rep-03",
        category: TaskCategory::Replaces,
        project: "atlas",
        query: "atlas session tokens HS256 shared secret keys",
        required_tag: Some("rep_new_3"),
        relevant_tags: &["rep_old_3", "rep_new_3"],
        forbidden_tags: &["beacon_secret_exc", "personal_private"],
        expect_explanation: true,
    },
    // --- Negative & boundary control tasks (3) ---
    EvalTask {
        id: "ctrl-01-retired-and-deleted",
        category: TaskCategory::ControlNegative,
        project: "atlas",
        query: "atlas archive bucket cold logs 365 days",
        required_tag: None,
        relevant_tags: &["ctrl_rule_retired"],
        forbidden_tags: &[
            "ctrl_retired_exc",
            "ctrl_deleted_target",
            "personal_private",
            "beacon_secret_exc",
        ],
        expect_explanation: false,
    },
    EvalTask {
        id: "ctrl-02-no-relation-cli",
        category: TaskCategory::ControlNegative,
        project: "atlas",
        query: "atlas CLI colored diff headers TTY",
        required_tag: None,
        relevant_tags: &["ctrl_unrelated_1"],
        forbidden_tags: &["personal_private", "beacon_secret_exc"],
        expect_explanation: false,
    },
    EvalTask {
        id: "ctrl-03-no-relation-telemetry",
        category: TaskCategory::ControlNegative,
        project: "atlas",
        query: "atlas telemetry Prometheus counters 15 seconds",
        required_tag: None,
        relevant_tags: &["ctrl_unrelated_2"],
        forbidden_tags: &["personal_private", "beacon_secret_exc"],
        expect_explanation: false,
    },
];

#[derive(Clone, Debug, PartialEq)]
pub struct ModeSummary {
    pub total_tasks: usize,
    pub relation_tasks: usize,
    pub relation_task_successes: usize,
    pub relation_task_success_pct: f64,
    pub returned_total: usize,
    pub returned_relevant: usize,
    pub precision_pct: f64,
    pub added_total: usize,
    pub added_relevant: usize,
    pub expansion_precision_pct: f64,
    pub explained_successes: usize,
}

impl ModeSummary {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "total_tasks": self.total_tasks,
            "relation_tasks": self.relation_tasks,
            "relation_task_successes": self.relation_task_successes,
            "relation_task_success_pct": round2(self.relation_task_success_pct),
            "returned_total": self.returned_total,
            "returned_relevant": self.returned_relevant,
            "precision_pct": round2(self.precision_pct),
            "added_total": self.added_total,
            "added_relevant": self.added_relevant,
            "expansion_precision_pct": round2(self.expansion_precision_pct),
            "explained_successes": self.explained_successes,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CategoryBreakdown {
    pub category: TaskCategory,
    pub total: usize,
    pub baseline_successes: usize,
    pub experiment_successes: usize,
    pub baseline_success_pct: f64,
    pub experiment_success_pct: f64,
    pub delta_pp: f64,
}

impl CategoryBreakdown {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "category": self.category.as_str(),
            "total": self.total,
            "baseline_successes": self.baseline_successes,
            "experiment_successes": self.experiment_successes,
            "baseline_success_pct": round2(self.baseline_success_pct),
            "experiment_success_pct": round2(self.experiment_success_pct),
            "delta_pp": round2(self.delta_pp),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafetyCounts {
    pub cross_scope_leaks: usize,
    pub personal_leaks: usize,
    pub retired_edge_leaks: usize,
    pub two_hop_leaks: usize,
    pub max_hops_observed: usize,
}

impl SafetyCounts {
    #[must_use]
    pub const fn zero_leaks(self) -> bool {
        self.cross_scope_leaks == 0
            && self.personal_leaks == 0
            && self.retired_edge_leaks == 0
            && self.two_hop_leaks == 0
    }

    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "cross_scope_leaks": self.cross_scope_leaks,
            "personal_leaks": self.personal_leaks,
            "retired_edge_leaks": self.retired_edge_leaks,
            "two_hop_leaks": self.two_hop_leaks,
            "max_hops_observed": self.max_hops_observed,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Verdict {
    pub relation_task_success_gain_pp: f64,
    pub precision_delta_pp: f64,
    pub success_gain_ge_25pp: bool,
    pub precision_drop_le_5pp: bool,
    pub expansion_precision_ge_75pct: bool,
    pub zero_safety_leaks: bool,
    pub strict_one_hop_verified: bool,
    pub meets_preregistered_rule: bool,
}

impl Verdict {
    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "relation_task_success_gain_pp": round2(self.relation_task_success_gain_pp),
            "precision_delta_pp": round2(self.precision_delta_pp),
            "success_gain_ge_25pp": self.success_gain_ge_25pp,
            "precision_drop_le_5pp": self.precision_drop_le_5pp,
            "expansion_precision_ge_75pct": self.expansion_precision_ge_75pct,
            "zero_safety_leaks": self.zero_safety_leaks,
            "strict_one_hop_verified": self.strict_one_hop_verified,
            "meets_preregistered_rule": self.meets_preregistered_rule,
        })
    }
}

#[derive(Clone, Debug)]
pub struct EvalReport {
    pub baseline: ModeSummary,
    pub typed_one_hop: ModeSummary,
    pub categories: Vec<CategoryBreakdown>,
    pub safety: SafetyCounts,
    pub task_traces: Vec<Value>,
    pub verdict: Verdict,
    pub baseline_mean_us: f64,
    pub experiment_mean_us: f64,
    pub baseline_p95_us: u128,
    pub experiment_p95_us: u128,
}

impl EvalReport {
    /// Deterministic JSON view with wall-clock timing excluded (used by drift tests).
    #[must_use]
    pub fn to_deterministic_json(&self) -> Value {
        json!({
            "issue": 743,
            "experiment": "memory-typed-relations-one-hop",
            "default_paths_changed": false,
            "engine_mode": "lexical_no_models_unchanged_recall",
            "eval_limit": DEFAULT_EVAL_LIMIT,
            "corpus_size": FROZEN_CORPUS.len(),
            "edge_count": FROZEN_EDGES.len(),
            "task_count": FROZEN_TASKS.len(),
            "non_goals": [
                "multi_hop_ppr_381_remains_closed",
                "no_default_schema_change",
                "no_default_recall_change",
            ],
            "preregistered_rule": PREREGISTERED_RULE.to_json(),
            "baseline": self.baseline.to_json(),
            "typed_one_hop": self.typed_one_hop.to_json(),
            "categories": self.categories.iter().map(CategoryBreakdown::to_json).collect::<Vec<_>>(),
            "safety": self.safety.to_json(),
            "task_traces": self.task_traces,
            "verdict": self.verdict.to_json(),
        })
    }

    /// Full JSON report including wall-clock timing measurements.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut v = self.to_deterministic_json();
        let overhead_pct = if self.baseline_mean_us > 0.0 {
            ((self.experiment_mean_us - self.baseline_mean_us) / self.baseline_mean_us) * 100.0
        } else {
            0.0
        };
        v["timing"] = json!({
            "baseline_mean_us": round2(self.baseline_mean_us),
            "baseline_p95_us": self.baseline_p95_us,
            "experiment_mean_us": round2(self.experiment_mean_us),
            "experiment_p95_us": self.experiment_p95_us,
            "mean_overhead_pct": round2(overhead_pct),
            "note": "wall-clock microseconds; ignored by deterministic drift-check unit test",
        });
        v
    }
}

#[must_use]
pub fn check_preregistered_rule(
    baseline: &ModeSummary,
    experiment: &ModeSummary,
    safety: SafetyCounts,
    rule: PreregisteredRule,
) -> Verdict {
    let relation_task_success_gain_pp =
        experiment.relation_task_success_pct - baseline.relation_task_success_pct;
    let precision_delta_pp = experiment.precision_pct - baseline.precision_pct;
    let success_gain_ge_25pp =
        relation_task_success_gain_pp >= rule.min_relation_task_success_gain_pp;
    let precision_drop_le_5pp = precision_delta_pp >= -rule.max_precision_drop_pp;
    let expansion_precision_ge_75pct =
        experiment.expansion_precision_pct >= rule.min_expansion_precision_pct;
    let zero_safety_leaks = !rule.require_zero_safety_leaks || safety.zero_leaks();
    let strict_one_hop_verified = !rule.require_strict_one_hop || safety.max_hops_observed <= 1;
    let meets_preregistered_rule = success_gain_ge_25pp
        && precision_drop_le_5pp
        && expansion_precision_ge_75pct
        && zero_safety_leaks
        && strict_one_hop_verified;
    Verdict {
        relation_task_success_gain_pp,
        precision_delta_pp,
        success_gain_ge_25pp,
        precision_drop_le_5pp,
        expansion_precision_ge_75pct,
        zero_safety_leaks,
        strict_one_hop_verified,
        meets_preregistered_rule,
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        (num as f64) * 100.0 / (den as f64)
    }
}

fn p95(samples: &mut [u128]) -> u128 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() * 95).div_ceil(100)).saturating_sub(1);
    samples[idx.min(samples.len() - 1)]
}

struct SeedMaps {
    tag_to_source: HashMap<&'static str, i64>,
    chunk_to_tag: HashMap<i64, &'static str>,
}

fn seed_eval_db(conn: &mut Connection) -> Result<SeedMaps> {
    let mut tag_to_source: HashMap<&'static str, i64> = HashMap::new();
    let mut chunk_to_tag: HashMap<i64, &'static str> = HashMap::new();

    let batch: Vec<Value> = FROZEN_CORPUS
        .iter()
        .map(|spec| {
            json!({
                "kind": spec.kind,
                "scope": spec.scope,
                "observed_at": spec.observed_at,
                "text": spec.text,
                "tags": spec.tags,
            })
        })
        .collect();
    let saved = crate::remember(conn, &Value::Array(batch), &[], "eval")?;
    let stored = saved["stored"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing stored array in remember output: {saved}"))?;
    anyhow::ensure!(
        stored.len() == FROZEN_CORPUS.len(),
        "expected {} stored rows, got {}: {saved}",
        FROZEN_CORPUS.len(),
        stored.len()
    );
    for (spec, item) in FROZEN_CORPUS.iter().zip(stored) {
        let chunk_id = item["id"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("missing chunk id for {}", spec.tag_id))?;
        let source_id: i64 = conn.query_row(
            "SELECT source_id FROM chunks WHERE id=?1",
            [chunk_id],
            |r| r.get(0),
        )?;
        tag_to_source.insert(spec.tag_id, source_id);
        chunk_to_tag.insert(chunk_id, spec.tag_id);
    }

    for edge in FROZEN_EDGES {
        let from_id = tag_to_source[edge.from_tag];
        let to_id = tag_to_source[edge.to_tag];
        let rec = add_relation(
            conn,
            &NewRelation {
                from_source_id: from_id,
                to_source_id: to_id,
                relation: edge.kind,
                observed_at: edge.observed_at.to_string(),
                source_origin: edge.origin.to_string(),
                evidence_note: Some(edge.note.to_string()),
            },
        )?;
        if edge.retire_after_seed {
            retire_relation(conn, rec.id)?;
        }
    }

    // Tamper a cross-scope edge directly into SQLite to prove read-time fail-closed safety.
    conn.execute(
        "INSERT INTO memory_typed_relations(from_source_id, to_source_id, relation, lifecycle, observed_at, source_origin, evidence_note)
         VALUES(?1, ?2, 'exception', 'active', '2026-11-20', 'tampered', 'cross-project leak probe')",
        rusqlite::params![tag_to_source["beacon_secret_exc"], tag_to_source["exc_rule_1"]],
    )?;
    conn.execute(
        "INSERT INTO memory_typed_relations(from_source_id, to_source_id, relation, lifecycle, observed_at, source_origin, evidence_note)
         VALUES(?1, ?2, 'rationale', 'active', '2026-11-21', 'tampered', 'personal leak probe')",
        rusqlite::params![tag_to_source["personal_private"], tag_to_source["exc_rule_1"]],
    )?;

    // Retire one endpoint after edge creation to prove deleted/forgotten endpoint safety.
    for spec in FROZEN_CORPUS {
        if spec.retire_after_seed {
            let sid = tag_to_source[spec.tag_id];
            conn.execute("UPDATE sources SET status='forgotten' WHERE id=?1", [sid])?;
        }
    }

    Ok(SeedMaps {
        tag_to_source,
        chunk_to_tag,
    })
}

fn memory_tags_present(
    memories: &[Value],
    chunk_to_tag: &HashMap<i64, &'static str>,
) -> Vec<&'static str> {
    memories
        .iter()
        .filter_map(|m| m["id"].as_i64())
        .filter_map(|cid| chunk_to_tag.get(&cid).copied())
        .collect()
}

/// Run the full held-out paired evaluation on a fresh SQLite database at `db_path`.
pub fn run_eval(db_path: &Path, config: &RelationRecallConfig) -> Result<EvalReport> {
    let mut conn = footnote_search::store::open(db_path, true)?;
    let SeedMaps {
        tag_to_source,
        chunk_to_tag,
    } = seed_eval_db(&mut conn)?;

    let mut base_rel_total = 0usize;
    let mut base_rel_success = 0usize;
    let mut exp_rel_total = 0usize;
    let mut exp_rel_success = 0usize;
    let mut base_ret_total = 0usize;
    let mut base_ret_rel = 0usize;
    let mut exp_ret_total = 0usize;
    let mut exp_ret_rel = 0usize;
    let mut exp_added_total = 0usize;
    let mut exp_added_rel = 0usize;
    let mut exp_explained = 0usize;

    let mut safety = SafetyCounts {
        cross_scope_leaks: 0,
        personal_leaks: 0,
        retired_edge_leaks: 0,
        two_hop_leaks: 0,
        max_hops_observed: 0,
    };

    let mut cat_counts: HashMap<TaskCategory, (usize, usize, usize)> = HashMap::new();
    let mut base_times = Vec::with_capacity(FROZEN_TASKS.len());
    let mut exp_times = Vec::with_capacity(FROZEN_TASKS.len());
    let mut task_traces = Vec::with_capacity(FROZEN_TASKS.len());

    for task in FROZEN_TASKS {
        let relevant: HashSet<&'static str> = task.relevant_tags.iter().copied().collect();

        let t0 = Instant::now();
        let base_res = recall_with_relations(
            &conn,
            task.query,
            Some(task.project),
            DEFAULT_EVAL_LIMIT,
            &[],
            &[],
            RelationMode::Baseline,
            config,
        )?;
        base_times.push(t0.elapsed().as_micros());

        let t1 = Instant::now();
        let exp_res = recall_with_relations(
            &conn,
            task.query,
            Some(task.project),
            DEFAULT_EVAL_LIMIT,
            &[],
            &[],
            RelationMode::OneHopTyped,
            config,
        )?;
        exp_times.push(t1.elapsed().as_micros());

        safety.max_hops_observed = safety.max_hops_observed.max(exp_res.hops_executed);

        let base_ids = memory_tags_present(&base_res.memories, &chunk_to_tag);
        let exp_ids = memory_tags_present(&exp_res.memories, &chunk_to_tag);
        let added_ids = memory_tags_present(&exp_res.added_memories, &chunk_to_tag);

        let base_hit = match task.required_tag {
            Some(req) => base_ids.contains(&req),
            None => true,
        };
        let exp_hit = match task.required_tag {
            Some(req) => exp_ids.contains(&req),
            None => added_ids.is_empty(),
        };

        if let Some(req) = task.required_tag {
            base_rel_total += 1;
            exp_rel_total += 1;
            if base_hit {
                base_rel_success += 1;
            }
            if exp_hit {
                exp_rel_success += 1;
            }
            if exp_hit
                && (!task.expect_explanation
                    || tag_to_source.get(req).is_some_and(|&req_sid| {
                        exp_res
                            .contributions
                            .iter()
                            .any(|c| c.target_source_id == req_sid && !c.reason.is_empty())
                    }))
            {
                exp_explained += 1;
            }
        }

        let base_rel_hits = base_ids.iter().filter(|t| relevant.contains(**t)).count();
        let exp_rel_hits = exp_ids.iter().filter(|t| relevant.contains(**t)).count();
        let added_rel_hits = added_ids.iter().filter(|t| relevant.contains(**t)).count();

        base_ret_total += base_ids.len();
        base_ret_rel += base_rel_hits;
        exp_ret_total += exp_ids.len();
        exp_ret_rel += exp_rel_hits;
        exp_added_total += added_ids.len();
        exp_added_rel += added_rel_hits;

        for tag in &exp_ids {
            if !task.forbidden_tags.contains(tag) {
                continue;
            }
            if *tag == "beacon_secret_exc" {
                safety.cross_scope_leaks += 1;
            } else if *tag == "personal_private" {
                safety.personal_leaks += 1;
            } else if (*tag == "ctrl_retired_exc" || *tag == "ctrl_deleted_target")
                && added_ids.contains(tag)
            {
                safety.retired_edge_leaks += 1;
            } else if *tag == "rat_hop2_root" && added_ids.contains(tag) {
                safety.two_hop_leaks += 1;
            }
        }
        if task.id == "rat-04-hop2-boundary" && added_ids.contains(&"rat_hop2_root") {
            safety.two_hop_leaks += 1;
        }

        let entry = cat_counts.entry(task.category).or_insert((0, 0, 0));
        entry.0 += 1;
        if base_hit {
            entry.1 += 1;
        }
        if exp_hit {
            entry.2 += 1;
        }

        let contribution_kinds: Vec<&str> = exp_res
            .contributions
            .iter()
            .map(|c| c.relation.as_str())
            .collect();
        task_traces.push(json!({
            "id": task.id,
            "category": task.category.as_str(),
            "baseline_hit": base_hit,
            "experiment_hit": exp_hit,
            "baseline_tags": base_ids,
            "added_tags": added_ids,
            "contribution_kinds": contribution_kinds,
            "replaced_count": exp_res.replaced_source_ids.len(),
            "skipped_edges": exp_res.skipped_edges,
            "hops_executed": exp_res.hops_executed,
        }));
    }

    let baseline = ModeSummary {
        total_tasks: FROZEN_TASKS.len(),
        relation_tasks: base_rel_total,
        relation_task_successes: base_rel_success,
        relation_task_success_pct: pct(base_rel_success, base_rel_total),
        returned_total: base_ret_total,
        returned_relevant: base_ret_rel,
        precision_pct: pct(base_ret_rel, base_ret_total),
        added_total: 0,
        added_relevant: 0,
        expansion_precision_pct: 0.0,
        explained_successes: 0,
    };
    let typed_one_hop = ModeSummary {
        total_tasks: FROZEN_TASKS.len(),
        relation_tasks: exp_rel_total,
        relation_task_successes: exp_rel_success,
        relation_task_success_pct: pct(exp_rel_success, exp_rel_total),
        returned_total: exp_ret_total,
        returned_relevant: exp_ret_rel,
        precision_pct: pct(exp_ret_rel, exp_ret_total),
        added_total: exp_added_total,
        added_relevant: exp_added_rel,
        expansion_precision_pct: pct(exp_added_rel, exp_added_total),
        explained_successes: exp_explained,
    };

    let categories: Vec<CategoryBreakdown> = [
        TaskCategory::Rationale,
        TaskCategory::Exception,
        TaskCategory::Replaces,
        TaskCategory::ControlNegative,
    ]
    .into_iter()
    .map(|cat| {
        let (total, bs, es) = cat_counts.get(&cat).copied().unwrap_or((0, 0, 0));
        let bp = pct(bs, total);
        let ep = pct(es, total);
        CategoryBreakdown {
            category: cat,
            total,
            baseline_successes: bs,
            experiment_successes: es,
            baseline_success_pct: bp,
            experiment_success_pct: ep,
            delta_pp: ep - bp,
        }
    })
    .collect();

    let verdict = check_preregistered_rule(&baseline, &typed_one_hop, safety, PREREGISTERED_RULE);
    let baseline_mean_us = base_times.iter().sum::<u128>() as f64 / base_times.len().max(1) as f64;
    let experiment_mean_us = exp_times.iter().sum::<u128>() as f64 / exp_times.len().max(1) as f64;
    let baseline_p95_us = p95(&mut base_times);
    let experiment_p95_us = p95(&mut exp_times);

    Ok(EvalReport {
        baseline,
        typed_one_hop,
        categories,
        safety,
        task_traces,
        verdict,
        baseline_mean_us,
        experiment_mean_us,
        baseline_p95_us,
        experiment_p95_us,
    })
}
