//! Query-language detection that gates English-only encoders out of non-English queries (#398, #401),
//! plus opt-in verification policy selection for language-aware evaluation (#745).
use super::search::ResolvedModel;
use crate::manifest::ModelManifest;
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod eval;
#[cfg(test)]
mod tests;

/// One-switch rollout/rollback control for language-aware model verification (#745).
///
/// `CurrentEnsemble` remains the untouched default. Opt in via `FOOTNOTE_VERIFICATION_POLICY`
/// (`"lazy_verification"` or `"recalibrated_single_model"`); unsetting it or setting any other
/// value rolls back immediately to `CurrentEnsemble`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VerificationPolicy {
    /// Untouched default: encode and verify all available models eagerly; keep `model_z_weights`.
    #[default]
    CurrentEnsemble,
    /// Encode the primary multilingual model first; skip English-only encoders on non-English
    /// queries and lazily verify the secondary encoder on code-switched/mixed queries when the
    /// stage-1 top-1 margin is below `LAZY_VERIFY_MARGIN_THRESHOLD`.
    LazyVerification,
    /// Recalibrated single-model selection: pick one best available model per language
    /// (multilingual for FR/code-switched/other/unknown/empty; English-only specialist for EN).
    RecalibratedSingleModel,
}

#[allow(dead_code)]
impl VerificationPolicy {
    pub(super) const ALL: [Self; 3] = [
        Self::CurrentEnsemble,
        Self::LazyVerification,
        Self::RecalibratedSingleModel,
    ];

    #[must_use]
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::CurrentEnsemble => "current_ensemble",
            Self::LazyVerification => "lazy_verification",
            Self::RecalibratedSingleModel => "recalibrated_single_model",
        }
    }

    /// Reads `FOOTNOTE_VERIFICATION_POLICY`; anything unrecognized or unset stays `CurrentEnsemble`.
    #[must_use]
    pub(super) fn from_env() -> Self {
        match std::env::var("FOOTNOTE_VERIFICATION_POLICY").as_deref() {
            Ok("lazy_verification" | "lazy") => Self::LazyVerification,
            Ok("recalibrated_single_model" | "single") => Self::RecalibratedSingleModel,
            _ => Self::CurrentEnsemble,
        }
    }
}

/// Deterministic margin threshold used by `VerificationPolicy::LazyVerification` when deciding
/// whether a stage-1 multilingual ranking is ambiguous enough to verify the English-only encoder.
#[allow(dead_code)]
pub(super) const LAZY_VERIFY_MARGIN_THRESHOLD: f64 = 0.08;

/// Coarse query-language bucket used by language-aware verification policies (#745).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum QueryLanguage {
    Empty,
    English,
    French,
    CodeSwitchedFrEn,
    OtherNonEnglish,
    MixedLanguage,
    Unknown,
}

#[allow(dead_code)]
impl QueryLanguage {
    #[must_use]
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::English => "english",
            Self::French => "french",
            Self::CodeSwitchedFrEn => "fr_en_code_switch",
            Self::OtherNonEnglish => "other_non_english",
            Self::MixedLanguage => "mixed_language",
            Self::Unknown => "unknown",
        }
    }
}

/// Execution plan describing which models run eagerly, which are verified lazily, and which
/// z-score weights apply to each model slot.
///
/// Invariant: raw `dense_cosine` in `Dense::blend_weighted` MUST stay the unweighted mean across
/// active models (`1.0 / active_count`), never weighted by `active_z_weights` or `primary_z_weights`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub(super) struct VerificationPlan {
    pub(super) policy: VerificationPolicy,
    pub(super) language: QueryLanguage,
    pub(super) primary_indices: Vec<usize>,
    pub(super) lazy_verify_indices: Vec<usize>,
    pub(super) skipped_indices: Vec<usize>,
    /// Z-score weights aligned to `recipes.len()` when stage 1 + lazy verification both run.
    pub(super) active_z_weights: Vec<f64>,
    /// Z-score weights aligned to `recipes.len()` when only stage 1 runs (lazy pass skipped).
    pub(super) primary_z_weights: Vec<f64>,
    pub(super) fallback_used: bool,
    pub(super) lazy_margin_threshold: Option<f64>,
}

