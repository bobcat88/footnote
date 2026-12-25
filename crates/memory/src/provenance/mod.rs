// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Non-destructive critical-condition extraction and source provenance (#744).
//!
//! Prototype module only: does not mutate source memory text and is not wired
//! into default `remember` / `recall` / `pack` paths.

use anyhow::{Result, bail};
use footnote_core::hash;
use serde_json::{Value, json};

#[cfg(test)]
pub mod eval;

#[cfg(test)]
mod tests;

/// Category of a critical condition extracted from a memory source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConditionKind {
    ApprovalRequirement,
    Negation,
    ThresholdOrNumber,
    Exception,
    DateOrDeadline,
    Identifier,
}

impl ConditionKind {
    /// All condition categories in canonical evaluation order.
    pub const ALL: [Self; 6] = [
        Self::ApprovalRequirement,
        Self::Negation,
        Self::ThresholdOrNumber,
        Self::Exception,
        Self::DateOrDeadline,
        Self::Identifier,
    ];

    /// Stable snake_case identifier used in JSON reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApprovalRequirement => "approval_requirement",
            Self::Negation => "negation",
            Self::ThresholdOrNumber => "threshold_or_number",
            Self::Exception => "exception",
            Self::DateOrDeadline => "date_or_deadline",
            Self::Identifier => "identifier",
        }
    }

    /// Compact tag used in provenance-annotated renderings.
    #[must_use]
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::ApprovalRequirement => "appr",
            Self::Negation => "neg",
            Self::ThresholdOrNumber => "num",
            Self::Exception => "exc",
            Self::DateOrDeadline => "date",
            Self::Identifier => "id",
        }
    }

    /// Priority when choosing which conditions to retain under tight budgets.
    #[must_use]
    const fn render_priority(self) -> u8 {
        match self {
            Self::Exception => 0,
            Self::Negation => 1,
            Self::ApprovalRequirement => 2,
            Self::DateOrDeadline => 3,
            Self::ThresholdOrNumber => 4,
            Self::Identifier => 5,
        }
    }
}

/// Immutable byte-offset provenance pointer back into a memory source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenanceSpan {
    pub source_id: i64,
    pub byte_start: usize,
    pub byte_end: usize,
    pub source_sha256: String,
}

impl ProvenanceSpan {
    /// Serialize this span as JSON without mutating any source record.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "source_id": self.source_id,
            "byte_start": self.byte_start,
            "byte_end": self.byte_end,
            "source_sha256": self.source_sha256,
        })
    }
}

/// A critical condition extracted non-destructively alongside its source span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriticalCondition {
    pub kind: ConditionKind,
    pub text: String,
    pub span: ProvenanceSpan,
}

impl CriticalCondition {
    /// Serialize this condition as JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "text": self.text,
            "span": self.span.to_json(),
        })
    }
}

/// Result of rendering a memory snippet with provenance-backed condition preservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenanceRender {
    pub source_id: i64,
    pub source_sha256: String,
    pub rendered: String,
    pub truncated: bool,
    pub preserved_conditions: Vec<CriticalCondition>,
    pub omitted_conditions: usize,
    pub baseline_dropped_conditions: usize,
}

/// Retrieve the exact source excerpt referenced by `span`.
///
/// Fails closed if `source_sha256` does not match the lowercase SHA-256 of
/// `source_text`, if the byte range is reversed or out of bounds, or if either
/// endpoint splits a UTF-8 code point.
pub fn retrieve_source_excerpt<'a>(source_text: &'a str, span: &ProvenanceSpan) -> Result<&'a str> {
    let actual_sha = hash(source_text.as_bytes());
    if span.source_sha256.len() != actual_sha.len() || span.source_sha256 != actual_sha {
        bail!(
            "provenance hash mismatch for source {}: expected {}, got {}",
            span.source_id,
            span.source_sha256,
            actual_sha
        );
    }
    if span.byte_start > span.byte_end {
        bail!(
            "provenance span reversed for source {}: {}..{}",
            span.source_id,
            span.byte_start,
            span.byte_end
        );
    }
    if span.byte_end > source_text.len() {
        bail!(
            "provenance span out of bounds for source {}: {}..{} (len {})",
            span.source_id,
            span.byte_start,
            span.byte_end,
            source_text.len()
        );
    }
    if !source_text.is_char_boundary(span.byte_start)
        || !source_text.is_char_boundary(span.byte_end)
    {
        bail!(
            "provenance span splits a UTF-8 character boundary for source {}: {}..{}",
            span.source_id,
            span.byte_start,
            span.byte_end
        );
    }
    source_text
        .get(span.byte_start..span.byte_end)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "provenance span could not slice source {}: {}..{}",
                span.source_id,
                span.byte_start,
                span.byte_end
            )
        })
}

