//! Hybrid search: lexical shortlist, dense re-scoring with one or two local models, convex-combination fusion.
//!
//! Design (`BENCHMARKS.md`): a Tantivy BM25 shortlist (top 1000 chunks) is re-scored by the dense model(s) from int8 vectors
//! stored in SQLite, so a query never scans the corpus and memory does not grow with it. Two models are blended 50/50 (z-scores over the
//! shortlist), then fused with the BM25 scores: `0.55 * dense + 0.45 * lexical`, each z-scored over its own top-100. Query encoding goes
//! through a resident helper process (one per model), so the model is loaded once and a query costs milliseconds.
use self::cache::{MATRICES, RABITQ_INDICES, VERIFIED};
use self::pool::{ENCODER_LOADS, ENCODERS, QUERY_VECTOR_GATES, QUERY_VECTORS};
use self::quant::quantize;
use self::rebuild::NEEDS_REBUILD_CLEAN;
use crate::manifest::ModelManifest;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;
mod cache;
mod fuse;
mod journal;
mod lang;
mod pool;
pub(crate) mod quant;
mod rabitq;
mod rebuild;
mod search;
pub(crate) use self::fuse::zscore_stats;
pub(crate) use self::journal::ensure_embedding_journal;
pub(crate) use self::pool::trim_allocator_heap;
pub use self::pool::{
    embed, loaded_sessions, prewarm_passage_encoders, register_heap_trim_hook, unload_idle_bulk,
};
pub use self::rebuild::{
    RetireReport, needs_rebuild, rebuild, rebuild_in_state, rebuild_retiring, rebuild_stopping,
    rebuild_while, rebuild_while_in_state, rebuild_with, retire_unlisted_models,
};
pub use self::search::{
    ResolvedModel, embedded_among, embedded_with, resolve, search, search_resolved,
    search_resolved_with_cap, search_with_cap, similar_chunks,
};

macro_rules! embedding_generation_sql {
    () => {
        "CREATE TABLE IF NOT EXISTS embedding_generation(model TEXT PRIMARY KEY,gen INTEGER NOT NULL DEFAULT 0); CREATE TRIGGER IF NOT EXISTS embedding_generation_i AFTER INSERT ON embeddings BEGIN INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1) ON CONFLICT(model) DO UPDATE SET gen=gen+1; END; CREATE TRIGGER IF NOT EXISTS embedding_generation_u AFTER UPDATE OF signature,vector ON embeddings BEGIN INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1) ON CONFLICT(model) DO UPDATE SET gen=gen+1; END; CREATE TRIGGER IF NOT EXISTS embedding_generation_d AFTER DELETE ON embeddings BEGIN INSERT INTO embedding_generation(model,gen) VALUES(OLD.model,1) ON CONFLICT(model) DO UPDATE SET gen=gen+1; END;"
    };
}
pub(super) use embedding_generation_sql;

pub const MIGRATION: &str = concat!(
    "CREATE TABLE embedding_models(identity TEXT PRIMARY KEY,manifest TEXT NOT NULL,helper_sha256 TEXT NOT NULL,dimension INTEGER NOT NULL); CREATE TABLE embeddings(model TEXT NOT NULL REFERENCES embedding_models(identity),kind TEXT NOT NULL,id INTEGER NOT NULL,signature TEXT NOT NULL,vector TEXT NOT NULL,PRIMARY KEY(model,kind,id)); ",
    embedding_generation_sql!()
);

/// The shipped models' width; every model's own width comes from its manifest and is stored in `embedding_models.dimension`.
#[cfg(test)]
const DIM: usize = 384;
const SHORTLIST: usize = 1000;
const POOL: usize = 100;
const SCAN_LIMIT: usize = 50_000;
/// Row count at or above which `Dense::scan` and RaBitQ build/search fan out across worker threads.
/// Tuned below `SCAN_LIMIT` (50,000) so large `Dense::scan` calls and RaBitQ `from_db`/`top_m`
/// parallelize while small/default corpora pay zero thread-spawn overhead.
const PARALLEL_SCAN_THRESHOLD: usize = 16_384;
const PARALLEL_SCAN_MAX_THREADS: usize = 16;

