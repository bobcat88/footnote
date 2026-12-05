//! Query-language detection that gates English-only encoders out of non-English queries (#398, #401).
use super::search::ResolvedModel;
use crate::manifest::ModelManifest;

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn stop_word_tables_are_sorted_unique_and_fit_buffer() {
        assert_eq!(FR_STOPS.len(), 75);
        for (name, table) in [
            ("FR_STOPS", FR_STOPS),
            ("DE_STOPS", DE_STOPS),
            ("ES_STOPS", ES_STOPS),
            ("PT_STOPS", PT_STOPS),
        ] {
            assert!(!table.is_empty(), "{name} must not be empty");
            for &word in table {
                assert!(
                    word.len() <= 12 && word.is_ascii(),
                    "{name} word {word:?} must be ASCII and <= 12 bytes"
                );
            }
            for w in table.windows(2) {
                assert!(w[0] < w[1], "{name} must be strictly sorted: {w:?}");
            }
        }
    }

    #[test]
    fn non_english_query_detector_matches_mem35_and_multiscript_rules() {
        // French diacritics, stops, and elisions (#398)
        assert!(is_non_english_query("système de cache mémoire"));
        assert!(is_non_english_query("À propos du modèle"));
        assert!(is_non_english_query("Œuvre et cœur"));
        assert!(is_non_english_query(
            "comment configurer le filtre sans casser"
        ));
        assert!(is_non_english_query("C'est un test pour la memoire"));
        assert!(is_non_english_query("l’API et les erreurs"));
        assert!(is_non_english_query("qu'on garde le seuil"));
        assert!(is_non_english_query("d'une session"));

        // Non-Latin scripts (#401)
        assert!(is_non_english_query("как настроить локальный кеш")); // Cyrillic
        assert!(is_non_english_query("ローカル検索のキャッシュ設定")); // Japanese Kana + CJK
        assert!(is_non_english_query("本地向量检索缓存配置")); // Chinese CJK
        assert!(is_non_english_query("إعدادات ذاكرة التخزين المؤقت")); // Arabic
        assert!(is_non_english_query("로컬 검색 캐시 설정")); // Hangul
        assert!(is_non_english_query("स्थानीय खोज कैश सेटिंग्स")); // Devanagari
        assert!(is_non_english_query("הגדרות מטמון חיפוש")); // Hebrew
        assert!(is_non_english_query("การตั้งค่าแคชการค้นหา")); // Thai
        assert!(is_non_english_query("քեշի կարգավորում")); // Armenian
        assert!(is_non_english_query("ქეშის პარამეტრები")); // Georgian
        assert!(is_non_english_query("የፍለጋ ቅንብሮች")); // Ethiopic
        assert!(is_non_english_query("ការកំណត់ឃ្លាំងសម្ងាត់")); // Khmer

        // Accented and unaccented DE / ES / PT (#401)
        assert!(is_non_english_query(
            "Wie funktioniert die Speichersuche für große Dateien?"
        ));
        assert!(is_non_english_query(
            "wie kann ich den cache ohne fehler leeren"
        ));
        assert!(is_non_english_query(
            "¿Cómo funciona la búsqueda semántica?"
        ));
        assert!(is_non_english_query(
            "como puedo configurar los filtros desde aqui"
        ));
        assert!(is_non_english_query("Como configurar a memória semântica?"));
        assert!(is_non_english_query("como fazer uma busca sem perder nada"));

        // English queries, single-word non-triggers, cross-language singles, and Greek/math symbols
        assert!(!is_non_english_query("don't fail on it's path"));
        assert!(!is_non_english_query("user's hook recall latency"));
        assert!(!is_non_english_query(
            "how does resident daemon unload work"
        ));
        assert!(!is_non_english_query("l'API"));
        assert!(!is_non_english_query("uber driver config"));
        assert!(!is_non_english_query("oder latency"));
        assert!(!is_non_english_query("como status"));
        assert!(!is_non_english_query("agora deploy"));
        // 1 DE stop ('oder') + 1 ES stop ('como') must NOT sum across languages
        assert!(!is_non_english_query("oder como"));
        // Greek & math/scientific symbols must stay on 0.50/0.50 (SciFact EN)
        assert!(!is_non_english_query(
            "β-cells produce α × β insulin ÷ glucose"
        ));
        assert!(!is_non_english_query(
            "ΔG ≤ 0 and σ ≥ 1.5 µm → steady state — note…"
        ));
    }

    #[test]
    fn model_z_weights_gates_english_only_model_in_any_order_and_falls_back_safely() {
        let bekko = (
            PathBuf::from("bekko-a8m"),
            "id-bekko".to_string(),
            r#"{"repository":"hotchpotch/bekko-embedding-v1-a8m","dimension":384}"#.to_string(),
        );
        let gte = (
            PathBuf::from("gte-small"),
            "id-gte".to_string(),
            r#"{"repository":"Xenova/gte-small","dimension":384}"#.to_string(),
        );
        let minilm = (
            PathBuf::from("minilm"),
            "id-minilm".to_string(),
            r#"{"repository":"Xenova/paraphrase-multilingual-MiniLM-L12-v2","languages":["en","fr"],"dimension":384}"#.to_string(),
        );
        let custom_en = (
            PathBuf::from("custom-en"),
            "id-custom-en".to_string(),
            r#"{"language":"en","dimension":384}"#.to_string(),
        );

        assert_eq!(
            model_z_weights(&[bekko.clone(), gte.clone()], "resident daemon unload"),
            vec![0.5, 0.5]
        );
        assert_eq!(
            model_z_weights(
                &[bekko.clone(), gte.clone()],
                "mémoire interlingue du projet"
            ),
            vec![1.0, 0.0]
        );
        assert_eq!(
            model_z_weights(
                &[gte.clone(), bekko.clone()],
                "comment garde-t-on le filtre sans casser"
            ),
            vec![0.0, 1.0]
        );
        assert_eq!(
            model_z_weights(
                &[bekko.clone(), minilm.clone(), custom_en.clone()],
                "requête de test"
            ),
            vec![0.5, 0.5, 0.0]
        );
        assert_eq!(
            model_z_weights(std::slice::from_ref(&gte), "mémoire du projet"),
            vec![1.0]
        );
        assert_eq!(
            model_z_weights(&[bekko.clone(), minilm.clone()], "mémoire du projet"),
            vec![0.5, 0.5]
        );
        assert_eq!(
            model_z_weights(&[gte, custom_en], "mémoire du projet"),
            vec![0.5, 0.5]
        );
    }
}
