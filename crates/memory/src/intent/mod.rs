// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Opt-in deterministic query-intent recall ranking prototype (#741).
//!
//! Prototype module only: leaves shipped `recall`, `recall_with_config`, and
//! `recall_with_options` defaults completely untouched.
//!
//! Design boundaries:
//! - **Default unchanged:** [`IntentRankingMode::BaselineUnchanged`] is the default
//!   and provides a one-switch rollback straight to unmodified [`crate::recall`].
//! - **Zero generative rewriting:** Prompts are classified with inspectable EN/FR
//!   lexical and structural cues only — never rewritten by a model or template generator.
//! - **Zero network or model dependency:** Runs purely in-process over observable
//!   recall outputs (`kind`, `tags`, `text`, `observed_at`, `score`).
//! - **Zero memory mutation:** Never writes to SQLite, memory rows, tags, or metadata.

use aho_corasick::AhoCorasick;
use anyhow::{Result, bail};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::OnceLock;

#[cfg(test)]
pub mod eval;

#[cfg(test)]
mod tests;

/// Hard upper bound on candidate pool size fetched during opt-in intent reranking.
pub const MAX_CANDIDATE_POOL: usize = 25;

/// Opt-in recall ranking mode leaving shipped baseline recall completely unchanged by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IntentRankingMode {
    /// Pass-through unchanged [`crate::recall`] output with zero extra work or reordering.
    #[default]
    BaselineUnchanged,
    /// Classify query intent deterministically and rerank observable recall candidates.
    /// Ambiguous, mixed, or low-confidence prompts fall back to unchanged baseline order.
    DeterministicIntent,
}

impl IntentRankingMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaselineUnchanged => "baseline_unchanged",
            Self::DeterministicIntent => "deterministic_intent",
        }
    }
}

/// Deterministic query-intent bucket for recall ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum QueryIntent {
    Decision,
    ErrorFix,
    Preference,
    History,
    Neutral,
}

impl QueryIntent {
    pub const ACTIVE: [Self; 4] = [
        Self::Decision,
        Self::ErrorFix,
        Self::Preference,
        Self::History,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::ErrorFix => "error_fix",
            Self::Preference => "preference",
            Self::History => "history",
            Self::Neutral => "neutral",
        }
    }
}

/// Single matched cue contributing to an [`IntentClassification`] explanation.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchedFeature {
    pub intent: QueryIntent,
    pub feature: &'static str,
    pub weight: f64,
    pub evidence: String,
}

impl MatchedFeature {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "intent": self.intent.as_str(),
            "feature": self.feature,
            "weight": round4(self.weight),
            "evidence": self.evidence,
        })
    }
}

/// Explainable output of deterministic EN/FR query-intent classification.
#[derive(Debug, Clone, PartialEq)]
pub struct IntentClassification {
    pub intent: QueryIntent,
    pub confidence: f64,
    pub matched_features: Vec<MatchedFeature>,
    pub ambiguous: bool,
}

impl IntentClassification {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let features: Vec<Value> = self
            .matched_features
            .iter()
            .map(MatchedFeature::to_json)
            .collect();
        json!({
            "intent": self.intent.as_str(),
            "confidence": round4(self.confidence),
            "ambiguous": self.ambiguous,
            "matched_features": features,
        })
    }
}

/// Frozen, inspectable configuration for deterministic intent classification and reranking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IntentRankingConfig {
    /// Minimum confidence required before applying intent reranking.
    pub min_confidence: f64,
    /// Minimum relative score lead `(top1 - top2) / top1` to avoid `Neutral` ambiguous fallback.
    pub ambiguity_margin: f64,
    /// Multiplier applied to requested `limit` when fetching candidates to rerank.
    pub candidate_multiplier: usize,
    /// Affinity weight when a memory's `kind` matches the classified intent.
    pub kind_boost: f64,
    /// Affinity weight per matched intent tag (capped at 1.5x).
    pub tag_boost: f64,
    /// Affinity weight per matched intent cue in memory text (capped at 2.0x).
    pub text_cue_boost: f64,
    /// Affinity weight for relative `observed_at` recency within the candidate pool.
    pub recency_boost: f64,
    /// Decay factor applied per baseline rank step when numeric recall scores are absent.
    pub baseline_rank_decay: f64,
}

impl IntentRankingConfig {
    pub const DEFAULT: Self = Self {
        min_confidence: 0.35,
        ambiguity_margin: 0.30,
        candidate_multiplier: 2,
        kind_boost: 0.32,
        tag_boost: 0.22,
        text_cue_boost: 0.12,
        recency_boost: 0.10,
        baseline_rank_decay: 0.14,
    };

