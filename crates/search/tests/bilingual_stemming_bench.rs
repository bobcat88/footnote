//! Pre-registered A/B benchmark harness for French and bilingual lexical stemming (#79).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//!
//! Compares four frozen analyzer arms built on top of `#681` (`SubwordTokenizer`) across
//! `Syntec FR`, `Alloprof FR`, `SciFact EN`, `NFCorpus EN`, and `mix-fr-en` in both lexical
//! BM25 and shipped hybrid (`bekko-a8m` + `gte-small`) modes, with 10,000-resample paired
//! bootstrap 95% confidence intervals, determinism hashes, and Tantivy disk/build/latency stats.
//!
//! Run with:
//! `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search --test bilingual_stemming_bench bench_preregistered_ab_79 -- --ignored --nocapture`

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::{Connection, params};
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    FAST, Field, IndexRecordOption, STORED, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::tokenizer::{
    AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, Stemmer, TextAnalyzer, Token,
    TokenStream, Tokenizer,
};
use tantivy::{Index, TantivyDocument, Term, doc};

// ---- Exact SHA-1 for matching bench/fetch.py::is_dev(qid) bit-for-bit ----

fn sha1_first_u32(input: &[u8]) -> u32 {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    h0
}

fn is_dev_qid(qid: &str) -> bool {
    (sha1_first_u32(qid.as_bytes()) % 10) < 3
}

// ---- Clipping query to 500 bytes (exact match to bench/engines.py::clip) ----

fn clip_query(text: &str) -> String {
    if text.len() <= 500 {
        return text.to_owned();
    }
    let mut end = 500;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

// ---- Subword tokenizer + strict French elision filter ----

fn subwords(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut word = None;
    for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
        match (word, c.is_alphanumeric() || c == '_') {
            (None, true) => word = Some(at),
            (Some(from), false) => {
                word_parts(text, from, at, &mut out);
                word = None;
            }
            _ => {}
        }
    }
    out
}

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

/// True when `text[from..to]` is a French elision prefix (`l'`, `d'`, `c'`, `j'`, `m'`, `n'`, `s'`,
/// `t'`, `qu'`, `jusqu'`, `lorsqu'`, `puisqu'`, `quoiqu'`) immediately before `'`/`’` + vowel/`h`,
/// and not itself preceded by an apostrophe. Leaves English contractions (`don't`, `M's`, `user's`),
/// standalone letters (`Vitamin C`, `T cell`), and code identifiers untouched.
fn is_french_elision_prefix(text: &str, from: usize, to: usize) -> bool {
    let mut chars = text[to..].chars();
    let Some(apos) = chars.next() else {
        return false;
    };
    if apos != '\'' && apos != '\u{2019}' {
        return false;
    }
    if !chars.next().is_some_and(is_french_vowel_or_h) {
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

fn subwords_with_elision(text: &str, strip_elision: bool) -> Vec<(String, usize, usize)> {
    let mut out = subwords(text);
    if strip_elision {
        out.retain(|(_, from, to)| !is_french_elision_prefix(text, *from, *to));
    }
    out
}

#[derive(Clone)]
struct BenchSubwordTokenizer {
    strip_elision: bool,
    token: Token,
}

struct VecStream<'a> {
    tokens: std::vec::IntoIter<(String, usize, usize, usize)>,
    token: &'a mut Token,
}

impl Tokenizer for BenchSubwordTokenizer {
    type TokenStream<'a> = VecStream<'a>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> VecStream<'a> {
        self.token.reset();
        let tokens = subwords_with_elision(text, self.strip_elision)
            .into_iter()
            .enumerate()
            .map(|(pos, (t, f, to))| (t, f, to, pos))
            .collect::<Vec<_>>();
        VecStream {
            tokens: tokens.into_iter(),
            token: &mut self.token,
        }
    }
}

impl TokenStream for VecStream<'_> {
    fn advance(&mut self) -> bool {
        let Some((text, from, to, pos)) = self.tokens.next() else {
            return false;
        };
        self.token.text = text;
        self.token.offset_from = from;
        self.token.offset_to = to;
        self.token.position = pos;
        true
    }
    fn token(&self) -> &Token {
        self.token
    }
    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}

fn make_en_analyzer(strip_elision: bool) -> TextAnalyzer {
    TextAnalyzer::builder(BenchSubwordTokenizer {
        strip_elision,
        token: Token::default(),
    })
    .filter(RemoveLongFilter::limit(40))
    .filter(LowerCaser)
    .filter(AsciiFoldingFilter)
    .filter(Stemmer::new(Language::English))
    .build()
}

fn make_fr_analyzer(strip_elision: bool) -> TextAnalyzer {
    TextAnalyzer::builder(BenchSubwordTokenizer {
        strip_elision,
        token: Token::default(),
    })
    .filter(RemoveLongFilter::limit(40))
    .filter(LowerCaser)
    .filter(Stemmer::new(Language::French))
    .filter(AsciiFoldingFilter)
    .build()
}

/// Single-field dual-stem analyzer (Arm B2): emits exact EN stem, and when FR stem differs,
/// emits `\x1f<fr_stem>` at the same position. Runs each analyzer once per document (fast!).
#[derive(Clone)]
struct DualPrefixedAnalyzer {
    en: TextAnalyzer,
    fr: TextAnalyzer,
    token: Token,
}

impl Default for DualPrefixedAnalyzer {
    fn default() -> Self {
        Self {
            en: make_en_analyzer(true),
            fr: make_fr_analyzer(true),
            token: Token::default(),
        }
    }
}

impl Tokenizer for DualPrefixedAnalyzer {
    type TokenStream<'a> = VecStream<'a>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> VecStream<'a> {
        self.token.reset();
        let mut en_toks = Vec::new();
        {
            let mut s = self.en.token_stream(text);
            while s.advance() {
                let t = s.token();
                en_toks.push((t.text.clone(), t.offset_from, t.offset_to, t.position));
            }
        }
        let mut fr_toks = Vec::new();
        {
            let mut s = self.fr.token_stream(text);
            while s.advance() {
                fr_toks.push(s.token().text.clone());
            }
        }
        let mut out = Vec::with_capacity(en_toks.len() * 2);
        for (i, (e, from, to, pos)) in en_toks.into_iter().enumerate() {
            out.push((e.clone(), from, to, pos));
            if let Some(f) = fr_toks.get(i)
                && f != &e
            {
                let mut p = String::with_capacity(f.len() + 1);
                p.push('\x1f');
                p.push_str(f);
                out.push((p, from, to, pos));
            }
        }
        VecStream {
            tokens: out.into_iter(),
            token: &mut self.token,
        }
    }
}

// ---- Query language routing for Arm B3 ----

