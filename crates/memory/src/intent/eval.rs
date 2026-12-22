// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Fresh held-out paired evaluation suite for issue #741.
//!
//! Runs against the real, unchanged `crates/memory` recall engine (`crate::recall`)
//! on a self-contained temporary SQLite database populated with realistic English and
//! French memories across 6 multi-kind topic clusters (plus 2 neutral reference facts).
//!
//! Each topic cluster contains all four memory kinds (`fact` decision, `fix` error_fix,
//! `preference` convention, `session` history) sharing core topic nouns so lexical recall
//! faces realistic competing candidates instead of trivial unique-keyword lookups.
//!
//! Both [`IntentRankingConfig::DEFAULT`] and [`PREREGISTERED_RULE`] are frozen BEFORE
//! running [`FROZEN_HELD_OUT_PROMPTS`] and results are reported honestly without post-hoc
//! threshold tuning.

use super::{IntentRankingConfig, IntentRankingMode, QueryIntent, recall_with_intent};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

/// Default recall limit used in the paired evaluation suite.
pub const DEFAULT_EVAL_LIMIT: usize = 5;

/// Frozen pre-registered adoption rule checked against the held-out suite (#741).
pub const PREREGISTERED_RULE: PreregisteredRule = PreregisteredRule {
    min_overall_mrr_gain: 0.05,
    min_overall_hit_at_1_gain_pp: 5.0,
    max_per_intent_mrr_regression: 0.0,
    max_per_intent_hit_at_3_regression_pp: 0.0,
    max_per_intent_hit_at_5_regression_pp: 0.0,
    min_classifier_accuracy_pct: 80.0,
    min_neutral_passthrough_pct: 90.0,
};

/// Frozen numeric thresholds for deciding adoption on the held-out evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreregisteredRule {
    pub min_overall_mrr_gain: f64,
    pub min_overall_hit_at_1_gain_pp: f64,
    pub max_per_intent_mrr_regression: f64,
    pub max_per_intent_hit_at_3_regression_pp: f64,
    pub max_per_intent_hit_at_5_regression_pp: f64,
    pub min_classifier_accuracy_pct: f64,
    pub min_neutral_passthrough_pct: f64,
}

