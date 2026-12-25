// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Opt-in adaptive recall depth policy prototype (#739).
//!
//! Leaves shipped `recall`, `recall_with_config`, and `recall_with_options` defaults
//! completely untouched. Never alters ranking semantics, candidate scores, or model
//! selection: it only chooses the `limit` passed to the unchanged recall engine and
//! performs **at most one** bounded expansion (`HARD_MAX_EXPANSIONS = 1`).
//!
//! Note on `crates/memory/src/recall.rs`: for `limit <= 20` with `per_session = None`,
//! the unchanged recall engine clamps its internal backend search `fetch_limit` to `20`
//! while truncating winners/hydration to `limit`. This prototype records requested depth,
//! hydrated row count, recall call count, and real wall-clock latency without modifying
//! `recall.rs`.

use anyhow::{Result, bail};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::PathBuf;

#[cfg(test)]
pub mod eval;

#[cfg(test)]
mod tests;

/// Hard upper bound on expansions per recall call (zero unbounded retry).
pub const HARD_MAX_EXPANSIONS: usize = 1;

/// Hard lower bound on any depth passed to recall.
pub const HARD_MIN_DEPTH: usize = 1;

/// Hard upper bound matching `footnote_search::MAX_INTERNAL_LIMIT`.
pub const HARD_MAX_DEPTH: usize = footnote_search::MAX_INTERNAL_LIMIT;

/// Opt-in recall depth policy mode.
///
/// Defaults to [`Self::FixedBaseline`] for zero-overhead pass-through and one-switch rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DepthPolicyMode {
    /// Fetch exactly `cfg.fixed_depth` candidates once with zero adaptive logic.
    #[default]
    FixedBaseline,
    /// Fetch `cfg.initial_depth` candidates, inspect observable confidence and tie
    /// signals, and expand at most once to `cfg.expanded_depth` within `[min_depth, max_depth]`.
    AdaptiveBounded,
}

impl DepthPolicyMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FixedBaseline => "fixed_baseline",
            Self::AdaptiveBounded => "adaptive_bounded",
        }
    }
}

/// Observable score scale used to evaluate candidate confidence and ties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepthSignalSource {
    /// Raw dense cosine similarity emitted by hybrid search (`dense_cosine`).
    DenseCosine,
    /// Hybrid activation score emitted by recall (`score`) when `dense_cosine` is absent.
    HybridActivation,
    /// Deterministic lexical token coverage over returned candidate text/tags when
    /// embedding models are absent and recall emits `score: null`.
    LexicalOverlapFallback,
    /// No candidates were returned.
    None,
}

impl DepthSignalSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DenseCosine => "dense_cosine",
            Self::HybridActivation => "hybrid_activation",
            Self::LexicalOverlapFallback => "lexical_overlap_fallback",
            Self::None => "none",
        }
    }
}

/// Why the depth policy stopped at initial depth or performed its single expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpansionReason {
    /// Fixed baseline mode: single fixed-depth fetch, no adaptive decision.
    ModeFixedBaseline,
    /// Initial fetch returned zero candidates; expanding cannot invent matches.
    EmptyInitial,
    /// Initial fetch returned fewer candidates than requested; pool is exhausted.
    ShortfallInitial,
    /// Initial fetch met confidence, margin, and zero-tie criteria; stopped early.
    ClearConfidence,
    /// Hard `max_depth` or `max_expansions == 0` prevented expansion.
    CapConstrained,
    /// Expanded once because top score fell below `clear_top_threshold`.
    ExpandedAmbiguousLowScore,
    /// Expanded once because top-2 margin fell below `clear_margin_threshold`.
    ExpandedAmbiguousNarrowMargin,
    /// Expanded once because two or more top candidates tied within `tie_epsilon`.
    ExpandedTiedTop,
}