const FR_STOP: &[&str] = &[
    "le", "la", "les", "des", "du", "de", "un", "une", "et", "est", "que", "qui", "dans", "pour",
    "pas", "sur", "au", "aux", "avec", "ce", "ces", "sont", "elle", "nous", "vous", "ils", "il",
    "ne", "se", "son", "sa", "ses", "plus", "par", "comme", "mais", "ou", "quel", "quelle",
    "quels", "quelles", "comment", "pourquoi", "quand", "cette", "etre", "avoir", "fait", "peut",
    "tout", "tous", "entre", "sous", "chez", "dont", "leur", "leurs", "notre", "votre", "sans",
    "aussi", "tres", "bien", "faire",
];

const EN_STOP: &[&str] = &[
    "the", "of", "and", "to", "in", "is", "that", "for", "with", "as", "on", "are", "by", "this",
    "from", "it", "be", "or", "an", "at", "which", "how", "what", "why", "when", "where", "who",
    "not", "can", "does", "do", "has", "have", "was", "were", "will", "would", "their", "there",
    "these", "those", "should", "could", "about", "into", "than", "then", "been", "being",
];

fn has_french_diacritic(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            'é' | 'è'
                | 'ê'
                | 'ë'
                | 'à'
                | 'â'
                | 'ç'
                | 'î'
                | 'ï'
                | 'ô'
                | 'ù'
                | 'û'
                | 'ü'
                | 'ÿ'
                | 'œ'
                | 'æ'
                | 'É'
                | 'È'
                | 'Ê'
                | 'Ë'
                | 'À'
                | 'Â'
                | 'Ç'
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
    })
}

fn is_identifier_query(q: &str) -> bool {
    let trimmed = q.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return false;
    }
    trimmed.contains('_')
        || trimmed
            .chars()
            .zip(trimmed.chars().skip(1))
            .any(|(a, b)| a.is_lowercase() && b.is_uppercase())
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum QueryLang {
    French,
    English,
    Ambiguous,
}

fn detect_query_lang(q: &str) -> QueryLang {
    if is_identifier_query(q) {
        return QueryLang::English;
    }
    let diac = has_french_diacritic(q);
    let mut fr = 0usize;
    let mut en = 0usize;
    for (w, from, to) in subwords(q) {
        if is_french_elision_prefix(q, from, to) {
            fr += 1;
            continue;
        }
        let lw = w.to_lowercase();
        if FR_STOP.contains(&lw.as_str()) {
            fr += 1;
        }
        if EN_STOP.contains(&lw.as_str()) {
            en += 1;
        }
    }
    if diac && fr >= en {
        return QueryLang::French;
    }
    if fr > en && fr >= 1 {
        return QueryLang::French;
    }
    if en > fr && !diac {
        return QueryLang::English;
    }
    if diac {
        return QueryLang::French;
    }
    QueryLang::Ambiguous
}

// ---- Frozen pre-registered A/B arms ----

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum AbArm {
    B0Baseline,
    B1ElisionEn,
    B2Dual1fEnFr,
    B3Dual2fRouted,
}

impl AbArm {
    fn name(self) -> &'static str {
        match self {
            AbArm::B0Baseline => "B0_baseline_subword",
            AbArm::B1ElisionEn => "B1_elision_en",
            AbArm::B2Dual1fEnFr => "B2_dual_1f_en_fr",
            AbArm::B3Dual2fRouted => "B3_dual_2f_routed",
        }
    }
}

// ---- Dataset structs and loaders ----

struct CorpusDoc {
    doc_id: String,
    title: String,
    text: String,
}

struct Dataset {
    docs: Vec<CorpusDoc>,
    queries: Vec<(String, String)>,
    qrels: HashMap<String, HashMap<String, i32>>,
}

fn load_beir(dir: &Path, qrels_file: &str) -> Dataset {
    let mut docs = Vec::new();
    for line in fs::read_to_string(dir.join("corpus.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        docs.push(CorpusDoc {
            doc_id: v["_id"].as_str().unwrap().to_owned(),
            title: v["title"].as_str().unwrap_or("").to_owned(),
            text: v["text"].as_str().unwrap_or("").to_owned(),
        });
    }
    let mut all_q = HashMap::new();
    for line in fs::read_to_string(dir.join("queries.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        all_q.insert(
            v["_id"].as_str().unwrap().to_owned(),
            v["text"].as_str().unwrap().to_owned(),
        );
    }
    let mut qrels: HashMap<String, HashMap<String, i32>> = HashMap::new();
    for line in fs::read_to_string(dir.join("qrels").join(qrels_file))
        .unwrap()
        .lines()
    {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 || parts[0] == "query-id" {
            continue;
        }
        let rel: i32 = parts[2].parse().unwrap_or(0);
        qrels
            .entry(parts[0].to_owned())
            .or_default()
            .insert(parts[1].to_owned(), rel);
    }
    let mut queries: Vec<(String, String)> = all_q
        .into_iter()
        .filter(|(qid, _)| qrels.contains_key(qid))
        .collect();
    queries.sort_by(|a, b| a.0.cmp(&b.0));
    Dataset {
        docs,
        queries,
        qrels,
    }
}

fn load_alloprof(converted_dir: &Path) -> Dataset {
    let mut docs = Vec::new();
    for line in fs::read_to_string(converted_dir.join("corpus.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        docs.push(CorpusDoc {
            doc_id: v["_id"].as_str().unwrap().to_owned(),
            title: v["title"].as_str().unwrap_or("").to_owned(),
            text: v["text"].as_str().unwrap_or("").to_owned(),
        });
    }
    let mut qrels: HashMap<String, HashMap<String, i32>> = HashMap::new();
    for line in fs::read_to_string(converted_dir.join("qrels.tsv"))
        .unwrap()
        .lines()
    {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let rel: i32 = parts[2].parse().unwrap_or(0);
        qrels
            .entry(parts[0].to_owned())
            .or_default()
            .insert(parts[1].to_owned(), rel);
    }
    let mut queries = Vec::new();
    for line in fs::read_to_string(converted_dir.join("queries.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        let id = v["_id"].as_str().unwrap().to_owned();
        if qrels.contains_key(&id) {
            queries.push((id, v["text"].as_str().unwrap().to_owned()));
        }
    }
    queries.sort_by(|a, b| a.0.cmp(&b.0));
    Dataset {
        docs,
        queries,
        qrels,
    }
}

fn load_syntec(dir: &Path) -> Dataset {
    let raw_docs: Vec<serde_json::Value> =
        serde_json::from_str(&fs::read_to_string(dir.join("documents.json")).unwrap()).unwrap();
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&fs::read_to_string(dir.join("queries.json")).unwrap()).unwrap();
    let docs = raw_docs
        .into_iter()
        .map(|d| CorpusDoc {
            doc_id: match &d["id"] {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            },
            title: d["title"].as_str().unwrap_or("").to_owned(),
            text: d["content"].as_str().unwrap_or("").to_owned(),
        })
        .collect();
    let mut queries = Vec::new();
    let mut qrels: HashMap<String, HashMap<String, i32>> = HashMap::new();
    for (i, r) in rows.into_iter().enumerate() {
        let qid = i.to_string();
        let q = r["Question"].as_str().unwrap().to_owned();
        let art = match &r["Article"] {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        queries.push((qid.clone(), q));
        qrels.entry(qid).or_default().insert(art, 1);
    }
    Dataset {
        docs,
        queries,
        qrels,
    }
}