    pub fn validate(&self) -> Result<()> {
        if !(self.min_confidence.is_finite() && (0.0..=1.0).contains(&self.min_confidence)) {
            bail!(
                "invalid intent config: min_confidence must be in [0, 1], got {}",
                self.min_confidence
            );
        }
        if !(self.ambiguity_margin.is_finite() && (0.0..=1.0).contains(&self.ambiguity_margin)) {
            bail!(
                "invalid intent config: ambiguity_margin must be in [0, 1], got {}",
                self.ambiguity_margin
            );
        }
        if self.candidate_multiplier < 1 {
            bail!(
                "invalid intent config: candidate_multiplier must be >= 1, got {}",
                self.candidate_multiplier
            );
        }
        for (name, val) in [
            ("kind_boost", self.kind_boost),
            ("tag_boost", self.tag_boost),
            ("text_cue_boost", self.text_cue_boost),
            ("recency_boost", self.recency_boost),
            ("baseline_rank_decay", self.baseline_rank_decay),
        ] {
            if !(val.is_finite() && val >= 0.0) {
                bail!("invalid intent config: {name} must be finite and >= 0, got {val}");
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "min_confidence": round4(self.min_confidence),
            "ambiguity_margin": round4(self.ambiguity_margin),
            "candidate_multiplier": self.candidate_multiplier,
            "max_candidate_pool": MAX_CANDIDATE_POOL,
            "kind_boost": round4(self.kind_boost),
            "tag_boost": round4(self.tag_boost),
            "text_cue_boost": round4(self.text_cue_boost),
            "recency_boost": round4(self.recency_boost),
            "baseline_rank_decay": round4(self.baseline_rank_decay),
        })
    }
}

impl Default for IntentRankingConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Per-candidate deterministic ranking explanation returned alongside recall results.
#[derive(Debug, Clone, PartialEq)]
pub struct RankExplanation {
    pub id: i64,
    pub baseline_rank: usize,
    pub final_rank: usize,
    pub base_signal: f64,
    pub intent_affinity: f64,
    pub combined_score: f64,
    pub affinity_reasons: Vec<String>,
}

impl RankExplanation {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "baseline_rank": self.baseline_rank,
            "final_rank": self.final_rank,
            "base_signal": round4(self.base_signal),
            "intent_affinity": round4(self.intent_affinity),
            "combined_score": round4(self.combined_score),
            "affinity_reasons": self.affinity_reasons,
        })
    }
}

/// Result of opt-in intent-ranked recall wrapping unchanged [`crate::recall`] output.
#[derive(Debug, Clone)]
pub struct IntentRecallResult {
    pub mode: IntentRankingMode,
    pub classification: IntentClassification,
    pub reranked: bool,
    pub recall_mode: String,
    pub memories: Vec<Value>,
    pub raw_recall: Value,
    pub rank_explanations: Vec<RankExplanation>,
}

impl IntentRecallResult {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let explanations: Vec<Value> = self
            .rank_explanations
            .iter()
            .map(RankExplanation::to_json)
            .collect();
        json!({
            "mode": self.mode.as_str(),
            "classification": self.classification.to_json(),
            "reranked": self.reranked,
            "recall_mode": self.recall_mode,
            "memories": self.memories,
            "rank_explanations": explanations,
        })
    }
}

#[derive(Clone, Copy)]
struct Rule {
    intent: QueryIntent,
    feature: &'static str,
    pattern: &'static str,
    weight: f64,
    is_phrase: bool,
}