impl ExpansionReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModeFixedBaseline => "mode_fixed_baseline",
            Self::EmptyInitial => "empty_initial",
            Self::ShortfallInitial => "shortfall_initial",
            Self::ClearConfidence => "clear_confidence",
            Self::CapConstrained => "cap_constrained",
            Self::ExpandedAmbiguousLowScore => "expanded_ambiguous_low_score",
            Self::ExpandedAmbiguousNarrowMargin => "expanded_ambiguous_narrow_margin",
            Self::ExpandedTiedTop => "expanded_tied_top",
        }
    }

    #[must_use]
    pub const fn expanded(self) -> bool {
        matches!(
            self,
            Self::ExpandedAmbiguousLowScore
                | Self::ExpandedAmbiguousNarrowMargin
                | Self::ExpandedTiedTop
        )
    }
}

/// Configuration for [`evaluate_with_depth_policy`] and [`recall_with_adaptive_depth`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DepthPolicyConfig {
    /// Depth used by [`DepthPolicyMode::FixedBaseline`].
    pub fixed_depth: usize,
    /// Hard minimum adaptive fetch depth (`>= 1`).
    pub min_depth: usize,
    /// Hard maximum adaptive fetch depth (`<= HARD_MAX_DEPTH`).
    pub max_depth: usize,
    /// Initial depth fetched by [`DepthPolicyMode::AdaptiveBounded`].
    pub initial_depth: usize,
    /// Target depth used when the single bounded expansion triggers.
    pub expanded_depth: usize,
    /// Allowed expansion attempts per call; strictly bounded by [`HARD_MAX_EXPANSIONS`].
    pub max_expansions: usize,
    /// Minimum top score required to consider the initial ranking confident.
    pub clear_top_threshold: f64,
    /// Minimum top-1 minus top-2 margin required to consider the initial ranking confident.
    pub clear_margin_threshold: f64,
    /// Score tolerance for detecting ties with rank 1 (`score >= top_score - tie_epsilon`).
    pub tie_epsilon: f64,
}

impl DepthPolicyConfig {
    /// Default frozen prototype configuration.
    ///
    /// - Baseline: fixed depth `5`
    /// - Adaptive: starts at `3`, hard bounds `[2, 8]`, expands at most once to `8`
    pub const DEFAULT: Self = Self {
        fixed_depth: 5,
        min_depth: 2,
        max_depth: 8,
        initial_depth: 3,
        expanded_depth: 8,
        max_expansions: HARD_MAX_EXPANSIONS,
        clear_top_threshold: 0.70,
        clear_margin_threshold: 0.15,
        tie_epsilon: 0.02,
    };

    /// Validate all hard bounds and finite threshold invariants.
    pub fn validate(&self) -> Result<()> {
        if self.fixed_depth < HARD_MIN_DEPTH || self.fixed_depth > HARD_MAX_DEPTH {
            bail!("fixed_depth must be within [{HARD_MIN_DEPTH}, {HARD_MAX_DEPTH}]");
        }
        if self.min_depth < HARD_MIN_DEPTH || self.min_depth > HARD_MAX_DEPTH {
            bail!("min_depth must be within [{HARD_MIN_DEPTH}, {HARD_MAX_DEPTH}]");
        }
        if self.max_depth < self.min_depth || self.max_depth > HARD_MAX_DEPTH {
            bail!("max_depth must be within [min_depth, {HARD_MAX_DEPTH}]");
        }
        if self.initial_depth < self.min_depth || self.initial_depth > self.max_depth {
            bail!("initial_depth must be within [min_depth, max_depth]");
        }
        if self.expanded_depth < self.initial_depth || self.expanded_depth > self.max_depth {
            bail!("expanded_depth must be within [initial_depth, max_depth]");
        }
        if self.max_expansions > HARD_MAX_EXPANSIONS {
            bail!(
                "max_expansions ({}) exceeds hard limit {HARD_MAX_EXPANSIONS}",
                self.max_expansions
            );
        }
        if !self.clear_top_threshold.is_finite() || !(0.0..=1.0).contains(&self.clear_top_threshold)
        {
            bail!("clear_top_threshold must be finite in [0.0, 1.0]");
        }
        if !self.clear_margin_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.clear_margin_threshold)
        {
            bail!("clear_margin_threshold must be finite in [0.0, 1.0]");
        }
        if !self.tie_epsilon.is_finite() || !(0.0..=0.5).contains(&self.tie_epsilon) {
            bail!("tie_epsilon must be finite in [0.0, 0.5]");
        }
        Ok(())
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "fixed_depth": self.fixed_depth,
            "min_depth": self.min_depth,
            "max_depth": self.max_depth,
            "initial_depth": self.initial_depth,
            "expanded_depth": self.expanded_depth,
            "max_expansions": self.max_expansions,
            "hard_max_expansions": HARD_MAX_EXPANSIONS,
            "hard_max_depth": HARD_MAX_DEPTH,
            "clear_top_threshold": self.clear_top_threshold,
            "clear_margin_threshold": self.clear_margin_threshold,
            "tie_epsilon": self.tie_epsilon,
        })
    }
}