// ---- Footnote DB builder & embedding persistence (isolated under FOOTNOTE_BENCH_WORK_DIR) ----

fn ensure_embedded_db(
    db_path: &Path,
    state_dir: &Path,
    docs: &[CorpusDoc],
    models: &[PathBuf],
) -> Connection {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    fs::create_dir_all(state_dir).unwrap();
    let mut c = footnote_search::store::open(db_path, true).unwrap();
    let existing_sources: i64 = c
        .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
        .unwrap();
    if existing_sources != docs.len() as i64 {
        drop(c);
        let _ = fs::remove_file(db_path);
        let _ = fs::remove_file(format!("{}-wal", db_path.display()));
        let _ = fs::remove_file(format!("{}-shm", db_path.display()));
        let _ = fs::remove_dir_all(format!("{}.tantivy", db_path.display()));
        c = footnote_search::store::open(db_path, true).unwrap();
        let tx = c.transaction().unwrap();
        for (i, doc) in docs.iter().enumerate() {
            let sid = (i + 1) as i64;
            // Exact same formatting as bench/engines.py::materialize!
            let body = if doc.title.is_empty() {
                format!("{}\n", doc.text)
            } else {
                format!("# {}\n\n{}\n", doc.title, doc.text)
            };
            let sha = footnote_core::hash(body.as_bytes());
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'',?2,?3,1,'indexed','txt')",
                params![sid, format!("{}.txt", doc.doc_id), sha],
            )
            .unwrap();
            footnote_search::store::text_chunks(&tx, sid, &body, None).unwrap();
        }
        tx.commit().unwrap();
    }
    if footnote_search::semantic::needs_rebuild(&c, models).unwrap() {
        let t0 = Instant::now();
        let out = footnote_search::semantic::rebuild_in_state(&mut c, models, state_dir).unwrap();
        eprintln!(
            "  embedded {} in {:.1}s: {}",
            db_path.file_name().unwrap().to_string_lossy(),
            t0.elapsed().as_secs_f64(),
            out["embedded"]
        );
    }
    c
}

