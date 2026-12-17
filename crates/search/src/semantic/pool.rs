//! Resident encoders (one per model directory) and the cache of encoded query vectors.
use super::cache::load_once;
use super::{BATCH, identity};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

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

/// Per-model load gates: one thread loads a given model, others wanting the same one wait on its gate (single flight), while other models
/// and cache hits only need the pool lock for a lookup.
pub(super) type LoadGates = Mutex<HashMap<PathBuf, std::sync::Arc<Mutex<()>>>>;
pub(super) static ENCODER_LOADS: OnceLock<LoadGates> = OnceLock::new();

/// The cached value for `key` when its manifest hash is `expected`, else `load()` it and cache it. The pool lock is held only for
/// the lookup and the insert, never across `load` (#219: about a second of disk and session setup that used to stall every model).
/// Two threads wanting the same uncached model serialize on its gate: the second finds the first's value on its re-check and
/// never loads. A failed load caches nothing, so the next caller retries.
pub(super) fn get_or_load<V: Clone>(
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
    load_once(&gate, lookup, || {
        // Not loaded yet, or the manifest changed on disk since it was loaded: load the model now.
        let v = load()?;
        pool.lock()
            .map_err(|_| anyhow::anyhow!("encoder pool poisoned"))?
            .insert(key.to_path_buf(), (expected.to_string(), v.clone()));
        Ok(v)
    })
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
pub(super) type QueryVectors = Vec<((String, String), Arc<Vec<f64>>)>;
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
    let gate = cleanup
        .gate
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing query vector gate"))?;
    load_once(gate, lookup, || {
        let v = Arc::new(encode()?);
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

pub(super) fn query_vector(model: &Path, identity: &str, q: &str) -> Result<Arc<Vec<f64>>> {
    query_vector_with(identity, q, || {
        let e = encode_with_identity(model, identity, &[q.to_string()], "query")?;
        Ok(e.vectors.row(0).to_vec())
    })
}

/// Encode query vectors for all `recipes`, using `QUERY_VECTORS` cache first and running multiple cache misses in parallel (#206).
pub(super) fn query_vectors(
    recipes: &[(PathBuf, String, String)],
    q: &str,
) -> Result<Vec<Vec<f64>>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::{DIM, identity, unload};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex, mpsc};
    use std::time::Duration;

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
}
