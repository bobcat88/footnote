//! Resident encoders (one per model directory) and the query-vector cache.
use super::cache::load_once;
use super::{BATCH, identity};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

pub(super) struct Encoded {
    pub(super) vectors: crate::encoder::Vectors,
    pub(super) model_sha256: String,
    pub(super) truncated_at_limit: usize,
    pub(super) dimension: usize,
}
pub(super) fn check_identity(expected: &str, encoded: &Encoded) -> Result<()> {
    if encoded.model_sha256 != expected {
        bail!("embedding model changed during request; retry with immutable model artifacts");
    }
    Ok(())
}

// ------------------------------------------------------------------ resident encoders
/// One loaded encoder per model directory, for the life of the process (the MCP server, the daemon): loading costs about a second,
/// a query a few milliseconds.
/// Each encoder has its own lock (#152): the pool's lock is held only to find or load one, so requests using different models
/// (the default pair is two) run at the same time instead of queueing behind one lock for every inference. One ONNX session runs
/// one call at a time (`run` takes `&mut self`); more sessions per model would cost its weights in RAM again.
pub(super) type Shared = std::sync::Arc<Mutex<crate::encoder::Encoder>>;
pub(super) static ENCODERS: OnceLock<Mutex<HashMap<PathBuf, (String, Shared)>>> = OnceLock::new();

static EXTRA_HEAP_TRIM: OnceLock<fn()> = OnceLock::new();

/// Register an optional allocator trim hook (such as `mi_collect(true)` when the binary enables
/// `mimalloc`, #964) so `trim_allocator_heap()` can release Rust heap pages too.
pub fn register_heap_trim_hook(hook: fn()) {
    let _ = EXTRA_HEAP_TRIM.set(hook);
}

/// Return freed heap arenas to the OS on glibc Linux and compact the process heap on Windows
/// after dropping ONNX sessions and matrices (#397, #687).
pub(crate) fn trim_allocator_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `malloc_trim` is a standard glibc symbol with C ABI.
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc call taking a scalar pad size and no pointers.
        let _ = unsafe { malloc_trim(0) };
    }
    #[cfg(windows)]
    {
        // SAFETY: `GetProcessHeap` and `HeapCompact` are standard kernel32.dll symbols with stdcall ABI.
        unsafe extern "system" {
            fn GetProcessHeap() -> *mut std::ffi::c_void;
            fn HeapCompact(h_heap: *mut std::ffi::c_void, dw_flags: u32) -> usize;
        }
        // SAFETY: `GetProcessHeap()` takes no arguments and returns the current process's default heap handle (or null on failure).
        let heap = unsafe { GetProcessHeap() };
        if !heap.is_null() {
            // SAFETY: `heap` is the non-null default process heap handle returned by `GetProcessHeap()`, and `0` is the valid default flags value for `HeapCompact`.
            let _ = unsafe { HeapCompact(heap, 0) };
        }
    }
    if let Some(hook) = EXTRA_HEAP_TRIM.get() {
        hook();
    }
}

/// Drop `bulk` ONNX sessions that have been idle for at least `max_idle` without blocking active encoders (#687).
pub fn unload_idle_bulk(max_idle: std::time::Duration) -> usize {
    let Some(pool) = ENCODERS.get() else {
        return 0;
    };
    let encoders: Vec<Shared> = match pool.lock() {
        Ok(guard) => guard.values().map(|(_, enc)| Arc::clone(enc)).collect(),
        Err(_) => return 0,
    };
    let mut dropped = 0;
    for enc in encoders {
        if let Ok(mut guard) = enc.try_lock()
            && guard.drop_idle_bulk(max_idle)
        {
            dropped += 1;
        }
    }
    if dropped > 0 {
        trim_allocator_heap();
    }
    dropped
}

/// Which ONNX sessions `(query, bulk)` are currently allocated for `model` in the resident pool, or `None` if `model` is not loaded.
pub fn loaded_sessions(model: &Path) -> Option<(bool, bool)> {
    let pool = ENCODERS.get()?;
    let guard = pool.lock().ok()?;
    let (_, enc) = guard.get(model)?;
    let e = enc.lock().ok()?;
    Some(e.loaded_sessions())
}

/// How long a failed model load is not retried (#1072): a broken model would otherwise cost every query a full load attempt.
const LOAD_FAILURE_COOLDOWN: Duration = Duration::from_secs(30);

/// The last failed load of one model: the manifest hash asked for, when it failed, why, and
/// whether it came from a speculative prewarm (`get_or_load` still retries prewarm failures so it
/// can report the real error).
pub(super) struct LoadFailure {
    expected: String,
    at: Instant,
    error: String,
    from_prewarm: bool,
}

