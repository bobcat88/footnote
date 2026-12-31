//! Read-time ordering of an unlinked replacement ahead of the note it updates (#1275). Nothing is written: a `supersedes`
//! link is only ever saved when the writer states it.

use std::sync::LazyLock;

use aho_corasick::AhoCorasick;

use crate::dates::parse_days;

/// What the guards read from one ranked hit, in rank order.
pub(super) struct Note<'a> {
    pub scope: &'a str,
    pub observed_at: &'a str,
    pub text: &'a str,
    /// A `locked` or `binding` rule, a member of an explicit correction chain, or a hit the query did not find itself:
    /// it neither moves nor is passed.
    pub fixed: bool,
}

/// How a note says that it replaces an earlier state (English and French, accents folded).
const REPLACEMENT_CUES: &[&str] = &[
    "now uses",
    "now use",
    "now using",
    "now runs",
    "now lives",
    "now goes",
    "now go",
    "now points",
    "now listens",
    "now on",
    "now at",
    "now in",
    "now is",
    "is now",
    "are now",
    "switched to",
    "switched from",
    "moved to",
    "moved from",
    "migrated to",
    "migrated from",
    "changed to",
    "changed from",
    "updated to",
    "upgraded to",
    "upgraded from",
    "rotated to",
    "renamed to",
    "replaced",
    "replaces",
    "instead of",
    "no longer",
    "desormais",
    "dorenavant",
    "maintenant",
    "remplace",
    "remplacee",
    "remplaces",
    "passe a",
    "passe au",
    "passe aux",
    "passe sur",
    "passe en",
    "passee a",
    "passee au",
    "passes a",
    "passes au",
    "migre vers",
    "migre sur",
    "bascule sur",
    "bascule vers",
    "au lieu de",
    "a la place de",
    "n est plus",
    "n utilise plus",
    "n utilisons plus",
];

/// A query asking for an earlier state keeps the retrieval order.
const HISTORY_CUES: &[&str] = &[
    "previous",
    "previously",
    "before",
    "used to",
    "old",
    "older",
    "former",
    "formerly",
    "earlier",
    "original",
    "originally",
    "initially",
    "prior",
    "past",
    "history",
    "historical",
    "timeline",
    "changelog",
    "last time",
    "avant",
    "auparavant",
    "anciennement",
    "ancien",
    "ancienne",
    "anciens",
    "anciennes",
    "precedemment",
    "precedent",
    "precedente",
    "historique",
    "chronologie",
    "autrefois",
    "jadis",
    "a l origine",
    "initialement",
    "etait",
    "utilisait",
    "utilisions",
];

/// Function words and update wording (English, French), which name no subject.
const NOT_SUBJECT: &[&str] = &[
    "and",
    "are",
    "can",
    "does",
    "for",
    "from",
    "how",
    "the",
    "this",
    "that",
    "what",
    "when",
    "where",
    "which",
    "who",
    "why",
    "was",
    "with",
    "our",
    "their",
    "its",
    "has",
    "have",
    "you",
    "your",
    "not",
    "but",
    "all",
    "any",
    "into",
    "onto",
    "les",
    "des",
    "une",
    "aux",
    "est",
    "sont",
    "nous",
    "elle",
    "ils",
    "pas",
    "plus",
    "pour",
    "par",
    "sur",
    "sous",
    "dans",
    "avec",
    "sans",
    "que",
    "qui",
    "quoi",
    "quel",
    "quelle",
    "quels",
    "quelles",
    "cette",
    "ces",
    "son",
    "ses",
    "leur",
    "notre",
    "nos",
    "votre",
    "vos",
    "mon",
    "mes",
    "ont",
    "use",
    "uses",
    "used",
    "using",
    "utilise",
    "utilisons",
    "now",
    "new",
    "nouveau",
    "nouvelle",
    "current",
    "currently",
    "actuel",
    "actuelle",
    "switched",
    "moved",
    "migrated",
    "changed",
    "updated",
    "upgraded",
    "replaced",
    "replaces",
    "instead",
    "longer",
    "desormais",
    "dorenavant",
    "maintenant",
    "remplace",
    "remplacee",
    "passe",
    "passee",
    "bascule",
    "migre",
    "lieu",
];

/// Lowercased words with accents folded, each with one space on both sides.
fn padded_words(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push(' ');
    for ch in s.chars().flat_map(char::to_lowercase) {
        match ch {
            'à' | 'â' | 'ä' | 'á' => out.push('a'),
            'ç' => out.push('c'),
            'é' | 'è' | 'ê' | 'ë' => out.push('e'),
            'î' | 'ï' | 'í' => out.push('i'),
            'ô' | 'ö' | 'ó' => out.push('o'),
            'ù' | 'û' | 'ü' | 'ú' => out.push('u'),
            'œ' => out.push_str("oe"),
            c if c.is_alphanumeric() => out.push(c),
            _ if !out.ends_with(' ') => out.push(' '),
            _ => {}
        }
    }
    if !out.ends_with(' ') {
        out.push(' ');
    }
    out
}

