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
    Index, IndexReader, IndexWriter, Term,
    collector::TopDocs,
    doc,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::{FAST, Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions},
    tokenizer::{
        AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, Stemmer, TextAnalyzer, Token,
        TokenStream, Tokenizer,
    },
};

const ANALYZER: &str = "footnote_subword_v2";
// 3: `id` is a fast field only; it was also stored and never read back from the store (#220).
const SCHEMA_VERSION: u64 = 3;
const META: &str = "footnote.json";
/// Writer heap of a bulk build.
const WRITER_HEAP: usize = 256_000_000;
/// Smallest budget Tantivy accepts for one writer thread (`MEMORY_BUDGET_NUM_BYTES_MIN`).
const WRITER_HEAP_MIN: usize = 15_000_000;
/// Heap set aside per chunk to index: this many chunks fill a bulk build's heap.
const HEAP_PER_CHUNK: usize = 16_000;

/// Heap for a writer that indexes `chunks` chunks: the batch's own need, between Tantivy's floor and a bulk build's heap.
/// `Index::writer` drops to fewer threads when the budget cannot give each the floor, so a one-chunk append gets one thread
/// and 15 MB instead of up to eight threads and 256 MB.
fn writer_heap(chunks: u64) -> usize {
    usize::try_from(chunks)
        .unwrap_or(usize::MAX)
        .saturating_mul(HEAP_PER_CHUNK)
        .clamp(WRITER_HEAP_MIN, WRITER_HEAP)
}

/// Chunk ids a query keeps, built once per query and shared by the collector's per-segment copies.
/// Ids are dense row ids in practice, so one bit per id answers with one load; negative ids, or ids spread over a range far
/// wider than their count, fall back to a sorted list.
enum IdFilter {
    Bits(Vec<u64>),
    Sorted(Vec<i64>),
}
impl IdFilter {
    fn new(ids: &std::collections::HashSet<i64>) -> Self {
        let (Some(&min), Some(&max)) = (ids.iter().min(), ids.iter().max()) else {
            return Self::Bits(Vec::new());
        };
        if min >= 0 && (max as u64) < (ids.len() as u64).saturating_mul(64) + 4096 {
            let mut words = vec![0_u64; max as usize / 64 + 1];
            for &i in ids {
                words[i as usize / 64] |= 1 << (i % 64);
            }
            Self::Bits(words)
        } else {
            let mut v: Vec<i64> = ids.iter().copied().collect();
            v.sort_unstable();
            Self::Sorted(v)
        }
    }
    #[inline]
    fn contains(&self, id: u64) -> bool {
        match self {
            Self::Bits(words) => words
                .get((id / 64) as usize)
                .is_some_and(|w| (w >> (id % 64)) & 1 == 1),
            Self::Sorted(v) => i64::try_from(id).is_ok_and(|i| v.binary_search(&i).is_ok()),
        }
    }
}

struct Open {
    dir: PathBuf,
    built_seq: i64,
    db_id: Option<i64>,
    cipher_salt: Option<String>,
    reader: IndexReader,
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
    /// Inside `ready_only`: searches use a derived index only when it is already current and free, else FTS5.
    static READY_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with searches on this thread that never build, extend or wait for a derived index: an index that is missing,
/// behind its database, or locked by another build is skipped for FTS5. For context added to answers that must stay fast
/// (`footnote code`'s Library and Memory passages): the first search of a corpus without its index built it inline under
/// a blocking lock, and a query that searched 357 such corpora took minutes (#421).
pub fn ready_only<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            READY_ONLY.with(|r| r.set(self.0));
        }
    }
    let _restore = Restore(READY_ONLY.with(|r| r.replace(true)));
    f()
}

fn is_ready_only() -> bool {
    READY_ONLY.with(std::cell::Cell::get)
}
/// How many times this thread opened an index from disk since it started.
pub fn opened() -> u64 {
    OPENED.with(std::cell::Cell::get)
}

/// Tests only (#368): the cache is shared by every test thread, so a test that counts what it holds takes the write side
/// (`exclusive_cache`); every other use of the cache takes the read side and runs side by side with the rest.
#[cfg(test)]
static CACHE_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());
#[cfg(test)]
thread_local! {
    /// This thread holds the write side, so its own cache calls must not ask for the read side.
    static HOLDS_GATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
fn shared_cache() -> Option<std::sync::RwLockReadGuard<'static, ()>> {
    if HOLDS_GATE.with(std::cell::Cell::get) {
        None
    } else {
        Some(CACHE_GATE.read().unwrap_or_else(|e| e.into_inner()))
    }
}
#[cfg(test)]
struct ExclusiveCache(#[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>);
#[cfg(test)]
impl Drop for ExclusiveCache {
    fn drop(&mut self) {
        HOLDS_GATE.with(|h| h.set(false));
    }
}
#[cfg(test)]
fn exclusive_cache() -> ExclusiveCache {
    let g = CACHE_GATE.write().unwrap_or_else(|e| e.into_inner());
    HOLDS_GATE.with(|h| h.set(true));
    ExclusiveCache(g)
}

/// Close every open index (a resident daemon left unused): returns how many were open. One in use is freed when its search ends.
pub fn unload() -> usize {
    #[cfg(test)]
    let _shared = shared_cache();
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
fn analyzer() -> TextAnalyzer {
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
fn schema() -> (Schema, Field, Field, Field) {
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
/// Which database an index was built from (#286): the database's `application_id`, a random number a crawl or `index` gives
/// the database it builds from scratch. `None` for a database without one (all made before #286), whose index has none either.
/// shortcut: 31 random bits, so a re-fetch matches its predecessor's identity one time in two billion; the chunk
/// sequence check still applies on top.
fn db_identity(c: &Connection) -> Result<Option<i64>> {
    let id: i64 = c.pragma_query_value(None, "application_id", |r| r.get(0))?;
    Ok((id != 0).then_some(id))
}

/// Give a database being built from scratch (a crawl's `<db>.part`) its identity, before its index is built, so a leftover index
/// of the database it replaces never reads as this one's (#286). A database that has one keeps it.
pub fn assign_identity(c: &Connection) -> Result<()> {
    if db_identity(c)?.is_none() {
        let id: i64 = c.query_row("SELECT (random() & 2147483646) + 1", [], |r| r.get(0))?;
        c.pragma_update(None, "application_id", id)?;
    }
    Ok(())
}
type DirGate = (Mutex<bool>, std::sync::Condvar);
type DirLockMap = Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<DirGate>>>;

/// Per-directory in-process gates so threads synchronize before taking the OS `.tantivy.lock`.
static DIR_LOCKS: OnceLock<DirLockMap> = OnceLock::new();
static STAGING_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct InProcDirLock {
    gate: std::sync::Arc<DirGate>,
}

impl Drop for InProcDirLock {
    fn drop(&mut self) {
        let (lock, cv) = &*self.gate;
        let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
        *busy = false;
        cv.notify_one();
    }
}

struct DirLock {
    _in_proc: InProcDirLock,
    // OS lock sits beside `dir` (`<db>.tantivy.lock`) rather than inside it so Windows can remove/rename `dir` while locked.
    _file: Option<fs::File>,
}

fn lock_path_of(dir: &Path) -> PathBuf {
    let mut os = dir.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn acquire_in_proc_lock(dir: &Path) -> Result<InProcDirLock> {
    let key = std::path::absolute(dir)?;
    let map = DIR_LOCKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let gate = {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = guard.get(&key).and_then(std::sync::Weak::upgrade) {
            existing
        } else {
            let created = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            guard.insert(key, std::sync::Arc::downgrade(&created));
            created
        }
    };
    let (lock, cv) = &*gate;
    let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *busy {
        busy = cv.wait(busy).unwrap_or_else(|e| e.into_inner());
    }
    *busy = true;
    drop(busy);
    Ok(InProcDirLock { gate })
}

/// `acquire_dir_lock` without waiting: `None` while another thread or process holds the directory (a build or extension).
fn try_acquire_dir_lock(dir: &Path) -> Result<Option<DirLock>> {
    let key = std::path::absolute(dir)?;
    let map = DIR_LOCKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let gate = {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = guard.get(&key).and_then(std::sync::Weak::upgrade) {
            existing
        } else {
            let created = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            guard.insert(key, std::sync::Arc::downgrade(&created));
            created
        }
    };
    {
        let mut busy = gate.0.lock().unwrap_or_else(|e| e.into_inner());
        if *busy {
            return Ok(None);
        }
        *busy = true;
    }
    let in_proc = InProcDirLock { gate };
    let lock_path = lock_path_of(dir);
    footnote_core::no_links(&lock_path)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => f,
        // A read-only state folder: nobody can be building here either.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return Ok(Some(DirLock {
                _in_proc: in_proc,
                _file: None,
            }));
        }
        Err(e) => return Err(e).with_context(|| format!("open lock {}", lock_path.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(DirLock {
            _in_proc: in_proc,
            _file: Some(file),
        })),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("lock {}", lock_path.display()))
        }
    }
}