impl Default for DepthPolicyConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Observable confidence and tie diagnostics extracted from a recall response.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConfidenceSignals {
    pub signal_source: DepthSignalSource,
    pub candidate_count: usize,
    pub top_score: f64,
    pub second_score: Option<f64>,
    pub margin: f64,
    /// Number of additional candidates tied with rank 1 within `tie_epsilon`.
    /// `0` means a unique top winner; `1` means a 2-way tie for rank 1.
    pub tie_count: usize,
    pub is_confident: bool,
}

impl ConfidenceSignals {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "signal_source": self.signal_source.as_str(),
            "candidate_count": self.candidate_count,
            "top_score": round4(self.top_score),
            "second_score": self.second_score.map(round4),
            "margin": round4(self.margin),
            "tie_count": self.tie_count,
            "is_confident": self.is_confident,
        })
    }
}

/// Ranking stability measured between the initial and expanded recall responses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RankingStability {
    /// Length of the prefix compared (`min(initial.len(), expanded.len())`).
    pub compared_k: usize,
    /// Whether `initial[..k]` and `expanded[..k]` contain the exact same IDs in the same order.
    pub exact_order_match: bool,
    /// Whether rank 1 ID did not change after expansion.
    pub top1_unchanged: bool,
    /// Number of initial top-`k` IDs still present in expanded top-`k`.
    pub overlap_count: usize,
    /// `overlap_count / compared_k` (`1.0` when `compared_k == 0`).
    pub overlap_ratio: f64,
    /// Number of positions `i < compared_k` where `initial_id[i] != expanded_id[i]`.
    pub rank_displacements: usize,
    /// Additional candidate rows returned beyond the initial fetch length.
    pub new_candidates_gained: usize,
    /// True when both rank 1 and the full initial top-`k` order remained unchanged.
    pub stable: bool,
}

impl RankingStability {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "compared_k": self.compared_k,
            "exact_order_match": self.exact_order_match,
            "top1_unchanged": self.top1_unchanged,
            "overlap_count": self.overlap_count,
            "overlap_ratio": round4(self.overlap_ratio),
            "rank_displacements": self.rank_displacements,
            "new_candidates_gained": self.new_candidates_gained,
            "stable": self.stable,
        })
    }
}