/// Unchanged naive head truncation baseline used for paired comparisons.
#[must_use]
pub fn baseline_truncate(source_text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if source_text.chars().count() <= max_chars {
        return source_text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = source_text.chars().take(keep).collect();
    out.push('…');
    out
}

/// Extract deterministic critical conditions from `source_text` without modifying it.
#[must_use]
pub fn extract_conditions(source_id: i64, source_text: &str) -> Vec<CriticalCondition> {
    if source_text.is_empty() {
        return Vec::new();
    }
    let source_sha256 = hash(source_text.as_bytes());
    extract_conditions_with_sha(source_id, source_text, &source_sha256)
}

fn extract_conditions_with_sha(
    source_id: i64,
    source_text: &str,
    source_sha256: &str,
) -> Vec<CriticalCondition> {
    if source_text.is_empty() {
        return Vec::new();
    }
    let folded = FoldedText::new(source_text);
    let mut candidates: Vec<(ConditionKind, usize, usize)> = Vec::new();

    extract_dates_and_deadlines(&folded, &mut candidates);
    extract_identifiers(&folded, &mut candidates);
    extract_thresholds(&folded, &mut candidates);
    extract_approvals(&folded, &mut candidates);
    extract_exceptions(&folded, &mut candidates);
    extract_negations(&folded, &mut candidates);

    let resolved = resolve_candidates(source_text, candidates);
    let mut out = Vec::with_capacity(resolved.len());
    for (kind, byte_start, byte_end) in resolved {
        if let Some(excerpt) = source_text.get(byte_start..byte_end) {
            out.push(CriticalCondition {
                kind,
                text: excerpt.to_string(),
                span: ProvenanceSpan {
                    source_id,
                    byte_start,
                    byte_end,
                    source_sha256: source_sha256.to_string(),
                },
            });
        }
    }
    out
}

/// Returns whether condition `c`'s full source byte span lies inside `&source_text[..keep_byte_end]`.
fn condition_in_prefix(keep_byte_end: usize, c: &CriticalCondition) -> bool {
    c.span.byte_end <= keep_byte_end
}

/// Render `source_text` within `max_chars`, preserving extracted critical conditions
/// alongside provenance byte pointers when truncation would clip them.
#[must_use]
pub fn render_with_provenance(
    source_id: i64,
    source_text: &str,
    max_chars: usize,
) -> ProvenanceRender {
    let source_sha256 = hash(source_text.as_bytes());
    let all_conditions = extract_conditions_with_sha(source_id, source_text, &source_sha256);

    if max_chars == 0 {
        let baseline_dropped_conditions = all_conditions.len();
        return ProvenanceRender {
            source_id,
            source_sha256,
            rendered: String::new(),
            truncated: !source_text.is_empty(),
            preserved_conditions: Vec::new(),
            omitted_conditions: all_conditions.len(),
            baseline_dropped_conditions,
        };
    }

    // Walk at most `max_chars + 1` characters once: skip `baseline_truncate` entirely on untruncated
    // inputs and reuse `char_ends` for zero-allocation prefix slicing in the fixed-point loop.
    let mut char_ends: Vec<usize> = Vec::with_capacity(max_chars.min(source_text.len()) + 1);
    for (byte_idx, ch) in source_text.char_indices() {
        char_ends.push(byte_idx + ch.len_utf8());
        if char_ends.len() > max_chars {
            break;
        }
    }

    if char_ends.len() <= max_chars {
        return ProvenanceRender {
            source_id,
            source_sha256,
            rendered: source_text.to_string(),
            truncated: false,
            preserved_conditions: all_conditions,
            omitted_conditions: 0,
            baseline_dropped_conditions: 0,
        };
    }

    let keep_end_for = |k: usize| -> usize { if k <= 1 { 0 } else { char_ends[k - 2] } };

    let baseline_keep_end = keep_end_for(max_chars);
    let baseline_dropped_conditions = all_conditions
        .iter()
        .filter(|c| !condition_in_prefix(baseline_keep_end, c))
        .count();

    let sha8 = &source_sha256[..source_sha256.len().min(8)];
    let header = format!("\n[prov #{source_id} {sha8}] ");

    // Fixed-point selection: keep shortening the head snippet if adding the
    // provenance footer clips any earlier condition from the visible prefix.
    let mut prefix_chars = max_chars.saturating_sub(header.chars().count());
    let mut chosen_indices: Vec<usize> = Vec::new();
    let mut footer = String::new();

    for _ in 0..4 {
        let keep_end = keep_end_for(prefix_chars);
        let mut at_risk: Vec<usize> = all_conditions
            .iter()
            .enumerate()
            .filter(|(_, c)| !condition_in_prefix(keep_end, c))
            .map(|(idx, _)| idx)
            .collect();

        if at_risk.is_empty() {
            // No condition was clipped by this prefix; no footer needed.
            chosen_indices.clear();
            footer.clear();
            break;
        }

        // Preserve higher-severity conditions first when budget is tight.
        at_risk.sort_by_key(|&idx| {
            let c = &all_conditions[idx];
            (c.kind.render_priority(), c.span.byte_start, c.span.byte_end)
        });

        let footer_budget = if max_chars > 40 {
            max_chars.saturating_sub(24)
        } else {
            max_chars
        };
        let (built_footer, kept) =
            build_provenance_footer(&header, &all_conditions, &at_risk, footer_budget);
        let new_prefix_chars = max_chars.saturating_sub(built_footer.chars().count());
        let settled =
            new_prefix_chars == prefix_chars && built_footer == footer && kept == chosen_indices;
        prefix_chars = new_prefix_chars;
        footer = built_footer;
        chosen_indices = kept;
        if settled {
            break;
        }
    }

    let keep_end = keep_end_for(prefix_chars);
    let has_ellipsis = prefix_chars > 0;
    let mut rendered = String::with_capacity(
        keep_end + if has_ellipsis { '…'.len_utf8() } else { 0 } + footer.len(),
    );
    if has_ellipsis {
        rendered.push_str(&source_text[..keep_end]);
        rendered.push('…');
    }
    rendered.push_str(&footer);

    // Defensive cap: never exceed `max_chars` characters.
    let mut capped = false;
    if rendered.chars().count() > max_chars {
        rendered = rendered.chars().take(max_chars).collect();
        capped = true;
    }

    let prefix_byte_len = keep_end;
    let preserved_conditions: Vec<CriticalCondition> = all_conditions
        .iter()
        .enumerate()
        .filter(|(idx, c)| {
            !capped && (c.span.byte_end <= prefix_byte_len || chosen_indices.contains(idx))
        })
        .map(|(_, c)| c.clone())
        .collect();
    let omitted_conditions = all_conditions
        .len()
        .saturating_sub(preserved_conditions.len());

    ProvenanceRender {
        source_id,
        source_sha256,
        rendered,
        truncated: true,
        preserved_conditions,
        omitted_conditions,
        baseline_dropped_conditions,
    }
}

fn build_provenance_footer(
    header: &str,
    conditions: &[CriticalCondition],
    ordered_indices: &[usize],
    budget_chars: usize,
) -> (String, Vec<usize>) {
    let header_len = header.chars().count();
    if header_len >= budget_chars {
        return (String::new(), Vec::new());
    }
    let mut out = String::from(header);
    let mut used = header_len;
    let mut kept = Vec::new();
    for &idx in ordered_indices {
        let Some(cond) = conditions.get(idx) else {
            continue;
        };
        let sep = if kept.is_empty() { "" } else { "; " };
        let entry = format!(
            "{sep}{}@{}..{}:\"{}\"",
            cond.kind.short_tag(),
            cond.span.byte_start,
            cond.span.byte_end,
            cond.text
        );
        let entry_len = entry.chars().count();
        if used + entry_len <= budget_chars {
            out.push_str(&entry);
            used += entry_len;
            kept.push(idx);
        }
    }
    if kept.is_empty() {
        (String::new(), Vec::new())
    } else {
        (out, kept)
    }
}

enum FoldedBuf {
    /// Pure-ASCII fast path: 1 byte/char, zero offset-table allocations (`byte_start == idx`, `byte_end == idx + 1`).
    Ascii(Vec<u8>),
    Unicode {
        chars: Vec<char>,
        orig_starts: Vec<usize>,
        orig_ends: Vec<usize>,
    },
}

/// Lowercased + accent-folded view of `source_text` keeping exact original UTF-8 byte offsets.
struct FoldedText<'a> {
    orig: &'a str,
    buf: FoldedBuf,
}

