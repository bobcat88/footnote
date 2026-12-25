// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Opt-in calibrated abstention with at most one bounded rescue attempt (#746).
//!
//! Prototype module only: leaves shipped `recall`, `recall_with_config`, and
//! `recall_with_options` defaults completely untouched.
//!
//! Explicit non-overlap boundaries:
//! - **Closed `#78` (cross-encoder reranker / ADR 0006):** This module never loads or
//!   invokes an ONNX cross-encoder reranker. Calibration operates solely on observable
//!   recall outputs (`dense_cosine`, `score`, or transparent lexical-overlap fallback
//!   when models are absent), and bounded rescue performs at most one focused query
//!   pass over the unchanged recall engine (or a caller-supplied `FnOnce` rescue hook).
//! - **Closed `#671` (hook micro-prompt suppression):** Empty, punctuation-only, and
//!   short acknowledgement/control prompts (`<= 3` words with no code/path/symbol/issue
//!   signal) are already suppressed before recall in `src/hook/budget.rs`. This module
//!   marks them [`RescueEligibility::MicroQueryExcluded`] and never rescues them.

use anyhow::{Result, bail};
use rusqlite::Connection;
use rustc_hash::FxHashSet;
use serde_json::{Value, json};
use smallvec::SmallVec;
use std::path::PathBuf;

#[cfg(test)]
pub mod eval;

#[cfg(test)]
mod tests;

/// Hard upper bound on rescue attempts per recall call; a second rescue is prohibited.
pub const HARD_MAX_RESCUE_ATTEMPTS: usize = 1;

/// Default hard cap on candidates inspected during the single bounded rescue pass.
pub const DEFAULT_MAX_RESCUE_CANDIDATES: usize = 5;

/// Opt-in abstention mode leaving shipped baseline recall completely unchanged by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AbstentionMode {
    /// Pass-through unchanged `crate::recall` output with zero extra work or filtering.
    #[default]
    Baseline,
    /// Calibrate top-score + margin confidence and allow at most one bounded rescue
    /// in the uncertain band on non-micro queries only.
    CalibratedWithBoundedRescue,
}

impl AbstentionMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::CalibratedWithBoundedRescue => "calibrated_with_bounded_rescue",
        }
    }
}

/// Signal scale used to calibrate confidence for a recall response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfidenceSignalSource {
    /// Raw dense cosine similarity emitted by hybrid search (`dense_cosine`).
    DenseCosine,
    /// Hybrid activation score emitted by recall (`score`), when `dense_cosine` is absent.
    HybridActivation,
    /// Deterministic lexical coverage over returned candidate text/tags when `models`
    /// are absent or unavailable and recall emits `score: null`.
    LexicalOverlapFallback,
    /// No candidates were returned by baseline recall.
    None,
}

impl ConfidenceSignalSource {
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

/// Calibrated confidence band derived from top score and top-1 vs top-2 margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfidenceBand {
    /// High confidence: accept baseline hits immediately without rescue.
    High,
    /// Ambiguous band: eligible for at most one bounded rescue on non-micro queries.
    Uncertain,
    /// Low confidence: abstain immediately without spending rescue budget.
    Low,
}

impl ConfidenceBand {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Uncertain => "uncertain",
            Self::Low => "low",
        }
    }
}

/// Why bounded rescue was or was not permitted for a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescueEligibility {
    Eligible,
    ModeBaseline,
    EmptyCandidates,
    MicroQueryExcluded,
    NotUncertainHigh,
    NotUncertainLow,
    CapExhausted,
}

impl RescueEligibility {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eligible => "eligible",
            Self::ModeBaseline => "mode_baseline",
            Self::EmptyCandidates => "empty_candidates",
            Self::MicroQueryExcluded => "micro_query_excluded",
            Self::NotUncertainHigh => "not_uncertain_high",
            Self::NotUncertainLow => "not_uncertain_low",
            Self::CapExhausted => "cap_exhausted",
        }
    }
}

/// Outcome of the bounded rescue stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescueOutcome {
    NotAttempted,
    Succeeded,
    FailedAbstain,
    Unavailable,
    EmptyCandidates,
}

impl RescueOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            Self::Succeeded => "succeeded",
            Self::FailedAbstain => "failed_abstain",
            Self::Unavailable => "unavailable",
            Self::EmptyCandidates => "empty_candidates",
        }
    }
}