/// Loads all chunks `(chunk_id, doc_id, heading, text)` from a Footnote DB.
fn load_chunks(c: &Connection) -> Vec<(i64, String, String, String)> {
    let mut s = c
        .prepare("SELECT c.id, s.path, c.heading, c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' ORDER BY c.id")
        .unwrap();
    s.query_map([], |r| {
        let path: String = r.get(1)?;
        let doc_id = path.strip_suffix(".txt").unwrap_or(&path).to_owned();
        Ok((r.get(0)?, doc_id, r.get(2)?, r.get(3)?))
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

// ---- Exact Footnote int8 matrix & hybrid fusion ----

struct DenseMatrix {
    chunk_ids: Vec<i64>,
    dim: usize,
    scale: Vec<f32>,
    q: Vec<i8>,
}

fn load_dense_matrices(c: &Connection, models: &[PathBuf]) -> Vec<DenseMatrix> {
    let mut out = Vec::with_capacity(models.len());
    for m in models {
        let (identity, _) = footnote_search::semantic::identity(m).unwrap();
        let mut s = c
            .prepare(
                "SELECT id, vector FROM embeddings WHERE model=?1 AND kind='chunk' ORDER BY id",
            )
            .unwrap();
        let mut chunk_ids = Vec::new();
        let mut scale = Vec::new();
        let mut q = Vec::new();
        let mut dim = 0usize;
        for row in s
            .query_map([&identity], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .unwrap()
        {
            let (id, blob) = row.unwrap();
            let sc = f32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
            let vec_dim = blob.len() - 4;
            if dim == 0 {
                dim = vec_dim;
            }
            chunk_ids.push(id);
            scale.push(sc);
            for &b in &blob[4..] {
                q.push(b as i8);
            }
        }
        out.push(DenseMatrix {
            chunk_ids,
            dim,
            scale,
            q,
        });
    }
    out
}

fn quantize_query(v: &[f64]) -> (Vec<i8>, f32) {
    let max_abs = v.iter().map(|x| x.abs()).fold(0.0f64, f64::max);
    let scale = if max_abs > 0.0 {
        (max_abs / 127.0) as f32
    } else {
        1.0
    };
    let inv = if max_abs > 0.0 { 127.0 / max_abs } else { 0.0 };
    let qi = v
        .iter()
        .map(|x| (x * inv).round().clamp(-127.0, 127.0) as i8)
        .collect();
    (qi, scale)
}

fn embed_queries_batched(models: &[PathBuf], queries: &[(String, String)]) -> Vec<Vec<Vec<f64>>> {
    let clipped: Vec<String> = queries.iter().map(|(_, q)| clip_query(q)).collect();
    let mut per_model: Vec<Vec<Vec<f64>>> = Vec::with_capacity(models.len());
    for m in models {
        let mut all = Vec::with_capacity(clipped.len());
        for batch in clipped.chunks(64) {
            let v = footnote_search::semantic::embed(m, batch, "query").unwrap();
            for row in v["vectors"].as_array().unwrap() {
                all.push(
                    row.as_array()
                        .unwrap()
                        .iter()
                        .map(|x| x.as_f64().unwrap())
                        .collect(),
                );
            }
        }
        per_model.push(all);
    }
    per_model
}

/// Computes Footnote's exact blended dense z-score vector for one query over all chunks.
fn compute_dense_z(mats: &[DenseMatrix], qvecs: &[&[f64]]) -> Vec<f64> {
    let n = mats[0].chunk_ids.len();
    let inv_m = 1.0 / mats.len() as f64;
    let mut z = vec![0.0f64; n];
    for (mat, qv) in mats.iter().zip(qvecs.iter()) {
        let (qi, q_scale) = quantize_query(qv);
        let mut cos = Vec::with_capacity(n);
        let mut sum = 0.0f64;
        for i in 0..n {
            let row = &mat.q[i * mat.dim..(i + 1) * mat.dim];
            let dot: i32 = row
                .iter()
                .zip(&qi)
                .map(|(&a, &b)| (a as i32) * (b as i32))
                .sum();
            let c = ((dot as f32) * (mat.scale[i] * q_scale)) as f64;
            cos.push(c);
            sum += c;
        }
        let mean = sum / n.max(1) as f64;
        let var = cos.iter().map(|c| (c - mean) * (c - mean)).sum::<f64>() / n.max(1) as f64;
        let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
        for (zi, c) in z.iter_mut().zip(cos) {
            *zi += (c - mean) / sd * inv_m;
        }
    }
    z
}

/// Exact Footnote convex-combination fusion (`semantic.rs::fuse`, `alpha = 0.55`, `pool = 100`).
fn fuse_exact(
    chunk_ids: &[i64],
    dense_z: &[f64],
    lex_hits: &[(i64, f64)],
    limit: usize,
) -> Vec<i64> {
    const POOL: usize = 100;
    const ALPHA: f64 = 0.55;

    // Top POOL dense entries
    let mut den_idx: Vec<(usize, f64)> = dense_z.iter().copied().enumerate().collect();
    let cmp_idx = |a: &(usize, f64), b: &(usize, f64)| {
        b.1.total_cmp(&a.1)
            .then(chunk_ids[a.0].cmp(&chunk_ids[b.0]))
    };
    if den_idx.len() > POOL {
        den_idx.select_nth_unstable_by(POOL, cmp_idx);
        den_idx.truncate(POOL);
    }
    den_idx.sort_by(cmp_idx);

    let mut lex_top: Vec<(i64, f64)> = lex_hits.iter().copied().filter(|(_, s)| *s > 0.0).collect();
    lex_top.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    lex_top.truncate(POOL);

    if lex_top.is_empty() {
        return den_idx
            .into_iter()
            .take(limit)
            .map(|(i, _)| chunk_ids[i])
            .collect();
    }

    // Build candidate map of (chunk_id -> (Option<lex>, Option<dense>)) matching semantic::search
    // Note: semantic::search takes top 2*POOL lex + top POOL dense, looks up dense for all of them,
    // then z-scores top POOL lex and top POOL dense separately!
    let mut cand_ids: Vec<i64> = lex_hits
        .iter()
        .take(2 * POOL)
        .map(|(id, _)| *id)
        .chain(den_idx.iter().map(|(i, _)| chunk_ids[*i]))
        .collect();
    cand_ids.sort_unstable();
    cand_ids.dedup();

    let lex_map: HashMap<i64, f64> = lex_hits.iter().copied().collect();
    let mut lex_cands: Vec<(usize, f64)> = Vec::new();
    let mut den_cands: Vec<(usize, f64)> = Vec::new();
    for (ci, &cid) in cand_ids.iter().enumerate() {
        if let Some(&l) = lex_map.get(&cid)
            && l > 0.0
        {
            lex_cands.push((ci, l));
        }
        if let Ok(pos) = chunk_ids.binary_search(&cid) {
            den_cands.push((ci, dense_z[pos]));
        }
    }
    let cmp_cand = |a: &(usize, f64), b: &(usize, f64)| {
        b.1.total_cmp(&a.1).then(cand_ids[a.0].cmp(&cand_ids[b.0]))
    };
    lex_cands.sort_by(cmp_cand);
    den_cands.sort_by(cmp_cand);
    lex_cands.truncate(POOL);
    den_cands.truncate(POOL);

    let stats = |xs: &[(usize, f64)]| {
        let n = xs.len().max(1) as f64;
        let mean = xs.iter().map(|x| x.1).sum::<f64>() / n;
        let var = xs.iter().map(|x| (x.1 - mean) * (x.1 - mean)).sum::<f64>() / n;
        let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
        (mean, sd)
    };
    let (mean_l, sd_l) = stats(&lex_cands);
    let (mean_d, sd_d) = stats(&den_cands);
    let floor_l = lex_cands
        .iter()
        .map(|(_, v)| (v - mean_l) / sd_l)
        .fold(f64::INFINITY, f64::min)
        - 1.0;
    let floor_d = den_cands
        .iter()
        .map(|(_, v)| (v - mean_d) / sd_d)
        .fold(f64::INFINITY, f64::min)
        - 1e-9;

    let mut slots = vec![(false, floor_d, floor_l); cand_ids.len()];
    for &(i, v) in &lex_cands {
        slots[i].0 = true;
        slots[i].2 = (v - mean_l) / sd_l;
    }
    for &(i, v) in &den_cands {
        slots[i].0 = true;
        slots[i].1 = (v - mean_d) / sd_d;
    }
    let mut out: Vec<(usize, f64)> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, &(seen, d, l))| seen.then_some((i, ALPHA * d + (1.0 - ALPHA) * l)))
        .collect();
    out.sort_by(cmp_cand);
    out.into_iter()
        .take(limit)
        .map(|(i, _)| cand_ids[i])
        .collect()
}

// ---- Arm Tantivy index builder & searcher ----

struct ArmIndex {
    _dir: tempfile::TempDir,
    index: Index,
    id_field: Field,
    body_en: Field,
    body_fr: Option<Field>,
    build_ms: f64,
    disk_bytes: u64,
}

fn dir_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = fs::read_dir(path) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                total += dir_bytes(&p);
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

fn build_arm_on_chunks(chunks: &[(i64, String, String, String)], arm: AbArm) -> ArmIndex {
    let dir = tempfile::tempdir().unwrap();
    let mut sb = Schema::builder();
    let id_field = sb.add_u64_field("id", STORED | FAST);
    let (body_en, body_fr) = match arm {
        AbArm::B0Baseline => (
            sb.add_text_field(
                "body",
                TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer("en_base")
                        .set_index_option(IndexRecordOption::WithFreqs),
                ),
            ),
            None,
        ),
        AbArm::B1ElisionEn => (
            sb.add_text_field(
                "body",
                TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer("en_elision")
                        .set_index_option(IndexRecordOption::WithFreqs),
                ),
            ),
            None,
        ),
        AbArm::B2Dual1fEnFr => (
            sb.add_text_field(
                "body",
                TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer("dual_1f")
                        .set_index_option(IndexRecordOption::WithFreqs),
                ),
            ),
            None,
        ),
        AbArm::B3Dual2fRouted => (
            sb.add_text_field(
                "body",
                TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer("en_elision")
                        .set_index_option(IndexRecordOption::WithFreqs),
                ),
            ),
            Some(
                sb.add_text_field(
                    "body_fr",
                    TextOptions::default().set_indexing_options(
                        TextFieldIndexing::default()
                            .set_tokenizer("fr_elision")
                            .set_index_option(IndexRecordOption::WithFreqs),
                    ),
                ),
            ),
        ),
    };
    let t0 = Instant::now();
    let index = Index::create_in_dir(dir.path(), sb.build()).unwrap();
    index
        .tokenizers()
        .register("en_base", make_en_analyzer(false));
    index
        .tokenizers()
        .register("en_elision", make_en_analyzer(true));
    index
        .tokenizers()
        .register("fr_elision", make_fr_analyzer(true));
    index
        .tokenizers()
        .register("dual_1f", DualPrefixedAnalyzer::default());
    // Single-threaded writer for deterministic segment layout and clean disk-size comparison
    let mut writer = index.writer_with_num_threads(1, 128_000_000).unwrap();
    for (cid, _, heading, text) in chunks {
        let full = format!("{heading}\n{text}");
        if let Some(bf) = body_fr {
            writer
                .add_document(
                    doc!(id_field => *cid as u64, body_en => full.as_str(), bf => full.as_str()),
                )
                .unwrap();
        } else {
            writer
                .add_document(doc!(id_field => *cid as u64, body_en => full.as_str()))
                .unwrap();
        }
    }
    writer.commit().unwrap();
    let build_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let disk_bytes = dir_bytes(dir.path());
    ArmIndex {
        _dir: dir,
        index,
        id_field,
        body_en,
        body_fr,
        build_ms,
        disk_bytes,
    }
}

