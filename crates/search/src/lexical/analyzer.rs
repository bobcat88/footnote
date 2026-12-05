use std::sync::OnceLock;
use tantivy::{
    schema::{FAST, Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions},
    tokenizer::{
        AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, Stemmer, TextAnalyzer, Token,
        TokenStream, Tokenizer,
    },
};

pub(super) const ANALYZER: &str = "footnote_subword_v2";

/// Words of letters, digits and `_`. A word with parts (`run_flags`, `RunFlags`, `HTTPServer`) gives each part and the parts
/// joined, so every spelling of an identifier shares its tokens: `run_flags`, `RunFlags` and `RUN_FLAGS` all give `run`,
/// `flags` and `runflags` (#678). A word without parts gives itself, as the plain word tokenizer did.
#[derive(Clone, Default)]
pub(super) struct SubwordTokenizer {
    token: Token,
}
pub(super) struct SubwordStream<'a> {
    text: &'a str,
    /// Where the search for the next word starts.
    scan: usize,
    /// The word being cut into parts, as a byte range.
    word: Option<(usize, usize)>,
    /// Where the search for the next part of `word` starts.
    cur: usize,
    /// How many parts of `word` were given.
    parts: usize,
    token: &'a mut Token,
}
/// True for French vowels (including accented forms) and silent `h`, which trigger orthographic elision.
fn is_french_vowel_or_h(c: char) -> bool {
    matches!(
        c,
        'a' | 'e'
            | 'i'
            | 'o'
            | 'u'
            | 'y'
            | 'h'
            | 'A'
            | 'E'
            | 'I'
            | 'O'
            | 'U'
            | 'Y'
            | 'H'
            | 'à'
            | 'â'
            | 'ä'
            | 'é'
            | 'è'
            | 'ê'
            | 'ë'
            | 'î'
            | 'ï'
            | 'ô'
            | 'ö'
            | 'ù'
            | 'û'
            | 'ü'
            | 'ÿ'
            | 'œ'
            | 'æ'
            | 'À'
            | 'Â'
            | 'Ä'
            | 'É'
            | 'È'
            | 'Ê'
            | 'Ë'
            | 'Î'
            | 'Ï'
            | 'Ô'
            | 'Ö'
            | 'Ù'
            | 'Û'
            | 'Ü'
            | 'Ÿ'
            | 'Œ'
            | 'Æ'
    )
}

/// True when `text[from..to]` is a French elision prefix (`l'`, `d'`, `c'`, `j'`, `m'`, `n'`, `s'`, `t'`, `qu'`,
/// `jusqu'`, `lorsqu'`, `puisqu'`, `quoiqu'`) immediately before `'`/`’` followed by a French vowel or `h`, and not itself
/// preceded by an apostrophe (#79 / ADR 0005). Leaves English contractions (`don't`, `user's`, `M's`, `I'm`), standalone
/// letters (`Vitamin C`, `T cell`, `fn f(x)`), and code identifiers untouched.
fn is_french_elision_prefix(text: &str, from: usize, to: usize) -> bool {
    let mut after = text[to..].chars();
    let Some(apos) = after.next() else {
        return false;
    };
    if apos != '\'' && apos != '\u{2019}' {
        return false;
    }
    if !after.next().is_some_and(is_french_vowel_or_h) {
        return false;
    }
    if text[..from]
        .chars()
        .next_back()
        .is_some_and(|c| c == '\'' || c == '\u{2019}')
    {
        return false;
    }
    let word = &text[from..to];
    if word.len() > 6 || !word.is_ascii() {
        return false;
    }
    word.eq_ignore_ascii_case("l")
        || word.eq_ignore_ascii_case("d")
        || word.eq_ignore_ascii_case("c")
        || word.eq_ignore_ascii_case("j")
        || word.eq_ignore_ascii_case("m")
        || word.eq_ignore_ascii_case("n")
        || word.eq_ignore_ascii_case("s")
        || word.eq_ignore_ascii_case("t")
        || word.eq_ignore_ascii_case("qu")
        || word.eq_ignore_ascii_case("jusqu")
        || word.eq_ignore_ascii_case("lorsqu")
        || word.eq_ignore_ascii_case("puisqu")
        || word.eq_ignore_ascii_case("quoiqu")
}