/// Active extra helper OS threads currently borrowed by parallel dense/RaBitQ scans process-wide.
static ACTIVE_SCAN_HELPERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static SCAN_THREAD_BUDGET_OVERRIDE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Process-wide cap on extra helper threads spawned across concurrent dense and RaBitQ scans.
/// Callers always run one chunk inline, so slots are borrowed only for additional worker threads.
/// Override with `FOOTNOTE_SCAN_MAX_THREADS` (clamped to `1..=PARALLEL_SCAN_MAX_THREADS`).
fn scan_thread_budget() -> usize {
    #[cfg(test)]
    {
        let over = SCAN_THREAD_BUDGET_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
        if over > 0 {
            return over.min(PARALLEL_SCAN_MAX_THREADS);
        }
    }
    let avail = std::thread::available_parallelism().map_or(1, |p| p.get());
    std::env::var("FOOTNOTE_SCAN_MAX_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or_else(
            || avail.min(PARALLEL_SCAN_MAX_THREADS),
            |n: usize| n.clamp(1, PARALLEL_SCAN_MAX_THREADS),
        )
}

/// Non-blocking RAII lease for process-wide scan helper threads.
/// Returns fewer slots (down to 0) when the budget is saturated so callers run inline instead of blocking.
pub(super) struct HelperSlots {
    count: usize,
}

impl HelperSlots {
    pub(super) fn acquire(wanted: usize) -> Self {
        Self::acquire_with_cap(wanted, scan_thread_budget())
    }

    pub(super) fn acquire_with_cap(wanted: usize, cap: usize) -> Self {
        if wanted == 0 || cap == 0 {
            return Self { count: 0 };
        }
        let mut cur = ACTIVE_SCAN_HELPERS.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            let take = wanted.min(cap.saturating_sub(cur));
            if take == 0 {
                return Self { count: 0 };
            }
            match ACTIVE_SCAN_HELPERS.compare_exchange_weak(
                cur,
                cur + take,
                std::sync::atomic::Ordering::Acquire,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => return Self { count: take },
                Err(actual) => cur = actual,
            }
        }
    }

    pub(super) fn count(&self) -> usize {
        self.count
    }
}

impl Drop for HelperSlots {
    fn drop(&mut self) {
        if self.count > 0 {
            ACTIVE_SCAN_HELPERS.fetch_sub(self.count, std::sync::atomic::Ordering::Release);
        }
    }
}
/// Entries up to which every stored vector is scored. `FOOTNOTE_SCAN_LIMIT` lowers it (tests, very small machines).
fn scan_limit() -> usize {
    std::env::var("FOOTNOTE_SCAN_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(SCAN_LIMIT, |n: usize| n.min(SCAN_LIMIT))
}
const ALPHA: f64 = 0.55;
const BATCH: usize = 64;
const MAX_MODELS: usize = 3;

#[cfg(test)]
thread_local! {
    /// Model identities this thread read from disk, so a test can show a request reads each model once (#217).
    static IDENTITY_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
pub fn identity(model: &Path) -> Result<(String, String)> {
    #[cfg(test)]
    IDENTITY_READS.with(|n| n.set(n.get() + 1));
    // Walked on every call: an ancestor turned into a link keeps every stamp, and the model is loaded from this path.
    footnote_core::no_links(model)?;
    let found = footnote_core::stamped::get_or_load(model, |watch| {
        watch.path(model);
        let path = model.join("manifest.json");
        watch.path(&path);
        let manifest = String::from_utf8(footnote_core::bounded_read(&path)?)?;
        let runtime = ModelManifest::parse(&manifest)?.runtime;
        for name in crate::encoder::files(&runtime) {
            let file = model.join(name);
            watch.path(&file);
            footnote_core::no_links(&file)?;
        }
        Ok((footnote_core::hash(manifest.as_bytes()), manifest))
    })?;
    Ok((*found).clone())
}
/// Identity of the embedding recipe (code, not model), stored with each model's vectors: when it changes, stored vectors are rebuilt.
/// It is still the SHA-256 of the last Python helper (`tools/embed.py`, since removed): the Rust encoder gives the same vectors
/// (cosine 1.0) and the same rankings, so databases built with the helper stay valid. Never change it to match a file.
const RECIPE: &str = "d69ec768e02c6700472d7d8fed979fa67f576b276f939eee792a9d392ecfcccb";
fn helper_hash() -> Result<String> {
    Ok(RECIPE.to_string())
}

/// The recipe hash stored with `identity`'s vectors (`embedding_models.helper_sha256`), or `None` when this database has no row
/// for the model. The caller decides what an absent row means: a rebuild is due (`needs_rebuild`), the model is reset
/// (`plan_model`), or the search is refused (`check_recipes`).
fn stored_helper(c: &Connection, identity: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT helper_sha256 FROM embedding_models WHERE identity=?1",
        [identity],
        |r| r.get(0),
    )
    .optional()?)
}