/// Frozen top-score + margin thresholds for one observable signal scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BandThresholds {
    /// Below this top score, abstain immediately (`Low`).
    pub low_top: f64,
    /// At or above this top score (with sufficient margin), accept immediately (`High`).
    pub high_top: f64,
    /// Minimum top-1 minus top-2 margin needed to classify a hit as `High` when `>= 2` hits exist.
    pub min_margin_for_high: f64,
    /// Weight applied to non-negative margin when forming `combined_score`.
    pub margin_weight: f64,
    /// Minimum top score required to accept a rescued candidate.
    pub rescue_accept_top: f64,
    /// Minimum combined score required to accept a rescued candidate.
    pub rescue_accept_confidence: f64,
}

impl BandThresholds {
    fn validate(&self, label: &str) -> Result<()> {
        for (name, val) in [
            ("low_top", self.low_top),
            ("high_top", self.high_top),
            ("min_margin_for_high", self.min_margin_for_high),
            ("margin_weight", self.margin_weight),
            ("rescue_accept_top", self.rescue_accept_top),
            ("rescue_accept_confidence", self.rescue_accept_confidence),
        ] {
            if !val.is_finite() {
                bail!("invalid {label}.{name}: must be finite, got {val}");
            }
        }
        if self.low_top > self.high_top {
            bail!(
                "invalid {label}: low_top ({}) must be <= high_top ({})",
                self.low_top,
                self.high_top
            );
        }
        if self.margin_weight < 0.0 || self.min_margin_for_high < 0.0 {
            bail!("invalid {label}: margin parameters must be non-negative");
        }
        Ok(())
    }
}

/// Frozen calibration and hard-cap configuration for [`AbstentionMode::CalibratedWithBoundedRescue`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalibrationConfig {
    /// Calibrated thresholds when `dense_cosine` is observable (aligned with ADR 0006 `0.65` floor).
    pub dense_cosine: BandThresholds,
    /// Calibrated thresholds when hybrid `score` is observable without `dense_cosine`.
    pub hybrid_activation: BandThresholds,
    /// Calibrated thresholds for transparent lexical-overlap fallback when models are absent.
    pub lexical_fallback: BandThresholds,
    /// Hard maximum number of candidates inspected in the rescue pass.
    pub max_rescue_candidates: usize,
    /// Hard maximum number of rescue attempts per call (must be `<= HARD_MAX_RESCUE_ATTEMPTS`).
    pub max_rescue_attempts: usize,
}

impl CalibrationConfig {
    /// Frozen baseline calibration rule fixed prior to held-out evaluation (#746).
    pub const DEFAULT: Self = Self {
        dense_cosine: BandThresholds {
            low_top: 0.45,
            high_top: 0.65,
            min_margin_for_high: 0.05,
            margin_weight: 0.25,
            rescue_accept_top: 0.60,
            rescue_accept_confidence: 0.62,
        },
        hybrid_activation: BandThresholds {
            low_top: 0.35,
            high_top: 0.75,
            min_margin_for_high: 0.08,
            margin_weight: 0.20,
            rescue_accept_top: 0.65,
            rescue_accept_confidence: 0.68,
        },
        lexical_fallback: BandThresholds {
            low_top: 0.30,
            high_top: 0.72,
            min_margin_for_high: 0.12,
            margin_weight: 0.25,
            rescue_accept_top: 0.62,
            rescue_accept_confidence: 0.65,
        },
        max_rescue_candidates: DEFAULT_MAX_RESCUE_CANDIDATES,
        max_rescue_attempts: HARD_MAX_RESCUE_ATTEMPTS,
    };

    /// Validate thresholds and hard caps before running calibration or rescue.
    pub fn validate(&self) -> Result<()> {
        self.dense_cosine.validate("dense_cosine")?;
        self.hybrid_activation.validate("hybrid_activation")?;
        self.lexical_fallback.validate("lexical_fallback")?;
        if self.max_rescue_candidates == 0 {
            bail!("max_rescue_candidates must be at least 1");
        }
        if self.max_rescue_attempts > HARD_MAX_RESCUE_ATTEMPTS {
            bail!(
                "max_rescue_attempts ({}) exceeds hard limit {HARD_MAX_RESCUE_ATTEMPTS}",
                self.max_rescue_attempts
            );
        }
        Ok(())
    }

    #[must_use]
    pub const fn thresholds_for(&self, source: ConfidenceSignalSource) -> &BandThresholds {
        match source {
            ConfidenceSignalSource::DenseCosine => &self.dense_cosine,
            ConfidenceSignalSource::HybridActivation => &self.hybrid_activation,
            ConfidenceSignalSource::LexicalOverlapFallback | ConfidenceSignalSource::None => {
                &self.lexical_fallback
            }
        }
    }