#[allow(clippy::too_many_arguments)]
fn query_arm(
    ai: &ArmIndex,
    searcher: &tantivy::Searcher,
    q: &str,
    arm: AbArm,
    limit: usize,
    en_base: &mut TextAnalyzer,
    en_eli: &mut TextAnalyzer,
    fr_eli: &mut TextAnalyzer,
) -> Vec<(i64, f64)> {
    let query: Option<Box<dyn Query>> = match arm {
        AbArm::B0Baseline | AbArm::B1ElisionEn => {
            let an = if arm == AbArm::B0Baseline {
                en_base
            } else {
                en_eli
            };
            let mut terms = BTreeSet::new();
            let mut s = an.token_stream(q);
            while s.advance() {
                terms.insert(s.token().text.clone());
            }
            if terms.is_empty() {
                None
            } else {
                Some(Box::new(BooleanQuery::new(
                    terms
                        .into_iter()
                        .map(|t| {
                            (
                                Occur::Should,
                                Box::new(TermQuery::new(
                                    Term::from_field_text(ai.body_en, &t),
                                    IndexRecordOption::WithFreqs,
                                )) as Box<dyn Query>,
                            )
                        })
                        .collect(),
                )))
            }
        }
        AbArm::B2Dual1fEnFr => {
            let mut en_toks = Vec::new();
            {
                let mut s = en_eli.token_stream(q);
                while s.advance() {
                    en_toks.push(s.token().text.clone());
                }
            }
            let mut fr_toks = Vec::new();
            {
                let mut s = fr_eli.token_stream(q);
                while s.advance() {
                    fr_toks.push(s.token().text.clone());
                }
            }
            let mut pairs = BTreeSet::new();
            for (i, e) in en_toks.into_iter().enumerate() {
                let f = fr_toks.get(i).cloned().unwrap_or_else(|| e.clone());
                pairs.insert((e, f));
            }
            if pairs.is_empty() {
                None
            } else {
                Some(Box::new(BooleanQuery::new(
                    pairs
                        .into_iter()
                        .map(|(e, f)| {
                            let qe: Box<dyn Query> = Box::new(TermQuery::new(
                                Term::from_field_text(ai.body_en, &e),
                                IndexRecordOption::WithFreqs,
                            ));
                            if f == e {
                                (Occur::Should, qe)
                            } else {
                                let qf: Box<dyn Query> = Box::new(BoostQuery::new(
                                    Box::new(TermQuery::new(
                                        Term::from_field_text(ai.body_en, &format!("\x1f{f}")),
                                        IndexRecordOption::WithFreqs,
                                    )),
                                    0.90,
                                ));
                                (
                                    Occur::Should,
                                    Box::new(DisjunctionMaxQuery::with_tie_breaker(
                                        vec![qe, qf],
                                        0.0,
                                    )) as Box<dyn Query>,
                                )
                            }
                        })
                        .collect(),
                )))
            }
        }
        AbArm::B3Dual2fRouted => {
            let bf = ai.body_fr.unwrap();
            match detect_query_lang(q) {
                QueryLang::English => {
                    let mut terms = BTreeSet::new();
                    let mut s = en_eli.token_stream(q);
                    while s.advance() {
                        terms.insert(s.token().text.clone());
                    }
                    (!terms.is_empty()).then(|| {
                        Box::new(BooleanQuery::new(
                            terms
                                .into_iter()
                                .map(|t| {
                                    (
                                        Occur::Should,
                                        Box::new(TermQuery::new(
                                            Term::from_field_text(ai.body_en, &t),
                                            IndexRecordOption::WithFreqs,
                                        ))
                                            as Box<dyn Query>,
                                    )
                                })
                                .collect(),
                        )) as Box<dyn Query>
                    })
                }
                QueryLang::French => {
                    let mut terms = BTreeSet::new();
                    let mut s = fr_eli.token_stream(q);
                    while s.advance() {
                        terms.insert(s.token().text.clone());
                    }
                    (!terms.is_empty()).then(|| {
                        Box::new(BooleanQuery::new(
                            terms
                                .into_iter()
                                .map(|t| {
                                    (
                                        Occur::Should,
                                        Box::new(TermQuery::new(
                                            Term::from_field_text(bf, &t),
                                            IndexRecordOption::WithFreqs,
                                        ))
                                            as Box<dyn Query>,
                                    )
                                })
                                .collect(),
                        )) as Box<dyn Query>
                    })
                }
                QueryLang::Ambiguous => {
                    let mut en_toks = Vec::new();
                    {
                        let mut s = en_eli.token_stream(q);
                        while s.advance() {
                            en_toks.push(s.token().text.clone());
                        }
                    }
                    let mut fr_toks = Vec::new();
                    {
                        let mut s = fr_eli.token_stream(q);
                        while s.advance() {
                            fr_toks.push(s.token().text.clone());
                        }
                    }
                    let mut pairs = BTreeSet::new();
                    for (i, e) in en_toks.into_iter().enumerate() {
                        let f = fr_toks.get(i).cloned().unwrap_or_else(|| e.clone());
                        pairs.insert((e, f));
                    }
                    (!pairs.is_empty()).then(|| {
                        Box::new(BooleanQuery::new(
                            pairs
                                .into_iter()
                                .map(|(e, f)| {
                                    let qe: Box<dyn Query> = Box::new(TermQuery::new(
                                        Term::from_field_text(ai.body_en, &e),
                                        IndexRecordOption::WithFreqs,
                                    ));
                                    let qf: Box<dyn Query> = Box::new(BoostQuery::new(
                                        Box::new(TermQuery::new(
                                            Term::from_field_text(bf, &f),
                                            IndexRecordOption::WithFreqs,
                                        )),
                                        0.90,
                                    ));
                                    (
                                        Occur::Should,
                                        Box::new(DisjunctionMaxQuery::with_tie_breaker(
                                            vec![qe, qf],
                                            0.0,
                                        ))
                                            as Box<dyn Query>,
                                    )
                                })
                                .collect(),
                        )) as Box<dyn Query>
                    })
                }
            }
        }
    };

    let Some(query) = query else {
        return vec![];
    };
    let hits = searcher
        .search(query.as_ref(), &TopDocs::with_limit(limit).order_by_score())
        .unwrap();
    let mut out = Vec::with_capacity(hits.len());
    for (score, addr) in hits {
        let d: TantivyDocument = searcher.doc(addr).unwrap();
        let cid = d.get_first(ai.id_field).unwrap().as_u64().unwrap() as i64;
        out.push((cid, score as f64));
    }
    out
}

// ---- Metrics + deterministic 10,000-resample paired bootstrap ----

fn dedupe_docs(cids: &[i64], cid_to_doc: &HashMap<i64, String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for cid in cids {
        if let Some(d) = cid_to_doc.get(cid)
            && seen.insert(d.as_str())
        {
            out.push(d.clone());
        }
    }
    out
}