impl LoadFailure {
    fn is_cooling_down(&self, expected: &str, now: Instant, cooldown: Duration) -> bool {
        self.expected == expected && now.saturating_duration_since(self.at) < cooldown
    }
}

/// Per-model load gates: one thread loads a given model, others wanting the same one wait on its gate (single flight), while other models
/// and cache hits only need the pool lock for a lookup. A gate also holds that model's last failed load (#1072): one slot per gate,
/// so failures add no entries of their own and `unload` forgets them with the gates.
pub(super) type LoadGates = Mutex<HashMap<PathBuf, std::sync::Arc<Mutex<Option<LoadFailure>>>>>;
pub(super) static ENCODER_LOADS: OnceLock<LoadGates> = OnceLock::new();

/// The cached value for `key` when its manifest hash is `expected`, else `load()` it and cache it. The pool lock is held only for
/// the lookup and the insert, never across `load` (#219: about a second of disk and session setup that used to stall every model).
/// Two threads wanting the same uncached model serialize on its gate: the second finds the first's value on its re-check and
/// never loads. A failed load is remembered for `LOAD_FAILURE_COOLDOWN` (#1072): until then callers asking for the same
/// `expected` hash fail at once with the same error instead of loading again.
pub(super) fn get_or_load<V: Clone>(
    pool: &Mutex<HashMap<PathBuf, (String, V)>>,
    gates: &LoadGates,
    key: &Path,
    expected: &str,
    load: impl FnOnce() -> Result<V>,
) -> Result<V> {
    get_or_load_at(
        pool,
        gates,
        key,
        expected,
        LOAD_FAILURE_COOLDOWN,
        Instant::now,
        load,
    )
}

/// `get_or_load` with the cooldown and the clock given, so tests need no sleeping.
pub(super) fn get_or_load_at<V: Clone>(
    pool: &Mutex<HashMap<PathBuf, (String, V)>>,
    gates: &LoadGates,
    key: &Path,
    expected: &str,
    cooldown: Duration,
    now: impl Fn() -> Instant,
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
    // A panic in `load` leaves the slot as it was, so a poisoned gate is still usable.
    let mut failure = gate.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = lookup()? {
        return Ok(v);
    }
    if let Some(f) = failure.as_ref()
        && !f.from_prewarm
        && f.is_cooling_down(expected, now(), cooldown)
    {
        bail!(
            "model load failed less than {}s ago, not retrying yet: {}",
            cooldown.as_secs(),
            f.error
        );
    }
    // Not loaded yet, or the manifest changed on disk since it was loaded: load the model now.
    let v = match load() {
        Ok(v) => v,
        Err(e) => {
            *failure = Some(LoadFailure {
                expected: expected.to_string(),
                at: now(),
                error: format!("{e:#}"),
                from_prewarm: false,
            });
            return Err(e);
        }
    };
    *failure = None;
    pool.lock()
        .map_err(|_| anyhow::anyhow!("encoder pool poisoned"))?
        .insert(key.to_path_buf(), (expected.to_string(), v.clone()));
    Ok(v)
}

/// Load every model not yet resident, all at once, before passages are embedded one model after another: a one-shot
/// `footnote remember` paid each cold load in turn (#1075). Only an optimisation: a model that fails here is left for
/// the encode that follows, which loads it again and reports why.
pub fn prewarm_passage_encoders(models: &[PathBuf]) {
    let recipes: Vec<(&Path, String)> = models
        .iter()
        .filter_map(|m| identity(m).ok().map(|(sha, _)| (m.as_path(), sha)))
        .collect();
    prewarm_with(
        ENCODERS.get_or_init(Default::default),
        ENCODER_LOADS.get_or_init(Default::default),
        &recipes,
        |model| {
            let e = crate::metrics::timed!(
                "encoder.load",
                crate::encoder::Encoder::load_for_passages(model)
            )?;
            Ok(std::sync::Arc::new(Mutex::new(e)))
        },
    );
}

/// One thread per recipe, behind the same per-model gate as [`get_or_load`], so a model is still loaded once. Skips a
/// model whose last failed load (whether from `get_or_load` or an earlier prewarm) has the same hash and is still
/// within `cooldown`; clears that record on success. A failed prewarm records `from_prewarm: true` so subsequent
/// prewarms cool down too, while `get_or_load` still retries it once to report the real error.
fn prewarm_with<V: Send>(
    pool: &Mutex<HashMap<PathBuf, (String, V)>>,
    gates: &LoadGates,
    recipes: &[(&Path, String)],
    load: impl Fn(&Path) -> Result<V> + Sync,
) {
    prewarm_with_at(
        pool,
        gates,
        recipes,
        LOAD_FAILURE_COOLDOWN,
        Instant::now,
        load,
    );
}

