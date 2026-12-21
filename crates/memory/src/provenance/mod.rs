// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Non-destructive critical-condition extraction and source provenance (#744).
//!
//! Prototype module only: does not mutate source memory text and is not wired
//! into default `remember` / `recall` / `pack` paths.

use anyhow::{Result, bail};
use footnote_core::hash;
use serde_json::{Value, json};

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
                    source_sha256: source_sha256.clone(),
                },
            });
        }
    }
    out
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
    let all_conditions = extract_conditions(source_id, source_text);
    let baseline = baseline_truncate(source_text, max_chars);
    let baseline_dropped_conditions = all_conditions
        .iter()
        .filter(|c| !baseline.contains(c.text.as_str()))
        .count();

    if max_chars == 0 {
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

    if source_text.chars().count() <= max_chars {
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

    let sha8: String = source_sha256.chars().take(8).collect();
    let header = format!("\n[prov #{source_id} {sha8}] ");

    // Fixed-point selection: keep shortening the head snippet if adding the
    // provenance footer clips any earlier condition from the visible prefix.
    let mut prefix_chars = max_chars.saturating_sub(header.chars().count());
    let mut chosen_indices: Vec<usize> = Vec::new();
    let mut footer = String::new();

    for _ in 0..4 {
        let prefix = baseline_truncate(source_text, prefix_chars);
        let mut at_risk: Vec<usize> = all_conditions
            .iter()
            .enumerate()
            .filter(|(_, c)| !prefix.contains(c.text.as_str()))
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

    let prefix = baseline_truncate(source_text, prefix_chars);
    let mut rendered = String::with_capacity(prefix.len() + footer.len());
    rendered.push_str(&prefix);
    rendered.push_str(&footer);

    // Defensive cap: never exceed `max_chars` characters.
    if rendered.chars().count() > max_chars {
        rendered = rendered.chars().take(max_chars).collect();
    }

    let preserved_conditions: Vec<CriticalCondition> = all_conditions
        .iter()
        .filter(|c| rendered.contains(c.text.as_str()))
        .cloned()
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

/// Lowercased + accent-folded view of `source_text` keeping exact original UTF-8 byte offsets.
struct FoldedText<'a> {
    orig: &'a str,
    chars: Vec<char>,
    orig_starts: Vec<usize>,
    orig_ends: Vec<usize>,
}

impl<'a> FoldedText<'a> {
    fn new(orig: &'a str) -> Self {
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
            chars,
            orig_starts,
            orig_ends,
        }
    }

    fn len(&self) -> usize {
        self.chars.len()
    }

    fn byte_span(&self, char_start: usize, char_end: usize) -> Option<(usize, usize)> {
        if char_start >= char_end || char_end > self.chars.len() {
            return None;
        }
        let byte_start = *self.orig_starts.get(char_start)?;
        let byte_end = *self.orig_ends.get(char_end - 1)?;
        if byte_start < byte_end
            && self.orig.is_char_boundary(byte_start)
            && self.orig.is_char_boundary(byte_end)
        {
            Some((byte_start, byte_end))
        } else {
            None
        }
    }

    fn orig_slice(&self, char_start: usize, char_end: usize) -> Option<&'a str> {
        let (b0, b1) = self.byte_span(char_start, char_end)?;
        self.orig.get(b0..b1)
    }

    fn is_word_boundary_left(&self, idx: usize) -> bool {
        if idx == 0 {
            return true;
        }
        self.chars.get(idx - 1).is_none_or(|c| !is_word_char(*c))
    }

    fn is_word_boundary_right(&self, idx: usize) -> bool {
        if idx >= self.chars.len() {
            return true;
        }
        self.chars.get(idx).is_none_or(|c| !is_word_char(*c))
    }

    fn starts_with_phrase(&self, idx: usize, phrase: &str) -> Option<usize> {
        let mut cursor = idx;
        for target in phrase.chars() {
            if target == ' ' {
                let before = cursor;
                while cursor < self.chars.len() && self.chars[cursor].is_whitespace() {
                    cursor += 1;
                }
                if cursor == before {
                    return None;
                }
            } else {
                let actual = *self.chars.get(cursor)?;
                if actual != target {
                    return None;
                }
                cursor += 1;
            }
        }
        Some(cursor)
    }

    fn match_phrase_at(&self, idx: usize, phrase: &str) -> Option<usize> {
        if !self.is_word_boundary_left(idx) {
            return None;
        }
        let end = self.starts_with_phrase(idx, phrase)?;
        if !self.is_word_boundary_right(end) {
            return None;
        }
        Some(end)
    }

    fn next_word(&self, start: usize) -> Option<(usize, usize)> {
        let mut i = start;
        while i < self.chars.len() && self.chars[i].is_whitespace() {
            i += 1;
        }
        if i >= self.chars.len() {
            return None;
        }
        let w_start = i;
        while i < self.chars.len() && is_word_char(self.chars[i]) {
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
        self.chars[start..end]
            .iter()
            .zip(word.chars())
            .all(|(a, b)| *a == b)
    }

    fn word_matches_any(&self, start: usize, end: usize, words: &[&str]) -> bool {
        words.iter().any(|w| self.equals_ascii_word(start, end, w))
    }

    fn scan_phrases(
        &self,
        phrases: &[&str],
        kind: ConditionKind,
        out: &mut Vec<(ConditionKind, usize, usize)>,
    ) {
        let mut i = 0;
        while i < self.len() {
            let mut matched: Option<usize> = None;
            for phrase in phrases {
                if let Some(end) = self.match_phrase_at(i, phrase) {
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

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_iso_date_at(chars: &[char], idx: usize) -> bool {
    if idx + 10 > chars.len() {
        return false;
    }
    let slice = &chars[idx..idx + 10];
    let digits = [0, 1, 2, 3, 5, 6, 8, 9];
    if !digits.iter().all(|&p| slice[p].is_ascii_digit()) {
        return false;
    }
    if slice[4] != '-' || slice[7] != '-' {
        return false;
    }
    let month = (slice[5] as u8 - b'0') * 10 + (slice[6] as u8 - b'0');
    let day = (slice[8] as u8 - b'0') * 10 + (slice[9] as u8 - b'0');
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

fn extract_dates_and_deadlines(
    folded: &FoldedText<'_>,
    out: &mut Vec<(ConditionKind, usize, usize)>,
) {
    const LEAD_INS: &[&str] = &[
        "no later than",
        "due by",
        "deadline:",
        "deadline",
        "before",
        "after",
        "until",
        "since",
        "expires",
        "expiry",
        "effective",
        "due",
        "by",
        "avant le",
        "avant",
        "d'ici le",
        "d'ici",
        "jusqu'au",
        "jusqu'a",
        "apres le",
        "apres",
        "depuis le",
        "date limite:",
        "date limite",
        "echeance:",
        "echeance",
        "expire le",
        "a compter du",
    ];
    const NAMED_DEADLINES: &[&str] = &[
        "end of day",
        "end of week",
        "end of month",
        "deadline: eod",
        "deadline eod",
        "fin de journee",
        "fin de semaine",
        "fin de mois",
    ];

    let mut i = 0;
    while i < folded.len() {
        // Lead-in followed by ISO date or quarter.
        let mut matched_span: Option<(usize, usize)> = None;
        for lead in LEAD_INS {
            if let Some(after_lead) = folded.match_phrase_at(i, lead) {
                let mut j = after_lead;
                while j < folded.len()
                    && (folded.chars[j].is_whitespace() || folded.chars[j] == ':')
                {
                    j += 1;
                }
                if is_iso_date_at(&folded.chars, j) && folded.is_word_boundary_right(j + 10) {
                    let end = j + 10;
                    matched_span = match matched_span {
                        Some((_, prev_end)) if prev_end >= end => matched_span,
                        _ => Some((i, end)),
                    };
                } else if let Some(q_end) = parse_quarter_year(&folded.chars, j)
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
        if folded.is_word_boundary_left(i)
            && is_iso_date_at(&folded.chars, i)
            && folded.is_word_boundary_right(i + 10)
        {
            if let Some((b0, b1)) = folded.byte_span(i, i + 10) {
                out.push((ConditionKind::DateOrDeadline, b0, b1));
            }
            i += 10;
            continue;
        }

        i += 1;
    }

    folded.scan_phrases(NAMED_DEADLINES, ConditionKind::DateOrDeadline, out);
}

fn parse_quarter_year(chars: &[char], idx: usize) -> Option<usize> {
    if idx + 7 > chars.len() {
        return None;
    }
    if chars[idx] != 'q' || !matches!(chars[idx + 1], '1' | '2' | '3' | '4') {
        return None;
    }
    let mut j = idx + 2;
    while j < chars.len() && chars[j].is_whitespace() {
        j += 1;
    }
    if j + 4 > chars.len() {
        return None;
    }
    if chars[j..j + 4].iter().all(char::is_ascii_digit) {
        Some(j + 4)
    } else {
        None
    }
}

fn extract_identifiers(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    let chars = &folded.chars;
    let n = chars.len();
    let mut i = 0;

    while i < n {
        // Issue/MR refs: `#123`, `!45`
        if matches!(chars[i], '#' | '!') {
            let left_ok = i == 0
                || (!is_word_char(chars[i - 1])
                    && chars[i - 1] != '/'
                    && chars[i - 1] != '\\'
                    && chars[i - 1] != '#');
            if left_ok && i + 1 < n && chars[i + 1].is_ascii_digit() {
                let mut j = i + 1;
                while j < n && chars[j].is_ascii_digit() {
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

        // Semver tags: `v1.2.3`, `v0.32.0-rc.1`, or `1.2.3`
        if let Some(end) = parse_semver(chars, i)
            && folded.is_word_boundary_left(i)
            && folded.is_word_boundary_right(end)
        {
            if let Some((b0, b1)) = folded.byte_span(i, end) {
                out.push((ConditionKind::Identifier, b0, b1));
            }
            i = end;
            continue;
        }

        // Relative file paths (skip URLs like `https://...`).
        if let Some(end) = parse_relative_path(chars, i) {
            if let Some((b0, b1)) = folded.byte_span(i, end) {
                out.push((ConditionKind::Identifier, b0, b1));
            }
            i = end;
            continue;
        }

        // `UPPER_SNAKE` constants / env vars (checked on original casing!).
        if folded.is_word_boundary_left(i)
            && let Some(orig_slice_start) = folded.orig_starts.get(i).copied()
            && let Some(orig_ch) = folded
                .orig
                .get(orig_slice_start..)
                .and_then(|s| s.chars().next())
            && orig_ch.is_ascii_uppercase()
        {
            let mut j = i;
            while j < n && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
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

fn parse_semver(chars: &[char], idx: usize) -> Option<usize> {
    let mut j = idx;
    let has_v = if chars.get(j) == Some(&'v') {
        j += 1;
        true
    } else {
        false
    };
    let d1_end = consume_digits(chars, j)?;
    if chars.get(d1_end) != Some(&'.') {
        return None;
    }
    let d2_end = consume_digits(chars, d1_end + 1)?;
    let mut end = d2_end;
    if chars.get(d2_end) == Some(&'.') {
        end = consume_digits(chars, d2_end + 1)?;
    } else if !has_v {
        // Require 3 components when there is no leading `v`.
        return None;
    }
    // Optional prerelease suffix like `-rc.15` or `-alpha.1`.
    if chars.get(end) == Some(&'-') {
        let mut k = end + 1;
        while k < chars.len()
            && (chars[k].is_ascii_alphanumeric() || chars[k] == '.' || chars[k] == '-')
        {
            k += 1;
        }
        if k > end + 1 && chars[k - 1] != '.' && chars[k - 1] != '-' {
            end = k;
        }
    }
    // Do not match `v1.2.3.4` as semver.
    if chars.get(end) == Some(&'.') && chars.get(end + 1).is_some_and(char::is_ascii_digit) {
        return None;
    }
    Some(end)
}

fn parse_relative_path(chars: &[char], idx: usize) -> Option<usize> {
    if idx > 0 {
        let prev = chars[idx - 1];
        if prev.is_alphanumeric() || prev == '_' || prev == '/' || prev == ':' || prev == '.' {
            return None;
        }
    }
    let first = *chars.get(idx)?;
    if !(first.is_ascii_alphanumeric() || first == '_' || first == '.') {
        return None;
    }
    // Do not start on URL schemes (`http://`, `https://`, `file://`).
    let mut j = idx;
    let mut slashes = 0usize;
    while j < chars.len() && is_path_char(chars[j]) {
        if chars[j] == '/' {
            if j + 1 < chars.len() && chars[j + 1] == '/' {
                return None;
            }
            if j == idx || chars[j - 1] == ':' {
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
    while j > idx && matches!(chars[j - 1], '.' | '/') {
        if chars[j - 1] == '/' {
            slashes = slashes.saturating_sub(1);
        }
        j -= 1;
    }
    if slashes == 0 || j <= idx {
        return None;
    }
    // Reject if immediately followed by `://` (URL scheme) or `/` continuation.
    if chars.get(j) == Some(&':') && chars.get(j + 1) == Some(&'/') {
        return None;
    }
    let last_slash = (idx..j).rfind(|&p| chars[p] == '/')?;
    let tail = &chars[last_slash + 1..j];
    if tail.is_empty() {
        return None;
    }
    let has_ext = tail.iter().rposition(|&c| c == '.').is_some_and(|dot| {
        let ext = &tail[dot + 1..];
        dot > 0 && !ext.is_empty() && ext.len() <= 6 && ext.iter().all(char::is_ascii_alphanumeric)
    });
    if has_ext || slashes >= 2 {
        Some(j)
    } else {
        None
    }
}

fn is_path_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')
}

fn consume_digits(chars: &[char], idx: usize) -> Option<usize> {
    let mut j = idx;
    while j < chars.len() && chars[j].is_ascii_digit() {
        j += 1;
    }
    if j > idx { Some(j) } else { None }
}

fn parse_number(chars: &[char], idx: usize) -> Option<usize> {
    let mut j = consume_digits(chars, idx)?;
    if matches!(chars.get(j), Some('.' | ',')) && chars.get(j + 1).is_some_and(char::is_ascii_digit)
    {
        j = consume_digits(chars, j + 1)?;
    }
    Some(j)
}

fn extract_thresholds(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    const VERBAL_PREFIXES: &[&str] = &[
        "no more than",
        "no less than",
        "less than",
        "more than",
        "fewer than",
        "at most",
        "at least",
        "up to",
        "maximum of",
        "maximum",
        "minimum of",
        "minimum",
        "limit of",
        "cap of",
        "exceeds",
        "exceed",
        "within",
        "under",
        "over",
        "max",
        "min",
        "au moins",
        "au plus",
        "moins de",
        "plus de",
        "limite de",
        "plafond de",
        "jusqu'a",
        "inferieur a",
        "superieur a",
        "dans les",
        "depasse",
        "sous",
    ];
    const UNITS: &[&str] = &[
        "kib",
        "mib",
        "gib",
        "tib",
        "kb",
        "mb",
        "gb",
        "tb",
        "ko",
        "mo",
        "go",
        "to",
        "octets",
        "bytes",
        "ms",
        "us",
        "μs",
        "ns",
        "sec",
        "secs",
        "second",
        "seconds",
        "seconde",
        "secondes",
        "min",
        "mins",
        "minute",
        "minutes",
        "hr",
        "hrs",
        "hour",
        "hours",
        "heure",
        "heures",
        "day",
        "days",
        "jour",
        "jours",
        "week",
        "weeks",
        "semaine",
        "semaines",
        "pp",
        "bps",
        "req/s",
        "rps",
        "qps",
        "hz",
        "khz",
        "mhz",
        "ghz",
        "retry",
        "retries",
        "attempt",
        "attempts",
        "tentative",
        "tentatives",
        "worker",
        "workers",
        "thread",
        "threads",
        "token",
        "tokens",
        "char",
        "chars",
        "caractere",
        "caracteres",
        "row",
        "rows",
        "ligne",
        "lignes",
        "item",
        "items",
        "shard",
        "shards",
        "node",
        "nodes",
        "core",
        "cores",
        "cpu",
        "cpus",
        "port",
        "ports",
        "conn",
        "conns",
        "connection",
        "connections",
        "connexion",
        "connexions",
        "batch",
        "batches",
        "slot",
        "slots",
        "b",
        "s",
        "h",
    ];

    let chars = &folded.chars;
    let n = chars.len();
    let mut i = 0;

    while i < n {
        // 1. Symbolic comparator + number (+ optional unit): `<= 500 ms`, `>= 95%`
        if let Some(cmp_end) = match_comparator(chars, i) {
            let mut j = cmp_end;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if let Some(num_end) = parse_number(chars, j) {
                let end = extend_with_unit(folded, num_end, UNITS);
                if let Some((b0, b1)) = folded.byte_span(i, end) {
                    out.push((ConditionKind::ThresholdOrNumber, b0, b1));
                }
                i = end;
                continue;
            }
        }

        // 2. Verbal comparator + number (+ optional unit): `at most 3`, `au moins 2 retries`
        let mut verbal_hit: Option<usize> = None;
        for prefix in VERBAL_PREFIXES {
            if let Some(after_p) = folded.match_phrase_at(i, prefix) {
                let mut j = after_p;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                if let Some(num_end) = parse_number(chars, j)
                    && folded.is_word_boundary_right(num_end)
                {
                    let end = extend_with_unit(folded, num_end, UNITS);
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
        if folded.is_word_boundary_left(i)
            && !matches!(
                i.checked_sub(1).and_then(|p| chars.get(p)),
                Some('#' | '!' | '-' | '.')
            )
            && let Some(num_end) = parse_number(chars, i)
        {
            let with_unit = extend_with_unit(folded, num_end, UNITS);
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

fn match_comparator(chars: &[char], idx: usize) -> Option<usize> {
    let ch = *chars.get(idx)?;
    match ch {
        '≤' | '≥' => Some(idx + 1),
        '<' | '>' => {
            if chars.get(idx + 1) == Some(&'=') {
                Some(idx + 2)
            } else {
                Some(idx + 1)
            }
        }
        '!' | '=' => {
            if chars.get(idx + 1) == Some(&'=') {
                Some(idx + 2)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extend_with_unit(folded: &FoldedText<'_>, num_end: usize, units: &[&str]) -> usize {
    let chars = &folded.chars;
    let n = chars.len();
    if chars.get(num_end) == Some(&'%') {
        return num_end + 1;
    }
    let mut j = num_end;
    while j < n && chars[j].is_whitespace() {
        j += 1;
    }
    if chars.get(j) == Some(&'%') {
        return j + 1;
    }
    if j == num_end {
        // Attached unit like `500ms` or `16GiB`.
        for unit in units {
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
    for unit in units {
        if let Some(end) = folded.starts_with_phrase(j, unit)
            && folded.is_word_boundary_right(end)
            && end > best
        {
            best = end;
        }
    }
    best
}

fn extract_approvals(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    const PHRASES: &[&str] = &[
        "must be reviewed and approved",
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
        "approval required",
        "approval from",
        "pending approval",
        "needs approval",
        "need approval",
        "must be approved",
        "must approve",
        "explicit approval",
        "written approval",
        "manual approval",
        "human approval",
        "security approval",
        "manager approval",
        "owner approval",
        "user approval",
        "requires sign-off",
        "require sign-off",
        "needs sign-off",
        "owner sign-off",
        "explicit sign-off",
        "sign-off",
        "sign off",
        "signed off",
        "validation requise",
        "validation obligatoire",
        "validation prealable",
        "approbation obligatoire",
        "approbation requise",
        "approbation prealable",
        "approbation explicite",
        "approbation humaine",
        "approbation ecrite",
        "doit etre approuve",
        "doit etre approuvee",
        "doit etre valide",
        "doit etre validee",
        "necessite l'approbation",
        "necessite une approbation",
        "necessite la validation",
        "necessite une validation",
        "soumis a validation",
        "soumis a approbation",
        "accord obligatoire",
        "accord requis",
        "accord prealable",
        "accord explicite",
        "accord de",
        "accord du",
        "feu vert de",
        "feu vert du",
        "aval de",
        "aval du",
    ];
    folded.scan_phrases(PHRASES, ConditionKind::ApprovalRequirement, out);
}

fn extract_exceptions(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    const PHRASES: &[&str] = &[
        "unless",
        "except when",
        "except if",
        "except for",
        "except",
        "only when",
        "only if",
        "only after",
        "only before",
        "only with",
        "only under",
        "provided that",
        "as long as",
        "on condition that",
        "other than",
        "save for",
        "subject to",
        "conditional on",
        "contingent on",
        "in case of",
        "in the event of",
        "sauf si",
        "sauf pour",
        "sauf en cas",
        "sauf",
        "a moins que",
        "a moins qu'",
        "a moins d'",
        "a moins de",
        "uniquement si",
        "uniquement quand",
        "uniquement lorsque",
        "uniquement apres",
        "uniquement avant",
        "uniquement avec",
        "seulement si",
        "seulement quand",
        "seulement lorsque",
        "tant que",
        "a condition que",
        "a condition de",
        "sous reserve de",
        "sous reserve que",
        "en dehors de",
        "hormis",
        "excepte",
    ];
    folded.scan_phrases(PHRASES, ConditionKind::Exception, out);
}

fn extract_negations(folded: &FoldedText<'_>, out: &mut Vec<(ConditionKind, usize, usize)>) {
    const PHRASES: &[&str] = &[
        "except no",
        "must not",
        "mustn't",
        "shall not",
        "should not",
        "shouldn't",
        "do not",
        "don't",
        "does not",
        "doesn't",
        "cannot",
        "can't",
        "never",
        "forbidden to",
        "forbidden",
        "prohibited from",
        "prohibited",
        "not allowed",
        "not permitted",
        "disallowed",
        "refuse to",
        "ne jamais",
        "ne pas",
        "ne doit pas",
        "ne faut pas",
        "ne peut pas",
        "ne peux pas",
        "n'est pas autorise",
        "n'est pas autorisee",
        "interdit de",
        "interdiction de",
        "interdit",
        "impossible de",
    ];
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

    folded.scan_phrases(PHRASES, ConditionKind::Negation, out);

    // Match `ne <1..=2 words> jamais|pas` for split French negations like `ne push jamais`.
    let mut i = 0;
    while i < folded.len() {
        if let Some(after_ne) = folded.match_phrase_at(i, "ne")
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

        // `without <noun>` / `sans <nom>` excluding benign idioms.
        if let Some(after_w) = folded.match_phrase_at(i, "without")
            && let Some((ws, we)) = folded.next_word(after_w)
            && !folded.word_matches_any(ws, we, BENIGN_AFTER_WITHOUT)
        {
            if let Some((b0, b1)) = folded.byte_span(i, we) {
                out.push((ConditionKind::Negation, b0, b1));
            }
            i = we;
            continue;
        }
        if let Some(after_s) = folded.match_phrase_at(i, "sans")
            && let Some((ws, we)) = folded.next_word(after_s)
            && !folded.word_matches_any(ws, we, BENIGN_AFTER_SANS)
        {
            if let Some((b0, b1)) = folded.byte_span(i, we) {
                out.push((ConditionKind::Negation, b0, b1));
            }
            i = we;
            continue;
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
