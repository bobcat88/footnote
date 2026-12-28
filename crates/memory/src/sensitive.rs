//! Deterministic local detector for secrets and personal data in non-personal writes.

use super::has_ascii_word;

// Boundary rules, one per kind of scan:
// - Keywords and labels (`authorization`, `account`, `cvv`, `ssn`, an IBAN's first letter): the byte
//   before must not be an ASCII letter or digit (`keyword_left_ok`). `_` and `-` still count as
//   separators, so `HTTP_AUTHORIZATION`, `my_account` and `user_ssn` match while `xaccount` does not.
// - Credential prefixes (`ghp_`, `AKIA`, `sk-`, ...): the byte before must not be an identifier byte
//   (`is_word_byte`, which also rejects `_`), so a prefix inside a longer name is not a key.
// - Whole phrases (`has_ascii_word`): identifier boundaries on both sides.

/// Left boundary of a keyword or label match starting at `start`.
fn keyword_left_ok(bytes: &[u8], start: usize) -> bool {
    start == 0 || !bytes[start - 1].is_ascii_alphanumeric()
}

/// Every `(start, end)` byte span of `keyword` in `lower` that passes `keyword_left_ok` and, when
/// `whole_word` is set, does not run on into a letter or digit. Overlapping occurrences are visited.
/// `keyword` must start with an ASCII character, so each resume point is a character boundary.
fn keyword_spans<'a>(
    lower: &'a str,
    keyword: &'a str,
    whole_word: bool,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let bytes = lower.as_bytes();
    let mut from = 0;
    std::iter::from_fn(move || {
        let start = from + lower.get(from..)?.find(keyword)?;
        from = start + 1;
        Some((start, start + keyword.len()))
    })
    .filter(move |&(start, end)| {
        keyword_left_ok(bytes, start)
            && (!whole_word || end >= bytes.len() || !bytes[end].is_ascii_alphanumeric())
    })
}

#[cfg(test)]
fn secret_prefix_scan(text: &str) -> bool {
    footnote_core::redact::has_secret_prefix(text)
}

const KW_IBAN: u32 = 1 << 0;
const KW_CARD_CTX: u32 = 1 << 1;
const KW_CARD_CVV: u32 = 1 << 2;
const KW_SSN_CTX: u32 = 1 << 3;
const KW_SSN_MARKER: u32 = 1 << 4;
const KW_BANK_STMT: u32 = 1 << 5;
const KW_BANK_PHRASE: u32 = 1 << 6;
const KW_BANK_LABEL: u32 = 1 << 7;

const KEYWORD_PREFILTER: &[(&str, u32)] = &[
    // IBAN
    ("iban", KW_IBAN),
    // Payment card
    ("credit card", KW_CARD_CTX),
    ("debit card", KW_CARD_CTX),
    ("card number", KW_CARD_CTX),
    ("visa", KW_CARD_CTX),
    ("mastercard", KW_CARD_CTX),
    ("amex", KW_CARD_CTX),
    ("cvv", KW_CARD_CTX | KW_CARD_CVV),
    ("cvc", KW_CARD_CTX | KW_CARD_CVV),
    // SSN / Tax ID ("ro fiscal" covers both "numéro fiscal" and "numero fiscal" in any case)
    ("social security", KW_SSN_CTX | KW_SSN_MARKER),
    ("ssn", KW_SSN_CTX | KW_SSN_MARKER),
    ("tax id", KW_SSN_MARKER),
    ("taxpayer id", KW_SSN_MARKER),
    ("itin", KW_SSN_MARKER),
    ("ein", KW_SSN_MARKER),
    ("tin", KW_SSN_MARKER),
    ("national insurance", KW_SSN_MARKER),
    ("ro fiscal", KW_SSN_MARKER),
    ("siret", KW_SSN_MARKER),
    ("siren", KW_SSN_MARKER),
    // Bank account / statement (" bancaire" covers "relevé bancaire", "releve bancaire", "compte bancaire")
    ("bank statement", KW_BANK_STMT),
    ("account statement", KW_BANK_STMT),
    (" bancaire", KW_BANK_STMT | KW_BANK_PHRASE),
    ("checking account", KW_BANK_PHRASE),
    ("savings account", KW_BANK_PHRASE),
    ("bank account", KW_BANK_PHRASE),
    ("routing number", KW_BANK_PHRASE),
    ("sort code", KW_BANK_PHRASE),
    ("account number", KW_BANK_PHRASE),
    ("wire transfer", KW_BANK_PHRASE),
    ("direct deposit", KW_BANK_PHRASE),
    ("swift code", KW_BANK_PHRASE),
    ("compte courant", KW_BANK_PHRASE),
    ("livret a", KW_BANK_PHRASE),
    ("acct #", KW_BANK_PHRASE),
    ("acct no", KW_BANK_PHRASE),
    ("swift/bic", KW_BANK_PHRASE),
    ("bic/swift", KW_BANK_PHRASE),
    ("account", KW_BANK_LABEL),
    ("acct", KW_BANK_LABEL),
    ("routing", KW_BANK_LABEL),
    ("bsb", KW_BANK_LABEL),
    ("bic", KW_BANK_LABEL),
    ("swift", KW_BANK_LABEL),
];