/// Drop every loaded encoder, resident vector matrix, open lexical index and remembered query vector (a resident daemon left
/// unused): returns how many encoders were loaded. One in use is freed when its request ends; the next request loads it again.
/// The matrices of a `find` across many corpora and their Tantivy readers stayed in RAM for the life of the daemon before #670.
pub fn unload() -> usize {
    MATRICES.clear();
    RABITQ_INDICES.clear();
    VERIFIED.clear();
    NEEDS_REBUILD_CLEAN.clear();
    if let Some(mut cache) = QUERY_VECTORS.get().and_then(|c| c.lock().ok()) {
        cache.clear();
    }
    if let Some(mut gates) = QUERY_VECTOR_GATES.get().and_then(|g| g.lock().ok()) {
        gates.clear();
    }
    if let Some(mut gates) = ENCODER_LOADS.get().and_then(|g| g.lock().ok()) {
        gates.clear();
    }
    crate::store::clear_freshness_memo();
    crate::lexical::unload();
    crate::rerank::unload();
    let unloaded = ENCODERS
        .get()
        .and_then(|pool| pool.lock().ok())
        .map_or(0, |mut pool| std::mem::take(&mut *pool).len());
    trim_allocator_heap();
    unloaded
}

// ------------------------------------------------------------------ entries
fn chunk_text(heading: &str, text: &str) -> String {
    format!("{heading}\n{text}")
}
#[cfg(test)]
thread_local! {
    /// Chunk signatures this thread computed (hashes of chunk text), so a test can show a search computes none.
    static SIGNED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
fn signatures() -> u64 {
    SIGNED.with(std::cell::Cell::get)
}
/// A chunk's vector depends only on the model (the `model` column) and the text embedded, so the signature is the text's hash:
/// a chunk whose text is unchanged keeps its vector across file edits, re-indexes and documentation versions.
fn chunk_signature(text: &str) -> String {
    #[cfg(test)]
    SIGNED.with(|n| n.set(n.get() + 1));
    footnote_core::hash(text.as_bytes())
}
/// The signature used before 17 Nov 2026 (file hash and revision included), recognised once so an upgrade re-embeds nothing.
fn old_chunk_signature(sha: &str, revision: i64, text: &str) -> String {
    #[cfg(test)]
    SIGNED.with(|n| n.set(n.get() + 1));
    footnote_core::hash(format!("{sha}:{revision}:{text}").as_bytes())
}
/// Whether `stored` is the signature of a chunk's `text` in either form, so a database not yet rebuilt since the signature change
/// keeps its vectors in use. The old form is hashed only when the current one does not match.
fn chunk_signature_matches(stored: &str, text: &str, sha: &str, revision: i64) -> bool {
    stored == chunk_signature(text) || stored == old_chunk_signature(sha, revision, text)
}
/// The signature stored with a record's vector: its payload hash and revision.
fn record_signature(payload_sha256: &str, revision: i64) -> String {
    format!("{payload_sha256}:{revision}")
}
/// Whether `stored` is [`record_signature`] of the same payload hash and revision, compared piece by piece without building it.
fn record_signature_matches(stored: &str, payload_sha256: &str, revision: i64) -> bool {
    struct Rest<'a>(&'a str);
    impl std::fmt::Write for Rest<'_> {
        fn write_str(&mut self, part: &str) -> std::fmt::Result {
            self.0 = self.0.strip_prefix(part).ok_or(std::fmt::Error)?;
            Ok(())
        }
    }
    let mut rest = Rest(stored);
    std::fmt::write(&mut rest, format_args!("{payload_sha256}:{revision}")).is_ok()
        && rest.0.is_empty()
}
fn record_text(payload: &str) -> Result<String> {
    let p: Value = serde_json::from_str(payload)?;
    Ok([
        "technology",
        "symptom",
        "root_cause",
        "remediation",
        "applicability",
        "exclusions",
    ]
    .iter()
    .map(|k| p[k].as_str().unwrap_or(""))
    .collect::<Vec<_>>()
    .join("\n"))
}

// Reusing counts across statements is safe only while they see the same SQLite snapshot.
fn read_snapshot(c: &Connection) -> Result<Option<rusqlite::Transaction<'_>>> {
    Ok(c.is_autocommit()
        .then(|| rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Deferred))
        .transpose()?)
}

/// Quantize a unit vector to `[scale: f32 LE][dim x i8]`, matching `embeddings.vector` storage.
pub fn quantize_vector(v: &[f64]) -> Vec<u8> {
    quantize(v)
}

/// Content signature stored in `embeddings.signature` for a chunk with `(heading, text)`.
pub fn chunk_vector_signature(heading: &str, text: &str) -> String {
    chunk_signature(&chunk_text(heading, text))
}

