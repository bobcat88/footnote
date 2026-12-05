//! Hybrid search: lexical shortlist, dense re-scoring with one or two local models, convex-combination fusion.
//!
//! Design (`BENCHMARKS.md`): a Tantivy BM25 shortlist (top 1000 chunks) is re-scored by the dense model(s) from int8 vectors
//! stored in SQLite, so a query never scans the corpus and memory does not grow with it. Two models are blended 50/50 (z-scores over the
//! shortlist), then fused with the BM25 scores: `0.55 * dense + 0.45 * lexical`, each z-scored over its own top-100. Query encoding goes
//! through a resident helper process (one per model), so the model is loaded once and a query costs milliseconds.
use crate::manifest::ModelManifest;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

pub const MIGRATION: &str = "CREATE TABLE embedding_models(identity TEXT PRIMARY KEY,manifest TEXT NOT NULL,helper_sha256 TEXT NOT NULL,dimension INTEGER NOT NULL); CREATE TABLE embeddings(model TEXT NOT NULL REFERENCES embedding_models(identity),kind TEXT NOT NULL,id INTEGER NOT NULL,signature TEXT NOT NULL,vector TEXT NOT NULL,PRIMARY KEY(model,kind,id)); CREATE TABLE IF NOT EXISTS embedding_generation(model TEXT PRIMARY KEY,gen INTEGER NOT NULL DEFAULT 0); CREATE TRIGGER IF NOT EXISTS embedding_generation_i AFTER INSERT ON embeddings BEGIN INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1) ON CONFLICT(model) DO UPDATE SET gen=gen+1; END; CREATE TRIGGER IF NOT EXISTS embedding_generation_u AFTER UPDATE OF signature,vector ON embeddings BEGIN INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1) ON CONFLICT(model) DO UPDATE SET gen=gen+1; END; CREATE TRIGGER IF NOT EXISTS embedding_generation_d AFTER DELETE ON embeddings BEGIN INSERT INTO embedding_generation(model,gen) VALUES(OLD.model,1) ON CONFLICT(model) DO UPDATE SET gen=gen+1; END;";

enum ManifestView {
    Typed(ModelManifest),
    Legacy(Value),
}

impl ManifestView {
    fn parse(json: &str) -> Result<Self> {
        Ok(match serde_json::from_str::<ModelManifest>(json) {
            Ok(manifest) => Self::Typed(manifest),
            Err(_) => Self::Legacy(serde_json::from_str(json)?),
        })
    }

    fn runtime(&self) -> &str {
        match self {
            Self::Typed(manifest) => &manifest.runtime,
            Self::Legacy(value) => value["runtime"].as_str().unwrap_or("onnx"),
        }
    }

    fn dimension(&self) -> Option<u64> {
        match self {
            Self::Typed(manifest) => u64::try_from(manifest.dimension).ok(),
            Self::Legacy(value) => value["dimension"].as_u64(),
        }
    }

    fn file_hash(&self, name: &str) -> Option<&str> {
        match self {
            Self::Typed(manifest) => manifest.files.get(name).map(|file| file.sha256.as_str()),
            Self::Legacy(value) => value["files"][name]["sha256"].as_str(),
        }
    }
}

#[cfg(test)]
mod manifest_view_tests {
    use super::ManifestView;

    #[test]
    fn typed_and_legacy_manifest_metadata_keep_existing_bounds() {
        let typed = ManifestView::parse(
            r#"{"files":{"model.onnx":{"sha256":"abc"}},"pooling":"legacy","query_prefix":"","passage_prefix":"","max_length":2048,"dimension":768}"#,
        )
        .unwrap();
        assert_eq!(typed.runtime(), "onnx");
        assert_eq!(typed.dimension(), Some(768));
        assert_eq!(typed.file_hash("model.onnx"), Some("abc"));

        let legacy = ManifestView::parse(
            r#"{"runtime":"llama.cpp","files":{"model.gguf":{"sha256":"def"}},"dimension":768}"#,
        )
        .unwrap();
        assert_eq!(legacy.runtime(), "llama.cpp");
        assert_eq!(legacy.dimension(), Some(768));
        assert_eq!(legacy.file_hash("model.gguf"), Some("def"));
        assert!(ManifestView::parse("{").is_err());
    }
}
/// The shipped models' width; every model's own width comes from its manifest and is stored in `embedding_models.dimension`.
#[cfg(test)]
const DIM: usize = 384;
const SHORTLIST: usize = 1000;
const POOL: usize = 100;
const SCAN_LIMIT: usize = 50_000;
/// Row count at or above which `Dense::scan` fans out dot products across worker threads (#743).
/// Kept strictly above `SCAN_LIMIT` (50,000) so small/default corpora pay zero thread-spawn overhead,
/// while larger scans (100k–250k+ rows) clear the `>= 1.5x` speedup gate on both 384d and 768d.
const PARALLEL_SCAN_THRESHOLD: usize = 65_536;
const PARALLEL_SCAN_MAX_THREADS: usize = 16;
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

struct Encoded {
    vectors: crate::encoder::Vectors,
    model_sha256: String,
    truncated_at_limit: usize,
    dimension: usize,
}
fn check_identity(expected: &str, encoded: &Encoded) -> Result<()> {
    if encoded.model_sha256 != expected {
        bail!("embedding model changed during request; retry with immutable model artifacts");
    }
    Ok(())
}
#[cfg(test)]
thread_local! {
    /// Model identities this thread read from disk, so a test can show a request reads each model once (#217).
    static IDENTITY_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
pub fn identity(model: &Path) -> Result<(String, String)> {
    #[cfg(test)]
    IDENTITY_READS.with(|n| n.set(n.get() + 1));
    footnote_core::no_links(model)?;
    let manifest = String::from_utf8(footnote_core::bounded_read(&model.join("manifest.json"))?)?;
    let runtime = ManifestView::parse(&manifest)?.runtime().to_string();
    for name in crate::encoder::files(&runtime) {
        footnote_core::no_links(&model.join(name))?;
    }
    Ok((footnote_core::hash(manifest.as_bytes()), manifest))
}
/// Identity of the embedding recipe (code, not model), stored with each model's vectors: when it changes, stored vectors are rebuilt.
/// It is still the SHA-256 of the last Python helper (`tools/embed.py`): the Rust encoder gives the same vectors (cosine 1.0) and the
/// same rankings, so databases built with the helper stay valid.
const RECIPE: &str = "d69ec768e02c6700472d7d8fed979fa67f576b276f939eee792a9d392ecfcccb";
fn helper_hash() -> Result<String> {
    Ok(RECIPE.to_string())
}

// ------------------------------------------------------------------ resident encoders
/// One loaded encoder per model directory, for the life of the process (the MCP server, the daemon): loading costs about a second,
/// a query a few milliseconds.
/// Each encoder has its own lock (#152): the pool's lock is held only to find or load one, so requests using different models
/// (the default pair is two) run at the same time instead of queueing behind one lock for every inference. One ONNX session runs
/// one call at a time (`run` takes `&mut self`); more sessions per model would cost its weights in RAM again.
type Shared = std::sync::Arc<Mutex<crate::encoder::Encoder>>;
static ENCODERS: OnceLock<Mutex<HashMap<PathBuf, (String, Shared)>>> = OnceLock::new();

/// Drop every loaded encoder, resident vector matrix, open lexical index and remembered query vector (a resident daemon left
/// unused): returns how many encoders were loaded. One in use is freed when its request ends; the next request loads it again.
/// The matrices of a `find` across many corpora and their Tantivy readers stayed in RAM for the life of the daemon before #670.
pub fn unload() -> usize {
    if let Some(mut cache) = MATRICES.get().and_then(|c| c.lock().ok()) {
        cache.clear();
    }
    if let Some(mut cache) = VERIFIED.get().and_then(|c| c.lock().ok()) {
        cache.clear();
    }
    if let Some(mut cache) = NEEDS_REBUILD_CLEAN.get().and_then(|c| c.lock().ok()) {
        cache.clear();
    }
    if let Some(mut cache) = QUERY_VECTORS.get().and_then(|c| c.lock().ok()) {
        cache.clear();
    }
    if let Some(mut gates) = QUERY_VECTOR_GATES.get().and_then(|g| g.lock().ok()) {
        gates.clear();
    }
    crate::lexical::unload();
    let unloaded = ENCODERS
        .get()
        .and_then(|pool| pool.lock().ok())
        .map_or(0, |mut pool| std::mem::take(&mut *pool).len());
    trim_allocator_heap();
    unloaded
}

/// Return freed heap arenas to the OS on glibc Linux after dropping ONNX sessions and matrices (#397).
fn trim_allocator_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc call taking a scalar pad size and no pointers.
        let _ = unsafe { malloc_trim(0) };
    }
}

/// Which ONNX sessions `(query, bulk)` are currently allocated for `model` in the resident pool, or `None` if `model` is not loaded.
pub fn loaded_sessions(model: &Path) -> Option<(bool, bool)> {
    let pool = ENCODERS.get()?;
    let guard = pool.lock().ok()?;
    let (_, enc) = guard.get(model)?;
    let e = enc.lock().ok()?;
    Some(e.loaded_sessions())
}

/// Per-model load gates: one thread loads a given model, others wanting the same one wait on its gate (single flight), while other models
/// and cache hits only need the pool lock for a lookup.
type LoadGates = Mutex<HashMap<PathBuf, std::sync::Arc<Mutex<()>>>>;
static ENCODER_LOADS: OnceLock<LoadGates> = OnceLock::new();

/// The cached value for `key` when its manifest hash is `expected`, else `load()` it and cache it. The pool lock is held only for
/// the lookup and the insert, never across `load` (#219: about a second of disk and session setup that used to stall every model).
/// Two threads wanting the same uncached model serialize on its gate: the second finds the first's value on its re-check and
/// never loads. A failed load caches nothing, so the next caller retries.
fn get_or_load<V: Clone>(
    pool: &Mutex<HashMap<PathBuf, (String, V)>>,
    gates: &LoadGates,
    key: &Path,
    expected: &str,
    load: impl FnOnce() -> Result<V>,
) -> Result<V> {
    let lookup = || -> Result<Option<V>> {
        let guard = pool
            .lock()
            .map_err(|_| anyhow::anyhow!("encoder pool poisoned"))?;
        Ok(match guard.get(key) {
            Some((sha, v)) if sha == expected => Some(v.clone()),
            _ => None,
        })
    };
    if let Some(v) = lookup()? {
        return Ok(v);
    }
    let gate = gates
        .lock()
        .map_err(|_| anyhow::anyhow!("encoder load gates poisoned"))?
        .entry(key.to_path_buf())
        .or_default()
        .clone();
    // A poisoned gate guards no data: a loader that panicked cached nothing, so go on and load.
    let _loading = gate.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = lookup()? {
        return Ok(v);
    }
    // Not loaded yet, or the manifest changed on disk since it was loaded: load the model now.
    let v = load()?;
    pool.lock()
        .map_err(|_| anyhow::anyhow!("encoder pool poisoned"))?
        .insert(key.to_path_buf(), (expected.to_string(), v.clone()));
    Ok(v)
}

fn encode_batch(model: &Path, expected: &str, texts: &[String], kind: &str) -> Result<Encoded> {
    let one: Shared = get_or_load(
        ENCODERS.get_or_init(Default::default),
        ENCODER_LOADS.get_or_init(Default::default),
        model,
        expected,
        || {
            let e = crate::metrics::timed!("encoder.load", crate::encoder::Encoder::load(model))?;
            Ok(std::sync::Arc::new(Mutex::new(e)))
        },
    )?;
    let mut encoder = one
        .lock()
        .map_err(|_| anyhow::anyhow!("encoder poisoned"))?;
    let e = crate::metrics::timed!(
        if kind == "query" {
            "encoder.query"
        } else {
            "encoder.passages"
        },
        encoder.encode(texts, kind)
    )?;
    Ok(Encoded {
        vectors: e.vectors,
        model_sha256: encoder.model_sha256.clone(),
        truncated_at_limit: e.truncated_at_limit,
        dimension: encoder.dimension(),
    })
}
fn encode_with_identity(
    model: &Path,
    expected: &str,
    texts: &[String],
    kind: &str,
) -> Result<Encoded> {
    if texts.is_empty() {
        bail!("embedding batch must not be empty");
    }
    let mut merged: Option<Encoded> = None;
    for part in texts.chunks(BATCH) {
        let e = encode_batch(model, expected, part, kind)?;
        check_identity(expected, &e)?;
        if e.vectors.len() != part.len()
            || e.vectors.dim() != e.dimension
            || e.vectors.rows().any(|v| {
                v.iter().any(|x| !x.is_finite())
                    || (v.iter().map(|x| x * x).sum::<f64>() - 1.0).abs() > 0.01
            })
        {
            bail!("embedding model/dimension/norm mismatch");
        }
        match merged.as_mut() {
            None => merged = Some(e),
            Some(m) => {
                m.truncated_at_limit += e.truncated_at_limit;
                m.vectors.append(&e.vectors)?;
            }
        }
    }
    merged.context("embedding batch produced no vectors")
}
fn encode(model: &Path, texts: &[String], kind: &str) -> Result<Encoded> {
    if texts.is_empty() {
        bail!("embedding batch must not be empty");
    }
    let (expected, _) = crate::metrics::timed!("model.identity", identity(model))?;
    encode_with_identity(model, &expected, texts, kind)
}

/// The `embed` command: the full-precision vectors the index would store, before int8 quantization.
pub fn embed(model: &Path, texts: &[String], kind: &str) -> Result<Value> {
    let t = std::time::Instant::now();
    let e = encode(model, texts, kind)?;
    Ok(
        json!({"vectors": e.vectors.rows().collect::<Vec<_>>(), "model_sha256": e.model_sha256, "truncated_at_limit": e.truncated_at_limit,
              "seconds": t.elapsed().as_secs_f64()}),
    )
}

// ------------------------------------------------------------------ int8 vectors
/// `[scale: f32 LE][384 x i8]`: a quarter of the memory of f32, the same ranking (bench E10).
fn quantize(v: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + v.len());
    quantize_into(v, &mut out);
    out
}
/// [`quantize`], appended to `out`: a batch of vectors shares one buffer.
fn quantize_into(v: &[f64], out: &mut Vec<u8>) {
    let max = v.iter().fold(0f64, |m, x| m.max(x.abs()));
    let scale = if max > 0.0 { max / 127.0 } else { 1.0 };
    out.extend_from_slice(&(scale as f32).to_le_bytes());
    out.extend(
        v.iter()
            .map(|x| (x / scale).round().clamp(-127.0, 127.0) as i8 as u8),
    );
}
/// Reinterpret the quantized `i8` components (`blob[4..]`) without copying (#207).
#[inline]
fn blob_i8(blob: &[u8]) -> &[i8] {
    let bytes = &blob[4..];
    // SAFETY: `i8` and `u8` have size 1 and alignment 1; `bytes` is valid for `bytes.len()` reads.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<i8>(), bytes.len()) }
}

/// The scale of a stored vector, or `Err` when it is not a plausible unit vector (wrong length, non-finite or zero scale, norm far
/// from 1): derived data that was damaged is refused, never ranked.
fn check_blob(blob: &[u8]) -> Result<f32> {
    if blob.len() < 5 {
        bail!("corrupt derived vector; rebuild embeddings");
    }
    let scale = f32::from_le_bytes(blob[..4].try_into()?);
    if !scale.is_finite() || scale <= 0.0 {
        bail!("corrupt derived vector; rebuild embeddings");
    }
    let v = blob_i8(blob);
    let sum_sq: i64 = if v.len() <= 65_536 {
        dot_i8(v, v) as i64
    } else {
        v.iter().map(|&x| (x as i64) * (x as i64)).sum()
    };
    let s = scale as f64;
    let norm_sq = (sum_sq as f64) * s * s;
    if !(0.95 * 0.95..=1.05 * 1.05).contains(&norm_sq) {
        bail!("corrupt derived vector; rebuild embeddings");
    }
    Ok(scale)
}
/// Quantize a query vector once to `i8` plus its scale (`max_abs / 127.0`), matching stored row quantization (#672).
fn quantize_query(q: &[f64]) -> (Vec<i8>, f32) {
    let max = q.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    if max == 0.0 {
        return (vec![0i8; q.len()], 0.0);
    }
    let inv = 127.0 / max;
    let qi = q
        .iter()
        .map(|x| (x * inv).round().clamp(-127.0, 127.0) as i8)
        .collect();
    (qi, (max / 127.0) as f32)
}

/// Integer dot product over two equal-length `i8` vectors, accumulated in `i32` (#424, #672, #743).
/// Uses the kernel picked once by `dot_kernel`.
#[inline]
fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    dot_kernel()(a, b)
}

/// The best dot kernel this CPU can run, detected once per process (#216): AVX-VNNI, then AVX2 on `x86_64`, baseline NEON
/// on `aarch64`, scalar elsewhere. Scans resolve it once and call the pointer for every row.
type DotFn = fn(&[i8], &[i8]) -> i32;

fn dot_kernel() -> DotFn {
    static KERNEL: std::sync::OnceLock<DotFn> = std::sync::OnceLock::new();
    *KERNEL.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avxvnni") {
                return dot_i8_vnni_checked;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                return dot_i8_avx2_checked;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            return dot_i8_neon_checked;
        }
        #[cfg(not(target_arch = "aarch64"))]
        dot_i8_scalar
    })
}

/// Safe entry to `dot_i8_avx2`; only handed out by `dot_kernel` (or tests) after AVX2 was detected.
#[cfg(target_arch = "x86_64")]
fn dot_i8_avx2_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(std::arch::is_x86_feature_detected!("avx2"));
    // SAFETY: the assert above guarantees AVX2 is supported.
    unsafe { dot_i8_avx2(a, b) }
}

/// Safe entry to `dot_i8_vnni`; only handed out by `dot_kernel` (or tests) after AVX-VNNI was detected.
#[cfg(target_arch = "x86_64")]
fn dot_i8_vnni_checked(a: &[i8], b: &[i8]) -> i32 {
    assert!(std::arch::is_x86_feature_detected!("avxvnni"));
    // SAFETY: the assert above guarantees AVX-VNNI (and AVX2) is supported.
    unsafe { dot_i8_vnni(a, b) }
}

/// Safe entry to `dot_i8_neon`.
#[cfg(target_arch = "aarch64")]
fn dot_i8_neon_checked(a: &[i8], b: &[i8]) -> i32 {
    // SAFETY: Baseline AArch64 always includes NEON.
    unsafe { dot_i8_neon(a, b) }
}

/// Scalar `i8 x i8 -> i32` dot product baseline (#672).
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline]
fn dot_i8_scalar(a: &[i8], b: &[i8]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| (x as i32) * (y as i32))
        .sum()
}

/// AVX2 `i8 x i8 -> i32` dot product (#424).
///
/// Widens 16 `i8` lanes to `i16` (`_mm256_cvtepi8_epi16`) and accumulates pairwise
/// products into `i32` (`_mm256_madd_epi16`), avoiding `i16` overflow when
/// `(-128) * (-128) * 2 = 32,768`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_i8_avx2(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_loadu_si128, _mm_shuffle_epi32,
        _mm_unpackhi_epi64, _mm256_add_epi32, _mm256_castsi256_si128, _mm256_cvtepi8_epi16,
        _mm256_extracti128_si256, _mm256_madd_epi16, _mm256_setzero_si256,
    };

    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut acc0 = _mm256_setzero_si256();
    let mut acc1 = _mm256_setzero_si256();
    let mut i = 0usize;

    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let va0 = unsafe { _mm_loadu_si128(a_ptr.add(i) as *const __m128i) };
        let vb0 = unsafe { _mm_loadu_si128(b_ptr.add(i) as *const __m128i) };
        let va1 = unsafe { _mm_loadu_si128(a_ptr.add(i + 16) as *const __m128i) };
        let vb1 = unsafe { _mm_loadu_si128(b_ptr.add(i + 16) as *const __m128i) };

        let p0 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va0), _mm256_cvtepi8_epi16(vb0));
        let p1 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va1), _mm256_cvtepi8_epi16(vb1));
        acc0 = _mm256_add_epi32(acc0, p0);
        acc1 = _mm256_add_epi32(acc1, p1);
        i += 32;
    }

    let mut acc = _mm256_add_epi32(acc0, acc1);
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= a.len().min(b.len())` ensures 16 bytes are in-bounds.
        let va = unsafe { _mm_loadu_si128(a_ptr.add(i) as *const __m128i) };
        let vb = unsafe { _mm_loadu_si128(b_ptr.add(i) as *const __m128i) };
        let p = _mm256_madd_epi16(_mm256_cvtepi8_epi16(va), _mm256_cvtepi8_epi16(vb));
        acc = _mm256_add_epi32(acc, p);
        i += 16;
    }

    let hi = _mm256_extracti128_si256::<1>(acc);
    let lo = _mm256_castsi256_si128(acc);
    let sum128 = _mm_add_epi32(lo, hi);
    let hi64 = _mm_unpackhi_epi64(sum128, sum128);
    let sum64 = _mm_add_epi32(sum128, hi64);
    let hi32 = _mm_shuffle_epi32::<0x01>(sum64);
    let sum32 = _mm_add_epi32(sum64, hi32);
    let mut total = _mm_cvtsi128_si32(sum32);

    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        total += unsafe { (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32) };
        i += 1;
    }
    total
}

/// AVX-VNNI `i8 x i8 -> i32` dot product (#216).
///
/// `vpdpbusd` multiplies unsigned by signed bytes, so `a` is biased with `^ 0x80` (`a + 128` as `u8`):
/// `sum((a + 128) * b) = sum(a * b) + 128 * sum(b)`. Per-vector `sum(b)` comes from a second `vpdpbusd`
/// against ones, and the bias is subtracted at the end. All lanes are exact `i32` (wrapping like the scalar sum).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,avxvnni")]
unsafe fn dot_i8_vnni(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::x86_64::{
        __m256i, _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_castsi256_si128, _mm256_dpbusd_avx_epi32,
        _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_set1_epi8, _mm256_setzero_si256,
        _mm256_slli_epi32, _mm256_sub_epi32, _mm256_xor_si256,
    };

    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let bias = _mm256_set1_epi8(i8::MIN);
    let ones = _mm256_set1_epi8(1);
    let mut dot0 = _mm256_setzero_si256();
    let mut dot1 = _mm256_setzero_si256();
    let mut sum0 = _mm256_setzero_si256();
    let mut sum1 = _mm256_setzero_si256();
    let mut i = 0usize;

    while i + 64 <= len {
        // SAFETY: `i + 64 <= len <= a.len().min(b.len())` ensures 64 bytes are in-bounds.
        let va0 = unsafe { _mm256_loadu_si256(a_ptr.add(i) as *const __m256i) };
        let vb0 = unsafe { _mm256_loadu_si256(b_ptr.add(i) as *const __m256i) };
        let va1 = unsafe { _mm256_loadu_si256(a_ptr.add(i + 32) as *const __m256i) };
        let vb1 = unsafe { _mm256_loadu_si256(b_ptr.add(i + 32) as *const __m256i) };
        dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va0, bias), vb0);
        sum0 = _mm256_dpbusd_avx_epi32(sum0, ones, vb0);
        dot1 = _mm256_dpbusd_avx_epi32(dot1, _mm256_xor_si256(va1, bias), vb1);
        sum1 = _mm256_dpbusd_avx_epi32(sum1, ones, vb1);
        i += 64;
    }
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let va = unsafe { _mm256_loadu_si256(a_ptr.add(i) as *const __m256i) };
        let vb = unsafe { _mm256_loadu_si256(b_ptr.add(i) as *const __m256i) };
        dot0 = _mm256_dpbusd_avx_epi32(dot0, _mm256_xor_si256(va, bias), vb);
        sum0 = _mm256_dpbusd_avx_epi32(sum0, ones, vb);
        i += 32;
    }

    // `sum(a*b) = dot - 128 * sum(b)`, lane-wise, then a horizontal add.
    let dot = _mm256_add_epi32(dot0, dot1);
    let sum = _mm256_add_epi32(sum0, sum1);
    let acc = _mm256_sub_epi32(dot, _mm256_slli_epi32::<7>(sum));
    let sum128 = _mm_add_epi32(
        _mm256_castsi256_si128(acc),
        _mm256_extracti128_si256::<1>(acc),
    );
    let sum64 = _mm_add_epi32(sum128, _mm_unpackhi_epi64(sum128, sum128));
    let sum32 = _mm_add_epi32(sum64, _mm_shuffle_epi32::<0x01>(sum64));
    let mut total = _mm_cvtsi128_si32(sum32);

    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        total += unsafe { (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32) };
        i += 1;
    }
    total
}

/// AArch64 NEON `i8 x i8 -> i32` dot product (#743).
///
/// Uses baseline ARMv8-A NEON without requiring optional `dotprod`: `vmull_s8` produces exact
/// `i16` products (`(-128) * (-128) = 16,384 <= i16::MAX`), and `vpadalq_s16` pairwise-widens
/// `i16 -> i32` and accumulates into 32-bit lanes, avoiding `i16` overflow when
/// `(-128) * (-128) * 2 = 32,768`.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn dot_i8_neon(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::aarch64::*;

    let len = a.len().min(b.len());
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut acc0 = vdupq_n_s32(0);
    let mut acc1 = vdupq_n_s32(0);
    let mut i = 0usize;

    while i + 32 <= len {
        // SAFETY: `i + 32 <= len <= a.len().min(b.len())` ensures 32 bytes are in-bounds.
        let va0 = unsafe { vld1q_s8(a_ptr.add(i)) };
        let vb0 = unsafe { vld1q_s8(b_ptr.add(i)) };
        let va1 = unsafe { vld1q_s8(a_ptr.add(i + 16)) };
        let vb1 = unsafe { vld1q_s8(b_ptr.add(i + 16)) };

        let p0_lo = vmull_s8(vget_low_s8(va0), vget_low_s8(vb0));
        let p0_hi = vmull_s8(vget_high_s8(va0), vget_high_s8(vb0));
        acc0 = vpadalq_s16(acc0, p0_lo);
        acc0 = vpadalq_s16(acc0, p0_hi);

        let p1_lo = vmull_s8(vget_low_s8(va1), vget_low_s8(vb1));
        let p1_hi = vmull_s8(vget_high_s8(va1), vget_high_s8(vb1));
        acc1 = vpadalq_s16(acc1, p1_lo);
        acc1 = vpadalq_s16(acc1, p1_hi);
        i += 32;
    }

    let mut acc = vaddq_s32(acc0, acc1);
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= a.len().min(b.len())` ensures 16 bytes are in-bounds.
        let va = unsafe { vld1q_s8(a_ptr.add(i)) };
        let vb = unsafe { vld1q_s8(b_ptr.add(i)) };
        let p_lo = vmull_s8(vget_low_s8(va), vget_low_s8(vb));
        let p_hi = vmull_s8(vget_high_s8(va), vget_high_s8(vb));
        acc = vpadalq_s16(acc, p_lo);
        acc = vpadalq_s16(acc, p_hi);
        i += 16;
    }

    let mut total = vaddvq_s32(acc);
    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        total += unsafe { (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32) };
        i += 1;
    }
    total
}

/// Cosine of a stored vector with a unit query vector (see `check_blob` for what is refused).
#[cfg(test)]
fn dot_q(blob: &[u8], q: &[f64]) -> Result<f64> {
    let scale = check_blob(blob)? as f64;
    if blob.len() != 4 + q.len() {
        bail!("query vector has the wrong dimension");
    }
    Ok(blob[4..]
        .iter()
        .zip(q)
        .map(|(b, x)| (*b as i8) as f64 * x)
        .sum::<f64>()
        * scale)
}

// ------------------------------------------------------------------ resident vector matrix
/// Every stored vector of one model, decoded once per process: a long-lived session (the MCP front-end, the daemon) pays the load on the
/// first hybrid query and then scores 50,000 entries in a few milliseconds instead of re-reading them from SQLite on every query.
struct Matrix {
    dim: usize,
    keys: Vec<(u8, i64)>,
    sigs: SigStore,
    scale: Vec<f32>,
    q: Vec<i8>,
}
/// Row signatures of a [`Matrix`] in one string buffer plus end offsets: one allocation instead of one `Arc<str>` per row.
/// Signatures are arbitrary strings (hex digests, `sha:revision`), so this stores them verbatim; `store[i]` is row `i`'s text.
#[derive(Default)]
struct SigStore {
    text: String,
    ends: Vec<usize>,
}
impl SigStore {
    fn with_capacity(rows: usize) -> Self {
        SigStore {
            text: String::new(),
            ends: Vec::with_capacity(rows),
        }
    }
    fn push(&mut self, sig: &str) {
        self.text.push_str(sig);
        self.ends.push(self.text.len());
    }
}
impl std::ops::Index<usize> for SigStore {
    type Output = str;
    fn index(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.text[start..self.ends[i]]
    }
}
type ConnStateKey = (u32, i64, u64);
const MAX_CONN_CHECKS: usize = 8;
/// Resident vector matrices kept at once (about 10 to 40 MB each at `SCAN_LIMIT`): a daemon serving many projects and libraries
/// holds the most recently used ones and reloads an evicted one from SQLite on its next search.
const MAX_MATRICES: usize = 8;
/// Remembered clean `(database, model)` pairs: a few bytes each, bounded so the map cannot grow with every database ever opened.
const MAX_CLEAN_ENTRIES: usize = 64;
const MAX_VERIFIED: usize = 64;
static CACHE_TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A monotonic use stamp for least-recently-used eviction.
fn next_tick() -> u64 {
    CACHE_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
/// Make room for one new entry: drop the least recently used (smallest stamp) until fewer than `cap` remain.
fn evict_lru<V>(map: &mut HashMap<MatrixKey, V>, cap: usize, stamp: impl Fn(&V) -> u64) {
    while map.len() >= cap {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, v)| stamp(v))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&oldest);
    }
}
static NEXT_CONN_TOKEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// Per-connection token (`PRAGMA analysis_limit`), `PRAGMA data_version`, and `total_changes()` so
/// unchanged connections skip aggregate table scans while multi-connection and same-connection writes invalidate cleanly (#208).
fn conn_state_key(c: &Connection) -> Result<ConnStateKey> {
    let mut token: i64 = c.pragma_query_value(None, "analysis_limit", |r| r.get(0))?;
    if token <= 0 {
        let next =
            (NEXT_CONN_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 0x7fff_fffe) + 1;
        c.pragma_update(None, "analysis_limit", next)?;
        token = next as i64;
    }
    let dv: i64 = c.pragma_query_value(None, "data_version", |r| r.get(0))?;
    Ok((token as u32, dv, c.total_changes()))
}