#[expect(
    clippy::expect_used,
    reason = "static keyword prefilter list is infallible"
)]
fn keyword_prefilter_automaton() -> &'static aho_corasick::AhoCorasick {
    static AC: std::sync::OnceLock<aho_corasick::AhoCorasick> = std::sync::OnceLock::new();
    AC.get_or_init(|| {
        aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(aho_corasick::MatchKind::Standard)
            .build(KEYWORD_PREFILTER.iter().map(|&(p, _)| p))
            .expect("static keyword prefilter builds")
    })
}

/// Keyword classes that may be present in `text`. The automaton folds ASCII case only, so non-ASCII
/// text (`ban\u{212A}` lowercases to `bank`) enables every class and lets the detectors decide (#1037).
fn keyword_prefilter_flags(text: &str) -> u32 {
    if !text.is_ascii() {
        return u32::MAX;
    }
    let mut flags = 0u32;
    for m in keyword_prefilter_automaton().find_overlapping_iter(text) {
        flags |= KEYWORD_PREFILTER[m.pattern().as_usize()].1;
    }
    flags
}

struct LazyLower<'a> {
    text: &'a str,
    lower: Option<String>,
}

impl<'a> LazyLower<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, lower: None }
    }

    fn get(&mut self) -> &str {
        self.lower.get_or_insert_with(|| {
            if self.text.is_ascii() {
                self.text.to_ascii_lowercase()
            } else {
                self.text.to_lowercase()
            }
        })
    }
}

#[cfg(test)]
fn contains_private_key_or_token(text: &str) -> bool {
    footnote_core::redact::has_credential_secret(text)
}

