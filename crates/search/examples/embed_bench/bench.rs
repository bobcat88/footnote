//! CPU latency and throughput of the shipped [`Encoder`]. The model folder is only read.
//!
//! Fixture: `{"queries":["..."],"docs":["..."]}`, cycled to the requested counts; a built-in synthetic one otherwise.
//! Queries run on the encoder's own 2-thread query session; `--threads` pins the ONNX bulk thread budget and `--workers` pins the bulk worker session count. A GGUF model
//! (`--features llama`) uses the runtime's default tuning, and reads its documents in input order in both bulk runs.
use crate::{Args, emit};
use anyhow::{Context, Result, bail};
use footnote_search::encoder::{BULK_THREADS, BULK_WORKERS, Encoder, bulk_threads, bulk_topology};
use footnote_search::semantic::Int8Corpus;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Instant;

const MIN_QUERIES: usize = 1000;
const WARMUP: usize = 16;
const BULK: usize = 64;

#[derive(Deserialize)]
pub struct Texts {
    #[serde(alias = "short_queries")]
    queries: Vec<String>,
    #[serde(alias = "docs_64")]
    docs: Vec<String>,
}

fn synthetic() -> Texts {
    const WORDS: [&str; 12] = [
        "index", "vector", "search", "memory", "local", "model", "query", "chunk", "rank", "cache",
        "daemon", "token",
    ];
    let text = |seed: usize, len: usize| {
        (0..len)
            .map(|i| WORDS[(seed * 7 + i * 5 + i / 3) % WORDS.len()])
            .collect::<Vec<_>>()
            .join(" ")
    };
    Texts {
        queries: (0..100).map(|i| text(i, 4 + i % 9)).collect(),
        docs: (0..BULK).map(|i| text(i, 8 + (i * 37) % 180)).collect(),
    }
}

/// Nearest-rank percentile of an ascending, non-empty slice.
fn percentile(sorted: &[f64], p: usize) -> f64 {
    sorted[(sorted.len() * p).div_ceil(100).max(1) - 1]
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    percentile(&v, 50)
}

fn model_bytes(model: &Path) -> Result<u64> {
    ["model.onnx", "model.gguf"]
        .iter()
        .find_map(|f| std::fs::metadata(model.join(f)).ok())
        .map(|m| m.len())
        .context("no model.onnx or model.gguf in the model folder")
}

pub fn measure(model: &Path, texts: &Texts, queries: usize, bulk_reps: usize) -> Result<Value> {
    if texts.queries.is_empty() || texts.docs.is_empty() || queries == 0 || bulk_reps == 0 {
        bail!("empty benchmark");
    }
    let bytes = model_bytes(model)?;
    let started = Instant::now();
    let mut encoder = Encoder::load(model)?;
    // ONNX sessions are made on first use, so loading ends with the first query vector.
    encoder.encode(&texts.queries[..1], "query")?;
    let load_ms = started.elapsed().as_secs_f64() * 1e3;

    for q in texts.queries.iter().cycle().take(WARMUP) {
        encoder.encode(std::slice::from_ref(q), "query")?;
    }
    let mut raw = Vec::with_capacity(queries);
    for q in texts.queries.iter().cycle().take(queries) {
        let t = Instant::now();
        encoder.encode(std::slice::from_ref(q), "query")?;
        raw.push(t.elapsed().as_secs_f64() * 1e3);
    }
    let mut sorted = raw.clone();
    sorted.sort_by(f64::total_cmp);

    let docs: Vec<String> = texts.docs.iter().cycle().take(BULK).cloned().collect();
    encoder.encode(&docs, "passage")?;
    let (mut unsorted, mut by_length) = (Vec::new(), Vec::new());
    let mut vectors = Vec::new();
    // Alternated, so a slow spell of the machine lands on both.
    for _ in 0..bulk_reps {
        for (bucket, rates) in [(false, &mut unsorted), (true, &mut by_length)] {
            encoder.set_length_bucketing(bucket);
            let t = Instant::now();
            let out = encoder.encode(&docs, "passage")?;
            rates.push(BULK as f64 / t.elapsed().as_secs_f64());
            if !bucket {
                vectors = out.vectors.rows().map(<[f32]>::to_vec).collect();
            }
        }
    }
    // Refuses a row outside the search engine's norm bounds.
    let corpus = Int8Corpus::new(&vectors)?;
    let norms = corpus.norm_sq();
    let onnx = model.join("model.onnx").is_file();
    let (bulk_workers, bulk_threads_per_worker) = bulk_topology();
    Ok(json!({
        "model": model.file_name().map(|n| n.to_string_lossy()),
        "model_sha256": encoder.model_sha256,
        "runtime": if onnx { "onnx" } else { "llama.cpp" },
        "dimension": encoder.dimension(),
        "model_mib": bytes as f64 / (1024.0 * 1024.0),
        "load_ms": load_ms,
        "query_threads": if onnx { Some(2) } else { None },
        "bulk_threads": if onnx { Some(bulk_threads()) } else { None },
        "bulk_workers": if onnx { Some(bulk_workers) } else { None },
        "bulk_threads_per_worker": if onnx { Some(bulk_threads_per_worker) } else { None },
        "warmup_queries": WARMUP,
        "query_timings": raw.len(),
        "query_ms": {
            "p50": percentile(&sorted, 50),
            "p95": percentile(&sorted, 95),
            "p99": percentile(&sorted, 99),
        },
        "raw_query_ms": raw,
        "bulk_docs": BULK,
        "bulk_batch": 8,
        "bulk_reps": bulk_reps,
        "bulk64_docs_per_s": {"unsorted": median(unsorted), "length_sorted": median(by_length)},
        "norm_sq": {
            "min": norms.iter().copied().fold(f64::INFINITY, f64::min),
            "max": norms.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        },
    }))
}