fn record_conn_check(checks: &mut Vec<ConnStateKey>, check: ConnStateKey) {
    checks.retain(|c| c.0 != check.0);
    checks.push(check);
    if checks.len() > MAX_CONN_CHECKS {
        checks.remove(0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct EmbeddingFingerprint {
    total: i64,
    max_rowid: i64,
    chunk_count: i64,
    max_chunk_id: i64,
    sum_chunk_id: i64,
    record_count: i64,
    max_record_id: i64,
    sum_record_id: i64,
    generation: i64,
}

fn has_embedding_generation_table(c: &Connection) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='embedding_generation')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

fn embedding_fingerprint(c: &Connection, identity: &str) -> Result<EmbeddingFingerprint> {
    let (
        total,
        max_rowid,
        chunk_count,
        max_chunk_id,
        sum_chunk_id,
        record_count,
        max_record_id,
        sum_record_id,
    ): (i64, i64, i64, i64, i64, i64, i64, i64) = c.query_row(
        "SELECT count(*),COALESCE(max(rowid),0),COALESCE(sum(CASE WHEN kind='chunk' THEN 1 ELSE 0 END),0),COALESCE(max(CASE WHEN kind='chunk' THEN id END),0),COALESCE(sum(CASE WHEN kind='chunk' THEN id ELSE 0 END),0),COALESCE(sum(CASE WHEN kind='record' THEN 1 ELSE 0 END),0),COALESCE(max(CASE WHEN kind='record' THEN id END),0),COALESCE(sum(CASE WHEN kind='record' THEN id ELSE 0 END),0) FROM embeddings WHERE model=?1",
        [identity],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        },
    )?;
    let generation = if has_embedding_generation_table(c) {
        c.query_row(
            "SELECT COALESCE((SELECT gen FROM embedding_generation WHERE model=?1),0)",
            [identity],
            |r| r.get(0),
        )?
    } else {
        0
    };
    Ok(EmbeddingFingerprint {
        total,
        max_rowid,
        chunk_count,
        max_chunk_id,
        sum_chunk_id,
        record_count,
        max_record_id,
        sum_record_id,
        generation,
    })
}

fn db_application_id(c: &Connection) -> Result<i64> {
    Ok(c.query_row("PRAGMA application_id", [], |r| r.get(0))?)
}

fn matrix_key(c: &Connection, identity: &str) -> Result<MatrixKey> {
    Ok((
        c.path().unwrap_or("").to_string(),
        db_application_id(c)?,
        identity.to_string(),
    ))
}

struct MatrixEntry {
    used: u64,
    fingerprint: EmbeddingFingerprint,
    conn_checks: Vec<ConnStateKey>,
    matrix: Arc<Matrix>,
}
type MatrixKey = (String, i64, String);
static MATRICES: OnceLock<Mutex<HashMap<MatrixKey, MatrixEntry>>> = OnceLock::new();

/// The vectors of `identity`, from the cache when its connection state or embedding fingerprint still matches.
/// Every rebuild that adds, replaces or removes a vector changes one of the two; damaged vectors are refused while loading, never ranked.
fn matrix(c: &Connection, identity: &str) -> Result<Arc<Matrix>> {
    Ok(matrix_with_fp(c, identity)?.0)
}

fn matrix_with_fp(c: &Connection, identity: &str) -> Result<(Arc<Matrix>, EmbeddingFingerprint)> {
    let key = matrix_key(c, identity)?;
    let cache = MATRICES.get_or_init(|| Mutex::new(HashMap::new()));
    let conn_check = if key.0.is_empty() {
        None
    } else {
        let check = conn_state_key(c)?;
        if let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
            && entry.conn_checks.contains(&check)
        {
            entry.used = next_tick();
            return Ok((entry.matrix.clone(), entry.fingerprint));
        }
        Some(check)
    };
    let fingerprint = embedding_fingerprint(c, identity)?;
    if let Some(check) = conn_check
        && let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
        && entry.fingerprint == fingerprint
    {
        record_conn_check(&mut entry.conn_checks, check);
        entry.used = next_tick();
        return Ok((entry.matrix.clone(), entry.fingerprint));
    }
    let cap = usize::try_from(fingerprint.total).unwrap_or(0);
    let mut m = Matrix {
        dim: 0,
        keys: Vec::with_capacity(cap),
        sigs: SigStore::with_capacity(cap),
        scale: Vec::with_capacity(cap),
        q: Vec::new(),
    };
    let mut s = c.prepare(
        "SELECT kind,id,signature,vector FROM embeddings WHERE model=?1 ORDER BY kind,id",
    )?;
    let mut rows = s.query([identity])?;
    while let Some(r) = rows.next()? {
        let kind = r.get_ref(0)?.as_str()?;
        let id: i64 = r.get(1)?;
        let sig = r.get_ref(2)?.as_str()?;
        let blob = r.get_ref(3)?.as_blob()?;
        let scale = check_blob(blob)?;
        if m.dim == 0 {
            m.dim = blob.len() - 4;
            m.q.reserve(cap.saturating_mul(m.dim));
        } else if blob.len() - 4 != m.dim {
            bail!("corrupt derived vector; rebuild embeddings");
        }
        m.keys.push((u8::from(kind == "record"), id));
        m.sigs.push(sig);
        m.scale.push(scale);
        m.q.extend(blob[4..].iter().map(|b| *b as i8));
    }
    let m = Arc::new(m);
    if !key.0.is_empty() {
        let check = conn_state_key(c)?;
        let mut cache = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?;
        if !cache.contains_key(&key) {
            evict_lru(&mut cache, MAX_MATRICES, |e| e.used);
        }
        cache.insert(
            key,
            MatrixEntry {
                used: next_tick(),
                fingerprint,
                conn_checks: vec![check],
                matrix: m.clone(),
            },
        );
    }
    Ok((m, fingerprint))
}

/// What the database says about the entries of one matrix, checked once per state of the corpus instead of once per candidate of
/// every search (#670): which chunks and records are live (source indexed, memory public, record present) and, per matrix row,
/// whether the stored vector still matches the text it was made from. A search then fuses on `(id, score)` alone and reads full
/// chunk rows only for the winners it returns.
struct Verified {
    /// Aligned with `Matrix::keys`: the row is live and its signature matches the current text (either signature form).
    current: Vec<bool>,
    /// Ids of every live chunk, with or without a vector.
    chunks: HashSet<i64>,
    /// Ids of every record.
    records: HashSet<i64>,
}
/// Everything `Verified` depends on besides the vectors: chunk count and last id, source count and revisions, record count and
/// revisions, private memories. Every change to a chunk, a source, a record or a memory's scope moves one of them (sources and
/// records bump `revision`, chunks are re-created with new ids), so the cached check is dropped exactly when it could be wrong.
type CorpusState = (i64, i64, i64, i64, i64, i64, i64, i64);
fn corpus_state(c: &Connection) -> Result<CorpusState> {
    let base: (i64, i64, i64, i64, i64, i64, i64) = c.query_row(
        &format!(
            "SELECT (SELECT count(*) FROM chunks),COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0),(SELECT count(*) FROM sources),(SELECT COALESCE(sum(revision),0) FROM sources),(SELECT count(*) FROM records),(SELECT COALESCE(sum(revision),0) FROM records),(SELECT count(*) FROM memories m WHERE NOT ({}))",
            crate::store::PUBLIC_MEMORY
        ),
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        },
    )?;
    let dirty: i64 = if has_embedding_state_table(c) {
        c.query_row(
            "SELECT COALESCE(max(dirty),0) FROM embedding_state",
            [],
            |r| r.get(0),
        )?
    } else {
        0
    };
    Ok((
        base.0, base.1, base.2, base.3, base.4, base.5, base.6, dirty,
    ))
}
struct VerifiedEntry {
    state: (EmbeddingFingerprint, CorpusState),
    conn_checks: Vec<ConnStateKey>,
    verified: Arc<Verified>,
    used: u64,
}
static VERIFIED: OnceLock<Mutex<HashMap<MatrixKey, VerifiedEntry>>> = OnceLock::new();

fn verify(c: &Connection, m: &Matrix) -> Result<Verified> {
    let mut v = Verified {
        current: vec![false; m.keys.len()],
        chunks: HashSet::new(),
        records: HashSet::new(),
    };
    let public = crate::store::public_chunk_sql();
    let mut s = c.prepare(&format!("SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND {public}"))?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        v.chunks.insert(id);
        let Ok(i) = m.keys.binary_search(&(0, id)) else {
            continue; // no vector yet: lexical only
        };
        let text = chunk_text(r.get_ref(3)?.as_str()?, r.get_ref(4)?.as_str()?);
        // Both forms: a database not yet rebuilt since the signature change keeps its vectors in use.
        v.current[i] = m.sigs[i] == *chunk_signature(&text)
            || m.sigs[i] == *old_chunk_signature(r.get_ref(1)?.as_str()?, r.get(2)?, &text);
    }
    let mut s = c.prepare("SELECT id,payload_sha256,revision FROM records")?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        v.records.insert(id);
        if let Ok(i) = m.keys.binary_search(&(1, id)) {
            v.current[i] =
                m.sigs[i] == *format!("{}:{}", r.get_ref(1)?.as_str()?, r.get::<_, i64>(2)?);
        }
    }
    Ok(v)
}
fn verified_from_clean_state(
    c: &Connection,
    identity: &str,
    m: &Matrix,
) -> Result<Option<Verified>> {
    if !has_embedding_state_table(c) {
        return Ok(None);
    }
    let fp = rebuild_fingerprint(c, identity)?;
    let helper = helper_hash()?;
    if !is_embedding_state_clean(c, identity, &helper, &fp) {
        return Ok(None);
    }
    if fp.live_chunks != fp.emb_chunks
        || fp.record_count != fp.emb_records
        || fp.max_chunk_id != fp.max_emb_chunk_id
        || fp.max_record_id != fp.max_emb_record_id
        || usize::try_from(fp.emb_chunks + fp.emb_records).ok() != Some(m.keys.len())
    {
        return Ok(None);
    }
    let personal = crate::store::personal_chunk_ids(c)?;
    let mut current = Vec::with_capacity(m.keys.len());
    let mut chunks = HashSet::with_capacity(
        usize::try_from(fp.emb_chunks)
            .unwrap_or(0)
            .saturating_sub(personal.len()),
    );
    let mut records = HashSet::with_capacity(usize::try_from(fp.emb_records).unwrap_or(0));
    let mut total_chunks = 0i64;
    let mut max_chunk_id = 0i64;
    let mut max_record_id = 0i64;
    for &(k, id) in &m.keys {
        if k == 0 {
            total_chunks += 1;
            max_chunk_id = max_chunk_id.max(id);
            let is_personal = personal.contains(&id);
            if !is_personal {
                chunks.insert(id);
            }
            current.push(!is_personal);
        } else {
            records.insert(id);
            max_record_id = max_record_id.max(id);
            current.push(true);
        }
    }
    if total_chunks != fp.emb_chunks
        || i64::try_from(records.len()).ok() != Some(fp.emb_records)
        || max_chunk_id != fp.max_emb_chunk_id
        || max_record_id != fp.max_emb_record_id
    {
        return Ok(None);
    }
    Ok(Some(Verified {
        current,
        chunks,
        records,
    }))
}

/// The check of `m` for the current state of `c`: cached while the connection state or vectors/corpus are unchanged.
fn verified(c: &Connection, identity: &str, m: &Matrix) -> Result<Arc<Verified>> {
    verified_with_fp(c, identity, m, None)
}

fn verified_with_fp(
    c: &Connection,
    identity: &str,
    m: &Matrix,
    fp: Option<EmbeddingFingerprint>,
) -> Result<Arc<Verified>> {
    let key = matrix_key(c, identity)?;
    let cache = VERIFIED.get_or_init(Default::default);
    let conn_check = if key.0.is_empty() {
        None
    } else {
        let check = conn_state_key(c)?;
        if let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
            && entry.conn_checks.contains(&check)
        {
            entry.used = next_tick();
            return Ok(entry.verified.clone());
        }
        Some(check)
    };
    let emb_fp = match fp {
        Some(f) => f,
        None => embedding_fingerprint(c, identity)?,
    };
    let state = (emb_fp, corpus_state(c)?);
    if let Some(check) = conn_check
        && let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
        && entry.state == state
    {
        entry.used = next_tick();
        record_conn_check(&mut entry.conn_checks, check);
        return Ok(entry.verified.clone());
    }
    let v = Arc::new(crate::metrics::timed!("search.verify", {
        match verified_from_clean_state(c, identity, m) {
            Ok(Some(fast)) => Ok(fast),
            _ => verify(c, m),
        }
    })?);
    if !key.0.is_empty() {
        let check = conn_state_key(c)?;
        let mut map = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?;
        if !map.contains_key(&key) {
            evict_lru(&mut map, MAX_VERIFIED, |e| e.used);
        }
        map.insert(
            key,
            VerifiedEntry {
                state,
                conn_checks: vec![check],
                verified: v.clone(),
                used: next_tick(),
            },
        );
    }
    Ok(v)
}

/// Query vectors already encoded, by model identity and query text, oldest first: one `find` over many corpora asks every corpus
/// the same question with the same models, and encoding it once is enough (#670). The vector depends on nothing else.
const QUERY_VECTORS_KEPT: usize = 16;
type QueryVectors = Vec<((String, String), Arc<Vec<f64>>)>;
static QUERY_VECTORS: OnceLock<Mutex<QueryVectors>> = OnceLock::new();
type QueryVectorGates = Mutex<HashMap<(String, String), std::sync::Weak<Mutex<()>>>>;
static QUERY_VECTOR_GATES: OnceLock<QueryVectorGates> = OnceLock::new();
struct QueryGateCleanup<'a> {
    gates: &'a QueryVectorGates,
    key: (String, String),
    gate: Option<Arc<Mutex<()>>>,
}
impl Drop for QueryGateCleanup<'_> {
    fn drop(&mut self) {
        drop(self.gate.take());
        if let Ok(mut guard) = self.gates.lock() {
            if guard.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
                guard.remove(&self.key);
            }
            guard.retain(|_, w| w.strong_count() > 0);
        }
    }
}
fn query_vector_with(
    identity: &str,
    q: &str,
    encode: impl FnOnce() -> Result<Vec<f64>>,
) -> Result<Arc<Vec<f64>>> {
    let cache = QUERY_VECTORS.get_or_init(Default::default);
    let lookup = || -> Result<Option<Arc<Vec<f64>>>> {
        let mut kept = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("query vector cache poisoned"))?;
        if let Some(i) = kept
            .iter()
            .position(|((id, text), _)| id == identity && text == q)
        {
            let hit = kept.remove(i);
            let v = hit.1.clone();
            kept.push(hit);
            return Ok(Some(v));
        }
        Ok(None)
    };
    if let Some(v) = lookup()? {
        return Ok(v);
    }
    let gates = QUERY_VECTOR_GATES.get_or_init(Default::default);
    let key = (identity.to_string(), q.to_string());
    let gate = {
        let mut guard = gates
            .lock()
            .map_err(|_| anyhow::anyhow!("query vector gates poisoned"))?;
        guard.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = guard.get(&key).and_then(std::sync::Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(Mutex::new(()));
            guard.insert(key.clone(), Arc::downgrade(&created));
            created
        }
    };
    let cleanup = QueryGateCleanup {
        gates,
        key,
        gate: Some(gate),
    };
    let _encoding = cleanup
        .gate
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing query vector gate"))?
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(v) = lookup()? {
        return Ok(v);
    }
    let v = Arc::new(encode()?);
    let mut kept = cache
        .lock()
        .map_err(|_| anyhow::anyhow!("query vector cache poisoned"))?;
    kept.push(((identity.to_string(), q.to_string()), v.clone()));
    if kept.len() > QUERY_VECTORS_KEPT {
        kept.remove(0);
    }
    Ok(v)
}

fn query_vector(model: &Path, identity: &str, q: &str) -> Result<Arc<Vec<f64>>> {
    query_vector_with(identity, q, || {
        let e = encode_with_identity(model, identity, &[q.to_string()], "query")?;
        Ok(e.vectors.row(0).to_vec())
    })
}

/// Encode query vectors for all `recipes`, using `QUERY_VECTORS` cache first and running multiple cache misses in parallel (#206).
fn query_vectors(recipes: &[(PathBuf, String, String)], q: &str) -> Result<Vec<Vec<f64>>> {
    let cache = QUERY_VECTORS.get_or_init(Default::default);
    let mut out: Vec<Option<Vec<f64>>> = vec![None; recipes.len()];
    {
        let mut kept = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("query vector cache poisoned"))?;
        for (idx, (_, identity, _)) in recipes.iter().enumerate() {
            if let Some(pos) = kept
                .iter()
                .position(|((id, text), _)| id == identity && text == q)
            {
                let hit = kept.remove(pos);
                out[idx] = Some(hit.1.to_vec());
                kept.push(hit);
            }
        }
    }
    let missing: Vec<usize> = out
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.is_none().then_some(i))
        .collect();
    if missing.len() == 1 {
        let idx = missing[0];
        let (m, identity, _) = &recipes[idx];
        let v = crate::metrics::timed!("search.query_vector", query_vector(m, identity, q))?;
        out[idx] = Some(v.to_vec());
    } else if missing.len() > 1 {
        let encoded: Vec<Result<(usize, Vec<f64>)>> = std::thread::scope(|s| {
            let handles: Vec<_> = missing
                .iter()
                .map(|&idx| {
                    let (m, identity, _) = &recipes[idx];
                    s.spawn(move || {
                        let v = crate::metrics::timed!(
                            "search.query_vector",
                            query_vector(m, identity, q)
                        )?;
                        Ok((idx, v.to_vec()))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| anyhow::anyhow!("query encoding thread panicked"))?
                })
                .collect()
        });
        for item in encoded {
            let (idx, vec) = item?;
            out[idx] = Some(vec);
        }
    }
    out.into_iter()
        .map(|v| v.context("a query recipe was left unresolved"))
        .collect()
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RebuildFingerprint {
    live_chunks: i64,
    max_chunk_id: i64,
    chunk_seq: i64,
    source_count: i64,
    source_rev: i64,
    record_count: i64,
    max_record_id: i64,
    record_rev: i64,
    emb_chunks: i64,
    max_emb_chunk_id: i64,
    emb_records: i64,
    max_emb_record_id: i64,
}

/// Per `(database, model)`: when it was last used, and the connection states known clean.
type CleanEntry = (u64, Vec<ConnStateKey>);
static NEEDS_REBUILD_CLEAN: OnceLock<Mutex<HashMap<MatrixKey, CleanEntry>>> = OnceLock::new();

const EMBEDDING_STATE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS embedding_state(
    model TEXT PRIMARY KEY,
    helper_sha256 TEXT NOT NULL,
    live_chunks INTEGER NOT NULL,
    max_chunk_id INTEGER NOT NULL,
    chunk_seq INTEGER NOT NULL,
    source_count INTEGER NOT NULL,
    source_rev INTEGER NOT NULL,
    record_count INTEGER NOT NULL,
    max_record_id INTEGER NOT NULL,
    record_rev INTEGER NOT NULL,
    emb_chunks INTEGER NOT NULL,
    max_emb_chunk_id INTEGER NOT NULL,
    emb_records INTEGER NOT NULL,
    max_emb_record_id INTEGER NOT NULL,
    dirty INTEGER NOT NULL DEFAULT 0
);
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_chunks_u
AFTER UPDATE OF heading,text,source_id ON chunks
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_chunks_d
AFTER DELETE ON chunks
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_sources_u
AFTER UPDATE OF status,sha256,revision ON sources
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_records_u
AFTER UPDATE OF payload_sha256,revision,payload ON records
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_records_d
AFTER DELETE ON records
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_embeddings_u
AFTER UPDATE OF signature,vector ON embeddings
BEGIN
    UPDATE embedding_state SET dirty=dirty+1 WHERE model=NEW.model;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_embeddings_d
AFTER DELETE ON embeddings
BEGIN
    UPDATE embedding_state SET dirty=dirty+1 WHERE model=OLD.model;
END;
CREATE TABLE IF NOT EXISTS embedding_generation(
    model TEXT PRIMARY KEY,
    gen INTEGER NOT NULL DEFAULT 0
);
CREATE TRIGGER IF NOT EXISTS embedding_generation_i
AFTER INSERT ON embeddings
BEGIN
    INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1)
    ON CONFLICT(model) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_generation_u
AFTER UPDATE OF signature,vector ON embeddings
BEGIN
    INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1)
    ON CONFLICT(model) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_generation_d
AFTER DELETE ON embeddings
BEGIN
    INSERT INTO embedding_generation(model,gen) VALUES(OLD.model,1)
    ON CONFLICT(model) DO UPDATE SET gen=gen+1;
END;
";

#[derive(Clone, Copy)]
struct CorpusRebuildFingerprint {
    live_chunks: i64,
    max_chunk_id: i64,
    chunk_seq: i64,
    source_count: i64,
    source_rev: i64,
    record_count: i64,
    max_record_id: i64,
    record_rev: i64,
}

// Reusing counts across statements is safe only while they see the same SQLite snapshot.
fn read_snapshot(c: &Connection) -> Result<Option<rusqlite::Transaction<'_>>> {
    Ok(c.is_autocommit()
        .then(|| rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Deferred))
        .transpose()?)
}

fn corpus_rebuild_fingerprint(c: &Connection) -> Result<CorpusRebuildFingerprint> {
    Ok(c.query_row(
        "SELECT corpus_chunks.n, corpus_chunks.max_id,
                COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0),
                corpus_sources.n, corpus_sources.revision,
                corpus_records.n, corpus_records.max_id, corpus_records.revision
         FROM (SELECT count(*) n, COALESCE(max(c.id),0) max_id
               FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed') corpus_chunks,
              (SELECT count(*) n, COALESCE(sum(revision),0) revision FROM sources) corpus_sources,
              (SELECT count(*) n, COALESCE(max(id),0) max_id, COALESCE(sum(revision),0) revision FROM records) corpus_records",
        [],
        |r| Ok(CorpusRebuildFingerprint {
            live_chunks: r.get(0)?,
            max_chunk_id: r.get(1)?,
            chunk_seq: r.get(2)?,
            source_count: r.get(3)?,
            source_rev: r.get(4)?,
            record_count: r.get(5)?,
            max_record_id: r.get(6)?,
            record_rev: r.get(7)?,
        }),
    )?)
}

fn rebuild_fingerprint_with_corpus(
    c: &Connection,
    identity: &str,
    corpus: CorpusRebuildFingerprint,
) -> Result<RebuildFingerprint> {
    let (emb_chunks, max_emb_chunk_id, emb_records, max_emb_record_id): (i64, i64, i64, i64) = c
        .query_row(
            "SELECT \
                count(CASE WHEN kind='chunk' THEN 1 END), \
                COALESCE(max(CASE WHEN kind='chunk' THEN id END),0), \
                count(CASE WHEN kind='record' THEN 1 END), \
                COALESCE(max(CASE WHEN kind='record' THEN id END),0) \
             FROM embeddings WHERE model=?1",
            [identity],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    Ok(RebuildFingerprint {
        live_chunks: corpus.live_chunks,
        max_chunk_id: corpus.max_chunk_id,
        chunk_seq: corpus.chunk_seq,
        source_count: corpus.source_count,
        source_rev: corpus.source_rev,
        record_count: corpus.record_count,
        max_record_id: corpus.max_record_id,
        record_rev: corpus.record_rev,
        emb_chunks,
        max_emb_chunk_id,
        emb_records,
        max_emb_record_id,
    })
}

fn rebuild_fingerprint(c: &Connection, identity: &str) -> Result<RebuildFingerprint> {
    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    rebuild_fingerprint_with_corpus(c, identity, corpus_rebuild_fingerprint(c)?)
}

fn has_embedding_state_table(c: &Connection) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='embedding_state')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

fn is_embedding_state_clean(
    c: &Connection,
    identity: &str,
    helper: &str,
    fp: &RebuildFingerprint,
) -> bool {
    if !has_embedding_state_table(c) {
        return false;
    }
    let row: Option<(String, RebuildFingerprint, i64)> = c
        .query_row(
            "SELECT helper_sha256, live_chunks, max_chunk_id, chunk_seq, source_count, source_rev, record_count, max_record_id, record_rev, emb_chunks, max_emb_chunk_id, emb_records, max_emb_record_id, dirty FROM embedding_state WHERE model=?1",
            [identity],
            |r| {
                Ok((
                    r.get(0)?,
                    RebuildFingerprint {
                        live_chunks: r.get(1)?,
                        max_chunk_id: r.get(2)?,
                        chunk_seq: r.get(3)?,
                        source_count: r.get(4)?,
                        source_rev: r.get(5)?,
                        record_count: r.get(6)?,
                        max_record_id: r.get(7)?,
                        record_rev: r.get(8)?,
                        emb_chunks: r.get(9)?,
                        max_emb_chunk_id: r.get(10)?,
                        emb_records: r.get(11)?,
                        max_emb_record_id: r.get(12)?,
                    },
                    r.get(13)?,
                ))
            },
        )
        .optional()
        .unwrap_or(None);
    matches!(row, Some((h, stored_fp, 0)) if h == helper && stored_fp == *fp)
}

fn save_clean_embedding_state(tx: &Connection, identity: &str, helper: &str) -> Result<()> {
    tx.execute_batch(EMBEDDING_STATE_SCHEMA)?;
    let fp = rebuild_fingerprint(tx, identity)?;
    tx.execute(
        "INSERT OR REPLACE INTO embedding_state VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0)",
        params![
            identity,
            helper,
            fp.live_chunks,
            fp.max_chunk_id,
            fp.chunk_seq,
            fp.source_count,
            fp.source_rev,
            fp.record_count,
            fp.max_record_id,
            fp.record_rev,
            fp.emb_chunks,
            fp.max_emb_chunk_id,
            fp.emb_records,
            fp.max_emb_record_id,
        ],
    )?;
    Ok(())
}

/// Count one more un-rebuilt change for `identity`, failing closed: the clean fast path is dropped first, and a write that does
/// not land (busy database, I/O error) is an error the caller returns, never a silent `dirty=0` over mutated vectors.
fn mark_dirty_embedding_state(c: &Connection, db_path: &str, identity: &str) -> Result<()> {
    invalidate_needs_rebuild_clean(db_path, identity);
    if has_embedding_state_table(c) {
        write_tx(c, |tx| {
            tx.execute(
                "UPDATE embedding_state SET dirty=dirty+1 WHERE model=?1",
                [identity],
            )?;
            Ok(())
        })
        .context("mark embedding state dirty")?;
    }
    Ok(())
}

fn record_needs_rebuild_clean(c: &Connection, db_path: &str, identity: &str) {
    if db_path.is_empty() {
        return;
    }
    if let Ok(key) = matrix_key(c, identity)
        && let Ok(check) = conn_state_key(c)
        && let Ok(mut map) = NEEDS_REBUILD_CLEAN.get_or_init(Default::default).lock()
    {
        if !map.contains_key(&key) {
            evict_lru(&mut map, MAX_CLEAN_ENTRIES, |e| e.0);
        }
        let entry = map.entry(key).or_default();
        entry.0 = next_tick();
        record_conn_check(&mut entry.1, check);
    }
}

fn invalidate_needs_rebuild_clean(db_path: &str, identity: &str) {
    if db_path.is_empty() {
        return;
    }
    if let Some(map) = NEEDS_REBUILD_CLEAN.get()
        && let Ok(mut map) = map.lock()
    {
        map.retain(|k, _| !(k.0 == db_path && k.2 == identity));
    }
}

/// Fast read-only check whether `rebuild` would do any work (embedding, migration, removal, or model verification).
/// Inspects `manifest.json` and artifact metadata without hashing/loading model weights, and queries SQLite with zero write locks.
pub fn needs_rebuild(c: &Connection, models: &[PathBuf]) -> Result<bool> {
    if models.is_empty() || models.len() > MAX_MODELS {
        bail!("give 1 to {MAX_MODELS} --model directories");
    }
    let helper = helper_hash()?;
    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    let db_path = c.path().unwrap_or("");
    let mut corpus_fp: Option<CorpusRebuildFingerprint> = None;
    for model in models {
        let (identity, manifest) = match identity(model) {
            Ok(pair) => pair,
            Err(_) => return Ok(true),
        };
        let parsed = match ManifestView::parse(&manifest) {
            Ok(v) => v,
            Err(_) => return Ok(true),
        };
        let runtime = parsed.runtime();
        if runtime == "llama.cpp" {
            if cfg!(not(feature = "llama")) {
                return Ok(true);
            }
        } else if runtime != "onnx" {
            return Ok(true);
        }
        let dim = parsed.dimension().unwrap_or(0);
        if !(1..=4096).contains(&dim) {
            return Ok(true);
        }
        for name in crate::encoder::files(runtime) {
            let expected_hash = parsed.file_hash(name).unwrap_or("");
            if expected_hash.is_empty() {
                return Ok(true);
            }
            let Ok(meta) = std::fs::metadata(model.join(name)) else {
                return Ok(true);
            };
            if !meta.is_file() || meta.len() == 0 {
                return Ok(true);
            }
        }

        let stored: Option<String> = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity=?1",
                [&identity],
                |r| r.get(0),
            )
            .optional()?;
        if stored.as_deref() != Some(helper.as_str()) {
            return Ok(true);
        }

        // O(1) per-connection fast path when the DB has not changed on this or another connection (#210).
        if !db_path.is_empty()
            && let Ok(key) = matrix_key(c, &identity)
            && let Ok(check) = conn_state_key(c)
            && let Some(map) = NEEDS_REBUILD_CLEAN.get()
            && map
                .lock()
                .map_err(|_| anyhow::anyhow!("needs_rebuild cache poisoned"))?
                .get_mut(&key)
                .is_some_and(|(used, checks)| {
                    *used = next_tick();
                    checks.contains(&check)
                })
        {
            continue;
        }

        // O(1) SQLite pre-check for fresh/read-only connections: detects added/deleted chunks or records without reading chunk text,
        // and short-circuits when persistent `embedding_state` confirms zero un-rebuilt updates (#210).
        let corpus = match corpus_fp {
            Some(c_fp) => c_fp,
            None => {
                let c_fp = corpus_rebuild_fingerprint(c)?;
                corpus_fp = Some(c_fp);
                c_fp
            }
        };
        let fp = rebuild_fingerprint_with_corpus(c, &identity, corpus)?;
        if fp.emb_chunks != fp.live_chunks
            || fp.max_emb_chunk_id != fp.max_chunk_id
            || fp.emb_records != fp.record_count
            || fp.max_emb_record_id != fp.max_record_id
        {
            return Ok(true);
        }
        if is_embedding_state_clean(c, &identity, &helper, &fp) {
            record_needs_rebuild_clean(c, db_path, &identity);
            continue;
        }

        let mut have_chunks: HashMap<i64, String> = HashMap::new();
        let mut have_records: HashMap<i64, String> = HashMap::new();
        {
            let mut s = c.prepare("SELECT kind,id,signature FROM embeddings WHERE model=?1")?;
            let mut rows = s.query([&identity])?;
            while let Some(r) = rows.next()? {
                let kind: String = r.get(0)?;
                let id: i64 = r.get(1)?;
                let sig: String = r.get(2)?;
                match kind.as_str() {
                    "chunk" => {
                        have_chunks.insert(id, sig);
                    }
                    "record" => {
                        have_records.insert(id, sig);
                    }
                    _ => return Ok(true),
                }
            }
        }

        let mut live_chunks = 0usize;
        {
            let mut s = c.prepare(
                "SELECT c.id,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'",
            )?;
            let mut rows = s.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let heading: String = r.get(1)?;
                let text: String = r.get(2)?;
                let sig = chunk_signature(&chunk_text(&heading, &text));
                if have_chunks.get(&id) != Some(&sig) {
                    return Ok(true);
                }
                live_chunks += 1;
            }
        }
        if have_chunks.len() != live_chunks {
            return Ok(true);
        }

        let mut live_records = 0usize;
        {
            let mut s = c.prepare("SELECT id,payload_sha256,revision FROM records")?;
            let mut rows = s.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let sha: String = r.get(1)?;
                let rev: i64 = r.get(2)?;
                let sig = format!("{sha}:{revision}", revision = rev);
                if have_records.get(&id) != Some(&sig) {
                    return Ok(true);
                }
                live_records += 1;
            }
        }
        if have_records.len() != live_records {
            return Ok(true);
        }
        record_needs_rebuild_clean(c, db_path, &identity);
    }
    Ok(false)
}