fn ndcg_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
    let mut dcg = 0.0;
    for (i, d) in ranked.iter().take(10).enumerate() {
        let rel = *qrel.get(d).unwrap_or(&0);
        if rel > 0 {
            dcg += (rel as f64) / ((i + 2) as f64).log2();
        }
    }
    let mut ideal: Vec<i32> = qrel.values().copied().filter(|&v| v > 0).collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let mut idcg = 0.0;
    for (i, rel) in ideal.into_iter().take(10).enumerate() {
        idcg += (rel as f64) / ((i + 2) as f64).log2();
    }
    if idcg > 0.0 { dcg / idcg } else { 0.0 }
}

fn recall_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
    let pos: BTreeSet<&str> = qrel
        .iter()
        .filter(|(_, v)| **v > 0)
        .map(|(k, _)| k.as_str())
        .collect();
    if pos.is_empty() {
        return 0.0;
    }
    let hits = ranked
        .iter()
        .take(10)
        .filter(|d| pos.contains(String::as_str(d)))
        .count();
    hits as f64 / pos.len() as f64
}

fn mrr_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
    for (i, d) in ranked.iter().take(10).enumerate() {
        if *qrel.get(d).unwrap_or(&0) > 0 {
            return 1.0 / (i + 1) as f64;
        }
    }
    0.0
}

fn paired_bootstrap_ci(base: &[f64], cand: &[f64]) -> (f64, f64, f64, usize, usize) {
    assert_eq!(base.len(), cand.len());
    let n = base.len();
    let diffs: Vec<f64> = base.iter().zip(cand).map(|(a, b)| b - a).collect();
    let mean = diffs.iter().sum::<f64>() / n.max(1) as f64;
    let wins = diffs.iter().filter(|&&d| d > 1e-12).count();
    let losses = diffs.iter().filter(|&&d| d < -1e-12).count();

    // Deterministic splitmix64 PRNG seeded with 20261111, 10,000 resamples
    let mut state: u64 = 2026_1111;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    const RESAMPLES: usize = 10_000;
    let mut means = Vec::with_capacity(RESAMPLES);
    let nf = n.max(1) as f64;
    for _ in 0..RESAMPLES {
        let mut s = 0.0;
        for _ in 0..n {
            let idx = (next_u64() as usize) % n;
            s += diffs[idx];
        }
        means.push(s / nf);
    }
    means.sort_by(|a, b| a.total_cmp(b));
    let lo = means[250];
    let hi = means[9750];
    (mean, lo, hi, wins, losses)
}

fn rankings_sha256(rankings: &[Vec<String>]) -> String {
    let mut buf = Vec::new();
    for r in rankings {
        for d in r {
            buf.extend_from_slice(d.as_bytes());
            buf.push(b',');
        }
        buf.push(b'\n');
    }
    footnote_core::hash(&buf)
}

