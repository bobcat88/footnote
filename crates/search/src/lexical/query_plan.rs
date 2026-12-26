//! Pre-stem EN/FR stopword classification and lexical query planning.
use std::collections::BTreeSet;
use std::sync::OnceLock;
use tantivy::tokenizer::{
    AsciiFoldingFilter, Language, LowerCaser, RawTokenizer, RemoveLongFilter, Stemmer,
    TextAnalyzer, TokenStream,
};

use super::analyzer::SubwordTokenizer;

/// Multiplier applied to pure EN/FR function words when a query has at least two content terms.
/// Frozen from `#1065` pre-registered dev ablation (zero schema change, `SCHEMA_VERSION = 4`).
pub(crate) const STOPWORD_WEIGHT: f32 = 0.15;

/// Maximum number of live candidate chunks inspected for path-only source aggregation.
pub(crate) const K_RERANK: usize = 64;

/// Diminishing weight for secondary chunks of the same source (`s_1 + beta*s_2 + beta^2*s_3`)
/// under `per_source == Some(1)`. Frozen from `#1065` pre-registered dev ablation.
pub(crate) const SECONDARY_CHUNK_BETA: f64 = 0.20;

/// Sorted EN + FR function words (lowercased, ASCII-folded, checked *before* English stemming).
/// Checking pre-stem prevents collisions such as French `"dans"` -> `"dan"` against the name `"Dan"`.
const STOPWORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "ai",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "aren",
    "as",
    "at",
    "au",
    "aux",
    "avait",
    "avec",
    "avoir",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "ce",
    "ces",
    "cet",
    "cette",
    "comme",
    "comment",
    "could",
    "dans",
    "de",
    "des",
    "did",
    "didn",
    "do",
    "does",
    "doesn",
    "doing",
    "don",
    "done",
    "down",
    "du",
    "during",
    "each",
    "elle",
    "elles",
    "en",
    "est",
    "et",
    "etaient",
    "etait",
    "ete",
    "etre",
    "eu",
    "few",
    "for",
    "from",
    "further",
    "had",
    "hadn",
    "has",
    "hasn",
    "have",
    "haven",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "il",
    "ils",
    "in",
    "into",
    "is",
    "isn",
    "it",
    "its",
    "itself",
    "je",
    "just",
    "la",
    "le",
    "les",
    "leur",
    "leurs",
    "ll",
    "lui",
    "ma",
    "mais",
    "me",
    "mes",
    "might",
    "mon",
    "more",
    "most",
    "must",
    "my",
    "myself",
    "ne",
    "no",
    "nor",
    "nos",
    "not",
    "notre",
    "nous",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "ont",
    "or",
    "other",
    "ou",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "par",
    "pas",
    "plus",
    "pour",
    "que",
    "quel",
    "quelle",
    "quelles",
    "quels",
    "qui",
    "quoi",
    "re",
    "s",
    "same",
    "sans",
    "se",
    "ses",
    "she",
    "should",
    "shouldn",
    "so",
    "some",
    "son",
    "sont",
    "sous",
    "such",
    "sur",
    "t",
    "ta",
    "tes",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "toi",
    "ton",
    "too",
    "tous",
    "tout",
    "toute",
    "toutes",
    "tu",
    "un",
    "under",
    "une",
    "until",
    "up",
    "ve",
    "very",
    "vos",
    "votre",
    "vous",
    "was",
    "wasn",
    "we",
    "were",
    "weren",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "won",
    "would",
    "wouldn",
    "y",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

#[inline]
pub(crate) fn is_stopword(folded_lower: &str) -> bool {
    STOPWORDS.binary_search(&folded_lower).is_ok()
}

/// Stemmed query terms partitioned into content terms and pure stopwords.
/// If a stemmed term occurs in the query both as a stopword and as a non-stopword,
/// it is placed in `content` and excluded from `stops`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryPlan {
    pub content: Vec<String>,
    pub stops: Vec<String>,
    pub all_terms: Vec<String>,
}

fn pre_stem_analyzer() -> TextAnalyzer {
    static CACHE: OnceLock<TextAnalyzer> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            TextAnalyzer::builder(SubwordTokenizer::default())
                .filter(RemoveLongFilter::limit(40))
                .filter(LowerCaser)
                .filter(AsciiFoldingFilter)
                .build()
        })
        .clone()
}

fn stem_analyzer() -> TextAnalyzer {
    static CACHE: OnceLock<TextAnalyzer> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            TextAnalyzer::builder(RawTokenizer::default())
                .filter(Stemmer::new(Language::English))
                .build()
        })
        .clone()
}

thread_local! {
    static PRE_STEM: std::cell::RefCell<TextAnalyzer> =
        std::cell::RefCell::new(pre_stem_analyzer());
    static STEMMER: std::cell::RefCell<TextAnalyzer> =
        std::cell::RefCell::new(stem_analyzer());
}