fn write_tx<T>(c: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = f(c);
    if r.is_ok() {
        if let Err(e) = c.execute_batch("COMMIT") {
            if !c.is_autocommit() {
                let _ = c.execute_batch("ROLLBACK");
            }
            return Err(e.into());
        }
    } else if !c.is_autocommit() {
        let _ = c.execute_batch("ROLLBACK");
    }
    r
}

pub fn rebuild(c: &mut Connection, models: &[PathBuf]) -> Result<Value> {
    rebuild_with(c, models, &mut |_, _| {})
}

/// `rebuild` that reports `(entries handled, entries in total)` for the model being embedded.
pub fn rebuild_with(
    c: &mut Connection,
    models: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Value> {
    rebuild_while(c, models, &mut |d, t| {
        progress(d, t);
        true
    })
}

/// Like `rebuild_with`, stopping cleanly after the last committed batch when `keep_going(done, total)` returns `false` (#632).
pub fn rebuild_while(
    c: &mut Connection,
    models: &[PathBuf],
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Value> {
    rebuild_batches(c, models, CacheTarget::Default, keep_going, usize::MAX)
}

/// Like `rebuild`, using the global embedding cache inside an explicit Footnote `state_dir` (#77).
pub fn rebuild_in_state(c: &mut Connection, models: &[PathBuf], state_dir: &Path) -> Result<Value> {
    rebuild_while_in_state(c, models, state_dir, &mut |_, _| true)
}

/// Like `rebuild_while`, using the global embedding cache inside an explicit Footnote `state_dir` (#77).
pub fn rebuild_while_in_state(
    c: &mut Connection,
    models: &[PathBuf],
    state_dir: &Path,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Value> {
    rebuild_batches(
        c,
        models,
        CacheTarget::StateDir(state_dir),
        keep_going,
        usize::MAX,
    )
}

/// `rebuild_with` that stops with an error after `max_batches` committed batches (tests simulate a killed run with it).
pub fn rebuild_stopping(
    c: &mut Connection,
    models: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize),
    max_batches: usize,
) -> Result<Value> {
    // Each batch of vectors is committed, so a killed run resumes at the first chunk without a vector.
    rebuild_batches(
        c,
        models,
        CacheTarget::Default,
        &mut |d, t| {
            progress(d, t);
            true
        },
        max_batches,
    )
}

enum CacheTarget<'a> {
    Default,
    StateDir(&'a Path),
    #[cfg(test)]
    Explicit(&'a crate::embed_cache::EmbedCache),
}

struct PendingEntry {
    kind: String,
    id: i64,
    signature: String,
    text: String,
    cacheable: bool,
}

/// An indexed chunk with the text the encoder sees and its content signature.
struct ScannedChunk {
    id: i64,
    sha: String,
    revision: i64,
    text: String,
    signature: String,
}

/// Every chunk of an indexed source in id order, with its embedding text and signature.
fn scan_chunks(c: &Connection, mut each: impl FnMut(ScannedChunk)) -> Result<()> {
    let mut s = c.prepare("SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' ORDER BY c.id")?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let (id, sha, revision, heading, text): (i64, String, i64, String, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let text = chunk_text(&heading, &text);
        let signature = chunk_signature(&text);
        each(ScannedChunk {
            id,
            sha,
            revision,
            text,
            signature,
        });
    }
    Ok(())
}

fn personal_chunk_set(c: &Connection) -> Result<HashSet<i64>> {
    let has_memories: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memories')",
        [],
        |r| r.get(0),
    )?;
    if !has_memories {
        return Ok(HashSet::new());
    }
    crate::store::personal_chunk_ids(c)
}

/// Verify model artifact SHA-256 hashes against `manifest.json` without allocating an encoder session (#77).
fn verify_model_files(model: &Path, manifest_json: &str) -> Result<()> {
    let parsed = ManifestView::parse(manifest_json)?;
    let runtime = parsed.runtime();
    if runtime == "llama.cpp" {
        if cfg!(not(feature = "llama")) {
            bail!("this build has no llama.cpp support; rebuild with --features llama");
        }
    } else if runtime != "onnx" {
        bail!("unsupported embedding runtime: {runtime}");
    }
    for name in crate::encoder::files(runtime) {
        let path = model.join(name);
        let expected = parsed
            .file_hash(name)
            .filter(|s| !s.is_empty())
            .context("manifest lists no hash for a model file")?;
        crate::encoder::verify_file_hash(&path, expected, name)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_model_writes(
    tx: &Connection,
    identity: &str,
    manifest: &str,
    helper: &str,
    dim: usize,
    need_model_reset: bool,
    sig_updates: &[(i64, String)],
    reused_copies: &[(i64, String, Vec<u8>)],
) -> Result<()> {
    if need_model_reset {
        // New model or a changed recipe: nothing stored under this identity can be trusted.
        tx.execute("DELETE FROM embeddings WHERE model=?1", [identity])?;
        tx.execute(
            "INSERT OR REPLACE INTO embedding_models VALUES(?1,?2,?3,?4)",
            params![identity, manifest, helper, dim as i64],
        )?;
    }
    if !sig_updates.is_empty() {
        let mut stmt = tx.prepare_cached(
            "UPDATE embeddings SET signature=?1 WHERE model=?2 AND kind='chunk' AND id=?3",
        )?;
        for (id, signature) in sig_updates {
            stmt.execute(params![signature, identity, id])?;
        }
    }
    if !reused_copies.is_empty() {
        let mut stmt =
            tx.prepare_cached("INSERT OR REPLACE INTO embeddings VALUES(?1,'chunk',?2,?3,?4)")?;
        for (id, signature, vector) in reused_copies {
            stmt.execute(params![identity, id, signature, vector])?;
        }
    }
    Ok(())
}

fn apply_removals(tx: &Connection, identity: &str, removals: &[(String, i64)]) -> Result<()> {
    if !removals.is_empty() {
        let mut stmt =
            tx.prepare_cached("DELETE FROM embeddings WHERE model=?1 AND kind=?2 AND id=?3")?;
        for (kind, id) in removals {
            stmt.execute(params![identity, kind, id])?;
        }
    }
    Ok(())
}

fn rebuild_batches(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
) -> Result<Value> {
    rebuild_batches_with_encoder(
        c,
        models,
        cache_target,
        keep_going,
        max_batches,
        &mut encode,
    )
}

type EncodeFn<'a> = &'a mut dyn FnMut(&Path, &[String], &str) -> Result<Encoded>;

/// `?,?,...` with `n` placeholders, for an `IN (...)` list.
fn in_placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

/// The shortlist vector lookup for `n` ids: parameters are `model`, `kind`, then the `n` ids.
fn prepare_shortlist(c: &Connection, n: usize) -> Result<rusqlite::CachedStatement<'_>> {
    Ok(c.prepare_cached(&format!(
        "SELECT id,signature,vector FROM embeddings WHERE model=?1 AND kind=?2 AND id IN ({})",
        in_placeholders(n)
    ))?)
}

fn fetch_chunk_vectors_by_ids(
    c: &Connection,
    identity: &str,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<u8>>> {
    let mut out = HashMap::with_capacity(ids.len());
    for batch in ids.chunks(250) {
        let sql = format!(
            "SELECT id,vector FROM embeddings WHERE model=?1 AND kind='chunk' AND id IN ({})",
            in_placeholders(batch.len())
        );
        let mut s = c.prepare(&sql)?;
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + batch.len());
        params_vec.push(&identity);
        for id in batch {
            params_vec.push(id);
        }
        let mut rows = s.query(rusqlite::params_from_iter(params_vec))?;
        while let Some(r) = rows.next()? {
            out.insert(r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?);
        }
    }
    Ok(out)
}

fn rebuild_batches_with_encoder(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
    encode_fn: EncodeFn<'_>,
) -> Result<Value> {
    if models.is_empty() || models.len() > MAX_MODELS {
        bail!("give 1 to {MAX_MODELS} --model directories");
    }
    let helper = helper_hash()?;
    let db_path = c.path().unwrap_or("").to_string();
    let db_encrypted = crate::store::is_encrypted_conn(c);
    let personal_ids = personal_chunk_set(c)?;
    let mut owned_cache: Option<Option<crate::embed_cache::EmbedCache>> = None;
    let mut batches = 0usize;
    let mut report = Vec::new();
    let mut embedded_total = 0usize;
    let mut cache_hits_total = 0usize;
    let mut cache_misses_total = 0usize;
    let mut dimensions = Vec::new();
    // The chunk rows, texts and signatures do not depend on the model: read and hash them once for all of them.
    let scanned: Option<Vec<ScannedChunk>> = if models.len() > 1 {
        let mut all = Vec::new();
        scan_chunks(c, |ch| all.push(ch))?;
        Some(all)
    } else {
        None
    };
    for model in models {
        let (identity, manifest) = identity(model)?;
        let dim = ManifestView::parse(&manifest)?
            .dimension()
            .filter(|&d| (1..=4096).contains(&d))
            .context("manifest lists no valid dimension")? as usize;
        dimensions.push(dim);
        let stored: Option<String> = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity=?1",
                [&identity],
                |r| r.get(0),
            )
            .optional()?;
        let need_model_reset = stored.as_deref() != Some(helper.as_str());
        // Kind as in `Matrix::keys`: 0 = chunk, 1 = record.
        let mut have: HashMap<(u8, i64), Arc<str>> = HashMap::new();
        // Map text signature -> donor chunk id without reading every vector blob into RAM up front (#208).
        let mut sig_to_id: HashMap<Arc<str>, i64> = HashMap::new();
        if !need_model_reset {
            let mut s = c.prepare("SELECT kind,id,signature FROM embeddings WHERE model=?1")?;
            for row in s.query_map([&identity], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
                let (kind, id, signature): (String, i64, String) = row?;
                let sig: Arc<str> = Arc::from(signature);
                if kind == "chunk" {
                    sig_to_id.entry(Arc::clone(&sig)).or_insert(id);
                }
                have.insert((u8::from(kind == "record"), id), sig);
            }
        }
        let total = c.query_row::<i64, _, _>(
            "SELECT (SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed')+(SELECT count(*) FROM records)",
            [],
            |r| r.get(0),
        )? as usize;
        let mut live: HashSet<(u8, i64)> = HashSet::new();
        let (mut embedded, mut reused, mut truncated) = (0usize, 0usize, 0usize);
        let (mut cache_hits, mut cache_misses) = (0usize, 0usize);
        let mut sig_updates: Vec<(i64, String)> = Vec::new();
        let mut reused_donors: Vec<(i64, String, i64)> = Vec::new();
        let mut reused_copies: Vec<(i64, String, Vec<u8>)> = Vec::new();
        let mut unmatched_chunks: Vec<(i64, String, String, bool)> = Vec::new();
        {
            let mut classify =
                |id: i64, sha: &str, revision: i64, text: Cow<'_, str>, signature: Cow<'_, str>| {
                    live.insert((0, id));
                    let current = have.get(&(0, id)).map(|s| s.as_ref());
                    if current == Some(signature.as_ref()) {
                        reused += 1;
                    } else if current
                        .is_some_and(|c| c == old_chunk_signature(sha, revision, &text))
                    {
                        sig_updates.push((id, signature.into_owned()));
                        reused += 1;
                    } else if let Some(&donor_id) = sig_to_id.get(signature.as_ref()) {
                        reused_donors.push((id, signature.into_owned(), donor_id));
                        reused += 1;
                    } else {
                        let cacheable = !db_encrypted && !personal_ids.contains(&id);
                        unmatched_chunks.push((
                            id,
                            signature.into_owned(),
                            text.into_owned(),
                            cacheable,
                        ));
                    }
                };
            if let Some(scanned) = &scanned {
                // Several models: the rows, their text and signatures were computed once above.
                for ch in scanned {
                    classify(
                        ch.id,
                        &ch.sha,
                        ch.revision,
                        Cow::Borrowed(&ch.text),
                        Cow::Borrowed(&ch.signature),
                    );
                }
            } else {
                // One model: stream the rows, so a warm corpus never sits in memory.
                scan_chunks(c, |ch| {
                    classify(
                        ch.id,
                        &ch.sha,
                        ch.revision,
                        Cow::Owned(ch.text),
                        Cow::Owned(ch.signature),
                    )
                })?;
            }
        }
        drop(sig_to_id);
        if !reused_donors.is_empty() {
            let mut donor_ids: Vec<i64> = reused_donors.iter().map(|(_, _, d)| *d).collect();
            donor_ids.sort_unstable();
            donor_ids.dedup();
            let vectors = fetch_chunk_vectors_by_ids(c, &identity, &donor_ids)?;
            for (id, signature, donor_id) in reused_donors {
                if let Some(vector) = vectors.get(&donor_id) {
                    reused_copies.push((id, signature, vector.clone()));
                } else {
                    anyhow::bail!("missing reused embedding vector for chunk {donor_id}");
                }
            }
        }
        let has_cacheable = unmatched_chunks.iter().any(|(_, _, _, ok)| *ok);
        let active_cache: Option<&crate::embed_cache::EmbedCache> = if has_cacheable {
            match cache_target {
                CacheTarget::Default => owned_cache
                    .get_or_insert_with(crate::embed_cache::EmbedCache::open_default)
                    .as_ref(),
                CacheTarget::StateDir(dir) => owned_cache
                    .get_or_insert_with(|| crate::embed_cache::EmbedCache::open_in_state(dir))
                    .as_ref(),
                #[cfg(test)]
                CacheTarget::Explicit(cache) => Some(cache),
            }
        } else {
            None
        };
        let mut pending: Vec<PendingEntry> = Vec::new();
        if let Some(cache) = active_cache {
            let lookup_keys: Vec<&str> = unmatched_chunks
                .iter()
                .filter(|(_, _, _, ok)| *ok)
                .map(|(_, sig, _, _)| sig.as_str())
                .collect();
            let lookup = cache.get_batch(&identity, &helper, dim, &lookup_keys);
            for (id, signature, text, cacheable) in unmatched_chunks {
                if cacheable && let Some(vector) = lookup.hits.get(&signature) {
                    reused_copies.push((id, signature, vector.clone()));
                    reused += 1;
                    cache_hits += 1;
                } else {
                    if cacheable {
                        cache_misses += 1;
                    }
                    pending.push(PendingEntry {
                        kind: "chunk".into(),
                        id,
                        signature,
                        text,
                        cacheable,
                    });
                }
            }
        } else {
            for (id, signature, text, _) in unmatched_chunks {
                pending.push(PendingEntry {
                    kind: "chunk".into(),
                    id,
                    signature,
                    text,
                    cacheable: false,
                });
            }
        }
        {
            let mut s =
                c.prepare("SELECT id,payload_sha256,revision,payload FROM records ORDER BY id")?;
            let mut rows = s.query([])?;
            while let Some(r) = rows.next()? {
                let (id, sha, revision, payload): (i64, String, i64, String) =
                    (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
                let signature = format!("{sha}:{revision}");
                live.insert((1, id));
                if have.get(&(1, id)).map(|s| s.as_ref()) == Some(signature.as_str()) {
                    reused += 1;
                } else {
                    pending.push(PendingEntry {
                        kind: "record".into(),
                        id,
                        signature,
                        text: record_text(&payload)?,
                        cacheable: false,
                    });
                }
            }
        }
        let removals: Vec<(String, i64)> = have
            .keys()
            .filter(|k| !live.contains(*k))
            .map(|&(k, id)| ((if k == 1 { "record" } else { "chunk" }).to_string(), id))
            .collect();
        let mut header_written =
            !need_model_reset && sig_updates.is_empty() && reused_copies.is_empty();
        if pending.is_empty() {
            if cache_hits == 0 {
                // Verify the model files against the manifest even when nothing needs embedding; when chunks are pending,
                // batch 0 verifies the model on the passage path without opening an unused query session (#669).
                let probe = encode_fn(model, &["verify".to_string()], "query")?;
                check_identity(&identity, &probe)?;
            } else {
                // Every needed vector came from the global content-addressed cache: verify model artifact hashes
                // against the manifest without allocating an encoder session or running inference (#77).
                verify_model_files(model, &manifest)?;
            }
            let fp = rebuild_fingerprint(c, &identity)?;
            let state_clean = is_embedding_state_clean(c, &identity, &helper, &fp);
            let query_only: bool = c
                .pragma_query_value(None, "query_only", |r| r.get(0))
                .unwrap_or(false);
            if !header_written || !removals.is_empty() || (!state_clean && !query_only) {
                write_tx(c, |tx| {
                    if !header_written {
                        apply_model_writes(
                            tx,
                            &identity,
                            &manifest,
                            &helper,
                            dim,
                            need_model_reset,
                            &sig_updates,
                            &reused_copies,
                        )?;
                    }
                    apply_removals(tx, &identity, &removals)?;
                    save_clean_embedding_state(tx, &identity, &helper)?;
                    Ok(())
                })?;
                invalidate_needs_rebuild_clean(&db_path, &identity);
            }
            record_needs_rebuild_clean(c, &db_path, &identity);
            if cache_hits > 0 {
                let _ = keep_going(total, total);
            }
            embedded_total += embedded;
            cache_hits_total += cache_hits;
            cache_misses_total += cache_misses;
            report.push(json!({"model_sha256":identity,"embedded":embedded,"reused":reused,"cache_hits":cache_hits,"cache_misses":cache_misses,"removed":removals.len(),"truncated_at_limit":truncated}));
            continue;
        }
        let first = total.saturating_sub(pending.len()); // entries already done, so a resumed run starts at its real n
        if !keep_going(first, total) {
            if !header_written {
                if cache_hits > 0 {
                    verify_model_files(model, &manifest)?;
                }
                write_tx(c, |tx| {
                    apply_model_writes(
                        tx,
                        &identity,
                        &manifest,
                        &helper,
                        dim,
                        need_model_reset,
                        &sig_updates,
                        &reused_copies,
                    )
                })?;
            }
            mark_dirty_embedding_state(c, &db_path, &identity)?;
            cache_hits_total += cache_hits;
            cache_misses_total += cache_misses;
            return Ok(
                json!({"paused":true,"embedded":embedded_total,"cache_hits":cache_hits_total,"cache_misses":cache_misses_total,"models":report,"dimension":dimensions[0],"dimensions":dimensions,"storage":"int8","derived_only":true}),
            );
        }
        for (n, batch) in pending.chunks(BATCH).enumerate() {
            if batches >= max_batches {
                mark_dirty_embedding_state(c, &db_path, &identity)?;
                bail!("stopped after {batches} batches");
            }
            let texts: Vec<String> = batch.iter().map(|b| b.text.clone()).collect();
            let encoded = encode_fn(model, &texts, "passage")?;
            check_identity(&identity, &encoded)?;
            truncated += encoded.truncated_at_limit;
            // One buffer of `rows * (4 + dim)` bytes; `blobs` slices it per row.
            let mut quantized: Vec<u8> =
                Vec::with_capacity(encoded.vectors.len() * (4 + encoded.vectors.dim()));
            for v in encoded.vectors.rows() {
                quantize_into(v, &mut quantized);
            }
            let blobs: Vec<&[u8]> = quantized.chunks_exact(4 + encoded.vectors.dim()).collect();
            write_tx(c, |tx| {
                if !header_written {
                    apply_model_writes(
                        tx,
                        &identity,
                        &manifest,
                        &helper,
                        dim,
                        need_model_reset,
                        &sig_updates,
                        &reused_copies,
                    )?;
                }
                let mut stmt =
                    tx.prepare_cached("INSERT OR REPLACE INTO embeddings VALUES(?1,?2,?3,?4,?5)")?;
                for (entry, blob) in batch.iter().zip(&blobs) {
                    stmt.execute(params![
                        identity,
                        entry.kind,
                        entry.id,
                        entry.signature,
                        blob
                    ])?;
                }
                Ok(())
            })?;
            if let Some(cache) = active_cache {
                let to_cache: Vec<(&str, &[u8])> = batch
                    .iter()
                    .zip(&blobs)
                    .filter(|(entry, _)| entry.cacheable && entry.kind == "chunk")
                    .map(|(entry, blob)| (entry.signature.as_str(), *blob))
                    .collect();
                if !to_cache.is_empty() {
                    let _ = cache.put_batch(&identity, &helper, dim, &to_cache);
                }
            }
            header_written = true;
            embedded += batch.len();
            batches += 1;
            let done = first + n * BATCH + batch.len();
            if !keep_going(done, total) && done < total {
                mark_dirty_embedding_state(c, &db_path, &identity)?;
                embedded_total += embedded;
                cache_hits_total += cache_hits;
                cache_misses_total += cache_misses;
                report.push(json!({"model_sha256":identity,"embedded":embedded,"reused":reused,"cache_hits":cache_hits,"cache_misses":cache_misses,"removed":0,"truncated_at_limit":truncated}));
                return Ok(
                    json!({"paused":true,"embedded":embedded_total,"cache_hits":cache_hits_total,"cache_misses":cache_misses_total,"models":report,"dimension":dimensions[0],"dimensions":dimensions,"storage":"int8","derived_only":true}),
                );
            }
        }
        write_tx(c, |tx| {
            apply_removals(tx, &identity, &removals)?;
            save_clean_embedding_state(tx, &identity, &helper)?;
            Ok(())
        })?;
        record_needs_rebuild_clean(c, &db_path, &identity);
        embedded_total += embedded;
        cache_hits_total += cache_hits;
        cache_misses_total += cache_misses;
        report.push(json!({"model_sha256":identity,"embedded":embedded,"reused":reused,"cache_hits":cache_hits,"cache_misses":cache_misses,"removed":removals.len(),"truncated_at_limit":truncated}));
    }
    Ok(
        json!({"embedded":embedded_total,"cache_hits":cache_hits_total,"cache_misses":cache_misses_total,"models":report,"dimension":dimensions[0],"dimensions":dimensions,"storage":"int8","derived_only":true}),
    )
}

// ------------------------------------------------------------------ dense scores
/// The blended dense score of every entry that has a current vector in every model: per model the cosines are z-scored over those
/// entries, then averaged. `z` is NaN where an entry has no usable vector (missing from a model, other signature, filtered out).
/// Keys are sorted, so a lookup is a binary search and a query never builds a hash map over the corpus.
enum DenseMeta {
    Matrix(Arc<Matrix>),
    Owned(Box<OwnedMeta>),
}
/// The shortlist's keys (sorted) and the signature each matched row had in the first model (empty when unmatched).
struct OwnedMeta {
    keys: Vec<(u8, i64)>,
    sigs: Vec<Box<str>>,
}
impl DenseMeta {
    fn keys(&self) -> &[(u8, i64)] {
        match self {
            DenseMeta::Matrix(m) => &m.keys,
            DenseMeta::Owned(o) => &o.keys,
        }
    }
    fn sig(&self, i: usize) -> &str {
        match self {
            DenseMeta::Matrix(m) => &m.sigs[i],
            DenseMeta::Owned(o) => &o.sigs[i],
        }
    }
}

struct Dense {
    meta: DenseMeta,
    z: Vec<f64>,
    /// Mean raw cosine similarity across models (NaN when invalid), used for optional relevance floors (#356).
    cos: Vec<f64>,
}
impl Dense {
    #[allow(dead_code)]
    fn blend(meta: DenseMeta, cos: Vec<Vec<f32>>) -> Dense {
        let equal = vec![1.0 / cos.len().max(1) as f64; cos.len()];
        Self::blend_weighted(meta, cos, &equal)
    }

    /// Blend per-model cosines using `z_weights` for standardized ranking while keeping `Dense::cos`
    /// as the unweighted cross-model mean so configured cosine floors stay calibrated (#398).
    fn blend_weighted(meta: DenseMeta, cos: Vec<Vec<f32>>, z_weights: &[f64]) -> Dense {
        let len = meta.keys().len();
        let mut z = vec![0.0; len];
        let mut mean_cos = vec![0.0; len];
        let inv_models = 1.0 / cos.len().max(1) as f64;
        for (mi, per_model) in cos.iter().enumerate() {
            let w = z_weights.get(mi).copied().unwrap_or(inv_models);
            if w == 0.0 {
                for ((zi, ci), &c) in z.iter_mut().zip(&mut mean_cos).zip(per_model) {
                    if c.is_nan() {
                        *zi = f64::NAN;
                    }
                    *ci += c as f64 * inv_models; // NaN stays NaN
                }
                continue;
            }
            // Two-pass mean/variance avoids allocating an up-to-SCAN_LIMIT Vec<f64> per model per query (#355).
            let (mut count, mut sum) = (0usize, 0.0f64);
            for &c in per_model {
                if !c.is_nan() {
                    count += 1;
                    sum += c as f64;
                }
            }
            let n = count.max(1) as f64;
            let mean = sum / n;
            let mut var_sum = 0.0f64;
            for &c in per_model {
                if !c.is_nan() {
                    let d = c as f64 - mean;
                    var_sum += d * d;
                }
            }
            let var = var_sum / n;
            let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
            for ((zi, ci), &c) in z.iter_mut().zip(&mut mean_cos).zip(per_model) {
                *zi += (c as f64 - mean) / sd * w; // NaN stays NaN
                *ci += c as f64 * inv_models; // NaN stays NaN
            }
        }
        Dense {
            meta,
            z,
            cos: mean_cos,
        }
    }
    /// Exact: score every stored vector of every model (eligible entries only).
    /// With `verified`, only entries that are live and whose vector matches their text are scored; the other models must then
    /// carry the same signature, so they match the text too.
    #[allow(dead_code)]
    fn scan(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
    ) -> Dense {
        Self::scan_with_dot(mats, qvecs, verified, keep, dot_kernel())
    }

    fn scan_weighted(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        z_weights: &[f64],
    ) -> Dense {
        Self::scan_with_options_weighted(
            mats,
            qvecs,
            verified,
            keep,
            dot_kernel(),
            PARALLEL_SCAN_THRESHOLD,
            PARALLEL_SCAN_MAX_THREADS,
            Some(z_weights),
        )
    }

    #[allow(dead_code)]
    fn scan_with_dot(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        dot: fn(&[i8], &[i8]) -> i32,
    ) -> Dense {
        Self::scan_with_options(
            mats,
            qvecs,
            verified,
            keep,
            dot,
            PARALLEL_SCAN_THRESHOLD,
            PARALLEL_SCAN_MAX_THREADS,
        )
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    fn scan_with_options(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        dot: fn(&[i8], &[i8]) -> i32,
        parallel_threshold: usize,
        max_threads: usize,
    ) -> Dense {
        Self::scan_with_options_weighted(
            mats,
            qvecs,
            verified,
            keep,
            dot,
            parallel_threshold,
            max_threads,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_with_options_weighted(
        mats: &[Arc<Matrix>],
        qvecs: &[Vec<f64>],
        verified: Option<&Verified>,
        keep: impl Fn(&str, i64) -> bool,
        dot: fn(&[i8], &[i8]) -> i32,
        parallel_threshold: usize,
        max_threads: usize,
        z_weights: Option<&[f64]>,
    ) -> Dense {
        let m0 = &mats[0];
        let n = m0.keys.len();
        let mut cos: Vec<Vec<f32>> = Vec::with_capacity(mats.len());
        let mut valid: Vec<bool> = m0
            .keys
            .iter()
            .enumerate()
            .map(|(i, (kind, id))| {
                verified.is_none_or(|v| v.current[i])
                    && keep(if *kind == 1 { "record" } else { "chunk" }, *id)
            })
            .collect();
        let threads = if n >= parallel_threshold && max_threads > 1 {
            std::thread::available_parallelism()
                .map_or(1, |p| p.get())
                .min(max_threads)
                .min(n)
        } else {
            1
        };
        for (mi, (m, qv)) in mats.iter().zip(qvecs).enumerate() {
            let (qi, q_scale) = quantize_query(qv);
            let mut v = vec![f32::NAN; n];
            // Sorted unique keys fast-path: O(1) cursor on aligned/shifted layouts, galloping fallback for gaps,
            // and binary_search fallback if an out-of-order synthetic matrix is passed in tests (#206).
            let cursor_mode = mi > 0
                && m0.keys.windows(2).all(|w| w[0] < w[1])
                && m.keys.windows(2).all(|w| w[0] < w[1]);
            let score_range = |start: usize, v_chunk: &mut [f32], valid_chunk: &mut [bool]| {
                let mut cursor: Option<usize> = None;
                for (offset, (out, ok)) in
                    v_chunk.iter_mut().zip(valid_chunk.iter_mut()).enumerate()
                {
                    if !*ok {
                        continue;
                    }
                    let i = start + offset;
                    let j = if mi == 0 {
                        Some(i)
                    } else if cursor_mode {
                        let key = m0.keys[i];
                        let pos = match cursor {
                            Some(c) if m.keys.get(c) == Some(&key) => c,
                            _ if m.keys.get(i) == Some(&key) => i,
                            Some(mut c) => {
                                let mut steps = 0usize;
                                while c < m.keys.len() && m.keys[c] < key && steps < 8 {
                                    c += 1;
                                    steps += 1;
                                }
                                if c < m.keys.len() && m.keys[c] < key {
                                    c + m.keys[c..].partition_point(|k| *k < key)
                                } else {
                                    c
                                }
                            }
                            None => m.keys.partition_point(|k| *k < key),
                        };
                        if m.keys.get(pos) == Some(&key) {
                            cursor = Some(pos + 1);
                            Some(pos)
                        } else {
                            cursor = Some(pos);
                            None
                        }
                    } else {
                        m.keys.binary_search(&m0.keys[i]).ok()
                    };
                    match j {
                        Some(j) if m.sigs[j] == m0.sigs[i] => {
                            let row = &m.q[j * m.dim..(j + 1) * m.dim];
                            *out = (dot(row, &qi) as f32) * (m.scale[j] * q_scale);
                        }
                        _ => *ok = false,
                    }
                }
            };
            if threads > 1 {
                let chunk_size = n.div_ceil(threads);
                std::thread::scope(|s| {
                    let mut v_chunks = v.chunks_mut(chunk_size);
                    let mut valid_chunks = valid.chunks_mut(chunk_size);
                    let first_v = v_chunks.next();
                    let first_valid = valid_chunks.next();
                    let mut start = chunk_size;
                    for (vc, okc) in v_chunks.zip(valid_chunks) {
                        let chunk_start = start;
                        start += vc.len();
                        s.spawn(move || score_range(chunk_start, vc, okc));
                    }
                    if let (Some(vc), Some(okc)) = (first_v, first_valid) {
                        score_range(0, vc, okc);
                    }
                });
            } else {
                score_range(0, &mut v, &mut valid);
            }
            cos.push(v);
        }
        for v in &mut cos {
            for (c, ok) in v.iter_mut().zip(&valid) {
                if !ok {
                    *c = f32::NAN;
                }
            }
        }
        match z_weights {
            Some(w) => Dense::blend_weighted(DenseMeta::Matrix(Arc::clone(m0)), cos, w),
            None => Dense::blend(DenseMeta::Matrix(Arc::clone(m0)), cos),
        }
    }
    /// Large corpora: only the lexical shortlist is scored, from vectors fetched in batched `IN (...)` queries (#207).
    #[allow(dead_code)]
    fn shortlist(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[Vec<f64>],
        lex: &HashMap<(u8, i64), f64>,
    ) -> Result<Dense> {
        let equal = vec![1.0 / recipes.len().max(1) as f64; recipes.len()];
        Self::shortlist_weighted(c, recipes, qvecs, lex, &equal)
    }

    fn shortlist_weighted(
        c: &Connection,
        recipes: &[(PathBuf, String, String)],
        qvecs: &[Vec<f64>],
        lex: &HashMap<(u8, i64), f64>,
        z_weights: &[f64],
    ) -> Result<Dense> {
        const SHORTLIST_BATCH: usize = 250;
        let mut keys: Vec<(u8, i64)> = lex.keys().cloned().collect();
        keys.sort();
        let mut sigs: Vec<Box<str>> = vec![Box::from(""); keys.len()];
        let mut cos: Vec<Vec<f32>> = vec![vec![f32::NAN; keys.len()]; recipes.len()];
        let mut ok = vec![true; keys.len()];
        let chunk_end = keys.partition_point(|&(k, _)| k == 0);
        let mut full_stmt: Option<rusqlite::CachedStatement<'_>> = None;
        for (mi, ((_, identity, _), qv)) in recipes.iter().zip(qvecs).enumerate() {
            let (qi, q_scale) = quantize_query(qv);
            for (kind_name, range) in [("chunk", 0..chunk_end), ("record", chunk_end..keys.len())] {
                let active: Vec<usize> = range.filter(|&i| ok[i]).collect();
                for batch in active.chunks(SHORTLIST_BATCH) {
                    let mut matched = vec![false; batch.len()];
                    let mut process_row = |id: i64, sig: &str, blob: &[u8]| -> Result<()> {
                        let Ok(pos) = batch.binary_search_by_key(&id, |&idx| keys[idx].1) else {
                            return Ok(());
                        };
                        let i = batch[pos];
                        if mi != 0 && *sigs[i] != *sig {
                            ok[i] = false;
                            return Ok(());
                        }
                        let scale = check_blob(blob)?;
                        if blob.len() != 4 + qi.len() {
                            bail!("query vector has the wrong dimension");
                        }
                        if mi == 0 {
                            sigs[i] = sig.into();
                        }
                        matched[pos] = true;
                        let dot = dot_i8(blob_i8(blob), &qi);
                        cos[mi][i] = (dot as f32) * (scale * q_scale);
                        Ok(())
                    };
                    let mut query_batch = |stmt: &mut rusqlite::CachedStatement<'_>| -> Result<()> {
                        let mut params_vec: Vec<&dyn rusqlite::ToSql> =
                            Vec::with_capacity(2 + batch.len());
                        params_vec.push(identity);
                        params_vec.push(&kind_name);
                        for &idx in batch {
                            params_vec.push(&keys[idx].1);
                        }
                        let mut rows = stmt.query(rusqlite::params_from_iter(params_vec))?;
                        while let Some(r) = rows.next()? {
                            process_row(
                                r.get(0)?,
                                r.get_ref(1)?.as_str()?,
                                r.get_ref(2)?.as_blob()?,
                            )?;
                        }
                        Ok(())
                    };
                    if batch.len() == SHORTLIST_BATCH {
                        let stmt = match full_stmt.as_mut() {
                            Some(s) => s,
                            None => full_stmt.insert(prepare_shortlist(c, SHORTLIST_BATCH)?),
                        };
                        query_batch(stmt)?;
                    } else {
                        query_batch(&mut prepare_shortlist(c, batch.len())?)?;
                    }
                    for (pos, &idx) in batch.iter().enumerate() {
                        if !matched[pos] {
                            ok[idx] = false;
                        }
                    }
                }
            }
        }
        for v in &mut cos {
            for (c, good) in v.iter_mut().zip(&ok) {
                if !good {
                    *c = f32::NAN;
                }
            }
        }
        Ok(Dense::blend_weighted(
            DenseMeta::Owned(Box::new(OwnedMeta { keys, sigs })),
            cos,
            z_weights,
        ))
    }
    fn get(&self, key: &(u8, i64)) -> Option<(f64, f64, &str)> {
        let i = self.meta.keys().binary_search(key).ok()?;
        (!self.z[i].is_nan()).then(|| (self.z[i], self.cos[i], self.meta.sig(i)))
    }
    /// The `n` best keys by blended score (ties by key).
    fn top(&self, n: usize) -> Vec<(u8, i64)> {
        let keys = self.meta.keys();
        let mut idx: Vec<usize> = (0..keys.len()).filter(|i| !self.z[*i].is_nan()).collect();
        let cmp = |a: &usize, b: &usize| {
            self.z[*b]
                .total_cmp(&self.z[*a])
                .then(keys[*a].cmp(&keys[*b]))
        };
        if idx.len() > n {
            idx.select_nth_unstable_by(n, cmp);
            idx.truncate(n);
        }
        idx.sort_by(cmp);
        idx.into_iter().map(|i| keys[i]).collect()
    }
}

// ------------------------------------------------------------------ fusion
#[derive(Debug, Clone)]
struct Cand {
    kind: u8, // 0 chunk, 1 record
    id: i64,
    lex: Option<f64>,
    dense: Option<f64>, // blended z-score over the shortlist, None when any model has no current vector
    dense_cos: Option<f64>, // mean raw cosine across models, None when any model has no current vector
}
fn zscore_stats<I>(len: usize, values: impl Fn() -> I) -> (f64, f64)
where
    I: Iterator<Item = f64>,
{
    if len == 0 {
        return (0.0, 1.0);
    }
    let n = len as f64;
    let mean = values().sum::<f64>() / n;
    let var = values()
        .map(|x| {
            let d = x - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
    (mean, sd)
}
#[cfg(test)]
fn zscore(values: &[f64]) -> Vec<f64> {
    if values.is_empty() {
        return vec![];
    }
    let (mean, sd) = zscore_stats(values.len(), || values.iter().copied());
    values.iter().map(|x| (x - mean) / sd).collect()
}
/// Keep the `n` first entries of `v` under `cmp`, sorted: select the prefix in O(len), then sort only that prefix.
fn top_sorted<T>(v: &mut Vec<T>, n: usize, cmp: impl Fn(&T, &T) -> std::cmp::Ordering + Copy) {
    if n == 0 {
        v.clear();
    } else if v.len() > n {
        v.select_nth_unstable_by(n - 1, cmp);
        v.truncate(n);
    }
    v.sort_unstable_by(cmp);
}

/// Convex combination of z-scored BM25 and z-scored dense similarity over their own top `pool`, best first.
/// Without any lexical match the dense order decides; without any dense score the lexical order does.
fn fuse(cands: &[Cand], pool: usize, alpha: f64) -> Vec<(usize, f64)> {
    // The candidate index is the last tie-break, so the unstable select/sort below order exactly like the stable full sort did.
    let order = |a: &(usize, f64), b: &(usize, f64)| {
        b.1.total_cmp(&a.1)
            .then(cands[a.0].kind.cmp(&cands[b.0].kind))
            .then(cands[a.0].id.cmp(&cands[b.0].id))
            .then(a.0.cmp(&b.0))
    };
    let mut lex: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.lex.filter(|l| *l > 0.0).map(|l| (i, l)))
        .collect();
    let mut den: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.dense.map(|d| (i, d)))
        .collect();
    top_sorted(&mut lex, pool, order);
    top_sorted(&mut den, pool, order);
    if lex.is_empty() {
        return den;
    }
    if den.is_empty() {
        return lex;
    }
    // Zero-allocation z-score stats + direct-indexed buffer instead of 4 temporary Vec<f64> + HashMap (#355).
    let (mean_l, sd_l) = zscore_stats(lex.len(), || lex.iter().map(|x| x.1));
    let (mean_d, sd_d) = zscore_stats(den.len(), || den.iter().map(|x| x.1));
    let mut floor_l = f64::INFINITY;
    for &(_, v) in &lex {
        floor_l = floor_l.min((v - mean_l) / sd_l);
    }
    // No keyword hit sits one sd below the weakest hit, so a single or tied hit keeps an edge over candidates without the
    // words (#666).
    floor_l -= 1.0;
    let mut floor_d = f64::INFINITY;
    for &(_, v) in &den {
        floor_d = floor_d.min((v - mean_d) / sd_d);
    }
    floor_d -= 1e-9;

    let mut slots = vec![(false, floor_d, floor_l); cands.len()];
    for &(i, v) in &lex {
        slots[i].0 = true;
        slots[i].2 = (v - mean_l) / sd_l;
    }
    for &(i, v) in &den {
        slots[i].0 = true;
        slots[i].1 = (v - mean_d) / sd_d;
    }
    let mut out: Vec<(usize, f64)> = Vec::with_capacity(lex.len().max(den.len()));
    for (i, &(seen, d, l)) in slots.iter().enumerate() {
        if seen {
            out.push((i, alpha * d + (1.0 - alpha) * l));
        }
    }
    out.sort_by(order);
    out
}

/// A model directory with its identity and manifest, as `identity` reads them: `(directory, identity, manifest)`.
/// A request that searches several databases resolves its models once and passes them to each one (`embedded_among`,
/// `search_resolved`), instead of reading every model's manifest twice per database (#217).
pub type ResolvedModel = (PathBuf, String, String);

/// Read `model`'s identity now, refusing links as `identity` does.
pub fn resolve(model: &Path) -> Result<ResolvedModel> {
    let (identity, manifest) = identity(model)?;
    Ok((model.to_path_buf(), identity, manifest))
}

/// Whether this database holds vectors from the model with this identity.
fn holds_vectors(c: &Connection, identity: &str) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1)",
        [identity],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false) // a database without the embeddings table has no vectors
}

/// The model directories among `dirs` whose vectors this database holds (same manifest identity), at most three, in the given
/// order: what hybrid search uses when the caller names no model.
pub fn embedded_with(c: &Connection, dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    dirs.into_iter()
        .filter(|d| identity(d).is_ok_and(|(id, _)| holds_vectors(c, &id)))
        .take(MAX_MODELS)
        .collect()
}

/// `embedded_with` for models already resolved: the same models in the same order, without reading any file.
#[must_use]
pub fn embedded_among(c: &Connection, models: &[ResolvedModel]) -> Vec<ResolvedModel> {
    models
        .iter()
        .filter(|(_, id, _)| holds_vectors(c, id))
        .take(MAX_MODELS)
        .cloned()
        .collect()
}

// Sorted French stop words from MEM-35 for binary-search lookup without heap allocation (#398).
const FR_STOPS: &[&str] = &[
    "apres", "au", "aussi", "aux", "avant", "avec", "avoir", "car", "ce", "ces", "cette", "chez",
    "comme", "comment", "contre", "dans", "de", "depuis", "des", "donc", "dont", "du", "elle",
    "elles", "en", "entre", "est", "et", "etre", "fait", "il", "ils", "la", "le", "les", "leur",
    "leurs", "ma", "mais", "mes", "mon", "ne", "notre", "nous", "ou", "pas", "pendant", "peut",
    "plus", "pour", "pourquoi", "quand", "que", "quel", "quelle", "quelles", "quels", "qui", "sa",
    "sans", "se", "ses", "sont", "sous", "sur", "tous", "tout", "toute", "toutes", "tres", "un",
    "une", "vers", "votre", "vous",
];

// Sorted ASCII-unaccented German function words, vetted against EN benchmarks (#401).
const DE_STOPS: &[&str] = &[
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
const ES_STOPS: &[&str] = &[
    "algo", "algun", "alguno", "algunos", "aqui", "asi", "aunque", "bien", "cada", "como", "cual",
    "cuales", "cuando", "cuanto", "desde", "donde", "ella", "ellas", "ellos", "entonces", "entre",
    "esa", "esas", "ese", "esos", "esta", "estaba", "estan", "estas", "este", "esto", "estos",
    "fue", "fueron", "hace", "hacer", "hacia", "hasta", "hay", "los", "mas", "mientras", "mucho",
    "muy", "nada", "nadie", "nunca", "otro", "otros", "pero", "poco", "porque", "puede", "pueden",
    "quien", "quienes", "sino", "sobre", "somos", "sus", "tambien", "tengo", "tiene", "tienen",
    "toda", "todas", "todo", "todos", "una", "unas", "unos", "usted", "ustedes", "vamos",
];

// Sorted ASCII-unaccented Portuguese function words, vetted against EN benchmarks (#401).
const PT_STOPS: &[&str] = &[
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
fn has_non_latin_script(c: char) -> bool {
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
fn is_non_english_query(query: &str) -> bool {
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
fn is_english_only_model(manifest_json: &str) -> bool {
    let Some(v) = serde_json::from_str::<Value>(manifest_json).ok() else {
        return false;
    };
    if let Some(langs) = v.get("languages").and_then(Value::as_array)
        && !langs.is_empty()
        && langs
            .iter()
            .all(|x| x.as_str().is_some_and(|s| s.eq_ignore_ascii_case("en")))
    {
        return true;
    }
    if v.get("language")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("en"))
    {
        return true;
    }
    v.get("repository")
        .and_then(Value::as_str)
        .is_some_and(|repo| {
            repo.eq_ignore_ascii_case("Xenova/gte-small")
                || repo
                    .rsplit_once('/')
                    .is_some_and(|(_, name)| name.eq_ignore_ascii_case("gte-small"))
        })
}

/// Compute per-model z-score blend weights (#398): non-English queries gate out English-only
/// encoders when both multilingual and English-only models are present; English queries stay uniform.
#[must_use]
fn model_z_weights(recipes: &[ResolvedModel], query: &str) -> Vec<f64> {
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

fn check_request(q: &str, limit: usize, models: usize) -> Result<()> {
    if q.len() > 512 || q.trim().is_empty() || !(1..=20).contains(&limit) {
        bail!("query must be 1..512 bytes and limit 1..20");
    }
    if models == 0 || models > MAX_MODELS {
        bail!("give 1 to {MAX_MODELS} embedding models");
    }
    Ok(())
}

pub fn search(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    models: &[PathBuf],
) -> Result<Value> {
    check_request(q, limit, models.len())?;
    let models = models
        .iter()
        .map(|m| resolve(m))
        .collect::<Result<Vec<_>>>()?;
    search_resolved(c, q, limit, f, &models)
}

/// `search` with models resolved by the caller (`resolve`), so a request over many databases reads each model's files once.
/// The encoder still checks that the model it runs has the resolved identity, so a model replaced since fails the search.
pub fn search_resolved(
    c: &Connection,
    q: &str,
    limit: usize,
    f: &crate::records::Filters,
    recipes: &[ResolvedModel],
) -> Result<Value> {
    check_request(q, limit, recipes.len())?;
    let helper = helper_hash()?;
    for (_, identity, _) in recipes {
        let stored: String = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity=?1",
                [identity],
                |r| r.get(0),
            )
            .context("model not indexed; run rebuild-embeddings explicitly")?;
        if stored != helper {
            bail!("embedding recipe changed; run rebuild-embeddings");
        }
    }
    let structured = f.has_record_filters();
    let eligible = crate::records::eligible(c, f)?;
    // 1. lexical shortlist: chunks (Tantivy, FTS5 fallback) and structured records
    let expr = crate::store::match_expr(q);
    let visible = crate::store::public_chunk_filter(c, f.only.as_ref())?;
    let only = visible.as_ref().or(f.only.as_ref());
    let private = crate::store::personal_chunk_ids(c)?;
    let allowed = |id: &i64| only.is_none_or(|o| o.contains(id)) && !private.contains(id);
    let chunk_lex: Vec<(i64, f64)> = if structured {
        vec![]
    } else {
        crate::metrics::timed!(
            "search.keywords",
            crate::store::filtered_lexical_chunks(c, q, SHORTLIST, only, Some(&private))
        )?
    };
    let record_lex = crate::records::lexical_hits(c, &expr, POOL, f)?;
    let mut lex: HashMap<(u8, i64), f64> = HashMap::new();
    for (id, s) in &chunk_lex {
        lex.insert((0, *id), *s);
    }
    for (id, s) in &record_lex {
        lex.insert((1, *id), *s);
    }
    // 2. query vectors, one per model (resident helpers; multiple cache misses encode in parallel)
    let qvecs = query_vectors(recipes, q)?;
    // 3. dense scores from the stored int8 vectors. Up to SCAN_LIMIT entries every vector is scored (exact, finds paraphrases and
    //    other-language matches that share no word with the query); beyond that only the lexical shortlist is re-scored.
    let exceeds_limit: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1 LIMIT 1 OFFSET ?2)",
        params![&recipes[0].1, scan_limit() as i64],
        |r| r.get(0),
    )?;
    let scan = !exceeds_limit;
    let keep = |kind: &str, id: i64| match kind {
        "record" => eligible.as_ref().is_none_or(|ids| ids.contains(&id)),
        _ => !structured && allowed(&id),
    };
    let z_weights = model_z_weights(recipes, q);
    let (dense, verified) = crate::metrics::timed!(
        "search.vectors",
        (|| -> Result<_> {
            Ok(if scan {
                let snapshot = read_snapshot(c)?;
                let c = snapshot.as_deref().unwrap_or(c);
                let mut mats = Vec::with_capacity(recipes.len());
                let mut fp0 = None;
                for (idx, (_, identity, _)) in recipes.iter().enumerate() {
                    let (m, fp) = matrix_with_fp(c, identity)?;
                    if idx == 0 {
                        fp0 = Some(fp);
                    }
                    mats.push(m);
                }
                if mats
                    .iter()
                    .zip(&qvecs)
                    .any(|(m, qv)| !m.keys.is_empty() && m.dim != qv.len())
                {
                    bail!("stored vectors do not match the model's width; rebuild embeddings");
                }
                // Liveness and signatures are checked once per corpus state, not per candidate per search (#670).
                let v = verified_with_fp(c, &recipes[0].1, &mats[0], fp0)?;
                let dense = Dense::scan_weighted(
                    &mats,
                    &qvecs,
                    Some(&v),
                    |kind, id| keep(kind, id),
                    &z_weights,
                );
                (dense, Some(v))
            } else {
                (
                    Dense::shortlist_weighted(c, recipes, &qvecs, &lex, &z_weights)?,
                    None,
                )
            })
        })()
    )?;
    // 4. candidates: the lexical shortlist plus the best dense entries, each checked against the live source and its signature
    // Only the best lexical entries can reach the fusion (it keeps the top POOL by score); twice that many are checked so that
    // entries dropped as stale or deleted are replaced by the next ones. Validating the whole shortlist cost one query and one hash each.
    let mut lex_order: Vec<((u8, i64), f64)> = lex.iter().map(|(k, v)| (*k, *v)).collect();
    lex_order.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut wanted: Vec<(u8, i64)> = lex_order.iter().take(2 * POOL).map(|(k, _)| *k).collect();
    wanted.extend(dense.top(POOL));
    wanted.sort();
    wanted.dedup();
    let mut cands: Vec<Cand> = Vec::new();
    let public = crate::store::public_chunk_sql();
    let mut with_vectors = 0usize;
    // Validate all shortlist entries in bounded queries and retain chunk columns for winner construction.
    let chunk_ids: Vec<i64> = wanted
        .iter()
        .filter(|(kind, _)| *kind == 0)
        .map(|(_, id)| *id)
        .collect();
    let mut candidate_hits = HashMap::with_capacity(chunk_ids.len());
    let mut stale_vectors = HashSet::new();
    for batch in chunk_ids.chunks(250) {
        let placeholders = std::iter::repeat_n("?", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = c.prepare(&format!(
            "{} WHERE c.id IN ({placeholders}) AND s.status='indexed' AND {public}",
            crate::store::HIT
        ))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(batch.iter()))?;
        while let Some(row) = rows.next()? {
            let hit = crate::store::HitFields::from_row(row)?;
            if verified
                .as_ref()
                .is_some_and(|v| !v.chunks.contains(&hit.id))
            {
                continue;
            }
            if verified.is_none()
                && let Some((_, _, sig)) = dense.get(&(0, hit.id))
            {
                let text = chunk_text(&hit.heading, &hit.text);
                if chunk_signature(&text) != sig
                    && old_chunk_signature(&hit.sha, hit.revision, &text) != sig
                {
                    stale_vectors.insert((0, hit.id));
                }
            }
            candidate_hits.insert(hit.id, hit);
        }
    }
    let record_ids: Vec<i64> = wanted
        .iter()
        .filter(|(kind, _)| *kind == 1)
        .map(|(_, id)| *id)
        .collect();
    let mut live_records = HashSet::with_capacity(record_ids.len());
    for batch in record_ids.chunks(250) {
        let placeholders = std::iter::repeat_n("?", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = c.prepare(&format!(
            "SELECT id,payload_sha256,revision FROM records WHERE id IN ({placeholders})"
        ))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(batch.iter()))?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if verified.as_ref().is_some_and(|v| !v.records.contains(&id)) {
                continue;
            }
            if verified.is_none()
                && let Some((_, _, sig)) = dense.get(&(1, id))
            {
                let signature = format!("{}:{}", row.get::<_, String>(1)?, row.get::<_, i64>(2)?);
                if sig != signature {
                    stale_vectors.insert((1, id));
                }
            }
            live_records.insert(id);
        }
    }
    for (kind, id) in wanted {
        if (kind == 0 && !candidate_hits.contains_key(&id))
            || (kind == 1 && !live_records.contains(&id))
        {
            continue;
        }
        let d_entry = dense
            .get(&(kind, id))
            .filter(|_| !stale_vectors.contains(&(kind, id)))
            .map(|(z, cos, _)| (z, cos));
        let d = d_entry.map(|(b, _)| b);
        let d_cos = d_entry.map(|(_, c)| c);
        with_vectors += usize::from(d.is_some());
        cands.push(Cand {
            kind,
            id,
            lex: lex.get(&(kind, id)).copied(),
            dense: d,
            dense_cos: d_cos,
        });
    }
    let ranked = fuse(&cands, POOL, ALPHA);
    // 4. build the answer: same hit shape as lexical search, de-duplicated by content
    let mut results = Vec::new();
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut cap = crate::store::PerSource::new(f.per_source);
    let mut fresh = crate::store::FreshnessCache::new();
    for (i, score) in &ranked {
        if results.len() + records.len() >= limit {
            break;
        }
        let cand = &cands[*i];
        let mut v = if cand.kind == 1 {
            crate::records::get(c, cand.id, false)?
        } else {
            let Some(fields) = candidate_hits.remove(&cand.id) else {
                continue;
            };
            let key = (
                fields.sha.clone(),
                fields.heading.clone(),
                fields.page,
                fields.line,
                fields.text.clone(),
            );
            if !seen.insert(key) || !cap.allow(&fields.path) {
                continue;
            }
            crate::store::cached_hit_fields(fields, false, &mut fresh)?
        };
        v["fusion_score"] = json!(score);
        if let Some(c) = cand.dense_cos
            && c.is_finite()
        {
            v["dense_cosine"] = json!(c);
        }
        if cand.kind == 1 {
            records.push(v)
        } else {
            results.push(v)
        }
    }
    Ok(json!({
        "mode":"hybrid_cc","results":crate::store::lean(results),"records":records,"trust":crate::store::TRUST,
        "strategy":if scan {"full_dense_scan"} else {"lexical_shortlist"},"candidates":cands.len(),"with_vectors":with_vectors
    }))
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

/// Mean dense cosine similarity between each chunk in `targets` and each chunk in `candidates`,
/// using the stored int8 vectors of `model_identities` (which must all be live and match in signature).
///
/// Only candidates with mean cosine strictly greater than `min_cosine` are returned, up to `limit` per
/// target, ordered by descending cosine then descending chunk id. Returns an empty map when embeddings
/// are absent or exceed `scan_limit()`.
pub fn similar_chunks(
    c: &Connection,
    model_identities: &[String],
    targets: &[i64],
    candidates: &HashSet<i64>,
    min_cosine: f64,
    limit: usize,
) -> Result<HashMap<i64, Vec<(i64, f64)>>> {
    if model_identities.is_empty() || targets.is_empty() || candidates.is_empty() || limit == 0 {
        return Ok(HashMap::new());
    }
    let stored: i64 = c.query_row(
        "SELECT count(*) FROM embeddings WHERE model=?1",
        [&model_identities[0]],
        |r| r.get(0),
    )?;
    if stored == 0 || stored as usize > scan_limit() {
        return Ok(HashMap::new());
    }
    let mats = model_identities
        .iter()
        .map(|id| matrix(c, id))
        .collect::<Result<Vec<_>>>()?;
    if mats.iter().any(|m| m.keys.is_empty() || m.dim == 0) {
        return Ok(HashMap::new());
    }
    let v = verified(c, &model_identities[0], &mats[0])?;
    let m0 = &mats[0];

    let resolve = |chunk_id: i64| -> Option<Vec<usize>> {
        let i0 = m0.keys.binary_search(&(0, chunk_id)).ok()?;
        if !v.current[i0] {
            return None;
        }
        let sig0 = &m0.sigs[i0];
        let mut indices = Vec::with_capacity(mats.len());
        indices.push(i0);
        for m in &mats[1..] {
            let j = m.keys.binary_search(&(0, chunk_id)).ok()?;
            if m.sigs[j] != *sig0 {
                return None;
            }
            indices.push(j);
        }
        Some(indices)
    };

    let mut cand_ids: Vec<i64> = candidates.iter().copied().collect();
    cand_ids.sort_unstable();
    let cand_rows: Vec<(i64, Vec<usize>)> = cand_ids
        .into_iter()
        .filter_map(|cid| resolve(cid).map(|idx| (cid, idx)))
        .collect();
    if cand_rows.is_empty() {
        return Ok(HashMap::new());
    }

    let inv_models = 1.0 / (mats.len() as f64);
    let mut out: HashMap<i64, Vec<(i64, f64)>> = HashMap::new();
    for &tid in targets {
        let Some(t_idx) = resolve(tid) else {
            continue;
        };
        let mut hits: Vec<(i64, f64)> = Vec::new();
        for (cid, c_idx) in &cand_rows {
            if *cid == tid {
                continue;
            }
            let mut sum = 0.0f64;
            for (m, (&ti, &ci)) in mats.iter().zip(t_idx.iter().zip(c_idx.iter())) {
                let t_row = &m.q[ti * m.dim..(ti + 1) * m.dim];
                let c_row = &m.q[ci * m.dim..(ci + 1) * m.dim];
                let cos = ((dot_i8(t_row, c_row) as f64)
                    * (m.scale[ti] as f64 * m.scale[ci] as f64))
                    .clamp(-1.0, 1.0);
                sum += cos;
            }
            let mean = sum * inv_models;
            if mean > min_cosine {
                hits.push((*cid, mean));
            }
        }
        if !hits.is_empty() {
            hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
            hits.truncate(limit);
            out.insert(tid, hits);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_identity_changed_between_request_and_response_is_refused() {
        let encoded = Encoded {
            vectors: crate::encoder::Vectors::default(),
            model_sha256: "other-manifest".into(),
            truncated_at_limit: 0,
            dimension: DIM,
        };
        assert!(check_identity("pinned-manifest", &encoded).is_err());
        assert!(check_identity("other-manifest", &encoded).is_ok());
    }
    #[test]
    fn int8_round_trip_keeps_the_cosine_within_a_percent() {
        let mut v: Vec<f64> = (0..DIM)
            .map(|i| ((i * 37 % 101) as f64 - 50.0) / 50.0)
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        v.iter_mut().for_each(|x| *x /= norm);
        let blob = quantize(&v);
        assert_eq!(blob.len(), 4 + DIM);
        let cos = dot_q(&blob, &v).unwrap();
        assert!((cos - 1.0).abs() < 0.01, "{cos}");
        assert!(dot_q(&blob[..10], &v).is_err());
        assert!(dot_q(&[0u8; 4 + DIM], &v).is_err()); // zero scale
        let mut zero = quantize(&v);
        zero[4..].fill(0);
        assert!(dot_q(&zero, &v).is_err()); // zero norm
    }
    fn cand(kind: u8, id: i64, lex: Option<f64>, dense: Option<f64>) -> Cand {
        Cand {
            kind,
            id,
            lex,
            dense,
            dense_cos: None,
        }
    }
    /// The previous `fuse` (two full stable sorts, then truncate), kept as the reference for the select-based one.
    fn fuse_full_sort(cands: &[Cand], pool: usize, alpha: f64) -> Vec<(usize, f64)> {
        let order = |a: &(usize, f64), b: &(usize, f64)| {
            b.1.total_cmp(&a.1)
                .then(cands[a.0].kind.cmp(&cands[b.0].kind))
                .then(cands[a.0].id.cmp(&cands[b.0].id))
        };
        let mut lex: Vec<(usize, f64)> = cands
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.lex.filter(|l| *l > 0.0).map(|l| (i, l)))
            .collect();
        let mut den: Vec<(usize, f64)> = cands
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.dense.map(|d| (i, d)))
            .collect();
        lex.sort_by(order);
        den.sort_by(order);
        lex.truncate(pool);
        den.truncate(pool);
        if lex.is_empty() {
            return den;
        }
        if den.is_empty() {
            return lex;
        }
        // Zero-allocation z-score stats + direct-indexed buffer instead of 4 temporary Vec<f64> + HashMap (#355).
        let (mean_l, sd_l) = zscore_stats(lex.len(), || lex.iter().map(|x| x.1));
        let (mean_d, sd_d) = zscore_stats(den.len(), || den.iter().map(|x| x.1));
        let mut floor_l = f64::INFINITY;
        for &(_, v) in &lex {
            floor_l = floor_l.min((v - mean_l) / sd_l);
        }
        // No keyword hit sits one sd below the weakest hit, so a single or tied hit keeps an edge over candidates without the
        // words (#666).
        floor_l -= 1.0;
        let mut floor_d = f64::INFINITY;
        for &(_, v) in &den {
            floor_d = floor_d.min((v - mean_d) / sd_d);
        }
        floor_d -= 1e-9;

        let mut slots = vec![(false, floor_d, floor_l); cands.len()];
        for &(i, v) in &lex {
            slots[i].0 = true;
            slots[i].2 = (v - mean_l) / sd_l;
        }
        for &(i, v) in &den {
            slots[i].0 = true;
            slots[i].1 = (v - mean_d) / sd_d;
        }
        let mut out: Vec<(usize, f64)> = Vec::with_capacity(lex.len().max(den.len()));
        for (i, &(seen, d, l)) in slots.iter().enumerate() {
            if seen {
                out.push((i, alpha * d + (1.0 - alpha) * l));
            }
        }
        out.sort_by(order);
        out
    }
    #[test]
    fn fuse_matches_the_full_sort_reference_with_ties() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |m: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % m
        };
        for round in 0..300 {
            let n = next(60) as usize;
            // Few distinct scores, so ties are everywhere; a small id range also repeats (kind, id) pairs.
            let c: Vec<Cand> = (0..n)
                .map(|_| {
                    let lex = (next(4) != 0).then(|| next(5) as f64 * 0.5);
                    let dense = (next(4) != 0).then(|| next(5) as f64 * 0.25 - 0.5);
                    Cand {
                        kind: next(2) as u8,
                        id: next(25) as i64,
                        lex,
                        dense,
                        dense_cos: None,
                    }
                })
                .collect();
            for pool in [0, 1, 2, 5, 17, 100] {
                for alpha in [0.0, 0.55, 1.0] {
                    let (new, old) = (fuse(&c, pool, alpha), fuse_full_sort(&c, pool, alpha));
                    assert_eq!(new.len(), old.len(), "round {round} pool {pool}");
                    for (a, b) in new.iter().zip(&old) {
                        assert_eq!(a.0, b.0, "round {round} pool {pool} alpha {alpha}");
                        assert_eq!(a.1.to_bits(), b.1.to_bits(), "round {round} pool {pool}");
                    }
                }
            }
        }
    }
    #[test]
    fn fusion_blends_both_signals_and_breaks_ties_by_id() {
        // doc 1 is best lexically, doc 2 best densely, doc 3 is decent on both: the blend must put 3 first at alpha 0.5.
        let c = vec![
            cand(0, 1, Some(9.0), Some(-1.0)),
            cand(0, 2, Some(1.0), Some(2.0)),
            cand(0, 3, Some(7.0), Some(1.5)),
        ];
        let out: Vec<i64> = fuse(&c, 100, 0.5).iter().map(|(i, _)| c[*i].id).collect();
        assert_eq!(out[0], 3);
        let tie = vec![
            cand(0, 5, Some(1.0), Some(1.0)),
            cand(0, 4, Some(1.0), Some(1.0)),
        ];
        let out: Vec<i64> = fuse(&tie, 100, 0.55)
            .iter()
            .map(|(i, _)| tie[*i].id)
            .collect();
        assert_eq!(out, vec![4, 5]);
    }
    #[test]
    fn fusion_falls_back_to_the_signal_that_exists() {
        let only_dense = vec![cand(0, 1, None, Some(0.1)), cand(0, 2, None, Some(0.9))];
        let out: Vec<i64> = fuse(&only_dense, 100, 0.55)
            .iter()
            .map(|(i, _)| only_dense[*i].id)
            .collect();
        assert_eq!(out, vec![2, 1]);
        let only_lex = vec![cand(0, 1, Some(1.0), None), cand(0, 2, Some(3.0), None)];
        let out: Vec<i64> = fuse(&only_lex, 100, 0.55)
            .iter()
            .map(|(i, _)| only_lex[*i].id)
            .collect();
        assert_eq!(out, vec![2, 1]);
        assert!(fuse(&[], 100, 0.55).is_empty());
    }
    /// #666: the only keyword hit keeps an edge over a candidate without one that is a little closer by meaning (dense z-scores
    /// 0.70 and 1.26). Before, a single hit had z = 0, the same as the candidates without a hit, so dense alone decided.
    #[test]
    fn a_single_keyword_hit_beats_a_slightly_closer_candidate_without_one() {
        let c = vec![
            cand(0, 1, Some(8.0), Some(0.0)),
            cand(0, 2, None, Some(0.2)),
            cand(0, 3, None, Some(-0.6)),
            cand(0, 4, None, Some(-0.6)),
        ];
        let out: Vec<i64> = fuse(&c, 100, ALPHA).iter().map(|(i, _)| c[*i].id).collect();
        assert_eq!(out, vec![1, 2, 3, 4]);
    }
    /// #152: requests on two models at once (one lock per model) give exactly the vectors sequential calls give.
    #[test]
    fn concurrent_queries_on_two_models_match_sequential_ones() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models");
        let models = [root.join("minilm"), root.join("e5-small")];
        if models.iter().any(|m| !m.join("manifest.json").is_file()) {
            return; // models are not in a fresh checkout; the root crate's tests cover the CLI path
        }
        let texts = vec!["checkpoint latency and concurrent readers".to_string()];
        let want: Vec<Vec<f64>> = models
            .iter()
            .map(|m| encode(m, &texts, "query").unwrap().vectors.row(0).to_vec())
            .collect();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let (m, t) = (models[i % 2].clone(), texts.clone());
                std::thread::spawn(move || {
                    (
                        i % 2,
                        (0..5)
                            .map(|_| encode(&m, &t, "query").unwrap().vectors.row(0).to_vec())
                            .collect::<Vec<_>>(),
                    )
                })
            })
            .collect();
        for t in threads {
            let (which, got) = t.join().unwrap();
            assert!(
                got.iter().all(|v| *v == want[which]),
                "model {which} gave a different vector under concurrency"
            );
        }
    }

    #[test]
    fn the_vector_matrix_is_cached_and_follows_rebuilds() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("k.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m','{}','h',384)", [])
            .unwrap();
        let unit: Vec<f64> = (0..DIM).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect();
        let add = |id: i64| {
            c.execute(
                "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',?2)",
                params![id, quantize(&unit)],
            )
            .unwrap();
        };
        add(1);
        let first = matrix(&c, "m").unwrap();
        assert!(
            Arc::ptr_eq(&first, &matrix(&c, "m").unwrap()),
            "same fingerprint, same matrix"
        );
        assert_eq!(first.keys, vec![(0, 1)]);
        add(2);
        let second = matrix(&c, "m").unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "a new vector must invalidate the cache"
        );
        assert_eq!(second.keys.len(), 2);
        c.execute("UPDATE embeddings SET vector=zeroblob(388) WHERE id=2", [])
            .unwrap();
        c.execute("DELETE FROM embeddings WHERE id=1", []).unwrap();
        assert!(
            matrix(&c, "m").is_err(),
            "a damaged vector is refused while loading"
        );
    }
    #[test]
    fn a_model_takes_its_width_from_its_vectors_and_mixed_widths_are_refused() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("k.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m','{}','h',768)", [])
            .unwrap();
        let unit =
            |dim: usize| -> Vec<f64> { (0..dim).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect() };
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',1,'sig',?1)",
            params![quantize(&unit(768))],
        )
        .unwrap();
        assert_eq!(matrix(&c, "m").unwrap().dim, 768);
        assert!((dot_q(&quantize(&unit(768)), &unit(768)).unwrap() - 1.0).abs() < 1e-3);
        assert!(
            dot_q(&quantize(&unit(768)), &unit(384)).is_err(),
            "a query of another width is refused"
        );
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',2,'sig',?1)",
            params![quantize(&unit(384))],
        )
        .unwrap();
        assert!(matrix(&c, "m").is_err(), "one model, two widths: refused");
    }
    #[test]
    fn zscore_of_a_constant_is_zero_not_nan() {
        assert_eq!(zscore(&[2.0, 2.0, 2.0]), vec![0.0, 0.0, 0.0]);
    }

    /// Named fast-path equivalence test (#354): `Dense::scan` (used <= `SCAN_LIMIT`) and
    /// `Dense::shortlist` (used > `SCAN_LIMIT`) must produce identical blended z-scores,
    /// identical mismatch exclusions, and identical fused rankings + tie-breaks on the same candidate set.
    #[test]
    fn fast_path_equivalence_scan_and_shortlist_match_on_shared_candidates() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("equiv.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let unit = |a: f64, b: f64| -> Vec<f64> {
            let mut v = vec![0.0; DIM];
            v[0] = a;
            v[1] = b;
            let norm = (a * a + b * b).sqrt();
            v[0] /= norm;
            v[1] /= norm;
            v
        };
        struct Entry {
            kind: u8,
            id: i64,
            s1: &'static str,
            s2: &'static str,
            v1: (f64, f64),
            v2: (f64, f64),
        }
        let entries = [
            Entry {
                kind: 0,
                id: 1,
                s1: "sig1",
                s2: "sig1",
                v1: (1.0, 0.0),
                v2: (0.9, 0.1),
            },
            Entry {
                kind: 0,
                id: 2,
                s1: "sig2",
                s2: "sig2",
                v1: (0.6, 0.8),
                v2: (0.5, 0.85),
            },
            // Exact dense tie with chunk 4 to verify deterministic id tie-breaking
            Entry {
                kind: 0,
                id: 3,
                s1: "sig3",
                s2: "sig3",
                v1: (0.8, 0.6),
                v2: (0.7, 0.7),
            },
            Entry {
                kind: 0,
                id: 4,
                s1: "sig4",
                s2: "sig4",
                v1: (0.8, 0.6),
                v2: (0.7, 0.7),
            },
            // Cross-model signature mismatch: both paths must exclude this candidate
            Entry {
                kind: 0,
                id: 5,
                s1: "sig5-a",
                s2: "sig5-b",
                v1: (1.0, 0.0),
                v2: (1.0, 0.0),
            },
            // Record entry to cover both kind=0 and kind=1
            Entry {
                kind: 1,
                id: 10,
                s1: "rsig",
                s2: "rsig",
                v1: (0.2, 0.98),
                v2: (0.3, 0.95),
            },
        ];
        let mut lex: HashMap<(u8, i64), f64> = HashMap::new();
        for e in &entries {
            let kname = if e.kind == 1 { "record" } else { "chunk" };
            c.execute(
                "INSERT INTO embeddings VALUES('m1',?1,?2,?3,?4)",
                params![kname, e.id, e.s1, quantize(&unit(e.v1.0, e.v1.1))],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings VALUES('m2',?1,?2,?3,?4)",
                params![kname, e.id, e.s2, quantize(&unit(e.v2.0, e.v2.1))],
            )
            .unwrap();
            lex.insert((e.kind, e.id), (e.id as f64) * 1.5);
        }
        let qvecs = vec![unit(1.0, 0.0), unit(0.95, 0.05)];
        let mats = vec![matrix(&c, "m1").unwrap(), matrix(&c, "m2").unwrap()];
        let recipes = vec![
            (PathBuf::from("m1"), "m1".to_string(), "{}".to_string()),
            (PathBuf::from("m2"), "m2".to_string(), "{}".to_string()),
        ];

        let scan_dense = Dense::scan(&mats, &qvecs, None, |_, _| true);
        let short_dense = Dense::shortlist(&c, &recipes, &qvecs, &lex).unwrap();

        // Both paths must exclude the mismatched signature entry (0, 5) identically.
        assert!(scan_dense.get(&(0, 5)).is_none());
        assert!(short_dense.get(&(0, 5)).is_none());

        // Exact blended z-score parity on every valid candidate.
        for e in &entries {
            if (e.kind, e.id) == (0, 5) {
                continue;
            }
            let (zs, cs, sig_s) = scan_dense.get(&(e.kind, e.id)).expect("scan hit");
            let (zh, ch, sig_h) = short_dense.get(&(e.kind, e.id)).expect("shortlist hit");
            assert_eq!(sig_s, sig_h);
            assert!(
                (zs - zh).abs() < 1e-5 && (cs - ch).abs() < 1e-5,
                "score drift on ({},{}): scan=({zs},{cs}) shortlist=({zh},{ch})",
                e.kind,
                e.id
            );
        }

        // Identical top-k ordering and tie-breaking.
        assert_eq!(scan_dense.top(10), short_dense.top(10));

        // Identical fused rankings when passed through the single canonical `fuse`.
        let build_cands = |d: &Dense| -> Vec<Cand> {
            entries
                .iter()
                .map(|e| {
                    let hit = d.get(&(e.kind, e.id));
                    Cand {
                        kind: e.kind,
                        id: e.id,
                        lex: lex.get(&(e.kind, e.id)).copied(),
                        dense: hit.map(|(z, _, _)| z),
                        dense_cos: hit.map(|(_, c, _)| c),
                    }
                })
                .collect()
        };
        let c_scan = build_cands(&scan_dense);
        let c_short = build_cands(&short_dense);
        let f_scan: Vec<(u8, i64)> = fuse(&c_scan, POOL, ALPHA)
            .into_iter()
            .map(|(i, _)| (c_scan[i].kind, c_scan[i].id))
            .collect();
        let f_short: Vec<(u8, i64)> = fuse(&c_short, POOL, ALPHA)
            .into_iter()
            .map(|(i, _)| (c_short[i].kind, c_short[i].id))
            .collect();
        assert_eq!(f_scan, f_short);
    }

    /// Named boundary test (#354): when the lexical shortlist omits a pure-dense candidate
    /// (as happens above `SCAN_LIMIT`), `Dense::shortlist` scores only the lexical subset
    /// deterministically without NaNs and preserves the exact relative order of shared hits.
    #[test]
    fn fast_path_shortlist_degrades_deterministically_when_pure_dense_hit_excluded() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("boundary.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m1','{}','h',384)", [])
            .unwrap();
        let unit = |a: f64, b: f64| -> Vec<f64> {
            let mut v = vec![0.0; DIM];
            v[0] = a;
            v[1] = b;
            let norm = (a * a + b * b).sqrt();
            v[0] /= norm;
            v[1] /= norm;
            v
        };
        // Chunk 1 is a pure-dense paraphrase (absent from lex); chunks 2 and 3 are in lex.
        for (id, a, b) in [(1, 1.0, 0.0), (2, 0.8, 0.6), (3, 0.2, 0.98)] {
            c.execute(
                "INSERT INTO embeddings VALUES('m1','chunk',?1,'sig',?2)",
                params![id, quantize(&unit(a, b))],
            )
            .unwrap();
        }
        let mut lex: HashMap<(u8, i64), f64> = HashMap::new();
        lex.insert((0, 2), 2.0);
        lex.insert((0, 3), 1.0);

        let qvecs = vec![unit(1.0, 0.0)];
        let mats = vec![matrix(&c, "m1").unwrap()];
        let recipes = vec![(PathBuf::from("m1"), "m1".to_string(), "{}".to_string())];

        let scan_dense = Dense::scan(&mats, &qvecs, None, |_, _| true);
        let short_dense = Dense::shortlist(&c, &recipes, &qvecs, &lex).unwrap();

        assert_eq!(scan_dense.top(3), vec![(0, 1), (0, 2), (0, 3)]);
        assert_eq!(short_dense.top(3), vec![(0, 2), (0, 3)]);
        assert!(short_dense.get(&(0, 1)).is_none());
        assert!(short_dense.get(&(0, 2)).unwrap().0.is_finite());
        assert!(short_dense.get(&(0, 3)).unwrap().0.is_finite());
    }

    /// #669:
    /// 1. A cold bulk `rebuild` with pending chunks skips the `"verify"` `"query"` probe and allocates only the
    ///    `bulk` ONNX session `(false, true)`, never the `query` session (avoiding hashing/loading `model.onnx` twice
    ///    and avoiding a CPU GGUF load on GPU runs).
    /// 2. When 0 chunks are pending (`pending.is_empty()`), `rebuild` still verifies the model via the `"query"` probe.
    #[test]
    fn bulk_rebuild_allocates_only_passage_session_and_zero_work_still_verifies() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models/minilm");
        if !fixture.join("manifest.json").is_file() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        // Other ONNX tests use the fixture path in the same process-wide encoder cache.
        let model = t.path().join("model");
        std::fs::create_dir(&model).unwrap();
        for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
            std::fs::copy(fixture.join(name), model.join(name)).unwrap();
        }
        let db_path = t.path().join("r.db");
        let mut c = crate::store::open(&db_path, true).unwrap();
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&tx, 1, "H1", None, 1, "First chunk for bulk session.", "")
            .unwrap();
        tx.commit().unwrap();

        // 1. Cold bulk rebuild with 1 pending chunk must allocate ONLY `bulk` (false, true), never `query`.
        let r1 = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert_eq!(r1["embedded"], 1);
        assert_eq!(r1["dimension"], 384);
        assert_eq!(
            loaded_sessions(&model),
            Some((false, true)),
            "cold rebuild must only allocate bulk session, not query"
        );

        // 2. Cold zero-work rebuild (0 pending chunks) still verifies the model via the lightweight query session.
        let pool = ENCODERS.get().unwrap();
        pool.lock().unwrap().remove(&model);
        let r2 = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert_eq!(r2["embedded"], 0);
        assert_eq!(r2["models"][0]["reused"], 1);
        assert_eq!(loaded_sessions(&model), Some((true, false)));
        pool.lock().unwrap().remove(&model);
    }

    /// #672: `Dense::scan` with `i8 x i8 -> i32` matches `f32` reference cosines within `< 0.002`
    /// and preserves top-100 ranking.
    #[test]
    fn dense_scan_int8_matches_f32_cosine_and_top100() {
        const D: usize = 768;
        const N: usize = 500;
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next_f64 = || -> f64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
            bits * 2.0 - 1.0
        };
        let mut unit_vec = || -> Vec<f64> {
            let mut v: Vec<f64> = (0..D).map(|_| next_f64()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            v
        };

        let q = unit_vec();
        let qf: Vec<f32> = q.iter().map(|&x| x as f32).collect();

        let mut keys = Vec::with_capacity(N);
        let mut sigs = SigStore::with_capacity(N);
        let mut scale = Vec::with_capacity(N);
        let mut q_data = Vec::with_capacity(N * D);
        let mut ref_cos = Vec::with_capacity(N);

        for i in 0..N {
            // Mix a planted signal with random noise so top-100 ranks have realistic separation.
            let mut v = unit_vec();
            let blend = (i as f64) / (N as f64);
            for (vi, &qi) in v.iter_mut().zip(&q) {
                *vi = *vi * (1.0 - 0.5 * blend) + qi * (0.5 * blend);
            }
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            let blob = quantize(&v);
            let s = f32::from_le_bytes(blob[..4].try_into().unwrap());
            let row: Vec<i8> = blob[4..].iter().map(|&b| b as i8).collect();
            let exact: f32 = row
                .iter()
                .zip(&qf)
                .map(|(&b, &x)| b as f32 * x)
                .sum::<f32>()
                * s;
            ref_cos.push(((0u8, i as i64), exact));
            keys.push((0u8, i as i64));
            sigs.push("s");
            scale.push(s);
            q_data.extend_from_slice(&row);
        }

        let mat = Arc::new(Matrix {
            dim: D,
            keys,
            sigs,
            scale,
            q: q_data,
        });
        let dense = Dense::scan(&[mat], &[q], None, |_, _| true);

        let mut max_diff = 0.0f64;
        for (i, &(_, exact)) in ref_cos.iter().enumerate() {
            let diff = (dense.cos[i] - exact as f64).abs();
            if diff > max_diff {
                max_diff = diff;
            }
        }
        assert!(
            max_diff < 0.002,
            "max cosine abs diff {max_diff} exceeded 0.002"
        );

        ref_cos.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let ref_top100: std::collections::HashSet<(u8, i64)> =
            ref_cos.iter().take(100).map(|(k, _)| *k).collect();
        let got_top100: std::collections::HashSet<(u8, i64)> = dense.top(100).into_iter().collect();
        let overlap = ref_top100.intersection(&got_top100).count();
        assert!(
            overlap >= 98,
            "expected >= 98/100 top-100 overlap, got {overlap}"
        );
    }

    /// Release-mode microbenchmark for #672 (`Dense::scan` `f32` vs `i8 x i8 -> i32`).
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release -p footnote-search bench_dense_scan_int8 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_dense_scan_int8() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_dense_scan_int8 (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        const D: usize = 768;
        let mut state = 0xfeed_face_cafe_beefu64;
        let mut next_f64 = || -> f64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
            bits * 2.0 - 1.0
        };
        let mut unit_vec = || -> Vec<f64> {
            let mut v: Vec<f64> = (0..D).map(|_| next_f64()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            v
        };
        let q = unit_vec();
        let qf: Vec<f32> = q.iter().map(|&x| x as f32).collect();

        for &n in &[10_000usize, 50_000usize] {
            let mut keys = Vec::with_capacity(n);
            let mut sigs = SigStore::with_capacity(n);
            let mut scale = Vec::with_capacity(n);
            let mut q_data = Vec::with_capacity(n * D);
            for i in 0..n {
                let v = unit_vec();
                let blob = quantize(&v);
                scale.push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                q_data.extend(blob[4..].iter().map(|&b| b as i8));
                keys.push((0u8, i as i64));
                sigs.push("s");
            }
            let mat = Arc::new(Matrix {
                dim: D,
                keys,
                sigs,
                scale,
                q: q_data,
            });
            let iters = 20;

            // Baseline: old i8->f32 inner loop
            let mut ref_out = vec![0.0f32; n];
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                for j in 0..n {
                    let row = &mat.q[j * D..(j + 1) * D];
                    ref_out[j] =
                        row.iter().zip(&qf).map(|(b, x)| *b as f32 * x).sum::<f32>() * mat.scale[j];
                }
                std::hint::black_box(&ref_out);
            }
            let f32_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

            // New: i8 x i8 -> i32 inner loop
            let (qi, q_scale) = quantize_query(&q);
            let mut i8_out = vec![0.0f32; n];
            let t1 = std::time::Instant::now();
            for _ in 0..iters {
                for j in 0..n {
                    let row = &mat.q[j * D..(j + 1) * D];
                    i8_out[j] = (dot_i8(row, &qi) as f32) * (mat.scale[j] * q_scale);
                }
                std::hint::black_box(&i8_out);
            }
            let i8_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;

            let max_diff = ref_out
                .iter()
                .zip(&i8_out)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            println!(
                "N={n} D={D}: f32={f32_ms:.3} ms, i8={i8_ms:.3} ms, speedup={:.2}x, max_cos_diff={max_diff:.6}",
                f32_ms / i8_ms
            );
        }
    }

    /// #216: every dot kernel this CPU can run, plus the dispatched one, matches `dot_i8_scalar` bit-for-bit on
    /// edge values (-128, 127, 0) and seeded random vectors, for every length `0..=257` (all unaligned tails).
    #[test]
    fn dot_kernels_match_scalar_for_every_length() {
        let mut kernels: Vec<(&str, DotFn)> = vec![("dispatched", dot_kernel())];
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                kernels.push(("avx2", dot_i8_avx2_checked));
            }
            if std::arch::is_x86_feature_detected!("avxvnni") {
                kernels.push(("avx-vnni", dot_i8_vnni_checked));
            }
        }
        #[cfg(target_arch = "aarch64")]
        kernels.push(("neon", dot_i8_neon_checked));

        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || -> i8 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as u8 as i8
        };
        let extremes = [i8::MIN, i8::MAX, 0, -1, 1];
        for len in 0..=257usize {
            let random_a: Vec<i8> = (0..len).map(|_| rnd()).collect();
            let random_b: Vec<i8> = (0..len).map(|_| rnd()).collect();
            let mixed_a: Vec<i8> = (0..len).map(|i| extremes[i % 5]).collect();
            let mixed_b: Vec<i8> = (0..len).map(|i| extremes[(i / 3 + 2) % 5]).collect();
            let pairs: Vec<(Vec<i8>, Vec<i8>)> = vec![
                (random_a.clone(), random_b.clone()),
                (vec![i8::MIN; len], vec![i8::MIN; len]),
                (vec![i8::MIN; len], vec![i8::MAX; len]),
                (vec![i8::MAX; len], vec![i8::MAX; len]),
                (vec![0; len], random_b),
                (mixed_a, mixed_b),
            ];
            for (a, b) in &pairs {
                let want = dot_i8_scalar(a, b);
                for (name, k) in &kernels {
                    assert_eq!(k(a, b), want, "{name} len={len}");
                    // Offset by one byte: an unaligned start.
                    if len > 0 {
                        assert_eq!(
                            k(&a[1..], &b[1..]),
                            dot_i8_scalar(&a[1..], &b[1..]),
                            "{name} len={len} offset"
                        );
                    }
                }
            }
        }
    }

    /// #424, #743: `dot_i8` (runtime-dispatched AVX2 on `x86_64`, baseline NEON on `aarch64`)
    /// matches `dot_i8_scalar` bit-for-bit across `i8::MIN..=i8::MAX`, unaligned slices, and
    /// non-32-multiple dimensions.
    #[test]
    fn dot_i8_exact_parity_edge_values_and_unaligned() {
        // 1. All 256 values of i8::MIN..=i8::MAX paired with extremes.
        let all_vals: Vec<i8> = (i8::MIN..=i8::MAX).collect();
        let all_min = vec![i8::MIN; all_vals.len()];
        let all_max = vec![i8::MAX; all_vals.len()];
        let all_zero = vec![0i8; all_vals.len()];
        assert_eq!(
            dot_i8(&all_vals, &all_vals),
            dot_i8_scalar(&all_vals, &all_vals)
        );
        assert_eq!(
            dot_i8(&all_vals, &all_min),
            dot_i8_scalar(&all_vals, &all_min)
        );
        assert_eq!(
            dot_i8(&all_vals, &all_max),
            dot_i8_scalar(&all_vals, &all_max)
        );
        assert_eq!(
            dot_i8(&all_min, &all_min),
            dot_i8_scalar(&all_min, &all_min)
        );
        assert_eq!(
            dot_i8(&all_min, &all_max),
            dot_i8_scalar(&all_min, &all_max)
        );
        assert_eq!(dot_i8(&all_vals, &all_zero), 0);

        // 2. Specifically test (-128)*(-128)*2 = 32,768 (would overflow i16 if not widened).
        let min32 = vec![i8::MIN; 32];
        assert_eq!(dot_i8(&min32, &min32), 32 * 128 * 128);
        assert_eq!(dot_i8(&min32, &min32), dot_i8_scalar(&min32, &min32));

        // 3. Non-32-multiple lengths & unaligned slice offsets.
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next_i8 = || -> i8 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 56) as i8
        };
        let buf_a: Vec<i8> = (0..800).map(|_| next_i8()).collect();
        let buf_b: Vec<i8> = (0..800).map(|_| next_i8()).collect();
        for offset_a in 0..4 {
            for offset_b in 0..4 {
                for &len in &[
                    0usize, 1, 2, 3, 15, 16, 17, 31, 32, 33, 63, 64, 65, 97, 383, 384, 385, 767,
                    768, 769,
                ] {
                    let a = &buf_a[offset_a..offset_a + len];
                    let b = &buf_b[offset_b..offset_b + len];
                    assert_eq!(
                        dot_i8(a, b),
                        dot_i8_scalar(a, b),
                        "mismatch at offset_a={offset_a}, offset_b={offset_b}, len={len}"
                    );
                }
            }
        }
    }

    /// Release-mode benchmark for #424: scalar `dot_i8_scalar` vs runtime-dispatched AVX2 `dot_i8`
    /// on both microbenchmark and `N = 50,000` `Dense::scan` (`dim = 384` and `768`) under `opt-level = "z"`.
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release -p footnote-search bench_simd_dot_i8_424 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_simd_dot_i8_424() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_simd_dot_i8_424 (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        let avx2_detected = {
            #[cfg(target_arch = "x86_64")]
            {
                std::arch::is_x86_feature_detected!("avx2")
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                false
            }
        };
        let n = 50_000usize;
        let rounds = 15usize;
        let warmup = 2usize;
        let mut results_json = Vec::new();

        for &dim in &[384usize, 768usize] {
            let mut state = 0xfeed_face_cafe_beefu64 ^ (dim as u64);
            let mut next_f64 = || -> f64 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
                bits * 2.0 - 1.0
            };
            let mut unit_vec = || -> Vec<f64> {
                let mut v: Vec<f64> = (0..dim).map(|_| next_f64()).collect();
                let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
                for x in &mut v {
                    *x /= norm;
                }
                v
            };

            let q = unit_vec();
            let (qi, _) = quantize_query(&q);
            let mut keys = Vec::with_capacity(n);
            let mut sigs = SigStore::with_capacity(n);
            let mut scale = Vec::with_capacity(n);
            let mut q_data = Vec::with_capacity(n * dim);
            for i in 0..n {
                let v = unit_vec();
                let blob = quantize(&v);
                scale.push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                q_data.extend(blob[4..].iter().map(|&b| b as i8));
                keys.push((0u8, i as i64));
                sigs.push("s");
            }
            let mat = Arc::new(Matrix {
                dim,
                keys,
                sigs,
                scale,
                q: q_data,
            });

            // Verify bit-exact parity across all 50,000 rows.
            for j in 0..n {
                let row = &mat.q[j * dim..(j + 1) * dim];
                assert_eq!(dot_i8(row, &qi), dot_i8_scalar(row, &qi));
            }

            // 1. Microbenchmark: 50,000 dot products
            let mut micro_scalar_ms = Vec::with_capacity(rounds);
            let mut micro_avx2_ms = Vec::with_capacity(rounds);
            let mut out_s = vec![0i32; n];
            let mut out_a = vec![0i32; n];

            for r in 0..(warmup + rounds) {
                let t0 = std::time::Instant::now();
                for j in 0..n {
                    let row = &mat.q[j * dim..(j + 1) * dim];
                    out_s[j] = dot_i8_scalar(row, &qi);
                }
                std::hint::black_box(&out_s);
                let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                let t1 = std::time::Instant::now();
                for j in 0..n {
                    let row = &mat.q[j * dim..(j + 1) * dim];
                    out_a[j] = dot_i8(row, &qi);
                }
                std::hint::black_box(&out_a);
                let dt_a = t1.elapsed().as_secs_f64() * 1000.0;

                assert_eq!(out_s, out_a);
                if r >= warmup {
                    micro_scalar_ms.push(dt_s);
                    micro_avx2_ms.push(dt_a);
                }
            }

            // 2. End-to-end Dense::scan(N = 50,000)
            let mut scan_scalar_ms = Vec::with_capacity(rounds);
            let mut scan_avx2_ms = Vec::with_capacity(rounds);
            let mats = [Arc::clone(&mat)];
            let qvecs = [q.clone()];

            for r in 0..(warmup + rounds) {
                let t0 = std::time::Instant::now();
                let d0 = Dense::scan_with_dot(&mats, &qvecs, None, |_, _| true, dot_i8_scalar);
                std::hint::black_box(&d0);
                let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                let t1 = std::time::Instant::now();
                let d1 = Dense::scan_with_dot(&mats, &qvecs, None, |_, _| true, dot_i8);
                std::hint::black_box(&d1);
                let dt_a = t1.elapsed().as_secs_f64() * 1000.0;

                assert_eq!(d0.cos, d1.cos);
                assert_eq!(d0.z, d1.z);
                if r >= warmup {
                    scan_scalar_ms.push(dt_s);
                    scan_avx2_ms.push(dt_a);
                }
            }

            let stats = |v: &[f64]| -> (f64, f64, f64, f64) {
                let mut s = v.to_vec();
                s.sort_by(|a, b| a.total_cmp(b));
                let med = s[s.len() / 2];
                let p95 = s[((s.len() as f64 * 0.95).ceil() as usize)
                    .saturating_sub(1)
                    .min(s.len() - 1)];
                (med, p95, s[0], s[s.len() - 1])
            };
            let (ms_med, ms_p95, ms_min, ms_max) = stats(&micro_scalar_ms);
            let (ma_med, ma_p95, ma_min, ma_max) = stats(&micro_avx2_ms);
            let (ss_med, ss_p95, ss_min, ss_max) = stats(&scan_scalar_ms);
            let (sa_med, sa_p95, sa_min, sa_max) = stats(&scan_avx2_ms);

            println!(
                "BENCH_DIM_{dim}: avx2={avx2_detected} micro_scalar_med={ms_med:.3} micro_avx2_med={ma_med:.3} micro_speedup={:.3}x scan_scalar_med={ss_med:.3} scan_avx2_med={sa_med:.3} scan_speedup={:.3}x",
                ms_med / ma_med,
                ss_med / sa_med
            );

            let fmt_arr = |v: &[f64]| -> String {
                let items: Vec<String> = v.iter().map(|x| format!("{x:.4}")).collect();
                format!("[{}]", items.join(", "))
            };
            results_json.push(format!(
                concat!(
                    "    {{\n",
                    "      \"dim\": {},\n",
                    "      \"n\": {},\n",
                    "      \"rounds\": {},\n",
                    "      \"bit_exact_parity\": true,\n",
                    "      \"micro\": {{\n",
                    "        \"scalar_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"avx2_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"median_speedup\": {:.4}\n",
                    "      }},\n",
                    "      \"dense_scan\": {{\n",
                    "        \"scalar_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"avx2_ms\": {{\"median\": {:.4}, \"p95\": {:.4}, \"min\": {:.4}, \"max\": {:.4}, \"runs\": {}}},\n",
                    "        \"median_speedup\": {:.4}\n",
                    "      }}\n",
                    "    }}"
                ),
                dim, n, rounds,
                ms_med, ms_p95, ms_min, ms_max, fmt_arr(&micro_scalar_ms),
                ma_med, ma_p95, ma_min, ma_max, fmt_arr(&micro_avx2_ms),
                ms_med / ma_med,
                ss_med, ss_p95, ss_min, ss_max, fmt_arr(&scan_scalar_ms),
                sa_med, sa_p95, sa_min, sa_max, fmt_arr(&scan_avx2_ms),
                ss_med / sa_med,
            ));
        }

        println!("RECEIPT_JSON_BEGIN");
        println!(
            "{{\n  \"issue\": 424,\n  \"date\": \"2026-11-25\",\n  \"profile\": \"release (opt-level = \\\"z\\\", lto = \\\"thin\\\", codegen-units = 1)\",\n  \"avx2_detected\": {avx2_detected},\n  \"benchmarks\": [\n{}\n  ]\n}}",
            results_json.join(",\n")
        );
        println!("RECEIPT_JSON_END");
    }

    /// #743: parallel chunked `Dense::scan` matches single-threaded `Dense::scan` bit-for-bit
    /// across edge row counts, non-multiple dimensions, tails, filtering, and multi-model mismatches.
    #[test]
    fn dense_scan_parallel_exact_parity_edge_counts_dims_and_multi_model() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_f64 = || -> f64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
            bits * 2.0 - 1.0
        };
        let mut unit_vec = |dim: usize| -> Vec<f64> {
            let mut v: Vec<f64> = (0..dim).map(|_| next_f64()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
            for x in &mut v {
                *x /= norm;
            }
            v
        };
        let assert_dense_bit_exact = |a: &Dense, b: &Dense, label: &str| {
            assert_eq!(a.cos.len(), b.cos.len(), "{label}: cos len");
            assert_eq!(a.z.len(), b.z.len(), "{label}: z len");
            for (i, (&ca, &cb)) in a.cos.iter().zip(&b.cos).enumerate() {
                assert_eq!(
                    ca.is_nan(),
                    cb.is_nan(),
                    "{label}: cos NaN mismatch at row {i}"
                );
                if !ca.is_nan() {
                    assert_eq!(
                        ca.to_bits(),
                        cb.to_bits(),
                        "{label}: cos bit mismatch at row {i}: {ca} vs {cb}"
                    );
                }
            }
            for (i, (&za, &zb)) in a.z.iter().zip(&b.z).enumerate() {
                assert_eq!(
                    za.is_nan(),
                    zb.is_nan(),
                    "{label}: z NaN mismatch at row {i}"
                );
                if !za.is_nan() {
                    assert_eq!(
                        za.to_bits(),
                        zb.to_bits(),
                        "{label}: z bit mismatch at row {i}: {za} vs {zb}"
                    );
                }
            }
            assert_eq!(a.top(100), b.top(100), "{label}: top(100) mismatch");
        };

        // 1. Edge row counts (including 0, 1, primes, and chunk-boundary tails) across thread counts.
        for &n in &[0usize, 1, 2, 3, 7, 15, 16, 17, 31, 32, 33, 127, 257] {
            let dim = 37usize;
            let q1 = unit_vec(dim);
            let q2 = unit_vec(dim);
            let mut m1 = Matrix {
                dim,
                keys: Vec::with_capacity(n),
                sigs: SigStore::with_capacity(n),
                scale: Vec::with_capacity(n),
                q: Vec::with_capacity(n * dim),
            };
            let mut m2 = Matrix {
                dim,
                keys: Vec::with_capacity(n),
                sigs: SigStore::with_capacity(n),
                scale: Vec::with_capacity(n),
                q: Vec::with_capacity(n * dim),
            };
            let mut current = Vec::with_capacity(n);
            for i in 0..n {
                let kind = u8::from(i % 5 == 0);
                let id = i as i64 + 1;
                let sig: Arc<str> = Arc::from(format!("sig-{i}"));
                let b1 = quantize(&unit_vec(dim));
                m1.keys.push((kind, id));
                m1.sigs.push(&sig);
                m1.scale
                    .push(f32::from_le_bytes(b1[..4].try_into().unwrap()));
                m1.q.extend(b1[4..].iter().map(|&b| b as i8));
                current.push(i % 11 != 0);

                // Omit every 13th row from m2 and mismatch every 17th row's signature.
                if i % 13 != 0 {
                    let b2 = quantize(&unit_vec(dim));
                    m2.keys.push((kind, id));
                    m2.sigs.push(&if i % 17 == 0 {
                        Arc::from(format!("stale-{i}"))
                    } else {
                        sig
                    });
                    m2.scale
                        .push(f32::from_le_bytes(b2[..4].try_into().unwrap()));
                    m2.q.extend(b2[4..].iter().map(|&b| b as i8));
                }
            }
            let verified = Verified {
                current,
                chunks: HashSet::new(),
                records: HashSet::new(),
            };
            let mats = [Arc::new(m1), Arc::new(m2)];
            let qvecs = [q1, q2];
            let keep = |_kind: &str, id: i64| id % 7 != 0;

            let seq = Dense::scan_with_options(
                &mats,
                &qvecs,
                Some(&verified),
                keep,
                dot_i8,
                usize::MAX,
                1,
            );
            for &threads in &[2usize, 4, 8, 16] {
                let par = Dense::scan_with_options(
                    &mats,
                    &qvecs,
                    Some(&verified),
                    keep,
                    dot_i8,
                    0,
                    threads,
                );
                assert_dense_bit_exact(&seq, &par, &format!("n={n} threads={threads}"));
            }
        }

        // 2. Edge dimensions (1, 15..17, 31..33, 383..385, 767..769) with scalar vs SIMD parity.
        for &dim in &[1usize, 15, 16, 17, 31, 32, 33, 383, 384, 385, 767, 768, 769] {
            let n = 65usize;
            let q = unit_vec(dim);
            let mut m = Matrix {
                dim,
                keys: Vec::with_capacity(n),
                sigs: SigStore::with_capacity(n),
                scale: Vec::with_capacity(n),
                q: Vec::with_capacity(n * dim),
            };
            let sig: Arc<str> = Arc::from("s");
            for i in 0..n {
                let blob = quantize(&unit_vec(dim));
                m.keys.push((0, i as i64));
                m.sigs.push(&sig);
                m.scale
                    .push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                m.q.extend(blob[4..].iter().map(|&b| b as i8));
            }
            let mats = [Arc::new(m)];
            let qvecs = [q];
            let seq_scalar = Dense::scan_with_options(
                &mats,
                &qvecs,
                None,
                |_, _| true,
                dot_i8_scalar,
                usize::MAX,
                1,
            );
            let par_simd = Dense::scan_with_options(&mats, &qvecs, None, |_, _| true, dot_i8, 0, 8);
            assert_dense_bit_exact(&seq_scalar, &par_simd, &format!("dim={dim}"));
        }
    }

    /// Release-mode benchmark for #743: single-threaded AVX2 `Dense::scan` vs parallel chunked
    /// `Dense::scan` (`std::thread::scope`) at N = 10_000, 50_000, 100_000, 250_000 for dim = 384 and 768.
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_parallel_dense_scan_743 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_parallel_dense_scan_743() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_parallel_dense_scan_743 (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        let avx2_detected = {
            #[cfg(target_arch = "x86_64")]
            {
                std::arch::is_x86_feature_detected!("avx2")
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                false
            }
        };
        let avail_cpus = std::thread::available_parallelism().map_or(1, |p| p.get());
        let rounds = 15usize;
        let warmup = 2usize;

        let stats = |v: &[f64]| -> (f64, f64, f64, f64) {
            let mut s = v.to_vec();
            s.sort_by(|a, b| a.total_cmp(b));
            let med = s[s.len() / 2];
            let p95 = s[((s.len() as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(s.len() - 1)];
            (med, p95, s[0], s[s.len() - 1])
        };

        println!(
            "INFO: avx2={avx2_detected} avail_cpus={avail_cpus} rounds={rounds} warmup={warmup}"
        );
        for &dim in &[384usize, 768usize] {
            for &n in &[10_000usize, 50_000usize, 100_000usize, 250_000usize] {
                let mut state = 0xfeed_face_cafe_beefu64 ^ (dim as u64) ^ ((n as u64) << 16);
                let mut next_f64 = || -> f64 {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let bits = (state >> 11) as f64 / ((1u64 << 53) as f64);
                    bits * 2.0 - 1.0
                };
                let mut unit_vec = || -> Vec<f64> {
                    let mut v: Vec<f64> = (0..dim).map(|_| next_f64()).collect();
                    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
                    for x in &mut v {
                        *x /= norm;
                    }
                    v
                };

                let q = unit_vec();
                let mut keys = Vec::with_capacity(n);
                let mut sigs = SigStore::with_capacity(n);
                let mut scale = Vec::with_capacity(n);
                let mut q_data = Vec::with_capacity(n * dim);
                let shared_sig: Arc<str> = Arc::from("s");
                for i in 0..n {
                    let v = unit_vec();
                    let blob = quantize(&v);
                    scale.push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
                    q_data.extend(blob[4..].iter().map(|&b| b as i8));
                    keys.push((0u8, i as i64));
                    sigs.push(&shared_sig);
                }
                let mat = Arc::new(Matrix {
                    dim,
                    keys,
                    sigs,
                    scale,
                    q: q_data,
                });
                let mats = [Arc::clone(&mat)];
                let qvecs = [q];

                for &max_threads in &[4usize, 8usize, 16usize] {
                    let mut single_ms = Vec::with_capacity(rounds);
                    let mut par_ms = Vec::with_capacity(rounds);

                    for r in 0..(warmup + rounds) {
                        let (dt_s, dt_p) = if r % 2 == 0 {
                            let t0 = std::time::Instant::now();
                            let d0 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                usize::MAX,
                                1,
                            );
                            std::hint::black_box(&d0);
                            let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                            let t1 = std::time::Instant::now();
                            let d1 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                0,
                                max_threads,
                            );
                            std::hint::black_box(&d1);
                            let dt_p = t1.elapsed().as_secs_f64() * 1000.0;

                            assert_eq!(d0.cos, d1.cos);
                            assert_eq!(d0.z, d1.z);
                            assert_eq!(d0.top(100), d1.top(100));
                            (dt_s, dt_p)
                        } else {
                            let t1 = std::time::Instant::now();
                            let d1 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                0,
                                max_threads,
                            );
                            std::hint::black_box(&d1);
                            let dt_p = t1.elapsed().as_secs_f64() * 1000.0;

                            let t0 = std::time::Instant::now();
                            let d0 = Dense::scan_with_options(
                                &mats,
                                &qvecs,
                                None,
                                |_, _| true,
                                dot_i8,
                                usize::MAX,
                                1,
                            );
                            std::hint::black_box(&d0);
                            let dt_s = t0.elapsed().as_secs_f64() * 1000.0;

                            assert_eq!(d0.cos, d1.cos);
                            assert_eq!(d0.z, d1.z);
                            assert_eq!(d0.top(100), d1.top(100));
                            (dt_s, dt_p)
                        };
                        if r >= warmup {
                            single_ms.push(dt_s);
                            par_ms.push(dt_p);
                        }
                    }

                    let (sm, sp95, smin, smax) = stats(&single_ms);
                    let (pm, pp95, pmin, pmax) = stats(&par_ms);
                    println!(
                        "BENCH dim={dim} n={n} threads={max_threads}: single_med={sm:.3} (p95={sp95:.3}, min={smin:.3}, max={smax:.3}) par_med={pm:.3} (p95={pp95:.3}, min={pmin:.3}, max={pmax:.3}) speedup={:.3}x",
                        sm / pm
                    );
                }
            }
        }
    }
}