    /// Serialize frozen configuration fields for deterministic benchmark reports.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "dense_cosine": thresholds_json(&self.dense_cosine),
            "hybrid_activation": thresholds_json(&self.hybrid_activation),
            "lexical_fallback": thresholds_json(&self.lexical_fallback),
            "max_rescue_candidates": self.max_rescue_candidates,
            "max_rescue_attempts": self.max_rescue_attempts,
            "hard_max_rescue_attempts": HARD_MAX_RESCUE_ATTEMPTS,
        })
    }
}

impl Default for CalibrationConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

fn thresholds_json(t: &BandThresholds) -> Value {
    json!({
        "low_top": t.low_top,
        "high_top": t.high_top,
        "min_margin_for_high": t.min_margin_for_high,
        "margin_weight": t.margin_weight,
        "rescue_accept_top": t.rescue_accept_top,
        "rescue_accept_confidence": t.rescue_accept_confidence,
    })
}

/// Top-score + margin confidence estimate over observable recall scores.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfidenceEstimate {
    pub signal_source: ConfidenceSignalSource,
    pub top_score: f64,
    pub second_score: Option<f64>,
    pub margin: f64,
    pub combined_score: f64,
    pub band: ConfidenceBand,
    pub candidate_count: usize,
}

impl ConfidenceEstimate {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "signal_source": self.signal_source.as_str(),
            "top_score": round4(self.top_score),
            "second_score": self.second_score.map(round4),
            "margin": round4(self.margin),
            "combined_score": round4(self.combined_score),
            "band": self.band.as_str(),
            "candidate_count": self.candidate_count,
        })
    }
}

/// Result returned by a single bounded rescue attempt.
#[derive(Debug, Clone)]
pub enum RescueAttemptResult {
    Candidates {
        memories: Vec<Value>,
        recall_mode: String,
    },
    ModelUnavailable,
    Empty,
}

/// Full outcome of running [`recall_with_abstention`] or [`evaluate_with_rescue`].
#[derive(Debug, Clone)]
pub struct AbstentionResult {
    pub mode: AbstentionMode,
    pub baseline_memories: Vec<Value>,
    pub memories: Vec<Value>,
    pub abstained: bool,
    pub confidence: ConfidenceEstimate,
    pub rescue_confidence: Option<ConfidenceEstimate>,
    pub eligibility: RescueEligibility,
    pub rescue_outcome: RescueOutcome,
    pub rescue_attempts: usize,
    pub rescue_candidates_inspected: usize,
    pub max_rescue_attempts: usize,
    pub max_rescue_candidates: usize,
    pub rescue_query: Option<String>,
    pub recall_mode: String,
}

impl AbstentionResult {
    /// Deterministic JSON representation of the abstention decision and diagnostics.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "abstained": self.abstained,
            "baseline_count": self.baseline_memories.len(),
            "returned_count": self.memories.len(),
            "confidence": self.confidence.to_json(),
            "rescue_confidence": self.rescue_confidence.as_ref().map(ConfidenceEstimate::to_json),
            "eligibility": self.eligibility.as_str(),
            "rescue_outcome": self.rescue_outcome.as_str(),
            "rescue_attempts": self.rescue_attempts,
            "rescue_candidates_inspected": self.rescue_candidates_inspected,
            "max_rescue_attempts": self.max_rescue_attempts,
            "max_rescue_candidates": self.max_rescue_candidates,
            "rescue_query": self.rescue_query,
            "recall_mode": self.recall_mode,
        })
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn is_micro_ack_word(w: &str) -> bool {
    matches!(
        w,
        "ok" | "okay"
            | "k"
            | "kk"
            | "yes"
            | "yep"
            | "yeah"
            | "yup"
            | "no"
            | "nope"
            | "sure"
            | "thanks"
            | "thank"
            | "thx"
            | "ty"
            | "hi"
            | "hey"
            | "hello"
            | "bye"
            | "cool"
            | "great"
            | "nice"
            | "good"
            | "fine"
            | "done"
            | "go"
            | "ahead"
            | "continue"
            | "proceed"
            | "please"
            | "pls"
            | "you"
            | "oui"
            | "non"
            | "merci"
            | "salut"
            | "bonjour"
            | "oké"
            | "d'accord"
            | "dac"
            | "top"
            | "parfait"
            | "super"
            | "vas-y"
            | "continuez"
            | "tout"
            | "fais"
            | "le"
            | "la"
            | "les"
            | "c'est"
            | "bon"
            | "bien"
    )
}