/// Embedding recipe identifier stored alongside vectors (`embedding_models.helper_sha256` and global cache).
#[must_use]
pub fn embedding_recipe() -> &'static str {
    RECIPE
}

#[cfg(test)]
mod resident_tests {
    use super::*;
    use crate::semantic::cache::{MATRICES, VERIFIED};
    use crate::semantic::pool::QUERY_VECTORS;
    use crate::semantic::rebuild::EMBEDDING_STATE_SCHEMA;
    use rusqlite::params;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// A corpus of `n` chunks (one source each, all holding "alpha") with vectors, and a model folder that is never loaded: the
    /// query vector of "alpha" is already in the cache, so a search that reaches an encoder fails.
    pub(super) fn corpus(dir: &Path, n: usize) -> (Connection, PathBuf) {
        let c = crate::store::open(&dir.join("k.db"), true).unwrap();
        let model = dir.join("model");
        std::fs::create_dir(&model).unwrap();
        std::fs::write(model.join("manifest.json"), br#"{"runtime":"onnx"}"#).unwrap();
        let (id, manifest) = identity(&model).unwrap();
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,?3,?4)",
            params![id, manifest, helper_hash().unwrap(), DIM as i64],
        )
        .unwrap();
        for i in 0..n {
            let (heading, text) = (format!("H{i}"), format!("alpha number {i}"));
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('',?1,'h',1,'indexed','md')",
                [format!("p{i}.md")],
            )
            .unwrap();
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,?2,'1',?3)",
                params![i as i64 + 1, heading, text],
            )
            .unwrap();
            // Chunk i leans toward the query more the lower i is.
            let mut v = vec![0.0; DIM];
            v[0] = 1.0 - i as f64 * 0.05;
            v[1 + i % 7] = 0.3;
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            v.iter_mut().for_each(|x| *x /= norm);
            c.execute(
                "INSERT INTO embeddings VALUES(?1,'chunk',?2,?3,?4)",
                params![
                    id,
                    i as i64 + 1,
                    chunk_signature(&chunk_text(&heading, &text)),
                    quantize(&v)
                ],
            )
            .unwrap();
        }
        let mut q = vec![0.0; DIM];
        q[0] = 1.0;
        QUERY_VECTORS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .push(((id, "alpha".to_string()), Arc::from(q)));
        (c, model)
    }

    pub(super) fn ids(v: &Value) -> Vec<i64> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_i64().unwrap())
            .collect()
    }

    pub(super) fn go(c: &Connection, model: &Path) -> Result<Value> {
        search(
            c,
            "alpha",
            20,
            &crate::records::Filters::default(),
            &[model.to_path_buf()],
        )
    }

    /// A file database with the two tables the caches read, so `matrix` and the clean-state checks work on it.
    pub(super) fn cache_db(dir: &Path) -> Connection {
        let c = Connection::open(dir.join("c.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE embeddings(model TEXT, kind TEXT, id INTEGER, signature TEXT, vector BLOB);",
        )
        .unwrap();
        c
    }

    /// The `embedding_state` table without its triggers (they watch tables these tests do not create).
    pub(super) fn state_table_only() -> &'static str {
        EMBEDDING_STATE_SCHEMA
            .split("CREATE TRIGGER")
            .next()
            .unwrap()
    }

    #[test]
    fn unload_drops_the_matrices_the_checks_the_query_vectors_and_the_open_indexes() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 5);
        go(&c, &model).unwrap();
        let held = || (MATRICES.len(), VERIFIED.len());
        let (matrices, checks) = held();
        assert!(matrices >= 1 && checks >= 1, "{matrices} {checks}");
        unload();
        assert_eq!(held(), (0, 0));
        assert!(QUERY_VECTORS.get().unwrap().lock().unwrap().is_empty());
        assert_eq!(crate::lexical::unload(), 0, "no index left open");
        // The cached query vector went too: this search would have to load the (absent) model.
        assert!(go(&c, &model).is_err());
    }

    #[test]
    fn unload_when_already_empty_returns_zero_and_trims_safely() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let _ = unload();
        assert_eq!(unload(), 0);
        assert_eq!(unload(), 0);
    }

    #[test]
    fn record_signature_matches_only_the_exact_signature() {
        for (sha, rev) in [
            ("abc", 1),
            ("abc", -7),
            ("", 0),
            ("a:1", 12),
            ("é", i64::MIN),
        ] {
            let sig = record_signature(sha, rev);
            assert!(record_signature_matches(&sig, sha, rev));
            assert!(!record_signature_matches(&format!("{sig}0"), sha, rev));
            assert!(!record_signature_matches(&format!("x{sig}"), sha, rev));
            assert!(!record_signature_matches(&sig, sha, rev.wrapping_add(1)));
            assert!(!record_signature_matches(&sig[..sig.len() - 1], sha, rev));
        }
        // Forms an integer parser would accept but `record_signature` never writes.
        assert!(!record_signature_matches("abc:+1", "abc", 1));
        assert!(!record_signature_matches("abc:01", "abc", 1));
        assert!(!record_signature_matches("", "", 0));
    }

    /// #488: no row is `None`, a row is its hash, and a database without the table is an error, never `None`.
    #[test]
    fn stored_helper_is_none_without_a_row_and_an_error_without_the_table() {
        let c = Connection::open_in_memory().unwrap();
        assert!(stored_helper(&c, "m").is_err(), "no embedding_models table");
        c.execute_batch(MIGRATION).unwrap();
        assert_eq!(stored_helper(&c, "m").unwrap(), None);
        c.execute("INSERT INTO embedding_models VALUES('m','{}','h',384)", [])
            .unwrap();
        assert_eq!(stored_helper(&c, "m").unwrap().as_deref(), Some("h"));
        assert_eq!(stored_helper(&c, "other").unwrap(), None, "per identity");
    }
}