/// #670: what a scan search checks per corpus state instead of per query, and what `unload` drops.
#[cfg(test)]
mod resident_tests {
    use super::*;

    /// A corpus of `n` chunks (one source each, all holding "alpha") with vectors, and a model folder that is never loaded: the
    /// query vector of "alpha" is already in the cache, so a search that reaches an encoder fails.
    fn corpus(dir: &Path, n: usize) -> (Connection, PathBuf) {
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
            .push(((id, "alpha".to_string()), Arc::new(q)));
        (c, model)
    }
    fn ids(v: &Value) -> Vec<i64> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_i64().unwrap())
            .collect()
    }
    fn go(c: &Connection, model: &Path) -> Result<Value> {
        search(
            c,
            "alpha",
            20,
            &crate::records::Filters::default(),
            &[model.to_path_buf()],
        )
    }

    /// #217: a request over many databases that resolves its model once reads the model's manifest once, where picking and
    /// searching each database by model path read it twice per database; every database answers the same.
    #[test]
    fn a_model_resolved_once_is_read_once_for_every_database_with_the_same_answers() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let dbs: Vec<Connection> = (0..3)
            .map(|i| {
                let dir = t.path().join(format!("c{i}"));
                std::fs::create_dir(&dir).unwrap();
                corpus(&dir, 4 + i).0
            })
            .collect();
        // Every corpus folder holds the same manifest, so one model folder has the identity of all three.
        let model = t.path().join("c0").join("model");
        let reads = || IDENTITY_READS.with(std::cell::Cell::get);
        let filters = crate::records::Filters::default();

        let start = reads();
        let by_path: Vec<Value> = dbs
            .iter()
            .map(|c| {
                let models = embedded_with(c, [model.clone()]);
                search(c, "alpha", 20, &filters, &models).unwrap()
            })
            .collect();
        assert_eq!(reads() - start, 2 * 3, "by path: twice per database");

        let start = reads();
        let resolved = [resolve(&model).unwrap()];
        let once: Vec<Value> = dbs
            .iter()
            .map(|c| {
                let models = embedded_among(c, &resolved);
                search_resolved(c, "alpha", 20, &filters, &models).unwrap()
            })
            .collect();
        assert_eq!(reads() - start, 1, "resolved: once for the whole request");

        for (a, b) in by_path.iter().zip(&once) {
            assert_eq!(a["results"], b["results"]);
            assert_eq!(a["strategy"], b["strategy"]);
        }
        assert_eq!(ids(&once[2]).len(), 6, "{}", once[2]);
    }

    /// `embedded_among` picks what `embedded_with` picks (a folder that cannot be read is left out by both), from identities
    /// already read: removing the model's files afterwards changes `embedded_with`'s answer, not its own.
    #[test]
    fn embedded_among_picks_what_embedded_with_picks_without_reading_files() {
        let t = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let d = t.path().join(name);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(
                d.join("manifest.json"),
                format!(r#"{{"runtime":"onnx","name":"{name}"}}"#),
            )
            .unwrap();
            d
        };
        let (a, b) = (folder("a"), folder("b"));
        let dirs = vec![a, t.path().join("gone"), b.clone()];
        let c = crate::store::open(&t.path().join("x.db"), true).unwrap();
        let (id_b, manifest_b) = identity(&b).unwrap();
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,'h',384)",
            params![id_b, manifest_b],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',1,'sig',X'00')",
            [&id_b],
        )
        .unwrap();
        let resolved: Vec<ResolvedModel> = dirs.iter().filter_map(|d| resolve(d).ok()).collect();
        assert_eq!(resolved.len(), 2, "the missing folder is left out");
        let among: Vec<PathBuf> = embedded_among(&c, &resolved)
            .into_iter()
            .map(|m| m.0)
            .collect();
        assert_eq!(among, embedded_with(&c, dirs.clone()));
        assert_eq!(among, std::slice::from_ref(&b));

        std::fs::remove_dir_all(&b).unwrap();
        assert!(embedded_with(&c, dirs).is_empty());
        assert_eq!(embedded_among(&c, &resolved)[0].0, b);
    }

    #[test]
    fn a_scan_search_checks_signatures_once_per_corpus_state_not_per_search() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 12);
        let before = signatures();
        let first = go(&c, &model).unwrap();
        assert_eq!(first["strategy"], "full_dense_scan");
        assert_eq!(first["with_vectors"], 12, "{first}");
        assert_eq!(ids(&first).len(), 12);
        assert_eq!(
            ids(&first)[0],
            1,
            "the chunk closest to the query ranks first"
        );
        let after_first = signatures();
        assert_eq!(
            after_first - before,
            12,
            "one signature per chunk to verify the vectors"
        );
        for _ in 0..5 {
            assert_eq!(ids(&go(&c, &model).unwrap()), ids(&first));
        }
        assert_eq!(
            signatures(),
            after_first,
            "later searches of the same corpus state hash nothing"
        );

        // A source retired (its revision moves): the chunk leaves the results and the check runs again.
        c.execute(
            "UPDATE sources SET status='deleted',revision=revision+1 WHERE id=1",
            [],
        )
        .unwrap();
        let second = go(&c, &model).unwrap();
        assert!(!ids(&second).contains(&1), "{second}");
        assert_eq!(ids(&second).len(), 11);
        assert!(signatures() > after_first);

        // A chunk whose text changed since its vector was made stays a keyword result but loses its dense score.
        c.execute("UPDATE chunks SET heading='changed' WHERE id=2", [])
            .unwrap();
        c.execute("UPDATE sources SET revision=revision+1 WHERE id=2", [])
            .unwrap();
        let third = go(&c, &model).unwrap();
        assert_eq!(third["with_vectors"], 10, "{third}");
        let hit = |id: i64| {
            third["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["id"] == id)
                .unwrap()
                .clone()
        };
        assert!(hit(2)["dense_cosine"].is_null(), "stale vector not scored");
        assert!(hit(3)["dense_cosine"].is_number());
    }

    /// A file database with the two tables the caches read, so `matrix` and the clean-state checks work on it.
    fn cache_db(dir: &Path) -> Connection {
        let c = Connection::open(dir.join("c.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE embeddings(model TEXT, kind TEXT, id INTEGER, signature TEXT, vector BLOB);",
        )
        .unwrap();
        c
    }

    /// The `embedding_state` table without its triggers (they watch tables these tests do not create).
    fn state_table_only() -> &'static str {
        EMBEDDING_STATE_SCHEMA
            .split("CREATE TRIGGER")
            .next()
            .unwrap()
    }

    #[test]
    fn a_failed_dirty_mark_is_an_error_and_drops_the_clean_cache() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        c.execute_batch(state_table_only()).unwrap();
        let db_path = c.path().unwrap().to_string();
        record_needs_rebuild_clean(&c, &db_path, "m");
        assert_eq!(NEEDS_REBUILD_CLEAN.get().unwrap().lock().unwrap().len(), 1);
        // An open transaction makes `BEGIN IMMEDIATE` fail, as a busy database or an I/O error would.
        c.execute_batch("BEGIN").unwrap();
        assert!(mark_dirty_embedding_state(&c, &db_path, "m").is_err());
        c.execute_batch("ROLLBACK").unwrap();
        assert!(
            NEEDS_REBUILD_CLEAN
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .is_empty(),
            "a failed mark must not leave the clean fast path in place"
        );
    }

    #[test]
    fn a_dirty_mark_bumps_the_counter() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        c.execute_batch(state_table_only()).unwrap();
        c.execute(
            "INSERT INTO embedding_state VALUES('m','h',0,0,0,0,0,0,0,0,0,0,0,0,0)",
            [],
        )
        .unwrap();
        mark_dirty_embedding_state(&c, "x.db", "m").unwrap();
        let dirty: i64 = c
            .query_row("SELECT dirty FROM embedding_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirty, 1);
    }

    #[test]
    fn resident_matrices_are_capped_and_evict_the_least_recently_used() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        let held = || -> HashSet<String> {
            MATRICES
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .keys()
                .map(|k| k.2.clone())
                .collect()
        };
        for i in 0..MAX_MATRICES {
            matrix(&c, &format!("m{i}")).unwrap();
        }
        assert_eq!(held().len(), MAX_MATRICES);
        matrix(&c, "m0").unwrap(); // m0 is now the most recently used, m1 the least
        matrix(&c, "extra").unwrap();
        let after = held();
        assert_eq!(after.len(), MAX_MATRICES, "{after:?}");
        assert!(after.contains("m0") && after.contains("extra"));
        assert!(!after.contains("m1"), "the least recently used goes first");
        for i in 0..3 * MAX_MATRICES {
            matrix(&c, &format!("more{i}")).unwrap();
        }
        assert_eq!(held().len(), MAX_MATRICES);
    }

    #[test]
    fn the_clean_state_cache_is_capped() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        let db_path = c.path().unwrap().to_string();
        for i in 0..3 * MAX_CLEAN_ENTRIES {
            record_needs_rebuild_clean(&c, &db_path, &format!("m{i}"));
        }
        let map = NEEDS_REBUILD_CLEAN.get().unwrap().lock().unwrap();
        assert_eq!(map.len(), MAX_CLEAN_ENTRIES);
        let newest = format!("m{}", 3 * MAX_CLEAN_ENTRIES - 1);
        assert!(
            map.contains_key(&(db_path, db_application_id(&c).unwrap(), newest)),
            "the newest entry stays"
        );
    }

    #[test]
    fn unload_drops_the_matrices_the_checks_the_query_vectors_and_the_open_indexes() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 5);
        go(&c, &model).unwrap();
        let held = || {
            (
                MATRICES.get().map_or(0, |m| m.lock().unwrap().len()),
                VERIFIED.get().map_or(0, |m| m.lock().unwrap().len()),
            )
        };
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
    fn needs_rebuild_covers_clean_dirty_and_manifest_cases() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../artifacts/models/minilm")
            });
        if !fixture.join("manifest.json").is_file() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let model = t.path().join("model");
        std::fs::create_dir(&model).unwrap();
        for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
            std::fs::copy(fixture.join(name), model.join(name)).unwrap();
        }
        let db_path = t.path().join("nr.db");
        let mut c = crate::store::open(&db_path, true).unwrap();

        // Empty DB with no embedding_models row needs rebuild.
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Insert a chunk + a record and rebuild.
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&tx, 1, "H1", None, 1, "Chunk one.", "").unwrap();
        tx.execute(
            "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1','{\"body\":\"hello\"}','rsha1','validated',1)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Mismatched helper_sha256 -> needs rebuild.
        c.execute("UPDATE embedding_models SET helper_sha256='stale'", [])
            .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        c.execute(
            "UPDATE embedding_models SET helper_sha256=?1",
            [helper_hash().unwrap()],
        )
        .unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Old chunk signature needing migration -> needs rebuild.
        let (id_str, _) = identity(&model).unwrap();
        let old_sig = old_chunk_signature("h1", 1, &chunk_text("H1", "Chunk one."));
        c.execute(
            "UPDATE embeddings SET signature=?1 WHERE model=?2 AND kind='chunk' AND id=1",
            params![old_sig, id_str],
        )
        .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Stale embedding needing removal -> needs rebuild.
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',999,'sig',X'0000803f')",
            [&id_str],
        )
        .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Modified record revision -> needs rebuild.
        c.execute("UPDATE records SET revision=2 WHERE id=1", [])
            .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Empty model artifact file -> returns true without hashing.
        let empty_model = t.path().join("empty_model");
        std::fs::create_dir(&empty_model).unwrap();
        std::fs::copy(
            fixture.join("manifest.json"),
            empty_model.join("manifest.json"),
        )
        .unwrap();
        std::fs::copy(
            fixture.join("tokenizer.json"),
            empty_model.join("tokenizer.json"),
        )
        .unwrap();
        std::fs::write(empty_model.join("model.onnx"), b"").unwrap();
        assert!(needs_rebuild(&c, &[empty_model]).unwrap());

        // llama.cpp manifest when built without --features llama -> returns true.
        if cfg!(not(feature = "llama")) {
            let gguf_model = t.path().join("gguf_model");
            std::fs::create_dir(&gguf_model).unwrap();
            std::fs::write(
                gguf_model.join("manifest.json"),
                r#"{"runtime":"llama.cpp","dimension":384,"pooling":"mean","query_prefix":"","passage_prefix":"","max_length":512,"files":{"model.gguf":{"sha256":"abc"}}}"#,
            )
            .unwrap();
            std::fs::write(gguf_model.join("model.gguf"), b"dummy").unwrap();
            assert!(needs_rebuild(&c, &[gguf_model]).unwrap());
        }
    }

    #[test]
    fn zero_work_rebuild_and_needs_rebuild_acquire_no_write_locks() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../artifacts/models/minilm")
            });
        if !fixture.join("manifest.json").is_file() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let model = t.path().join("model");
        std::fs::create_dir(&model).unwrap();
        for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
            std::fs::copy(fixture.join(name), model.join(name)).unwrap();
        }
        let db_path = t.path().join("zw.db");
        let mut c = crate::store::open(&db_path, true).unwrap();
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&tx, 1, "H1", None, 1, "Clean chunk.", "").unwrap();
        tx.commit().unwrap();
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();

        // Hold an active BEGIN IMMEDIATE write lock on a second connection.
        let writer = crate::store::open(&db_path, false).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        // Both needs_rebuild and zero-work rebuild must succeed without blocking or failing on SQLITE_BUSY,
        // and also succeed under PRAGMA query_only = ON (proving zero write transactions).
        c.execute_batch("PRAGMA query_only = ON").unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        let r = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert_eq!(r["embedded"], 0);
        assert_eq!(r["models"][0]["reused"], 1);
        c.execute_batch("PRAGMA query_only = OFF").unwrap();
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn similar_chunks_averages_models_respects_threshold_and_skips_private_or_stale() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("sim.db");
        let c = crate::store::open(&db, true).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let unit = |cos: f64| -> Vec<f64> {
            let mut v = vec![0.0; DIM];
            v[0] = cos;
            v[1] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        let add = |sid: i64, status: &str, scope: &str, text: &str| -> i64 {
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'memory:a',?2,'h',1,?3,'memory-v1')",
                params![sid, format!("memory:{sid}"), status],
            )
            .unwrap();
            c.execute(
                "INSERT INTO memories VALUES(?1,'fact',?2,'2026-11-25',NULL,NULL)",
                params![sid, scope],
            )
            .unwrap();
            crate::store::add_chunk(&c, sid, "H", None, 1, text, "").unwrap();
            c.query_row("SELECT id FROM chunks WHERE source_id=?1", [sid], |r| {
                r.get(0)
            })
            .unwrap()
        };
        let target = add(1, "indexed", "alpha", "Target fact");
        let high = add(2, "indexed", "alpha", "High similarity fact");
        let mid = add(3, "indexed", "alpha", "Mean above threshold");
        let low = add(4, "indexed", "alpha", "Mean below threshold");
        let personal = add(5, "indexed", "personal", "Private personal fact");
        let retired = add(6, "superseded", "alpha", "Superseded fact");
        let stale = add(7, "indexed", "alpha", "Mismatched signature fact");

        let seed = |cid: i64, text: &str, c1: f64, c2: f64, bad_m2_sig: bool| {
            let sig = chunk_vector_signature("H", text);
            let sig2 = if bad_m2_sig {
                "wrong-sig".to_string()
            } else {
                sig.clone()
            };
            c.execute(
                "INSERT INTO embeddings VALUES('m1','chunk',?1,?2,?3)",
                params![cid, sig, quantize_vector(&unit(c1))],
            )
            .unwrap();
            c.execute(
                "INSERT INTO embeddings VALUES('m2','chunk',?1,?2,?3)",
                params![cid, sig2, quantize_vector(&unit(c2))],
            )
            .unwrap();
        };
        seed(target, "Target fact", 1.0, 1.0, false);
        seed(high, "High similarity fact", 0.95, 0.93, false); // mean 0.94
        seed(mid, "Mean above threshold", 0.90, 0.80, false); // mean 0.85
        seed(low, "Mean below threshold", 0.85, 0.70, false); // mean 0.775
        seed(personal, "Private personal fact", 1.0, 1.0, false);
        seed(retired, "Superseded fact", 1.0, 1.0, false);
        seed(stale, "Mismatched signature fact", 1.0, 1.0, true);

        let cands: HashSet<i64> = [target, high, mid, low, personal, retired, stale]
            .into_iter()
            .collect();
        let got = similar_chunks(
            &c,
            &["m1".to_string(), "m2".to_string()],
            &[target],
            &cands,
            0.80,
            5,
        )
        .unwrap();
        let hits = &got[&target];
        let ids: Vec<i64> = hits.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![high, mid]);
        assert!((hits[0].1 - 0.94).abs() < 0.01);
        assert!((hits[1].1 - 0.85).abs() < 0.01);

        // Missing model identity gracefully returns empty.
        let missing = similar_chunks(
            &c,
            &["no-such-model".to_string()],
            &[target],
            &cands,
            0.80,
            5,
        )
        .unwrap();
        assert!(missing.is_empty());
    }
}