fn has_camel_case(token: &str) -> bool {
    let mut saw_lower = false;
    for ch in token.chars() {
        if ch.is_lowercase() {
            saw_lower = true;
        } else if ch.is_uppercase() && saw_lower {
            return true;
        }
    }
    false
}

fn has_dotted_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.windows(3).any(|w| {
        w[1] == b'.'
            && (w[0].is_ascii_alphanumeric() || w[0] == b'_')
            && (w[2].is_ascii_alphanumeric() || w[2] == b'_')
    })
}

fn has_issue_ref(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes
        .windows(2)
        .any(|w| (w[0] == b'#' || w[0] == b'!') && w[1].is_ascii_digit())
}

/// Mirror of `#671` micro-prompt boundary strictly for rescue exclusion.
///
/// Empty, punctuation-only, and `<= 3`-word acknowledgement/control prompts with no
/// code, path, symbol, or issue signal return `true` so this prototype never overlaps
/// with hook-level micro-prompt suppression.
#[must_use]
pub fn is_micro_query(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || !trimmed.chars().any(char::is_alphanumeric) {
        return true;
    }
    if trimmed.contains('`')
        || trimmed.contains("::")
        || trimmed.contains('_')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || has_dotted_ident(trimmed)
        || has_issue_ref(trimmed)
    {
        return false;
    }
    let mut words: SmallVec<[&str; 3]> = SmallVec::new();
    let mut camel_case = false;
    for raw in trimmed.split_whitespace() {
        camel_case = camel_case || has_camel_case(raw);
        let w = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '-');
        if w.is_empty() {
            continue;
        }
        if words.len() == 3 {
            return false;
        }
        words.push(w);
    }
    if words.is_empty() {
        return true;
    }
    !camel_case && words.iter().all(|w| is_micro_ack_word(&w.to_lowercase()))
}

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "a" | "an"
            | "the"
            | "and"
            | "or"
            | "but"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "do"
            | "does"
            | "did"
            | "can"
            | "could"
            | "will"
            | "would"
            | "should"
            | "shall"
            | "may"
            | "might"
            | "must"
            | "have"
            | "has"
            | "had"
            | "of"
            | "in"
            | "on"
            | "at"
            | "to"
            | "for"
            | "with"
            | "by"
            | "from"
            | "as"
            | "into"
            | "about"
            | "between"
            | "what"
            | "which"
            | "who"
            | "where"
            | "when"
            | "why"
            | "how"
            | "this"
            | "that"
            | "these"
            | "those"
            | "it"
            | "its"
            | "our"
            | "your"
            | "my"
            | "we"
            | "you"
            | "they"
            | "i"
            | "me"
            | "us"
            | "them"
            | "any"
            | "some"
            | "all"
            | "not"
            | "no"
            | "if"
            | "then"
            | "than"
            | "so"
            | "up"
            | "out"
            | "use"
            | "used"
            | "using"
            | "uses"
            // Conversational framing words stripped only during query rewriting
            | "le"
            | "la"
            | "les"
            | "un"
            | "une"
            | "des"
            | "du"
            | "de"
            | "et"
            | "ou"
            | "est"
            | "sont"
            | "dans"
            | "sur"
            | "pour"
            | "par"
            | "avec"
            | "sans"
            | "que"
            | "qui"
            | "quoi"
            | "quel"
            | "quelle"
            | "quels"
            | "quelles"
            | "nous"
            | "vous"
            | "notre"
            | "votre"
            | "ce"
            | "cette"
            | "ces"
            | "mon"
            | "ma"
            | "mes"
            | "il"
            | "elle"
            | "ils"
            | "elles"
            | "ne"
            | "pas"
            | "en"
            | "au"
            | "aux"
            | "comment"
            | "pourquoi"
            | "quand"
            | "combien"
    )
}

fn is_framing_word(w: &str) -> bool {
    matches!(
        w,
        "quick"
            | "question"
            | "before"
            | "after"
            | "earlier"
            | "today"
            | "yesterday"
            | "please"
            | "remind"
            | "tell"
            | "check"
            | "confirm"
            | "verify"
            | "remember"
            | "talked"
            | "mentioned"
            | "wanted"
            | "looking"
            | "need"
            | "help"
            | "currently"
            | "actually"
            | "just"
            | "also"
            | "right"
            | "now"
            | "still"
            | "there"
            | "here"
            | "rapide"
            | "rappelle"
            | "rappeler"
            | "avant"
            | "apres"
            | "après"
            | "hier"
            | "merci"
            | "peux"
            | "pouvez"
            | "dire"
            | "verifier"
            | "vérifier"
            | "confirmer"
            | "concernant"
            | "moment"
            | "actuellement"
            | "besoin"
            | "toujours"
            | "encore"
            | "ship"
            | "launch"
            | "continue"
            | "continuing"
            | "moving"
            | "setting"
            | "working"
            | "debugging"
            | "investigating"
            | "reviewing"
    )
}