const PHRASE_RULES: &[Rule] = &[
    // Decision (EN)
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_why_did_we",
        pattern: "why did we",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_why_do_we",
        pattern: "why do we",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_why_was",
        pattern: "why was",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_why_choose",
        pattern: "why choose",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_why_chose",
        pattern: "why chose",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_reason_for",
        pattern: "reason for",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_instead_of",
        pattern: "instead of",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_trade_off",
        pattern: "trade off",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_arch_decision",
        pattern: "architecture decision",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_decided_to",
        pattern: "decided to",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_over",
        pattern: "chose over",
        weight: 1.5,
        is_phrase: true,
    },
    // Decision (FR)
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_pourquoi_a_t_on",
        pattern: "pourquoi a t on",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_pourquoi_avons_nous",
        pattern: "pourquoi avons nous",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_pourquoi_on",
        pattern: "pourquoi on",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_pourquoi_ce_choix",
        pattern: "pourquoi ce choix",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_au_lieu_de",
        pattern: "au lieu de",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_choix_technique",
        pattern: "choix technique",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_d_architecture",
        pattern: "decision d architecture",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_raison_pour",
        pattern: "raison pour laquelle",
        weight: 1.4,
        is_phrase: true,
    },
    // ErrorFix (EN)
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_how_did_we_fix",
        pattern: "how did we fix",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_root_cause",
        pattern: "root cause",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_stack_trace",
        pattern: "stack trace",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_error_code",
        pattern: "error code",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_failed_to",
        pattern: "failed to",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_fails_with",
        pattern: "fails with",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_workaround_for",
        pattern: "workaround for",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_not_working",
        pattern: "not working",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_exit_code",
        pattern: "exit code",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_bug_in",
        pattern: "bug in",
        weight: 1.3,
        is_phrase: true,
    },
    // ErrorFix (FR)
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_comment_corriger",
        pattern: "comment corriger",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_comment_a_t_on_corrige",
        pattern: "comment a t on corrige",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_cause_racine",
        pattern: "cause racine",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_code_erreur",
        pattern: "code erreur",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_ne_fonctionne_pas",
        pattern: "ne fonctionne pas",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_ne_marche_pas",
        pattern: "ne marche pas",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_echec_de",
        pattern: "echec de",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_contournement_pour",
        pattern: "contournement pour",
        weight: 1.5,
        is_phrase: true,
    },
    // Preference (EN)
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_how_should_we",
        pattern: "how should we",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_how_should_i",
        pattern: "how should i",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_should_we_use",
        pattern: "should we use",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_do_we_prefer",
        pattern: "do we prefer",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_our_convention",
        pattern: "our convention",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_naming_convention",
        pattern: "naming convention",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_coding_style",
        pattern: "coding style",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_always_use",
        pattern: "always use",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_never_use",
        pattern: "never use",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_do_not_use",
        pattern: "do not use",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_team_rule",
        pattern: "team rule",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_preferred_way",
        pattern: "preferred way",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_default_setting",
        pattern: "default setting",
        weight: 1.3,
        is_phrase: true,
    },
    // Preference (FR)
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_comment_doit_on",
        pattern: "comment doit on",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_faut_il_utiliser",
        pattern: "faut il utiliser",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_notre_convention",
        pattern: "notre convention",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_convention_de_nommage",
        pattern: "convention de nommage",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_toujours_utiliser",
        pattern: "toujours utiliser",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_ne_jamais",
        pattern: "ne jamais",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_ne_pas_utiliser",
        pattern: "ne pas utiliser",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_regle_d_equipe",
        pattern: "regle d equipe",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_par_defaut",
        pattern: "par defaut",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_bonne_pratique",
        pattern: "bonne pratique",
        weight: 1.4,
        is_phrase: true,
    },
    // History (EN)
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_when_did",
        pattern: "when did",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_last_time",
        pattern: "last time",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_previous_session",
        pattern: "previous session",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_earlier_session",
        pattern: "earlier session",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_what_changed",
        pattern: "what changed",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_timeline_of",
        pattern: "timeline of",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_history_of",
        pattern: "history of",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_used_to",
        pattern: "used to",
        weight: 1.3,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_last_week",
        pattern: "last week",
        weight: 1.2,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_last_month",
        pattern: "last month",
        weight: 1.2,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_since_when",
        pattern: "since when",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_in_the_past",
        pattern: "in the past",
        weight: 1.3,
        is_phrase: true,
    },
    // History (FR)
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_quand_a_t_on",
        pattern: "quand a t on",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_quand_avons_nous",
        pattern: "quand avons nous",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_derniere_fois",
        pattern: "derniere fois",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_session_precedente",
        pattern: "session precedente",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_session_anterieure",
        pattern: "session anterieure",
        weight: 1.6,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_ce_qui_a_change",
        pattern: "ce qui a change",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_historique_de",
        pattern: "historique de",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_chronologie_de",
        pattern: "chronologie de",
        weight: 1.5,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_depuis_quand",
        pattern: "depuis quand",
        weight: 1.4,
        is_phrase: true,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_semaine_derniere",
        pattern: "semaine derniere",
        weight: 1.2,
        is_phrase: true,
    },
];