#[allow(dead_code)]
impl VerificationPlan {
    #[must_use]
    pub(super) fn should_trigger_lazy(&self, stage1_top1_margin: Option<f64>) -> bool {
        if self.lazy_verify_indices.is_empty() {
            return false;
        }
        match (self.lazy_margin_threshold, stage1_top1_margin) {
            (Some(threshold), Some(margin)) => margin < threshold,
            // Missing margin (e.g. too few candidates or no stage-1 score) verifies conservatively.
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    #[must_use]
    pub(super) fn resolved_indices(&self, stage1_top1_margin: Option<f64>) -> Vec<usize> {
        let mut out = self.primary_indices.clone();
        if self.should_trigger_lazy(stage1_top1_margin) {
            out.extend_from_slice(&self.lazy_verify_indices);
            out.sort_unstable();
        }
        out
    }

    #[must_use]
    pub(super) fn resolved_z_weights(&self, stage1_top1_margin: Option<f64>) -> &[f64] {
        if self.should_trigger_lazy(stage1_top1_margin) {
            &self.active_z_weights
        } else {
            &self.primary_z_weights
        }
    }
}

// Sorted French stop words from MEM-35 for binary-search lookup without heap allocation (#398).
pub(super) const FR_STOPS: &[&str] = &[
    "apres", "au", "aussi", "aux", "avant", "avec", "avoir", "car", "ce", "ces", "cette", "chez",
    "comme", "comment", "contre", "dans", "de", "depuis", "des", "donc", "dont", "du", "elle",
    "elles", "en", "entre", "est", "et", "etre", "fait", "il", "ils", "la", "le", "les", "leur",
    "leurs", "ma", "mais", "mes", "mon", "ne", "notre", "nous", "ou", "pas", "pendant", "peut",
    "plus", "pour", "pourquoi", "quand", "que", "quel", "quelle", "quelles", "quels", "qui", "sa",
    "sans", "se", "ses", "sont", "sous", "sur", "tous", "tout", "toute", "toutes", "tres", "un",
    "une", "vers", "votre", "vous",
];

// Sorted ASCII-unaccented German function words, vetted against EN benchmarks (#401).
pub(super) const DE_STOPS: &[&str] = &[
    "aber", "auch", "auf", "aus", "bei", "bis", "damit", "dann", "das", "dass", "dein", "deine",
    "dem", "der", "des", "dich", "dies", "diese", "diesem", "diesen", "dieser", "dieses", "doch",
    "durch", "ein", "eine", "einem", "einen", "einer", "eines", "euch", "euer", "fuer", "gegen",
    "gibt", "haben", "hatte", "hier", "ihr", "ihre", "ihrem", "ihren", "ihrer", "ihres", "immer",
    "kann", "kein", "keine", "keinem", "keinen", "keiner", "machen", "mein", "meine", "meinem",
    "meinen", "mich", "mit", "muss", "nach", "nicht", "noch", "oder", "ohne", "schon", "sehr",
    "sein", "seine", "seinem", "seinen", "sich", "sind", "ueber", "um", "und", "uns", "unser",
    "unter", "vom", "von", "wann", "warum", "weil", "welche", "welchem", "welchen", "welcher",
    "welches", "wenn", "werden", "wie", "wieder", "wir", "wird", "woher", "wohin", "wurde",
    "wurden", "zum", "zur", "zwischen",
];

// Sorted ASCII-unaccented Spanish function words, vetted against EN benchmarks (#401).
pub(super) const ES_STOPS: &[&str] = &[
    "algo", "algun", "alguno", "algunos", "aqui", "asi", "aunque", "bien", "cada", "como", "cual",
    "cuales", "cuando", "cuanto", "desde", "donde", "ella", "ellas", "ellos", "entonces", "entre",
    "esa", "esas", "ese", "esos", "esta", "estaba", "estan", "estas", "este", "esto", "estos",
    "fue", "fueron", "hace", "hacer", "hacia", "hasta", "hay", "los", "mas", "mientras", "mucho",
    "muy", "nada", "nadie", "nunca", "otro", "otros", "pero", "poco", "porque", "puede", "pueden",
    "quien", "quienes", "sino", "sobre", "somos", "sus", "tambien", "tengo", "tiene", "tienen",
    "toda", "todas", "todo", "todos", "una", "unas", "unos", "usted", "ustedes", "vamos",
];

// Sorted ASCII-unaccented Portuguese function words, vetted against EN benchmarks (#401).
pub(super) const PT_STOPS: &[&str] = &[
    "agora", "ainda", "algo", "aqui", "assim", "bem", "cada", "comigo", "como", "contra", "dela",
    "dele", "deles", "depois", "desde", "deste", "disso", "donde", "ela", "elas", "ele", "eles",
    "entao", "entre", "essa", "essas", "esse", "esses", "esta", "estao", "estas", "este", "estes",
    "estou", "fazer", "foi", "foram", "gente", "hoje", "isso", "isto", "mais", "mas", "mesmo",
    "meu", "meus", "minha", "muito", "muitos", "nada", "nao", "nem", "nenhum", "nossa", "nosso",
    "nunca", "onde", "outra", "outras", "outro", "outros", "pela", "pelas", "pelo", "pelos",
    "pode", "podem", "pois", "porque", "pouco", "proprio", "qual", "quando", "quanto", "quem",
    "sempre", "senao", "seu", "seus", "sobre", "somos", "sua", "suas", "tambem", "tao", "temos",
    "tenho", "tinha", "toda", "todas", "todo", "todos", "tudo", "uma", "umas", "uns", "voce",
    "voces",
];

// Sorted English function words used strictly by `classify_query_language` to distinguish pure FR
// from FR/EN code-switching (#745). Never alters `is_non_english_query`.
#[allow(dead_code)]
const EN_STOPS: &[&str] = &[
    "about", "after", "and", "are", "before", "between", "but", "can", "does", "for", "from",
    "have", "how", "into", "not", "should", "that", "the", "their", "then", "this", "what", "when",
    "where", "which", "while", "why", "will", "with", "without", "would",
];

/// Return `true` for non-Latin writing systems where English-only encoders (`gte-small`) fail
/// while multilingual encoders (`bekko-a8m`) succeed (#401). Explicitly excludes Greek
/// (`U+0370..=U+03FF`, `U+1F00..=U+1FFF`), math/letterlike symbols, arrows, and punctuation so
/// English scientific queries (`α`, `β`, `µ`, `Δ`, `σ`, `≤`, `≥`, `→`) stay on `0.50/0.50`.
#[must_use]
pub(super) fn has_non_latin_script(c: char) -> bool {
    matches!(
        c,
        '\u{0400}'..='\u{052F}' // Cyrillic
            | '\u{0530}'..='\u{058F}' // Armenian
            | '\u{0590}'..='\u{05FF}' // Hebrew
            | '\u{0600}'..='\u{06FF}' | '\u{0750}'..='\u{077F}' | '\u{08A0}'..='\u{08FF}' // Arabic
            | '\u{0900}'..='\u{0DFF}' // Devanagari / Indic
            | '\u{0E00}'..='\u{0EFF}' // Thai / Lao
            | '\u{1000}'..='\u{10FF}' // Myanmar / Georgian
            | '\u{1200}'..='\u{137F}' // Ethiopic
            | '\u{1780}'..='\u{17FF}' // Khmer
            | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7AF}' // Hangul
            | '\u{3040}'..='\u{30FF}' | '\u{3100}'..='\u{312F}' | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' // Kana / Bopomofo / CJK
    )
}

#[allow(dead_code)]
fn is_latin_diacritic(c: char) -> bool {
    matches!(
        c,
        '\u{00C0}'..='\u{00D6}' | '\u{00D8}'..='\u{00F6}' | '\u{00F8}'..='\u{017F}'
    )
}

#[allow(dead_code)]
fn is_french_diacritic(c: char) -> bool {
    matches!(
        c,
        'à' | 'â'
            | 'ç'
            | 'é'
            | 'è'
            | 'ê'
            | 'ë'
            | 'î'
            | 'ï'
            | 'ô'
            | 'ù'
            | 'û'
            | 'ü'
            | 'ÿ'
            | 'œ'
            | 'æ'
            | 'À'
            | 'Â'
            | 'Ç'
            | 'É'
            | 'È'
            | 'Ê'
            | 'Ë'
            | 'Î'
            | 'Ï'
            | 'Ô'
            | 'Ù'
            | 'Û'
            | 'Ü'
            | 'Ÿ'
            | 'Œ'
            | 'Æ'
    )
}

#[allow(dead_code)]
fn is_other_latin_diacritic(c: char) -> bool {
    matches!(
        c,
        'ä' | 'ö'
            | 'ß'
            | 'Ä'
            | 'Ö'
            | 'ñ'
            | 'Ñ'
            | 'ã'
            | 'õ'
            | 'Ã'
            | 'Õ'
            | 'á'
            | 'í'
            | 'ó'
            | 'ú'
            | 'Á'
            | 'Í'
            | 'Ó'
            | 'Ú'
            | '¿'
            | '¡'
    )
}

#[allow(dead_code)]
fn has_code_switch_token(query: &str) -> bool {
    if query.contains('`') {
        return true;
    }
    for raw in query.split_whitespace() {
        let tok = raw.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric()
                && c != '_'
                && c != '/'
                && c != '.'
                && c != '-'
                && c != ':'
                && c != '='
        });
        if tok.len() < 4 || !tok.is_ascii() {
            continue;
        }
        // Code symbols/paths/flags embedded inside French prose (e.g. `foo_bar`, `src/hook.rs`, `a8m`, `denseCosine`).
        let has_code_punct =
            tok.contains('_') || tok.contains('/') || tok.contains("::") || tok.contains("--");
        let has_dot_ext = tok.contains('.') && tok.bytes().any(|b| b.is_ascii_alphabetic());
        let has_camel = tok.bytes().any(|b| b.is_ascii_lowercase())
            && tok.as_bytes()[1..].iter().any(|b| b.is_ascii_uppercase());
        if has_code_punct || has_dot_ext || has_camel {
            return true;
        }
    }
    false
}