/// Append `s` to `buf`, lowercased as [`str::to_lowercase`] does and with French accents folded.
fn push_folded(buf: &mut String, s: &str) {
    if s.is_ascii() {
        let start = buf.len();
        buf.push_str(s);
        buf[start..].make_ascii_lowercase();
        return;
    }
    // Lowercase the whole string first: a final sigma depends on its neighbours.
    buf.extend(s.to_lowercase().chars().map(|ch| match ch {
        'à' | 'â' | 'ä' => 'a',
        'ç' => 'c',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'î' | 'ï' => 'i',
        'ô' | 'ö' => 'o',
        'ù' | 'û' | 'ü' => 'u',
        'ÿ' => 'y',
        other => other,
    }));
}

fn folded(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_folded(&mut out, s);
    out
}

fn is_content_token(tok: &str, drop_framing: bool) -> bool {
    tok.len() >= 2 && !is_stopword(tok) && !(drop_framing && is_framing_word(tok))
}

/// Content tokens of an already [`folded`] text, duplicates included.
fn content_tokens(folded: &str, drop_framing: bool) -> impl Iterator<Item = &str> {
    folded
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|raw| raw.trim_matches(['_', '-']))
        .filter(move |tok| is_content_token(tok, drop_framing))
}

/// [`content_tokens`], each snake_case or kebab-case one followed by its sub-tokens for partial overlap.
fn indexed_tokens(folded: &str, drop_framing: bool) -> impl Iterator<Item = &str> {
    content_tokens(folded, drop_framing).flat_map(move |tok| {
        let parts = tok
            .contains(['_', '-'])
            .then(|| tok.split(['_', '-']))
            .into_iter()
            .flatten()
            .filter(move |part| is_content_token(part, drop_framing));
        std::iter::once(tok).chain(parts)
    })
}

/// Keep the first occurrence of each token.
fn distinct<'a>(tokens: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = FxHashSet::default();
    tokens.filter(|tok| seen.insert(*tok)).collect()
}

