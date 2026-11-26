//! Lexical ranking with Tantivy (BM25, sub-word identifier tokens, French elision handling, English stemmer, accent folding).
//!
//! The index is *derived data*: SQLite stays the system of record and decides what exists and what is current. The Tantivy folder
//! next to the database only answers "which chunk ids match these words best". Chunk ids come from AUTOINCREMENT, so the index is
//! append-only: new chunks are added when `sqlite_sequence` moved, and chunks that were deleted or whose source is no longer
//! `indexed` are dropped by the SQL join that follows. Any failure falls back to FTS5 (`app::search`), never to a wrong answer.
//!
//! Bench evidence (bench/DECISION.md): same precision as FTS5, 0.38 ms vs 43 ms at 100k documents, 3 ms vs 423 ms at 1M.
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tantivy::{
    Index, IndexReader, IndexWriter, TantivyDocument, Term,
    collector::TopDocs,
    doc,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::{
        FAST, Field, IndexRecordOption, STORED, Schema, TextFieldIndexing, TextOptions, Value,
    },
    tokenizer::{
        AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, Stemmer, TextAnalyzer, Token,
        TokenStream, Tokenizer,
    },
};

const ANALYZER: &str = "footnote_subword_v2";
const SCHEMA_VERSION: u64 = 2;
const META: &str = "footnote.json";
const WRITER_HEAP: usize = 256_000_000;

struct Open {
    dir: PathBuf,
    built_seq: i64,
    cipher_salt: Option<String>,
    index: Index,
    reader: IndexReader,
    id: Field,
    body: Field,
    url: Field,
}
/// Indexes kept open at once. Memory and every corpus a `find` visits stay open side by side, so alternating between them
/// (a hook recall, then a docs search, then the next corpus) never re-opens an index from disk (#670).
const MAX_OPEN: usize = 32;
/// The open indexes, least recently used first, shared: the lock only guards finding or refreshing one, searches run outside it
/// (#152; tantivy's reader and searcher are thread-safe).
static OPEN: OnceLock<Mutex<Vec<std::sync::Arc<Open>>>> = OnceLock::new();

thread_local! {
    /// Indexes this thread opened from disk, for tests and benchmarks (#670).
    static OPENED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
/// How many times this thread opened an index from disk since it started.
pub fn opened() -> u64 {
    OPENED.with(std::cell::Cell::get)
}

/// Close every open index (a resident daemon left unused): returns how many were open. One in use is freed when its search ends.
pub fn unload() -> usize {
    OPEN.get()
        .and_then(|cache| cache.lock().ok())
        .map_or(0, |mut cache| std::mem::take(&mut *cache).len())
}

/// Words of letters, digits and `_`. A word with parts (`run_flags`, `RunFlags`, `HTTPServer`) gives each part and the parts
/// joined, so every spelling of an identifier shares its tokens: `run_flags`, `RunFlags` and `RUN_FLAGS` all give `run`,
/// `flags` and `runflags` (#678). A word without parts gives itself, as the plain word tokenizer did.
#[derive(Clone, Default)]
struct SubwordTokenizer {
    token: Token,
}
struct SubwordStream<'a> {
    tokens: std::vec::IntoIter<(String, usize, usize)>,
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

/// Tokens of `text` with their byte offsets, in order.
fn subwords(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut word = None;
    for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
        match (word, c.is_alphanumeric() || c == '_') {
            (None, true) => word = Some(at),
            (Some(from), false) => {
                if !is_french_elision_prefix(text, from, at) {
                    word_parts(text, from, at, &mut out);
                }
                word = None;
            }
            _ => {}
        }
    }
    out
}
/// Cuts `text[from..to]` at `_`, where the case goes from lower to upper (`hashMap`) and where a run of capitals ends before a
/// lower-case letter (`HTTPServer`); digits stay with their letters (`ed25519`).
fn word_parts(text: &str, from: usize, to: usize, out: &mut Vec<(String, usize, usize)>) {
    let chars: Vec<(usize, char)> = text[from..to]
        .char_indices()
        .map(|(i, c)| (from + i, c))
        .collect();
    let mut parts = Vec::new();
    let mut start = None;
    for (i, &(at, c)) in chars.iter().enumerate() {
        if c == '_' {
            if let Some(s) = start.take() {
                parts.push((s, at));
            }
            continue;
        }
        let Some(s) = start else {
            start = Some(at);
            continue;
        };
        let prev = chars[i - 1].1;
        let next_lower = chars.get(i + 1).is_some_and(|&(_, n)| n.is_lowercase());
        if c.is_uppercase() && (prev.is_lowercase() || (prev.is_uppercase() && next_lower)) {
            parts.push((s, at));
            start = Some(at);
        }
    }
    if let Some(s) = start {
        parts.push((s, to));
    }
    let joined: String = parts.iter().map(|&(a, b)| &text[a..b]).collect();
    let many = parts.len() > 1;
    out.extend(
        parts
            .into_iter()
            .map(|(a, b)| (text[a..b].to_owned(), a, b)),
    );
    if many {
        out.push((joined, from, to));
    }
}
impl Tokenizer for SubwordTokenizer {
    type TokenStream<'a> = SubwordStream<'a>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> SubwordStream<'a> {
        self.token.reset();
        SubwordStream {
            tokens: subwords(text).into_iter(),
            token: &mut self.token,
        }
    }
}
impl TokenStream for SubwordStream<'_> {
    fn advance(&mut self) -> bool {
        let Some((text, from, to)) = self.tokens.next() else {
            return false;
        };
        self.token.text = text;
        self.token.offset_from = from;
        self.token.offset_to = to;
        self.token.position = self.token.position.wrapping_add(1);
        true
    }
    fn token(&self) -> &Token {
        self.token
    }
    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}
fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SubwordTokenizer::default())
        .filter(RemoveLongFilter::limit(40))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter)
        .filter(Stemmer::new(Language::English))
        .build()
}
fn schema() -> (Schema, Field, Field, Field) {
    let mut b = Schema::builder();
    let id = b.add_u64_field("id", STORED | FAST);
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
}
/// Folder of the derived index: `<database file>.tantivy`. None for in-memory databases.
fn dir_of(c: &Connection) -> Option<PathBuf> {
    let p = c.path().filter(|p| !p.is_empty())?;
    Some(PathBuf::from(format!("{p}.tantivy")))
}
// Fail closed if SQLCipher cannot report its state: never select an on-disk index by guessing.
fn cipher_salt(c: &Connection) -> Result<Option<String>> {
    #[cfg(feature = "encryption")]
    {
        let active: String = c.pragma_query_value(None, "cipher_status", |r| r.get(0))?;
        match active.as_str() {
            "0" => Ok(None),
            "1" => Ok(Some(
                c.pragma_query_value(None, "cipher_salt", |r| r.get(0))?,
            )),
            _ => anyhow::bail!("cannot determine database encryption state"),
        }
    }
    #[cfg(not(feature = "encryption"))]
    {
        let _ = c;
        Ok(None)
    }
}
fn sequence(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0)",
        [],
        |r| r.get(0),
    )?)
}
/// State of the derived Tantivy directory on disk.
enum MetaState {
    /// Derived directory does not exist yet (first run): safe to build from SQLite.
    Absent,
    /// Derived directory and `footnote.json` are present and valid up to `built_seq`.
    Ready(i64),
    /// Built by another analyzer (before sub-word tokens, #678): its terms no longer match the query's, so it is rebuilt.
    Stale,
}