/// One pass over [`padded_words`] text, matching whole words only.
#[expect(clippy::expect_used, reason = "static cue lists are infallible")]
fn cue_matcher(cues: &[&str]) -> AhoCorasick {
    AhoCorasick::new(cues.iter().map(|cue| format!(" {cue} "))).expect("static cues build")
}

static REPLACEMENT: LazyLock<AhoCorasick> = LazyLock::new(|| cue_matcher(REPLACEMENT_CUES));
static HISTORY: LazyLock<AhoCorasick> = LazyLock::new(|| cue_matcher(HISTORY_CUES));

/// The words that can name a subject or property: no function words, update wording or bare numbers.
fn subject_words(padded: &str) -> Vec<&str> {
    let mut words: Vec<&str> = padded
        .split_ascii_whitespace()
        .filter(|w| {
            w.chars().count() >= 3
                && !w.bytes().all(|b| b.is_ascii_digit())
                && !NOT_SUBJECT.contains(w)
        })
        .collect();
    words.sort_unstable();
    words.dedup();
    words
}

/// Equal, or sharing their first five characters (`deploy`, `deployments`), or one being the other's plural.
fn same_word(a: &str, b: &str) -> bool {
    a == b
        || a.strip_suffix('s') == Some(b)
        || b.strip_suffix('s') == Some(a)
        || a.as_bytes()
            .first_chunk::<5>()
            .is_some_and(|head| b.as_bytes().first_chunk::<5>() == Some(head))
}

fn contains_word(words: &[&str], word: &str) -> bool {
    words.iter().any(|w| same_word(w, word))
}

/// Whether `new` is about what `old` states: at least three shared words (say an entity, a property and one more) covering
/// two thirds of the shorter note, and no word of the query that only the older note has (it asks about a property the
/// newer one does not mention).
fn same_subject(old: &[&str], new: &[&str], query: &[&str]) -> bool {
    let shared = old.iter().filter(|w| contains_word(new, w)).count();
    shared >= 3
        && shared * 3 >= old.len().min(new.len()) * 2
        && !query
            .iter()
            .any(|q| contains_word(old, q) && !contains_word(new, q))
}

/// The calendar day of an `observed_at` date or timestamp.
fn day(observed_at: &str) -> Option<i64> {
    observed_at.get(..10).and_then(parse_days)
}

/// The visit order of `notes` that puts each unlinked replacement right before the note it updates, or `None` when the
/// retrieval order stands. A pair needs one scope, a strictly later date, replacement wording in the newer note, a shared
/// subject, a query that does not ask for the past, and neither side [`Note::fixed`].
pub(super) fn replacement_order(query: &str, notes: &[Note<'_>]) -> Option<Vec<usize>> {
    if notes.len() < 2 {
        return None;
    }
    let query = padded_words(query);
    if HISTORY.is_match(&query) {
        return None;
    }
    let newer: Vec<(usize, i64, String)> = notes
        .iter()
        .enumerate()
        .filter(|(_, n)| !n.fixed)
        .filter_map(|(i, n)| {
            let padded = padded_words(n.text);
            REPLACEMENT
                .is_match(&padded)
                .then_some(())
                .and_then(|()| day(n.observed_at))
                .map(|days| (i, days, padded))
        })
        .collect();
    if newer.is_empty() {
        return None;
    }
    let query = subject_words(&query);
    let newer: Vec<(usize, i64, Vec<&str>)> = newer
        .iter()
        .map(|(i, days, padded)| (*i, *days, subject_words(padded)))
        .collect();

    let mut replaced_by: Vec<Vec<usize>> = vec![Vec::new(); notes.len()];
    let mut moves = false;
    for (old, note) in notes.iter().enumerate() {
        if note.fixed {
            continue;
        }
        let Some(old_days) = day(note.observed_at) else {
            continue;
        };
        let padded = padded_words(note.text);
        let words = subject_words(&padded);
        let mut found: Vec<(usize, i64)> = newer
            .iter()
            .filter(|(new, days, new_words)| {
                *days > old_days
                    && notes[*new].scope == note.scope
                    && same_subject(&words, new_words, &query)
            })
            .map(|(new, days, _)| (*new, *days))
            .collect();
        found.sort_by_key(|&(at, days)| (std::cmp::Reverse(days), at));
        moves |= found.iter().any(|&(new, _)| new > old);
        replaced_by[old] = found.into_iter().map(|(new, _)| new).collect();
    }
    if !moves {
        return None;
    }

    // Dates strictly increase along an edge, so the walk cannot cycle.
    fn visit(i: usize, replaced_by: &[Vec<usize>], seen: &mut [bool], order: &mut Vec<usize>) {
        if std::mem::replace(&mut seen[i], true) {
            return;
        }
        for &new in &replaced_by[i] {
            visit(new, replaced_by, seen, order);
        }
        order.push(i);
    }
    let mut seen = vec![false; notes.len()];
    let mut order = Vec::with_capacity(notes.len());
    for i in 0..notes.len() {
        visit(i, &replaced_by, &mut seen, &mut order);
    }
    Some(order)
}