pub fn run(args: &[String]) -> Result<()> {
    let args = Args::parse(
        args,
        &[
            "model",
            "fixture",
            "queries",
            "threads",
            "workers",
            "bulk-reps",
            "out",
        ],
    )?;
    let queries = args.num("queries", MIN_QUERIES)?;
    if queries < MIN_QUERIES {
        bail!("--queries must be at least {MIN_QUERIES}");
    }
    let threads = args.num("threads", bulk_threads())?;
    BULK_THREADS.store(threads, Ordering::Relaxed);
    let workers = args.num("workers", BULK_WORKERS.load(Ordering::Relaxed))?;
    BULK_WORKERS.store(workers, Ordering::Relaxed);
    let texts = match args.get("fixture") {
        Some(p) => serde_json::from_slice(&std::fs::read(p)?).with_context(|| p.to_string())?,
        None => synthetic(),
    };
    let report = measure(
        Path::new(args.required("model")?),
        &texts,
        queries,
        args.num("bulk-reps", 5)?,
    )?;
    emit(&report, args.get("out"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_accepts_canonical_and_alias_json_keys() {
        let canonical: Texts =
            serde_json::from_str(r#"{"queries":["q1"],"docs":["d1","d2"]}"#).unwrap();
        assert_eq!(canonical.queries, vec!["q1"]);
        assert_eq!(canonical.docs, vec!["d1", "d2"]);

        let aliased: Texts =
            serde_json::from_str(r#"{"short_queries":["sq"],"docs_64":["doc"]}"#).unwrap();
        assert_eq!(aliased.queries, vec!["sq"]);
        assert_eq!(aliased.docs, vec!["doc"]);
    }

    #[test]
    fn percentiles_are_nearest_rank() {
        let v: Vec<f64> = (1..=1000).map(f64::from).collect();
        assert_eq!(
            [50, 95, 99].map(|p| percentile(&v, p)),
            [500.0, 950.0, 990.0]
        );
        assert_eq!(percentile(&[3.0], 99), 3.0);
    }

    /// Runs when an ONNX model is at `EMBED_BENCH_MODEL` or installed as `gte-small`; reads it only.
    #[test]
    fn smoke_and_json_schema_on_a_cached_model() {
        let model = std::env::var_os("EMBED_BENCH_MODEL")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| Path::new(&h).join(".local/state/footnote/models/gte-small"))
            })
            .filter(|p| p.join("model.onnx").is_file());
        let Some(model) = model else {
            eprintln!("skipped: no cached ONNX model");
            return;
        };
        let r = measure(&model, &synthetic(), 20, 1).unwrap();
        for key in ["model_mib", "load_ms", "query_timings", "dimension"] {
            assert!(r[key].as_f64().is_some_and(|x| x > 0.0), "{key}");
        }
        for key in ["p50", "p95", "p99"] {
            assert!(r["query_ms"][key].as_f64().is_some_and(|x| x > 0.0));
        }
        for key in ["unsorted", "length_sorted"] {
            assert!(
                r["bulk64_docs_per_s"][key]
                    .as_f64()
                    .is_some_and(|x| x > 0.0)
            );
        }
        assert_eq!(r["raw_query_ms"].as_array().unwrap().len(), 20);
        assert!(r["norm_sq"]["min"].as_f64().unwrap() >= 0.95 * 0.95);
        assert!(r["norm_sq"]["max"].as_f64().unwrap() <= 1.05 * 1.05);
    }
}
