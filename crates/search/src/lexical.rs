//! Lexical ranking with Tantivy (BM25, sub-word identifier tokens, French elision handling, English stemmer, accent folding).
//!
//! The index is *derived data*: SQLite stays the system of record and decides what exists and what is current. The Tantivy folder
//! next to the database only answers "which chunk ids match these words best". Chunk ids come from AUTOINCREMENT, so the index is
//! append-only: new chunks are added when `sqlite_sequence` moved, and chunks that were deleted or whose source is no longer
//! `indexed` are dropped by the SQL join that follows. Any failure falls back to FTS5 (`app::search`), never to a wrong answer.
//!
//! Bench evidence (bench/DECISION.md): same precision as FTS5, 0.38 ms vs 43 ms at 100k documents, 3 ms vs 423 ms at 1M.
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tantivy::{
    Index, IndexReader, IndexWriter, Term,
    collector::TopDocs,
    doc,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::{FAST, Field, IndexRecordOption, STORED, Schema, TextFieldIndexing, TextOptions},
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
    /// The identity of the database it was opened for (#424).
    identity: Option<String>,
    cipher_salt: Option<String>,
    index: Index,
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
#[cfg(test)]
thread_local! {
    /// Run by a search right after it read the database's sequence under the lock: a test commits chunks there (#424).
    static AFTER_SEQUENCE: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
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
/// A database's identity (#424): a random token, written once when `store::open` makes the database, and recorded in its
/// index's `footnote.json`. An index recorded for another database (the earlier version's, left beside a re-fetched one)
/// is stale: its chunk ids name other passages.
pub const IDENTITY_MIGRATION: &str = "CREATE TABLE db_identity(token TEXT NOT NULL);
    INSERT INTO db_identity VALUES(lower(hex(randomblob(16))));";

/// `c`'s identity. `None` for a database made before #424 (or outside `store::open`): its index is trusted as before.
/// Read at every search, so both statements stay prepared on the connection.
fn identity(c: &Connection) -> Result<Option<String>> {
    let made: bool = c
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='db_identity')",
        )?
        .query_row([], |r| r.get(0))?;
    if !made {
        return Ok(None);
    }
    Ok(c.prepare_cached("SELECT token FROM db_identity")?
        .query_row([], |r| r.get(0))
        .optional()?)
}

/// Give `c`, a copy of a database (a backup), an identity of its own (#424): restored over the original later, it must not
/// pass for the database the index was built from since, whose chunk ids it may reuse for other passages.
pub(crate) fn renew_identity(c: &Connection) -> Result<()> {
    if identity(c)?.is_some() {
        c.execute(
            "UPDATE db_identity SET token = lower(hex(randomblob(16)))",
            [],
        )?;
    }
    Ok(())
}

/// What an index must match to answer for a database: the chunks added so far, and which database it is.
struct Stamp {
    seq: i64,
    identity: Option<String>,
}

impl Stamp {
    /// Current for no index: a lock taken to move one, never to read it.
    const NEVER: Stamp = Stamp {
        seq: i64::MAX,
        identity: None,
    };

    fn of(c: &Connection) -> Result<Stamp> {
        Ok(Stamp {
            seq: sequence(c)?,
            identity: identity(c)?,
        })
    }
}

/// Whether a search may write the index: build, extend or rebuild it, or (`ready_only`) only open one already current.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Write,
    Read,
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

/// What became of an index left at a `<db>.part` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Orphan {
    /// Nothing done: none there, its build may still run (its lock is held, or its `<db>.part` exists), or it is its
    /// database's own index and cannot be moved into place now.
    Untouched,
    /// Removed, with the bytes its files held.
    Removed(u64),
    /// The index of the database at the final name (its rename went through, the index did not move, #424): moved into
    /// place instead of being built again.
    Adopted,
}