/// The next word of `text[at..]` (letters, digits and `_`) as a byte range.
fn next_word(text: &str, at: usize) -> Option<(usize, usize)> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let from = at + text[at..].find(is_word)?;
    let to = text[from..]
        .find(|c| !is_word(c))
        .map_or(text.len(), |i| from + i);
    Some((from, to))
}
/// The next part of the word ending at `to`, scanning from `*cur`. Cuts at `_`, where the case goes from lower to upper
/// (`hashMap`) and where a run of capitals ends before a lower-case letter (`HTTPServer`); digits stay with their letters
/// (`ed25519`).
fn next_part(text: &str, to: usize, cur: &mut usize) -> Option<(usize, usize)> {
    let word = &text[..to];
    let from = *cur + word[*cur..].find(|c| c != '_')?;
    let mut chars = word[from..].char_indices().peekable();
    let mut prev = chars.next()?.1;
    while let Some((i, c)) = chars.next() {
        let at = from + i;
        let next_lower = chars.peek().is_some_and(|&(_, n)| n.is_lowercase());
        if c == '_'
            || (c.is_uppercase() && (prev.is_lowercase() || (prev.is_uppercase() && next_lower)))
        {
            *cur = at;
            return Some((from, at));
        }
        prev = c;
    }
    *cur = to;
    Some((from, to))
}
impl Tokenizer for SubwordTokenizer {
    type TokenStream<'a> = SubwordStream<'a>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> SubwordStream<'a> {
        self.token.reset();
        SubwordStream {
            text,
            scan: 0,
            word: None,
            cur: 0,
            parts: 0,
            token: &mut self.token,
        }
    }
}
impl SubwordStream<'_> {
    fn emit(&mut self, from: usize, to: usize) -> bool {
        self.token.offset_from = from;
        self.token.offset_to = to;
        self.token.position = self.token.position.wrapping_add(1);
        true
    }
}
impl TokenStream for SubwordStream<'_> {
    fn advance(&mut self) -> bool {
        loop {
            let Some((from, to)) = self.word else {
                let Some((from, to)) = next_word(self.text, self.scan) else {
                    return false;
                };
                self.scan = to;
                if !is_french_elision_prefix(self.text, from, to) {
                    self.word = Some((from, to));
                    self.cur = from;
                    self.parts = 0;
                }
                continue;
            };
            if let Some((a, b)) = next_part(self.text, to, &mut self.cur) {
                self.parts += 1;
                self.token.text.clear();
                self.token.text.push_str(&self.text[a..b]);
                return self.emit(a, b);
            }
            self.word = None;
            if self.parts > 1 {
                // The parts joined, from the same word, for every spelling of an identifier.
                let mut cur = from;
                self.token.text.clear();
                while let Some((a, b)) = next_part(self.text, to, &mut cur) {
                    self.token.text.push_str(&self.text[a..b]);
                }
                return self.emit(from, to);
            }
        }
    }
    fn token(&self) -> &Token {
        self.token
    }
    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}
pub(super) fn analyzer() -> TextAnalyzer {
    static ANALYZER_CACHE: OnceLock<TextAnalyzer> = OnceLock::new();
    ANALYZER_CACHE
        .get_or_init(|| {
            TextAnalyzer::builder(SubwordTokenizer::default())
                .filter(RemoveLongFilter::limit(40))
                .filter(LowerCaser)
                .filter(AsciiFoldingFilter)
                .filter(Stemmer::new(Language::English))
                .build()
        })
        .clone()
}
pub(super) fn schema() -> (Schema, Field, Field, Field) {
    static SCHEMA_CACHE: OnceLock<(Schema, Field, Field, Field)> = OnceLock::new();
    SCHEMA_CACHE
        .get_or_init(|| {
            let mut b = Schema::builder();
            let id = b.add_u64_field("id", FAST);
            let body = b.add_text_field(
                "body",
                TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer(ANALYZER)
                        .set_index_option(IndexRecordOption::WithFreqs),
                ),
            );
            let url = b.add_text_field(
                "url",
                TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer(ANALYZER)
                        .set_index_option(IndexRecordOption::Basic),
                ),
            );
            (b.build(), id, body, url)
        })
        .clone()
}