/// Result returned by [`evaluate_with_depth_policy`] or [`recall_with_adaptive_depth`].
#[derive(Debug, Clone)]
pub struct DepthPolicyResult {
    pub mode: DepthPolicyMode,
    pub reason: ExpansionReason,
    /// Verbatim recall response JSON from the final call (never re-ranked or filtered).
    pub response: Value,
    /// Verbatim memories returned by the final call (never re-ranked or filtered).
    pub memories: Vec<Value>,
    pub initial_depth: usize,
    pub final_depth: usize,
    /// Number of recall engine calls performed (`1` normally, `2` if expanded once).
    pub recall_calls: usize,
    /// Number of expansion calls performed (`0` or `1`; strictly `<= HARD_MAX_EXPANSIONS`).
    pub expansions: usize,
    /// Sum of `limit` values requested across recall calls (`initial + expanded` if expanded).
    pub total_requested_depth: usize,
    /// Sum of hydrated memory rows returned across all recall calls.
    pub total_memories_fetched: usize,
    pub initial_returned_count: usize,
    pub final_returned_count: usize,
    pub initial_signals: Option<ConfidenceSignals>,
    pub expanded_signals: Option<ConfidenceSignals>,
    pub stability: Option<RankingStability>,
    pub recall_mode: String,
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "can"
            | "do"
            | "does"
            | "for"
            | "from"
            | "how"
            | "in"
            | "is"
            | "it"
            | "of"
            | "on"
            | "or"
            | "that"
            | "the"
            | "this"
            | "to"
            | "was"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "why"
            | "with"
    )
}

fn tokenize_query(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let lower = raw.trim_matches(|c| c == '_' || c == '-').to_lowercase();
        if lower.len() < 2 || is_stopword(&lower) {
            continue;
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}

fn candidate_lexical_score(q_tokens: &[String], memory: &Value) -> f64 {
    if q_tokens.is_empty() {
        return 0.0;
    }
    let text = memory["text"].as_str().unwrap_or("");
    let mut hay = String::with_capacity(text.len() + 32);
    hay.push_str(&text.to_lowercase());
    if let Some(tags) = memory["tags"].as_array() {
        for tag in tags {
            if let Some(t) = tag.as_str() {
                hay.push(' ');
                hay.push_str(&t.to_lowercase());
            }
        }
    }
    let hay_tokens: HashSet<String> = hay
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|s| s.trim_matches(|c| c == '_' || c == '-').to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let matched = q_tokens
        .iter()
        .filter(|tok| {
            hay_tokens.contains(tok.as_str())
                || hay_tokens.iter().any(|ht| {
                    ht.len() >= 4
                        && tok.len() >= 4
                        && (ht.starts_with(tok.as_str()) || tok.starts_with(ht.as_str()))
                })
        })
        .count();
    matched as f64 / q_tokens.len() as f64
}

fn extract_scores(query: &str, memories: &[Value]) -> (DepthSignalSource, Vec<f64>) {
    if memories.is_empty() {
        return (DepthSignalSource::None, Vec::new());
    }
    let dense: Vec<f64> = memories
        .iter()
        .filter_map(|m| m.get("dense_cosine").and_then(Value::as_f64))
        .filter(|v| v.is_finite())
        .collect();
    if dense.len() == memories.len() {
        return (DepthSignalSource::DenseCosine, dense);
    }
    let activation: Vec<f64> = memories
        .iter()
        .filter_map(|m| m.get("score").and_then(Value::as_f64))
        .filter(|v| v.is_finite())
        .collect();
    if activation.len() == memories.len() {
        return (DepthSignalSource::HybridActivation, activation);
    }
    let q_tokens = tokenize_query(query);
    let lex: Vec<f64> = memories
        .iter()
        .map(|m| candidate_lexical_score(&q_tokens, m))
        .collect();
    (DepthSignalSource::LexicalOverlapFallback, lex)
}

/// Compute observable confidence, top-2 margin, and rank-1 tie count without re-ranking.
#[must_use]
pub fn analyze_confidence(
    query: &str,
    memories: &[Value],
    cfg: &DepthPolicyConfig,
) -> ConfidenceSignals {
    let (signal_source, mut scores) = extract_scores(query, memories);
    if scores.is_empty() {
        return ConfidenceSignals {
            signal_source: DepthSignalSource::None,
            candidate_count: 0,
            top_score: 0.0,
            second_score: None,
            margin: 0.0,
            tie_count: 0,
            is_confident: false,
        };
    }
    // Sort a local copy of scalar scores only for top-1/top-2/tie diagnostics;
    // the caller's `memories` slice order is never altered.
    scores.sort_by(f64::total_cmp);
    scores.reverse();

    let top_score = scores[0];
    let second_score = scores.get(1).copied();
    let margin = match second_score {
        Some(second) => (top_score - second).max(0.0),
        None => top_score.max(0.0),
    };
    let tie_floor = top_score - cfg.tie_epsilon;
    let tie_count = scores.iter().skip(1).filter(|&&s| s >= tie_floor).count();
    let is_confident = top_score >= cfg.clear_top_threshold
        && margin >= cfg.clear_margin_threshold
        && tie_count == 0;

    ConfidenceSignals {
        signal_source,
        candidate_count: scores.len(),
        top_score,
        second_score,
        margin,
        tie_count,
        is_confident,
    }
}

fn memory_ids(memories: &[Value]) -> Vec<i64> {
    memories
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_i64))
        .collect()
}