fn tokens_match(query_tok: &str, cand_tok: &str) -> bool {
    if query_tok == cand_tok {
        return true;
    }
    if query_tok.chars().any(|c| c.is_ascii_digit()) || cand_tok.chars().any(|c| c.is_ascii_digit())
    {
        return false;
    }
    let min_len = query_tok.len().min(cand_tok.len());
    if min_len >= 5 {
        let prefix_len = query_tok
            .bytes()
            .zip(cand_tok.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        return prefix_len >= 5 && prefix_len + 3 >= query_tok.len().max(cand_tok.len());
    }
    false
}

/// Compute lexical token coverage of `query` against one returned memory JSON entry.
///
/// Only used as a transparent fallback when `dense_cosine` and `score` are absent
/// (for example, lexical-only recall with no embedding models loaded).
/// `hay` is scratch space reused across candidates.
fn lexical_candidate_score(query_tokens: &[&str], mem: &Value, hay: &mut String) -> f64 {
    if query_tokens.is_empty() {
        return 0.0;
    }
    hay.clear();
    push_folded(hay, mem["text"].as_str().unwrap_or(""));
    if let Some(tags) = mem["tags"].as_array() {
        for tag in tags.iter().filter_map(Value::as_str) {
            hay.push(' ');
            push_folded(hay, tag);
        }
    }
    let mut unmatched: SmallVec<[&str; 16]> = SmallVec::from_slice(query_tokens);
    for cand in indexed_tokens(hay, false) {
        unmatched.retain(|q| !tokens_match(q, cand));
        if unmatched.is_empty() {
            break;
        }
    }
    let technical = |toks: &[&str]| {
        toks.iter()
            .filter(|q| q.contains(|c: char| c == '_' || c == '-' || c.is_ascii_digit()))
            .count()
    };
    let matched = query_tokens.len() - unmatched.len();
    let total_technical = technical(query_tokens);
    let exact_technical = total_technical - technical(&unmatched);
    let base_cov = matched as f64 / query_tokens.len() as f64;
    // Penalize mismatches on explicit numeric/identifier terms to curb near-miss distractors.
    let tech_factor = if total_technical > 0 && exact_technical < total_technical {
        let ratio = exact_technical as f64 / total_technical as f64;
        0.55 + 0.45 * ratio
    } else {
        1.0
    };
    (base_cov * tech_factor).clamp(0.0, 1.0)
}

/// Build the single bounded rescue query by stripping conversational framing while
/// preserving every substantive technical, numeric, and identifier term.
#[must_use]
pub fn build_rescue_query(query: &str) -> String {
    let folded = folded(query);
    let terms = distinct(content_tokens(&folded, true));
    if terms.is_empty() {
        query.trim().to_string()
    } else {
        terms.join(" ")
    }
}

/// The finite number at `key` of every memory, or `None` at the first memory without one.
fn finite_scores(memories: &[Value], key: &str) -> Option<Vec<f64>> {
    memories
        .iter()
        .map(|m| m.get(key).and_then(Value::as_f64).filter(|v| v.is_finite()))
        .collect()
}

fn extract_observable_scores(
    query: &str,
    memories: &[Value],
) -> (ConfidenceSignalSource, Vec<f64>) {
    if memories.is_empty() {
        return (ConfidenceSignalSource::None, Vec::new());
    }
    if let Some(dense) = finite_scores(memories, "dense_cosine") {
        return (ConfidenceSignalSource::DenseCosine, dense);
    }
    if let Some(activation) = finite_scores(memories, "score") {
        return (ConfidenceSignalSource::HybridActivation, activation);
    }
    // Use framing-stripped content tokens so filler words don't distort overlap.
    let folded = folded(query);
    let mut q_tokens = distinct(indexed_tokens(&folded, true));
    if q_tokens.is_empty() {
        q_tokens = distinct(indexed_tokens(&folded, false));
    }
    let mut hay = String::new();
    let lex: Vec<f64> = memories
        .iter()
        .map(|m| lexical_candidate_score(&q_tokens, m, &mut hay))
        .collect();
    (ConfidenceSignalSource::LexicalOverlapFallback, lex)
}

/// Calibrate top-score + margin confidence over observable recall scores.
#[must_use]
pub fn calibrate_confidence(
    query: &str,
    memories: &[Value],
    cfg: &CalibrationConfig,
) -> ConfidenceEstimate {
    let (signal_source, mut scores) = extract_observable_scores(query, memories);
    if scores.is_empty() {
        return ConfidenceEstimate {
            signal_source: ConfidenceSignalSource::None,
            top_score: 0.0,
            second_score: None,
            margin: 0.0,
            combined_score: 0.0,
            band: ConfidenceBand::Low,
            candidate_count: 0,
        };
    }
    scores.sort_by(|a, b| b.total_cmp(a));
    let top_score = scores[0];
    let second_score = scores.get(1).copied();
    let margin = match second_score {
        Some(second) => (top_score - second).max(0.0),
        None => top_score.max(0.0),
    };
    let thresholds = cfg.thresholds_for(signal_source);
    let combined_score = top_score + thresholds.margin_weight * margin;
    let band = if top_score < thresholds.low_top {
        ConfidenceBand::Low
    } else if top_score >= thresholds.high_top
        && (second_score.is_none() || margin >= thresholds.min_margin_for_high)
    {
        ConfidenceBand::High
    } else {
        ConfidenceBand::Uncertain
    };
    ConfidenceEstimate {
        signal_source,
        top_score,
        second_score,
        margin,
        combined_score,
        band,
        candidate_count: memories.len(),
    }
}

/// Evaluate abstention and at most one bounded rescue using a caller-supplied `FnOnce` hook.
///
/// The `FnOnce` bound enforces at compile time that a second rescue attempt cannot execute,
/// matching the runtime `rescue_attempts <= cfg.max_rescue_attempts <= HARD_MAX_RESCUE_ATTEMPTS`
/// guard.
pub fn evaluate_with_rescue<F>(
    query: &str,
    baseline_output: &Value,
    mode: AbstentionMode,
    cfg: &CalibrationConfig,
    rescue_fn: F,
) -> Result<AbstentionResult>
where
    F: FnOnce(&str, usize) -> RescueAttemptResult,
{
    cfg.validate()?;
    let recall_mode = baseline_output["mode"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    let baseline_memories: Vec<Value> = baseline_output["memories"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let confidence = calibrate_confidence(query, &baseline_memories, cfg);

    if mode == AbstentionMode::Baseline {
        return Ok(AbstentionResult {
            mode,
            abstained: baseline_memories.is_empty(),
            memories: baseline_memories.clone(),
            baseline_memories,
            confidence,
            rescue_confidence: None,
            eligibility: RescueEligibility::ModeBaseline,
            rescue_outcome: RescueOutcome::NotAttempted,
            rescue_attempts: 0,
            rescue_candidates_inspected: 0,
            max_rescue_attempts: 0,
            max_rescue_candidates: 0,
            rescue_query: None,
            recall_mode,
        });
    }

    let eligibility = if is_micro_query(query) {
        RescueEligibility::MicroQueryExcluded
    } else if baseline_memories.is_empty() {
        RescueEligibility::EmptyCandidates
    } else if cfg.max_rescue_attempts == 0 {
        RescueEligibility::CapExhausted
    } else {
        match confidence.band {
            ConfidenceBand::High => RescueEligibility::NotUncertainHigh,
            ConfidenceBand::Low => RescueEligibility::NotUncertainLow,
            ConfidenceBand::Uncertain => RescueEligibility::Eligible,
        }
    };

    match eligibility {
        RescueEligibility::NotUncertainHigh => {
            return Ok(AbstentionResult {
                mode,
                abstained: false,
                memories: baseline_memories.clone(),
                baseline_memories,
                confidence,
                rescue_confidence: None,
                eligibility,
                rescue_outcome: RescueOutcome::NotAttempted,
                rescue_attempts: 0,
                rescue_candidates_inspected: 0,
                max_rescue_attempts: cfg.max_rescue_attempts,
                max_rescue_candidates: cfg.max_rescue_candidates,
                rescue_query: None,
                recall_mode,
            });
        }
        RescueEligibility::EmptyCandidates
        | RescueEligibility::MicroQueryExcluded
        | RescueEligibility::NotUncertainLow
        | RescueEligibility::CapExhausted
        | RescueEligibility::ModeBaseline => {
            return Ok(AbstentionResult {
                mode,
                abstained: true,
                memories: Vec::new(),
                baseline_memories,
                confidence,
                rescue_confidence: None,
                eligibility,
                rescue_outcome: RescueOutcome::NotAttempted,
                rescue_attempts: 0,
                rescue_candidates_inspected: 0,
                max_rescue_attempts: cfg.max_rescue_attempts,
                max_rescue_candidates: cfg.max_rescue_candidates,
                rescue_query: None,
                recall_mode,
            });
        }
        RescueEligibility::Eligible => {}
    }

    // Strictly enforce at most one bounded rescue attempt.
    let rescue_query = build_rescue_query(query);
    let mut rescue_attempts = 0usize;
    let attempt = if rescue_attempts < cfg.max_rescue_attempts {
        rescue_attempts += 1;
        rescue_fn(&rescue_query, cfg.max_rescue_candidates)
    } else {
        RescueAttemptResult::Empty
    };
    debug_assert!(rescue_attempts <= HARD_MAX_RESCUE_ATTEMPTS);

    match attempt {
        RescueAttemptResult::ModelUnavailable => Ok(AbstentionResult {
            mode,
            abstained: true,
            memories: Vec::new(),
            baseline_memories,
            confidence,
            rescue_confidence: None,
            eligibility,
            rescue_outcome: RescueOutcome::Unavailable,
            rescue_attempts,
            rescue_candidates_inspected: 0,
            max_rescue_attempts: cfg.max_rescue_attempts,
            max_rescue_candidates: cfg.max_rescue_candidates,
            rescue_query: Some(rescue_query),
            recall_mode,
        }),
        RescueAttemptResult::Empty => Ok(AbstentionResult {
            mode,
            abstained: true,
            memories: Vec::new(),
            baseline_memories,
            confidence,
            rescue_confidence: None,
            eligibility,
            rescue_outcome: RescueOutcome::EmptyCandidates,
            rescue_attempts,
            rescue_candidates_inspected: 0,
            max_rescue_attempts: cfg.max_rescue_attempts,
            max_rescue_candidates: cfg.max_rescue_candidates,
            rescue_query: Some(rescue_query),
            recall_mode,
        }),
        RescueAttemptResult::Candidates {
            memories: raw_candidates,
            recall_mode: rescue_recall_mode,
        } => {
            let bounded: Vec<Value> = raw_candidates
                .into_iter()
                .take(cfg.max_rescue_candidates)
                .collect();
            let inspected = bounded.len();
            if bounded.is_empty() {
                return Ok(AbstentionResult {
                    mode,
                    abstained: true,
                    memories: Vec::new(),
                    baseline_memories,
                    confidence,
                    rescue_confidence: None,
                    eligibility,
                    rescue_outcome: RescueOutcome::EmptyCandidates,
                    rescue_attempts,
                    rescue_candidates_inspected: 0,
                    max_rescue_attempts: cfg.max_rescue_attempts,
                    max_rescue_candidates: cfg.max_rescue_candidates,
                    rescue_query: Some(rescue_query),
                    recall_mode: rescue_recall_mode,
                });
            }
            let rescue_est = calibrate_confidence(&rescue_query, &bounded, cfg);
            let thresholds = cfg.thresholds_for(rescue_est.signal_source);
            let accepted = rescue_est.top_score >= thresholds.rescue_accept_top
                && rescue_est.combined_score >= thresholds.rescue_accept_confidence;
            if accepted {
                Ok(AbstentionResult {
                    mode,
                    abstained: false,
                    memories: bounded,
                    baseline_memories,
                    confidence,
                    rescue_confidence: Some(rescue_est),
                    eligibility,
                    rescue_outcome: RescueOutcome::Succeeded,
                    rescue_attempts,
                    rescue_candidates_inspected: inspected,
                    max_rescue_attempts: cfg.max_rescue_attempts,
                    max_rescue_candidates: cfg.max_rescue_candidates,
                    rescue_query: Some(rescue_query),
                    recall_mode: rescue_recall_mode,
                })
            } else {
                Ok(AbstentionResult {
                    mode,
                    abstained: true,
                    memories: Vec::new(),
                    baseline_memories,
                    confidence,
                    rescue_confidence: Some(rescue_est),
                    eligibility,
                    rescue_outcome: RescueOutcome::FailedAbstain,
                    rescue_attempts,
                    rescue_candidates_inspected: inspected,
                    max_rescue_attempts: cfg.max_rescue_attempts,
                    max_rescue_candidates: cfg.max_rescue_candidates,
                    rescue_query: Some(rescue_query),
                    recall_mode: rescue_recall_mode,
                })
            }
        }
    }
}

/// Run unchanged [`crate::recall`] and apply opt-in calibrated abstention with at most
/// one bounded rescue attempt against the same unchanged recall engine.
#[allow(clippy::too_many_arguments)]
pub fn recall_with_abstention(
    c: &Connection,
    query: &str,
    project: Option<&str>,
    limit: usize,
    models: &[PathBuf],
    tags: &[String],
    mode: AbstentionMode,
    cfg: &CalibrationConfig,
) -> Result<AbstentionResult> {
    cfg.validate()?;
    let baseline = crate::recall(c, query, project, limit, models, tags)?;
    evaluate_with_rescue(query, &baseline, mode, cfg, |rescue_q, cap| {
        let rescue_limit = limit.min(cap).max(1);
        match crate::recall(c, rescue_q, project, rescue_limit, models, tags) {
            Ok(mut out) => {
                let memories = match out["memories"].take() {
                    Value::Array(memories) => memories,
                    _ => Vec::new(),
                };
                let r_mode = match out["mode"].take() {
                    Value::String(mode) => mode,
                    _ => "unknown".to_string(),
                };
                if memories.is_empty() {
                    RescueAttemptResult::Empty
                } else {
                    RescueAttemptResult::Candidates {
                        memories,
                        recall_mode: r_mode,
                    }
                }
            }
            Err(_) => RescueAttemptResult::ModelUnavailable,
        }
    })
}

#[cfg(test)]
mod lexical_tests {
    use super::*;

    #[test]
    fn tokens_are_folded_split_and_distinct() {
        let folded = folded("Déjà the snake_case snake ΟΔΟΣ quick");
        assert_eq!(
            distinct(indexed_tokens(&folded, true)),
            ["deja", "snake_case", "snake", "case", "οδος"]
        );
        assert_eq!(
            distinct(content_tokens(&folded, false)),
            ["deja", "snake_case", "snake", "οδος", "quick"]
        );
    }

    #[test]
    fn missing_technical_terms_lower_the_score() {
        let score = |query: &[&str], text: &str, tags: &[&str]| {
            lexical_candidate_score(
                query,
                &json!({"text": text, "tags": tags}),
                &mut "stale".to_string(),
            )
        };
        assert_eq!(score(&["worker", "port_42"], "Workers", &["PORT_42"]), 1.0);
        assert_eq!(score(&["worker", "port_42"], "worker", &[]), 0.5 * 0.55);
        assert_eq!(score(&["stale"], "", &[]), 0.0);
    }
}