impl<'a> FoldedText<'a> {
    fn new(orig: &'a str) -> Self {
        if orig.is_ascii() {
            let mut bytes = Vec::with_capacity(orig.len());
            for &b in orig.as_bytes() {
                bytes.push(b.to_ascii_lowercase());
            }
            return Self {
                orig,
                buf: FoldedBuf::Ascii(bytes),
            };
        }
        let mut chars = Vec::with_capacity(orig.len());
        let mut orig_starts = Vec::with_capacity(orig.len());
        let mut orig_ends = Vec::with_capacity(orig.len());
        for (start, ch) in orig.char_indices() {
            let end = start + ch.len_utf8();
            for lc in ch.to_lowercase() {
                chars.push(fold_accent(lc));
                orig_starts.push(start);
                orig_ends.push(end);
            }
        }
        Self {
            orig,
            buf: FoldedBuf::Unicode {
                chars,
                orig_starts,
                orig_ends,
            },
        }
    }

    #[cfg(test)]
    fn is_ascii_fast_path(&self) -> bool {
        matches!(self.buf, FoldedBuf::Ascii(_))
    }

    #[inline]
    fn len(&self) -> usize {
        match &self.buf {
            FoldedBuf::Ascii(b) => b.len(),
            FoldedBuf::Unicode { chars, .. } => chars.len(),
        }
    }

    #[inline]
    fn char_at(&self, idx: usize) -> char {
        match &self.buf {
            FoldedBuf::Ascii(b) => b[idx] as char,
            FoldedBuf::Unicode { chars, .. } => chars[idx],
        }
    }

    #[inline]
    fn get(&self, idx: usize) -> Option<char> {
        match &self.buf {
            FoldedBuf::Ascii(b) => b.get(idx).map(|&c| c as char),
            FoldedBuf::Unicode { chars, .. } => chars.get(idx).copied(),
        }
    }

    #[inline]
    fn orig_byte_start(&self, idx: usize) -> Option<usize> {
        match &self.buf {
            FoldedBuf::Ascii(b) => (idx < b.len()).then_some(idx),
            FoldedBuf::Unicode { orig_starts, .. } => orig_starts.get(idx).copied(),
        }
    }

    fn byte_span(&self, char_start: usize, char_end: usize) -> Option<(usize, usize)> {
        if char_start >= char_end || char_end > self.len() {
            return None;
        }
        match &self.buf {
            FoldedBuf::Ascii(_) => Some((char_start, char_end)),
            FoldedBuf::Unicode {
                orig_starts,
                orig_ends,
                ..
            } => {
                let byte_start = *orig_starts.get(char_start)?;
                let byte_end = *orig_ends.get(char_end - 1)?;
                if byte_start < byte_end
                    && self.orig.is_char_boundary(byte_start)
                    && self.orig.is_char_boundary(byte_end)
                {
                    Some((byte_start, byte_end))
                } else {
                    None
                }
            }
        }
    }