/// Settle the index an interrupted build left beside `part_db` (a `<db>.part` that no longer exists, #421, #425), under
/// its lock: an index another process holds (a crawl building or moving it) is kept, and so is one whose `<db>.part` is
/// back once the lock is held. One built for the database now at `<db>` is moved into place when that database has no
/// current index (#424), and kept while it cannot be (that database's index lock is held, or it cannot be read); only a
/// foreign or redundant one is removed. The lock file goes only while this process holds it.
pub fn settle_orphan(part_db: &Path) -> Result<Orphan> {
    let dir = PathBuf::from(format!("{}.tantivy", part_db.display()));
    let lock_path = lock_path_of(&dir);
    footnote_core::no_links(&dir)?;
    footnote_core::no_links(&lock_path)?;
    if fs::symlink_metadata(&dir).is_err() && fs::symlink_metadata(&lock_path).is_err() {
        return Ok(Orphan::Untouched);
    }
    let Some(lock) = try_acquire_dir_lock(&dir)? else {
        return Ok(Orphan::Untouched);
    };
    if fs::symlink_metadata(part_db).is_ok() {
        return Ok(Orphan::Untouched);
    }
    evict_cached(&dir, &None);
    let remove = || -> Result<Orphan> {
        let bytes = dir_bytes(&dir);
        fs::remove_dir_all(&dir)
            .with_context(|| format!("remove the orphan lexical index {}", dir.display()))?;
        Ok(Orphan::Removed(bytes))
    };
    let settled = if fs::symlink_metadata(&dir).is_err() {
        // Only its lock file was left: it goes, nothing is freed.
        Orphan::Untouched
    } else {
        match adoption_target(part_db, &dir) {
            // Its database cannot be read now (busy, or not a database): kept, to be settled another time.
            Err(_) => Orphan::Untouched,
            Ok(None) => remove()?,
            // This database's own index: never removed unless the database has a current one of its own.
            Ok(Some((identity, dst))) => match try_acquire_dir_lock(&dst)? {
                None => Orphan::Untouched,
                Some(_dst_lock) => {
                    if matches!(read_built(&dst, Some(&identity)), Ok(MetaState::Ready(_))) {
                        remove()?
                    } else if adopt_locked(&dir, &dst, &identity).is_some() {
                        Orphan::Adopted
                    } else {
                        // The destination cannot be cleared now (another process still has it open, on Windows).
                        Orphan::Untouched
                    }
                }
            },
        }
    };
    let _ = fs::remove_file(&lock_path);
    drop(lock);
    Ok(settled)
}

/// What `settle_orphan` would do, read without a lock or a change (a dry run).
fn would_settle(part_db: &Path, dir: &Path) -> Result<Orphan> {
    if fs::symlink_metadata(part_db).is_ok()
        || footnote_core::is_link(&lock_path_of(dir))
        || is_building(dir)
    {
        return Ok(Orphan::Untouched);
    }
    Ok(match adoption_target(part_db, dir) {
        Err(_) => Orphan::Untouched,
        Ok(Some(_)) => Orphan::Adopted,
        Ok(None) => Orphan::Removed(dir_bytes(dir)),
    })
}

/// Where `dir`, the index left at `part_db`'s `.part` name, belongs: the identity of the database at the final name
/// (`<db>.part` -> `<db>`) and that database's index folder, when `dir` was built for it and it has no current index of its
/// own (#424). A folder corpus's `.<file>.<pid>.part` has no such name: its orphan only goes.
fn adoption_target(part_db: &Path, dir: &Path) -> Result<Option<(String, PathBuf)>> {
    let db = part_db.with_extension("");
    let Some(identity) = identity_at(&db)? else {
        return Ok(None);
    };
    let dst = PathBuf::from(format!("{}.tantivy", db.display()));
    footnote_core::no_links(&dst)?;
    footnote_core::no_links(&lock_path_of(&dst))?;
    let built_for_it = matches!(read_built(dir, Some(&identity)), Ok(MetaState::Ready(_)));
    let has_its_own = matches!(read_built(&dst, Some(&identity)), Ok(MetaState::Ready(_)));
    Ok((built_for_it && !has_its_own).then_some((identity, dst)))
}

/// The identity of the database file at `db`; `None` when there is none there or it has none.
fn identity_at(db: &Path) -> Result<Option<String>> {
    footnote_core::no_links(db)?;
    if !db.is_file() {
        return Ok(None);
    }
    let c = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {}", db.display()))?;
    // As long as `store::open` waits for a writer holding the database.
    c.busy_timeout(Duration::from_secs(5))?;
    identity(&c)
}

/// Move `part`, the index of the database whose identity is `identity`, to `dst` (absent, or an index that goes first),
/// both locks held by the caller. Best effort: `None`, nothing moved, when `part` is not that database's current index or
/// `dst` cannot be cleared (another process still has it open, on Windows); the caller then builds or removes as before.
fn adopt_locked(part: &Path, dst: &Path, identity: &str) -> Option<i64> {
    let Ok(MetaState::Ready(built)) = read_built(part, Some(identity)) else {
        return None;
    };
    evict_cached(part, &None);
    evict_cached(dst, &None);
    if fs::symlink_metadata(dst).is_ok() && fs::remove_dir_all(dst).is_err() {
        return None;
    }
    fs::rename(part, dst).ok()?;
    let _ = fs::remove_file(lock_path_of(part));
    Some(built)
}

/// The index a build left at `<db>.part.tantivy` when it renamed its database in and did not move the index (#424): when
/// it records this database's identity it is this database's own, moved into place rather than built again. The caller
/// holds `dir`'s lock and found nothing usable there.
fn adopt_part(dir: &Path, identity: &str) -> Result<Option<i64>> {
    let part = dir.with_extension("part.tantivy");
    footnote_core::no_links(&part)?;
    if !fs::symlink_metadata(&part).is_ok_and(|m| m.is_dir()) {
        return Ok(None);
    }
    let Some(_part_lock) = try_acquire_dir_lock(&part)? else {
        return Ok(None);
    };
    Ok(adopt_locked(&part, dir, identity))
}