const WORD_RULES: &[Rule] = &[
    // Decision (EN + FR)
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_why",
        pattern: "why",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_decision",
        pattern: "decision",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_decisions",
        pattern: "decisions",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_decided",
        pattern: "decided",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_chose",
        pattern: "chose",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_chosen",
        pattern: "chosen",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_choose",
        pattern: "choose",
        weight: 0.7,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_adr",
        pattern: "adr",
        weight: 1.2,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_rationale",
        pattern: "rationale",
        weight: 1.2,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_tradeoff",
        pattern: "tradeoff",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_tradeoffs",
        pattern: "tradeoffs",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_rfc",
        pattern: "rfc",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "en:decision_alternatives",
        pattern: "alternatives",
        weight: 0.8,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_pourquoi",
        pattern: "pourquoi",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_choisi",
        pattern: "choisi",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_choix",
        pattern: "choix",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_arbitrage",
        pattern: "arbitrage",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_compromis",
        pattern: "compromis",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_justification",
        pattern: "justification",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Decision,
        feature: "fr:decision_retenu",
        pattern: "retenu",
        weight: 0.9,
        is_phrase: false,
    },
    // ErrorFix (EN + FR)
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_error",
        pattern: "error",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_errors",
        pattern: "errors",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_fix",
        pattern: "fix",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_fixed",
        pattern: "fixed",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_bug",
        pattern: "bug",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_bugs",
        pattern: "bugs",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_crash",
        pattern: "crash",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_crashes",
        pattern: "crashes",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_crashed",
        pattern: "crashed",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_exception",
        pattern: "exception",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_panic",
        pattern: "panic",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_timeout",
        pattern: "timeout",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_timeouts",
        pattern: "timeouts",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_failure",
        pattern: "failure",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_failed",
        pattern: "failed",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_failing",
        pattern: "failing",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_regression",
        pattern: "regression",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_broken",
        pattern: "broken",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_workaround",
        pattern: "workaround",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_oom",
        pattern: "oom",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_deadlock",
        pattern: "deadlock",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_segfault",
        pattern: "segfault",
        weight: 1.2,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_traceback",
        pattern: "traceback",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_refused",
        pattern: "refused",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_mismatch",
        pattern: "mismatch",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "en:error_hotfix",
        pattern: "hotfix",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_erreur",
        pattern: "erreur",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_erreurs",
        pattern: "erreurs",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_corriger",
        pattern: "corriger",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_corrige",
        pattern: "corrige",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_correction",
        pattern: "correction",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_correctif",
        pattern: "correctif",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_panne",
        pattern: "panne",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_plantage",
        pattern: "plantage",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_plante",
        pattern: "plante",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_echec",
        pattern: "echec",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_echoue",
        pattern: "echoue",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_bogue",
        pattern: "bogue",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_contournement",
        pattern: "contournement",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::ErrorFix,
        feature: "fr:error_expiration",
        pattern: "expiration",
        weight: 0.85,
        is_phrase: false,
    },
    // Preference (EN + FR)
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_prefer",
        pattern: "prefer",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_preferred",
        pattern: "preferred",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_preference",
        pattern: "preference",
        weight: 1.2,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_preferences",
        pattern: "preferences",
        weight: 1.2,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_convention",
        pattern: "convention",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_conventions",
        pattern: "conventions",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_style",
        pattern: "style",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_always",
        pattern: "always",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_never",
        pattern: "never",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_rule",
        pattern: "rule",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_rules",
        pattern: "rules",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_policy",
        pattern: "policy",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_guideline",
        pattern: "guideline",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_guidelines",
        pattern: "guidelines",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_standard",
        pattern: "standard",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_formatting",
        pattern: "formatting",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_avoid",
        pattern: "avoid",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_forbidden",
        pattern: "forbidden",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_default",
        pattern: "default",
        weight: 0.55,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "en:pref_must",
        pattern: "must",
        weight: 0.65,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_prefere",
        pattern: "prefere",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_preferer",
        pattern: "preferer",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_toujours",
        pattern: "toujours",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_jamais",
        pattern: "jamais",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_regle",
        pattern: "regle",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_regles",
        pattern: "regles",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_norme",
        pattern: "norme",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_recommande",
        pattern: "recommande",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_eviter",
        pattern: "eviter",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_interdit",
        pattern: "interdit",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::Preference,
        feature: "fr:pref_obligatoire",
        pattern: "obligatoire",
        weight: 0.95,
        is_phrase: false,
    },
    // History (EN + FR)
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_when",
        pattern: "when",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_history",
        pattern: "history",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_timeline",
        pattern: "timeline",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_previous",
        pattern: "previous",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_previously",
        pattern: "previously",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_earlier",
        pattern: "earlier",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_changed",
        pattern: "changed",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_session",
        pattern: "session",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_sessions",
        pattern: "sessions",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_handoff",
        pattern: "handoff",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_changelog",
        pattern: "changelog",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_yesterday",
        pattern: "yesterday",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_recently",
        pattern: "recently",
        weight: 0.8,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_migrated",
        pattern: "migrated",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_upgraded",
        pattern: "upgraded",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_originally",
        pattern: "originally",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_initially",
        pattern: "initially",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "en:hist_before",
        pattern: "before",
        weight: 0.55,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_quand",
        pattern: "quand",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_historique",
        pattern: "historique",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_chronologie",
        pattern: "chronologie",
        weight: 1.1,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_precedent",
        pattern: "precedent",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_precedente",
        pattern: "precedente",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_anterieur",
        pattern: "anterieur",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_anterieure",
        pattern: "anterieure",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_auparavant",
        pattern: "auparavant",
        weight: 1.0,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_hier",
        pattern: "hier",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_changement",
        pattern: "changement",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_changements",
        pattern: "changements",
        weight: 0.9,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_evolue",
        pattern: "evolue",
        weight: 0.85,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_initialement",
        pattern: "initialement",
        weight: 0.95,
        is_phrase: false,
    },
    Rule {
        intent: QueryIntent::History,
        feature: "fr:hist_recemment",
        pattern: "recemment",
        weight: 0.8,
        is_phrase: false,
    },
];

const ERROR_CODE_TOKENS: &[&str] = &[
    "econnrefused",
    "econnreset",
    "eaddrinuse",
    "enoent",
    "etimedout",
    "eacces",
    "sigkill",
    "sigterm",
    "errno",
    "500",
    "502",
    "503",
    "504",
    "429",
];

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Lowercase `s` and fold its accents, borrowing when it is already lowercase ASCII.
fn fold_accents(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        return if s.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(s.to_ascii_lowercase())
        } else {
            Cow::Borrowed(s)
        };
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars().flat_map(char::to_lowercase) {
        match ch {
            'à' | 'â' | 'ä' | 'á' | 'ã' | 'å' => out.push('a'),
            'ç' => out.push('c'),
            'é' | 'è' | 'ê' | 'ë' => out.push('e'),
            'î' | 'ï' | 'í' | 'ì' => out.push('i'),
            'ô' | 'ö' | 'ó' | 'ò' | 'õ' => out.push('o'),
            'ù' | 'û' | 'ü' | 'ú' => out.push('u'),
            'ÿ' | 'ý' => out.push('y'),
            'ñ' => out.push('n'),
            'œ' => out.push_str("oe"),
            'æ' => out.push_str("ae"),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

/// The normalized words of `s`, each with a space on both sides (`" word word "`), or a single
/// space when there is none.
fn padded_words(s: &str) -> String {
    let folded = fold_accents(s);
    let mut out = String::with_capacity(folded.len() + 2);
    out.push(' ');
    for tok in folded.split(|c: char| !c.is_alphanumeric()) {
        if !tok.is_empty() {
            out.push_str(tok);
            out.push(' ');
        }
    }
    out
}

const RULE_COUNT: usize = PHRASE_RULES.len() + WORD_RULES.len();

fn rules() -> impl Iterator<Item = &'static Rule> {
    PHRASE_RULES.iter().chain(WORD_RULES)
}

#[expect(clippy::expect_used, reason = "static cue lists are infallible")]
fn build_automaton(patterns: impl Iterator<Item = &'static str>) -> AhoCorasick {
    AhoCorasick::builder()
        .match_kind(aho_corasick::MatchKind::Standard)
        .build(patterns)
        .expect("static intent cues build")
}

/// Every phrase and word rule; the pattern index is the position in [`rules`].
fn rule_automaton() -> &'static AhoCorasick {
    static AC: OnceLock<AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| {
        // A word rule matches one whole word, so it must not span several.
        debug_assert!(rules().all(|r| r.is_phrase == r.pattern.contains(' ')));
        build_automaton(rules().map(|r| r.pattern))
    })
}