fn read_built(dir: &Path) -> Result<MetaState> {
    if !dir.exists() {
        return Ok(MetaState::Absent);
    }
    let meta = dir.join(META);
    let bytes = fs::read(&meta).with_context(|| {
        format!(
            "corrupt derived lexical index metadata at {} (remove {} and re-index)",
            meta.display(),
            dir.display()
        )
    })?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "corrupt derived lexical index metadata JSON at {} (remove {} and re-index)",
            meta.display(),
            dir.display()
        )
    })?;
    let seq = v["built_seq"].as_i64().with_context(|| {
        format!(
            "corrupt derived lexical index metadata at {}: missing integer built_seq (remove {} and re-index)",
            meta.display(),
            dir.display()
        )
    })?;
    if v["analyzer"] != ANALYZER || v["schema"].as_u64() != Some(SCHEMA_VERSION) {
        return Ok(MetaState::Stale);
    }
    Ok(MetaState::Ready(seq))
}
fn write_built(dir: &Path, seq: i64) -> Result<()> {
    fs::write(
        dir.join(META),
        serde_json::json!({
            "built_seq": seq,
            "analyzer": ANALYZER,
            "schema": SCHEMA_VERSION,
            "tantivy": "0.27"
        })
        .to_string(),
    )?;
    Ok(())
}
/// Path tokens of a crawled URL (`scheme://host/a/b-c/page.html?x#y` -> `"a b c page"`), empty when absent.
fn url_slug(url: &str) -> String {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let path = rest.split_once('/').map_or("", |(_, p)| p);
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let mut s = path.trim_matches('/');
    for ext in [".html", ".htm", ".md", ".txt"] {
        if let Some(stripped) = s.strip_suffix(ext) {
            s = stripped;
            break;
        }
    }
    if let Some(stripped) = s.strip_suffix("/index") {
        s = stripped;
    } else if s == "index" {
        s = "";
    }
    s.chars()
        .map(|c| if matches!(c, '/' | '-' | '.') { ' ' } else { c })
        .collect()
}
fn add_chunks(
    c: &Connection,
    writer: &mut IndexWriter,
    id: Field,
    body: Field,
    url: Field,
    after: i64,
) -> Result<()> {
    let has_sources: bool = c
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sources')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let mut urls = crate::store::Urls::new();
    if has_sources {
        let mut s = c.prepare(
            "SELECT c.id, c.heading, c.text, COALESCE(s.path, '') \
             FROM chunks c LEFT JOIN sources s ON s.id = c.source_id \
             WHERE c.id > ?1 ORDER BY c.id",
        )?;
        let mut rows = s.query([after])?;
        while let Some(r) = rows.next()? {
            let (cid, heading, text, path): (i64, String, String, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let slug = if path.is_empty() {
                String::new()
            } else {
                crate::store::source_url(&path, &mut urls)
                    .map(|u| url_slug(&u))
                    .unwrap_or_default()
            };
            writer.add_document(doc!(
                id => cid as u64,
                body => format!("{heading}\n{text}"),
                url => slug
            ))?;
        }
    } else {
        let mut s = c.prepare("SELECT id,heading,text FROM chunks WHERE id>?1 ORDER BY id")?;
        let mut rows = s.query([after])?;
        while let Some(r) = rows.next()? {
            let (cid, heading, text): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            writer.add_document(
                doc!(id => cid as u64, body => format!("{heading}\n{text}"), url => ""),
            )?;
        }
    }
    Ok(())
}
/// Open the derived index, creating it or appending the chunks it has not seen yet.
fn open(c: &Connection) -> Result<Option<Open>> {
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    if cipher_salt.is_none() {
        footnote_core::no_links(&dir)?;
    }
    OPENED.with(|n| n.set(n.get() + 1));
    let seq = sequence(c)?;
    let (schema, id, body, url) = schema();
    let built = if cipher_salt.is_some() {
        None
    } else {
        match read_built(&dir)? {
            MetaState::Absent => None,
            MetaState::Ready(seq) => Some(seq),
            // A process of the previous version may still hold it open (Windows): use FTS5 until the folder can go.
            MetaState::Stale if fs::remove_dir_all(&dir).is_err() => return Ok(None),
            MetaState::Stale => None,
        }
    };
    let index = if cipher_salt.is_some() {
        Index::create_in_ram(schema)
    } else {
        match built {
            Some(_) => Index::open_in_dir(&dir).with_context(|| {
                format!(
                    "corrupt derived lexical index at {} (remove {} and re-index)",
                    dir.display(),
                    dir.display()
                )
            })?,
            None => {
                crate::state::ensure_private_dir(&dir)?;
                Index::create_in_dir(&dir, schema).context("create lexical index")?
            }
        }
    };
    index.tokenizers().register(ANALYZER, analyzer());
    let built_seq = built.unwrap_or(0);
    if seq > built_seq || built.is_none() {
        let mut writer: IndexWriter = index
            .writer(WRITER_HEAP)
            .context("lexical index is locked")?;
        add_chunks(c, &mut writer, id, body, url, built_seq)?;
        writer.commit()?;
        if cipher_salt.is_none() {
            write_built(&dir, seq)?;
        }
    }
    let reader = index.reader()?;
    Ok(Some(Open {
        dir,
        built_seq: seq.max(built_seq),
        cipher_salt,
        index,
        reader,
        id,
        body,
        url,
    }))
}
/// Build or extend the derived index now, so the first query does not pay for it (at one million chunks that is about 35 s).
/// `Ok(None)`: this database has no derived index (in-memory).
pub fn sync(c: &Connection) -> Result<Option<i64>> {
    Ok(open(c)?.map(|o| o.built_seq))
}
/// Chunk ids and BM25 scores matching any of the query's words, best first. `Ok(None)`: no derived index here, use FTS5.
pub fn top_hits(c: &Connection, query: &str, n: usize) -> Result<Option<Vec<(i64, f32)>>> {
    filtered_hits(c, query, n, None)
}

pub(crate) fn filtered_hits(
    c: &Connection,
    query: &str,
    n: usize,
    only: Option<&std::collections::HashSet<i64>>,
) -> Result<Option<Vec<(i64, f32)>>> {
    let seq = sequence(c)?;
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    let cell = OPEN.get_or_init(|| Mutex::new(Vec::new()));
    let mut cache = cell
        .lock()
        .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
    let at = cache
        .iter()
        .position(|o| o.dir == dir && o.cipher_salt == cipher_salt);
    // Current when nothing was added since it was opened and its folder is still there. Chunks only ever come in through
    // `open`, which moves `built_seq`, so a reader of a current index needs no `reload()` (the reload policy of the reader
    // follows commits by itself).
    let current = |o: &Open| {
        o.built_seq == seq && (o.cipher_salt.is_some() || dir.join("meta.json").exists())
    };
    let o = match at.map(|i| cache.remove(i)) {
        Some(o) if current(&o) => o,
        _ => {
            let Some(o) = open(c)?.map(std::sync::Arc::new) else {
                return Ok(None);
            };
            o
        }
    };
    cache.push(o.clone());
    if cache.len() > MAX_OPEN {
        cache.remove(0);
    }
    drop(cache);
    let mut analyzer = o
        .index
        .tokenizers()
        .get(ANALYZER)
        .context("analyzer missing")?;
    let mut terms = BTreeSet::new();
    let mut stream = analyzer.token_stream(query);
    while stream.advance() {
        terms.insert(stream.token().text.clone());
    }
    if terms.is_empty() {
        return Ok(Some(vec![]));
    }
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(terms.len() * 2);
    for t in &terms {
        clauses.push((
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(o.body, t),
                IndexRecordOption::WithFreqs,
            )) as Box<dyn Query>,
        ));
        // Unweighted URL-slug signal (#48): matches crawled documentation URL segments without affecting repos or memory.
        clauses.push((
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(o.url, t),
                IndexRecordOption::Basic,
            )) as Box<dyn Query>,
        ));
    }
    let searcher = o.reader.searcher();
    let query = BooleanQuery::new(clauses);
    let top = TopDocs::with_limit(n.max(1)).order_by_score();
    let hits = if let Some(ids) = only {
        // FilterCollector clones its predicate per segment; share the eligible set.
        let ids = std::sync::Arc::new(ids.clone());
        searcher.search(
            &query,
            &tantivy::collector::FilterCollector::new(
                "id".to_owned(),
                move |id: u64| ids.contains(&(id as i64)),
                top,
            ),
        )?
    } else {
        searcher.search(&query, &top)?
    };
    let mut ids = Vec::with_capacity(hits.len());
    for (score, addr) in hits {
        let d: TantivyDocument = searcher.doc(addr)?;
        if let Some(v) = d.get_first(o.id).and_then(|v| v.as_u64()) {
            ids.push((v as i64, score));
        }
    }
    Ok(Some(ids))
}