/// Remove the derived index of `db`, a database being deleted, under its lock (after any build holding it) and with its
/// lock file, so that a database made at the same path later builds its own (#424).
pub fn remove_index(db: &Path) -> Result<()> {
    let dir = PathBuf::from(format!("{}.tantivy", db.display()));
    let lock_path = lock_path_of(&dir);
    footnote_core::no_links(&dir)?;
    footnote_core::no_links(&lock_path)?;
    if fs::symlink_metadata(&dir).is_err() && fs::symlink_metadata(&lock_path).is_err() {
        return Ok(());
    }
    let lock = acquire_dir_lock(&dir, &Stamp::NEVER)?;
    evict_cached(&dir, &None);
    if fs::symlink_metadata(&dir).is_ok() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("remove the lexical index {}", dir.display()))?;
    }
    let _ = fs::remove_file(&lock_path);
    drop(lock);
    Ok(())
}

/// Bytes the files under `dir` hold, links not followed: an estimate for a report, 0 for what cannot be read.
fn dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => dir_bytes(&e.path()),
                Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
                _ => 0,
            })
            .sum()
    })
}

/// What `sweep_orphans` did, or would do in a dry run.
#[derive(Debug, Default)]
pub struct Swept {
    /// Index folders removed.
    pub indexes: u64,
    /// Bytes their files held.
    pub bytes: u64,
    /// Index folders moved into place for the database they were built for.
    pub adopted: u64,
    /// Folders that could not be settled, each with why.
    pub errors: Vec<String>,
}

/// Settle the indexes interrupted builds left at a `<db>.part` name in `dir` (#422, #424): every `*.part.tantivy` folder
/// older than `min_age` goes through `settle_orphan`, so one whose lock is held or whose `<db>.part` exists stays, and one
/// built for the database now at the final name is moved into place. The age covers the moment between a build's rename
/// and `moved`, when its new index has neither. A dry run changes nothing and counts what would be done. A missing `dir`
/// has nothing to sweep.
pub fn sweep_orphans(dir: &Path, min_age: Duration, dry_run: bool) -> Result<Swept> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Swept::default()),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let mut swept = Swept::default();
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        let path = entry.path();
        let part_db = path.with_extension("");
        // `file_type` does not follow links: a link named like an orphan is left alone.
        if path.extension() != Some(OsStr::new("tantivy"))
            || part_db.extension() != Some(OsStr::new("part"))
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= min_age);
        if !old {
            continue;
        }
        let settled = if dry_run {
            would_settle(&part_db, &path)
        } else {
            settle_orphan(&part_db)
        };
        match settled {
            Ok(Orphan::Removed(bytes)) => {
                swept.indexes += 1;
                swept.bytes += bytes;
            }
            Ok(Orphan::Adopted) => swept.adopted += 1,
            Ok(Orphan::Untouched) => {}
            Err(e) => swept.errors.push(format!("{}: {e:#}", path.display())),
        }
    }
    Ok(swept)
}

/// Move the derived index of the database `from` to the database `to`, after `from` was renamed to `to` (a corpus built
/// as `<db>.part`, #422). The index `to` had (an earlier version's) goes first: it describes another database. With no
/// index at `from` (a search already adopted it, or none was built), `to`'s is left: the adopted one, or one stale for
/// the new database (another identity, #424) and never read. Best effort: an index left behind only means the next search
/// builds or adopts one.
pub fn moved(from: &Path, to: &Path) -> Result<()> {
    let (src, dst) = (
        PathBuf::from(format!("{}.tantivy", from.display())),
        PathBuf::from(format!("{}.tantivy", to.display())),
    );
    footnote_core::no_links(&src)?;
    footnote_core::no_links(&dst)?;
    let _dst_lock = acquire_dir_lock(&dst, &Stamp::NEVER)?;
    let src_lock = acquire_dir_lock(&src, &Stamp::NEVER)?;
    for dir in [&src, &dst] {
        evict_cached(dir, &None);
    }
    if src.is_dir() {
        if fs::symlink_metadata(&dst).is_ok() {
            fs::remove_dir_all(&dst)
                .with_context(|| format!("remove the previous lexical index {}", dst.display()))?;
        }
        fs::rename(&src, &dst).with_context(|| {
            format!("move lexical index {} to {}", src.display(), dst.display())
        })?;
    }
    drop(src_lock);
    let _ = fs::remove_file(lock_path_of(&src));
    Ok(())
}

/// Take `dir`'s lock, waiting for its holder. In a read-only state folder (no lock file can be made there, so nobody builds
/// there either) the caller goes on without it only when the index is current for `stamp`.
fn acquire_dir_lock(dir: &Path, stamp: &Stamp) -> Result<DirLock> {
    let in_proc = acquire_in_proc_lock(dir)?;
    let lock_path = lock_path_of(dir);
    footnote_core::no_links(&lock_path)?;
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
            ) && matches!(
                read_built(dir, stamp.identity.as_deref()),
                Ok(MetaState::Ready(b)) if stamp.seq <= b
            ) =>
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
    /// Built by another analyzer (before sub-word tokens, #678), whose terms no longer match the query's, or for another
    /// database (#424), whose chunk ids name other passages: it is rebuilt.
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