    fn orig_slice(&self, char_start: usize, char_end: usize) -> Option<&'a str> {
        let (b0, b1) = self.byte_span(char_start, char_end)?;
        self.orig.get(b0..b1)
    }

    #[inline]
    fn is_word_boundary_left(&self, idx: usize) -> bool {
        if idx == 0 {
            return true;
        }
        self.get(idx - 1).is_none_or(|c| !is_word_char(c))
    }

    #[inline]
    fn is_word_boundary_right(&self, idx: usize) -> bool {
        if idx >= self.len() {
            return true;
        }
        self.get(idx).is_none_or(|c| !is_word_char(c))
    }

    fn starts_with_phrase(&self, idx: usize, phrase: &str) -> Option<usize> {
        let mut cursor = idx;
        let n = self.len();
        match &self.buf {
            FoldedBuf::Ascii(bytes) => {
                if !phrase.is_ascii() {
                    return None;
                }
                for &target in phrase.as_bytes() {
                    if target == b' ' {
                        let before = cursor;
                        while cursor < n && bytes[cursor].is_ascii_whitespace() {
                            cursor += 1;
                        }
                        if cursor == before {
                            return None;
                        }
                    } else {
                        let actual = *bytes.get(cursor)?;
                        if actual != target {
                            return None;
                        }
                        cursor += 1;
                    }
                }
            }
            FoldedBuf::Unicode { chars, .. } => {
                for target in phrase.chars() {
                    if target == ' ' {
                        let before = cursor;
                        while cursor < n && chars[cursor].is_whitespace() {
                            cursor += 1;
                        }
                        if cursor == before {
                            return None;
                        }
                    } else {
                        let actual = *chars.get(cursor)?;
                        if actual != target {
                            return None;
                        }
                        cursor += 1;
                    }
                }
            }
        }
        Some(cursor)
    }

    /// Match `phrase` at `idx` assuming the caller already checked `self.is_word_boundary_left(idx)`.
    #[inline]
    fn match_phrase_at_wb(&self, idx: usize, phrase: &str) -> Option<usize> {
        let end = self.starts_with_phrase(idx, phrase)?;
        if !self.is_word_boundary_right(end) {
            return None;
        }
        Some(end)
    }

    fn next_word(&self, start: usize) -> Option<(usize, usize)> {
        let mut i = start;
        let n = self.len();
        while i < n && self.char_at(i).is_whitespace() {
            i += 1;
        }
        if i >= n {
            return None;
        }
        let w_start = i;
        while i < n && is_word_char(self.char_at(i)) {
            i += 1;
        }
        if i == w_start {
            None
        } else {
            Some((w_start, i))
        }
    }

    fn equals_ascii_word(&self, start: usize, end: usize, word: &str) -> bool {
        if end.saturating_sub(start) != word.len() {
            return false;
        }
        match &self.buf {
            FoldedBuf::Ascii(bytes) => &bytes[start..end] == word.as_bytes(),
            FoldedBuf::Unicode { chars, .. } => chars[start..end]
                .iter()
                .zip(word.chars())
                .all(|(a, b)| *a == b),
        }
    }

    fn word_matches_any(&self, start: usize, end: usize, words: &[&str]) -> bool {
        words.iter().any(|w| self.equals_ascii_word(start, end, w))
    }

    fn scan_phrases_indexed(
        &self,
        lookup: fn(char) -> &'static [&'static str],
        kind: ConditionKind,
        out: &mut Vec<(ConditionKind, usize, usize)>,
    ) {
        let n = self.len();
        let mut i = 0;
        while i < n {
            if !self.is_word_boundary_left(i) {
                i += 1;
                continue;
            }
            let candidates = lookup(self.char_at(i));
            if candidates.is_empty() {
                i += 1;
                continue;
            }
            let mut matched: Option<usize> = None;
            for phrase in candidates {
                if let Some(end) = self.match_phrase_at_wb(i, phrase) {
                    matched = match matched {
                        Some(prev) if prev >= end => Some(prev),
                        _ => Some(end),
                    };
                }
            }
            if let Some(end) = matched {
                if let Some((b0, b1)) = self.byte_span(i, end) {
                    out.push((kind, b0, b1));
                }
                i = end;
            } else {
                i += 1;
            }
        }
    }

    fn is_iso_date_at(&self, idx: usize) -> bool {
        if idx + 10 > self.len() {
            return false;
        }
        let digits = [0, 1, 2, 3, 5, 6, 8, 9];
        if !digits
            .iter()
            .all(|&p| self.char_at(idx + p).is_ascii_digit())
        {
            return false;
        }
        if self.char_at(idx + 4) != '-' || self.char_at(idx + 7) != '-' {
            return false;
        }
        let month =
            (self.char_at(idx + 5) as u8 - b'0') * 10 + (self.char_at(idx + 6) as u8 - b'0');
        let day = (self.char_at(idx + 8) as u8 - b'0') * 10 + (self.char_at(idx + 9) as u8 - b'0');
        (1..=12).contains(&month) && (1..=31).contains(&day)
    }

    fn parse_quarter_year(&self, idx: usize) -> Option<usize> {
        let n = self.len();
        if idx + 7 > n {
            return None;
        }
        if self.char_at(idx) != 'q' || !matches!(self.char_at(idx + 1), '1' | '2' | '3' | '4') {
            return None;
        }
        let mut j = idx + 2;
        while j < n && self.char_at(j).is_whitespace() {
            j += 1;
        }
        if j + 4 > n {
            return None;
        }
        if (j..j + 4).all(|k| self.char_at(k).is_ascii_digit()) {
            Some(j + 4)
        } else {
            None
        }
    }

    fn consume_digits(&self, idx: usize) -> Option<usize> {
        let n = self.len();
        let mut j = idx;
        while j < n && self.char_at(j).is_ascii_digit() {
            j += 1;
        }
        if j > idx { Some(j) } else { None }
    }

    fn parse_number(&self, idx: usize) -> Option<usize> {
        let mut j = self.consume_digits(idx)?;
        if matches!(self.get(j), Some('.' | ','))
            && self.get(j + 1).is_some_and(|c| c.is_ascii_digit())
        {
            j = self.consume_digits(j + 1)?;
        }
        Some(j)
    }

    fn parse_semver(&self, idx: usize) -> Option<usize> {
        let n = self.len();
        let mut j = idx;
        let has_v = if self.get(j) == Some('v') {
            j += 1;
            true
        } else {
            false
        };
        let d1_end = self.consume_digits(j)?;
        if self.get(d1_end) != Some('.') {
            return None;
        }
        let d2_end = self.consume_digits(d1_end + 1)?;
        let mut end = d2_end;
        if self.get(d2_end) == Some('.') {
            end = self.consume_digits(d2_end + 1)?;
        } else if !has_v {
            // Require 3 components when there is no leading `v`.
            return None;
        }
        // Optional prerelease suffix like `-rc.15` or `-alpha.1`.
        if self.get(end) == Some('-') {
            let mut k = end + 1;
            while k < n {
                let c = self.char_at(k);
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    k += 1;
                } else {
                    break;
                }
            }
            if k > end + 1 {
                let last = self.char_at(k - 1);
                if last != '.' && last != '-' {
                    end = k;
                }
            }
        }
        // Do not match `v1.2.3.4` as semver.
        if self.get(end) == Some('.') && self.get(end + 1).is_some_and(|c| c.is_ascii_digit()) {
            return None;
        }
        Some(end)
    }

    fn parse_relative_path(&self, idx: usize) -> Option<usize> {
        if idx > 0 {
            let prev = self.char_at(idx - 1);
            if prev.is_alphanumeric() || prev == '_' || prev == '/' || prev == ':' || prev == '.' {
                return None;
            }
        }
        let first = self.get(idx)?;
        if !(first.is_ascii_alphanumeric() || first == '_' || first == '.') {
            return None;
        }
        // Do not start on URL schemes (`http://`, `https://`, `file://`).
        let n = self.len();
        let mut j = idx;
        let mut slashes = 0usize;
        while j < n && is_path_char(self.char_at(j)) {
            if self.char_at(j) == '/' {
                if j + 1 < n && self.char_at(j + 1) == '/' {
                    return None;
                }
                if j == idx || self.char_at(j - 1) == ':' {
                    return None;
                }
                slashes += 1;
            }
            j += 1;
        }
        if slashes == 0 {
            return None;
        }
        // Trim trailing punctuation like `.` or `,`.
        while j > idx && matches!(self.char_at(j - 1), '.' | '/') {
            if self.char_at(j - 1) == '/' {
                slashes = slashes.saturating_sub(1);
            }
            j -= 1;
        }
        if slashes == 0 || j <= idx {
            return None;
        }
        // Reject if immediately followed by `://` (URL scheme) or `/` continuation.
        if self.get(j) == Some(':') && self.get(j + 1) == Some('/') {
            return None;
        }
        let last_slash = (idx..j).rfind(|&p| self.char_at(p) == '/')?;
        let tail_start = last_slash + 1;
        if tail_start >= j {
            return None;
        }
        let has_ext = (tail_start..j)
            .rfind(|&p| self.char_at(p) == '.')
            .is_some_and(|dot| {
                let ext_start = dot + 1;
                let ext_len = j - ext_start;
                dot > tail_start
                    && ext_len > 0
                    && ext_len <= 6
                    && (ext_start..j).all(|p| self.char_at(p).is_ascii_alphanumeric())
            });
        if has_ext || slashes >= 2 {
            Some(j)
        } else {
            None
        }
    }

    fn match_comparator(&self, idx: usize) -> Option<usize> {
        let ch = self.get(idx)?;
        match ch {
            '≤' | '≥' => Some(idx + 1),
            '<' | '>' => {
                if self.get(idx + 1) == Some('=') {
                    Some(idx + 2)
                } else {
                    Some(idx + 1)
                }
            }
            '!' | '=' => {
                if self.get(idx + 1) == Some('=') {
                    Some(idx + 2)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

fn fold_accent(ch: char) -> char {
    match ch {
        'à' | 'â' | 'ä' | 'á' | 'ã' | 'å' => 'a',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ò' | 'ó' | 'ô' | 'ö' | 'õ' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'ç' => 'c',
        'ñ' => 'n',
        '’' | '‘' => '\'',
        '‑' | '–' => '-',
        'µ' => 'μ',
        _ => ch,
    }
}

#[inline]
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn lead_ins_for(first: char) -> &'static [&'static str] {
    match first {
        'a' => &[
            "after",
            "avant le",
            "avant",
            "apres le",
            "apres",
            "a compter du",
        ],
        'b' => &["before", "by"],
        'd' => &[
            "due by",
            "deadline:",
            "deadline",
            "due",
            "d'ici le",
            "d'ici",
            "depuis le",
            "date limite:",
            "date limite",
        ],
        'e' => &[
            "expires",
            "expiry",
            "effective",
            "echeance:",
            "echeance",
            "expire le",
        ],
        'j' => &["jusqu'au", "jusqu'a"],
        'n' => &["no later than"],
        's' => &["since"],
        'u' => &["until"],
        _ => &[],
    }
}

fn named_deadlines_for(first: char) -> &'static [&'static str] {
    match first {
        'd' => &["deadline: eod", "deadline eod"],
        'e' => &["end of day", "end of week", "end of month"],
        'f' => &["fin de journee", "fin de semaine", "fin de mois"],
        _ => &[],
    }
}

fn extract_dates_and_deadlines(
    folded: &FoldedText<'_>,
    out: &mut Vec<(ConditionKind, usize, usize)>,
) {
    let n = folded.len();
    let mut i = 0;
    while i < n {
        if !folded.is_word_boundary_left(i) {
            i += 1;
            continue;
        }
        let ch = folded.char_at(i);
        // Lead-in followed by ISO date or quarter.
        let mut matched_span: Option<(usize, usize)> = None;
        for lead in lead_ins_for(ch) {
            if let Some(after_lead) = folded.match_phrase_at_wb(i, lead) {
                let mut j = after_lead;
                while j < n && (folded.char_at(j).is_whitespace() || folded.char_at(j) == ':') {
                    j += 1;
                }
                if folded.is_iso_date_at(j) && folded.is_word_boundary_right(j + 10) {
                    let end = j + 10;
                    matched_span = match matched_span {
                        Some((_, prev_end)) if prev_end >= end => matched_span,
                        _ => Some((i, end)),
                    };
                } else if let Some(q_end) = folded.parse_quarter_year(j)
                    && folded.is_word_boundary_right(q_end)
                {
                    matched_span = match matched_span {
                        Some((_, prev_end)) if prev_end >= q_end => matched_span,
                        _ => Some((i, q_end)),
                    };
                }
            }
        }
        if let Some((s, e)) = matched_span {
            if let Some((b0, b1)) = folded.byte_span(s, e) {
                out.push((ConditionKind::DateOrDeadline, b0, b1));
            }
            i = e;
            continue;
        }

        // Bare ISO date.
        if ch.is_ascii_digit() && folded.is_iso_date_at(i) && folded.is_word_boundary_right(i + 10)
        {
            if let Some((b0, b1)) = folded.byte_span(i, i + 10) {
                out.push((ConditionKind::DateOrDeadline, b0, b1));
            }
            i += 10;
            continue;
        }

        i += 1;
    }

    folded.scan_phrases_indexed(named_deadlines_for, ConditionKind::DateOrDeadline, out);
}

fn extract_identifiers(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    let n = folded.len();
    let mut i = 0;

    while i < n {
        let ch = folded.char_at(i);
        // Issue/MR refs: `#123`, `!45`
        if matches!(ch, '#' | '!') {
            let left_ok = i == 0 || {
                let prev = folded.char_at(i - 1);
                !is_word_char(prev) && prev != '/' && prev != '\\' && prev != '#'
            };
            if left_ok && i + 1 < n && folded.char_at(i + 1).is_ascii_digit() {
                let mut j = i + 1;
                while j < n && folded.char_at(j).is_ascii_digit() {
                    j += 1;
                }
                if folded.is_word_boundary_right(j) {
                    if let Some((b0, b1)) = folded.byte_span(i, j) {
                        out.push((ConditionKind::Identifier, b0, b1));
                    }
                    i = j;
                    continue;
                }
            }
        }

        let wb_left = folded.is_word_boundary_left(i);
        // Semver tags: `v1.2.3`, `v0.32.0-rc.1`, or `1.2.3`
        if wb_left
            && (ch == 'v' || ch.is_ascii_digit())
            && let Some(end) = folded.parse_semver(i)
            && folded.is_word_boundary_right(end)
        {
            if let Some((b0, b1)) = folded.byte_span(i, end) {
                out.push((ConditionKind::Identifier, b0, b1));
            }
            i = end;
            continue;
        }

        // Relative file paths (skip URLs like `https://...`).
        if let Some(end) = folded.parse_relative_path(i) {
            if let Some((b0, b1)) = folded.byte_span(i, end) {
                out.push((ConditionKind::Identifier, b0, b1));
            }
            i = end;
            continue;
        }

        // `UPPER_SNAKE` constants / env vars (checked on original casing!).
        if wb_left
            && ch.is_ascii_lowercase()
            && let Some(orig_slice_start) = folded.orig_byte_start(i)
            && let Some(orig_ch) = folded
                .orig
                .get(orig_slice_start..)
                .and_then(|s| s.chars().next())
            && orig_ch.is_ascii_uppercase()
        {
            let mut j = i;
            while j < n {
                let c = folded.char_at(j);
                if c.is_ascii_alphanumeric() || c == '_' {
                    j += 1;
                } else {
                    break;
                }
            }
            if folded.is_word_boundary_right(j)
                && let Some(tok) = folded.orig_slice(i, j)
                && is_upper_snake_identifier(tok)
            {
                if let Some((b0, b1)) = folded.byte_span(i, j) {
                    out.push((ConditionKind::Identifier, b0, b1));
                }
                i = j;
                continue;
            }
        }

        i += 1;
    }
}

fn is_upper_snake_identifier(tok: &str) -> bool {
    if tok.len() < 4 || !tok.contains('_') {
        return false;
    }
    let mut upper_count = 0usize;
    let mut has_lower = false;
    for ch in tok.chars() {
        if ch.is_ascii_uppercase() {
            upper_count += 1;
        } else if ch.is_ascii_lowercase() {
            has_lower = true;
            break;
        } else if !(ch.is_ascii_digit() || ch == '_') {
            return false;
        }
    }
    !has_lower && upper_count >= 2 && !tok.ends_with('_')
}

fn is_path_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')
}

fn verbal_prefixes_for(first: char) -> &'static [&'static str] {
    match first {
        'a' => &["at most", "at least", "au moins", "au plus"],
        'c' => &["cap of"],
        'd' => &["dans les", "depasse"],
        'e' => &["exceeds", "exceed"],
        'f' => &["fewer than"],
        'i' => &["inferieur a"],
        'j' => &["jusqu'a"],
        'l' => &["less than", "limit of", "limite de"],
        'm' => &[
            "more than",
            "maximum of",
            "maximum",
            "minimum of",
            "minimum",
            "max",
            "min",
            "moins de",
        ],
        'n' => &["no more than", "no less than"],
        'o' => &["over"],
        'p' => &["plus de", "plafond de"],
        's' => &["superieur a", "sous"],
        'u' => &["up to", "under"],
        'w' => &["within"],
        _ => &[],
    }
}