/// #77: global content-addressed int8 embedding cache integration with `semantic::rebuild`.
#[cfg(test)]
mod embed_cache_tests {
    use super::*;
    use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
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

    fn deterministic_vec(model_sha: &str, text: &str, dim: usize) -> Vec<f64> {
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
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    pub(super) fn make_fake_encoder(
        calls: Arc<AtomicUsize>,
    ) -> impl FnMut(&Path, &[String], &str) -> Result<Encoded> {
        move |model: &Path, texts: &[String], _kind: &str| {
            calls.fetch_add(texts.len(), Ordering::SeqCst);
            let (model_sha256, manifest) = identity(model)?;
            let dim = ManifestView::parse(&manifest)?.dimension().unwrap() as usize;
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

    #[test]
    fn global_cache_cross_corpus_hit_runs_zero_inference_and_preserves_exact_rankings() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (model_id, _) = identity(&model).unwrap();
        let state_dir = t.path().join("state");
        let cache =
            EmbedCache::open(&state_dir.join(CACHE_FILENAME), CacheConfig::default()).unwrap();

        let v1_chunks: Vec<(&str, &str)> = vec![
            (
                "Install",
                "Run cargo build to compile the Rust project cleanly.",
            ),
            (
                "Routing",
                "Configure HTTP routes with query parameters and middleware.",
            ),
            (
                "Caching",
                "Content addressed caches reuse vectors by SHA-256 digest.",
            ),
            (
                "Testing",
                "Write deterministic unit tests with isolated temp directories.",
            ),
            (
                "Storage",
                "SQLite WAL mode allows concurrent readers alongside one writer.",
            ),
            (
                "Hooks",
                "React useEffect synchronizes components with external systems.",
            ),
            (
                "State",
                "React useState returns a stateful value and an updater function.",
            ),
            (
                "Memo",
                "React useMemo caches expensive derived calculations between renders.",
            ),
            (
                "Refs",
                "React useRef persists mutable values without triggering rerenders.",
            ),
            (
                "Context",
                "React useContext reads values provided higher in the tree.",
            ),
        ];
        // Simulated v1 -> v2 upgrade: 7 unchanged chunks, 3 modified chunks.
        let v2_chunks: Vec<(&str, &str)> = vec![
            v1_chunks[0],
            v1_chunks[1],
            v1_chunks[2],
            v1_chunks[3],
            v1_chunks[4],
            v1_chunks[5],
            v1_chunks[6],
            (
                "Memo",
                "React 19 compiler automatically memoizes component calculations.",
            ),
            (
                "Actions",
                "React 19 Actions handle async form transitions and pending state.",
            ),
            (
                "Use",
                "React 19 use API reads promises and context conditionally in render.",
            ),
        ];

        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        // 1. Cold rebuild of v1 populates the global cache.
        let mut c1 = seed_doc_chunks(&t.path().join("v1.db"), &v1_chunks);
        let r1 = rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 10);
        assert_eq!(r1["cache_hits"], 0);
        assert_eq!(r1["cache_misses"], 10);
        assert_eq!(calls.load(Ordering::SeqCst), 10);

        // 2. Warm rebuild of v2 reuses 7 unchanged chunks from cache and encodes only 3.
        calls.store(0, Ordering::SeqCst);
        let mut c2_warm = seed_doc_chunks(&t.path().join("v2_warm.db"), &v2_chunks);
        let r2 = rebuild_batches_with_encoder(
            &mut c2_warm,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["embedded"], 3);
        assert_eq!(r2["cache_hits"], 7);
        assert_eq!(r2["cache_misses"], 3);
        assert_eq!(r2["models"][0]["reused"], 7);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "encoder must run only on the 3 cache misses"
        );

        // 3. Second worktree / re-crawl with 100% overlap: production `rebuild_in_state`
        // completes with ZERO encoder sessions (dummy model.onnx would fail if ONNX loaded!).
        let mut c2_worktree = seed_doc_chunks(&t.path().join("v2_worktree.db"), &v2_chunks);
        let r3 =
            rebuild_in_state(&mut c2_worktree, std::slice::from_ref(&model), &state_dir).unwrap();
        assert_eq!(r3["embedded"], 0);
        assert_eq!(r3["cache_hits"], 10);
        assert_eq!(r3["cache_misses"], 0);
        assert_eq!(r3["models"][0]["reused"], 10);
        assert_eq!(
            loaded_sessions(&model),
            None,
            "100% cache hit must allocate zero encoder sessions"
        );

        // 4. Cold reference build of v2 (separate empty cache) produces byte-identical vectors
        // and identical hybrid search rankings & scores as warm cache reuse.
        let empty_cache =
            EmbedCache::open(&t.path().join("cold-cache.db"), CacheConfig::default()).unwrap();
        let mut c2_cold = seed_doc_chunks(&t.path().join("v2_cold.db"), &v2_chunks);
        rebuild_batches_with_encoder(
            &mut c2_cold,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&empty_cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        let blobs = |conn: &Connection| -> Vec<(i64, String, Vec<u8>)> {
            conn.prepare("SELECT id, signature, vector FROM embeddings ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(blobs(&c2_cold), blobs(&c2_warm));
        assert_eq!(blobs(&c2_cold), blobs(&c2_worktree));

        // Seed query vectors in QUERY_VECTORS so `search` uses the synthetic model without ONNX.
        for q in [
            "React 19 Actions",
            "SQLite WAL concurrent",
            "content addressed",
        ] {
            let qv = deterministic_vec(&model_id, q, DIM);
            QUERY_VECTORS
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .push(((model_id.clone(), q.to_string()), Arc::new(qv)));
            let f = crate::records::Filters::default();
            let cold_res = search(&c2_cold, q, 10, &f, std::slice::from_ref(&model)).unwrap();
            let warm_res = search(&c2_warm, q, 10, &f, std::slice::from_ref(&model)).unwrap();
            let wt_res = search(&c2_worktree, q, 10, &f, std::slice::from_ref(&model)).unwrap();
            let cold_arr = cold_res["results"].as_array().unwrap();
            let warm_arr = warm_res["results"].as_array().unwrap();
            let wt_arr = wt_res["results"].as_array().unwrap();
            assert_eq!(cold_arr.len(), warm_arr.len(), "query={q}");
            assert_eq!(cold_arr.len(), wt_arr.len(), "query={q}");
            for (label, other) in [("warm", warm_arr), ("worktree", wt_arr)] {
                for (a, b) in cold_arr.iter().zip(other.iter()) {
                    assert_eq!(a["id"], b["id"], "query={q} ({label}) rank mismatch");
                    assert_eq!(
                        a["dense_cosine"], b["dense_cosine"],
                        "query={q} ({label}) dense_cosine must be bit-identical"
                    );
                    let fa = a["fusion_score"].as_f64().unwrap();
                    let fb = b["fusion_score"].as_f64().unwrap();
                    assert!(
                        (fa - fb).abs() < 1e-5,
                        "query={q} ({label}) fusion_score drift: {fa} vs {fb}"
                    );
                }
            }
        }
        unload();
    }

    #[test]
    fn global_cache_enforces_strict_model_sha256_isolation() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model_a = make_synthetic_model(t.path(), "model-a", DIM);
        let model_b = make_synthetic_model(t.path(), "model-b", DIM);
        let (id_a, _) = identity(&model_a).unwrap();
        let (id_b, _) = identity(&model_b).unwrap();
        assert_ne!(id_a, id_b);

        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let chunks = [("Intro", "Shared documentation paragraph across models.")];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c1 = seed_doc_chunks(&t.path().join("c1.db"), &chunks);
        let r1 = rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model_a),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 1);
        assert_eq!(r1["cache_hits"], 0);

        // Same text rebuilt with model_b must NOT hit model_a's cached vector.
        calls.store(0, Ordering::SeqCst);
        let mut c2 = seed_doc_chunks(&t.path().join("c2.db"), &chunks);
        let r2 = rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model_b),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["embedded"], 1);
        assert_eq!(r2["cache_hits"], 0);
        assert_eq!(r2["cache_misses"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let va: Vec<u8> = c1
            .query_row("SELECT vector FROM embeddings WHERE id=1", [], |r| r.get(0))
            .unwrap();
        let vb: Vec<u8> = c2
            .query_row("SELECT vector FROM embeddings WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_ne!(va, vb, "distinct models must store distinct vectors");
    }

    #[test]
    fn global_cache_corrupt_entry_fails_open_and_recovers_and_tampered_model_fails() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let cache_path = t.path().join("state").join(CACHE_FILENAME);
        let cache = EmbedCache::open(&cache_path, CacheConfig::default()).unwrap();

        let chunks = [
            ("One", "First cached documentation chunk."),
            ("Two", "Second cached documentation chunk."),
            ("Three", "Third cached documentation chunk."),
        ];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c1 = seed_doc_chunks(&t.path().join("c1.db"), &chunks);
        rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        // Corrupt chunk Two in the cache DB.
        let bad_sig = chunk_vector_signature("Two", "Second cached documentation chunk.");
        let raw = Connection::open(&cache_path).unwrap();
        raw.execute(
            "UPDATE embed_cache SET vector=zeroblob(388) WHERE content_key=?1",
            [&bad_sig],
        )
        .unwrap();
        drop(raw);

        // Rebuild c2: One and Three hit cache; Two fails open, falls back to encoder, and recovers cache.
        calls.store(0, Ordering::SeqCst);
        let mut c2 = seed_doc_chunks(&t.path().join("c2.db"), &chunks);
        let r2 = rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["cache_hits"], 2);
        assert_eq!(r2["cache_misses"], 1);
        assert_eq!(r2["embedded"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Rebuild c3: Two is now healed in the cache -> 100% cache hit, 0 inference.
        calls.store(0, Ordering::SeqCst);
        let mut c3 = seed_doc_chunks(&t.path().join("c3.db"), &chunks);
        let r3 = rebuild_batches_with_encoder(
            &mut c3,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r3["cache_hits"], 3);
        assert_eq!(r3["cache_misses"], 0);
        assert_eq!(r3["embedded"], 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Tampering with model.onnx must still fail even on a 100% cache hit.
        std::fs::write(model.join("model.onnx"), b"tampered-weights").unwrap();
        let mut c4 = seed_doc_chunks(&t.path().join("c4.db"), &chunks);
        let err = rebuild_in_state(
            &mut c4,
            std::slice::from_ref(&model),
            &t.path().join("state"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("hash mismatch"), "unexpected error: {err}");
        let rows: i64 = c4
            .query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "failed verification must not write embeddings");
    }

    #[test]
    fn global_cache_never_reads_or_writes_personal_scope_memories() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (model_id, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

        let db1 = t.path().join("mem1.db");
        let mut c1 = crate::store::open(&db1, true).unwrap();
        let add_mem = |c: &Connection, sid: i64, scope: &str, text: &str| {
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'memory:a',?2,'h',1,'indexed','memory-v1')",
                params![sid, format!("memory:{sid}")],
            )
            .unwrap();
            c.execute(
                "INSERT INTO memories VALUES(?1,'fact',?2,'2026-11-25',NULL,NULL)",
                params![sid, scope],
            )
            .unwrap();
            crate::store::add_chunk(c, sid, "Memory", None, 1, text, "Memory").unwrap();
        };
        add_mem(&c1, 1, "personal", "Private passport number 000-111.");
        add_mem(&c1, 2, " Personal \t", "Private medical appointment note.");
        add_mem(&c1, 3, "footnote", "Public project architecture decision.");
        // Regular non-memory doc chunk.
        c1.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/a.md','h4',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(
            &c1,
            4,
            "Guide",
            None,
            1,
            "Public documentation text.",
            "Guide",
        )
        .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let r1 = rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 4);
        assert_eq!(r1["cache_hits"], 0);
        // Only the 2 non-personal chunks (sid 3 and sid 4) consulted the cache.
        assert_eq!(r1["cache_misses"], 2);
        assert_eq!(cache.stats().unwrap().entries, 2);

        let p1_sig = chunk_vector_signature("Memory", "Private passport number 000-111.");
        let p2_sig = chunk_vector_signature("Memory", "Private medical appointment note.");
        let pub_sig = chunk_vector_signature("Memory", "Public project architecture decision.");
        let doc_sig = chunk_vector_signature("Guide", "Public documentation text.");

        let check = cache.get_batch(
            &model_id,
            embedding_recipe(),
            DIM,
            &[&p1_sig, &p2_sig, &pub_sig, &doc_sig],
        );
        assert!(
            !check.hits.contains_key(&p1_sig),
            "personal chunk must never be cached"
        );
        assert!(
            !check.hits.contains_key(&p2_sig),
            "trimmed/cased personal chunk must never be cached"
        );
        assert!(check.hits.contains_key(&pub_sig));
        assert!(check.hits.contains_key(&doc_sig));

        // Even if an attacker or coincidental public corpus pre-seeded the cache with identical text,
        // a personal scope chunk must NEVER read from the global cache.
        let seeded_blob = quantize_vector(&deterministic_vec(&model_id, "seeded", DIM));
        cache
            .put_batch(
                &model_id,
                embedding_recipe(),
                DIM,
                &[(&p1_sig, &seeded_blob)],
            )
            .unwrap();

        calls.store(0, Ordering::SeqCst);
        let db2 = t.path().join("mem2.db");
        let mut c2 = crate::store::open(&db2, true).unwrap();
        add_mem(&c2, 1, "personal", "Private passport number 000-111.");
        let r2 = rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(
            r2["cache_hits"], 0,
            "personal chunk must never read from cache"
        );
        assert_eq!(
            r2["cache_misses"], 0,
            "personal chunk must bypass cache entirely"
        );
        assert_eq!(r2["embedded"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn global_cache_lru_eviction_behaves_deterministically_across_rebuilds() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let cache = EmbedCache::open(
            &t.path().join(CACHE_FILENAME),
            CacheConfig {
                max_entries: 3,
                max_bytes: u64::MAX,
            },
        )
        .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        // Fill cache with 3 entries: c0, c1, c2.
        let mut a = seed_doc_chunks(
            &t.path().join("a.db"),
            &[("H0", "chunk 0"), ("H1", "chunk 1"), ("H2", "chunk 2")],
        );
        rebuild_batches_with_encoder(
            &mut a,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        // Touch c0 via a cache hit so c1 becomes the oldest entry.
        let mut b = seed_doc_chunks(&t.path().join("b.db"), &[("H0", "chunk 0")]);
        let rb = rebuild_batches_with_encoder(
            &mut b,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(rb["cache_hits"], 1);

        // Insert c3 -> evicts c1, keeping c0, c2, c3.
        let mut c = seed_doc_chunks(&t.path().join("c.db"), &[("H3", "chunk 3")]);
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(cache.stats().unwrap().entries, 3);

        // Verify c0, c2, c3 hit and c1 misses.
        calls.store(0, Ordering::SeqCst);
        let mut d = seed_doc_chunks(
            &t.path().join("d.db"),
            &[
                ("H0", "chunk 0"),
                ("H1", "chunk 1"),
                ("H2", "chunk 2"),
                ("H3", "chunk 3"),
            ],
        );
        let rd = rebuild_batches_with_encoder(
            &mut d,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(rd["cache_hits"], 3);
        assert_eq!(rd["cache_misses"], 1);
        assert_eq!(rd["embedded"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Release-mode benchmark for #77: measures global cache lookup/write-back overhead and
    /// simulated cross-version doc upgrade (44.2% reuse matching DOC-20 Sphinx overlap and 100%
    /// worktree/re-crawl reuse) on an isolated fixture.
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_global_embed_cache_77 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_global_embed_cache_77() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_global_embed_cache_77 (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let n = 2_000usize;
        let overlap = 884usize; // 44.2% reuse (DOC-20 Sphinx cross-version median)

        for &dim in &[384usize, 768usize] {
            let model = make_synthetic_model(t.path(), &format!("bench-m-{dim}"), dim);
            let (model_id, _) = identity(&model).unwrap();
            let cache_path = t.path().join(format!("bench-cache-{dim}.db"));
            let cache = EmbedCache::open(&cache_path, CacheConfig::default()).unwrap();

            let v1_owned: Vec<(String, String)> = (0..n)
                .map(|i| {
                    (
                        format!("Section {i}"),
                        format!(
                            "Documentation chunk {i} explaining API behavior, defaults, and edge cases."
                        ),
                    )
                })
                .collect();
            let v2_owned: Vec<(String, String)> = (0..n)
                .map(|i| {
                    if i < overlap {
                        v1_owned[i].clone()
                    } else {
                        (
                            format!("Section {i}"),
                            format!(
                                "Updated v2 documentation chunk {i} with revised options and migration notes."
                            ),
                        )
                    }
                })
                .collect();
            let v1_refs: Vec<(&str, &str)> = v1_owned
                .iter()
                .map(|(h, b)| (h.as_str(), b.as_str()))
                .collect();
            let v2_refs: Vec<(&str, &str)> = v2_owned
                .iter()
                .map(|(h, b)| (h.as_str(), b.as_str()))
                .collect();

            // Pre-compute quantized blobs to isolate pure cache overhead + rebuild plumbing.
            let v1_sigs: Vec<String> = v1_refs
                .iter()
                .map(|(h, b)| chunk_vector_signature(h, b))
                .collect();
            let v1_blobs: Vec<Vec<u8>> = v1_refs
                .iter()
                .map(|(h, b)| {
                    quantize_vector(&deterministic_vec(&model_id, &chunk_text(h, b), dim))
                })
                .collect();
            let put_pairs: Vec<(&str, &[u8])> = v1_sigs
                .iter()
                .zip(&v1_blobs)
                .map(|(s, b)| (s.as_str(), b.as_slice()))
                .collect();

            let t_put = std::time::Instant::now();
            let written = cache
                .put_batch(&model_id, embedding_recipe(), dim, &put_pairs)
                .unwrap();
            let put_ms = t_put.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(written, n);

            let key_refs: Vec<&str> = v1_sigs.iter().map(String::as_str).collect();
            let t_get = std::time::Instant::now();
            let got = cache.get_batch(&model_id, embedding_recipe(), dim, &key_refs);
            let get_ms = t_get.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(got.hits.len(), n);

            // 100% cache-hit worktree rebuild (zero inference, pure SQLite cache -> target DB).
            let mut c_wt = seed_doc_chunks(&t.path().join(format!("wt-{dim}.db")), &v1_refs);
            let t_wt = std::time::Instant::now();
            let r_wt = rebuild_batches_with_encoder(
                &mut c_wt,
                std::slice::from_ref(&model),
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut |_, _, _| bail!("encoder must not run on 100% cache hit"),
            )
            .unwrap();
            let wt_ms = t_wt.elapsed().as_secs_f64() * 1000.0;

            // 44.2% overlap doc upgrade rebuild (measures exact re-embed reduction).
            let calls = Arc::new(AtomicUsize::new(0));
            let mut fake = make_fake_encoder(Arc::clone(&calls));
            let mut c_v2 = seed_doc_chunks(&t.path().join(format!("v2-{dim}.db")), &v2_refs);
            let r_v2 = rebuild_batches_with_encoder(
                &mut c_v2,
                std::slice::from_ref(&model),
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut fake,
            )
            .unwrap();
            let stats = cache.stats().unwrap();
            let db_bytes = std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
            println!(
                "BENCH_77 dim={dim} n={n}: put_{n}={put_ms:.2}ms get_{n}={get_ms:.2}ms worktree_100pct_hit={wt_ms:.2}ms ({:.0} chunks/s) upgrade_hits={} upgrade_embedded={} reduction={:.2}% cache_entries={} cache_logical_bytes={} cache_file_bytes={}",
                n as f64 / (wt_ms / 1000.0),
                r_v2["cache_hits"],
                r_v2["embedded"],
                100.0 * (r_v2["cache_hits"].as_u64().unwrap() as f64) / (n as f64),
                stats.entries,
                stats.bytes,
                db_bytes,
            );
            assert_eq!(r_wt["cache_hits"], n);
            assert_eq!(r_wt["embedded"], 0);
            assert_eq!(r_v2["cache_hits"], overlap);
            assert_eq!(r_v2["embedded"], n - overlap);
            assert_eq!(calls.load(Ordering::SeqCst), n - overlap);
        }
    }

    #[test]
    fn scan_cursor_matches_binary_search_for_shifted_omitted_and_sparse_keys() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut unit = |dim: usize| -> Vec<f64> {
            let mut v = Vec::with_capacity(dim);
            for _ in 0..dim {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                v.push(((rng >> 11) as f64 / ((1u64 << 53) as f64)) * 2.0 - 1.0);
            }
            let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
            v.iter_mut().for_each(|x| *x /= norm);
            v
        };
        let dim = 64usize;
        let q1 = unit(dim);
        let q2 = unit(dim);

        let mut m0 = Matrix {
            dim,
            keys: Vec::new(),
            sigs: SigStore::default(),
            scale: Vec::new(),
            q: Vec::new(),
        };
        let mut m1 = Matrix {
            dim,
            keys: Vec::new(),
            sigs: SigStore::default(),
            scale: Vec::new(),
            q: Vec::new(),
        };

        // Main keys in m0; m1 gets shifted leading rows, sparse gaps, omitted keys, and mismatched sigs.
        let mut m1_rows = Vec::new();
        for extra in 1..=5i64 {
            m1_rows.push(((0, extra), Arc::from("extra"), quantize(&unit(dim))));
        }
        for i in 0..160i64 {
            let kind = u8::from(i >= 130);
            let id = 100 + i * 3;
            let sig: Arc<str> = Arc::from(format!("sig-{kind}-{id}"));
            let b0 = quantize(&unit(dim));
            m0.keys.push((kind, id));
            m0.sigs.push(&sig);
            m0.scale
                .push(f32::from_le_bytes(b0[..4].try_into().unwrap()));
            m0.q.extend(b0[4..].iter().map(|&x| x as i8));

            if i == 40 {
                for g in 1..=25 {
                    m1_rows.push(((kind, id + g), Arc::from("gap"), quantize(&unit(dim))));
                }
            }
            if i % 9 != 0 {
                m1_rows.push((
                    (kind, id),
                    if i % 15 == 0 {
                        Arc::from("mismatch")
                    } else {
                        sig
                    },
                    quantize(&unit(dim)),
                ));
            }
        }
        m1_rows.sort_by_key(|(k, _, _)| *k);
        m1_rows.dedup_by_key(|(k, _, _)| *k);
        for (k, sig, blob) in m1_rows {
            m1.keys.push(k);
            m1.sigs.push(&sig);
            m1.scale
                .push(f32::from_le_bytes(blob[..4].try_into().unwrap()));
            m1.q.extend(blob[4..].iter().map(|&x| x as i8));
        }

        // Reference via binary_search.
        let mut valid: Vec<bool> = m0
            .keys
            .iter()
            .map(|&(k, id)| k == 1 || !(130..=170).contains(&id))
            .collect();
        let (qi0, qs0) = quantize_query(&q1);
        let (qi1, qs1) = quantize_query(&q2);
        let mut c0 = vec![f32::NAN; m0.keys.len()];
        let mut c1 = vec![f32::NAN; m0.keys.len()];
        for (i, &key) in m0.keys.iter().enumerate() {
            if !valid[i] {
                continue;
            }
            let Some(j) = m1.keys.binary_search(&key).ok() else {
                valid[i] = false;
                continue;
            };
            if m1.sigs[j] != m0.sigs[i] {
                valid[i] = false;
                continue;
            }
            let r0 = &m0.q[i * dim..(i + 1) * dim];
            c0[i] = (dot_i8(r0, &qi0) as f32) * (m0.scale[i] * qs0);
            let r1 = &m1.q[j * dim..(j + 1) * dim];
            c1[i] = (dot_i8(r1, &qi1) as f32) * (m1.scale[j] * qs1);
        }
        for i in 0..m0.keys.len() {
            if !valid[i] {
                c0[i] = f32::NAN;
                c1[i] = f32::NAN;
            }
        }
        let m0 = Arc::new(m0);
        let m1 = Arc::new(m1);
        let expected = Dense::blend(DenseMeta::Matrix(Arc::clone(&m0)), vec![c0, c1]);
        let mats = [m0, m1];
        let qvecs = [q1, q2];
        let keep = |kind: &str, id: i64| kind == "record" || !(130..=170).contains(&id);

        for (threshold, threads) in [(usize::MAX, 1), (0, 4)] {
            let got =
                Dense::scan_with_options(&mats, &qvecs, None, keep, dot_i8, threshold, threads);
            assert_eq!(got.top(50), expected.top(50));
            for i in 0..expected.z.len() {
                if expected.z[i].is_nan() {
                    assert!(got.z[i].is_nan());
                    assert!(got.cos[i].is_nan());
                } else {
                    assert_eq!(got.z[i].to_bits(), expected.z[i].to_bits());
                    assert_eq!(got.cos[i].to_bits(), expected.cos[i].to_bits());
                }
            }
        }
    }

    #[test]
    fn check_blob_integer_dot_validates_norm_bounds() {
        let unit: Vec<f64> = (0..DIM).map(|i| if i == 0 { 1.0 } else { 0.1 }).collect();
        let norm = unit.iter().map(|x| x * x).sum::<f64>().sqrt();
        let unit: Vec<f64> = unit.into_iter().map(|x| x / norm).collect();
        let valid_blob = quantize(&unit);
        assert!(check_blob(&valid_blob).is_ok());

        let orig_scale = f32::from_le_bytes(valid_blob[..4].try_into().unwrap());
        let with_scale = |factor: f32| {
            let mut b = valid_blob.clone();
            b[..4].copy_from_slice(&(orig_scale * factor).to_le_bytes());
            b
        };
        assert!(check_blob(&with_scale(0.97)).is_ok());
        assert!(check_blob(&with_scale(1.03)).is_ok());
        assert!(check_blob(&with_scale(0.90)).is_err());
        assert!(check_blob(&with_scale(1.10)).is_err());
        assert!(check_blob(&with_scale(-1.0)).is_err());
        assert!(check_blob(&with_scale(0.0)).is_err());
        let mut nan_blob = valid_blob.clone();
        nan_blob[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(check_blob(&nan_blob).is_err());
    }

    #[test]
    fn batched_shortlist_spans_multiple_in_batches_and_matches_scan() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("batch_shortlist.db"), true).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let mut lex: HashMap<(u8, i64), f64> = HashMap::new();
        // 610 chunks + 20 records exercises multiple 250-id IN batches.
        let tx = c.unchecked_transaction().unwrap();
        for i in 1..=630i64 {
            let kind_u8 = u8::from(i > 610);
            let kname = if kind_u8 == 1 { "record" } else { "chunk" };
            let id = if kind_u8 == 1 { i - 610 } else { i };
            let v1 = deterministic_vec("m1", &format!("v1-{i}"), DIM);
            let v2 = deterministic_vec("m2", &format!("v2-{i}"), DIM);
            let sig1 = format!("sig-{i}");
            let sig2 = if i % 41 == 0 {
                format!("stale-{i}")
            } else {
                sig1.clone()
            };
            tx.execute(
                "INSERT INTO embeddings VALUES('m1',?1,?2,?3,?4)",
                params![kname, id, sig1, quantize(&v1)],
            )
            .unwrap();
            if i % 53 != 0 {
                tx.execute(
                    "INSERT INTO embeddings VALUES('m2',?1,?2,?3,?4)",
                    params![kname, id, sig2, quantize(&v2)],
                )
                .unwrap();
            }
            lex.insert((kind_u8, id), (i as f64) * 0.5);
        }
        tx.commit().unwrap();

        let qvecs = vec![
            deterministic_vec("m1", "query-1", DIM),
            deterministic_vec("m2", "query-2", DIM),
        ];
        let mats = vec![matrix(&c, "m1").unwrap(), matrix(&c, "m2").unwrap()];
        let recipes = vec![
            (PathBuf::from("m1"), "m1".to_string(), "{}".to_string()),
            (PathBuf::from("m2"), "m2".to_string(), "{}".to_string()),
        ];

        let scan_dense = Dense::scan(&mats, &qvecs, None, |_, _| true);
        let short_dense = Dense::shortlist(&c, &recipes, &qvecs, &lex).unwrap();

        assert_eq!(scan_dense.top(50), short_dense.top(50));
        for &(k, id) in lex.keys() {
            let s = scan_dense.get(&(k, id));
            let h = short_dense.get(&(k, id));
            assert_eq!(s.is_some(), h.is_some(), "presence mismatch on ({k},{id})");
            if let (Some((zs, cs, sigs)), Some((zh, ch, sigh))) = (s, h) {
                assert_eq!(sigs, sigh);
                assert!((zs - zh).abs() < 1e-6 && (cs - ch).abs() < 1e-6);
            }
        }
    }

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

    #[test]
    fn weighted_dense_scan_and_shortlist_match_bit_for_bit() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = crate::store::open(&t.path().join("weighted_shortlist.db"), true).unwrap();
        for m in ["m1", "m2"] {
            c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [m])
                .unwrap();
        }
        let mut lex: HashMap<(u8, i64), f64> = HashMap::new();
        let tx = c.unchecked_transaction().unwrap();
        for i in 1..=280i64 {
            let kind_u8 = u8::from(i > 260);
            let kname = if kind_u8 == 1 { "record" } else { "chunk" };
            let id = if kind_u8 == 1 { i - 260 } else { i };
            let v1 = deterministic_vec("m1", &format!("v1-{i}"), DIM);
            let v2 = deterministic_vec("m2", &format!("v2-{i}"), DIM);
            let sig = format!("sig-{i}");
            tx.execute(
                "INSERT INTO embeddings VALUES('m1',?1,?2,?3,?4)",
                params![kname, id, sig, quantize(&v1)],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO embeddings VALUES('m2',?1,?2,?3,?4)",
                params![kname, id, sig, quantize(&v2)],
            )
            .unwrap();
            lex.insert((kind_u8, id), (i as f64) * 0.25);
        }
        tx.commit().unwrap();

        let qvecs = vec![
            deterministic_vec("m1", "query-1", DIM),
            deterministic_vec("m2", "query-2", DIM),
        ];
        let mats = vec![matrix(&c, "m1").unwrap(), matrix(&c, "m2").unwrap()];
        let recipes = vec![
            (PathBuf::from("m1"), "m1".to_string(), "{}".to_string()),
            (PathBuf::from("m2"), "m2".to_string(), "{}".to_string()),
        ];
        let weights = [1.0, 0.0];
        let scan_w = Dense::scan_weighted(&mats, &qvecs, None, |_, _| true, &weights);
        let short_w = Dense::shortlist_weighted(&c, &recipes, &qvecs, &lex, &weights).unwrap();
        let scan_m1_only = Dense::scan(&mats[..1], &qvecs[..1], None, |_, _| true);
        let scan_equal = Dense::scan(&mats, &qvecs, None, |_, _| true);

        assert_eq!(scan_w.top(50), short_w.top(50));
        assert_eq!(scan_w.top(50), scan_m1_only.top(50));
        for &(k, id) in lex.keys() {
            let (zw, cw, sigw) = scan_w.get(&(k, id)).unwrap();
            let (zh, ch, sigh) = short_w.get(&(k, id)).unwrap();
            let (zm1, _, _) = scan_m1_only.get(&(k, id)).unwrap();
            let (_, ceq, _) = scan_equal.get(&(k, id)).unwrap();
            assert_eq!(sigw, sigh);
            assert_eq!(
                zw.to_bits(),
                zh.to_bits(),
                "scan/shortlist weighted z mismatch on ({k},{id})"
            );
            assert_eq!(
                cw.to_bits(),
                ch.to_bits(),
                "scan/shortlist cos mismatch on ({k},{id})"
            );
            assert_eq!(
                zw.to_bits(),
                zm1.to_bits(),
                "z must match model 0 alone when w=[1,0]"
            );
            assert_eq!(
                cw.to_bits(),
                ceq.to_bits(),
                "dense_cosine must retain unweighted 50/50 mean"
            );
        }
    }

    #[test]
    fn query_vectors_encodes_multiple_models_in_parallel_and_uses_cache() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models");
        let models = [root.join("minilm"), root.join("e5-small")];
        if models.iter().any(|m| !m.join("manifest.json").is_file()) {
            return;
        }
        unload();
        let recipes: Vec<(PathBuf, String, String)> = models
            .iter()
            .map(|m| {
                let (id, man) = identity(m).unwrap();
                (m.clone(), id, man)
            })
            .collect();
        let q = "parallel multi model query encoding";
        let par = query_vectors(&recipes, q).unwrap();
        assert_eq!(par.len(), 2);

        // Warm cache hit matches exact bit-for-bit values.
        let cached = query_vectors(&recipes, q).unwrap();
        assert_eq!(par, cached);

        unload();
        let seq0 = query_vector(&recipes[0].0, &recipes[0].1, q).unwrap();
        let seq1 = query_vector(&recipes[1].0, &recipes[1].1, q).unwrap();
        assert_eq!(par[0], *seq0);
        assert_eq!(par[1], *seq1);
    }

    #[test]
    fn query_vector_single_flight_encodes_once_under_concurrency() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let id = "single-flight-test-model";
        let q = "single flight concurrent query encoding";
        let calls = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(6);
        let vecs: Vec<Arc<Vec<f64>>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        query_vector_with(id, q, || {
                            std::thread::sleep(std::time::Duration::from_millis(30));
                            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                            Ok(vec![n as f64, 0.5, -0.25])
                        })
                        .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "concurrent misses for the same (identity, query) must encode once"
        );
        for v in &vecs {
            assert_eq!(v.as_slice(), &[1.0, 0.5, -0.25]);
        }
    }

    #[test]
    fn verified_from_clean_state_matches_full_verify_and_fails_closed() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (id, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c = seed_doc_chunks(
            &t.path().join("clean_verify.db"),
            &[
                ("H0", "First chunk body text."),
                ("H1", "Second chunk body text."),
            ],
        );
        let mut rebuild = |c: &mut Connection| {
            rebuild_batches_with_encoder(
                c,
                std::slice::from_ref(&model),
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut fake,
            )
            .unwrap();
        };
        rebuild(&mut c);

        let m = matrix(&c, &id).unwrap();
        let fast = verified_from_clean_state(&c, &id, &m)
            .unwrap()
            .expect("clean corpus must use fast verify");
        let full = verify(&c, &m).unwrap();
        assert_eq!(fast.current, full.current);
        assert_eq!(fast.chunks, full.chunks);
        assert_eq!(fast.records, full.records);

        // 1. Modifying a chunk invalidates fast verify.
        c.execute("UPDATE chunks SET text='mutated' WHERE id=1", [])
            .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 2. Modifying source revision invalidates fast verify.
        c.execute("UPDATE sources SET revision=revision+1", [])
            .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 3. Inserting a record invalidates fast verify.
        c.execute(
            "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('fp1','{}','sha','validated',1)",
            [],
        )
        .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 4. Dirtying embedding_state invalidates fast verify.
        c.execute("UPDATE embedding_state SET dirty=1 WHERE model=?1", [&id])
            .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 5. Adding a personal memory invalidates fast verify.
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','memory:99','s99',1,'indexed','memory')",
            [],
        )
        .unwrap();
        let src_id = c.last_insert_rowid();
        c.execute(
            "INSERT INTO chunks(source_id,heading,page,line,text) VALUES(?1,'',NULL,1,'secret')",
            [src_id],
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact','personal','2026-01-01')",
            [src_id],
        )
        .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());

        // 6. Legacy DB without embedding_state falls back to full verify.
        c.execute("DROP TABLE embedding_state", []).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
    }

    #[test]
    fn rebuild_reuses_donor_vectors_without_loading_unrelated_blobs() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c = seed_doc_chunks(
            &t.path().join("donor.db"),
            &[
                ("H0", "Reusable chunk body text."),
                ("H1", "To be deleted chunk."),
                ("H2", "Unchanged third chunk."),
            ],
        );
        let r1 = rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 3);
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Add one duplicate-text chunk (reuses chunk 1's donor blob), one brand-new chunk, and delete chunk 2.
        calls.store(0, Ordering::SeqCst);
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/p4.md','s4',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 4, "H0", None, 1, "Reusable chunk body text.", "H0").unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(5,'docs','docs/p5.md','s5',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 5, "H5", None, 1, "Brand new unique chunk text.", "H5")
            .unwrap();
        c.execute(
            "UPDATE sources SET status='deleted',revision=2 WHERE id=2",
            [],
        )
        .unwrap();

        let r2 = rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["embedded"], 1, "only brand-new chunk should embed: {r2}");
        assert_eq!(r2["models"][0]["reused"], 3);
        assert_eq!(r2["models"][0]["removed"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        let v1: Vec<u8> = c
            .query_row(
                "SELECT vector FROM embeddings WHERE kind='chunk' AND id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let v4: Vec<u8> = c
            .query_row(
                "SELECT vector FROM embeddings WHERE kind='chunk' AND id=4",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v1, v4);
    }

    #[test]
    fn matrix_and_verified_invalidate_on_same_conn_other_conn_new_conn_and_in_memory() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("dv.db");
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (model_id, _) = identity(&model).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

        let mut c1 = seed_doc_chunks(&db_path, &[("H1", "First chunk text.")]);
        rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        unload();

        // Warm same-connection calls skip re-verifying chunk signatures.
        let m1 = matrix(&c1, &model_id).unwrap();
        let v1 = verified(&c1, &model_id, &m1).unwrap();
        let after_first = signatures();
        for _ in 0..4 {
            assert!(Arc::ptr_eq(&m1, &matrix(&c1, &model_id).unwrap()));
            assert!(Arc::ptr_eq(&v1, &verified(&c1, &model_id, &m1).unwrap()));
        }
        assert_eq!(signatures(), after_first);

        // Another connection writes while `c1` is open -> `c1` sees `data_version` change and invalidates.
        let mut c2 = crate::store::open(&db_path, true).unwrap();
        c2.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'docs','docs/p2.md','s2',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c2, 2, "H2", None, 1, "Second chunk text.", "H2").unwrap();
        rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        let m2 = matrix(&c1, &model_id).unwrap();
        assert!(!Arc::ptr_eq(&m1, &m2));
        assert_eq!(m2.keys.len(), 2);
        let v2 = verified(&c1, &model_id, &m2).unwrap();
        assert!(!Arc::ptr_eq(&v1, &v2));
        assert_eq!(v2.chunks.len(), 2);

        // Same-connection write (`total_changes()`) invalidates too, and a brand-new connection sees the change.
        c1.execute("UPDATE chunks SET text='Mutated text' WHERE id=1", [])
            .unwrap();
        let v3 = verified(&c1, &model_id, &m2).unwrap();
        assert!(!v3.current[0]);
        drop(c1);
        drop(c2);

        let c3 = crate::store::open(&db_path, false).unwrap();
        let m3 = matrix(&c3, &model_id).unwrap();
        let v3_ro = verified(&c3, &model_id, &m3).unwrap();
        assert!(!v3_ro.current[0]);
        assert!(v3_ro.current[1]);

        // Two separate in-memory DBs must never share cached matrices/verified state.
        let mem_a = Connection::open_in_memory().unwrap();
        mem_a.execute_batch(MIGRATION).unwrap();
        mem_a
            .execute("INSERT INTO embedding_models VALUES('m','{}','h',384)", [])
            .unwrap();
        mem_a
            .execute(
                "INSERT INTO embeddings VALUES('m','chunk',1,'s',?1)",
                [quantize(&deterministic_vec("m", "a", DIM))],
            )
            .unwrap();
        let mem_b = Connection::open_in_memory().unwrap();
        mem_b.execute_batch(MIGRATION).unwrap();
        assert_eq!(matrix(&mem_a, "m").unwrap().keys.len(), 1);
        assert_eq!(matrix(&mem_b, "m").unwrap().keys.len(), 0);
    }

    #[test]
    fn needs_rebuild_fast_path_and_mutation_detection() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let model_alt = make_synthetic_model(t.path(), "m2", DIM);
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let db_path = t.path().join("fast_nr.db");
        let mut c = seed_doc_chunks(
            &db_path,
            &[
                ("H1", "First chunk text."),
                ("H2", "Second chunk text."),
                ("H3", "Third chunk text."),
            ],
        );
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        // 1. Unchanged fast-path computes ZERO chunk SHA-256 hashes on both warm & fresh read-only connections.
        unload();
        let ro = crate::store::open(&db_path, false).unwrap();
        let sigs_before = signatures();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        ro.execute_batch("PRAGMA query_only = ON").unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        ro.execute_batch("PRAGMA query_only = OFF").unwrap();
        assert_eq!(
            signatures(),
            sigs_before,
            "unchanged fast-path must not SHA-256 hash chunk text"
        );

        // 2. Updated chunk text in place (direct SQL UPDATE without bumping counts/max_id) -> returns true.
        c.execute(
            "UPDATE chunks SET text='Updated first chunk' WHERE id=1",
            [],
        )
        .unwrap();
        unload();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 3. Updated chunk heading -> returns true.
        c.execute("UPDATE chunks SET heading='Changed heading' WHERE id=2", [])
            .unwrap();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 4. New chunk added -> returns true without hashing all existing chunks.
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/p4.md','s4',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 4, "H4", None, 1, "Fourth chunk.", "H4").unwrap();
        let before_new = signatures();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        assert_eq!(signatures(), before_new);
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 5. Deleted chunk / source retired -> returns true.
        c.execute(
            "UPDATE sources SET status='deleted',revision=2 WHERE id=3",
            [],
        )
        .unwrap();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 6. Direct DELETE FROM chunks -> returns true.
        c.execute("DELETE FROM chunks WHERE id=4", []).unwrap();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 7. Model change -> returns true.
        assert!(needs_rebuild(&ro, &[model, model_alt]).unwrap());
    }

    #[test]
    fn two_model_rebuild_hashes_each_chunk_once_and_stores_what_one_model_runs_store() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let models = [
            make_synthetic_model(t.path(), "m1", DIM),
            make_synthetic_model(t.path(), "m2", DIM),
        ];
        let texts: Vec<(String, String)> = (0..40)
            .map(|i| {
                (
                    format!("Heading {i}"),
                    format!("Body of chunk {i}. ").repeat(5),
                )
            })
            .collect();
        let chunks: Vec<(&str, &str)> = texts
            .iter()
            .map(|(h, b)| (h.as_str(), b.as_str()))
            .collect();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));
        let rows = |c: &Connection| -> Vec<(String, i64, String, Vec<u8>)> {
            c.prepare("SELECT model, id, signature, vector FROM embeddings ORDER BY model, id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let cold = |name: &str, models: &[PathBuf]| {
            let mut c = seed_doc_chunks(&t.path().join(name), &chunks);
            let cache = EmbedCache::open(
                &t.path().join(format!("{name}.cache")),
                CacheConfig::default(),
            )
            .unwrap();
            let before = signatures();
            rebuild_batches_with_encoder(
                &mut c,
                models,
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut make_fake_encoder(Arc::new(AtomicUsize::new(0))),
            )
            .unwrap();
            (rows(&c), signatures() - before)
        };

        let (both, signed) = cold("both.db", &models);
        assert_eq!(signed, 40, "each chunk is hashed once, not once per model");
        assert_eq!(both.len(), 80);
        let (first, _) = cold("first.db", &models[..1]);
        let (second, _) = cold("second.db", &models[1..]);
        let separate: Vec<_> = first.into_iter().chain(second).collect();
        let mut both_sorted = both;
        both_sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        let mut separate_sorted = separate;
        separate_sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        assert_eq!(both_sorted, separate_sorted);

        // A second run over the finished database reuses every vector and still hashes each chunk once.
        let mut c = seed_doc_chunks(&t.path().join("warm.db"), &chunks);
        let cache = EmbedCache::open(&t.path().join("warm.cache"), CacheConfig::default()).unwrap();
        rebuild_batches_with_encoder(
            &mut c,
            &models,
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        let before = signatures();
        let r = rebuild_batches_with_encoder(
            &mut c,
            &models,
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r["embedded"], 0);
        assert_eq!(signatures() - before, 40);
    }
}