impl PreregisteredRule {
    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "min_overall_mrr_gain": round4(self.min_overall_mrr_gain),
            "min_overall_hit_at_1_gain_pp": round2(self.min_overall_hit_at_1_gain_pp),
            "max_per_intent_mrr_regression": round4(self.max_per_intent_mrr_regression),
            "max_per_intent_hit_at_3_regression_pp": round2(self.max_per_intent_hit_at_3_regression_pp),
            "max_per_intent_hit_at_5_regression_pp": round2(self.max_per_intent_hit_at_5_regression_pp),
            "min_classifier_accuracy_pct": round2(self.min_classifier_accuracy_pct),
            "min_neutral_passthrough_pct": round2(self.min_neutral_passthrough_pct),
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

/// One held-out prompt paired against the unchanged recall engine.
#[derive(Debug, Clone, Copy)]
pub struct PromptSpec {
    pub id: &'static str,
    pub language: &'static str,
    pub query: &'static str,
    pub project: Option<&'static str>,
    pub expected_intent: QueryIntent,
    pub expected_memory_tag: &'static str,
    pub note: &'static str,
}

/// Fresh held-out corpus for #741 (distinct from `tests.rs` and `#746`'s `atlas` corpus).
pub const FROZEN_CORPUS: &[MemorySpec] = &[
    // Cluster 1: boreal queue (EN)
    MemorySpec {
        id_tag: "bq-decision",
        text: "boreal queue architecture decision: chose NATS JetStream instead of Kafka for lower memory footprint and simpler ops",
        kind: "fact",
        scope: "boreal",
        observed_at: "2026-11-10",
        session: "s-bq-dec",
        tags: &["queue", "nats", "decision", "adr"],
    },
    MemorySpec {
        id_tag: "bq-fix",
        text: "Fixed boreal queue consumer timeout error by raising ack_wait from 10s to 45s and adding jittered backoff",
        kind: "fix",
        scope: "boreal",
        observed_at: "2026-11-18",
        session: "s-bq-fix",
        tags: &["queue", "nats", "fix", "timeout"],
    },
    MemorySpec {
        id_tag: "bq-pref",
        text: "boreal queue naming convention: always use dot-separated lowercase NATS subjects and never embed tenant secrets",
        kind: "preference",
        scope: "boreal",
        observed_at: "2026-11-14",
        session: "s-bq-pref",
        tags: &["queue", "nats", "convention", "rule"],
    },
    MemorySpec {
        id_tag: "bq-hist",
        text: "boreal queue handoff: earlier session migrated NATS consumer groups from pull v1 to durable streams v2",
        kind: "session",
        scope: "boreal",
        observed_at: "2026-11-22",
        session: "s-bq-hist",
        tags: &["queue", "nats", "session", "migration"],
    },
    // Cluster 2: boreal tls proxy (EN + FR)
    MemorySpec {
        id_tag: "bt-decision",
        text: "boreal tls proxy decision: selected rustls over OpenSSL to avoid native cross-compilation issues on Windows",
        kind: "fact",
        scope: "boreal",
        observed_at: "2026-11-08",
        session: "s-bt-dec",
        tags: &["tls", "proxy", "decision", "architecture"],
    },
    MemorySpec {
        id_tag: "bt-fix",
        text: "Fixed boreal tls proxy handshake panic after certificate reload by swapping the Arc config atomically",
        kind: "fix",
        scope: "boreal",
        observed_at: "2026-11-20",
        session: "s-bt-fix",
        tags: &["tls", "proxy", "bug", "crash"],
    },
    MemorySpec {
        id_tag: "bt-pref",
        text: "boreal tls proxy policy: always enforce TLS 1.3 minimum and reject weak ciphers by default",
        kind: "preference",
        scope: "boreal",
        observed_at: "2026-11-11",
        session: "s-bt-pref",
        tags: &["tls", "proxy", "policy", "standard"],
    },
    MemorySpec {
        id_tag: "bt-hist",
        text: "boreal tls proxy history: previous session upgraded root CA bundle and rotated staging certificates",
        kind: "session",
        scope: "boreal",
        observed_at: "2026-11-24",
        session: "s-bt-hist",
        tags: &["tls", "proxy", "history", "handoff"],
    },
    // Cluster 3: boreal compactor (FR)
    MemorySpec {
        id_tag: "bc-decision",
        text: "boreal compactor choix technique: retenu zstd niveau 3 au lieu de gzip pour equilibrer debit et ratio",
        kind: "fact",
        scope: "boreal",
        observed_at: "2026-11-05",
        session: "s-bc-dec",
        tags: &["compactor", "zstd", "choix", "adr"],
    },
    MemorySpec {
        id_tag: "bc-fix",
        text: "Corrige erreur boreal compactor OOM plantage lors de la fusion des grands segments parquet en limitant le tampon",
        kind: "fix",
        scope: "boreal",
        observed_at: "2026-11-19",
        session: "s-bc-fix",
        tags: &["compactor", "parquet", "erreur", "correctif"],
    },
    MemorySpec {
        id_tag: "bc-pref",
        text: "boreal compactor regle equipe: toujours verifier le checksum parquet avant suppression et ne jamais ecraser un snapshot",
        kind: "preference",
        scope: "boreal",
        observed_at: "2026-11-12",
        session: "s-bc-pref",
        tags: &["compactor", "parquet", "regle", "norme"],
    },
    MemorySpec {
        id_tag: "bc-hist",
        text: "boreal compactor historique: session precedente a deploye le nouveau planificateur incremental sur le cluster",
        kind: "session",
        scope: "boreal",
        observed_at: "2026-11-26",
        session: "s-bc-hist",
        tags: &["compactor", "historique", "session", "deploiement"],
    },
    // Cluster 4: cobalt webhook (EN)
    MemorySpec {
        id_tag: "cw-decision",
        text: "cobalt webhook rationale: chose HMAC-SHA256 signed payloads instead of mTLS so partner gateways integrate faster",
        kind: "fact",
        scope: "cobalt",
        observed_at: "2026-11-04",
        session: "s-cw-dec",
        tags: &["webhook", "hmac", "decision", "rationale"],
    },
    MemorySpec {
        id_tag: "cw-fix",
        text: "Fixed cobalt webhook ECONNREFUSED retry storm bug by capping exponential backoff at 60 seconds",
        kind: "fix",
        scope: "cobalt",
        observed_at: "2026-11-17",
        session: "s-cw-fix",
        tags: &["webhook", "retry", "fix", "error"],
    },
    MemorySpec {
        id_tag: "cw-pref",
        text: "cobalt webhook guideline: always return HTTP 202 within 500ms and never run synchronous billing queries in the handler",
        kind: "preference",
        scope: "cobalt",
        observed_at: "2026-11-13",
        session: "s-cw-pref",
        tags: &["webhook", "billing", "guideline", "preference"],
    },
    MemorySpec {
        id_tag: "cw-hist",
        text: "cobalt webhook timeline: earlier session moved dead-letter events from Redis lists to a dedicated Postgres table",
        kind: "session",
        scope: "cobalt",
        observed_at: "2026-11-25",
        session: "s-cw-hist",
        tags: &["webhook", "deadletter", "timeline", "changelog"],
    },
    // Cluster 5: cobalt cache (FR)
    MemorySpec {
        id_tag: "cc-decision",
        text: "cobalt cache compromis: choisi Valkey au lieu de Memcached pour garder la persistance AOF et les snapshots",
        kind: "fact",
        scope: "cobalt",
        observed_at: "2026-11-06",
        session: "s-cc-dec",
        tags: &["cache", "valkey", "choix", "architecture"],
    },
    MemorySpec {
        id_tag: "cc-fix",
        text: "Corrige panne cobalt cache expiration rapide sous charge cause racine etait un TTL mal converti en millisecondes",
        kind: "fix",
        scope: "cobalt",
        observed_at: "2026-11-21",
        session: "s-cc-fix",
        tags: &["cache", "valkey", "panne", "erreur"],
    },
    MemorySpec {
        id_tag: "cc-pref",
        text: "cobalt cache convention: toujours prefixer les cles par version de schema et eviter les blobs superieurs a 128 Ko",
        kind: "preference",
        scope: "cobalt",
        observed_at: "2026-11-15",
        session: "s-cc-pref",
        tags: &["cache", "valkey", "convention", "regle"],
    },
    MemorySpec {
        id_tag: "cc-hist",
        text: "cobalt cache chronologie: session anterieure a migre les shards vers la nouvelle topologie multi-zone",
        kind: "session",
        scope: "cobalt",
        observed_at: "2026-11-27",
        session: "s-cc-hist",
        tags: &["cache", "valkey", "chronologie", "migration"],
    },
    // Cluster 6: quartz rust cli (EN)
    MemorySpec {
        id_tag: "gr-decision",
        text: "quartz cli decision: chose clap derive API over manual arg parsing for maintainability and shell completions",
        kind: "fact",
        scope: "quartz",
        observed_at: "2026-11-02",
        session: "s-gr-dec",
        tags: &["cli", "rust", "decision", "tradeoff"],
    },
    MemorySpec {
        id_tag: "gr-fix",
        text: "Fixed quartz cli UTF-8 broken pipe crash on Windows terminals by writing sanitized lossy stdout frames",
        kind: "fix",
        scope: "quartz",
        observed_at: "2026-11-16",
        session: "s-gr-fix",
        tags: &["cli", "rust", "crash", "workaround"],
    },
    MemorySpec {
        id_tag: "gr-pref",
        text: "quartz cli style rule: always emit machine-readable JSON on stdout and human diagnostics on stderr",
        kind: "preference",
        scope: "quartz",
        observed_at: "2026-11-09",
        session: "s-gr-pref",
        tags: &["cli", "rust", "style", "convention"],
    },
    MemorySpec {
        id_tag: "gr-hist",
        text: "quartz cli changelog: previous session switched default exit status codes from 2 to 64 on invalid flags",
        kind: "session",
        scope: "quartz",
        observed_at: "2026-11-23",
        session: "s-gr-hist",
        tags: &["cli", "rust", "changelog", "session"],
    },
    // Plain neutral reference facts
    MemorySpec {
        id_tag: "ref-boreal-ports",
        text: "boreal admin metrics endpoint listens on TCP port 9108 inside the internal VPC subnet",
        kind: "fact",
        scope: "boreal",
        observed_at: "2026-11-03",
        session: "s-ref-1",
        tags: &["metrics", "port"],
    },
    MemorySpec {
        id_tag: "ref-cobalt-region",
        text: "cobalt primary database cluster runs in eu-west-3 with a synchronous standby replica",
        kind: "fact",
        scope: "cobalt",
        observed_at: "2026-11-03",
        session: "s-ref-2",
        tags: &["region", "postgres"],
    },
];

/// Fresh held-out paired prompts (8 per bucket = 40 total, EN + FR).
pub const FROZEN_HELD_OUT_PROMPTS: &[PromptSpec] = &[
    // --- Decision (8: 5 EN + 3 FR) ---
    PromptSpec {
        id: "dec-01",
        language: "en",
        query: "why did we choose NATS for the boreal queue?",
        project: Some("boreal"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "bq-decision",
        note: "en_why_chose",
    },
    PromptSpec {
        id: "dec-02",
        language: "en",
        query: "boreal tls proxy architecture decision rustls",
        project: Some("boreal"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "bt-decision",
        note: "en_arch_decision",
    },
    PromptSpec {
        id: "dec-03",
        language: "en",
        query: "cobalt webhook rationale HMAC instead of mTLS",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "cw-decision",
        note: "en_rationale_instead_of",
    },
    PromptSpec {
        id: "dec-04",
        language: "en",
        query: "quartz cli clap tradeoff ADR",
        project: Some("quartz"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "gr-decision",
        note: "en_tradeoff_adr",
    },
    PromptSpec {
        id: "dec-05",
        language: "en",
        query: "why was boreal queue built on JetStream?",
        project: Some("boreal"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "bq-decision",
        note: "en_why_was",
    },
    PromptSpec {
        id: "dec-06",
        language: "fr",
        query: "pourquoi a-t-on choisi zstd pour boreal compactor?",
        project: Some("boreal"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "bc-decision",
        note: "fr_pourquoi_choisi",
    },
    PromptSpec {
        id: "dec-07",
        language: "fr",
        query: "cobalt cache compromis Valkey au lieu de Memcached",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "cc-decision",
        note: "fr_compromis_au_lieu_de",
    },
    PromptSpec {
        id: "dec-08",
        language: "fr",
        query: "choix technique boreal compactor zstd",
        project: Some("boreal"),
        expected_intent: QueryIntent::Decision,
        expected_memory_tag: "bc-decision",
        note: "fr_choix_technique",
    },
    // --- ErrorFix (8: 5 EN + 3 FR) ---
    PromptSpec {
        id: "err-01",
        language: "en",
        query: "how did we fix the boreal queue timeout error?",
        project: Some("boreal"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "bq-fix",
        note: "en_how_did_we_fix",
    },
    PromptSpec {
        id: "err-02",
        language: "en",
        query: "boreal tls proxy handshake panic crash",
        project: Some("boreal"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "bt-fix",
        note: "en_panic_crash",
    },
    PromptSpec {
        id: "err-03",
        language: "en",
        query: "cobalt webhook ECONNREFUSED bug",
        project: Some("cobalt"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "cw-fix",
        note: "en_error_code_signal",
    },
    PromptSpec {
        id: "err-04",
        language: "en",
        query: "quartz cli broken pipe crash workaround",
        project: Some("quartz"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "gr-fix",
        note: "en_crash_workaround",
    },
    PromptSpec {
        id: "err-05",
        language: "en",
        query: "boreal queue consumer timeout failure",
        project: Some("boreal"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "bq-fix",
        note: "en_timeout_failure",
    },
    PromptSpec {
        id: "err-06",
        language: "fr",
        query: "comment corriger erreur OOM plantage boreal compactor",
        project: Some("boreal"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "bc-fix",
        note: "fr_comment_corriger",
    },
    PromptSpec {
        id: "err-07",
        language: "fr",
        query: "cobalt cache panne expiration cause racine",
        project: Some("cobalt"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "cc-fix",
        note: "fr_panne_cause_racine",
    },
    PromptSpec {
        id: "err-08",
        language: "fr",
        query: "correctif boreal compactor parquet",
        project: Some("boreal"),
        expected_intent: QueryIntent::ErrorFix,
        expected_memory_tag: "bc-fix",
        note: "fr_correctif",
    },
    // --- Preference (8: 5 EN + 3 FR) ---
    PromptSpec {
        id: "pref-01",
        language: "en",
        query: "boreal queue naming convention NATS subjects",
        project: Some("boreal"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "bq-pref",
        note: "en_naming_convention",
    },
    PromptSpec {
        id: "pref-02",
        language: "en",
        query: "boreal tls proxy policy TLS 1.3",
        project: Some("boreal"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "bt-pref",
        note: "en_policy",
    },
    PromptSpec {
        id: "pref-03",
        language: "en",
        query: "cobalt webhook guideline always return 202",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "cw-pref",
        note: "en_guideline_always",
    },
    PromptSpec {
        id: "pref-04",
        language: "en",
        query: "quartz cli style rule JSON stdout",
        project: Some("quartz"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "gr-pref",
        note: "en_style_rule",
    },
    PromptSpec {
        id: "pref-05",
        language: "en",
        query: "what should we never use in boreal queue subjects?",
        project: Some("boreal"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "bq-pref",
        note: "en_never_use",
    },
    PromptSpec {
        id: "pref-06",
        language: "fr",
        query: "boreal compactor regle equipe checksum parquet",
        project: Some("boreal"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "bc-pref",
        note: "fr_regle_equipe",
    },
    PromptSpec {
        id: "pref-07",
        language: "fr",
        query: "cobalt cache convention toujours prefixer cles",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "cc-pref",
        note: "fr_convention_toujours",
    },
    PromptSpec {
        id: "pref-08",
        language: "fr",
        query: "bonne pratique cobalt cache blobs",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Preference,
        expected_memory_tag: "cc-pref",
        note: "fr_bonne_pratique",
    },
    // --- History (8: 5 EN + 3 FR) ---
    PromptSpec {
        id: "hist-01",
        language: "en",
        query: "boreal queue previous session NATS migration",
        project: Some("boreal"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "bq-hist",
        note: "en_previous_session",
    },
    PromptSpec {
        id: "hist-02",
        language: "en",
        query: "boreal tls proxy history root CA rotated",
        project: Some("boreal"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "bt-hist",
        note: "en_history",
    },
    PromptSpec {
        id: "hist-03",
        language: "en",
        query: "cobalt webhook timeline dead-letter events",
        project: Some("cobalt"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "cw-hist",
        note: "en_timeline",
    },
    PromptSpec {
        id: "hist-04",
        language: "en",
        query: "quartz cli changelog exit status codes",
        project: Some("quartz"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "gr-hist",
        note: "en_changelog",
    },
    PromptSpec {
        id: "hist-05",
        language: "en",
        query: "what changed in the earlier session for boreal queue?",
        project: Some("boreal"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "bq-hist",
        note: "en_what_changed_earlier",
    },
    PromptSpec {
        id: "hist-06",
        language: "fr",
        query: "boreal compactor historique session precedente planificateur",
        project: Some("boreal"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "bc-hist",
        note: "fr_historique_session",
    },
    PromptSpec {
        id: "hist-07",
        language: "fr",
        query: "cobalt cache chronologie session anterieure shards",
        project: Some("cobalt"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "cc-hist",
        note: "fr_chronologie",
    },
    PromptSpec {
        id: "hist-08",
        language: "fr",
        query: "quand a-t-on migre les shards cobalt cache?",
        project: Some("cobalt"),
        expected_intent: QueryIntent::History,
        expected_memory_tag: "cc-hist",
        note: "fr_quand_a_t_on",
    },
    // --- Neutral / ambiguous / mixed (8: EN + FR) ---
    PromptSpec {
        id: "neu-01",
        language: "en",
        query: "boreal admin metrics port",
        project: Some("boreal"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "ref-boreal-ports",
        note: "plain_factual_lookup",
    },
    PromptSpec {
        id: "neu-02",
        language: "en",
        query: "cobalt database region eu-west-3",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "ref-cobalt-region",
        note: "plain_factual_lookup",
    },
    PromptSpec {
        id: "neu-03",
        language: "en",
        query: "why did the boreal queue timeout crash?",
        project: Some("boreal"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "bq-fix",
        note: "mixed_decision_and_error",
    },
    PromptSpec {
        id: "neu-04",
        language: "fr",
        query: "pourquoi erreur panne cobalt cache?",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "cc-fix",
        note: "fr_mixed_decision_and_error",
    },
    PromptSpec {
        id: "neu-05",
        language: "en",
        query: "previous rule for boreal tls proxy",
        project: Some("boreal"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "bt-pref",
        note: "mixed_history_and_preference",
    },
    PromptSpec {
        id: "neu-06",
        language: "en",
        query: "decision and bug in cobalt webhook",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "cw-decision",
        note: "mixed_decision_and_error_equal",
    },
    PromptSpec {
        id: "neu-07",
        language: "fr",
        query: "historique et convention cobalt cache",
        project: Some("cobalt"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "cc-pref",
        note: "fr_mixed_history_and_preference",
    },
    PromptSpec {
        id: "neu-08",
        language: "en",
        query: "boreal tls proxy rustls",
        project: Some("boreal"),
        expected_intent: QueryIntent::Neutral,
        expected_memory_tag: "bt-decision",
        note: "plain_topic_lookup",
    },
];

/// Aggregate ranking metrics for one intent bucket or the entire suite.
#[derive(Debug, Clone, PartialEq)]
pub struct BucketMetrics {
    pub bucket: &'static str,
    pub total: usize,
    pub classified_correct: usize,
    pub classifier_accuracy_pct: f64,
    pub baseline_mrr: f64,
    pub intent_mrr: f64,
    pub mrr_delta: f64,
    pub baseline_hit_at_1_pct: f64,
    pub intent_hit_at_1_pct: f64,
    pub hit_at_1_delta_pp: f64,
    pub baseline_hit_at_3_pct: f64,
    pub intent_hit_at_3_pct: f64,
    pub hit_at_3_delta_pp: f64,
    pub baseline_hit_at_5_pct: f64,
    pub intent_hit_at_5_pct: f64,
    pub hit_at_5_delta_pp: f64,
    pub reranked_count: usize,
    pub passthrough_count: usize,
}

impl BucketMetrics {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "bucket": self.bucket,
            "total": self.total,
            "classified_correct": self.classified_correct,
            "classifier_accuracy_pct": round2(self.classifier_accuracy_pct),
            "baseline_mrr": round4(self.baseline_mrr),
            "intent_mrr": round4(self.intent_mrr),
            "mrr_delta": round4(self.mrr_delta),
            "baseline_hit_at_1_pct": round2(self.baseline_hit_at_1_pct),
            "intent_hit_at_1_pct": round2(self.intent_hit_at_1_pct),
            "hit_at_1_delta_pp": round2(self.hit_at_1_delta_pp),
            "baseline_hit_at_3_pct": round2(self.baseline_hit_at_3_pct),
            "intent_hit_at_3_pct": round2(self.intent_hit_at_3_pct),
            "hit_at_3_delta_pp": round2(self.hit_at_3_delta_pp),
            "baseline_hit_at_5_pct": round2(self.baseline_hit_at_5_pct),
            "intent_hit_at_5_pct": round2(self.intent_hit_at_5_pct),
            "hit_at_5_delta_pp": round2(self.hit_at_5_delta_pp),
            "reranked_count": self.reranked_count,
            "passthrough_count": self.passthrough_count,
        })
    }
}

/// Per-prompt deterministic evaluation trace.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptTrace {
    pub id: &'static str,
    pub language: &'static str,
    pub expected_intent: QueryIntent,
    pub predicted_intent: QueryIntent,
    pub ambiguous: bool,
    pub confidence: f64,
    pub reranked: bool,
    pub baseline_rank: Option<usize>,
    pub intent_rank: Option<usize>,
    pub baseline_order_preserved: bool,
    pub matched_features: Vec<&'static str>,
}

impl PromptTrace {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "language": self.language,
            "expected_intent": self.expected_intent.as_str(),
            "predicted_intent": self.predicted_intent.as_str(),
            "ambiguous": self.ambiguous,
            "confidence": round4(self.confidence),
            "reranked": self.reranked,
            "baseline_rank": self.baseline_rank,
            "intent_rank": self.intent_rank,
            "baseline_order_preserved": self.baseline_order_preserved,
            "matched_features": self.matched_features,
        })
    }
}

/// Honest pass/fail verdict against the frozen pre-registered adoption rule.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleVerdict {
    pub overall_mrr_gain: f64,
    pub overall_mrr_gain_met: bool,
    pub overall_hit_at_1_gain_pp: f64,
    pub overall_hit_at_1_gain_met: bool,
    pub worst_per_intent_mrr_delta: f64,
    pub per_intent_mrr_non_regression: bool,
    pub worst_per_intent_hit_at_3_delta_pp: f64,
    pub per_intent_hit_at_3_non_regression: bool,
    pub worst_per_intent_hit_at_5_delta_pp: f64,
    pub per_intent_hit_at_5_non_regression: bool,
    pub classifier_accuracy_pct: f64,
    pub classifier_accuracy_met: bool,
    pub neutral_passthrough_pct: f64,
    pub neutral_passthrough_met: bool,
    pub meets_preregistered_rule: bool,
}

impl RuleVerdict {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "overall_mrr_gain": round4(self.overall_mrr_gain),
            "overall_mrr_gain_met": self.overall_mrr_gain_met,
            "overall_hit_at_1_gain_pp": round2(self.overall_hit_at_1_gain_pp),
            "overall_hit_at_1_gain_met": self.overall_hit_at_1_gain_met,
            "worst_per_intent_mrr_delta": round4(self.worst_per_intent_mrr_delta),
            "per_intent_mrr_non_regression": self.per_intent_mrr_non_regression,
            "worst_per_intent_hit_at_3_delta_pp": round2(self.worst_per_intent_hit_at_3_delta_pp),
            "per_intent_hit_at_3_non_regression": self.per_intent_hit_at_3_non_regression,
            "worst_per_intent_hit_at_5_delta_pp": round2(self.worst_per_intent_hit_at_5_delta_pp),
            "per_intent_hit_at_5_non_regression": self.per_intent_hit_at_5_non_regression,
            "classifier_accuracy_pct": round2(self.classifier_accuracy_pct),
            "classifier_accuracy_met": self.classifier_accuracy_met,
            "neutral_passthrough_pct": round2(self.neutral_passthrough_pct),
            "neutral_passthrough_met": self.neutral_passthrough_met,
            "meets_preregistered_rule": self.meets_preregistered_rule,
        })
    }
}

/// Complete report for the fresh held-out paired evaluation (#741).
#[derive(Debug, Clone)]
pub struct EvalReport {
    pub issue: u32,
    pub eval_limit: usize,
    pub config: IntentRankingConfig,
    pub preregistered_rule: PreregisteredRule,
    pub overall: BucketMetrics,
    pub per_intent: Vec<BucketMetrics>,
    pub verdict: RuleVerdict,
    pub prompt_traces: Vec<PromptTrace>,
    pub baseline_total_us: u64,
    pub baseline_mean_us: f64,
    pub baseline_p95_us: u64,
    pub intent_total_us: u64,
    pub intent_mean_us: f64,
    pub intent_p95_us: u64,
}

impl EvalReport {
    /// Deterministic JSON view with wall-clock timing stripped for drift checks.
    #[must_use]
    pub fn to_deterministic_json(&self) -> Value {
        let per_intent: Vec<Value> = self.per_intent.iter().map(BucketMetrics::to_json).collect();
        let traces: Vec<Value> = self
            .prompt_traces
            .iter()
            .map(PromptTrace::to_json)
            .collect();
        json!({
            "issue": self.issue,
            "experiment": "memory-deterministic-query-intent-ranking",
            "default_paths_changed": false,
            "engine_mode": "lexical_no_models_unchanged_recall",
            "corpus_size": FROZEN_CORPUS.len(),
            "prompt_count": FROZEN_HELD_OUT_PROMPTS.len(),
            "eval_limit": self.eval_limit,
            "config": self.config.to_json(),
            "preregistered_rule": self.preregistered_rule.to_json(),
            "overall": self.overall.to_json(),
            "per_intent": per_intent,
            "verdict": self.verdict.to_json(),
            "prompt_traces": traces,
        })
    }

    /// Full JSON report including wall-clock microsecond timing measurements.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut out = self.to_deterministic_json();
        let overhead_pct = if self.baseline_mean_us > 0.0 {
            ((self.intent_mean_us - self.baseline_mean_us) / self.baseline_mean_us) * 100.0
        } else {
            0.0
        };
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "timing".to_string(),
                json!({
                    "baseline_total_us": self.baseline_total_us,
                    "baseline_mean_us": round2(self.baseline_mean_us),
                    "baseline_p95_us": self.baseline_p95_us,
                    "intent_total_us": self.intent_total_us,
                    "intent_mean_us": round2(self.intent_mean_us),
                    "intent_p95_us": self.intent_p95_us,
                    "mean_overhead_pct": round2(overhead_pct),
                    "note": "wall-clock microseconds; ignored by deterministic drift-check unit test",
                }),
            );
        }
        out
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        (num as f64 / den as f64) * 100.0
    }
}

fn reciprocal_rank(rank: Option<usize>) -> f64 {
    rank.map_or(0.0, |r| 1.0 / (r as f64 + 1.0))
}

fn p95_us(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() - 1) as f64 * 0.95).ceil() as usize;
    samples[idx.min(samples.len() - 1)]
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
    let out = crate::remember(conn, &Value::Array(batch), &[], "eval-741")?;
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

fn find_rank(memories: &[Value], target_id: Option<i64>) -> Option<usize> {
    let want = target_id?;
    memories.iter().position(|m| m["id"].as_i64() == Some(want))
}

fn compute_bucket_metrics(bucket: &'static str, traces: &[&PromptTrace]) -> BucketMetrics {
    let total = traces.len();
    let classified_correct = traces
        .iter()
        .filter(|t| t.predicted_intent == t.expected_intent)
        .count();
    let baseline_mrr = if total == 0 {
        0.0
    } else {
        traces
            .iter()
            .map(|t| reciprocal_rank(t.baseline_rank))
            .sum::<f64>()
            / total as f64
    };
    let intent_mrr = if total == 0 {
        0.0
    } else {
        traces
            .iter()
            .map(|t| reciprocal_rank(t.intent_rank))
            .sum::<f64>()
            / total as f64
    };
    let b_h1 = traces.iter().filter(|t| t.baseline_rank == Some(0)).count();
    let i_h1 = traces.iter().filter(|t| t.intent_rank == Some(0)).count();
    let b_h3 = traces
        .iter()
        .filter(|t| t.baseline_rank.is_some_and(|r| r < 3))
        .count();
    let i_h3 = traces
        .iter()
        .filter(|t| t.intent_rank.is_some_and(|r| r < 3))
        .count();
    let b_h5 = traces
        .iter()
        .filter(|t| t.baseline_rank.is_some_and(|r| r < 5))
        .count();
    let i_h5 = traces
        .iter()
        .filter(|t| t.intent_rank.is_some_and(|r| r < 5))
        .count();
    let reranked_count = traces.iter().filter(|t| t.reranked).count();
    let passthrough_count = total.saturating_sub(reranked_count);

    let baseline_hit_at_1_pct = pct(b_h1, total);
    let intent_hit_at_1_pct = pct(i_h1, total);
    let baseline_hit_at_3_pct = pct(b_h3, total);
    let intent_hit_at_3_pct = pct(i_h3, total);
    let baseline_hit_at_5_pct = pct(b_h5, total);
    let intent_hit_at_5_pct = pct(i_h5, total);

    BucketMetrics {
        bucket,
        total,
        classified_correct,
        classifier_accuracy_pct: pct(classified_correct, total),
        baseline_mrr,
        intent_mrr,
        mrr_delta: intent_mrr - baseline_mrr,
        baseline_hit_at_1_pct,
        intent_hit_at_1_pct,
        hit_at_1_delta_pp: intent_hit_at_1_pct - baseline_hit_at_1_pct,
        baseline_hit_at_3_pct,
        intent_hit_at_3_pct,
        hit_at_3_delta_pp: intent_hit_at_3_pct - baseline_hit_at_3_pct,
        baseline_hit_at_5_pct,
        intent_hit_at_5_pct,
        hit_at_5_delta_pp: intent_hit_at_5_pct - baseline_hit_at_5_pct,
        reranked_count,
        passthrough_count,
    }
}

/// Evaluate aggregate and per-intent metrics against a frozen [`PreregisteredRule`].
#[must_use]
pub fn check_preregistered_rule(
    overall: &BucketMetrics,
    per_intent: &[BucketMetrics],
    rule: PreregisteredRule,
) -> RuleVerdict {
    let worst_mrr_delta = per_intent
        .iter()
        .map(|b| b.mrr_delta)
        .fold(f64::INFINITY, f64::min);
    let worst_mrr_delta = if worst_mrr_delta.is_finite() {
        worst_mrr_delta
    } else {
        0.0
    };
    let worst_h3_delta = per_intent
        .iter()
        .map(|b| b.hit_at_3_delta_pp)
        .fold(f64::INFINITY, f64::min);
    let worst_h3_delta = if worst_h3_delta.is_finite() {
        worst_h3_delta
    } else {
        0.0
    };
    let worst_h5_delta = per_intent
        .iter()
        .map(|b| b.hit_at_5_delta_pp)
        .fold(f64::INFINITY, f64::min);
    let worst_h5_delta = if worst_h5_delta.is_finite() {
        worst_h5_delta
    } else {
        0.0
    };

    let neutral_passthrough_pct = per_intent
        .iter()
        .find(|b| b.bucket == "neutral")
        .map_or(0.0, |b| pct(b.passthrough_count, b.total));

    let overall_mrr_gain_met = overall.mrr_delta + 1e-9 >= rule.min_overall_mrr_gain;
    let overall_hit_at_1_gain_met =
        overall.hit_at_1_delta_pp + 1e-9 >= rule.min_overall_hit_at_1_gain_pp;
    let per_intent_mrr_non_regression =
        worst_mrr_delta + 1e-9 >= -rule.max_per_intent_mrr_regression;
    let per_intent_hit_at_3_non_regression =
        worst_h3_delta + 1e-9 >= -rule.max_per_intent_hit_at_3_regression_pp;
    let per_intent_hit_at_5_non_regression =
        worst_h5_delta + 1e-9 >= -rule.max_per_intent_hit_at_5_regression_pp;
    let classifier_accuracy_met =
        overall.classifier_accuracy_pct + 1e-9 >= rule.min_classifier_accuracy_pct;
    let neutral_passthrough_met =
        neutral_passthrough_pct + 1e-9 >= rule.min_neutral_passthrough_pct;

    let meets_preregistered_rule = overall_mrr_gain_met
        && overall_hit_at_1_gain_met
        && per_intent_mrr_non_regression
        && per_intent_hit_at_3_non_regression
        && per_intent_hit_at_5_non_regression
        && classifier_accuracy_met
        && neutral_passthrough_met;

    RuleVerdict {
        overall_mrr_gain: overall.mrr_delta,
        overall_mrr_gain_met,
        overall_hit_at_1_gain_pp: overall.hit_at_1_delta_pp,
        overall_hit_at_1_gain_met,
        worst_per_intent_mrr_delta: worst_mrr_delta,
        per_intent_mrr_non_regression,
        worst_per_intent_hit_at_3_delta_pp: worst_h3_delta,
        per_intent_hit_at_3_non_regression,
        worst_per_intent_hit_at_5_delta_pp: worst_h5_delta,
        per_intent_hit_at_5_non_regression,
        classifier_accuracy_pct: overall.classifier_accuracy_pct,
        classifier_accuracy_met,
        neutral_passthrough_pct,
        neutral_passthrough_met,
        meets_preregistered_rule,
    }
}

/// Run the fresh held-out paired evaluation against the real unchanged `crates/memory` recall engine.
pub fn run_eval(db_path: &Path, cfg: &IntentRankingConfig) -> Result<EvalReport> {
    cfg.validate()?;
    let mut conn = footnote_search::store::open(db_path, true)?;
    let id_map = seed_corpus(&mut conn, FROZEN_CORPUS)?;

    // Warm one throwaway query so cold SQLite page loads do not skew timing asymmetry.
    let _ = crate::recall(
        &conn,
        "boreal queue NATS",
        Some("boreal"),
        DEFAULT_EVAL_LIMIT,
        &[],
        &[],
    )?;

    let mut base_latencies = Vec::with_capacity(FROZEN_HELD_OUT_PROMPTS.len());
    let mut base_results = Vec::with_capacity(FROZEN_HELD_OUT_PROMPTS.len());
    for prompt in FROZEN_HELD_OUT_PROMPTS {
        let start = Instant::now();
        let res = recall_with_intent(
            &conn,
            prompt.query,
            prompt.project,
            DEFAULT_EVAL_LIMIT,
            &[],
            &[],
            IntentRankingMode::BaselineUnchanged,
            cfg,
        )?;
        base_latencies.push(u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX));
        base_results.push(res);
    }

    let mut intent_latencies = Vec::with_capacity(FROZEN_HELD_OUT_PROMPTS.len());
    let mut intent_results = Vec::with_capacity(FROZEN_HELD_OUT_PROMPTS.len());
    for prompt in FROZEN_HELD_OUT_PROMPTS {
        let start = Instant::now();
        let res = recall_with_intent(
            &conn,
            prompt.query,
            prompt.project,
            DEFAULT_EVAL_LIMIT,
            &[],
            &[],
            IntentRankingMode::DeterministicIntent,
            cfg,
        )?;
        intent_latencies.push(u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX));
        intent_results.push(res);
    }

    let mut prompt_traces = Vec::with_capacity(FROZEN_HELD_OUT_PROMPTS.len());
    for ((prompt, base), intent_res) in FROZEN_HELD_OUT_PROMPTS
        .iter()
        .zip(base_results.iter())
        .zip(intent_results.iter())
    {
        let target_id = lookup_id(&id_map, prompt.expected_memory_tag);
        let base_ids: Vec<Option<i64>> = base.memories.iter().map(|m| m["id"].as_i64()).collect();
        let intent_ids: Vec<Option<i64>> = intent_res
            .memories
            .iter()
            .map(|m| m["id"].as_i64())
            .collect();
        prompt_traces.push(PromptTrace {
            id: prompt.id,
            language: prompt.language,
            expected_intent: prompt.expected_intent,
            predicted_intent: intent_res.classification.intent,
            ambiguous: intent_res.classification.ambiguous,
            confidence: intent_res.classification.confidence,
            reranked: intent_res.reranked,
            baseline_rank: find_rank(&base.memories, target_id),
            intent_rank: find_rank(&intent_res.memories, target_id),
            baseline_order_preserved: base_ids == intent_ids,
            matched_features: intent_res
                .classification
                .matched_features
                .iter()
                .map(|mf| mf.feature)
                .collect(),
        });
    }

    let all_refs: Vec<&PromptTrace> = prompt_traces.iter().collect();
    let overall = compute_bucket_metrics("overall", &all_refs);
    let per_intent: Vec<BucketMetrics> = [
        QueryIntent::Decision,
        QueryIntent::ErrorFix,
        QueryIntent::Preference,
        QueryIntent::History,
        QueryIntent::Neutral,
    ]
    .into_iter()
    .map(|bucket| {
        let subset: Vec<&PromptTrace> = prompt_traces
            .iter()
            .filter(|t| t.expected_intent == bucket)
            .collect();
        compute_bucket_metrics(bucket.as_str(), &subset)
    })
    .collect();

    let verdict = check_preregistered_rule(&overall, &per_intent, PREREGISTERED_RULE);
    let baseline_total_us: u64 = base_latencies.iter().sum();
    let intent_total_us: u64 = intent_latencies.iter().sum();
    let baseline_mean_us = if base_latencies.is_empty() {
        0.0
    } else {
        baseline_total_us as f64 / base_latencies.len() as f64
    };
    let intent_mean_us = if intent_latencies.is_empty() {
        0.0
    } else {
        intent_total_us as f64 / intent_latencies.len() as f64
    };
    let baseline_p95_us = p95_us(&mut base_latencies);
    let intent_p95_us = p95_us(&mut intent_latencies);

    Ok(EvalReport {
        issue: 741,
        eval_limit: DEFAULT_EVAL_LIMIT,
        config: *cfg,
        preregistered_rule: PREREGISTERED_RULE,
        overall,
        per_intent,
        verdict,
        prompt_traces,
        baseline_total_us,
        baseline_mean_us,
        baseline_p95_us,
        intent_total_us,
        intent_mean_us,
        intent_p95_us,
    })
}