/// Deterministic non-English query detector (#398, #401): matches non-ASCII Latin diacritics
/// (`U+00C0..=U+00D6`, `U+00D8..=U+00F6`, `U+00F8..=U+017F`), safe non-Latin scripts, or `>= 2`
/// function-word tokens within the same language (FR/DE/ES/PT, plus FR elisions), leaving
/// English prompts untouched (`0.50/0.50`).
#[must_use]
pub(super) fn is_non_english_query(query: &str) -> bool {
    if query
        .chars()
        .any(|c| is_latin_diacritic(c) || has_non_latin_script(c))
    {
        return true;
    }
    let bytes = query.as_bytes();
    let mut i = 0usize;
    let mut fr_count = 0usize;
    let mut de_count = 0usize;
    let mut es_count = 0usize;
    let mut pt_count = 0usize;
    let mut buf = [0u8; 12];
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let len = i - start;
        if len <= buf.len() {
            for (dst, &src) in buf[..len].iter_mut().zip(&bytes[start..i]) {
                *dst = src.to_ascii_lowercase();
            }
            if let Ok(tok) = std::str::from_utf8(&buf[..len]) {
                let rest = &bytes[i..];
                let has_elision_next = match rest {
                    [b'\'', next, ..] => next.is_ascii_alphabetic(),
                    [0xE2, 0x80, 0x99, next, ..] => next.is_ascii_alphabetic(),
                    _ => false,
                };
                if has_elision_next
                    && matches!(tok, "l" | "d" | "c" | "j" | "m" | "n" | "s" | "t" | "qu")
                {
                    fr_count += 1;
                }
                if FR_STOPS.binary_search(&tok).is_ok() {
                    fr_count += 1;
                }
                if DE_STOPS.binary_search(&tok).is_ok() {
                    de_count += 1;
                }
                if ES_STOPS.binary_search(&tok).is_ok() {
                    es_count += 1;
                }
                if PT_STOPS.binary_search(&tok).is_ok() {
                    pt_count += 1;
                }
                if fr_count >= 2 || de_count >= 2 || es_count >= 2 || pt_count >= 2 {
                    return true;
                }
            }
        }
    }
    false
}