fn eval_dataset(
    name: &str,
    ds: &Dataset,
    db: &Connection,
    models: &[PathBuf],
    verify_with_semantic_search: bool,
    also_report_heldout: bool,
) {
    let chunks = load_chunks(db);
    let cid_to_doc: HashMap<i64, String> = chunks
        .iter()
        .map(|(cid, did, _, _)| (*cid, did.clone()))
        .collect();
    let mats = load_dense_matrices(db, models);
    let qvecs_by_model = embed_queries_batched(models, &ds.queries);

    eprintln!(
        "\n================================================================================\n\
         CORPUS: {} (docs={}, chunks={}, test_queries={})\n\
         ================================================================================",
        name,
        ds.docs.len(),
        chunks.len(),
        ds.queries.len()
    );

    // Precompute exact dense z-scores once for all queries (identical across lexical arms)
    let t_dense = Instant::now();
    let dense_zs: Vec<Vec<f64>> = (0..ds.queries.len())
        .map(|qi| {
            let qvs: Vec<&[f64]> = qvecs_by_model.iter().map(|m| m[qi].as_slice()).collect();
            compute_dense_z(&mats, &qvs)
        })
        .collect();
    eprintln!(
        "  precomputed exact dense scores for {} queries in {:.2}s",
        ds.queries.len(),
        t_dense.elapsed().as_secs_f64()
    );

    // Optional parity check against footnote_search::semantic::search on B0
    if verify_with_semantic_search {
        footnote_search::lexical::sync(db).unwrap();
        let filters = footnote_search::records::Filters::default();
        let mut prod_scores = Vec::with_capacity(ds.queries.len());
        for (qid, qtext) in &ds.queries {
            let res =
                footnote_search::semantic::search(db, &clip_query(qtext), 20, &filters, models)
                    .unwrap();
            let ranked: Vec<String> = res["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    let p = r["path"].as_str().unwrap();
                    p.strip_suffix(".txt").unwrap_or(p).to_owned()
                })
                .collect();
            // Dedupe docs
            let mut seen = BTreeSet::new();
            let deduped: Vec<String> = ranked
                .into_iter()
                .filter(|d| seen.insert(d.clone()))
                .collect();
            prod_scores.push(ndcg_at_10(&deduped, &ds.qrels[qid]));
        }
        let prod_ndcg = prod_scores.iter().sum::<f64>() / prod_scores.len() as f64;
        eprintln!(
            "  [parity check] footnote_search::semantic::search B0 hybrid nDCG@10 = {:.6}",
            prod_ndcg
        );
    }

    let arms = [
        AbArm::B0Baseline,
        AbArm::B1ElisionEn,
        AbArm::B2Dual1fEnFr,
        AbArm::B3Dual2fRouted,
    ];

    let mut base_lex_ndcgs: Vec<f64> = Vec::new();
    let mut base_hyb_ndcgs: Vec<f64> = Vec::new();
    let mut base_bytes = 0u64;
    let mut base_build_ms = 0.0f64;

    for arm in arms {
        let ai = build_arm_on_chunks(&chunks, arm);
        if arm == AbArm::B0Baseline {
            base_bytes = ai.disk_bytes;
            base_build_ms = ai.build_ms;
        }
        let reader = ai.index.reader().unwrap();
        let searcher = reader.searcher();
        let mut en_base = make_en_analyzer(false);
        let mut en_eli = make_en_analyzer(true);
        let mut fr_eli = make_fr_analyzer(true);

        let mut lex_rankings = Vec::with_capacity(ds.queries.len());
        let mut hyb_rankings = Vec::with_capacity(ds.queries.len());
        let mut lex_times = Vec::with_capacity(ds.queries.len());

        for (qi, (_, qtext)) in ds.queries.iter().enumerate() {
            let cq = clip_query(qtext);
            let t0 = Instant::now();
            let hits = query_arm(
                &ai,
                &searcher,
                &cq,
                arm,
                1000,
                &mut en_base,
                &mut en_eli,
                &mut fr_eli,
            );
            lex_times.push(t0.elapsed().as_secs_f64() * 1000.0);

            let lex_cids: Vec<i64> = hits.iter().take(60).map(|(id, _)| *id).collect();
            lex_rankings.push(dedupe_docs(&lex_cids, &cid_to_doc));

            let hyb_cids = fuse_exact(&mats[0].chunk_ids, &dense_zs[qi], &hits, 20);
            hyb_rankings.push(dedupe_docs(&hyb_cids, &cid_to_doc));
        }

        // Determinism pass on first min(200, len) queries
        let det_n = ds.queries.len().min(200);
        let mut lex_pass2 = Vec::with_capacity(det_n);
        let mut hyb_pass2 = Vec::with_capacity(det_n);
        for (qi, (_, qtext)) in ds.queries.iter().take(det_n).enumerate() {
            let cq = clip_query(qtext);
            let hits = query_arm(
                &ai,
                &searcher,
                &cq,
                arm,
                1000,
                &mut en_base,
                &mut en_eli,
                &mut fr_eli,
            );
            let lex_cids: Vec<i64> = hits.iter().take(60).map(|(id, _)| *id).collect();
            lex_pass2.push(dedupe_docs(&lex_cids, &cid_to_doc));
            let hyb_cids = fuse_exact(&mats[0].chunk_ids, &dense_zs[qi], &hits, 20);
            hyb_pass2.push(dedupe_docs(&hyb_cids, &cid_to_doc));
        }
        let det_ok = rankings_sha256(&lex_rankings[..det_n]) == rankings_sha256(&lex_pass2)
            && rankings_sha256(&hyb_rankings[..det_n]) == rankings_sha256(&hyb_pass2);
        assert!(det_ok, "non-deterministic rankings for {}", arm.name());

        let lex_ndcgs: Vec<f64> = ds
            .queries
            .iter()
            .zip(&lex_rankings)
            .map(|((qid, _), r)| ndcg_at_10(r, &ds.qrels[qid]))
            .collect();
        let hyb_ndcgs: Vec<f64> = ds
            .queries
            .iter()
            .zip(&hyb_rankings)
            .map(|((qid, _), r)| ndcg_at_10(r, &ds.qrels[qid]))
            .collect();
        let lex_rec10 = ds
            .queries
            .iter()
            .zip(&lex_rankings)
            .map(|((qid, _), r)| recall_at_10(r, &ds.qrels[qid]))
            .sum::<f64>()
            / ds.queries.len() as f64;
        let hyb_rec10 = ds
            .queries
            .iter()
            .zip(&hyb_rankings)
            .map(|((qid, _), r)| recall_at_10(r, &ds.qrels[qid]))
            .sum::<f64>()
            / ds.queries.len() as f64;
        let hyb_mrr10 = ds
            .queries
            .iter()
            .zip(&hyb_rankings)
            .map(|((qid, _), r)| mrr_at_10(r, &ds.qrels[qid]))
            .sum::<f64>()
            / ds.queries.len() as f64;

        lex_times.sort_by(|a, b| a.total_cmp(b));
        let p50 = lex_times[lex_times.len() / 2];
        let p95 = lex_times[(lex_times.len() * 95) / 100];

        if arm == AbArm::B0Baseline {
            base_lex_ndcgs = lex_ndcgs.clone();
            base_hyb_ndcgs = hyb_ndcgs.clone();
        }

        let lex_mean = lex_ndcgs.iter().sum::<f64>() / lex_ndcgs.len() as f64;
        let hyb_mean = hyb_ndcgs.iter().sum::<f64>() / hyb_ndcgs.len() as f64;
        let (ld, llo, lhi, lw, ll) = paired_bootstrap_ci(&base_lex_ndcgs, &lex_ndcgs);
        let (hd, hlo, hhi, hw, hl) = paired_bootstrap_ci(&base_hyb_ndcgs, &hyb_ndcgs);

        eprintln!(
            "\n  ARM: {} | disk={:.2} MB ({:+.1}%) | build={:.0}ms ({:+.1}%) | lex p50={:.3}ms p95={:.3}ms | det=OK",
            arm.name(),
            ai.disk_bytes as f64 / 1e6,
            (ai.disk_bytes as f64 / base_bytes as f64 - 1.0) * 100.0,
            ai.build_ms,
            (ai.build_ms / base_build_ms - 1.0) * 100.0,
            p50,
            p95,
        );
        eprintln!(
            "    [TEST n={}] LEX  nDCG@10={:.5} (R@10={:.4}) | Δ={:+.5} 95%CI=[{:+.5}, {:+.5}] W/L={}/{}",
            ds.queries.len(),
            lex_mean,
            lex_rec10,
            ld,
            llo,
            lhi,
            lw,
            ll
        );
        eprintln!(
            "    [TEST n={}] HYB  nDCG@10={:.5} (R@10={:.4} MRR@10={:.4}) | Δ={:+.5} 95%CI=[{:+.5}, {:+.5}] W/L={}/{}",
            ds.queries.len(),
            hyb_mean,
            hyb_rec10,
            hyb_mrr10,
            hd,
            hlo,
            hhi,
            hw,
            hl
        );

        if also_report_heldout {
            let held_idx: Vec<usize> = ds
                .queries
                .iter()
                .enumerate()
                .filter(|(_, (qid, _))| !is_dev_qid(qid))
                .map(|(i, _)| i)
                .collect();
            let b_lex_h: Vec<f64> = held_idx.iter().map(|&i| base_lex_ndcgs[i]).collect();
            let c_lex_h: Vec<f64> = held_idx.iter().map(|&i| lex_ndcgs[i]).collect();
            let b_hyb_h: Vec<f64> = held_idx.iter().map(|&i| base_hyb_ndcgs[i]).collect();
            let c_hyb_h: Vec<f64> = held_idx.iter().map(|&i| hyb_ndcgs[i]).collect();
            let (hld, hllo, hlhi, hlw, hll) = paired_bootstrap_ci(&b_lex_h, &c_lex_h);
            let (hhd, hhlo, hhhi, hhw, hhl) = paired_bootstrap_ci(&b_hyb_h, &c_hyb_h);
            let h_lex_m = c_lex_h.iter().sum::<f64>() / c_lex_h.len() as f64;
            let h_hyb_m = c_hyb_h.iter().sum::<f64>() / c_hyb_h.len() as f64;
            eprintln!(
                "    [HELDOUT n={}] LEX  nDCG@10={:.5} | Δ={:+.5} 95%CI=[{:+.5}, {:+.5}] W/L={}/{}",
                held_idx.len(),
                h_lex_m,
                hld,
                hllo,
                hlhi,
                hlw,
                hll
            );
            eprintln!(
                "    [HELDOUT n={}] HYB  nDCG@10={:.5} | Δ={:+.5} 95%CI=[{:+.5}, {:+.5}] W/L={}/{}",
                held_idx.len(),
                h_hyb_m,
                hhd,
                hhlo,
                hhhi,
                hhw,
                hhl
            );
        }
    }
}