#[cfg(test)]
mod encoder_pool_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    type Pool = Mutex<HashMap<PathBuf, (String, usize)>>;

    /// #219: a slow load of model A must not stop a cache hit on model B (the pool lock used to be held across the load).
    #[test]
    fn slow_load_does_not_block_a_hit_on_another_model() {
        let pool = Pool::default();
        let gates = LoadGates::default();
        let (a, b) = (Path::new("a"), Path::new("b"));
        assert_eq!(get_or_load(&pool, &gates, b, "sb", || Ok(2)).unwrap(), 2);
        let (started_tx, started_rx) = mpsc::channel();
        let started_tx = Mutex::new(started_tx);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        std::thread::scope(|s| {
            let slow = s.spawn(|| {
                get_or_load(&pool, &gates, a, "sa", || {
                    started_tx.lock().unwrap().send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                    Ok(1)
                })
                .unwrap()
            });
            started_rx.recv().unwrap(); // A is now inside its load
            let hit = get_or_load(&pool, &gates, b, "sb", || panic!("B is cached"));
            let other = get_or_load(&pool, &gates, Path::new("c"), "sc", || Ok(3));
            // These returned while A's load is still parked: neither waited on A.
            assert_eq!((hit.unwrap(), other.unwrap()), (2, 3));
            release_tx.send(()).unwrap();
            assert_eq!(slow.join().unwrap(), 1);
        });
    }

    /// Several threads wanting the same uncached model load it once and all get that one value.
    #[test]
    fn concurrent_loads_of_one_model_run_once() {
        let pool = Pool::default();
        let gates = LoadGates::default();
        let loads = AtomicUsize::new(0);
        let barrier = Barrier::new(4);
        let got: Vec<usize> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        get_or_load(&pool, &gates, Path::new("m"), "sha", || {
                            std::thread::sleep(Duration::from_millis(50));
                            Ok(loads.fetch_add(1, Ordering::SeqCst) + 100)
                        })
                        .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert_eq!(got, vec![100; 4]);
    }

    /// A failed load is not cached (the next caller retries), and a changed manifest hash reloads.
    #[test]
    fn failed_load_is_retried_and_a_new_hash_reloads() {
        let pool = Pool::default();
        let gates = LoadGates::default();
        let m = Path::new("m");
        assert!(get_or_load(&pool, &gates, m, "s1", || anyhow::bail!("boom")).is_err());
        assert!(pool.lock().unwrap().is_empty());
        assert_eq!(get_or_load(&pool, &gates, m, "s1", || Ok(1)).unwrap(), 1);
        assert_eq!(get_or_load(&pool, &gates, m, "s1", || Ok(9)).unwrap(), 1);
        assert_eq!(get_or_load(&pool, &gates, m, "s2", || Ok(2)).unwrap(), 2);
    }

    #[test]
    fn verified_cache_stays_bounded_by_lru() {
        let _cache_guard = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let dir = tempfile::tempdir().unwrap();
        let identity = "test-verified-lru";
        let mut conns = Vec::new();
        let mut keys = Vec::new();
        for i in 0..MAX_VERIFIED {
            let db_path = dir.path().join(format!("db_{i}.sqlite"));
            let c = crate::store::open(&db_path, true).unwrap();
            let m = matrix(&c, identity).unwrap();
            verified(&c, identity, &m).unwrap();
            keys.push(matrix_key(&c, identity).unwrap());
            conns.push((c, m));
        }
        assert!(
            VERIFIED
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .contains_key(&keys[0]),
            "oldest key must still be present before re-touching"
        );
        // Re-touch the first DB on hit so it becomes most-recently-used.
        verified(&conns[0].0, identity, &conns[0].1).unwrap();
        // Trigger one more insertion to evict the least-recently-used entry (keys[1]).
        let extra_path = dir.path().join("db_extra.sqlite");
        let extra_c = crate::store::open(&extra_path, true).unwrap();
        let extra_m = matrix(&extra_c, identity).unwrap();
        verified(&extra_c, identity, &extra_m).unwrap();

        let guard = VERIFIED.get().unwrap().lock().unwrap();
        assert!(
            guard.len() <= MAX_VERIFIED,
            "VERIFIED len {} exceeded {MAX_VERIFIED}",
            guard.len()
        );
        assert!(guard.contains_key(&keys[0]), "re-touched key should remain");
        assert!(!guard.contains_key(&keys[1]), "LRU key should be evicted");
    }

    #[test]
    fn query_vector_gates_drop_to_zero_after_completion() {
        let prefix = "test-query-gate-cleanup";
        for i in 0..105 {
            let q = format!("{prefix}-q-{i}");
            let v = query_vector_with(prefix, &q, || Ok(vec![i as f64])).unwrap();
            assert_eq!(v.as_slice(), &[i as f64]);
        }
        let err = query_vector_with(prefix, "err-q", || anyhow::bail!("encode failed"));
        assert!(err.is_err());

        let gates_len = QUERY_VECTOR_GATES.get().map_or(0, |g| {
            g.lock()
                .unwrap()
                .keys()
                .filter(|(id, _)| id == prefix)
                .count()
        });
        assert_eq!(
            gates_len, 0,
            "QUERY_VECTOR_GATES should drop test keys after completion"
        );

        // Concurrent callers on the same (identity, q) serialize and call encode only once.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(4);
        let q_conc = format!("{prefix}-concurrent");
        let results: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        query_vector_with(prefix, &q_conc, || {
                            std::thread::sleep(Duration::from_millis(30));
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            Ok(vec![42.0 + n as f64])
                        })
                        .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        for r in results {
            assert_eq!(r.as_slice(), &[42.0]);
        }
        let gates_len_after = QUERY_VECTOR_GATES.get().map_or(0, |g| {
            g.lock()
                .unwrap()
                .keys()
                .filter(|(id, _)| id == prefix)
                .count()
        });
        assert_eq!(gates_len_after, 0);
    }

    #[test]
    fn matrix_cache_reloads_on_rowid_reuse() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("rowid_reuse.sqlite");
        let c = crate::store::open(&db_path, true).unwrap();
        let identity = "test-rowid-reuse";
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        let v1 = quantize(&[1.0, 0.0]);
        let v2 = quantize(&[0.0, 1.0]);
        let v3 = quantize(&[0.0, 1.0]);
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sig1',?2)",
            rusqlite::params![identity, v1],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',2,'sig2',?2)",
            rusqlite::params![identity, v2],
        )
        .unwrap();

        let m1 = matrix(&c, identity).unwrap();
        assert_eq!(m1.keys, vec![(0, 1), (0, 2)]);

        // Delete tail row (rowid=2) and insert chunk 3 (SQLite reuses rowid=2).
        c.execute(
            "DELETE FROM embeddings WHERE model=?1 AND kind='chunk' AND id=2",
            [identity],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',3,'sig3',?2)",
            rusqlite::params![identity, v3],
        )
        .unwrap();

        let m2 = matrix(&c, identity).unwrap();
        assert_eq!(
            m2.keys,
            vec![(0, 1), (0, 3)],
            "matrix() must reload when rowid is reused for a new chunk id"
        );
    }

    #[test]
    fn matrix_cache_invalidates_on_same_path_db_swap() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("swap.sqlite");
        let identity = "test-db-swap";
        let va = quantize(&[1.0, 0.0]);
        let vb = quantize(&[0.0, 1.0]);

        {
            let ca = crate::store::open(&db_path, true).unwrap();
            ca.execute_batch("PRAGMA application_id = 101;").unwrap();
            ca.execute(
                "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
                [identity],
            )
            .unwrap();
            ca.execute(
                "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sigA',?2)",
                rusqlite::params![identity, va],
            )
            .unwrap();
            let ma = matrix(&ca, identity).unwrap();
            assert_eq!(&ma.sigs[0], "sigA");
            verified(&ca, identity, &ma).unwrap();
        }

        // Overwrite the same path with a fresh DB having a different application_id
        // but identical (count, max_rowid, ids).
        let swap_tmp = t.path().join("swap_b.sqlite");
        {
            let cb = crate::store::open(&swap_tmp, true).unwrap();
            cb.execute_batch("PRAGMA application_id = 202;").unwrap();
            cb.execute(
                "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
                [identity],
            )
            .unwrap();
            cb.execute(
                "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sigB',?2)",
                rusqlite::params![identity, vb],
            )
            .unwrap();
        }
        std::fs::rename(&swap_tmp, &db_path).unwrap();

        let cb = crate::store::open(&db_path, true).unwrap();
        let mb = matrix(&cb, identity).unwrap();
        assert_eq!(
            &mb.sigs[0], "sigB",
            "matrix() must not serve DB A's cached vector after same-path DB swap"
        );
    }

    #[test]
    fn matrix_cache_invalidates_on_inplace_embedding_update() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("inplace_update.sqlite");
        let c = crate::store::open(&db_path, true).unwrap();
        let identity = "test-inplace-update";
        let v1 = quantize(&[1.0, 0.0]);
        let v2 = quantize(&[0.0, 1.0]);
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sig_old',?2)",
            rusqlite::params![identity, v1],
        )
        .unwrap();

        let m1 = matrix(&c, identity).unwrap();
        assert_eq!(&m1.sigs[0], "sig_old");

        c.execute(
            "UPDATE embeddings SET signature='sig_new', vector=?2 WHERE model=?1 AND kind='chunk' AND id=1",
            rusqlite::params![identity, v2],
        )
        .unwrap();

        let m2 = matrix(&c, identity).unwrap();
        assert_eq!(
            &m2.sigs[0], "sig_new",
            "matrix() must reload after in-place UPDATE of signature/vector"
        );
    }

    #[test]
    fn rebuild_fingerprint_keeps_the_corpus_snapshot_during_a_concurrent_write() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("snapshot.sqlite");
        let reader = crate::store::open(&db_path, true).unwrap();
        let writer = crate::store::open(&db_path, true).unwrap();
        let snapshot = read_snapshot(&reader).unwrap().unwrap();
        assert_eq!(
            corpus_rebuild_fingerprint(&snapshot).unwrap().source_count,
            0
        );

        writer.execute(
            "INSERT INTO sources(root,path,extractor,sha256,revision,status) VALUES ('r','a.md','md','s',1,'indexed')",
            [],
        ).unwrap();

        assert_eq!(
            rebuild_fingerprint(&snapshot, "model")
                .unwrap()
                .source_count,
            0
        );
        drop(snapshot);
        assert_eq!(
            rebuild_fingerprint(&reader, "model").unwrap().source_count,
            1
        );
    }

    #[test]
    fn verified_from_clean_state_rejects_stale_matrix_with_mismatched_max_chunk_id() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("clean_state_mismatch.sqlite");
        let c = crate::store::open(&db_path, true).unwrap();
        let identity = "test-clean-mismatch";
        c.execute_batch(EMBEDDING_STATE_SCHEMA).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,extractor,sha256,revision,status) VALUES ('r','a.md','md','s',1,'indexed')",
            [],
        )
        .unwrap();
        let sid: i64 = c.last_insert_rowid();
        c.execute(
            "INSERT INTO chunks(id,source_id,heading,text,line) VALUES (1,?1,'h','one',1),(3,?1,'h','three',2)",
            [sid],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        let v = quantize(&[1.0, 0.0]);
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'s1',?2),(?1,'chunk',3,'s3',?2)",
            rusqlite::params![identity, v],
        )
        .unwrap();
        let fp = rebuild_fingerprint(&c, identity).unwrap();
        let helper = helper_hash().unwrap();
        c.execute(
            "INSERT INTO embedding_state(model,helper_sha256,live_chunks,max_chunk_id,chunk_seq,source_count,source_rev,record_count,max_record_id,record_rev,emb_chunks,max_emb_chunk_id,emb_records,max_emb_record_id,dirty) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0)",
            rusqlite::params![
                identity,
                helper,
                fp.live_chunks,
                fp.max_chunk_id,
                fp.chunk_seq,
                fp.source_count,
                fp.source_rev,
                fp.record_count,
                fp.max_record_id,
                fp.record_rev,
                fp.emb_chunks,
                fp.max_emb_chunk_id,
                fp.emb_records,
                fp.max_emb_record_id,
            ],
        )
        .unwrap();

        // Stale matrix has 2 keys (1, 2) instead of (1, 3).
        let stale = Matrix {
            dim: 2,
            keys: vec![(0, 1), (0, 2)],
            sigs: SigStore::with_capacity(2),
            scale: vec![1.0, 1.0],
            q: vec![0, 0, 0, 0],
        };
        let res = verified_from_clean_state(&c, identity, &stale).unwrap();
        assert!(
            res.is_none(),
            "verified_from_clean_state must return Ok(None) when matrix max_chunk_id mismatches"
        );
    }

    #[test]
    fn verified_from_clean_state_supports_personal_memories_matching_verify() {
        use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
        use std::sync::atomic::AtomicUsize;

        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let model = embed_cache_tests::make_synthetic_model(t.path(), "personal-fast-verify", 4);
        let (identity, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = embed_cache_tests::make_fake_encoder(Arc::clone(&calls));

        let mut c = embed_cache_tests::seed_doc_chunks(
            &t.path().join("personal_verify.db"),
            &[
                ("Public", "public body text"),
                ("Personal", "personal body text"),
            ],
        );
        // Mark the second source/chunk as a personal memory.
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','personal','2026-01-01')",
            [],
        )
        .unwrap();

        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        let m = matrix(&c, &identity).unwrap();
        let fast = verified_from_clean_state(&c, &identity, &m)
            .unwrap()
            .expect("verified_from_clean_state must return Some when personal memories exist");
        let full = verify(&c, &m).unwrap();
        assert_eq!(fast.current, full.current);
        assert_eq!(fast.chunks, full.chunks);
        assert_eq!(fast.records, full.records);
    }

    #[test]
    fn scan_limit_offset_query_matches_count_boundary() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE embeddings (model TEXT NOT NULL, kind TEXT NOT NULL, id INTEGER NOT NULL, signature TEXT NOT NULL, vector BLOB NOT NULL, PRIMARY KEY (model, kind, id))",
        )
        .unwrap();
        let limit = 3i64;
        for id in 1..=limit {
            c.execute(
                "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',X'0000803f01')",
                [id],
            )
            .unwrap();
        }
        let exceeds = |lim: i64| -> bool {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model='m' LIMIT 1 OFFSET ?1)",
                [lim],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(!exceeds(limit), "exactly limit rows must not exceed");
        assert!(exceeds(limit - 1), "limit rows must exceed limit - 1");
        c.execute(
            "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',X'0000803f01')",
            [limit + 1],
        )
        .unwrap();
        assert!(exceeds(limit), "limit + 1 rows must exceed limit");
    }
}