/// Deterministic language bucket classifier used by language-aware verification policies (#745).
#[allow(dead_code)]
#[must_use]
pub(super) fn classify_query_language(query: &str) -> QueryLanguage {
    if query.trim().is_empty() {
        return QueryLanguage::Empty;
    }
    let mut has_non_latin = false;
    let mut has_fr_diacritic = false;
    let mut has_other_diacritic = false;
    let mut has_any_latin_diacritic = false;
    for c in query.chars() {
        if has_non_latin_script(c) {
            has_non_latin = true;
        }
        if is_latin_diacritic(c) {
            has_any_latin_diacritic = true;
        }
        if is_french_diacritic(c) {
            has_fr_diacritic = true;
        }
        if is_other_latin_diacritic(c) {
            has_other_diacritic = true;
        }
    }

    let bytes = query.as_bytes();
    let mut i = 0usize;
    let mut fr_count = 0usize;
    let mut de_count = 0usize;
    let mut es_count = 0usize;
    let mut pt_count = 0usize;
    let mut en_count = 0usize;
    let mut ascii_word_count = 0usize;
    let mut buf = [0u8; 12];
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let len = i - start;
        if len >= 2 {
            ascii_word_count += 1;
        }
        if len <= buf.len() {
            for (dst, &src) in buf[..len].iter_mut().zip(&bytes[start..i]) {
                *dst = src.to_ascii_lowercase();
            }
            if let Ok(tok) = std::str::from_utf8(&buf[..len]) {
                let rest = &bytes[i..];
                let has_elision_next = match rest {
                    [b'\'', next, ..] => next.is_ascii_alphabetic(),
                    [0xE2, 0x80, 0x99, next, ..] => next.is_ascii_alphabetic(),
                    _ => false,
                };
                if has_elision_next
                    && matches!(tok, "l" | "d" | "c" | "j" | "m" | "n" | "s" | "t" | "qu")
                {
                    fr_count += 1;
                }
                if FR_STOPS.binary_search(&tok).is_ok() {
                    fr_count += 1;
                }
                if DE_STOPS.binary_search(&tok).is_ok() {
                    de_count += 1;
                }
                if ES_STOPS.binary_search(&tok).is_ok() {
                    es_count += 1;
                }
                if PT_STOPS.binary_search(&tok).is_ok() {
                    pt_count += 1;
                }
                if EN_STOPS.binary_search(&tok).is_ok() {
                    en_count += 1;
                }
            }
        }
    }

    let fr_strong = fr_count >= 2 || (has_fr_diacritic && !has_other_diacritic && fr_count >= 1);
    let de_strong = de_count >= 2;
    let es_strong = es_count >= 2;
    let pt_strong = pt_count >= 2;
    let other_latin_strong = de_strong || es_strong || pt_strong || has_other_diacritic;
    let non_en_family_count = usize::from(fr_strong)
        + usize::from(de_strong)
        + usize::from(es_strong)
        + usize::from(pt_strong)
        + usize::from(has_non_latin);

    if non_en_family_count >= 2 || (has_non_latin && (fr_count >= 1 || other_latin_strong)) {
        return QueryLanguage::MixedLanguage;
    }
    if has_non_latin || other_latin_strong {
        return QueryLanguage::OtherNonEnglish;
    }
    if fr_strong || (has_fr_diacritic && !has_other_diacritic) {
        if en_count >= 1 || has_code_switch_token(query) {
            return QueryLanguage::CodeSwitchedFrEn;
        }
        return QueryLanguage::French;
    }
    if has_any_latin_diacritic {
        return QueryLanguage::OtherNonEnglish;
    }
    if en_count >= 1 || ascii_word_count >= 3 {
        return QueryLanguage::English;
    }
    QueryLanguage::Unknown
}