fn build_union_db(
    mix_db_path: &Path,
    parts: &[(&str, &Connection)],
    models: &[PathBuf],
) -> Connection {
    fs::create_dir_all(mix_db_path.parent().unwrap()).unwrap();
    let total_sources: i64 = parts
        .iter()
        .map(|(_, c)| {
            c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap()
        })
        .sum();
    let mut c = footnote_search::store::open(mix_db_path, true).unwrap();
    let have: i64 = c
        .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
        .unwrap();
    if have == total_sources {
        return c;
    }
    drop(c);
    let _ = fs::remove_file(mix_db_path);
    let _ = fs::remove_file(format!("{}-wal", mix_db_path.display()));
    let _ = fs::remove_file(format!("{}-shm", mix_db_path.display()));
    c = footnote_search::store::open(mix_db_path, true).unwrap();

    let identities: Vec<String> = models
        .iter()
        .map(|m| footnote_search::semantic::identity(m).unwrap().0)
        .collect();
    let tx = c.transaction().unwrap();
    if let Some((_, first_db)) = parts.first() {
        let mut s = first_db
            .prepare("SELECT identity, manifest, helper_sha256, dimension FROM embedding_models")
            .unwrap();
        for row in s
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .unwrap()
        {
            let (id, manifest, helper, dim) = row.unwrap();
            tx.execute(
                "INSERT OR IGNORE INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES(?1,?2,?3,?4)",
                params![id, manifest, helper, dim],
            )
            .unwrap();
        }
    }
    let mut next_sid = 1i64;
    let mut next_cid = 1i64;
    for (prefix, src_db) in parts {
        let mut sid_map = HashMap::new();
        {
            let mut s = src_db
                .prepare("SELECT id, root, path, sha256, revision, status, extractor FROM sources ORDER BY id")
                .unwrap();
            for row in s
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                })
                .unwrap()
            {
                let (old_id, root, path, sha, rev, status, ext) = row.unwrap();
                let new_id = next_sid;
                next_sid += 1;
                sid_map.insert(old_id, new_id);
                tx.execute(
                    "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![new_id, root, format!("{prefix}__{path}"), sha, rev, status, ext],
                )
                .unwrap();
            }
        }
        let mut cid_map = HashMap::new();
        {
            let mut s = src_db
                .prepare("SELECT id, source_id, heading, page, line, text FROM chunks ORDER BY id")
                .unwrap();
            for row in s
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
                .unwrap()
            {
                let (old_cid, old_sid, heading, page, line, text) = row.unwrap();
                let new_cid = next_cid;
                next_cid += 1;
                cid_map.insert(old_cid, new_cid);
                tx.execute(
                    "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![new_cid, sid_map[&old_sid], heading, page, line, text],
                )
                .unwrap();
            }
        }
        for id in &identities {
            let mut s = src_db
                .prepare("SELECT id, signature, vector FROM embeddings WHERE model=?1 AND kind='chunk' ORDER BY id")
                .unwrap();
            for row in s
                .query_map([id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                })
                .unwrap()
            {
                let (old_cid, sig, vec_blob) = row.unwrap();
                let new_cid = cid_map[&old_cid];
                tx.execute(
                    "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES(?1,'chunk',?2,?3,?4)",
                    params![id, new_cid, sig, vec_blob],
                )
                .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    c
}

#[test]
#[ignore]
fn bench_preregistered_ab_79() {
    if std::env::var("FOOTNOTE_RUN_BENCHES").as_deref() != Ok("1") {
        eprintln!("skipping bench_preregistered_ab_79 (set FOOTNOTE_RUN_BENCHES=1 to run)");
        return;
    }

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let data_root = std::env::var_os("FOOTNOTE_BENCH_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("bench/.cache"));
    let allo_dir = std::env::var_os("FOOTNOTE_ALLOPROF_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_root.join("alloprof/converted"));
    let work_temp = tempfile::tempdir().unwrap();
    let work_root = std::env::var_os("FOOTNOTE_BENCH_WORK_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| work_temp.path().to_path_buf());
    let db_root = work_root.join("bench-dbs");
    let state_dir = work_root.join("bench-state");
    let models_root = std::env::var_os("FOOTNOTE_MODELS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("artifacts/models"));
    let models = vec![models_root.join("bekko-a8m"), models_root.join("gte-small")];
    if !allo_dir.join("corpus.jsonl").is_file()
        || !data_root.join("syntec/documents.json").is_file()
        || !models.iter().all(|m| m.join("manifest.json").is_file())
    {
        eprintln!(
            "skipping bench_preregistered_ab_79: datasets or models not present \
             (set FOOTNOTE_BENCH_DATA_DIR, FOOTNOTE_ALLOPROF_DIR, FOOTNOTE_MODELS_DIR)"
        );
        return;
    }

    let syntec = load_syntec(&data_root.join("syntec"));
    let alloprof = load_alloprof(&allo_dir);
    let scifact = load_beir(&data_root.join("scifact"), "test.tsv");
    let nfcorpus = load_beir(&data_root.join("nfcorpus"), "test.tsv");

    let db_syntec = ensure_embedded_db(
        &db_root.join("syntec.db"),
        &state_dir,
        &syntec.docs,
        &models,
    );
    let db_alloprof = ensure_embedded_db(
        &db_root.join("alloprof.db"),
        &state_dir,
        &alloprof.docs,
        &models,
    );
    let db_scifact = ensure_embedded_db(
        &db_root.join("scifact.db"),
        &state_dir,
        &scifact.docs,
        &models,
    );
    let db_nfcorpus = ensure_embedded_db(
        &db_root.join("nfcorpus.db"),
        &state_dir,
        &nfcorpus.docs,
        &models,
    );

    if std::env::var("FOOTNOTE_BENCH_ONLY_MIX").as_deref() != Ok("1") {
        eval_dataset("syntec", &syntec, &db_syntec, &models, true, true);
        eval_dataset("alloprof", &alloprof, &db_alloprof, &models, false, true);
        eval_dataset("scifact", &scifact, &db_scifact, &models, false, false);
        eval_dataset("nfcorpus", &nfcorpus, &db_nfcorpus, &models, false, false);
    }

    // Construct exact mix-fr-en union (3,039 test queries, 11,462 docs) reusing exact embeddings
    let db_mix = build_union_db(
        &db_root.join("mix_fr_en.db"),
        &[
            ("alloprof", &db_alloprof),
            ("syntec", &db_syntec),
            ("nfcorpus", &db_nfcorpus),
            ("scifact", &db_scifact),
        ],
        &models,
    );
    let mut mix_queries = Vec::new();
    let mut mix_qrels = HashMap::new();
    for (prefix, ds) in [
        ("alloprof", &alloprof),
        ("syntec", &syntec),
        ("nfcorpus", &nfcorpus),
        ("scifact", &scifact),
    ] {
        for (qid, text) in &ds.queries {
            mix_queries.push((format!("{prefix}__{qid}"), text.clone()));
        }
        for (qid, rels) in &ds.qrels {
            let mapped = rels
                .iter()
                .map(|(d, r)| (format!("{prefix}__{d}"), *r))
                .collect();
            mix_qrels.insert(format!("{prefix}__{qid}"), mapped);
        }
    }
    let mix_ds = Dataset {
        docs: vec![],
        queries: mix_queries,
        qrels: mix_qrels,
    };
    eval_dataset("mix-fr-en", &mix_ds, &db_mix, &models, false, false);
}