/// `prewarm_with` with the cooldown and the clock given, so tests need no sleeping.
fn prewarm_with_at<V: Send>(
    pool: &Mutex<HashMap<PathBuf, (String, V)>>,
    gates: &LoadGates,
    recipes: &[(&Path, String)],
    cooldown: Duration,
    now: impl Fn() -> Instant + Sync,
    load: impl Fn(&Path) -> Result<V> + Sync,
) {
    std::thread::scope(|s| {
        for (model, expected) in recipes {
            let load = &load;
            let now = &now;
            s.spawn(move || {
                let Ok(mut gates) = gates.lock() else { return };
                let gate = gates.entry(model.to_path_buf()).or_default().clone();
                drop(gates);
                let mut failure = gate.lock().unwrap_or_else(|e| e.into_inner());
                let resident = pool
                    .lock()
                    .is_ok_and(|p| p.get(*model).is_some_and(|(sha, _)| sha == expected));
                if resident
                    || failure
                        .as_ref()
                        .is_some_and(|f| f.is_cooling_down(expected, now(), cooldown))
                {
                    return;
                }
                match load(model) {
                    Ok(v) => {
                        *failure = None;
                        if let Ok(mut p) = pool.lock() {
                            p.insert(model.to_path_buf(), (expected.clone(), v));
                        }
                    }
                    Err(e) => {
                        *failure = Some(LoadFailure {
                            expected: expected.clone(),
                            at: now(),
                            error: format!("{e:#}"),
                            from_prewarm: true,
                        });
                    }
                }
            });
        }
    });
}

pub(super) fn encode_batch(
    model: &Path,
    expected: &str,
    texts: &[String],
    kind: &str,
) -> Result<Encoded> {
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
pub(super) fn encode_with_identity(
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
                let norm_sq = v.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
                !(0.0..=0.01).contains(&(norm_sq - 1.0).abs())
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
pub(super) fn encode(model: &Path, texts: &[String], kind: &str) -> Result<Encoded> {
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

/// Query vectors already encoded, by model identity and query text, oldest first: one `find` over many corpora asks every corpus
/// the same question with the same models, and encoding it once is enough (#670). The vector depends on nothing else.
pub(super) const QUERY_VECTORS_KEPT: usize = 16;
pub(super) type QueryVectors = Vec<((String, String), Arc<[f32]>)>;
pub(super) static QUERY_VECTORS: OnceLock<Mutex<QueryVectors>> = OnceLock::new();
pub(super) type QueryVectorGates = Mutex<HashMap<(String, String), std::sync::Weak<Mutex<()>>>>;
pub(super) static QUERY_VECTOR_GATES: OnceLock<QueryVectorGates> = OnceLock::new();
pub(super) struct QueryGateCleanup<'a> {
    pub(super) gates: &'a QueryVectorGates,
    pub(super) key: (String, String),
    pub(super) gate: Option<Arc<Mutex<()>>>,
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
pub(super) fn query_vector_with(
    identity: &str,
    q: &str,
    encode: impl FnOnce() -> Result<Arc<[f32]>>,
) -> Result<Arc<[f32]>> {
    let cache = QUERY_VECTORS.get_or_init(Default::default);
    let lookup = || -> Result<Option<Arc<[f32]>>> {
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
    let gate = cleanup
        .gate
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing query vector gate"))?;
    load_once(gate, lookup, || {
        let v = encode()?;
        let mut kept = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("query vector cache poisoned"))?;
        kept.push(((identity.to_string(), q.to_string()), v.clone()));
        if kept.len() > QUERY_VECTORS_KEPT {
            kept.remove(0);
        }
        Ok(v)
    })
}

pub(super) fn query_vector(model: &Path, identity: &str, q: &str) -> Result<Arc<[f32]>> {
    query_vector_with(identity, q, || {
        let e = encode_with_identity(model, identity, &[q.to_string()], "query")?;
        Ok(Arc::from(e.vectors.row(0)))
    })
}

/// Encode query vectors for all `recipes`, using `QUERY_VECTORS` cache first and running multiple cache misses in parallel (#206).
pub(super) fn query_vectors(
    recipes: &[(PathBuf, String, String)],
    q: &str,
) -> Result<Vec<Arc<[f32]>>> {
    let cache = QUERY_VECTORS.get_or_init(Default::default);
    let mut out: Vec<Option<Arc<[f32]>>> = vec![None; recipes.len()];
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
                out[idx] = Some(Arc::clone(&hit.1));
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
        out[idx] = Some(v);
    } else if missing.len() > 1 {
        let encoded: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = missing
                .iter()
                .map(|&idx| {
                    let (m, identity, _) = &recipes[idx];
                    s.spawn(move || {
                        let v = crate::metrics::timed!(
                            "search.query_vector",
                            query_vector(m, identity, q)
                        )?;
                        Ok::<_, anyhow::Error>((idx, v))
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