/// The [`intent_text_cues`] of `intent`, in order.
fn cue_automaton(intent: QueryIntent) -> &'static AhoCorasick {
    static ACS: [OnceLock<AhoCorasick>; 5] = [const { OnceLock::new() }; 5];
    ACS[intent as usize].get_or_init(|| build_automaton(intent_text_cues(intent).iter().copied()))
}

/// Mark in `hit` every pattern found as whole words in a [`padded_words`] buffer. Matches may
/// overlap: `why did we` and `we fix` can share a word.
fn mark_whole_word_matches(ac: &AhoCorasick, padded: &str, hit: &mut [bool]) {
    let bytes = padded.as_bytes();
    for m in ac.find_overlapping_iter(padded) {
        // Patterns never start or end with a space and the buffer does, so both neighbours exist.
        if bytes[m.start() - 1] == b' ' && bytes[m.end()] == b' ' {
            hit[m.pattern().as_usize()] = true;
        }
    }
}

/// The cleaned error code when `raw_token` is one.
fn error_code_signal(raw_token: &str) -> Option<String> {
    let lower = fold_accents(raw_token);
    let cleaned = lower.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
    let is_code = ERROR_CODE_TOKENS.contains(&cleaned)
        || (cleaned.starts_with("err_") && cleaned.len() > 4)
        || (cleaned.len() >= 4
            && cleaned
                .strip_prefix("0x")
                .is_some_and(|hex| hex.chars().all(|c| c.is_ascii_hexdigit())));
    is_code.then(|| cleaned.to_string())
}

/// Deterministically classify a query string into a [`QueryIntent`] with explicit explanations.
#[must_use]
pub fn classify_intent(query: &str, cfg: &IntentRankingConfig) -> IntentClassification {
    let padded = padded_words(query);
    if padded.len() == 1 {
        return IntentClassification {
            intent: QueryIntent::Neutral,
            confidence: 0.0,
            matched_features: Vec::new(),
            ambiguous: false,
        };
    }

    let mut hit = [false; RULE_COUNT];
    mark_whole_word_matches(rule_automaton(), &padded, &mut hit);
    let mut matched: Vec<MatchedFeature> = rules()
        .zip(hit)
        .filter(|(_, hit)| *hit)
        .map(|(rule, _)| MatchedFeature {
            intent: rule.intent,
            feature: rule.feature,
            weight: rule.weight,
            evidence: rule.pattern.to_string(),
        })
        .collect();

    if let Some(evidence) = query.split_whitespace().find_map(error_code_signal) {
        matched.push(MatchedFeature {
            intent: QueryIntent::ErrorFix,
            feature: "signal:error_code",
            weight: 1.15,
            evidence,
        });
    }

    // Sort deterministically: intent enum order, weight descending, feature name ascending.
    matched.sort_by(|a, b| {
        a.intent
            .cmp(&b.intent)
            .then_with(|| b.weight.total_cmp(&a.weight))
            .then_with(|| a.feature.cmp(b.feature))
    });

    let mut scores = [0.0f64; 4];
    for mf in &matched {
        match mf.intent {
            QueryIntent::Decision => scores[0] += mf.weight,
            QueryIntent::ErrorFix => scores[1] += mf.weight,
            QueryIntent::Preference => scores[2] += mf.weight,
            QueryIntent::History => scores[3] += mf.weight,
            QueryIntent::Neutral => {}
        }
    }

    let mut ranked: Vec<(QueryIntent, f64)> =
        QueryIntent::ACTIVE.iter().copied().zip(scores).collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let (top_intent, top1) = ranked[0];
    let top2 = ranked[1].1;

    if top1 <= 0.0 {
        return IntentClassification {
            intent: QueryIntent::Neutral,
            confidence: 0.0,
            matched_features: matched,
            ambiguous: false,
        };
    }

    let dominance = if top2 <= 0.0 {
        1.0
    } else {
        ((top1 - top2) / top1).clamp(0.0, 1.0)
    };
    let strength = (top1 / (top1 + 1.2)).clamp(0.0, 1.0);
    let confidence = round4(strength * (0.45 + 0.55 * dominance));

    if top2 > 0.0 && dominance < cfg.ambiguity_margin {
        return IntentClassification {
            intent: QueryIntent::Neutral,
            confidence,
            matched_features: matched,
            ambiguous: true,
        };
    }

    IntentClassification {
        intent: top_intent,
        confidence,
        matched_features: matched,
        ambiguous: false,
    }
}