#[cfg(test)]
mod embed_cache_tests {
    use super::*;
    use crate::semantic::pool::Encoded;
    use rusqlite::params;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;

    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) fn make_synthetic_model(dir: &Path, name: &str, dim: usize) -> PathBuf {
        let m = dir.join(name);
        std::fs::create_dir_all(&m).unwrap();
        let onnx_bytes = format!("synthetic-onnx-{name}-{dim}");
        let tok_bytes = format!("synthetic-tok-{name}-{dim}");
        std::fs::write(m.join("model.onnx"), &onnx_bytes).unwrap();
        std::fs::write(m.join("tokenizer.json"), &tok_bytes).unwrap();
        let manifest = json!({
            "runtime": "onnx",
            "dimension": dim,
            "pooling": "mean",
            "query_prefix": "",
            "passage_prefix": "",
            "max_length": 512,
            "files": {
                "model.onnx": {"sha256": footnote_core::hash(onnx_bytes.as_bytes())},
                "tokenizer.json": {"sha256": footnote_core::hash(tok_bytes.as_bytes())},
            }
        });
        std::fs::write(m.join("manifest.json"), manifest.to_string()).unwrap();
        m
    }

    pub(super) fn deterministic_vec(model_sha: &str, text: &str, dim: usize) -> Vec<f32> {
        let digest = footnote_core::hash(format!("{model_sha}\0{text}").as_bytes());
        let seed_bytes = digest.as_bytes();
        let mut state = 0xcbf2_9ce4_8422_2325u64;
        for &b in seed_bytes {
            state ^= b as u64;
            state = state.wrapping_mul(0x0100_0000_01b3);
        }
        let mut v = Vec::with_capacity(dim);
        for _ in 0..dim {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
            v.push(bits * 2.0 - 1.0);
        }
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
        v.into_iter().map(|x| (x / norm) as f32).collect()
    }

    pub(super) fn make_fake_encoder(
        calls: Arc<AtomicUsize>,
    ) -> impl FnMut(&Path, &[String], &str) -> Result<Encoded> {
        move |model: &Path, texts: &[String], _kind: &str| {
            calls.fetch_add(texts.len(), Ordering::SeqCst);
            let (model_sha256, manifest) = identity(model)?;
            let dim = ModelManifest::parse(&manifest)?
                .dimension_in_range()
                .unwrap();
            let mut vectors = crate::encoder::Vectors::with_capacity(dim, texts.len());
            for t in texts {
                vectors.push(&deterministic_vec(&model_sha256, t, dim))?;
            }
            Ok(Encoded {
                vectors,
                model_sha256,
                truncated_at_limit: 0,
                dimension: dim,
            })
        }
    }

    pub(super) fn seed_doc_chunks(db: &Path, chunks: &[(&str, &str)]) -> Connection {
        let mut c = crate::store::open(db, true).unwrap();
        let tx = c.transaction().unwrap();
        for (i, (heading, text)) in chunks.iter().enumerate() {
            let sid = i as i64 + 1;
            let path = format!("docs/p{i}.md");
            let sha = footnote_core::hash(text.as_bytes());
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'docs',?2,?3,1,'indexed','utf8-v3')",
                params![sid, path, sha],
            )
            .unwrap();
            crate::store::add_chunk(&tx, sid, heading, None, 1, text, heading).unwrap();
        }
        tx.commit().unwrap();
        c
    }
}