/// Measure ranking stability between an initial fetch and its bounded expansion.
#[must_use]
pub fn compute_ranking_stability(initial: &[Value], expanded: &[Value]) -> RankingStability {
    let init_ids = memory_ids(initial);
    let exp_ids = memory_ids(expanded);
    let compared_k = init_ids.len().min(exp_ids.len());
    if compared_k == 0 {
        return RankingStability {
            compared_k: 0,
            exact_order_match: init_ids.is_empty() && exp_ids.is_empty(),
            top1_unchanged: init_ids.first() == exp_ids.first(),
            overlap_count: 0,
            overlap_ratio: 1.0,
            rank_displacements: 0,
            new_candidates_gained: exp_ids.len().saturating_sub(init_ids.len()),
            stable: init_ids.is_empty() && exp_ids.is_empty(),
        };
    }

    let exp_prefix: HashSet<i64> = exp_ids[..compared_k].iter().copied().collect();
    let overlap_count = init_ids[..compared_k]
        .iter()
        .filter(|id| exp_prefix.contains(id))
        .count();
    let rank_displacements = init_ids[..compared_k]
        .iter()
        .zip(&exp_ids[..compared_k])
        .filter(|(a, b)| a != b)
        .count();
    let exact_order_match = rank_displacements == 0;
    let top1_unchanged = init_ids[0] == exp_ids[0];
    let overlap_ratio = overlap_count as f64 / compared_k as f64;
    let stable = top1_unchanged && exact_order_match;

    RankingStability {
        compared_k,
        exact_order_match,
        top1_unchanged,
        overlap_count,
        overlap_ratio,
        rank_displacements,
        new_candidates_gained: exp_ids.len().saturating_sub(init_ids.len()),
        stable,
    }
}

fn decide_reason(
    initial_depth: usize,
    initial_len: usize,
    signals: &ConfidenceSignals,
    cfg: &DepthPolicyConfig,
) -> ExpansionReason {
    if initial_len == 0 {
        return ExpansionReason::EmptyInitial;
    }
    if signals.is_confident {
        return ExpansionReason::ClearConfidence;
    }
    if initial_len < initial_depth {
        return ExpansionReason::ShortfallInitial;
    }
    if cfg.max_expansions == 0
        || cfg.expanded_depth <= initial_depth
        || initial_depth >= cfg.max_depth
    {
        return ExpansionReason::CapConstrained;
    }
    if signals.tie_count > 0 {
        ExpansionReason::ExpandedTiedTop
    } else if signals.top_score < cfg.clear_top_threshold {
        ExpansionReason::ExpandedAmbiguousLowScore
    } else {
        ExpansionReason::ExpandedAmbiguousNarrowMargin
    }
}