fn units_for(first: char) -> &'static [&'static str] {
    match first {
        'a' => &["attempt", "attempts"],
        'b' => &["bytes", "bps", "batch", "batches", "b"],
        'c' => &[
            "char",
            "chars",
            "caractere",
            "caracteres",
            "core",
            "cores",
            "cpu",
            "cpus",
            "conn",
            "conns",
            "connection",
            "connections",
            "connexion",
            "connexions",
        ],
        'd' => &["day", "days"],
        'g' => &["gib", "gb", "go", "ghz"],
        'h' => &["hr", "hrs", "hour", "hours", "heure", "heures", "hz", "h"],
        'i' => &["item", "items"],
        'j' => &["jour", "jours"],
        'k' => &["kib", "kb", "ko", "khz"],
        'l' => &["ligne", "lignes"],
        'm' => &[
            "mib", "mb", "mo", "ms", "min", "mins", "minute", "minutes", "mhz",
        ],
        'n' => &["ns", "node", "nodes"],
        'o' => &["octets"],
        'p' => &["pp", "port", "ports"],
        'q' => &["qps"],
        'r' => &["req/s", "rps", "retry", "retries", "row", "rows"],
        's' => &[
            "sec", "secs", "second", "seconds", "seconde", "secondes", "semaine", "semaines",
            "shard", "shards", "slot", "slots", "s",
        ],
        't' => &[
            "tib",
            "tb",
            "to",
            "tentative",
            "tentatives",
            "thread",
            "threads",
            "token",
            "tokens",
        ],
        'u' => &["us"],
        'w' => &["week", "weeks", "worker", "workers"],
        'μ' => &["μs"],
        _ => &[],
    }
}