/// Return `true` when `manifest.json` identifies an English-only encoder (such as `Xenova/gte-small`).
#[must_use]
pub(super) fn is_english_only_model(manifest_json: &str) -> bool {
    let Ok(manifest) = ModelManifest::parse(manifest_json) else {
        return false;
    };
    manifest.hints.is_english_only()
}

/// Compute per-model z-score blend weights (#398): non-English queries gate out English-only
/// encoders when both multilingual and English-only models are present; English queries stay uniform.
#[must_use]
pub(super) fn model_z_weights(recipes: &[ResolvedModel], query: &str) -> Vec<f64> {
    let n = recipes.len();
    if n == 0 {
        return Vec::new();
    }
    let equal = vec![1.0 / n as f64; n];
    if n == 1 || !is_non_english_query(query) {
        return equal;
    }
    let en_flags: Vec<bool> = recipes
        .iter()
        .map(|(_, _, manifest)| is_english_only_model(manifest))
        .collect();
    let non_en = en_flags.iter().filter(|&&is_en| !is_en).count();
    if non_en == 0 || non_en == n {
        return equal;
    }
    let w_multi = 1.0 / non_en as f64;
    en_flags
        .into_iter()
        .map(|is_en| if is_en { 0.0 } else { w_multi })
        .collect()
}