/// Evaluate the depth policy using a caller-supplied fetch closure returning unchanged
/// recall JSON for a requested `limit`.
///
/// Guarantees:
/// - In [`DepthPolicyMode::FixedBaseline`], `fetch` is called exactly once with `cfg.fixed_depth`.
/// - In [`DepthPolicyMode::AdaptiveBounded`], `fetch` is called at most twice
///   (`expansions <= HARD_MAX_EXPANSIONS`), with depths strictly inside `[min_depth, max_depth]`.
/// - Returned `memories` and `response` are verbatim from the fetch closure; ranking is never altered.
pub fn evaluate_with_depth_policy<F>(
    query: &str,
    mode: DepthPolicyMode,
    cfg: &DepthPolicyConfig,
    mut fetch: F,
) -> Result<DepthPolicyResult>
where
    F: FnMut(usize) -> Result<Value>,
{
    cfg.validate()?;

    if mode == DepthPolicyMode::FixedBaseline {
        let depth = cfg.fixed_depth;
        let response = fetch(depth)?;
        let memories = response["memories"].as_array().cloned().unwrap_or_default();
        let recall_mode = response["mode"].as_str().unwrap_or("unknown").to_string();
        let count = memories.len();
        return Ok(DepthPolicyResult {
            mode,
            reason: ExpansionReason::ModeFixedBaseline,
            response,
            memories,
            initial_depth: depth,
            final_depth: depth,
            recall_calls: 1,
            expansions: 0,
            total_requested_depth: depth,
            total_memories_fetched: count,
            initial_returned_count: count,
            final_returned_count: count,
            initial_signals: None,
            expanded_signals: None,
            stability: None,
            recall_mode,
        });
    }

    let init_depth = cfg.initial_depth.clamp(cfg.min_depth, cfg.max_depth);
    let initial_response = fetch(init_depth)?;
    let initial_memories = initial_response["memories"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let initial_len = initial_memories.len();
    let initial_recall_mode = initial_response["mode"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();

    let initial_signals = analyze_confidence(query, &initial_memories, cfg);
    let reason = decide_reason(init_depth, initial_len, &initial_signals, cfg);

    if !reason.expanded() {
        return Ok(DepthPolicyResult {
            mode,
            reason,
            response: initial_response,
            memories: initial_memories,
            initial_depth: init_depth,
            final_depth: init_depth,
            recall_calls: 1,
            expansions: 0,
            total_requested_depth: init_depth,
            total_memories_fetched: initial_len,
            initial_returned_count: initial_len,
            final_returned_count: initial_len,
            initial_signals: Some(initial_signals),
            expanded_signals: None,
            stability: None,
            recall_mode: initial_recall_mode,
        });
    }

    // Strict single bounded expansion — never loop, never retry beyond HARD_MAX_EXPANSIONS.
    let exp_depth = cfg.expanded_depth.clamp(cfg.min_depth, cfg.max_depth);
    let expanded_response = fetch(exp_depth)?;
    let expanded_memories = expanded_response["memories"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let expanded_len = expanded_memories.len();
    let expanded_recall_mode = expanded_response["mode"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();

    let expanded_signals = analyze_confidence(query, &expanded_memories, cfg);
    let stability = compute_ranking_stability(&initial_memories, &expanded_memories);

    Ok(DepthPolicyResult {
        mode,
        reason,
        response: expanded_response,
        memories: expanded_memories,
        initial_depth: init_depth,
        final_depth: exp_depth,
        recall_calls: 2,
        expansions: HARD_MAX_EXPANSIONS,
        total_requested_depth: init_depth + exp_depth,
        total_memories_fetched: initial_len + expanded_len,
        initial_returned_count: initial_len,
        final_returned_count: expanded_len,
        initial_signals: Some(initial_signals),
        expanded_signals: Some(expanded_signals),
        stability: Some(stability),
        recall_mode: expanded_recall_mode,
    })
}

/// Run the opt-in adaptive depth policy against the real unchanged [`crate::recall`] engine.
#[allow(clippy::too_many_arguments)]
pub fn recall_with_adaptive_depth(
    c: &Connection,
    query: &str,
    project: Option<&str>,
    models: &[PathBuf],
    tags: &[String],
    mode: DepthPolicyMode,
    cfg: &DepthPolicyConfig,
) -> Result<DepthPolicyResult> {
    evaluate_with_depth_policy(query, mode, cfg, |depth| {
        crate::recall(c, query, project, depth, models, tags)
    })
}