fn extract_thresholds(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    let n = folded.len();
    let mut i = 0;

    while i < n {
        // 1. Symbolic comparator + number (+ optional unit): `<= 500 ms`, `>= 95%`
        if let Some(cmp_end) = folded.match_comparator(i) {
            let mut j = cmp_end;
            while j < n && folded.char_at(j).is_whitespace() {
                j += 1;
            }
            if let Some(num_end) = folded.parse_number(j) {
                let end = extend_with_unit(folded, num_end);
                if let Some((b0, b1)) = folded.byte_span(i, end) {
                    out.push((ConditionKind::ThresholdOrNumber, b0, b1));
                }
                i = end;
                continue;
            }
        }

        if !folded.is_word_boundary_left(i) {
            i += 1;
            continue;
        }

        let ch = folded.char_at(i);
        // 2. Verbal comparator + number (+ optional unit): `at most 3`, `au moins 2 retries`
        let mut verbal_hit: Option<usize> = None;
        for prefix in verbal_prefixes_for(ch) {
            if let Some(after_p) = folded.match_phrase_at_wb(i, prefix) {
                let mut j = after_p;
                while j < n && folded.char_at(j).is_whitespace() {
                    j += 1;
                }
                if let Some(num_end) = folded.parse_number(j)
                    && folded.is_word_boundary_right(num_end)
                {
                    let end = extend_with_unit(folded, num_end);
                    verbal_hit = match verbal_hit {
                        Some(prev) if prev >= end => Some(prev),
                        _ => Some(end),
                    };
                }
            }
        }
        if let Some(end) = verbal_hit {
            if let Some((b0, b1)) = folded.byte_span(i, end) {
                out.push((ConditionKind::ThresholdOrNumber, b0, b1));
            }
            i = end;
            continue;
        }

        // 3. Number + unit (`16 GiB`, `3 retries`, `95%`, `500 ms`)
        if ch.is_ascii_digit()
            && !matches!(
                i.checked_sub(1).and_then(|p| folded.get(p)),
                Some('#' | '!' | '-' | '.')
            )
            && let Some(num_end) = folded.parse_number(i)
        {
            let with_unit = extend_with_unit(folded, num_end);
            if with_unit > num_end {
                if let Some((b0, b1)) = folded.byte_span(i, with_unit) {
                    out.push((ConditionKind::ThresholdOrNumber, b0, b1));
                }
                i = with_unit;
                continue;
            }
        }

        i += 1;
    }
}

fn extend_with_unit(folded: &FoldedText<'_>, num_end: usize) -> usize {
    let n = folded.len();
    if folded.get(num_end) == Some('%') {
        return num_end + 1;
    }
    let mut j = num_end;
    while j < n && folded.char_at(j).is_whitespace() {
        j += 1;
    }
    let Some(first) = folded.get(j) else {
        return num_end;
    };
    if first == '%' {
        return j + 1;
    }
    let candidates = units_for(first);
    if candidates.is_empty() {
        return num_end;
    }
    if j == num_end {
        // Attached unit like `500ms` or `16GiB`.
        for unit in candidates {
            if let Some(end) = folded.starts_with_phrase(j, unit)
                && folded.is_word_boundary_right(end)
            {
                return end;
            }
        }
        return num_end;
    }
    // Space-separated unit: only match units with exact right boundary.
    let mut best = num_end;
    for unit in candidates {
        if let Some(end) = folded.starts_with_phrase(j, unit)
            && folded.is_word_boundary_right(end)
            && end > best
        {
            best = end;
        }
    }
    best
}