fn iban_mod97_valid(bytes: &[u8]) -> bool {
    if !(15..=34).contains(&bytes.len()) {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic()
        || !bytes[1].is_ascii_alphabetic()
        || !bytes[2].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
    {
        return false;
    }
    let mut rem: u32 = 0;
    for &ch in bytes[4..].iter().chain(&bytes[..4]) {
        if ch.is_ascii_digit() {
            rem = (rem * 10 + u32::from(ch - b'0')) % 97;
        } else if ch.is_ascii_alphabetic() {
            let v = u32::from(ch.to_ascii_uppercase() - b'A') + 10;
            rem = (rem * 100 + v) % 97;
        } else {
            return false;
        }
    }
    rem == 1
}

fn contains_iban_with_label(text: &str, has_iban_label: bool) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i + 15 <= b.len() {
        if keyword_left_ok(b, i)
            && b[i].is_ascii_alphabetic()
            && b[i + 1].is_ascii_alphabetic()
            && b[i + 2].is_ascii_digit()
            && b[i + 3].is_ascii_digit()
        {
            let starts_upper = b[i].is_ascii_uppercase() && b[i + 1].is_ascii_uppercase();
            let mut j = i + 4;
            let mut has_lower = b[i].is_ascii_lowercase() || b[i + 1].is_ascii_lowercase();
            let mut stripped = [0u8; 36];
            stripped[..4].copy_from_slice(&b[i..i + 4]);
            let mut stripped_len = 4usize;
            while j < b.len() && stripped_len <= 35 {
                let ch = b[j];
                if ch.is_ascii_alphanumeric() {
                    if ch.is_ascii_lowercase() {
                        has_lower = true;
                    }
                    stripped[stripped_len] = ch;
                    stripped_len += 1;
                    j += 1;
                } else if (ch == b' ' || ch == b'-')
                    && j + 1 < b.len()
                    && b[j + 1].is_ascii_alphanumeric()
                {
                    if (15..=34).contains(&stripped_len)
                        && iban_mod97_valid(&stripped[..stripped_len])
                    {
                        break;
                    }
                    let next_end = b[j + 1..]
                        .iter()
                        .position(|c| !c.is_ascii_alphanumeric())
                        .map_or(b.len(), |p| j + 1 + p);
                    let next_group = &b[j + 1..next_end];
                    let next_has_lower = next_group.iter().any(|c| c.is_ascii_lowercase());
                    let next_has_digit = next_group.iter().any(|c| c.is_ascii_digit());
                    if starts_upper {
                        if next_has_lower {
                            break;
                        }
                    } else if !next_has_digit {
                        break;
                    }
                    j += 1;
                } else {
                    break;
                }
            }
            let end_ok = j >= b.len() || !b[j].is_ascii_alphanumeric();
            if end_ok && (15..=34).contains(&stripped_len) {
                let cand = &stripped[..stripped_len];
                let digit_count = cand.iter().filter(|c| c.is_ascii_digit()).count();
                if (starts_upper
                    && !has_lower
                    && digit_count >= 6
                    && (iban_mod97_valid(cand) || has_iban_label))
                    || (has_iban_label && digit_count >= 8)
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn contains_bank_statement_phrase(lower: &str) -> bool {
    [
        "bank statement",
        "account statement",
        "relevé bancaire",
        "releve bancaire",
    ]
    .iter()
    .any(|phrase| has_ascii_word(lower, phrase))
}

fn contains_bank_account_phrase(lower: &str) -> bool {
    [
        "checking account",
        "savings account",
        "bank account",
        "routing number",
        "sort code",
        "account number",
        "wire transfer",
        "direct deposit",
        "swift code",
        "compte bancaire",
        "compte courant",
        "livret a",
    ]
    .iter()
    .any(|phrase| has_ascii_word(lower, phrase))
        || lower.contains("acct #")
        || lower.contains("acct no")
        || lower.contains("swift/bic")
        || lower.contains("bic/swift")
}

fn is_label_sep_pad(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '\\')
}

fn contains_bank_account_label(lower: &str) -> bool {
    for label in ["account", "acct", "routing", "bsb", "bic", "swift"] {
        for (_, end) in keyword_spans(lower, label, false) {
            let mut rest = lower[end..].trim_start_matches(is_label_sep_pad);
            let after_underscore = rest.strip_prefix('_');
            let suffix_cand = after_underscore.unwrap_or(rest);
            for suffix in ["number", "no.", "no", "#", "id"] {
                if let Some(after) = suffix_cand.strip_prefix(suffix)
                    && (after_underscore.is_none() || matches!(suffix, "number" | "no." | "no"))
                {
                    rest = after.trim_start_matches(is_label_sep_pad);
                    break;
                }
            }
            if let Some(after_sep) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')) {
                let val = after_sep.trim_start_matches(is_label_sep_pad);
                let digits: usize = val
                    .bytes()
                    .take_while(|c| c.is_ascii_digit() || *c == b' ' || *c == b'-')
                    .filter(|c| c.is_ascii_digit())
                    .count();
                if digits >= 6 {
                    return true;
                }
            }
        }
    }
    false
}

fn luhn_valid(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    for (idx, &d) in digits.iter().rev().enumerate() {
        let mut v = u32::from(d - b'0');
        if idx % 2 == 1 {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
    }
    sum.is_multiple_of(10)
}

fn has_card_iin(digits: &[u8]) -> bool {
    if digits.is_empty() {
        return false;
    }
    match digits[0] {
        b'4' => matches!(digits.len(), 13 | 16 | 19),
        b'3' => digits.len() == 15 && digits.len() >= 2 && matches!(digits[1], b'4' | b'7'),
        b'5' => digits.len() == 16 && digits.len() >= 2 && (b'1'..=b'5').contains(&digits[1]),
        b'2' => {
            if digits.len() != 16 {
                return false;
            }
            let n = u16::from(digits[0] - b'0') * 1000
                + u16::from(digits[1] - b'0') * 100
                + u16::from(digits[2] - b'0') * 10
                + u16::from(digits[3] - b'0');
            (2221..=2720).contains(&n)
        }
        b'6' => digits.len() == 16,
        _ => false,
    }
}

fn has_payment_card_ctx(lower: &str) -> bool {
    [
        "credit card",
        "debit card",
        "card number",
        "visa",
        "mastercard",
        "amex",
        "cvv",
        "cvc",
    ]
    .iter()
    .any(|w| has_ascii_word(lower, w))
}

fn contains_card_cvv(lower: &str) -> bool {
    let is_sep = |c: char| matches!(c, ':' | '=') || is_label_sep_pad(c);
    for cv in ["cvv", "cvc"] {
        for (_, end) in keyword_spans(lower, cv, false) {
            let after = &lower[end..];
            if after.starts_with(is_sep) {
                let val = after.trim_start_matches(is_sep);
                let d = val.bytes().take_while(|c| c.is_ascii_digit()).count();
                if (3..=4).contains(&d) {
                    return true;
                }
            }
        }
    }
    false
}

fn contains_payment_card_digits(text: &str, has_card_ctx: bool) -> bool {
    let b = text.as_bytes();
    let bad_boundary = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'/' | b'-' | b'_');
    let mut i = 0;
    while i < b.len() {
        let prev_ok = i == 0 || !bad_boundary(b[i - 1]);
        if prev_ok && b[i].is_ascii_digit() {
            let mut j = i;
            let mut digits = [0u8; 21];
            let mut digits_len = 0usize;
            while j < b.len() && digits_len <= 20 {
                if b[j].is_ascii_digit() {
                    digits[digits_len] = b[j];
                    digits_len += 1;
                    j += 1;
                } else if (b[j] == b' ' || b[j] == b'-')
                    && j + 1 < b.len()
                    && b[j + 1].is_ascii_digit()
                {
                    j += 1;
                } else {
                    break;
                }
            }
            let end_ok = j >= b.len() || !bad_boundary(b[j]);
            if end_ok
                && (13..=19).contains(&digits_len)
                && ((has_card_iin(&digits[..digits_len]) && luhn_valid(&digits[..digits_len]))
                    || has_card_ctx)
            {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

fn contains_ssn_pattern(text: &str, has_ssn_ctx: impl FnOnce() -> bool) -> bool {
    let b = text.as_bytes();
    let bad_adj = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'/' | b'_');
    let mut ssn_ctx_fn = Some(has_ssn_ctx);
    let mut ssn_ctx_cached = None;
    for i in 0..b.len().saturating_sub(10) {
        let prev_ok = i == 0 || !bad_adj(b[i - 1]);
        let end = i + 11;
        let next_ok = end == b.len() || !bad_adj(b[end]);
        if prev_ok
            && next_ok
            && b[i..i + 3].iter().all(|c| c.is_ascii_digit())
            && b[i + 3] == b'-'
            && b[i + 4..i + 6].iter().all(|c| c.is_ascii_digit())
            && b[i + 6] == b'-'
            && b[i + 7..i + 11].iter().all(|c| c.is_ascii_digit())
        {
            let area: u16 = text[i..i + 3].parse().unwrap_or(0);
            let grp: u16 = text[i + 4..i + 6].parse().unwrap_or(0);
            let ser: u16 = text[i + 7..i + 11].parse().unwrap_or(0);
            let plausible = area != 0 && area != 666 && area < 900 && grp != 0 && ser != 0;
            if plausible {
                return true;
            }
            let ctx = *ssn_ctx_cached.get_or_insert_with(|| ssn_ctx_fn.take().is_some_and(|f| f()));
            if ctx {
                return true;
            }
        }
    }
    false
}

fn contains_tax_id_marker(lower: &str) -> bool {
    for marker in [
        "social security",
        "ssn",
        "tax id",
        "taxpayer id",
        "itin",
        "ein",
        "tin",
        "national insurance",
        "numéro fiscal",
        "numero fiscal",
        "siret",
        "siren",
    ] {
        for (_, end) in keyword_spans(lower, marker, true) {
            let digits = lower[end..]
                .chars()
                .take(28)
                .filter(char::is_ascii_digit)
                .count();
            if digits >= 5 {
                return true;
            }
        }
    }
    false
}

fn is_unicode_space(ch: char) -> bool {
    !ch.is_ascii() && ch.is_whitespace()
}

fn is_unicode_dash(ch: char) -> bool {
    matches!(ch, '\u{2010}'..='\u{2015}' | '\u{2212}')
}

fn needs_separator_normalization(text: &str) -> bool {
    let mut prev_alnum = false;
    let mut space_run = 0usize;
    for ch in text.chars() {
        if is_unicode_space(ch) || is_unicode_dash(ch) {
            return true;
        }
        if ch == ' ' {
            if prev_alnum {
                space_run += 1;
            }
        } else if ch.is_ascii_alphanumeric() {
            if space_run >= 2 {
                return true;
            }
            prev_alnum = true;
            space_run = 0;
        } else {
            prev_alnum = false;
            space_run = 0;
        }
    }
    false
}

fn normalize_separators(text: &str) -> Option<String> {
    if !needs_separator_normalization(text) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut prev_alnum = false;
    let mut pending_spaces = 0usize;
    for ch in text.chars() {
        let norm = if is_unicode_space(ch) {
            ' '
        } else if is_unicode_dash(ch) {
            '-'
        } else {
            ch
        };
        if norm == ' ' {
            if prev_alnum {
                pending_spaces += 1;
            } else {
                out.push(' ');
            }
        } else if norm.is_ascii_alphanumeric() {
            if pending_spaces > 0 {
                out.push(' ');
                pending_spaces = 0;
            }
            out.push(norm);
            prev_alnum = true;
        } else {
            for _ in 0..pending_spaces {
                out.push(' ');
            }
            pending_spaces = 0;
            out.push(norm);
            prev_alnum = false;
        }
    }
    for _ in 0..pending_spaces {
        out.push(' ');
    }
    Some(out)
}

/// Deterministic local sensitive-content detector for non-`personal` MCP writes (#221).
pub(crate) fn sensitive_content_reason(text: &str) -> Option<&'static str> {
    if let Some(reason) = sensitive_content_reason_inner(text) {
        return Some(reason);
    }
    let normalized = normalize_separators(text)?;
    sensitive_content_reason_inner(&normalized)
}

fn sensitive_content_reason_inner(text: &str) -> Option<&'static str> {
    // 1. Credentials (delegated to the shared redactor so rules stay in one place, #1064).
    if footnote_core::redact::has_credential_secret(text) {
        return Some("credential");
    }
    let flags = keyword_prefilter_flags(text);
    let mut lower = LazyLower::new(text);

    let total_digits = text.bytes().filter(u8::is_ascii_digit).count();

    // 2. IBAN (every valid IBAN has at least 6 ASCII digits).
    if total_digits >= 6 {
        let has_iban_label = (flags & KW_IBAN) != 0 && has_ascii_word(lower.get(), "iban");
        if contains_iban_with_label(text, has_iban_label) {
            return Some("iban");
        }
    }

    // 3. Payment card (CVV/CVC needs >= 3 digits; PAN runs need 13..=19 digits).
    let maybe_cvv = (flags & KW_CARD_CVV) != 0 && total_digits >= 3;
    if maybe_cvv || total_digits >= 13 {
        let has_card_ctx =
            (flags & (KW_CARD_CTX | KW_CARD_CVV)) != 0 && has_payment_card_ctx(lower.get());
        if (maybe_cvv && has_card_ctx && contains_card_cvv(lower.get()))
            || (total_digits >= 13 && contains_payment_card_digits(text, has_card_ctx))
        {
            return Some("payment_card");
        }
    }

    // 4. SSN / Tax ID (DDD-DD-DDDD needs 9 digits; tax markers need >= 5 digits).
    if total_digits >= 5 {
        if total_digits >= 9
            && contains_ssn_pattern(text, || {
                (flags & KW_SSN_CTX) != 0 && {
                    let l = lower.get();
                    has_ascii_word(l, "ssn") || has_ascii_word(l, "social security")
                }
            })
        {
            return Some("ssn_or_tax_id");
        }
        if (flags & (KW_SSN_CTX | KW_SSN_MARKER)) != 0 && contains_tax_id_marker(lower.get()) {
            return Some("ssn_or_tax_id");
        }
    }

    // 5. Bank account or statement.
    let need_bank_stmt = (flags & KW_BANK_STMT) != 0;
    let need_bank_phrase = total_digits >= 4 && (flags & KW_BANK_PHRASE) != 0;
    let need_bank_label = total_digits >= 6 && (flags & KW_BANK_LABEL) != 0;
    if need_bank_stmt || need_bank_phrase || need_bank_label {
        let l = lower.get();
        if (need_bank_stmt && contains_bank_statement_phrase(l))
            || (need_bank_phrase && contains_bank_account_phrase(l))
            || (need_bank_label && contains_bank_account_label(l))
        {
            return Some("bank_account");
        }
    }

    None
}

#[cfg(test)]
mod secret_prefix_scan_parity {
    //! The Aho-Corasick prefix scan must accept exactly what the old per-boundary scan accepted (#228).

    /// The scan as it was before #228, kept verbatim as the reference.
    fn legacy_prefix_scan(text: &str) -> bool {
        let b = text.as_bytes();
        let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        for (i, _) in text.char_indices() {
            let left_ok = i == 0 || !is_word(b[i - 1]);
            if !left_ok {
                continue;
            }
            let rest = &text[i..];
            if (rest.starts_with("AKIA") || rest.starts_with("ASIA"))
                && rest.len() >= 20
                && rest.as_bytes()[4..20]
                    .iter()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && (rest.len() == 20 || !is_word(rest.as_bytes()[20]))
            {
                return true;
            }
            for pfx in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
                if let Some(tail) = rest.strip_prefix(pfx)
                    && tail
                        .bytes()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .count()
                        >= 20
                {
                    return true;
                }
            }
            if let Some(tail) = rest.strip_prefix("github_pat_")
                && tail
                    .bytes()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    .count()
                    >= 20
            {
                return true;
            }
            if let Some(after) = rest.strip_prefix("sk-") {
                let tail = ["ant-", "proj-", "live-", "test-"]
                    .iter()
                    .find_map(|sub| after.strip_prefix(sub))
                    .unwrap_or(after);
                if tail
                    .bytes()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
                    .count()
                    >= 20
                {
                    return true;
                }
            }
            if rest.starts_with("eyJ") {
                let tok: String = rest
                    .chars()
                    .take_while(|c| {
                        c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.'
                    })
                    .collect();
                let mut parts = tok.split('.');
                if let (Some(p1), Some(p2), Some(p3), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                    && p1.len() >= 13
                    && p2.starts_with("eyJ")
                    && p2.len() >= 13
                    && p3.len() >= 10
                {
                    return true;
                }
            }
        }
        false
    }

    fn check(text: &str) {
        assert_eq!(
            legacy_prefix_scan(text),
            super::secret_prefix_scan(text),
            "scan mismatch on {text:?}"
        );
    }

    fn seg(n: usize) -> String {
        "aZ9_-".repeat(n / 5 + 1).chars().take(n).collect()
    }

    #[test]
    fn edge_inputs_match_the_old_scan() {
        let a20 = "ABCDEFGHIJKLMNOPQRST";
        let around = [
            ("", ""),
            (" ", " "),
            ("_", ""),
            ("x", ""),
            ("-", "-"),
            ("=", "."),
            ("é", "é"),
            ("", "é"),
            ("\"", "\""),
        ];
        let mut cases: Vec<String> = vec![String::new(), "AKIA".into(), "sk-".into(), "eyJ".into()];
        for p in ["AKIA", "ASIA", "AKIB", "akia"] {
            for tail in [
                "IOSFODNN7EXAMPLE",
                "IOSFODNN7EXAMPLf",
                "IOSFODNN7EXAMPL",
                "IOSFODNN7EXAMPLEX",
                "IOSFODNN7EXAMPLE_",
                "IOSFODNN7EXAMPLE-",
                "IOSFODNN7EXAMPLEé",
                "iosfodnn7example",
            ] {
                for (l, r) in around {
                    cases.push(format!("{l}{p}{tail}{r}"));
                }
            }
        }
        for p in [
            "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "ghx_", "GHP_", "ghp-",
        ] {
            for n in [0, 1, 19, 20, 21, 40] {
                let tail: String = "a1".repeat(n).chars().take(n).collect();
                for (l, r) in around {
                    cases.push(format!("{l}{p}{tail}{r}"));
                    cases.push(format!("{l}{p}{}_{}{r}", &tail[..n / 2], &tail[n / 2..]));
                    cases.push(format!("{l}{p}{}é{}{r}", &tail[..n / 2], &tail[n / 2..]));
                }
            }
        }
        for n in [0, 19, 20, 21] {
            let tail: String = "Ab_1".repeat(8).chars().take(n).collect();
            for (l, r) in around {
                cases.push(format!("{l}github_pat_{tail}{r}"));
            }
            cases.push(format!("{l}github_pat_{tail}-x", l = "xyz"));
        }
        for mid in [
            "",
            "ant-",
            "proj-",
            "live-",
            "test-",
            "ant-proj-",
            "other-",
            "ANT-",
        ] {
            for n in [0, 19, 20, 21] {
                let tail: String = "a-_B9".repeat(8).chars().take(n).collect();
                for (l, r) in around {
                    cases.push(format!("{l}sk-{mid}{tail}{r}"));
                }
            }
        }
        for (n1, n2, n3) in [
            (13, 13, 10),
            (12, 13, 10),
            (13, 12, 10),
            (13, 13, 9),
            (40, 40, 40),
        ] {
            for (l, r) in around {
                cases.push(format!(
                    "{l}eyJ{}.eyJ{}.{}{r}",
                    seg(n1 - 3),
                    seg(n2 - 3),
                    seg(n3)
                ));
                cases.push(format!(
                    "{l}eyJ{}.xyJ{}.{}{r}",
                    seg(n1 - 3),
                    seg(n2 - 3),
                    seg(n3)
                ));
                cases.push(format!(
                    "{l}eyJ{}.eyJ{}.{}.x{r}",
                    seg(n1 - 3),
                    seg(n2 - 3),
                    seg(n3)
                ));
                cases.push(format!(
                    "{l}eyJ{}.eyJ{}.{}é{r}",
                    seg(n1 - 3),
                    seg(n2 - 3),
                    seg(n3)
                ));
            }
        }
        // Overlaps: a rejected prefix must not hide a later one, and adjacent prefixes need a boundary.
        for c in [
            format!("sk-sk-{a20}"),
            format!("sk--sk-{a20}"),
            format!("AKIAAKIA{a20}"),
            "AKIA AKIAIOSFODNN7EXAMPLE".to_string(),
            format!("ghp_ghp_{a20}"),
            format!("ghp_ ghp_{a20}"),
            format!("github_pat_ghp_{a20}"),
            format!("sk-ghp_{a20}"),
            format!("sk-eyJ{}.eyJ{}.{}", seg(13), seg(13), seg(10)),
            format!("eyJeyJ{}.eyJ{}.{}", seg(13), seg(13), seg(10)),
            format!("eyJ{}.eyJ{}.{}", seg(5), seg(13), seg(10)),
            format!("-----BEGIN sk-{a20}"),
            format!("éAKIAIOSFODNN7EXAMPLE é sk-{a20}"),
            "日本語 sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWX 日本語".to_string(),
            "𝕊 AKIAIOSFODNN7EXAMPLE".to_string(),
            "ſk-ABCDEFGHIJKLMNOPQRSTUVWX".to_string(),
            "\u{212a}IAIOSFODNN7EXAMPLE sk\u{2011}ABCDEFGHIJKLMNOPQRSTUVWX".to_string(),
        ] {
            cases.push(c);
        }
        for c in &cases {
            check(c);
        }
        // Sanity: the corpus exercises both outcomes.
        assert!(cases.iter().any(|c| super::secret_prefix_scan(c)));
        assert!(cases.iter().any(|c| !super::secret_prefix_scan(c)));
    }

    #[test]
    fn known_secrets_are_still_rejected() {
        for text in [
            "key AKIAIOSFODNN7EXAMPLE here",
            "ASIAIOSFODNN7EXAMPLE",
            "token ghp_0123456789abcdefghij0123 end",
            "github_pat_11ABCDEFG0123456789_abcdef",
            "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWX",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N",
        ] {
            assert!(super::contains_private_key_or_token(text), "{text}");
        }
        assert!(!super::contains_private_key_or_token(
            "plain prose, sk-learn and ask-me-anything"
        ));
    }

    #[test]
    fn random_mixed_inputs_match_the_old_scan() {
        let frags = [
            "AKIA",
            "ASIA",
            "ghp_",
            "gho_",
            "ghu_",
            "ghs_",
            "ghr_",
            "github_pat_",
            "sk-",
            "ant-",
            "proj-",
            "live-",
            "test-",
            "eyJ",
            ".",
            "_",
            "-",
            " ",
            "\n",
            "é",
            "日",
            "A",
            "Z",
            "0",
            "9",
            "a",
            "z",
            "ABCDEFGHIJKLMNOP",
            "abcdefghijklmnop0123",
            "x.y",
            "=",
            "\"",
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (mut hit, mut miss) = (0, 0);
        for _ in 0..200_000 {
            let n = 1 + (next() % 12) as usize;
            let text: String = (0..n)
                .map(|_| frags[(next() % frags.len() as u64) as usize])
                .collect();
            check(&text);
            if super::secret_prefix_scan(&text) {
                hit += 1;
            } else {
                miss += 1;
            }
        }
        assert!(hit > 100 && miss > 100, "hit={hit} miss={miss}");
    }
}

#[cfg(test)]
mod credential_shapes {
    //! Quoted keys, env-style names, symbol-bearing values and vendor prefixes (#474).

    fn hit(text: &str) -> bool {
        super::contains_private_key_or_token(text)
    }

    #[test]
    fn env_style_names_are_detected() {
        for text in [
            "The staging database uses MYSQL_PASSWORD=Sup3rS3cretValue in .env",
            "POSTGRES_PASSWORD=Sup3rS3cretValue",
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCY",
            "STRIPE_SECRET_KEY: Sup3rS3cretValue",
            "export DB_PASSWD='Sup3rS3cretValue'",
            "GITLAB_TOKEN=Sup3rS3cretValue",
        ] {
            assert!(hit(text), "{text}");
        }
    }

    #[test]
    fn quoted_keys_and_symbol_values_are_detected() {
        for text in [
            r#"{"db": {"password": "Sup3rS3cretValue"}}"#,
            r#"{"password":"Sup3rS3cretValue"}"#,
            "'api_key': 'Sup3rS3cretValue'",
            "password: P@ssw0rd!2024",
            "password = p@$$w0rd#2024",
            r#""client_secret" => "Sup3rS3cret!Val""#,
        ] {
            assert!(hit(text), "{text}");
        }
    }

    #[test]
    fn vendor_prefixes_are_detected() {
        let a = "Ab1".repeat(14);
        for text in [
            format!("glpat-{a}"),
            format!("see xoxb-{a} here"),
            format!("xoxp-{a}"),
            format!("AIza{a}"),
            format!("npm_{a}"),
            format!("sk_live_{a}"),
            format!("rk_test_{a}"),
            format!("pk_live_{a}"),
        ] {
            assert!(hit(&text), "{text}");
        }
        assert!(!hit("glpat-short and npm_install, AIzaz, risk_live_x"));
        assert!(!hit(&format!("my_npm_{}", "Ab1".repeat(14))));
    }

    #[test]
    fn numeric_values_of_token_named_secrets_are_detected() {
        for text in [
            "TOKEN_PASSWORD=12345678",
            "API_TOKEN_SECRET=9876543210",
            "AUTH_TOKEN_PIN=84729103",
            "GITLAB_TOKEN=12345678",
            "max_token_secret: 12345678",
        ] {
            assert!(hit(text), "{text}");
        }
    }

    #[test]
    fn numeric_token_counts_stay_clean() {
        for text in [
            "token=12345678",
            "MAX_TOKENS=100000000",
            "maxTokens: 100000000",
            "min-tokens: 100000000",
            "num_token_limit: 100000000",
            "input_token_count: 100000000",
            "output_tokens = 100000000",
            "prompt_tokens: 100000000",
            "completion_tokens: 100000000",
            "context_token_budget: 100000000",
            "total_tokens: 100000000",
        ] {
            assert!(!hit(text), "{text}");
        }
    }

    #[test]
    fn placeholders_prose_and_counts_stay_clean() {
        for text in [
            "the password policy requires rotation",
            "Passwords: stored hashed",
            "tokens: 1200",
            "max_tokens: 100000000",
            "token: refreshed",
            "password: <your password here>",
            "password=********",
            "api_key=$OPENAI_API_KEY_VALUE",
            "password: {{ vault_password }}",
            r#"{"password": "<redacted>"}"#,
            "password: short",
            "secret rotation happens monthly",
        ] {
            assert!(!hit(text), "{text}");
        }
    }
}

#[cfg(test)]
mod keyword_boundaries {
    //! Every keyword detector applies the same left boundary: a letter or digit before the keyword
    //! hides it (`xaccount`), while `_`, `-`, spaces and punctuation do not (`my_account`).

    use super::*;

    /// A sample with the keyword written as `{}`, the reason it must give, and the keyword prefixes:
    /// plain, separated from the label, and glued to it.
    const SAMPLES: [(&str, &str, [&str; 3]); 5] = [
        (
            "{}: Bearer abcdefgh12345678",
            "credential",
            ["Authorization", "HTTP_Authorization", "xAuthorization"],
        ),
        ("{}GB82WEST12345698765432", "iban", ["", "id_", "id"]),
        (
            "visa card {}: 123",
            "payment_card",
            ["cvv", "my_cvv", "xcvv"],
        ),
        ("{}ssn 123456789", "ssn_or_tax_id", ["", "user_", "x"]),
        ("{}account: 12345678", "bank_account", ["", "my_", "x"]),
    ];

    #[test]
    fn letters_and_digits_before_a_keyword_hide_it_but_separators_do_not() {
        for (template, reason, [plain, separated, embedded]) in SAMPLES {
            let sample = |kw: &str| template.replace("{}", kw);
            for kw in [plain, separated] {
                let text = sample(kw);
                assert_eq!(sensitive_content_reason(&text), Some(reason), "{text}");
            }
            let text = sample(embedded);
            assert_eq!(
                sensitive_content_reason(&text),
                None,
                "keyword glued to a letter must not be flagged: {text}"
            );
        }
    }

    #[test]
    fn keyword_spans_visit_overlaps_and_honor_both_boundaries() {
        let spans = |t: &str, whole: bool| keyword_spans(t, "aa", whole).collect::<Vec<_>>();
        assert_eq!(spans("aaa", false), [(0, 2)]);
        assert_eq!(spans("a aa", false), [(2, 4)]);
        assert_eq!(spans("_aa-", true), [(1, 3)]);
        assert!(spans("aab", true).is_empty());
        assert!(spans("baa", false).is_empty());
    }

    #[test]
    fn detects_camelcase_private_key_and_uppercase_accented_french_markers() {
        assert_eq!(
            sensitive_content_reason("privateKey=supersecret123"),
            Some("credential")
        );
        assert_eq!(
            sensitive_content_reason("İ privateKey=supersecret123"),
            Some("credential")
        );
        assert_eq!(
            sensitive_content_reason("NUMÉRO FISCAL 1234567890123"),
            Some("ssn_or_tax_id")
        );
        assert_eq!(
            sensitive_content_reason("RELEVÉ BANCAIRE 2026"),
            Some("bank_account")
        );
    }

    #[test]
    fn kelvin_sign_does_not_bypass_the_keyword_prefilter() {
        for text in ["ban\u{212a} statement", "ban\u{212a} account 1234"] {
            assert_eq!(
                sensitive_content_reason(text),
                Some("bank_account"),
                "{text}"
            );
        }
    }

    #[test]
    fn sensitive_content_reason_clean_ascii_allocation_ceiling() {
        let sample = "The daemon keeps SQLite FTS5 indexes warm in WAL mode and serves deterministic lexical recall for project workspaces.";
        // Warm up the OnceLock Aho-Corasick automaton before measuring steady-state allocations.
        assert_eq!(sensitive_content_reason("warmup clean ascii input"), None);
        let (reason, allocs) = crate::test_alloc::count_allocs(|| sensitive_content_reason(sample));
        assert_eq!(reason, None);
        // Calibrated on 043edd09: clean ASCII input = 2 allocs; #979 prefilter + lazy lower = 0.
        assert_eq!(
            allocs, 0,
            "sensitive_content_reason clean ASCII should be zero-alloc, got {allocs}"
        );
    }

    #[test]
    fn sensitive_content_reason_benign_hex_and_numbers_are_zero_alloc() {
        let sample = "Commit ab12cd34ef5678901234567890abcdef12345678 released 2026-12-25 on port 8080 with 123456789012345678901 bytes.";
        assert_eq!(sensitive_content_reason("warmup"), None);
        let (reason, allocs) = crate::test_alloc::count_allocs(|| sensitive_content_reason(sample));
        assert_eq!(reason, None);
        assert_eq!(
            allocs, 0,
            "benign text with hex SHAs/dates/numbers should not heap-allocate, got {allocs}"
        );
        let (reason2, allocs2) = crate::test_alloc::count_allocs(|| {
            sensitive_content_reason("plain prose about visa and account with no digits")
        });
        assert_eq!(reason2, None);
        assert_eq!(
            allocs2, 0,
            "keyword prose without digits should not allocate to_lowercase(), got {allocs2}"
        );
    }

    #[test]
    fn sensitive_content_reason_prefilter_parity_across_categories() {
        // Warm up and verify every sensitive category + non-ASCII cases still trigger.
        let cases = [
            (
                "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAK\n-----END RSA PRIVATE KEY-----",
                Some("credential"),
            ),
            (
                "postgres://admin:supersecret99@db.internal:5432/prod",
                Some("credential"),
            ),
            ("Authorization: Bearer abcdefgh12345678", Some("credential")),
            ("İ privateKey=supersecret123", Some("credential")),
            ("glpat-0123456789abcdefghij012345", Some("credential")),
            ("Transfer to GB82 WEST 1234 5698 7654 32", Some("iban")),
            ("iban de44 5001 0517 5407 3249 31", Some("iban")),
            ("visa card cvv: 123", Some("payment_card")),
            ("NUMÉRO FISCAL 1234567890123", Some("ssn_or_tax_id")),
            ("RELEVÉ BANCAIRE 2026", Some("bank_account")),
            ("COMPTE BANCAIRE 1234", Some("bank_account")),
            ("Account Number: 12345678", Some("bank_account")),
            ("plain prose about visa and account with no digits", None),
        ];
        for (input, want) in cases {
            assert_eq!(sensitive_content_reason(input), want, "input={input:?}");
        }
    }

    #[test]
    fn sensitive_content_reason_detects_unicode_separators_and_double_spaces() {
        let cases = [
            // IBAN with NBSP, NNBSP, en-dash, double spaces
            (
                "GB82\u{00A0}WEST\u{00A0}1234\u{00A0}5698\u{00A0}7654\u{00A0}32",
                Some("iban"),
            ),
            (
                "GB82\u{202F}WEST\u{202F}1234\u{202F}5698\u{202F}7654\u{202F}32",
                Some("iban"),
            ),
            (
                "GB82\u{2013}WEST\u{2013}1234\u{2013}5698\u{2013}7654\u{2013}32",
                Some("iban"),
            ),
            ("GB82  WEST  1234  5698  7654  32", Some("iban")),
            // Card numbers with NBSP, NNBSP, en-dash, double spaces
            (
                "4111\u{00A0}1111\u{00A0}1111\u{00A0}1111",
                Some("payment_card"),
            ),
            (
                "4111\u{202F}1111\u{202F}1111\u{202F}1111",
                Some("payment_card"),
            ),
            (
                "4111\u{2013}1111\u{2013}1111\u{2013}1111",
                Some("payment_card"),
            ),
            ("4111  1111  1111  1111", Some("payment_card")),
            // First-pass intact: en-dash after card brand
            ("Visa\u{2013}4111 1111 1111 1111", Some("payment_card")),
            // SSN with en-dash and no label
            ("123\u{2013}45\u{2013}6789", Some("ssn_or_tax_id")),
        ];
        for (input, want) in cases {
            assert_eq!(sensitive_content_reason(input), want, "input={input:?}");
        }
    }

    #[test]
    fn sensitive_content_reason_detects_quoted_and_underscore_labels() {
        let cases = [
            (r#"{"cvv": "482"}"#, Some("payment_card")),
            (r#"{"cvv": 482}"#, Some("payment_card")),
            (r#"{\"cvv\": \"482\"}"#, Some("payment_card")),
            (r#"{"cvc": "482"}"#, Some("payment_card")),
            (r#"{"account": "1234567890"}"#, Some("bank_account")),
            (r#"{\"account\": \"1234567890\"}"#, Some("bank_account")),
            ("account_number: 12345678", Some("bank_account")),
            ("account_no: 12345678", Some("bank_account")),
        ];
        for (input, want) in cases {
            assert_eq!(sensitive_content_reason(input), want, "input={input:?}");
        }
    }
}