fn intent_tags(intent: QueryIntent) -> &'static [&'static str] {
    match intent {
        QueryIntent::Decision => &[
            "decision",
            "decisions",
            "adr",
            "architecture",
            "design",
            "tradeoff",
            "rationale",
            "rfc",
            "choice",
            "choix",
        ],
        QueryIntent::ErrorFix => &[
            "fix",
            "bug",
            "error",
            "crash",
            "regression",
            "workaround",
            "incident",
            "hotfix",
            "timeout",
            "oom",
            "panic",
            "erreur",
            "correctif",
            "panne",
            "debug",
        ],
        QueryIntent::Preference => &[
            "preference",
            "preferences",
            "convention",
            "conventions",
            "style",
            "rule",
            "rules",
            "policy",
            "standard",
            "guideline",
            "default",
            "regle",
            "norme",
        ],
        QueryIntent::History => &[
            "history",
            "timeline",
            "session",
            "handoff",
            "changelog",
            "migration",
            "release",
            "upgrade",
            "deploy",
            "historique",
            "chronologie",
            "deploiement",
        ],
        QueryIntent::Neutral => &[],
    }
}

/// Length of the longest [`intent_text_cues`] list.
const MAX_TEXT_CUES: usize = 23;

fn intent_text_cues(intent: QueryIntent) -> &'static [&'static str] {
    match intent {
        QueryIntent::Decision => &[
            "decided",
            "decision",
            "chose",
            "chosen",
            "instead of",
            "trade off",
            "tradeoff",
            "rationale",
            "because",
            "adr",
            "choisi",
            "choix",
            "compromis",
            "arbitrage",
            "au lieu de",
            "retenu",
        ],
        QueryIntent::ErrorFix => &[
            "fixed",
            "fix",
            "root cause",
            "bug",
            "error",
            "crash",
            "exception",
            "panic",
            "timeout",
            "failed",
            "failure",
            "regression",
            "workaround",
            "deadlock",
            "oom",
            "corrige",
            "correction",
            "erreur",
            "panne",
            "plantage",
            "cause racine",
            "contournement",
            "resolu",
        ],
        QueryIntent::Preference => &[
            "prefer",
            "always",
            "never",
            "convention",
            "style",
            "rule",
            "policy",
            "standard",
            "default",
            "avoid",
            "must",
            "do not",
            "should",
            "prefere",
            "toujours",
            "jamais",
            "regle",
            "norme",
            "par defaut",
            "eviter",
            "interdit",
            "obligatoire",
        ],
        QueryIntent::History => &[
            "previously",
            "previous",
            "earlier",
            "changed",
            "migrated",
            "migration",
            "upgraded",
            "deployed",
            "released",
            "handoff",
            "session",
            "history",
            "timeline",
            "initially",
            "originally",
            "auparavant",
            "precedent",
            "historique",
            "chronologie",
            "deploye",
            "changement",
            "initialement",
        ],
        QueryIntent::Neutral => &[],
    }
}

fn parse_iso_date_ord(s: &str) -> Option<u32> {
    let bytes = s.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let y: u32 = s.get(0..4)?.parse().ok()?;
    let m: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    Some(y * 10_000 + m * 100 + d)
}

fn compute_recency_norms(memories: &[Value]) -> Vec<f64> {
    let dates: Vec<Option<u32>> = memories
        .iter()
        .map(|m| m["observed_at"].as_str().and_then(parse_iso_date_ord))
        .collect();
    let min_d = dates.iter().flatten().copied().min();
    let max_d = dates.iter().flatten().copied().max();
    match (min_d, max_d) {
        (Some(lo), Some(hi)) if hi > lo => dates
            .into_iter()
            .map(|d| d.map_or(0.0, |v| (v - lo) as f64 / (hi - lo) as f64))
            .collect(),
        _ => vec![0.0; memories.len()],
    }
}