/// Remove the index an interrupted build left beside `part_db` (a `<db>.part` that no longer exists, #421, #425), under
/// its lock: an index another process holds (a crawl building or moving it) is kept, and so is one whose `<db>.part` is
/// back once the lock is held. The lock file goes only while this process holds it. Returns whether anything was removed.
pub fn remove_orphan(part_db: &Path) -> Result<bool> {
    let dir = PathBuf::from(format!("{}.tantivy", part_db.display()));
    let lock_path = lock_path_of(&dir);
    footnote_core::no_links(&dir)?;
    footnote_core::no_links(&lock_path)?;
    if fs::symlink_metadata(&dir).is_err() && fs::symlink_metadata(&lock_path).is_err() {
        return Ok(false);
    }
    let Some(lock) = try_acquire_dir_lock(&dir)? else {
        return Ok(false);
    };
    if fs::symlink_metadata(part_db).is_ok() {
        return Ok(false);
    }
    evict_cached(&dir, &None);
    if fs::symlink_metadata(&dir).is_ok() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("remove the orphan lexical index {}", dir.display()))?;
    }
    drop(lock);
    let _ = fs::remove_file(&lock_path);
    Ok(true)
}

/// Put the database `from` (built as `<db>.part`, #422) at `to` together with its derived index, under both indexes' locks.
/// The index `to` had (an earlier version's) is removed first, but a swap never fails for want of that: another process (a
/// daemon with the corpus open) can hold it on Windows. The database `from` carries its own identity (`assign_identity`
/// runs before any index is built beside it), so a leftover index of the earlier database reads as stale and is rebuilt,
/// never served (#286). A new index that cannot take the leftover's place is dropped, or left for `sweep_orphans`; either
/// only means the next search builds one.
pub fn swap_in(from: &Path, to: &Path) -> Result<()> {
    swap_in_with(from, to, |d| fs::remove_dir_all(d))
}

fn swap_in_with(
    from: &Path,
    to: &Path,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let (src, dst) = (
        PathBuf::from(format!("{}.tantivy", from.display())),
        PathBuf::from(format!("{}.tantivy", to.display())),
    );
    footnote_core::no_links(&src)?;
    footnote_core::no_links(&dst)?;
    let _dst_lock = acquire_dir_lock(&dst, i64::MAX, None)?;
    let src_lock = acquire_dir_lock(&src, i64::MAX, None)?;
    for dir in [&src, &dst] {
        evict_cached(dir, &None);
    }
    if fs::symlink_metadata(&dst).is_ok() {
        let _ = remove(&dst);
    }
    fs::rename(from, to).with_context(|| format!("move {} to {}", from.display(), to.display()))?;
    for sidecar in [
        format!("{}-wal", to.display()),
        format!("{}-shm", to.display()),
        format!("{}-wal", from.display()),
        format!("{}-shm", from.display()),
    ] {
        let _ = fs::remove_file(sidecar);
    }
    if fs::symlink_metadata(&dst).is_err() {
        if src.is_dir() {
            let _ = fs::rename(&src, &dst);
        }
    } else if src.is_dir() {
        let _ = remove(&src);
    }
    drop(src_lock);
    let _ = fs::remove_file(lock_path_of(&src));
    Ok(())
}

/// Bytes under `dir`, links not followed.
fn dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .fold(0, |n, e| match e.file_type() {
            Ok(t) if t.is_dir() => n + dir_bytes(&e.path()),
            Ok(_) => n + e.metadata().map_or(0, |m| m.len()),
            Err(_) => n,
        })
}

/// Remove the `<db>.part.tantivy` folders directly inside `dir` whose `<db>.part` is gone and that nothing wrote to for
/// `min_age`: what an interrupted build left (#285, #286). A folder whose build still runs keeps its `.part` file, or its
/// lock (`remove_orphan`), and stays. With `dry_run` nothing is removed. Returns how many folders went (or would) and the
/// bytes they held.
pub fn sweep_orphans(dir: &Path, min_age: std::time::Duration, dry_run: bool) -> (usize, u64) {
    let (mut count, mut bytes) = (0, 0);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let Some(part_db) = path
            .to_str()
            .and_then(|p| p.strip_suffix(".tantivy"))
            .filter(|p| p.ends_with(".part"))
            .map(PathBuf::from)
        else {
            continue;
        };
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= min_age);
        if !entry.file_type().is_ok_and(|t| t.is_dir())
            || !old_enough
            || fs::symlink_metadata(&part_db).is_ok()
        {
            continue;
        }
        let size = dir_bytes(&path);
        if dry_run || remove_orphan(&part_db).unwrap_or(false) {
            count += 1;
            bytes += size;
        }
    }
    (count, bytes)
}

fn leaf_no_link(p: &Path) -> Result<()> {
    anyhow::ensure!(
        !footnote_core::is_link(p),
        "symlinks/reparse points are not allowed"
    );
    Ok(())
}

fn acquire_dir_lock(dir: &Path, seq: i64, id: Option<i64>) -> Result<DirLock> {
    let in_proc = acquire_in_proc_lock(dir)?;
    let lock_path = lock_path_of(dir);
    leaf_no_link(&lock_path)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => {
            f.lock()
                .with_context(|| format!("lock {}", lock_path.display()))?;
            Some(f)
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) && matches!(read_built(dir, id), Ok(MetaState::Ready(b)) if seq <= b) =>
        {
            None
        }
        Err(e) => {
            return Err(e).with_context(|| format!("open lock {}", lock_path.display()));
        }
    };
    Ok(DirLock {
        _in_proc: in_proc,
        _file: file,
    })
}

/// State of the derived Tantivy directory on disk.
enum MetaState {
    /// Derived directory does not exist yet (first run): safe to build from SQLite.
    Absent,
    /// Derived directory exists without `footnote.json` (interrupted initial build).
    Incomplete,
    /// Derived directory and `footnote.json` are present and valid up to `built_seq`.
    Ready(i64),
    /// Built by another analyzer (before sub-word tokens, #678) or from another database (#286): its terms or chunk ids no
    /// longer match, so it is rebuilt.
    Stale,
}

fn read_meta_bytes(meta: &Path) -> std::io::Result<Vec<u8>> {
    // On Windows, `MoveFileExW` replacing an existing file can briefly yield `NotFound` or `PermissionDenied`
    // (`STATUS_DELETE_PENDING`) to a concurrent lockless reader before the replacement entry becomes visible.
    #[cfg(windows)]
    for attempt in 0..15 {
        match fs::read(meta) {
            Ok(bytes) => return Ok(bytes),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) && attempt < 14 =>
            {
                if attempt < 5 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            Err(e) => return Err(e),
        }
    }
    fs::read(meta)
}

fn read_built(dir: &Path, id: Option<i64>) -> Result<MetaState> {
    read_built_with(dir, footnote_core::no_links, id)
}