fn stem_folded_token(folded: &str) -> String {
    STEMMER.with(|cell| {
        let mut analyzer = cell.borrow_mut();
        let mut stream = analyzer.token_stream(folded);
        if stream.advance() {
            stream.token().text.clone()
        } else {
            folded.to_string()
        }
    })
}

/// Partition `query` into stemmed `content`, `stops`, and `all_terms` sets (all sorted, deduplicated).
#[must_use]
pub(crate) fn plan_query(query: &str) -> QueryPlan {
    let mut content = BTreeSet::new();
    let mut stops = BTreeSet::new();
    PRE_STEM.with(|cell| {
        let mut analyzer = cell.borrow_mut();
        let mut stream = analyzer.token_stream(query);
        while stream.advance() {
            let folded = &stream.token().text;
            let stop = is_stopword(folded);
            let stemmed = stem_folded_token(folded);
            if stop {
                if !content.contains(stemmed.as_str()) {
                    stops.insert(stemmed);
                }
            } else {
                stops.remove(stemmed.as_str());
                content.insert(stemmed);
            }
        }
    });
    let all_terms: BTreeSet<String> = content.iter().chain(stops.iter()).cloned().collect();
    QueryPlan {
        content: content.into_iter().collect(),
        stops: stops.into_iter().collect(),
        all_terms: all_terms.into_iter().collect(),
    }
}

/// Body-term weight for `term` given `plan` (shared between indexed Tantivy search and `tail_hits`).
#[inline]
#[must_use]
pub(crate) fn body_term_weight(
    plan: &QueryPlan,
    stop_set: &std::collections::HashSet<&str>,
    term: &str,
) -> f32 {
    if plan.content.len() >= 2 && stop_set.contains(term) {
        STOPWORD_WEIGHT
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexical::analyzer::analyzer;

    #[test]
    fn stopwords_list_is_strictly_sorted_and_ascii_folded() {
        assert!(STOPWORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(
            STOPWORDS
                .iter()
                .all(|w| w.is_ascii() && *w == w.to_ascii_lowercase())
        );
    }

    #[test]
    fn pre_stem_classification_avoids_dan_dans_collision_and_keeps_identifiers() {
        let dans_only = plan_query("dans le salon");
        assert!(dans_only.stops.contains(&"dan".to_string()));
        assert!(!dans_only.content.contains(&"dan".to_string()));

        let dan_only = plan_query("Dan project note");
        assert!(dan_only.content.contains(&"dan".to_string()));
        assert!(!dan_only.stops.contains(&"dan".to_string()));

        let both = plan_query("Dan dans salon");
        assert!(both.content.contains(&"dan".to_string()));
        assert!(!both.stops.contains(&"dan".to_string()));

        let ids = plan_query("run_flags RunFlags HTTPServer");
        for tok in ["run", "flag", "runflag", "http", "server", "httpserver"] {
            assert!(
                ids.content.contains(&tok.to_string()),
                "missing {tok} in {:?}",
                ids.content
            );
        }
        assert!(ids.stops.is_empty());

        let all_stops = plan_query("the and of");
        assert!(all_stops.content.is_empty());
        assert_eq!(all_stops.all_terms.len(), 3);
        let stop_set: std::collections::HashSet<&str> =
            all_stops.stops.iter().map(String::as_str).collect();
        assert_eq!(body_term_weight(&all_stops, &stop_set, "the"), 1.0);

        let one_content = plan_query("what is rust");
        assert_eq!(one_content.content, vec!["rust"]);
        let stop_set: std::collections::HashSet<&str> =
            one_content.stops.iter().map(String::as_str).collect();
        assert_eq!(body_term_weight(&one_content, &stop_set, "what"), 1.0);

        let two_content = plan_query("what is rust memory");
        let stop_set: std::collections::HashSet<&str> =
            two_content.stops.iter().map(String::as_str).collect();
        assert_eq!(
            body_term_weight(&two_content, &stop_set, "what"),
            STOPWORD_WEIGHT
        );
        assert_eq!(body_term_weight(&two_content, &stop_set, "rust"), 1.0);
    }

    #[test]
    fn plan_query_all_terms_matches_main_analyzer() {
        for sample in [
            "What did I say about HTTPServer and l'élève dans Paris?",
            "où est le fichier run_flags.rs?",
            "was Dan here with his laptop",
        ] {
            let mut expected = BTreeSet::new();
            let mut a = analyzer();
            let mut s = a.token_stream(sample);
            while s.advance() {
                expected.insert(s.token().text.clone());
            }
            let plan = plan_query(sample);
            let actual: BTreeSet<String> = plan.all_terms.into_iter().collect();
            assert_eq!(actual, expected, "mismatch for {sample:?}");
        }
    }
}