fn score_candidate_affinity(
    intent: QueryIntent,
    mem: &Value,
    recency_norm: f64,
    cfg: &IntentRankingConfig,
) -> (f64, Vec<String>) {
    let mut affinity = 0.0;
    let mut reasons = Vec::new();
    let kind = mem["kind"].as_str().unwrap_or("");

    match intent {
        QueryIntent::Decision => {
            if kind == "fact" {
                affinity += 0.55 * cfg.kind_boost;
                reasons.push("kind:fact".to_string());
            } else if kind == "preference" {
                affinity += 0.20 * cfg.kind_boost;
                reasons.push("kind:preference_secondary".to_string());
            }
        }
        QueryIntent::ErrorFix => {
            if kind == "fix" {
                affinity += cfg.kind_boost;
                reasons.push("kind:fix".to_string());
            }
        }
        QueryIntent::Preference => {
            if kind == "preference" {
                affinity += cfg.kind_boost;
                reasons.push("kind:preference".to_string());
            }
        }
        QueryIntent::History => {
            if kind == "session" {
                affinity += cfg.kind_boost;
                reasons.push("kind:session".to_string());
            }
        }
        QueryIntent::Neutral => return (0.0, reasons),
    }

    let wanted_tags = intent_tags(intent);
    let mut tag_hits = 0usize;
    if let Some(arr) = mem["tags"].as_array() {
        for tag in arr.iter().filter_map(Value::as_str) {
            let folded = fold_accents(tag);
            if wanted_tags.contains(&folded.as_ref()) {
                tag_hits += 1;
                reasons.push(format!("tag:{folded}"));
            }
        }
    }
    if tag_hits > 0 {
        let tag_mult = (tag_hits as f64).min(1.5);
        affinity += tag_mult * cfg.tag_boost;
    }

    let text = mem["text"].as_str().unwrap_or("");
    let mut hit = [false; MAX_TEXT_CUES];
    mark_whole_word_matches(cue_automaton(intent), &padded_words(text), &mut hit);
    let mut cue_hits = 0usize;
    for (cue, _) in intent_text_cues(intent)
        .iter()
        .zip(hit)
        .filter(|(_, hit)| *hit)
    {
        cue_hits += 1;
        if cue_hits <= 3 {
            reasons.push(format!("cue:{cue}"));
        }
    }
    if cue_hits > 0 {
        let cue_mult = (cue_hits as f64).min(2.0);
        affinity += cue_mult * cfg.text_cue_boost;
    }

    match intent {
        QueryIntent::History if recency_norm > 0.0 => {
            affinity += cfg.recency_boost * recency_norm;
            reasons.push(format!("recency:{}", round4(recency_norm)));
        }
        QueryIntent::Decision if recency_norm > 0.0 => {
            affinity += 0.25 * cfg.recency_boost * recency_norm;
            reasons.push(format!("recency:{}", round4(recency_norm)));
        }
        _ => {}
    }

    (round4(affinity), reasons)
}

/// Deterministically rerank observable recall candidates for an already-classified query.
///
/// Pure function: never mutates the input memories or touches storage/network/models.
#[must_use]
pub fn rerank_candidates(
    memories: &[Value],
    classification: &IntentClassification,
    limit: usize,
    cfg: &IntentRankingConfig,
) -> (Vec<Value>, bool, Vec<RankExplanation>) {
    if limit == 0 || memories.is_empty() {
        return (Vec::new(), false, Vec::new());
    }

    let should_rerank = classification.intent != QueryIntent::Neutral
        && !classification.ambiguous
        && classification.confidence >= cfg.min_confidence;

    if !should_rerank {
        let out: Vec<Value> = memories.iter().take(limit).cloned().collect();
        let expl = out
            .iter()
            .enumerate()
            .map(|(idx, m)| RankExplanation {
                id: m["id"].as_i64().unwrap_or(0),
                baseline_rank: idx,
                final_rank: idx,
                base_signal: round4(1.0 / (1.0 + cfg.baseline_rank_decay * idx as f64)),
                intent_affinity: 0.0,
                combined_score: round4(1.0 / (1.0 + cfg.baseline_rank_decay * idx as f64)),
                affinity_reasons: Vec::new(),
            })
            .collect();
        return (out, false, expl);
    }

    let numeric_scores: Vec<Option<f64>> = memories
        .iter()
        .map(|m| m["score"].as_f64().filter(|v| v.is_finite()))
        .collect();
    let all_numeric = numeric_scores.iter().all(Option::is_some);
    let max_score = numeric_scores
        .iter()
        .flatten()
        .copied()
        .fold(0.0f64, f64::max);
    let recency_norms = compute_recency_norms(memories);

    let mut scored: Vec<(usize, f64, f64, f64, Vec<String>)> = memories
        .iter()
        .enumerate()
        .map(|(idx, mem)| {
            let base_signal = if all_numeric && max_score > 0.0 {
                numeric_scores[idx].unwrap_or(0.0) / max_score
            } else {
                1.0 / (1.0 + cfg.baseline_rank_decay * idx as f64)
            };
            let (affinity, reasons) =
                score_candidate_affinity(classification.intent, mem, recency_norms[idx], cfg);
            let combined = base_signal + classification.confidence * affinity;
            (idx, base_signal, affinity, combined, reasons)
        })
        .collect();

    // `idx` is unique, so this order is total.
    scored.sort_by(|a, b| b.3.total_cmp(&a.3).then_with(|| a.0.cmp(&b.0)));

    let top = scored.into_iter().take(limit);
    let mut out = Vec::with_capacity(limit.min(memories.len()));
    let mut expl = Vec::with_capacity(limit.min(memories.len()));
    for (final_rank, (baseline_rank, base_signal, intent_affinity, combined_score, reasons)) in
        top.enumerate()
    {
        let mem = &memories[baseline_rank];
        expl.push(RankExplanation {
            id: mem["id"].as_i64().unwrap_or(0),
            baseline_rank,
            final_rank,
            base_signal: round4(base_signal),
            intent_affinity: round4(intent_affinity),
            combined_score: round4(combined_score),
            affinity_reasons: reasons,
        });
        out.push(mem.clone());
    }

    (out, true, expl)
}