#[allow(dead_code)]
fn normalized_weights(n: usize, active: &[usize]) -> Vec<f64> {
    let mut out = vec![0.0; n];
    if active.is_empty() {
        return out;
    }
    let w = 1.0 / active.len() as f64;
    for &idx in active {
        out[idx] = w;
    }
    out
}

/// Plan model execution and z-score weights assuming all resolved models are available (#745).
#[allow(dead_code)]
#[must_use]
pub(super) fn plan_verification(
    policy: VerificationPolicy,
    recipes: &[ResolvedModel],
    query: &str,
) -> VerificationPlan {
    let available = vec![true; recipes.len()];
    plan_verification_with_availability(policy, recipes, &available, query)
}

/// Plan model execution and z-score weights given explicit per-model availability (#745).
#[allow(dead_code)]
#[must_use]
pub(super) fn plan_verification_with_availability(
    policy: VerificationPolicy,
    recipes: &[ResolvedModel],
    available: &[bool],
    query: &str,
) -> VerificationPlan {
    let n = recipes.len();
    let language = classify_query_language(query);
    let avail_indices: Vec<usize> = (0..n)
        .filter(|&i| available.get(i).copied().unwrap_or(false))
        .collect();
    let any_unavailable = avail_indices.len() < n;

    if avail_indices.is_empty() {
        return VerificationPlan {
            policy,
            language,
            primary_indices: Vec::new(),
            lazy_verify_indices: Vec::new(),
            skipped_indices: (0..n).collect(),
            active_z_weights: vec![0.0; n],
            primary_z_weights: vec![0.0; n],
            fallback_used: true,
            lazy_margin_threshold: None,
        };
    }

    let en_flags: Vec<bool> = recipes
        .iter()
        .map(|(_, _, manifest)| is_english_only_model(manifest))
        .collect();
    let avail_multi: Vec<usize> = avail_indices
        .iter()
        .copied()
        .filter(|&i| !en_flags[i])
        .collect();
    let avail_en: Vec<usize> = avail_indices
        .iter()
        .copied()
        .filter(|&i| en_flags[i])
        .collect();

    match policy {
        VerificationPolicy::CurrentEnsemble => {
            let weights = if !any_unavailable {
                model_z_weights(recipes, query)
            } else if is_non_english_query(query) && !avail_multi.is_empty() {
                normalized_weights(n, &avail_multi)
            } else {
                normalized_weights(n, &avail_indices)
            };
            let skipped = (0..n)
                .filter(|i| !avail_indices.contains(i))
                .collect::<Vec<_>>();
            VerificationPlan {
                policy,
                language,
                primary_indices: avail_indices,
                lazy_verify_indices: Vec::new(),
                skipped_indices: skipped,
                active_z_weights: weights.clone(),
                primary_z_weights: weights,
                fallback_used: any_unavailable,
                lazy_margin_threshold: None,
            }
        }
        VerificationPolicy::LazyVerification => {
            let (primary, lazy, threshold, fallback) = match language {
                QueryLanguage::French | QueryLanguage::OtherNonEnglish => {
                    if !avail_multi.is_empty() {
                        (avail_multi, Vec::new(), None, any_unavailable)
                    } else {
                        (avail_indices.clone(), Vec::new(), None, true)
                    }
                }
                QueryLanguage::CodeSwitchedFrEn | QueryLanguage::MixedLanguage => {
                    if !avail_multi.is_empty() && !avail_en.is_empty() {
                        (
                            avail_multi,
                            avail_en,
                            Some(LAZY_VERIFY_MARGIN_THRESHOLD),
                            any_unavailable,
                        )
                    } else {
                        (avail_indices.clone(), Vec::new(), None, true)
                    }
                }
                QueryLanguage::English | QueryLanguage::Unknown | QueryLanguage::Empty => {
                    (avail_indices.clone(), Vec::new(), None, any_unavailable)
                }
            };
            let mut active = primary.clone();
            active.extend_from_slice(&lazy);
            active.sort_unstable();
            let skipped = (0..n).filter(|i| !active.contains(i)).collect::<Vec<_>>();
            let active_z_weights = normalized_weights(n, &active);
            let primary_z_weights = normalized_weights(n, &primary);
            VerificationPlan {
                policy,
                language,
                primary_indices: primary,
                lazy_verify_indices: lazy,
                skipped_indices: skipped,
                active_z_weights,
                primary_z_weights,
                fallback_used: fallback,
                lazy_margin_threshold: threshold,
            }
        }
        VerificationPolicy::RecalibratedSingleModel => {
            let (chosen, fallback) = match language {
                QueryLanguage::English => {
                    if let Some(&idx) = avail_en.first() {
                        (idx, any_unavailable)
                    } else {
                        (avail_multi[0], true)
                    }
                }
                QueryLanguage::French
                | QueryLanguage::CodeSwitchedFrEn
                | QueryLanguage::OtherNonEnglish
                | QueryLanguage::MixedLanguage
                | QueryLanguage::Unknown
                | QueryLanguage::Empty => {
                    if let Some(&idx) = avail_multi.first() {
                        (idx, any_unavailable)
                    } else {
                        (avail_en[0], true)
                    }
                }
            };
            let primary = vec![chosen];
            let skipped = (0..n).filter(|&i| i != chosen).collect::<Vec<_>>();
            let weights = normalized_weights(n, &primary);
            VerificationPlan {
                policy,
                language,
                primary_indices: primary,
                lazy_verify_indices: Vec::new(),
                skipped_indices: skipped,
                active_z_weights: weights.clone(),
                primary_z_weights: weights,
                fallback_used: fallback,
                lazy_margin_threshold: None,
            }
        }
    }
}