/// `read_built` with the caller's check that `footnote.json` is no link. An index built from another database than the one
/// with identity `id` is `Stale` (#286).
fn read_built_with(
    dir: &Path,
    no_link: impl Fn(&Path) -> Result<()>,
    id: Option<i64>,
) -> Result<MetaState> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MetaState::Absent),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("inspect derived lexical index {}", dir.display()));
        }
        Ok(m) if !m.is_dir() => {
            anyhow::bail!(
                "corrupt derived lexical index at {}: expected directory (remove {} and re-index)",
                dir.display(),
                dir.display()
            );
        }
        Ok(_) => {}
    }
    let meta = dir.join(META);
    no_link(&meta)?;
    let bytes = match read_meta_bytes(&meta) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MetaState::Incomplete),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "corrupt derived lexical index metadata at {} (remove {} and re-index)",
                    meta.display(),
                    dir.display()
                )
            });
        }
    };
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
    if v["analyzer"] != ANALYZER
        || v["schema"].as_u64() != Some(SCHEMA_VERSION)
        || v["db_id"].as_i64() != id
    {
        return Ok(MetaState::Stale);
    }
    Ok(MetaState::Ready(seq))
}
fn cleanup_stale_meta_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        if bytes.starts_with(b".footnote.json.")
            && bytes.ends_with(b".tmp")
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}
fn write_built(dir: &Path, seq: i64, id: Option<i64>) -> Result<()> {
    let payload = serde_json::json!({
        "built_seq": seq,
        "db_id": id,
        "analyzer": ANALYZER,
        "schema": SCHEMA_VERSION,
        "tantivy": "0.27"
    })
    .to_string();
    let mut tmp = tempfile::Builder::new()
        .prefix(".footnote.json.")
        .suffix(".tmp")
        .tempfile_in(dir)
        .with_context(|| format!("create temp metadata in {}", dir.display()))?;
    use std::io::Write as _;
    tmp.write_all(payload.as_bytes())?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    let target = dir.join(META);
    #[cfg(windows)]
    {
        let mut temp_path = tmp.into_temp_path();
        let mut attempt = 0_u8;
        loop {
            match temp_path.persist(&target) {
                Ok(()) => break,
                Err(e)
                    if e.error.kind() == std::io::ErrorKind::PermissionDenied && attempt < 50 =>
                {
                    attempt += 1;
                    temp_path = e.path;
                    if attempt <= 5 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                Err(e) => {
                    return Err(e.error).with_context(|| format!("persist {}", target.display()));
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        tmp.into_temp_path()
            .persist(&target)
            .map_err(|e| e.error)
            .with_context(|| format!("persist {}", target.display()))?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    cleanup_stale_meta_temps(dir);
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
    up_to: i64,
) -> Result<()> {
    if up_to <= after {
        return Ok(());
    }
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
             WHERE c.id > ?1 AND c.id <= ?2 ORDER BY c.id",
        )?;
        let mut rows = s.query([after, up_to])?;
        while let Some(r) = rows.next()? {
            let cid = r.get::<_, i64>(0)?;
            let heading = r.get_ref(1)?.as_str()?;
            let text = r.get_ref(2)?.as_str()?;
            let path = r.get_ref(3)?.as_str()?;
            let slug = if path.is_empty() {
                String::new()
            } else {
                crate::store::source_url(path, &mut urls)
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
        let mut s =
            c.prepare("SELECT id,heading,text FROM chunks WHERE id>?1 AND id<=?2 ORDER BY id")?;
        let mut rows = s.query([after, up_to])?;
        while let Some(r) = rows.next()? {
            let cid = r.get::<_, i64>(0)?;
            let heading = r.get_ref(1)?.as_str()?;
            let text = r.get_ref(2)?.as_str()?;
            writer.add_document(
                doc!(id => cid as u64, body => format!("{heading}\n{text}"), url => ""),
            )?;
        }
    }
    Ok(())
}

fn commit_with_seq(writer: &mut IndexWriter, seq: i64) -> Result<()> {
    let mut commit = writer.prepare_commit()?;
    let payload = serde_json::json!({
        "built_seq": seq,
        "analyzer": ANALYZER,
        "schema": SCHEMA_VERSION,
    })
    .to_string();
    commit.set_payload(&payload);
    commit.commit()?;
    Ok(())
}

fn payload_seq(metas: &tantivy::IndexMeta, dir: &Path) -> Result<Option<i64>> {
    let Some(raw) = metas.payload.as_deref() else {
        return Ok(None);
    };
    let v: serde_json::Value = serde_json::from_str(raw).with_context(|| {
        format!(
            "corrupt derived lexical index commit payload at {} (remove {} and re-index)",
            dir.display(),
            dir.display()
        )
    })?;
    let seq = v["built_seq"].as_i64().with_context(|| {
        format!(
            "corrupt derived lexical index commit payload at {}: missing built_seq (remove {} and re-index)",
            dir.display(),
            dir.display()
        )
    })?;
    if v["analyzer"] != ANALYZER || v["schema"].as_u64() != Some(SCHEMA_VERSION) {
        anyhow::bail!(
            "corrupt derived lexical index commit payload at {}: analyzer/schema mismatch (remove {} and re-index)",
            dir.display(),
            dir.display()
        );
    }
    Ok(Some(seq))
}

fn staging_prefix(dir: &Path) -> std::ffi::OsString {
    let mut prefix = dir
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| std::ffi::OsString::from("tantivy"));
    prefix.push(".tmp-");
    prefix
}

struct StagingGuard(Option<PathBuf>);

impl StagingGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn cleanup_stale_staging(dir: &Path) {
    let parent = parent_dir(dir);
    let prefix = staging_prefix(dir);
    let prefix_bytes = prefix.as_encoded_bytes();
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(prefix_bytes)
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn next_staging_dir(dir: &Path) -> Result<PathBuf> {
    let parent = parent_dir(dir);
    let prefix = staging_prefix(dir);
    let pid = std::process::id();
    loop {
        let n = STAGING_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut name = prefix.clone();
        name.push(format!("{pid}-{n}"));
        let candidate = parent.join(name);
        footnote_core::no_links(&candidate)?;
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
}

fn is_writer_locked(dir: &Path) -> bool {
    let lock_path = dir.join(".tantivy-writer.lock");
    let Ok(file) = fs::OpenOptions::new().write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

fn evict_cached(dir: &Path, cipher_salt: &Option<String>) {
    let removed = OPEN
        .get()
        .and_then(|cell| cell.lock().ok())
        .and_then(|mut cache| {
            cache
                .iter()
                .position(|o| o.dir == dir && &o.cipher_salt == cipher_salt)
                .map(|pos| cache.remove(pos))
        });
    drop(removed);
}

fn index_chunks_and_commit(
    c: &Connection,
    index: &Index,
    id: Field,
    body: Field,
    url: Field,
    after: i64,
    seq: i64,
) -> Result<()> {
    let chunks: i64 = if seq > after {
        c.query_row(
            "SELECT count(*) FROM chunks WHERE id>?1 AND id<=?2",
            [after, seq],
            |r| r.get(0),
        )
        .unwrap_or(i64::MAX)
    } else {
        0
    };
    let mut writer: IndexWriter = index
        .writer(writer_heap(chunks.max(0) as u64))
        .context("lexical index is locked")?;
    if let Err(err) = add_chunks(c, &mut writer, id, body, url, after, seq)
        .and_then(|()| commit_with_seq(&mut writer, seq))
    {
        let _ = writer.wait_merging_threads();
        return Err(err);
    }
    writer.wait_merging_threads()?;
    Ok(())
}

fn build_fresh_in_staging(
    c: &Connection,
    dir: &Path,
    schema: Schema,
    id: Field,
    body: Field,
    url: Field,
    seq: i64,
) -> Result<()> {
    cleanup_stale_staging(dir);
    let staging = next_staging_dir(dir)?;
    let mut guard = StagingGuard(Some(staging.clone()));
    crate::state::ensure_private_dir(&staging)?;
    {
        let index = Index::create_in_dir(&staging, schema).context("create lexical index")?;
        index.tokenizers().register(ANALYZER, analyzer());
        index_chunks_and_commit(c, &index, id, body, url, 0, seq)?;
    }
    write_built(&staging, seq, db_identity(c)?)?;
    fs::rename(&staging, dir)
        .with_context(|| format!("publish derived lexical index at {}", dir.display()))?;
    guard.disarm();
    #[cfg(not(windows))]
    if let Ok(d) = fs::File::open(parent_dir(dir)) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Open the derived index, creating it or appending the chunks it has not seen yet.
/// Caller holds `DirLock` when `cipher_salt.is_none()`.
fn open_locked(c: &Connection, dir: PathBuf, cipher_salt: Option<String>) -> Result<Option<Open>> {
    let seq = sequence(c)?;
    open_with_state(c, dir, cipher_salt, seq, None)
}

fn open_with_state(
    c: &Connection,
    dir: PathBuf,
    cipher_salt: Option<String>,
    seq: i64,
    prechecked: Option<(Option<i64>, MetaState, bool)>,
) -> Result<Option<Open>> {
    OPENED.with(|n| n.set(n.get() + 1));
    let (schema, id, body, url) = schema();
    if cipher_salt.is_some() {
        let index = Index::create_in_ram(schema);
        index.tokenizers().register(ANALYZER, analyzer());
        index_chunks_and_commit(c, &index, id, body, url, 0, seq)?;
        let reader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()?;
        return Ok(Some(Open {
            dir,
            built_seq: seq,
            db_id: None,
            cipher_salt,
            reader,
            body,
            url,
        }));
    }

    let (db_id, state, locked) = match prechecked {
        Some(p) => p,
        None => {
            let db_id = db_identity(c)?;
            let state = read_built_with(&dir, leaf_no_link, db_id)?;
            (db_id, state, true)
        }
    };
    let built = match state {
        MetaState::Absent => None,
        MetaState::Ready(meta_seq) => Some(meta_seq),
        MetaState::Stale | MetaState::Incomplete => {
            evict_cached(&dir, &cipher_salt);
            if is_writer_locked(&dir) {
                if matches!(state, MetaState::Stale) {
                    return Ok(None);
                }
                anyhow::bail!("lexical index is locked");
            }
            if let Err(err) = fs::remove_dir_all(&dir) {
                // A process of the previous version may still hold it open (Windows): use FTS5 until the folder can go.
                if matches!(state, MetaState::Stale) {
                    return Ok(None);
                }
                return Err(err).with_context(|| {
                    format!(
                        "clean up incomplete derived lexical index at {}",
                        dir.display()
                    )
                });
            }
            None
        }
    };

    let (index, built_seq) = match built {
        Some(meta_seq) => {
            let index = Index::open_in_dir(&dir).with_context(|| {
                format!(
                    "corrupt derived lexical index at {} (remove {} and re-index)",
                    dir.display(),
                    dir.display()
                )
            })?;
            if meta_seq >= seq && (!locked || is_ready_only()) {
                (index, meta_seq)
            } else {
                index.tokenizers().register(ANALYZER, analyzer());
                let metas = index.load_metas().with_context(|| {
                    format!(
                        "corrupt derived lexical index at {} (remove {} and re-index)",
                        dir.display(),
                        dir.display()
                    )
                })?;
                // Commit payload advances atomically with Tantivy's `meta.json`; prefer it over a lagging `footnote.json`
                // after a crash between `commit()` and `write_built()` so chunks are never appended twice (#189).
                let committed_seq = match payload_seq(&metas, &dir)? {
                    Some(p) => meta_seq.max(p),
                    None => meta_seq,
                };
                if seq > committed_seq {
                    // The database grew since the caller checked (#286): a search that must not write leaves it for the next build.
                    if is_ready_only() {
                        return Ok(None);
                    }
                    evict_cached(&dir, &cipher_salt);
                    index_chunks_and_commit(c, &index, id, body, url, committed_seq, seq)?;
                    write_built(&dir, seq, db_id)?;
                    (index, seq)
                } else {
                    if committed_seq > meta_seq && locked && !is_ready_only() {
                        write_built(&dir, committed_seq, db_id)?;
                    }
                    (index, committed_seq)
                }
            }
        }
        None => {
            build_fresh_in_staging(c, &dir, schema, id, body, url, seq)?;
            let index = Index::open_in_dir(&dir).with_context(|| {
                format!(
                    "corrupt derived lexical index at {} (remove {} and re-index)",
                    dir.display(),
                    dir.display()
                )
            })?;
            index.tokenizers().register(ANALYZER, analyzer());
            (index, seq)
        }
    };
    let reader = index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()?;
    Ok(Some(Open {
        dir,
        built_seq: seq.max(built_seq),
        db_id,
        cipher_salt,
        reader,
        body,
        url,
    }))
}
/// Where a database's derived index stands, for listings (#425).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexState {
    /// Current: searches use it at once.
    Built,
    /// Built, but behind the database (or by another analyzer): the next search extends or rebuilds it.
    Stale,
    /// None yet (or only an interrupted build, or one left at the `<db>.part` name): the first search builds it.
    Missing,
    /// Another thread or process holds its lock (a build or an extension).
    Building,
}

impl IndexState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Stale => "stale",
            Self::Missing => "missing",
            Self::Building => "building",
        }
    }
}

/// Whether a build or an extension holds `dir`'s lock, in this process or another, read without taking or creating it.
fn is_building(dir: &Path) -> bool {
    let in_proc = DIR_LOCKS.get().is_some_and(|map| {
        std::path::absolute(dir).ok().is_some_and(|key| {
            map.lock()
                .ok()
                .and_then(|m| m.get(&key)?.upgrade())
                .is_some_and(|gate| *gate.0.lock().unwrap_or_else(|e| e.into_inner()))
        })
    });
    if in_proc {
        return true;
    }
    // A shared lock for an instant: it fails only while a holder has the exclusive one. A missing lock file: nobody built.
    // The caller checked the lock path is no link.
    let Ok(file) = fs::File::open(lock_path_of(dir)) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
}

/// The state of `c`'s derived index, without building, extending, opening for write or waiting for it, as `ready_only`
/// searches read it. `Ok(None)`: this database has no derived index on disk (in-memory or encrypted).
///
/// Only the index folder and its `footnote.json` are checked for links: the folder sits beside the database, whose path
/// `store::open` already checked, and walking every ancestor again for each of 400 corpora made `docs list` 15 % slower.
pub fn index_state(c: &Connection) -> Result<Option<IndexState>> {
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    if cipher_salt(c)?.is_some() {
        return Ok(None);
    }
    let leaf = |p: &Path| {
        anyhow::ensure!(
            !footnote_core::is_link(p),
            "symlinks/reparse points are not allowed"
        );
        Ok(())
    };
    leaf(&dir)?;
    leaf(&lock_path_of(&dir))?;
    if is_building(&dir) {
        return Ok(Some(IndexState::Building));
    }
    let seq = sequence(c)?;
    Ok(Some(match read_built_with(&dir, leaf, db_identity(c)?) {
        Ok(MetaState::Ready(built)) if built >= seq => IndexState::Built,
        Ok(MetaState::Ready(_) | MetaState::Stale) => IndexState::Stale,
        // A corrupt index is rebuilt by the next build, like an absent one.
        Ok(MetaState::Absent | MetaState::Incomplete) | Err(_) => IndexState::Missing,
    }))
}

/// Build or extend the derived index now, so the first query does not pay for it (at one million chunks that is about 35 s).
/// `Ok(None)`: this database has no derived index (in-memory).
pub fn sync(c: &Connection) -> Result<Option<i64>> {
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    if cipher_salt.is_some() {
        return Ok(open_locked(c, dir, cipher_salt)?.map(|o| o.built_seq));
    }
    footnote_core::no_links(&dir)?;
    let seq = sequence(c)?;
    let _lock = acquire_dir_lock(&dir, seq, db_identity(c)?)?;
    Ok(open_locked(c, dir, cipher_salt)?.map(|o| o.built_seq))
}
/// Chunk ids and BM25 scores matching any of the query's words, best first. `Ok(None)`: no derived index here, use FTS5.
pub fn top_hits(c: &Connection, query: &str, n: usize) -> Result<Option<Vec<(i64, f32)>>> {
    filtered_hits(c, query, n, None, None)
}

fn take_current_cached(
    cell: &Mutex<Vec<std::sync::Arc<Open>>>,
    dir: &Path,
    cipher_salt: &Option<String>,
    seq: i64,
    db_id: Option<i64>,
) -> Result<Option<std::sync::Arc<Open>>> {
    let cached = {
        let cache = cell
            .lock()
            .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
        cache
            .iter()
            .find(|o| o.dir == dir && &o.cipher_salt == cipher_salt && o.db_id == db_id)
            .cloned()
    };
    let Some(cached) = cached else {
        return Ok(None);
    };
    // Validate on-disk identity and metadata without holding OPEN: searches for other corpora
    // must not wait on filesystem reads. The caller checked the index directory and its ancestors.
    let current = cached.built_seq == seq
        && (cached.cipher_salt.is_some()
            || matches!(
                read_built_with(dir, leaf_no_link, db_id),
                Ok(MetaState::Ready(built)) if built >= seq
            ));
    let mut cache = cell
        .lock()
        .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
    if let Some(i) = cache
        .iter()
        .position(|o| std::sync::Arc::ptr_eq(o, &cached))
    {
        cache.remove(i);
        if current {
            cache.push(cached.clone());
        }
    }
    Ok(current.then_some(cached))
}

pub(crate) fn filtered_hits(
    c: &Connection,
    query: &str,
    n: usize,
    only: Option<&std::collections::HashSet<i64>>,
    except: Option<&std::collections::HashSet<i64>>,
) -> Result<Option<Vec<(i64, f32)>>> {
    #[cfg(test)]
    let _shared = shared_cache();
    let seq = sequence(c)?;
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    let db_id = if cipher_salt.is_none() {
        // This API also accepts SQLite connections opened outside store::open.
        footnote_core::no_links(&dir)?;
        db_identity(c)?
    } else {
        None
    };
    let cell = OPEN.get_or_init(|| Mutex::new(Vec::new()));
    let o = match take_current_cached(cell, &dir, &cipher_salt, seq, db_id)? {
        Some(o) => o,
        None => {
            let (_lock, seq, prechecked) = if is_ready_only() {
                // Never build, extend or wait (#421): only an index that is current and free is opened.
                if cipher_salt.is_some() {
                    return Ok(None);
                }
                let Some(lock) = try_acquire_dir_lock(&dir)? else {
                    return Ok(None);
                };
                // The one reading of the sequence this search acts on (#286): `open_locked` never extends under `ready_only`.
                let state = read_built_with(&dir, leaf_no_link, db_id)?;
                if !matches!(state, MetaState::Ready(built) if built >= seq) {
                    return Ok(None);
                }
                (Some(lock), sequence(c)?, Some((db_id, state, true)))
            } else if cipher_salt.is_none() {
                let state = read_built_with(&dir, leaf_no_link, db_id)?;
                if matches!(state, MetaState::Ready(built) if built >= seq) {
                    (None, seq, Some((db_id, state, false)))
                } else {
                    let lock = acquire_dir_lock(&dir, seq, db_id)?;
                    (Some(lock), sequence(c)?, None)
                }
            } else {
                (None, seq, None)
            };
            match take_current_cached(cell, &dir, &cipher_salt, seq, db_id)? {
                Some(o) => o,
                None => {
                    let mut from_cache = false;
                    let was_unlocked = matches!(prechecked, Some((_, _, false)));
                    let o =
                        match open_with_state(c, dir.clone(), cipher_salt.clone(), seq, prechecked)
                        {
                            Ok(Some(o)) => std::sync::Arc::new(o),
                            Ok(None) => return Ok(None),
                            Err(_) if was_unlocked => {
                                let _lock = acquire_dir_lock(&dir, seq, db_id)?;
                                let seq = sequence(c)?;
                                if let Some(cached) =
                                    take_current_cached(cell, &dir, &cipher_salt, seq, db_id)?
                                {
                                    from_cache = true;
                                    cached
                                } else {
                                    let Some(o) = open_with_state(
                                        c,
                                        dir.clone(),
                                        cipher_salt.clone(),
                                        seq,
                                        None,
                                    )?
                                    else {
                                        return Ok(None);
                                    };
                                    std::sync::Arc::new(o)
                                }
                            }
                            Err(err) => return Err(err),
                        };
                    if from_cache {
                        o
                    } else {
                        let evicted = {
                            let mut cache = cell
                                .lock()
                                .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
                            if let Some(i) = cache.iter().position(|existing| {
                                existing.dir == dir && existing.cipher_salt == cipher_salt
                            }) {
                                cache.remove(i);
                            }
                            cache.push(o.clone());
                            if cache.len() > MAX_OPEN {
                                Some(cache.remove(0))
                            } else {
                                None
                            }
                        };
                        drop(evicted);
                        o
                    }
                }
            }
        }
    };
    let mut analyzer = analyzer();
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
    // A segment without the `id` column is an error, as it was before the tie-break below; it cannot fail inside the collector.
    for segment in searcher.segment_readers() {
        segment.fast_fields().u64("id")?;
    }
    // Equal scores order by chunk id, never by `DocAddress`: the writer's threads and merges give the same chunks different
    // addresses in every build of the derived index, so ties came back in a different order in each process (#361).
    let top = TopDocs::with_limit(n.max(1)).tweak_score(|segment: &tantivy::SegmentReader| {
        let ids = segment
            .fast_fields()
            .u64("id")
            .map(|col| col.first_or_default_col(u64::MAX));
        move |doc: tantivy::DocId, score: tantivy::Score| {
            let id = ids.as_ref().map_or(u64::MAX, |col| col.get_val(doc));
            (score, std::cmp::Reverse(id))
        }
    });
    let hits = if only.is_some() || except.is_some_and(|ids| !ids.is_empty()) {
        // FilterCollector clones its predicate per segment, so the set is shared and answers with one load per document.
        let only = only.map(|ids| std::sync::Arc::new(IdFilter::new(ids)));
        let except = except.map(|ids| std::sync::Arc::new(IdFilter::new(ids)));
        searcher.search(
            &query,
            &tantivy::collector::FilterCollector::new(
                "id".to_owned(),
                move |id: u64| {
                    only.as_ref().is_none_or(|ids| ids.contains(id))
                        && except.as_ref().is_none_or(|ids| !ids.contains(id))
                },
                top,
            ),
        )?
    } else {
        searcher.search(&query, &top)?
    };
    let ids: Vec<(i64, f32)> = hits
        .into_iter()
        // A chunk without an id gets `u64::MAX`; it is skipped, as before.
        .filter(|((_, std::cmp::Reverse(id)), _)| *id != u64::MAX)
        .map(|((score, std::cmp::Reverse(id)), _)| (id as i64, score))
        .collect();
    Ok(Some(ids))
}

/// Same as `top_hits`, ids only.
pub fn top_ids(c: &Connection, query: &str, n: usize) -> Result<Option<Vec<i64>>> {
    Ok(top_hits(c, query, n)?.map(|h| h.into_iter().map(|(id, _)| id).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Tokens of `text` with their byte offsets, in order, as the analyzer's tokenizer gives them.
    fn subwords(text: &str) -> Vec<(String, usize, usize)> {
        let mut tokenizer = SubwordTokenizer::default();
        let mut stream = tokenizer.token_stream(text);
        let mut out = Vec::new();
        while stream.advance() {
            let t = stream.token();
            out.push((t.text.clone(), t.offset_from, t.offset_to));
        }
        out
    }

    fn db(dir: &Path) -> Connection {
        let c = Connection::open(dir.join("k.db")).unwrap();
        c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
        c
    }
    #[test]
    fn subword_token_stream_gives_parts_then_joined_with_byte_offsets() {
        let t = |w: &str, a, b| (w.to_owned(), a, b);
        assert_eq!(subwords(""), vec![]);
        assert_eq!(subwords("__ _"), vec![]);
        assert_eq!(
            subwords("run_flags"),
            vec![t("run", 0, 3), t("flags", 4, 9), t("runflags", 0, 9)]
        );
        assert_eq!(
            subwords("é HTTPServer"),
            vec![
                t("é", 0, 2),
                t("HTTP", 3, 7),
                t("Server", 7, 13),
                t("HTTPServer", 3, 13)
            ]
        );
        assert_eq!(
            subwords("日本 ed25519 _a_B"),
            vec![
                t("日本", 0, 6),
                t("ed25519", 7, 14),
                t("a", 16, 17),
                t("B", 18, 19),
                t("aB", 15, 19)
            ]
        );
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
    /// #361: equal BM25 scores order by chunk id, whatever segment layout the build gave the chunks. Each fresh index is built by
    /// several writer threads, so `DocAddress` order differs between builds; the ranking must not.
    #[test]
    fn tied_scores_rank_by_chunk_id_in_every_build() {
        let want: Vec<i64> = (1..=40).collect();
        for _ in 0..4 {
            let t = tempfile::tempdir().unwrap();
            let c = db(t.path());
            c.execute_batch("BEGIN").unwrap();
            for i in 0..6000 {
                c.execute(
                    "INSERT INTO chunks(heading,text) VALUES('h',?1)",
                    [format!("alpha beta gamma {}", i % 7)],
                )
                .unwrap();
            }
            c.execute_batch("COMMIT").unwrap();
            let got = top_ids(&c, "alpha beta", 40).unwrap().unwrap();
            assert_eq!(got, want);
        }
    }
    /// #421: inside `ready_only` a search never builds, extends or waits for the derived index; FTS5 answers instead.
    #[test]
    fn ready_only_searches_never_build_extend_or_wait() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        let dir = t.path().join("k.db.tantivy");
        c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
            .unwrap();
        assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
        assert!(!dir.exists(), "no index is built");
        sync(&c).unwrap();
        assert_eq!(
            ready_only(|| top_ids(&c, "alpha", 5)).unwrap(),
            Some(vec![1])
        );
        c.execute("INSERT INTO chunks(heading,text) VALUES('b','alpha')", [])
            .unwrap();
        assert!(
            ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none(),
            "an index behind its database is not extended"
        );
        assert!(matches!(
            read_built(&dir, None).unwrap(),
            MetaState::Ready(1)
        ));
        sync(&c).unwrap();
        // Another holder of the lock (a build in another process): the search answers at once, from FTS5.
        let (held, release) = (
            std::sync::mpsc::channel::<()>(),
            std::sync::mpsc::channel::<()>(),
        );
        let lock = lock_path_of(&dir);
        let holder = std::thread::spawn(move || {
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock)
                .unwrap();
            f.lock().unwrap();
            held.0.send(()).unwrap();
            release.1.recv().unwrap();
        });
        held.1.recv().unwrap();
        let started = std::time::Instant::now();
        assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        release.0.send(()).unwrap();
        holder.join().unwrap();
        let mut ids = ready_only(|| top_ids(&c, "alpha", 5)).unwrap().unwrap();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2], "the index is used once the lock is free");
        assert!(!is_ready_only(), "the mode ends with its scope");
    }
    /// #425: the listing probe reads every state without building, extending or creating anything.
    #[test]
    fn index_state_reads_without_building() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        let dir = t.path().join("k.db.tantivy");
        c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
            .unwrap();
        // Only an index left at the `.part` name: still missing.
        fs::create_dir_all(t.path().join("k.db.part.tantivy")).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Missing));
        assert!(
            !dir.exists() && !lock_path_of(&dir).exists(),
            "nothing created"
        );
        // An interrupted build (no `footnote.json`): missing too.
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Missing));
        fs::remove_dir_all(&dir).unwrap();
        sync(&c).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        c.execute("INSERT INTO chunks(heading,text) VALUES('b','beta')", [])
            .unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
        assert!(
            matches!(read_built(&dir, None).unwrap(), MetaState::Ready(1)),
            "not extended"
        );
        // Built by another analyzer: stale.
        fs::write(
            dir.join(META),
            r#"{"built_seq":2,"analyzer":"old","schema":1}"#,
        )
        .unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
        sync(&c).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        // A holder of the lock in another thread (or process): building, answered at once.
        let (held, release) = (
            std::sync::mpsc::channel::<()>(),
            std::sync::mpsc::channel::<()>(),
        );
        let lock = lock_path_of(&dir);
        let holder = std::thread::spawn(move || {
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock)
                .unwrap();
            f.lock().unwrap();
            held.0.send(()).unwrap();
            release.1.recv().unwrap();
        });
        held.1.recv().unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Building));
        release.0.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        // This process's own build: building.
        let gate = acquire_in_proc_lock(&dir).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Building));
        drop(gate);
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        let mem = Connection::open_in_memory().unwrap();
        assert_eq!(index_state(&mem).unwrap(), None, "in-memory: no index");
    }
    /// #425: an orphan index at the `.part` name goes only under its lock, and only while `<db>.part` is gone.
    #[test]
    fn orphans_are_removed_only_under_their_lock() {
        let t = tempfile::tempdir().unwrap();
        let part = t.path().join("k.db.part");
        let dir = t.path().join("k.db.part.tantivy");
        let lock = lock_path_of(&dir);
        assert!(!remove_orphan(&part).unwrap(), "nothing there");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("seg"), b"x").unwrap();
        fs::write(&part, b"").unwrap();
        assert!(
            !remove_orphan(&part).unwrap(),
            "a live `<db>.part` keeps its index"
        );
        assert!(dir.exists());
        fs::remove_file(&part).unwrap();
        // Another process holds the lock (a crawl moving its index): kept, lock file untouched.
        let (held, release) = (
            std::sync::mpsc::channel::<()>(),
            std::sync::mpsc::channel::<()>(),
        );
        let lock_for_holder = lock.clone();
        let holder = std::thread::spawn(move || {
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_for_holder)
                .unwrap();
            f.lock().unwrap();
            held.0.send(()).unwrap();
            release.1.recv().unwrap();
        });
        held.1.recv().unwrap();
        assert!(!remove_orphan(&part).unwrap(), "a held index is kept");
        assert!(dir.exists() && lock.exists());
        release.0.send(()).unwrap();
        holder.join().unwrap();
        assert!(remove_orphan(&part).unwrap());
        assert!(!dir.exists() && !lock.exists(), "index and lock file gone");
        // A lock file left alone is cleared too.
        fs::write(&lock, b"").unwrap();
        assert!(remove_orphan(&part).unwrap());
        assert!(!lock.exists());
    }
    /// #422: a corpus built as `<db>.part` keeps its index after the rename, and an earlier version's index goes.
    #[test]
    fn a_moved_database_takes_its_index_along() {
        let t = tempfile::tempdir().unwrap();
        let (part, db_path) = (t.path().join("k.db.part"), t.path().join("k.db"));
        let old = PathBuf::from(format!("{}.tantivy", db_path.display()));
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("stale"), b"x").unwrap();
        {
            let c = Connection::open(&part).unwrap();
            c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);
                 INSERT INTO chunks(heading,text) VALUES('a','alpha');")
                .unwrap();
            sync(&c).unwrap();
        }
        swap_in(&part, &db_path).unwrap();
        assert!(!part.exists() && db_path.is_file());
        assert!(!t.path().join("k.db.part.tantivy").exists());
        assert!(!t.path().join("k.db.part.tantivy.lock").exists());
        assert!(!old.join("stale").exists(), "the earlier index is gone");
        let c = Connection::open(&db_path).unwrap();
        assert_eq!(
            ready_only(|| top_ids(&c, "alpha", 5)).unwrap(),
            Some(vec![1]),
            "the moved index is current and used"
        );
    }
    /// A database `n` chunks long holding `word`, with an identity (a crawl's `<db>.part`).
    fn identified(path: &Path, word: &str, n: usize) -> Connection {
        let c = Connection::open(path).unwrap();
        c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
        for _ in 0..n {
            c.execute("INSERT INTO chunks(heading,text) VALUES('h',?1)", [word])
                .unwrap();
        }
        assign_identity(&c).unwrap();
        c
    }
    /// #286: a re-fetch interrupted between the database rename and the index move leaves the earlier index beside the new
    /// database, whose chunk sequence it has already passed; the identity makes it stale, so no search returns its ids.
    #[test]
    fn an_index_of_another_database_is_never_used() {
        let t = tempfile::tempdir().unwrap();
        let (part, db_path) = (t.path().join("k.db.part"), t.path().join("k.db"));
        let old = identified(&db_path, "alpha", 3);
        sync(&old).unwrap();
        drop(old);
        drop(identified(&part, "beta", 2));
        fs::rename(&part, &db_path).unwrap(); // interrupted here: the move of the index never ran
        let c = Connection::open(&db_path).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
        assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
        assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![]));
        assert_eq!(top_ids(&c, "beta", 5).unwrap().unwrap().len(), 2);
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    }
    /// #286: a swap whose earlier index cannot be removed (another process holds it) still succeeds and never serves it.
    #[test]
    fn a_swap_whose_earlier_index_cannot_go_still_never_serves_it() {
        let t = tempfile::tempdir().unwrap();
        let (part, db_path) = (t.path().join("k.db.part"), t.path().join("k.db"));
        let old = identified(&db_path, "alpha", 3);
        sync(&old).unwrap();
        drop(old);
        let new = identified(&part, "beta", 2);
        sync(&new).unwrap();
        drop(new);
        let refused = |_: &Path| Err(std::io::Error::other("held open"));
        swap_in_with(&part, &db_path, refused).unwrap();
        assert!(
            db_path.is_file() && !part.exists(),
            "the new database is in place"
        );
        let c = Connection::open(&db_path).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
        assert!(ready_only(|| top_ids(&c, "alpha", 5)).unwrap().is_none());
        assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![]));
        assert_eq!(top_ids(&c, "beta", 5).unwrap().unwrap().len(), 2);
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
    }
    /// #286: when the database grows between the sequence check and the open, a `ready_only` search leaves the index as it is.
    #[test]
    fn ready_only_never_writes_to_an_index() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        let dir = t.path().join("k.db.tantivy");
        c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
            .unwrap();
        sync(&c).unwrap();
        let meta = || fs::read(dir.join(META)).unwrap();
        let before = meta();
        c.execute("INSERT INTO chunks(heading,text) VALUES('b','beta')", [])
            .unwrap();
        assert!(
            ready_only(|| open_locked(&c, dir.clone(), None))
                .unwrap()
                .is_none()
        );
        assert_eq!(meta(), before, "footnote.json untouched");
        assert!(matches!(
            read_built(&dir, None).unwrap(),
            MetaState::Ready(1)
        ));
    }
    /// #286: a `.part.tantivy` folder with no `.part` beside it goes; one whose build still runs, one too new and any other
    /// folder stay. Nothing leaves on a dry run.
    #[test]
    fn the_sweep_removes_only_orphaned_part_indexes() {
        let t = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let d = t.path().join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("data"), vec![0u8; 100]).unwrap();
            d
        };
        let orphan = folder("a.db.part.tantivy");
        let running = folder("b.db.part.tantivy");
        fs::write(t.path().join("b.db.part"), b"").unwrap();
        let built = folder("c.db.tantivy");
        let zero = std::time::Duration::ZERO;
        assert_eq!(
            sweep_orphans(t.path(), std::time::Duration::from_secs(3600), false),
            (0, 0),
            "too new"
        );
        assert_eq!(sweep_orphans(t.path(), zero, true), (1, 100));
        assert!(orphan.exists(), "a dry run removes nothing");
        assert_eq!(sweep_orphans(t.path(), zero, false), (1, 100));
        assert!(!orphan.exists() && running.exists() && built.exists());
        assert_eq!(sweep_orphans(&t.path().join("none"), zero, false), (0, 0));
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
        let _cache = exclusive_cache();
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
                .contains(&format!("\"schema\":{SCHEMA_VERSION}"))
        );
    }

    #[test]
    fn interrupted_initial_build_with_orphan_meta_json_recovers_cleanly() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("interrupted.db");
        let c = db(t.path());
        // `db()` uses `k.db`, so build directly on `c` whose dir is `k.db.tantivy`, and also check unrelated sibling preservation.
        drop(c);
        let _ = fs::remove_file(t.path().join("k.db"));
        let c = Connection::open(&db_path).unwrap();
        c.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('h','alpha interrupted beta')",
            [],
        )
        .unwrap();

        let dir = dir_of(&c).unwrap();
        let (schema, _, _, _) = schema();
        fs::create_dir_all(&dir).unwrap();
        Index::create_in_dir(&dir, schema).unwrap();
        fs::write(dir.join("partial.seg"), b"orphaned").unwrap();
        assert!(dir.join("meta.json").is_file());
        assert!(!dir.join(META).exists());

        // Leftover staging directory from an earlier killed build + an unrelated file in the parent folder.
        let mut stale_staging_name = staging_prefix(&dir);
        stale_staging_name.push("999999-0");
        let stale_staging = t.path().join(stale_staging_name);
        fs::create_dir_all(&stale_staging).unwrap();
        fs::write(stale_staging.join("meta.json"), b"partial").unwrap();
        let unrelated = t.path().join("other.db.tantivy.tmp-1-0");
        fs::create_dir_all(&unrelated).unwrap();

        assert_eq!(sync(&c).unwrap(), Some(1));
        assert_eq!(top_ids(&c, "interrupted", 5).unwrap().unwrap(), vec![1]);
        assert!(dir.join(META).is_file());
        assert!(!dir.join("partial.seg").exists());
        assert!(!stale_staging.exists());
        assert!(unrelated.is_dir(), "unrelated sibling dir must stay intact");

        // An empty `.tantivy` directory with neither `meta.json` nor `footnote.json` also recovers cleanly.
        let c2 = Connection::open(t.path().join("empty_dir.db")).unwrap();
        c2.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
        c2.execute(
            "INSERT INTO chunks(heading,text) VALUES('h','orphan empty directory')",
            [],
        )
        .unwrap();
        let dir2 = dir_of(&c2).unwrap();
        fs::create_dir_all(&dir2).unwrap();
        assert_eq!(top_ids(&c2, "orphan", 5).unwrap().unwrap(), vec![1]);
    }

    #[test]
    fn incomplete_dir_with_active_writer_lock_fails_without_clobbering_then_recovers() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('h','locked incomplete alpha')",
            [],
        )
        .unwrap();
        let dir = dir_of(&c).unwrap();
        let (schema, _, _, _) = schema();
        fs::create_dir_all(&dir).unwrap();
        let index = Index::create_in_dir(&dir, schema).unwrap();
        let writer: IndexWriter = index.writer(15_000_000).unwrap();

        let err = sync(&c).unwrap_err().to_string();
        assert!(err.contains("locked"), "{err}");
        assert!(dir.join("meta.json").is_file());

        drop(writer);
        drop(index);
        assert!(dir.join(".tantivy-writer.lock").exists());
        assert_eq!(sync(&c).unwrap(), Some(1));
        assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
    }

    #[test]
    fn write_built_is_atomic_under_concurrent_readers() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("atomic.db.tantivy");
        fs::create_dir_all(&dir).unwrap();
        write_built(&dir, 0, None).unwrap();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let dir = dir.clone();
            let stop = stop.clone();
            let barrier = barrier.clone();
            readers.push(std::thread::spawn(move || {
                barrier.wait();
                let mut prev = 0;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    match read_built(&dir, None).unwrap() {
                        MetaState::Ready(seq) => {
                            assert!(seq >= prev && seq <= 200, "unexpected seq {seq} < {prev}");
                            prev = seq;
                        }
                        other => panic!(
                            "unexpected state during atomic write: {:?}",
                            std::mem::discriminant(&other)
                        ),
                    }
                }
            }));
        }

        barrier.wait();
        for seq in 1..=200 {
            write_built(&dir, seq, None).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        for r in readers {
            r.join().unwrap();
        }
        assert!(matches!(
            read_built(&dir, None).unwrap(),
            MetaState::Ready(200)
        ));
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(!name.ends_with(".tmp"), "leftover temp file: {name}");
        }
    }

    #[test]
    fn crash_between_commit_and_metadata_write_never_duplicates_chunks() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('h1','alpha common')",
            [],
        )
        .unwrap();
        assert_eq!(sync(&c).unwrap(), Some(1));

        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('h2','beta uniquecrash')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('h3','gamma uniquecrash')",
            [],
        )
        .unwrap();
        assert_eq!(sync(&c).unwrap(), Some(3));

        // Simulate crash right after Tantivy `commit()` (payload built_seq=3) before `write_built()`.
        let dir = dir_of(&c).unwrap();
        write_built(&dir, 1, None).unwrap();
        unload();

        assert_eq!(sync(&c).unwrap(), Some(3));
        assert!(matches!(
            read_built(&dir, None).unwrap(),
            MetaState::Ready(3)
        ));
        let raw_index = Index::open_in_dir(&dir).unwrap();
        let raw_reader = raw_index.reader().unwrap();
        assert_eq!(raw_reader.searcher().num_docs(), 3);
        drop(raw_reader);
        drop(raw_index);

        // Simulate crash at seq=3 with lagging footnote.json=1, then insert chunk 4 before recovery.
        write_built(&dir, 1, None).unwrap();
        c.execute(
            "INSERT INTO chunks(heading,text) VALUES('h4','delta uniquecrash')",
            [],
        )
        .unwrap();
        unload();

        let hits = top_hits(&c, "uniquecrash", 10).unwrap().unwrap();
        let ids: std::collections::BTreeSet<i64> = hits.iter().map(|(id, _)| *id).collect();
        assert_eq!(hits.len(), 3, "duplicate hits returned: {hits:?}");
        assert_eq!(ids, BTreeSet::from([2, 3, 4]));
        assert!(matches!(
            read_built(&dir, None).unwrap(),
            MetaState::Ready(4)
        ));

        let raw_index = Index::open_in_dir(&dir).unwrap();
        let raw_reader = raw_index.reader().unwrap();
        assert_eq!(raw_reader.searcher().num_docs(), 4);
    }

    #[test]
    fn concurrent_sync_search_and_incremental_updates_succeed_without_duplicates() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("concurrent.db");
        let c = Connection::open(&db_path).unwrap();
        c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
        for i in 0..20 {
            c.execute(
                "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
                [format!("h{i}"), format!("sharedtoken item_{i}")],
            )
            .unwrap();
        }
        unload();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for tid in 0..6 {
            let db_path = db_path.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let conn = Connection::open(&db_path).unwrap();
                conn.busy_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                barrier.wait();
                if tid == 3 {
                    for i in 20..40 {
                        conn.execute(
                            "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
                            [format!("h{i}"), format!("sharedtoken item_{i}")],
                        )
                        .unwrap();
                        if i % 4 == 0 {
                            sync(&conn).unwrap();
                        }
                    }
                    sync(&conn).unwrap();
                } else if tid < 3 {
                    for _ in 0..12 {
                        sync(&conn).unwrap();
                        let ids = top_ids(&conn, "sharedtoken", 100).unwrap().unwrap();
                        assert!(ids.len() >= 20, "expected >=20 hits, got {}", ids.len());
                    }
                } else {
                    for r in 0..12 {
                        if r % 3 == 0 {
                            unload();
                        }
                        let ids = top_ids(&conn, "sharedtoken", 100).unwrap().unwrap();
                        let unique: BTreeSet<i64> = ids.iter().copied().collect();
                        assert_eq!(ids.len(), unique.len(), "duplicate hit ids: {ids:?}");
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(sync(&c).unwrap(), Some(40));
        let ids = top_ids(&c, "sharedtoken", 100).unwrap().unwrap();
        assert_eq!(ids.len(), 40);
        let unique: BTreeSet<i64> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 40);

        let dir = dir_of(&c).unwrap();
        let raw_index = Index::open_in_dir(&dir).unwrap();
        let raw_reader = raw_index.reader().unwrap();
        assert_eq!(raw_reader.searcher().num_docs(), 40);
    }

    #[test]
    fn concurrent_stale_rebuilds_converge_without_errors_or_duplicates() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("stale_concurrent.db");
        let c = Connection::open(&db_path).unwrap();
        c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,heading TEXT NOT NULL,text TEXT NOT NULL);").unwrap();
        for i in 0..10 {
            c.execute(
                "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
                [format!("h{i}"), format!("staletoken doc_{i}")],
            )
            .unwrap();
        }
        sync(&c).unwrap();
        let dir = dir_of(&c).unwrap();
        fs::write(
            dir.join(META),
            r#"{"built_seq":10,"analyzer":"footnote_subword","tantivy":"0.27"}"#,
        )
        .unwrap();
        fs::write(dir.join("stale-marker"), b"old").unwrap();
        unload();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for tid in 0..6 {
            let db_path = db_path.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let conn = Connection::open(&db_path).unwrap();
                conn.busy_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                barrier.wait();
                if tid % 2 == 0 {
                    assert_eq!(sync(&conn).unwrap(), Some(10));
                } else {
                    let ids = top_ids(&conn, "staletoken", 20).unwrap().unwrap();
                    assert_eq!(ids.len(), 10);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        assert!(!dir.join("stale-marker").exists());
        assert!(
            fs::read_to_string(dir.join(META))
                .unwrap()
                .contains(ANALYZER)
        );
        assert!(
            fs::read_to_string(dir.join(META))
                .unwrap()
                .contains(&format!("\"schema\":{SCHEMA_VERSION}"))
        );
        let raw_index = Index::open_in_dir(&dir).unwrap();
        let raw_reader = raw_index.reader().unwrap();
        assert_eq!(raw_reader.searcher().num_docs(), 10);
    }

    #[test]
    fn fast_field_id_lookup_matches_filtered_and_unfiltered_multi_segment_hits() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        for i in 1..=6 {
            c.execute(
                "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
                [format!("H{i}"), format!("fastfield shared keyword doc {i}")],
            )
            .unwrap();
            // Separate sync per chunk creates multiple Tantivy segments.
            sync(&c).unwrap();
        }
        let all = top_hits(&c, "fastfield", 10).unwrap().unwrap();
        let all_ids: BTreeSet<i64> = all.iter().map(|(id, _)| *id).collect();
        assert_eq!(all_ids, BTreeSet::from([1, 2, 3, 4, 5, 6]));

        let only: std::collections::HashSet<i64> = [2, 4, 6].into_iter().collect();
        let filtered = filtered_hits(&c, "fastfield", 10, Some(&only), None)
            .unwrap()
            .unwrap();
        let filtered_ids: BTreeSet<i64> = filtered.iter().map(|(id, _)| *id).collect();
        assert_eq!(filtered_ids, BTreeSet::from([2, 4, 6]));
    }
    #[test]
    fn writer_heap_scales_with_the_batch_between_tantivys_floor_and_the_bulk_heap() {
        assert_eq!(writer_heap(0), WRITER_HEAP_MIN);
        assert_eq!(writer_heap(1), WRITER_HEAP_MIN);
        assert!(writer_heap(2_000) > WRITER_HEAP_MIN && writer_heap(2_000) < WRITER_HEAP);
        assert_eq!(writer_heap(1_000_000), WRITER_HEAP);
        assert_eq!(writer_heap(u64::MAX), WRITER_HEAP);
        let sizes: Vec<usize> = (0..40_000).step_by(997).map(writer_heap).collect();
        assert!(sizes.windows(2).all(|w| w[0] <= w[1]), "monotonic");
        // Tantivy accepts the floor for a one-chunk writer.
        let (schema, ..) = schema();
        let index = Index::create_in_ram(schema);
        let _w: IndexWriter = index.writer(writer_heap(1)).unwrap();
    }
    #[test]
    fn id_filter_matches_set_membership_dense_sparse_and_negative() {
        let cases: Vec<Vec<i64>> = vec![
            vec![],
            vec![0],
            vec![1, 2, 3, 63, 64, 65, 127, 128],
            vec![5, 10_000_000],
            vec![-3, 4, 9],
            (1..500).step_by(3).collect(),
        ];
        for ids in cases {
            let set: std::collections::HashSet<i64> = ids.iter().copied().collect();
            let f = IdFilter::new(&set);
            for probe in (0_i64..10_000_100).step_by(7).chain(ids.iter().copied()) {
                if probe >= 0 {
                    assert_eq!(
                        f.contains(probe as u64),
                        set.contains(&probe),
                        "{ids:?} {probe}"
                    );
                }
            }
            assert!(!f.contains(u64::MAX));
        }
        let dense: std::collections::HashSet<i64> = [1, 2, 3].into();
        let sparse: std::collections::HashSet<i64> = [5, 10_000_000].into();
        assert!(matches!(IdFilter::new(&dense), IdFilter::Bits(_)));
        assert!(matches!(IdFilter::new(&sparse), IdFilter::Sorted(_)));
    }
    #[test]
    fn filtered_hits_equal_the_unfiltered_hits_restricted_to_the_set() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        for i in 1..=40 {
            c.execute(
                "INSERT INTO chunks(heading,text) VALUES(?1,?2)",
                [
                    format!("H{i}"),
                    format!("{}filler {i}", "refkey ".repeat(i % 5)),
                ],
            )
            .unwrap();
        }
        sync(&c).unwrap();
        let all = filtered_hits(&c, "refkey", 100, None, None)
            .unwrap()
            .unwrap();
        let first = all.first().unwrap().0;
        let except = [first].into_iter().collect();
        let actual = filtered_hits(&c, "refkey", 1, None, Some(&except))
            .unwrap()
            .unwrap();
        assert_eq!(actual, all[1..2]);

        assert!(all.len() > 20);
        for only in [
            (1..=40)
                .filter(|i| i % 3 == 0)
                .collect::<std::collections::HashSet<i64>>(),
            [2, 39, 1000].into_iter().collect(),
        ] {
            let want: Vec<(i64, f32)> = all
                .iter()
                .copied()
                .filter(|(id, _)| only.contains(id))
                .collect();
            let got = filtered_hits(&c, "refkey", 100, Some(&only), None)
                .unwrap()
                .unwrap();
            assert_eq!(got, want);
        }
    }
    #[test]
    fn an_index_of_the_previous_schema_is_rebuilt() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
            .unwrap();
        sync(&c).unwrap();
        let dir = t.path().join("k.db.tantivy");
        let meta = fs::read_to_string(dir.join(META)).unwrap();
        let now = format!("\"schema\":{SCHEMA_VERSION}");
        assert!(meta.contains(&now), "{meta}");
        fs::write(dir.join(META), meta.replace(&now, "\"schema\":2")).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
        sync(&c).unwrap();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        assert_eq!(top_ids(&c, "alpha", 5).unwrap().unwrap(), vec![1]);
    }

    #[test]
    fn swap_in_removes_stale_wal_and_shm_sidecars() {
        let t = tempfile::tempdir().unwrap();
        let from = t.path().join("k.db.part");
        let to = t.path().join("k.db");
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"old").unwrap();
        for p in [
            format!("{}-wal", to.display()),
            format!("{}-shm", to.display()),
            format!("{}-wal", from.display()),
            format!("{}-shm", from.display()),
        ] {
            fs::write(p, b"stale").unwrap();
        }
        swap_in(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(&to).unwrap(), b"new");
        for p in [
            format!("{}-wal", to.display()),
            format!("{}-shm", to.display()),
            format!("{}-wal", from.display()),
            format!("{}-shm", from.display()),
        ] {
            assert!(!Path::new(&p).exists(), "stale sidecar remains: {p}");
        }
    }

    #[test]
    fn external_swap_with_equal_seq_and_different_db_id_does_not_alias_cache() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("k.db");
        let part_path = t.path().join("k.db.part");
        {
            let c1 = db(t.path());
            c1.pragma_update(None, "application_id", 111_i64).unwrap();
            c1.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
                .unwrap();
            sync(&c1).unwrap();
            let hits = filtered_hits(&c1, "alpha", 5, None, None).unwrap().unwrap();
            assert_eq!(hits.len(), 1);
        }
        {
            let c2 = Connection::open(&part_path).unwrap();
            c2.pragma_update(None, "application_id", 222_i64).unwrap();
            c2.execute_batch(
                "CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT, heading TEXT, text TEXT);",
            )
            .unwrap();
            c2.execute("INSERT INTO chunks(heading,text) VALUES('b','beta')", [])
                .unwrap();
        }
        // Replace only the SQLite DB without evicting OPEN so cached Open has seq=1 and db_id=Some(111).
        fs::remove_file(&db_path).unwrap();
        fs::rename(&part_path, &db_path).unwrap();
        let c3 = Connection::open(&db_path).unwrap();
        let beta_hits = filtered_hits(&c3, "beta", 5, None, None).unwrap().unwrap();
        assert_eq!(beta_hits.len(), 1, "expected hit from swapped-in DB");
        let alpha_hits = filtered_hits(&c3, "alpha", 5, None, None).unwrap().unwrap();
        assert!(alpha_hits.is_empty(), "stale cached reader aliased new DB");
    }

    #[test]
    fn lockless_open_retries_missing_dir_and_keeps_failing_closed_on_corruption() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        c.pragma_update(None, "application_id", 333_i64).unwrap();
        c.execute("INSERT INTO chunks(heading,text) VALUES('g','gamma')", [])
            .unwrap();
        sync(&c).unwrap();
        let dir = t.path().join("k.db.tantivy");
        let seq = sequence(&c).unwrap();
        let db_id = db_identity(&c).unwrap();

        evict_cached(&dir, &None);
        fs::remove_dir_all(&dir).unwrap();
        assert!(
            open_with_state(
                &c,
                dir.clone(),
                None,
                seq,
                Some((db_id, MetaState::Ready(seq), false)),
            )
            .is_err(),
            "unlocked open with prechecked Ready state should fail when dir vanished"
        );
        let hits = filtered_hits(&c, "gamma", 5, None, None).unwrap().unwrap();
        assert_eq!(hits.len(), 1);

        // Genuine corruption still fails closed after acquiring DirLock on retry.
        evict_cached(&dir, &None);
        fs::write(dir.join("meta.json"), b"not-valid-tantivy-json").unwrap();
        let err = filtered_hits(&c, "gamma", 5, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("corrupt derived lexical index"), "{err}");
    }
}