fn approval_phrases_for(first: char) -> &'static [&'static str] {
    match first {
        'a' => &[
            "approval required",
            "approval from",
            "approbation obligatoire",
            "approbation requise",
            "approbation prealable",
            "approbation explicite",
            "approbation humaine",
            "approbation ecrite",
            "accord obligatoire",
            "accord requis",
            "accord prealable",
            "accord explicite",
            "accord de",
            "accord du",
            "aval de",
            "aval du",
        ],
        'd' => &[
            "doit etre approuve",
            "doit etre approuvee",
            "doit etre valide",
            "doit etre validee",
        ],
        'e' => &["explicit approval", "explicit sign-off"],
        'f' => &["feu vert de", "feu vert du"],
        'h' => &["human approval"],
        'm' => &[
            "must be reviewed and approved",
            "must be approved",
            "must approve",
            "manual approval",
            "manager approval",
        ],
        'n' => &[
            "needs approval",
            "need approval",
            "needs sign-off",
            "necessite l'approbation",
            "necessite une approbation",
            "necessite la validation",
            "necessite une validation",
        ],
        'o' => &["owner approval", "owner sign-off"],
        'p' => &["pending approval"],
        'r' => &[
            "requires explicit approval",
            "require explicit approval",
            "requires written approval",
            "require written approval",
            "requires manual approval",
            "require manual approval",
            "requires human approval",
            "require human approval",
            "requires approval",
            "require approval",
            "required approval",
            "requires sign-off",
            "require sign-off",
        ],
        's' => &[
            "security approval",
            "sign-off",
            "sign off",
            "signed off",
            "soumis a validation",
            "soumis a approbation",
        ],
        'u' => &["user approval"],
        'v' => &[
            "validation requise",
            "validation obligatoire",
            "validation prealable",
        ],
        'w' => &["written approval"],
        _ => &[],
    }
}

fn extract_approvals(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    folded.scan_phrases_indexed(
        approval_phrases_for,
        ConditionKind::ApprovalRequirement,
        out,
    );
}

fn exception_phrases_for(first: char) -> &'static [&'static str] {
    match first {
        'a' => &[
            "as long as",
            "a moins que",
            "a moins qu'",
            "a moins d'",
            "a moins de",
            "a condition que",
            "a condition de",
        ],
        'c' => &["conditional on", "contingent on"],
        'e' => &[
            "except when",
            "except if",
            "except for",
            "except",
            "en dehors de",
            "excepte",
        ],
        'h' => &["hormis"],
        'i' => &["in case of", "in the event of"],
        'o' => &[
            "only when",
            "only if",
            "only after",
            "only before",
            "only with",
            "only under",
            "on condition that",
            "other than",
        ],
        'p' => &["provided that"],
        's' => &[
            "save for",
            "subject to",
            "sauf si",
            "sauf pour",
            "sauf en cas",
            "sauf",
            "seulement si",
            "seulement quand",
            "seulement lorsque",
            "sous reserve de",
            "sous reserve que",
        ],
        't' => &["tant que"],
        'u' => &[
            "unless",
            "uniquement si",
            "uniquement quand",
            "uniquement lorsque",
            "uniquement apres",
            "uniquement avant",
            "uniquement avec",
        ],
        _ => &[],
    }
}

fn extract_exceptions(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    folded.scan_phrases_indexed(exception_phrases_for, ConditionKind::Exception, out);
}

fn negation_phrases_for(first: char) -> &'static [&'static str] {
    match first {
        'c' => &["cannot", "can't"],
        'd' => &["do not", "don't", "does not", "doesn't", "disallowed"],
        'e' => &["except no"],
        'f' => &["forbidden to", "forbidden"],
        'i' => &[
            "interdit de",
            "interdiction de",
            "interdit",
            "impossible de",
        ],
        'm' => &["must not", "mustn't"],
        'n' => &[
            "never",
            "not allowed",
            "not permitted",
            "ne jamais",
            "ne pas",
            "ne doit pas",
            "ne faut pas",
            "ne peut pas",
            "ne peux pas",
            "n'est pas autorise",
            "n'est pas autorisee",
        ],
        'p' => &["prohibited from", "prohibited"],
        'r' => &["refuse to"],
        's' => &["shall not", "should not", "shouldn't"],
        _ => &[],
    }
}

fn extract_negations(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    const BENIGN_AFTER_WITHOUT: &[&str] = &[
        "error", "errors", "issue", "issues", "problem", "problems", "delay", "doubt", "fail",
        "failing", "warning", "warnings", "change", "changes", "trouble",
    ];
    const BENIGN_AFTER_SANS: &[&str] = &[
        "erreur",
        "erreurs",
        "probleme",
        "problemes",
        "delai",
        "doute",
        "souci",
        "faille",
        "avertissement",
        "changement",
        "peine",
        "hesiter",
    ];

    folded.scan_phrases_indexed(negation_phrases_for, ConditionKind::Negation, out);

    // Match `ne <1..=2 words> jamais|pas` for split French negations like `ne push jamais`,
    // plus `without <noun>` / `sans <nom>` excluding benign idioms.
    let n = folded.len();
    let mut i = 0;
    while i < n {
        if !folded.is_word_boundary_left(i) {
            i += 1;
            continue;
        }
        match folded.char_at(i) {
            'n' => {
                if let Some(after_ne) = folded.match_phrase_at_wb(i, "ne")
                    && let Some((w1_s, w1_e)) = folded.next_word(after_ne)
                {
                    if folded.word_matches_any(w1_s, w1_e, &["jamais", "pas"]) {
                        if let Some((b0, b1)) = folded.byte_span(i, w1_e) {
                            out.push((ConditionKind::Negation, b0, b1));
                        }
                        i = w1_e;
                        continue;
                    }
                    if let Some((w2_s, w2_e)) = folded.next_word(w1_e)
                        && folded.word_matches_any(w2_s, w2_e, &["jamais", "pas"])
                        && !folded.word_matches_any(w1_s, w1_e, &["change", "pose"])
                    {
                        if let Some((b0, b1)) = folded.byte_span(i, w2_e) {
                            out.push((ConditionKind::Negation, b0, b1));
                        }
                        i = w2_e;
                        continue;
                    }
                }
            }
            'w' => {
                if let Some(after_w) = folded.match_phrase_at_wb(i, "without")
                    && let Some((ws, we)) = folded.next_word(after_w)
                    && !folded.word_matches_any(ws, we, BENIGN_AFTER_WITHOUT)
                {
                    if let Some((b0, b1)) = folded.byte_span(i, we) {
                        out.push((ConditionKind::Negation, b0, b1));
                    }
                    i = we;
                    continue;
                }
            }
            's' => {
                if let Some(after_s) = folded.match_phrase_at_wb(i, "sans")
                    && let Some((ws, we)) = folded.next_word(after_s)
                    && !folded.word_matches_any(ws, we, BENIGN_AFTER_SANS)
                {
                    if let Some((b0, b1)) = folded.byte_span(i, we) {
                        out.push((ConditionKind::Negation, b0, b1));
                    }
                    i = we;
                    continue;
                }
            }
            _ => {}
        }

        i += 1;
    }
}

