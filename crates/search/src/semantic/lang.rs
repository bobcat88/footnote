//! Query-language detection that gates English-only encoders out of non-English queries (#398, #401).
use super::*;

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

/// Deterministic non-English query detector (#398, #401): matches non-ASCII Latin diacritics
/// (`U+00C0..=U+00D6`, `U+00D8..=U+00F6`, `U+00F8..=U+017F`), safe non-Latin scripts, or `>= 2`
/// function-word tokens within the same language (FR/DE/ES/PT, plus FR elisions), leaving
/// English prompts untouched (`0.50/0.50`).
#[must_use]
pub(super) fn is_non_english_query(query: &str) -> bool {
    if query.chars().any(|c| {
        matches!(c, '\u{00C0}'..='\u{00D6}' | '\u{00D8}'..='\u{00F6}' | '\u{00F8}'..='\u{017F}')
            || has_non_latin_script(c)
    }) {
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