/// Same as `top_hits`, ids only.
pub fn top_ids(c: &Connection, query: &str, n: usize) -> Result<Option<Vec<i64>>> {
    Ok(top_hits(c, query, n)?.map(|h| h.into_iter().map(|(id, _)| id).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(dir: &Path) -> Connection {
        let c = Connection::open(dir.join("k.db")).unwrap();
        c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
        c
    }
    #[test]
    fn identifiers_give_their_parts_and_the_parts_joined() {
        let words = |t: &str| subwords(t).into_iter().map(|w| w.0).collect::<Vec<_>>();
        assert_eq!(words("run_flags"), ["run", "flags", "runflags"]);
        assert_eq!(
            words("RunFlags RUN_FLAGS"),
            ["Run", "Flags", "RunFlags", "RUN", "FLAGS", "RUNFLAGS"]
        );
        assert_eq!(
            words("HTTPServer, ed25519 __init__ é"),
            ["HTTP", "Server", "HTTPServer", "ed25519", "init", "é"]
        );
        assert_eq!(subwords("a hashMap")[2], ("Map".to_owned(), 6, 9));
    }
    #[test]
    fn an_identifier_matches_in_any_spelling() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        for (h, x) in [
            ("a", "struct RunFlags { quiet: bool }"),
            ("b", "run the flags parser"),
        ] {
            c.execute("INSERT INTO chunks(heading,text) VALUES(?1,?2)", [h, x])
                .unwrap();
        }
        assert_eq!(top_ids(&c, "run_flags", 5).unwrap().unwrap()[0], 1);
        assert_eq!(top_ids(&c, "runflags", 5).unwrap().unwrap(), vec![1]);
    }
    #[test]
    fn ranks_by_bm25_stems_and_folds_accents() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        for (h, x) in [
            ("a", "running dogs bark loudly"),
            ("b", "the cat sleeps"),
            ("c", "élève rapide"),
        ] {
            c.execute("INSERT INTO chunks(heading,text) VALUES(?1,?2)", [h, x])
                .unwrap();
        }
        assert_eq!(top_ids(&c, "dog runs", 5).unwrap().unwrap(), vec![1]);
        assert_eq!(top_ids(&c, "eleve", 5).unwrap().unwrap(), vec![3]);
        assert!(top_ids(&c, "???", 5).unwrap().unwrap().is_empty());
    }
    #[test]
    fn new_chunks_are_appended_without_a_rebuild() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('a','alpha beta')",
            [],
        )
        .unwrap();
        assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('b','alpha gamma gamma')",
            [],
        )
        .unwrap();
        let ids = top_ids(&c, "gamma", 5).unwrap().unwrap();
        assert_eq!(ids, vec![2]);
        assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap().len(), 2);
    }
    #[test]
    fn in_memory_databases_have_no_derived_index() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT,text TEXT);",
        )
        .unwrap();
        assert!(top_ids(&c, "x", 5).unwrap().is_none());
    }
    #[test]
    fn corrupt_metadata_fails_closed_with_diagnostic() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("corrupt_meta.db");
        let c = crate::store::open(&db_path, true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
            [],
        )
        .unwrap();
        // Absent derived dir builds cleanly on first sync.
        assert!(sync(&c).unwrap().is_some());
        let dir = dir_of(&c).unwrap();
        assert!(dir.join(META).is_file());

        // Malformed footnote.json must fail closed, never silently wipe or fall back.
        fs::write(dir.join(META), b"{not valid json").unwrap();
        let err = top_hits(&c, "alpha", 5).unwrap_err().to_string();
        assert!(err.contains("corrupt derived lexical index"), "{err}");
        let search_err = crate::store::search(&c, "alpha", 5, &crate::records::Filters::default())
            .unwrap_err()
            .to_string();
        assert!(
            search_err.contains("corrupt derived lexical index"),
            "{search_err}"
        );
        // Directory was NOT silently deleted.
        assert!(dir.join(META).is_file());

        // Valid JSON missing integer built_seq must also fail closed.
        fs::write(dir.join(META), b"{}").unwrap();
        let err = top_hits(&c, "alpha", 5).unwrap_err().to_string();
        assert!(err.contains("missing integer built_seq"), "{err}");
    }
    #[test]
    fn french_elisions_are_stripped_without_affecting_english_or_code() {
        let words = |t: &str| subwords(t).into_iter().map(|w| w.0).collect::<Vec<_>>();
        // All 13 French elision prefixes with ASCII and typographic apostrophes, mixed case, vowels and silent h
        assert_eq!(
            words(
                "l'école d'eau c'est j'ai m'aider n'est s'il t'en qu'est-ce \
                 jusqu'au lorsqu'on puisqu'il quoiqu'il L'Homme D'HONNEUR l\u{2019}équation"
            ),
            [
                "école",
                "eau",
                "est",
                "ai",
                "aider",
                "est",
                "il",
                "en",
                "est",
                "ce",
                "au",
                "on",
                "il",
                "il",
                "Homme",
                "HONNEUR",
                "équation"
            ]
        );
        // English contractions and possessives stay untouched
        assert_eq!(
            words("don't isn't user's M's C's I'm I've it's Rust's"),
            [
                "don", "t", "isn", "t", "user", "s", "M", "s", "C", "s", "I", "m", "I", "ve", "it",
                "s", "Rust", "s"
            ]
        );
        // Standalone letters and scientific terms stay untouched
        assert_eq!(
            words("Vitamin C Vitamin D T cell B cell fn f(x) Option<T>"),
            [
                "Vitamin", "C", "Vitamin", "D", "T", "cell", "B", "cell", "fn", "f", "x", "Option",
                "T"
            ]
        );
        // Code identifiers (including compound names ending in a prefix letter before an apostrophe) stay untouched
        assert_eq!(
            words("l_value d_bus qu_len foo_l'a 'l'eau l' "),
            [
                "l", "value", "lvalue", "d", "bus", "dbus", "qu", "len", "qulen", "foo", "l",
                "fool", "a", "l", "eau", "l"
            ]
        );
    }

    #[test]
    fn french_elision_query_ranks_relevant_doc_above_elision_noise() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        for (h, x) in [
            (
                "grammaire",
                "En grammaire française, l'antécédent est le mot repris par le pronom relatif.",
            ),
            (
                "journal",
                "J'aime lire, j'observe la pluie, j'écris souvent qu'on m'écoute d'ailleurs.",
            ),
            (
                "recette",
                "Chauffer le four et mélanger la farine avec les œufs.",
            ),
        ] {
            c.execute("INSERT INTO chunks(heading,text) VALUES(?1,?2)", [h, x])
                .unwrap();
        }
        let hits = top_ids(&c, "j'ai une question sur l'antécédent, merci d'avance", 5)
            .unwrap()
            .unwrap();
        assert_eq!(hits[0], 1, "expected grammaire doc first, got {hits:?}");
        // Neither elision prefix ("j", "d", "l") was indexed as a standalone token.
        assert!(top_ids(&c, "j", 5).unwrap().unwrap().is_empty());
    }

    #[test]
    fn an_index_of_an_older_analyzer_is_rebuilt() {
        for old_analyzer in ["footnote_en", "footnote_subword"] {
            let t = tempfile::tempdir().unwrap();
            let c = crate::store::open(&t.path().join("old.db"), true).unwrap();
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','struct RunFlags l''école')",
                [],
            )
            .unwrap();
            sync(&c).unwrap();
            let dir = dir_of(&c).unwrap();
            fs::write(
                dir.join(META),
                format!(r#"{{"built_seq":1,"analyzer":"{old_analyzer}","tantivy":"0.27"}}"#),
            )
            .unwrap();
            fs::write(dir.join("left-by-the-old-index"), b"").unwrap();
            assert_eq!(top_ids(&c, "run_flags", 5).unwrap().unwrap(), vec![1]);
            assert!(!dir.join("left-by-the-old-index").exists());
            assert!(
                fs::read_to_string(dir.join(META))
                    .unwrap()
                    .contains(ANALYZER)
            );
        }
    }
    /// #670: alternating between databases never re-opens an index; a current one is not reloaded; the 33rd evicts the oldest.
    #[test]
    fn many_indexes_stay_open_side_by_side_up_to_the_cache_size() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let dbs: Vec<Connection> = (0..=MAX_OPEN)
            .map(|i| {
                let c = crate::store::open(&t.path().join(format!("c{i}.db")), true).unwrap();
                c.execute(
                    "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
                    [],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
                    [],
                )
                .unwrap();
                c
            })
            .collect();
        let hits = |c: &Connection| top_hits(c, "alpha", 5).unwrap().unwrap().len();
        unload();
        let start = opened();
        // Memory and a corpus, alternating: two opens in all, not one per query.
        for _ in 0..6 {
            assert_eq!((hits(&dbs[0]), hits(&dbs[1])), (1, 1));
        }
        assert_eq!(opened() - start, 2);
        // Every other database: all 33 searched, the least recently used (db 0) left the cache of 32.
        for c in &dbs {
            assert_eq!(hits(c), 1);
        }
        assert_eq!(opened() - start, 2 + MAX_OPEN as u64 - 1, "31 new ones");
        let full = opened();
        assert_eq!(hits(&dbs[1]), 1);
        assert_eq!(opened(), full, "still open");
        assert_eq!(hits(&dbs[0]), 1);
        assert_eq!(opened(), full + 1, "evicted, so opened again");
        // A chunk added since: re-opened once and found, then current again.
        dbs[2]
            .execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','2','alpha gamma')",
                [],
            )
            .unwrap();
        let before = opened();
        assert_eq!(hits(&dbs[2]), 2);
        assert_eq!(hits(&dbs[2]), 2);
        assert_eq!(opened() - before, 1);
        // The index folder gone from under a cached index: not trusted, so it is opened (and refused) rather than read.
        std::fs::remove_file(dir_of(&dbs[3]).unwrap().join("meta.json")).unwrap();
        assert!(top_hits(&dbs[3], "alpha", 5).is_err());
        assert!(unload() >= 1);
        assert_eq!(unload(), 0);
    }
    #[test]
    fn corrupt_tantivy_segment_fails_closed_with_diagnostic() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("corrupt_seg.db");
        let c = crate::store::open(&db_path, true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','gamma delta')",
            [],
        )
        .unwrap();
        sync(&c).unwrap();
        let dir = dir_of(&c).unwrap();
        // Keep footnote.json intact, corrupt Tantivy's own meta.json.
        fs::write(dir.join("meta.json"), b"corrupt tantivy metadata").unwrap();
        let err = top_hits(&c, "gamma", 5).unwrap_err().to_string();
        assert!(err.contains("corrupt derived lexical index"), "{err}");
        let search_err = crate::store::search(&c, "gamma", 5, &crate::records::Filters::default())
            .unwrap_err()
            .to_string();
        assert!(
            search_err.contains("corrupt derived lexical index"),
            "{search_err}"
        );
    }
    #[test]
    fn url_slug_strips_scheme_host_extension_and_separators() {
        assert_eq!(
            url_slug("https://pydantic.dev/docs/validation/latest/concepts/config/"),
            "docs validation latest concepts config"
        );
        assert_eq!(
            url_slug("https://docs.python.org/3/library/concurrent.futures.html#executor-objects"),
            "3 library concurrent futures"
        );
        assert_eq!(url_slug("https://example.com/docs/index.html?q=1"), "docs");
        assert_eq!(url_slug("https://example.com/index.html"), "");
    }
    #[test]
    fn url_slug_boost_ranks_matching_page_first_when_urls_json_present() {
        let t = tempfile::tempdir().unwrap();
        let pages = t.path().join("pages");
        fs::create_dir_all(&pages).unwrap();
        fs::write(
            pages.join("urls.json"),
            r#"{"1.md":"https://example.com/docs/errors/validation/","2.md":"https://example.com/docs/concepts/config/"}"#,
        )
        .unwrap();
        let c = crate::store::open(&t.path().join("docs.db"), true).unwrap();
        for (i, md) in [(1, "1.md"), (2, "2.md")] {
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,1,'indexed','utf8-v3')",
                rusqlite::params![pages.to_str().unwrap(), pages.join(md).to_str().unwrap(), format!("h{i}")],
            )
            .unwrap();
        }
        // Chunk 1 mentions the target term in prose; chunk 2 has the term in its URL slug.
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'Errors','1','Forbid extra attributes triggers validation error config forbid extra')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(2,'Configuration','1','Settings can control extra attribute validation behavior')",
            [],
        )
        .unwrap();
        let hits = top_ids(&c, "config", 5).unwrap().unwrap();
        assert_eq!(
            hits[0], 2,
            "URL slug match should elevate chunk 2 to rank 1, got {hits:?}"
        );
    }
    #[test]
    fn an_index_without_schema_version_is_rebuilt() {
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("v1.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
            [],
        )
        .unwrap();
        sync(&c).unwrap();
        let dir = dir_of(&c).unwrap();
        fs::write(
            dir.join(META),
            format!(r#"{{"built_seq":1,"analyzer":"{ANALYZER}","tantivy":"0.27"}}"#),
        )
        .unwrap();
        fs::write(dir.join("stale-marker"), b"").unwrap();
        assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
        assert!(!dir.join("stale-marker").exists());
        assert!(
            fs::read_to_string(dir.join(META))
                .unwrap()
                .contains("\"schema\":2")
        );
    }
}