fn candidate_precedence(kind: ConditionKind) -> u8 {
    match kind {
        ConditionKind::DateOrDeadline => 0,
        ConditionKind::Identifier => 1,
        ConditionKind::ThresholdOrNumber => 2,
        ConditionKind::ApprovalRequirement => 3,
        ConditionKind::Exception => 4,
        ConditionKind::Negation => 5,
    }
}

fn resolve_candidates(
    source_text: &str,
    mut candidates: Vec<(ConditionKind, usize, usize)>,
) -> Vec<(ConditionKind, usize, usize)> {
    // Discard invalid or empty ranges defensively.
    candidates.retain(|&(_, s, e)| {
        s < e
            && e <= source_text.len()
            && source_text.is_char_boundary(s)
            && source_text.is_char_boundary(e)
    });

    // Prefer longer exact matches first, then higher-precedence categories for ties.
    candidates
        .sort_by_key(|&(kind, s, e)| (std::cmp::Reverse(e - s), candidate_precedence(kind), s));

    let mut accepted: Vec<(ConditionKind, usize, usize)> = Vec::new();
    for cand in candidates {
        let overlaps = accepted
            .iter()
            .any(|&(_, as_, ae)| cand.1 < ae && as_ < cand.2);
        if !overlaps {
            accepted.push(cand);
        }
    }

    accepted.sort_by_key(|&(kind, s, e)| (s, e, kind));
    accepted
}

#[cfg(test)]
mod span_tests {
    use super::*;

    #[test]
    fn condition_in_prefix_uses_byte_span_not_substring() {
        let source = "Ref #123 nevertheless keeps latency >= 50 ms; repeat #12 never >= 5.";
        let conds = extract_conditions(1, source);
        let tail_id = conds
            .iter()
            .find(|c| c.kind == ConditionKind::Identifier && c.text == "#12")
            .expect("tail #12 extracted");
        let tail_neg = conds
            .iter()
            .find(|c| c.kind == ConditionKind::Negation && c.text == "never")
            .expect("tail never extracted");
        let tail_thr = conds
            .iter()
            .find(|c| c.kind == ConditionKind::ThresholdOrNumber && c.text == ">= 5")
            .expect("tail >= 5 extracted");

        // Prefix ends right after ">= 50 ms" — contains "#12", "never", and ">= 5" as substrings,
        // yet none of the tail conditions' byte spans lie within the prefix.
        let prefix_len = "Ref #123 nevertheless keeps latency >= 50 ms".len();
        assert!(!condition_in_prefix(prefix_len, tail_id));
        assert!(!condition_in_prefix(prefix_len, tail_neg));
        assert!(!condition_in_prefix(prefix_len, tail_thr));

        // Exact boundary: byte_end == prefix_len counts as visible; byte_end - 1 does not.
        assert!(condition_in_prefix(tail_id.span.byte_end, tail_id));
        assert!(!condition_in_prefix(tail_id.span.byte_end - 1, tail_id));
    }

    #[test]
    fn render_counts_clipped_substring_collisions_as_dropped_or_omitted() {
        // Long enough prefix containing "#123", "nevertheless", and ">= 50" while clipping the
        // tail conditions "#12", "never", and ">= 5" when rendered at a tight cap.
        let source = "See #123 nevertheless keep p99 >= 50 ms while staging stays calm and healthy before rollout; also check #12 never >= 5.";
        let max_chars = 65;
        let rendered = render_with_provenance(869, source, max_chars);
        assert!(rendered.truncated);
        assert!(rendered.rendered.chars().count() <= max_chars);

        // Baseline keeps only the prefix containing "#123", "nevertheless", ">= 50",
        // so all 3 clipped tail conditions must be counted as dropped by the baseline.
        let baseline_prefix_len = source
            .char_indices()
            .nth(max_chars - 1)
            .map_or(source.len(), |(idx, _)| idx);
        let all = extract_conditions(869, source);
        let expected_baseline_dropped = all
            .iter()
            .filter(|c| c.span.byte_end > baseline_prefix_len)
            .count();
        assert!(expected_baseline_dropped >= 3, "got {all:?}");
        assert_eq!(
            rendered.baseline_dropped_conditions,
            expected_baseline_dropped
        );

        // Tight cap where the footer cannot hold all 3 tail conditions: omitted_conditions must
        // reflect actual missing spans rather than substring hits on "#123"/"nevertheless"/">= 50".
        let tail_start = source.find("#12 never").expect("tail marker present");
        let missing_in_footer = all
            .iter()
            .filter(|c| {
                c.span.byte_start >= tail_start
                    && !rendered
                        .rendered
                        .contains(&format!("@{}..{}:", c.span.byte_start, c.span.byte_end))
            })
            .count();
        assert!(
            missing_in_footer >= 1,
            "expected at least one clipped tail condition omitted from footer: {}",
            rendered.rendered
        );
        assert_eq!(
            rendered.preserved_conditions.len() + rendered.omitted_conditions,
            all.len()
        );
        for c in all.iter().filter(|c| c.span.byte_start >= tail_start) {
            let in_footer = rendered
                .rendered
                .contains(&format!("@{}..{}:", c.span.byte_start, c.span.byte_end));
            let in_preserved = rendered
                .preserved_conditions
                .iter()
                .any(|p| p.span == c.span);
            assert_eq!(
                in_preserved, in_footer,
                "condition {:?} preserved={in_preserved} != in_footer={in_footer} (rendered={:?})",
                c, rendered.rendered
            );
        }
    }
}