/// The state of the index in `dir` for the database whose identity is `identity`.
fn read_built(dir: &Path, identity: Option<&str>) -> Result<MetaState> {
    read_built_with(dir, identity, footnote_core::no_links)
}

/// `read_built` with the caller's check that `footnote.json` is no link.
fn read_built_with(
    dir: &Path,
    identity: Option<&str>,
    no_link: impl Fn(&Path) -> Result<()>,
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
    // An index from before #424 records no identity: it stays trusted beside a database that has none either.
    if v["analyzer"] != ANALYZER
        || v["schema"].as_u64() != Some(SCHEMA_VERSION)
        || v["db_identity"].as_str() != identity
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
fn write_built(dir: &Path, seq: i64, identity: Option<&str>) -> Result<()> {
    let payload = serde_json::json!({
        "built_seq": seq,
        "analyzer": ANALYZER,
        "schema": SCHEMA_VERSION,
        "db_identity": identity,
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
        let mut s =
            c.prepare("SELECT id,heading,text FROM chunks WHERE id>?1 AND id<=?2 ORDER BY id")?;
        let mut rows = s.query([after, up_to])?;
        while let Some(r) = rows.next()? {
            let (cid, heading, text): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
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
    let mut writer: IndexWriter = index
        .writer(WRITER_HEAP)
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
    stamp: &Stamp,
) -> Result<()> {
    cleanup_stale_staging(dir);
    let staging = next_staging_dir(dir)?;
    let mut guard = StagingGuard(Some(staging.clone()));
    crate::state::ensure_private_dir(&staging)?;
    {
        let index = Index::create_in_dir(&staging, schema).context("create lexical index")?;
        index.tokenizers().register(ANALYZER, analyzer());
        index_chunks_and_commit(c, &index, id, body, url, 0, stamp.seq)?;
    }
    write_built(&staging, stamp.seq, stamp.identity.as_deref())?;
    fs::rename(&staging, dir)
        .with_context(|| format!("publish derived lexical index at {}", dir.display()))?;
    guard.disarm();
    #[cfg(not(windows))]
    if let Ok(d) = fs::File::open(parent_dir(dir)) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Open the derived index for the database as `stamp`, read under the lock, describes it. `Access::Write` creates it or
/// appends the chunks it has not seen yet; `Access::Read` (`ready_only`) opens only an index already current for `stamp`
/// and writes nothing (#424). Caller holds `DirLock` when `cipher_salt.is_none()`.
fn open_locked(
    c: &Connection,
    dir: PathBuf,
    cipher_salt: Option<String>,
    stamp: &Stamp,
    access: Access,
) -> Result<Option<Open>> {
    OPENED.with(|n| n.set(n.get() + 1));
    let seq = stamp.seq;
    let (schema, id, body, url) = schema();
    if cipher_salt.is_some() {
        let index = Index::create_in_ram(schema);
        index.tokenizers().register(ANALYZER, analyzer());
        index_chunks_and_commit(c, &index, id, body, url, 0, seq)?;
        let reader = index.reader()?;
        return Ok(Some(Open {
            dir,
            built_seq: seq,
            identity: stamp.identity.clone(),
            cipher_salt,
            index,
            reader,
            body,
            url,
        }));
    }

    let identity = stamp.identity.as_deref();
    let state = read_built(&dir, identity)?;
    if access == Access::Read && !matches!(state, MetaState::Ready(built) if built >= seq) {
        return Ok(None);
    }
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
    // A rename that went through without its index (`moved` failed or never ran): that index is this database's own.
    let built = match (built, identity) {
        (None, Some(identity)) => adopt_part(&dir, identity)?,
        (built, _) => built,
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
                evict_cached(&dir, &cipher_salt);
                index_chunks_and_commit(c, &index, id, body, url, committed_seq, seq)?;
                write_built(&dir, seq, identity)?;
                (index, seq)
            } else {
                if committed_seq > meta_seq && access == Access::Write {
                    write_built(&dir, committed_seq, identity)?;
                }
                (index, committed_seq)
            }
        }
        None => {
            build_fresh_in_staging(c, &dir, schema, id, body, url, stamp)?;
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
    let reader = index.reader()?;
    Ok(Some(Open {
        dir,
        built_seq: seq.max(built_seq),
        identity: stamp.identity.clone(),
        cipher_salt,
        index,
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
    /// Built, but behind the database (or by another analyzer, or for another database): the next search extends or
    /// rebuilds it.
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
    let stamp = Stamp::of(c)?;
    Ok(Some(
        match read_built_with(&dir, stamp.identity.as_deref(), leaf) {
            Ok(MetaState::Ready(built)) if built >= stamp.seq => IndexState::Built,
            Ok(MetaState::Ready(_) | MetaState::Stale) => IndexState::Stale,
            // A corrupt index is rebuilt by the next build, like an absent one.
            Ok(MetaState::Absent | MetaState::Incomplete) | Err(_) => IndexState::Missing,
        },
    ))
}

/// Build or extend the derived index now, so the first query does not pay for it (at one million chunks that is about 35 s).
/// `Ok(None)`: this database has no derived index (in-memory).
pub fn sync(c: &Connection) -> Result<Option<i64>> {
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    let stamp = Stamp::of(c)?;
    if cipher_salt.is_some() {
        return Ok(open_locked(c, dir, cipher_salt, &stamp, Access::Write)?.map(|o| o.built_seq));
    }
    footnote_core::no_links(&dir)?;
    let _lock = acquire_dir_lock(&dir, &stamp)?;
    // Read again under the lock: chunks committed while another build held it are built too.
    let stamp = Stamp {
        seq: sequence(c)?,
        ..stamp
    };
    Ok(open_locked(c, dir, cipher_salt, &stamp, Access::Write)?.map(|o| o.built_seq))
}
/// Chunk ids and BM25 scores matching any of the query's words, best first. `Ok(None)`: no derived index here, use FTS5.
pub fn top_hits(c: &Connection, query: &str, n: usize) -> Result<Option<Vec<(i64, f32)>>> {
    filtered_hits(c, query, n, None)
}

fn take_current_cached(
    cell: &Mutex<Vec<std::sync::Arc<Open>>>,
    dir: &Path,
    cipher_salt: &Option<String>,
    stamp: &Stamp,
) -> Result<Option<std::sync::Arc<Open>>> {
    let stale = {
        let mut cache = cell
            .lock()
            .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
        let Some(i) = cache
            .iter()
            .position(|o| o.dir == dir && &o.cipher_salt == cipher_salt)
        else {
            return Ok(None);
        };
        let o = cache.remove(i);
        // Current when nothing was added since it was opened, for this very database (a re-fetched one at the same path
        // may have as many chunks, #424), and its folder is still there. Chunks only ever come in through `open_locked`,
        // which moves `built_seq`, so a reader of a current index needs no `reload()`.
        let current = o.built_seq == stamp.seq
            && o.identity == stamp.identity
            && (o.cipher_salt.is_some()
                || (dir.join("meta.json").exists() && dir.join(META).exists()));
        if current {
            cache.push(o.clone());
            return Ok(Some(o));
        }
        Some(o)
    };
    drop(stale);
    Ok(None)
}

pub(crate) fn filtered_hits(
    c: &Connection,
    query: &str,
    n: usize,
    only: Option<&std::collections::HashSet<i64>>,
) -> Result<Option<Vec<(i64, f32)>>> {
    let stamp = Stamp::of(c)?;
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    let cell = OPEN.get_or_init(|| Mutex::new(Vec::new()));
    let o = match take_current_cached(cell, &dir, &cipher_salt, &stamp)? {
        Some(o) => o,
        None => {
            if cipher_salt.is_none() {
                footnote_core::no_links(&dir)?;
            }
            let access = if is_ready_only() {
                Access::Read
            } else {
                Access::Write
            };
            let _lock = match access {
                // Never build, extend or wait (#421): only an index that is current and free is opened.
                Access::Read if cipher_salt.is_some() => return Ok(None),
                Access::Read => {
                    let Some(lock) = try_acquire_dir_lock(&dir)? else {
                        return Ok(None);
                    };
                    Some(lock)
                }
                Access::Write if cipher_salt.is_none() => Some(acquire_dir_lock(&dir, &stamp)?),
                Access::Write => None,
            };
            // Read once under the lock: `open_locked` builds up to it, or in `ready_only` opens only an index current
            // for it, whatever a writer commits meanwhile (#424).
            let stamp = Stamp {
                seq: sequence(c)?,
                ..stamp
            };
            #[cfg(test)]
            AFTER_SEQUENCE.with(|h| {
                if let Some(f) = h.borrow().as_ref() {
                    f();
                }
            });
            match take_current_cached(cell, &dir, &cipher_salt, &stamp)? {
                Some(o) => o,
                None => {
                    let Some(o) = open_locked(c, dir.clone(), cipher_salt.clone(), &stamp, access)?
                        .map(std::sync::Arc::new)
                    else {
                        return Ok(None);
                    };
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
    };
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
    let mut id_cols = vec![None; searcher.segment_readers().len()];
    let mut ids = Vec::with_capacity(hits.len());
    for (score, addr) in hits {
        // Read `id` straight from the `FAST` columnar field instead of decompressing the stored document (#205).
        let col = match &id_cols[addr.segment_ord as usize] {
            Some(col) => col,
            None => {
                let col = searcher
                    .segment_reader(addr.segment_ord)
                    .fast_fields()
                    .u64("id")?;
                id_cols[addr.segment_ord as usize].insert(col)
            }
        };
        if let Some(v) = col.values_for_doc(addr.doc_id).next() {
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
    /// #424: a `ready_only` search opens the index as it found it under the lock: chunks a writer commits meanwhile wait
    /// for the next build, the search never extends the index.
    #[test]
    fn ready_only_never_extends_past_what_it_checked() {
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        let dir = t.path().join("k.db.tantivy");
        c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
            .unwrap();
        sync(&c).unwrap();
        let path = t.path().join("k.db");
        AFTER_SEQUENCE.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                Connection::open(&path)
                    .unwrap()
                    .execute("INSERT INTO chunks(heading,text) VALUES('b','alpha')", [])
                    .unwrap();
            }));
        });
        let hits = ready_only(|| top_ids(&c, "alpha", 5)).unwrap();
        AFTER_SEQUENCE.with(|h| h.borrow_mut().take());
        assert_eq!(hits, Some(vec![1]), "the index as it was checked");
        assert!(
            matches!(read_built(&dir, None).unwrap(), MetaState::Ready(1)),
            "not extended"
        );
        let raw = Index::open_in_dir(&dir).unwrap();
        assert_eq!(raw.reader().unwrap().searcher().num_docs(), 1);
    }
    /// #424: an index never answers for a database it was not built from. A re-fetch renamed its new database over the
    /// earlier one and stopped before the index moved: the earlier index (current up to the same sequence, and still open
    /// in this process) is stale for the new database and rebuilt, so no chunk id of the earlier version comes back.
    #[test]
    fn an_index_never_answers_for_another_database() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (path, part) = (t.path().join("v.db"), t.path().join("v.db.part"));
        let dir = t.path().join("v.db.tantivy");
        let fill = |p: &Path, word: &str| {
            let c = crate::store::open(p, true).unwrap();
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
                [],
            )
            .unwrap();
            for i in 1..=3 {
                c.execute(
                    "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H',?1,?2)",
                    rusqlite::params![i, format!("{word} passage {i}")],
                )
                .unwrap();
            }
            c
        };
        let earlier = fill(&path, "zebra");
        assert_eq!(top_ids(&earlier, "zebra", 5).unwrap().unwrap().len(), 3);
        drop(earlier);
        let new = fill(&part, "beta");
        sync(&new).unwrap();
        drop(new);
        fs::rename(&part, &path).unwrap();

        let c = crate::store::open(&path, false).unwrap();
        assert_eq!(
            index_state(&c).unwrap(),
            Some(IndexState::Stale),
            "the earlier index is not this database's"
        );
        assert_eq!(
            ready_only(|| top_ids(&c, "zebra", 5)).unwrap(),
            None,
            "never read, not even when current and cached"
        );
        assert_eq!(
            top_ids(&c, "zebra", 5).unwrap(),
            Some(vec![]),
            "no chunk id of the earlier version"
        );
        let mut ids = top_ids(&c, "beta", 5).unwrap().unwrap();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        let token: String = c
            .query_row("SELECT token FROM db_identity", [], |r| r.get(0))
            .unwrap();
        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join(META)).unwrap()).unwrap();
        assert_eq!(meta["db_identity"], token.as_str(), "{meta}");

        // An index from before identities (no `db_identity`) beside a database that has one: stale, rebuilt safely.
        fs::write(
            dir.join(META),
            format!(r#"{{"built_seq":3,"analyzer":"{ANALYZER}","schema":{SCHEMA_VERSION}}}"#),
        )
        .unwrap();
        unload();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Stale));
        assert_eq!(sync(&c).unwrap(), Some(3));
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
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
        assert_eq!(
            settle_orphan(&part).unwrap(),
            Orphan::Untouched,
            "nothing there"
        );
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("seg"), b"x").unwrap();
        fs::write(&part, b"").unwrap();
        assert_eq!(
            settle_orphan(&part).unwrap(),
            Orphan::Untouched,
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
        assert_eq!(
            settle_orphan(&part).unwrap(),
            Orphan::Untouched,
            "a held index is kept"
        );
        assert!(dir.exists() && lock.exists());
        release.0.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(
            settle_orphan(&part).unwrap(),
            Orphan::Removed(1),
            "the bytes freed"
        );
        assert!(!dir.exists() && !lock.exists(), "index and lock file gone");
        // A lock file left alone is cleared too, and nothing counts as removed.
        fs::write(&lock, b"").unwrap();
        assert_eq!(settle_orphan(&part).unwrap(), Orphan::Untouched);
        assert!(!lock.exists());
    }
    /// #424: a sweep removes the indexes left at a `.part` name once older than its age, through `settle_orphan`: one whose
    /// `<db>.part` is there (a build running) or whose lock is held stays, and so do recent ones and other entries. A dry
    /// run only counts.
    #[test]
    fn orphans_are_swept_once_old_unless_their_build_runs() {
        let t = tempfile::tempdir().unwrap();
        let folder = |name: &str, bytes: usize| {
            let p = t.path().join(name);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("seg"), vec![0u8; bytes]).unwrap();
            p
        };
        let crawl = folder("a.db.part.tantivy", 300);
        let index = folder(".b.db.42.part.tantivy", 200);
        let running = folder("c.db.part.tantivy", 10);
        fs::write(t.path().join("c.db.part"), b"").unwrap();
        let held = folder("d.db.part.tantivy", 10);
        let own = folder("a.db.tantivy", 10);
        fs::write(t.path().join("e.db.part.tantivy"), b"a file").unwrap();
        let swept = |min_age: Duration, dry_run: bool| {
            let s = sweep_orphans(t.path(), min_age, dry_run).unwrap();
            assert!(s.errors.is_empty(), "{s:?}");
            (s.indexes, s.bytes)
        };
        assert_eq!(
            swept(Duration::from_secs(3600), false),
            (0, 0),
            "all recent"
        );
        let (locked, release) = (
            std::sync::mpsc::channel::<()>(),
            std::sync::mpsc::channel::<()>(),
        );
        let lock = lock_path_of(&held);
        let holder = std::thread::spawn(move || {
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock)
                .unwrap();
            f.lock().unwrap();
            locked.0.send(()).unwrap();
            release.1.recv().unwrap();
        });
        locked.1.recv().unwrap();
        assert_eq!(swept(Duration::ZERO, true), (2, 500), "a dry run");
        assert!(crawl.exists() && index.exists());
        assert_eq!(swept(Duration::ZERO, false), (2, 500));
        assert!(!crawl.exists() && !index.exists());
        assert!(running.exists() && held.exists() && own.exists());
        assert!(t.path().join("e.db.part.tantivy").is_file());
        release.0.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(swept(Duration::ZERO, false), (1, 10), "its lock is free");
        assert!(!held.exists() && running.exists());
        let none = sweep_orphans(&t.path().join("none"), Duration::ZERO, false).unwrap();
        assert_eq!((none.indexes, none.bytes), (0, 0), "a missing folder");
    }
    /// #424: a link named like an orphan is no orphan: the sweep leaves the link and what it points at alone.
    #[cfg(unix)]
    #[test]
    fn a_link_named_like_an_orphan_is_left_alone() {
        let t = tempfile::tempdir().unwrap();
        let elsewhere = t.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("seg"), b"x").unwrap();
        let link = t.path().join("l.db.part.tantivy");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        for dry_run in [true, false] {
            let s = sweep_orphans(t.path(), Duration::ZERO, dry_run).unwrap();
            assert_eq!((s.indexes, s.adopted), (0, 0), "{s:?}");
            assert!(s.errors.is_empty(), "{s:?}");
        }
        assert!(fs::symlink_metadata(&link).is_ok() && elsewhere.join("seg").is_file());
    }
    /// The index of a store database at `part`, its three chunks saying `word`, built there.
    fn built_at(part: &Path, word: &str) {
        let c = crate::store::open(part, true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        for i in 1..=3 {
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H',?1,?2)",
                rusqlite::params![i, format!("{word} passage {i}")],
            )
            .unwrap();
        }
        sync(&c).unwrap();
    }
    /// #424: a rename that went through without its index (`moved` failed or never ran) leaves the new database's own
    /// index at the `.part` name, its identity recorded. A search moves it into place instead of building another (a
    /// `ready_only` one moves nothing), and so does `settle_orphan`, which removes it only when the database has its own
    /// current index, or when it was built for another database.
    #[test]
    fn a_database_adopts_its_own_index_left_at_the_part_name() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let at = |name: &str| t.path().join(name);
        built_at(&at("v.db.part"), "beta");
        fs::write(at("v.db.part.tantivy").join("built-at-the-part-name"), b"").unwrap();
        fs::rename(at("v.db.part"), at("v.db")).unwrap();
        let c = crate::store::open(&at("v.db"), false).unwrap();
        assert_eq!(ready_only(|| top_ids(&c, "beta", 5)).unwrap(), None);
        assert!(at("v.db.part.tantivy").exists(), "ready_only moves nothing");
        let mut ids = top_ids(&c, "beta", 5).unwrap().unwrap();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);
        assert!(
            at("v.db.tantivy").join("built-at-the-part-name").exists(),
            "moved into place, not built again"
        );
        assert!(!at("v.db.part.tantivy").exists() && !at("v.db.part.tantivy.lock").exists());
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        // The crawl's own `moved`, running after a search adopted the index, keeps it.
        moved(&at("v.db.part"), &at("v.db")).unwrap();
        assert!(at("v.db.tantivy").join("built-at-the-part-name").exists());
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));

        // `settle_orphan` (docs reindex, the sweep): adopted while the database has no current index...
        built_at(&at("w.db.part"), "gamma");
        fs::rename(at("w.db.part"), at("w.db")).unwrap();
        assert_eq!(settle_orphan(&at("w.db.part")).unwrap(), Orphan::Adopted);
        assert!(at("w.db.tantivy").join(META).is_file() && !at("w.db.part.tantivy").exists());
        // ...removed once it has one (a copy of its own index left at the `.part` name)...
        fs::create_dir_all(at("w.db.part.tantivy")).unwrap();
        for entry in fs::read_dir(at("w.db.tantivy")).unwrap().flatten() {
            fs::copy(
                entry.path(),
                at("w.db.part.tantivy").join(entry.file_name()),
            )
            .unwrap();
        }
        assert!(matches!(
            settle_orphan(&at("w.db.part")).unwrap(),
            Orphan::Removed(n) if n > 0
        ));
        // ...and removed when it was built for another database.
        drop(crate::store::open(&at("x.db"), true).unwrap());
        built_at(&at("x.db.part"), "delta");
        fs::remove_file(at("x.db.part")).unwrap();
        assert!(matches!(
            settle_orphan(&at("x.db.part")).unwrap(),
            Orphan::Removed(_)
        ));
        assert!(!at("x.db.tantivy").exists());

        // Its own index is never removed while it cannot be moved: the database's index lock is held elsewhere...
        built_at(&at("u.db.part"), "epsilon");
        fs::rename(at("u.db.part"), at("u.db")).unwrap();
        let (held, release) = (
            std::sync::mpsc::channel::<()>(),
            std::sync::mpsc::channel::<()>(),
        );
        let dst_lock = at("u.db.tantivy.lock");
        let holder = std::thread::spawn(move || {
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dst_lock)
                .unwrap();
            f.lock().unwrap();
            held.0.send(()).unwrap();
            release.1.recv().unwrap();
        });
        held.1.recv().unwrap();
        assert_eq!(settle_orphan(&at("u.db.part")).unwrap(), Orphan::Untouched);
        assert!(
            at("u.db.part.tantivy").join(META).is_file(),
            "kept while the lock is held"
        );
        release.0.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(settle_orphan(&at("u.db.part")).unwrap(), Orphan::Adopted);
        // ...or the database at the final name cannot be read now.
        fs::create_dir_all(at("y.db.part.tantivy")).unwrap();
        fs::write(at("y.db.part.tantivy").join("seg"), b"x").unwrap();
        fs::write(at("y.db"), b"not a database, or busy").unwrap();
        assert_eq!(settle_orphan(&at("y.db.part")).unwrap(), Orphan::Untouched);
        assert!(at("y.db.part.tantivy").join("seg").is_file());
    }
    /// #424: what protects the corpora already on disk: an index written before identities (no `db_identity` in its
    /// `footnote.json`) beside a database made before them (no `db_identity` table) stays current and is reused as it is.
    #[test]
    fn an_index_from_before_identities_stays_trusted_beside_a_database_from_before() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = db(t.path());
        let dir = t.path().join("k.db.tantivy");
        c.execute("INSERT INTO chunks(heading,text) VALUES('a','alpha')", [])
            .unwrap();
        sync(&c).unwrap();
        let before_424 = format!(
            r#"{{"built_seq":1,"analyzer":"{ANALYZER}","schema":{SCHEMA_VERSION},"tantivy":"0.27"}}"#
        );
        fs::write(dir.join(META), &before_424).unwrap();
        fs::write(dir.join("kept"), b"").unwrap();
        unload();
        assert_eq!(index_state(&c).unwrap(), Some(IndexState::Built));
        assert_eq!(
            ready_only(|| top_ids(&c, "alpha", 5)).unwrap(),
            Some(vec![1])
        );
        assert_eq!(top_ids(&c, "alpha", 5).unwrap(), Some(vec![1]));
        assert!(dir.join("kept").exists(), "not rebuilt");
        assert_eq!(fs::read_to_string(dir.join(META)).unwrap(), before_424);
    }
    /// #424: a backup is another database for the index. Restored over the original later (an older copy, with a lower
    /// sequence), it is not taken for the database the index was built from since.
    #[test]
    fn a_backup_copy_gets_an_identity_of_its_own() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("m.db");
        let c = crate::store::open(&path, true).unwrap();
        let token = identity(&c).unwrap().unwrap();
        let copy = t.path().join("copy.db");
        crate::store::backup(&c, &copy).unwrap();
        let copied = identity(&Connection::open(&copy).unwrap())
            .unwrap()
            .unwrap();
        assert_ne!(copied, token);
        assert_eq!(copied.len(), 32);
        assert_eq!(
            identity(&c).unwrap().unwrap(),
            token,
            "the original keeps its own"
        );
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H',1,'alpha')",
            [],
        )
        .unwrap();
        sync(&c).unwrap();
        drop(c);
        unload();
        fs::copy(&copy, &path).unwrap();
        let restored = crate::store::open(&path, false).unwrap();
        assert_eq!(index_state(&restored).unwrap(), Some(IndexState::Stale));
        // A database from before identities is copied as it is.
        let legacy = db(t.path());
        crate::store::backup(&legacy, &t.path().join("legacy.db")).unwrap();
        let legacy_copy = Connection::open(t.path().join("legacy.db")).unwrap();
        assert_eq!(identity(&legacy_copy).unwrap(), None);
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
        fs::rename(&part, &db_path).unwrap();
        moved(&part, &db_path).unwrap();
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
                .contains("\"schema\":2")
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
        let filtered = filtered_hits(&c, "fastfield", 10, Some(&only))
            .unwrap()
            .unwrap();
        let filtered_ids: BTreeSet<i64> = filtered.iter().map(|(id, _)| *id).collect();
        assert_eq!(filtered_ids, BTreeSet::from([2, 4, 6]));
    }
}