/// Run unchanged [`crate::recall`] with opt-in deterministic query-intent reranking.
///
/// With [`IntentRankingMode::BaselineUnchanged`] (the default), calls [`crate::recall`]
/// once and returns its memories completely unchanged.
#[allow(clippy::too_many_arguments)]
pub fn recall_with_intent(
    c: &Connection,
    query: &str,
    project: Option<&str>,
    limit: usize,
    models: &[PathBuf],
    tags: &[String],
    mode: IntentRankingMode,
    cfg: &IntentRankingConfig,
) -> Result<IntentRecallResult> {
    cfg.validate()?;
    match mode {
        IntentRankingMode::BaselineUnchanged => {
            let raw = crate::recall(c, query, project, limit, models, tags)?;
            let recall_mode = raw["mode"].as_str().unwrap_or("unknown").to_string();
            let memories = raw["memories"].as_array().cloned().unwrap_or_default();
            let classification = IntentClassification {
                intent: QueryIntent::Neutral,
                confidence: 0.0,
                matched_features: Vec::new(),
                ambiguous: false,
            };
            let rank_explanations = memories
                .iter()
                .enumerate()
                .map(|(idx, m)| RankExplanation {
                    id: m["id"].as_i64().unwrap_or(0),
                    baseline_rank: idx,
                    final_rank: idx,
                    base_signal: round4(1.0 / (1.0 + cfg.baseline_rank_decay * idx as f64)),
                    intent_affinity: 0.0,
                    combined_score: round4(1.0 / (1.0 + cfg.baseline_rank_decay * idx as f64)),
                    affinity_reasons: Vec::new(),
                })
                .collect();
            Ok(IntentRecallResult {
                mode,
                classification,
                reranked: false,
                recall_mode,
                memories,
                raw_recall: raw,
                rank_explanations,
            })
        }
        IntentRankingMode::DeterministicIntent => {
            let classification = classify_intent(query, cfg);
            let active = classification.intent != QueryIntent::Neutral
                && !classification.ambiguous
                && classification.confidence >= cfg.min_confidence;
            let fetch_limit = if active {
                limit
                    .saturating_mul(cfg.candidate_multiplier)
                    .min(MAX_CANDIDATE_POOL)
                    .max(limit)
            } else {
                limit
            };
            let raw = crate::recall(c, query, project, fetch_limit, models, tags)?;
            let recall_mode = raw["mode"].as_str().unwrap_or("unknown").to_string();
            let candidates = raw["memories"].as_array().map_or(&[][..], Vec::as_slice);
            let (memories, reranked, rank_explanations) =
                rerank_candidates(candidates, &classification, limit, cfg);
            Ok(IntentRecallResult {
                mode,
                classification,
                reranked,
                recall_mode,
                memories,
                raw_recall: raw,
                rank_explanations,
            })
        }
    }
}

#[cfg(test)]
mod automaton_tests {
    use super::*;

    fn matched(ac: &AhoCorasick, patterns: &[&str], text: &str) -> Vec<bool> {
        let mut hit = vec![false; patterns.len()];
        mark_whole_word_matches(ac, &padded_words(text), &mut hit);
        hit
    }

    #[test]
    fn automatons_match_like_a_padded_contains() {
        let mut sets: Vec<(&AhoCorasick, Vec<&str>)> =
            vec![(rule_automaton(), rules().map(|r| r.pattern).collect())];
        for intent in QueryIntent::ACTIVE {
            sets.push((cue_automaton(intent), intent_text_cues(intent).to_vec()));
        }
        for (ac, patterns) in &sets {
            for (i, a) in patterns.iter().enumerate() {
                let b = patterns[(i * 7 + 3) % patterns.len()];
                for text in [
                    format!("{a} {b}"),
                    format!("x{a} {b}s"),
                    format!("{}, {}!", a.to_uppercase(), b.replace(' ', "-")),
                    a.split(' ')
                        .next_back()
                        .map_or(String::new(), |w| format!("{a} {w} {b}")),
                ] {
                    let padded = padded_words(&text);
                    let want: Vec<bool> = patterns
                        .iter()
                        .map(|p| padded.contains(&format!(" {p} ")))
                        .collect();
                    assert_eq!(matched(ac, patterns, &text), want, "{text:?}");
                }
            }
            assert!(!matched(ac, patterns, "").contains(&true));
        }
    }

    #[test]
    fn overlapping_phrases_both_match() {
        let patterns = ["why did we", "we fix", "fix"];
        let ac = build_automaton(patterns.into_iter());
        assert_eq!(matched(&ac, &patterns, "Why did we fix it?"), [true; 3]);
    }

    #[test]
    fn rule_features_are_unique() {
        let features: std::collections::HashSet<&str> = rules().map(|r| r.feature).collect();
        assert_eq!(features.len(), RULE_COUNT);
        let longest = QueryIntent::ACTIVE.map(|i| intent_text_cues(i).len());
        assert_eq!(longest.into_iter().max(), Some(MAX_TEXT_CUES));
    }

    #[test]
    fn fold_accents_borrows_lowercase_ascii() {
        assert!(matches!(fold_accents("err_foo 42"), Cow::Borrowed(_)));
        assert_eq!(fold_accents("ERR_Foo"), "err_foo");
        assert_eq!(fold_accents("Déjà ŒUVRE"), "deja oeuvre");
    }
}
