//! Isolated CPU benchmark harness for lightweight INT8 ONNX cross-encoder rerankers (Issue #80).
//!
//! Uses only existing workspace crates (`ort`, `tokenizers`, `serde`, `serde_json`, `anyhow`) so
//! `Cargo.toml` and `Cargo.lock` stay untouched. Every test is `#[ignore]` and gated behind
//! `FOOTNOTE_RUN_BENCHES=1`, matching `BENCHMARKS.md` conventions (`INF-26`, `INF-32`).
//!
//! Two reproducible modes:
//! 1. `bench_cross_encoder_top15_latency`: measures top-15 CPU rerank latency (p50/p95/mean) across
//!    thread counts and sequence lengths for a model directory (`FOOTNOTE_RERANK_MODEL_DIR`).
//! 2. `bench_cross_encoder_eval_batch`: reads a JSONL file of `{qid, query, candidates: [{id, text}]}`
//!    (`FOOTNOTE_RERANK_INPUT`), scores every top-15 candidate using Footnote's exact statically-linked
//!    ONNX Runtime + `tokenizers` stack, and writes per-query logits, sigmoid scores, and timings to
//!    `FOOTNOTE_RERANK_OUTPUT`.

use anyhow::{Context, Result, anyhow, bail};
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    fs,
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Instant,
};
use tokenizers::{
    EncodeInput, PaddingParams, Tokenizer, TruncationDirection, TruncationParams,
    TruncationStrategy,
};

fn env_enabled() -> bool {
    std::env::var("FOOTNOTE_RUN_BENCHES").is_ok_and(|v| v == "1")
}

fn err(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{e}")
}

fn ort_env() -> Result<&'static ort::environment::Environment> {
    static ENV: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| {
        ort::init()
            .with_telemetry(false)
            .build()
            .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(err)
}

#[derive(Deserialize)]
struct ModelConfig {
    #[serde(default)]
    pad_token_id: Option<u32>,
    #[serde(default)]
    max_position_embeddings: Option<usize>,
}

struct CrossEncoder {
    tokenizer: Tokenizer,
    session: Session,
    input_names: Vec<String>,
    pad_id: i64,
    max_length: usize,
}

impl CrossEncoder {
    fn load(model_dir: &Path, threads: usize, max_length: usize) -> Result<Self> {
        let model_bytes = fs::read(model_dir.join("model.onnx")).context("read model.onnx")?;
        let tok_bytes =
            fs::read(model_dir.join("tokenizer.json")).context("read tokenizer.json")?;
        let cfg: ModelConfig = fs::read(model_dir.join("config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(ModelConfig {
                pad_token_id: None,
                max_position_embeddings: None,
            });

        let mut tokenizer = Tokenizer::from_bytes(&tok_bytes).map_err(err)?;
        let effective_max = cfg
            .max_position_embeddings
            .map(|m| m.min(max_length))
            .unwrap_or(max_length);
        // Disable tokenizer-side padding so we can length-sort and pad per micro-batch manually.
        tokenizer.with_padding(None::<PaddingParams>);
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: effective_max,
                strategy: TruncationStrategy::LongestFirst,
                direction: TruncationDirection::Right,
                stride: 0,
            }))
            .map_err(err)?;

        let pad_id = cfg
            .pad_token_id
            .or_else(|| tokenizer.token_to_id("<pad>"))
            .or_else(|| tokenizer.token_to_id("[PAD]"))
            .unwrap_or(0) as i64;

        let session = Session::builder(ort_env()?)
            .map_err(err)?
            .with_intra_threads(threads)
            .map_err(err)?
            .with_inter_threads(1)
            .map_err(err)?
            .commit_from_memory(&model_bytes)
            .map_err(err)?;

        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|i| i.name().to_string())
            .collect();

        Ok(Self {
            tokenizer,
            session,
            input_names,
            pad_id,
            max_length: effective_max,
        })
    }

    /// Score `(query, passage)` pairs. When `length_sort` is true and `batch_size < passages.len()`,
    /// pairs are sorted by token length ascending before chunking into micro-batches so short chunks
    /// do not pay for padding up to the longest candidate in the top-15 pool.
    fn score_pairs(
        &mut self,
        query: &str,
        passages: &[&str],
        batch_size: usize,
        length_sort: bool,
    ) -> Result<(Vec<f32>, usize)> {
        if passages.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let pairs: Vec<EncodeInput> = passages
            .iter()
            .map(|&p| EncodeInput::Dual(query.into(), p.into()))
            .collect();
        let encodings = self.tokenizer.encode_batch(pairs, true).map_err(err)?;
        let n = encodings.len();

        let mut order: Vec<usize> = (0..n).collect();
        if length_sort {
            order.sort_by_key(|&i| (encodings[i].get_ids().len(), i));
        }

        let mut logits = vec![0.0f32; n];
        let mut total_padded_tokens = 0usize;
        let bs = batch_size.max(1);

        for chunk in order.chunks(bs) {
            let rows = chunk.len();
            let max_len = chunk
                .iter()
                .map(|&i| encodings[i].get_ids().len())
                .max()
                .unwrap_or(1)
                .min(self.max_length);
            total_padded_tokens += rows * max_len;

            let mut ids = vec![self.pad_id; rows * max_len];
            let mut mask = vec![0i64; rows * max_len];
            let mut type_ids = vec![0i64; rows * max_len];

            for (r, &orig_idx) in chunk.iter().enumerate() {
                let enc = &encodings[orig_idx];
                let e_ids = enc.get_ids();
                let e_mask = enc.get_attention_mask();
                let e_types = enc.get_type_ids();
                let copy_len = e_ids.len().min(max_len);
                let base = r * max_len;
                for t in 0..copy_len {
                    ids[base + t] = e_ids[t] as i64;
                    mask[base + t] = e_mask[t] as i64;
                    type_ids[base + t] = e_types[t] as i64;
                }
            }

            let mut inputs: Vec<(Cow<str>, SessionInputValue)> =
                Vec::with_capacity(self.input_names.len());
            for name in &self.input_names {
                let data = match name.as_str() {
                    "input_ids" => ids.clone(),
                    "attention_mask" => mask.clone(),
                    "token_type_ids" => type_ids.clone(),
                    other => bail!("unexpected cross-encoder input tensor: {other}"),
                };
                inputs.push((
                    name.clone().into(),
                    Tensor::from_array(([rows, max_len], data))
                        .map_err(err)?
                        .into(),
                ));
            }

            let out = self.session.run(inputs).map_err(err)?;
            let (shape, raw) = out[0].try_extract_tensor::<f32>().map_err(err)?;
            if shape.is_empty() || shape[0] as usize != rows {
                bail!("unexpected logit output shape: {shape:?} for rows={rows}");
            }
            let cols = if shape.len() >= 2 {
                shape[1] as usize
            } else {
                1
            };
            for (r, &orig_idx) in chunk.iter().enumerate() {
                let score = match cols {
                    1 => raw[r],
                    2 => raw[r * 2 + 1] - raw[r * 2],
                    _ => bail!("unsupported cross-encoder num_labels={cols}"),
                };
                if !score.is_finite() {
                    bail!("non-finite logit produced by cross-encoder");
                }
                logits[orig_idx] = score;
            }
        }
        Ok((logits, total_padded_tokens))
    }
}

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Deserialize)]
struct EvalInputRow {
    qid: String,
    query: String,
    candidates: Vec<EvalCandidate>,
}

#[derive(Deserialize)]
struct EvalCandidate {
    id: String,
    text: String,
}

#[derive(Serialize)]
struct EvalOutputRow {
    qid: String,
    rerank_ms: f64,
    padded_tokens: usize,
    scores: Vec<CandidateScore>,
}

#[derive(Serialize)]
struct CandidateScore {
    id: String,
    logit: f32,
    prob: f32,
}

#[test]
#[ignore]
fn bench_cross_encoder_top15_latency() -> Result<()> {
    if !env_enabled() {
        eprintln!("skipping bench_cross_encoder_top15_latency (set FOOTNOTE_RUN_BENCHES=1)");
        return Ok(());
    }
    let model_dir = match std::env::var_os("FOOTNOTE_RERANK_MODEL_DIR") {
        Some(p) => PathBuf::from(p),
        None => {
            eprintln!(
                "skipping: set FOOTNOTE_RERANK_MODEL_DIR to a directory with model.onnx + tokenizer.json"
            );
            return Ok(());
        }
    };
    let threads: usize = std::env::var("FOOTNOTE_RERANK_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let max_len: usize = std::env::var("FOOTNOTE_RERANK_MAX_LEN")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(384);
    let batch_size: usize = std::env::var("FOOTNOTE_RERANK_BATCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let length_sort = std::env::var("FOOTNOTE_RERANK_SORT").is_ok_and(|v| v == "1");
    let iters: usize = std::env::var("FOOTNOTE_RERANK_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);

    let t_load = Instant::now();
    let mut ce = CrossEncoder::load(&model_dir, threads, max_len)?;
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    // Realistic top-15 Footnote chunk mix (varying lengths ~40 to ~260 words, docs + memory).
    let query = "how do I configure field_validator mode before in Pydantic v2";
    let base_passages: Vec<String> = (0..15)
        .map(|i| {
            let repeats = match i % 5 {
                0 => 2,
                1 => 4,
                2 => 6,
                3 => 9,
                _ => 12,
            };
            let core = if i == 4 {
                "Use @field_validator('name', mode='before') in Pydantic v2 to run validation before inner type coercion. "
            } else {
                "Pydantic models validate structured data using type annotations, serialization hooks, aliases, and strict mode settings. "
            };
            format!("Section {i}: {}", core.repeat(repeats))
        })
        .collect();
    let refs: Vec<&str> = base_passages.iter().map(String::as_str).collect();

    for _ in 0..5 {
        let _ = ce.score_pairs(query, &refs, batch_size, length_sort)?;
    }
    let mut times = Vec::with_capacity(iters);
    let mut last_padded = 0usize;
    let mut first_logits = Vec::new();
    for iter in 0..iters {
        let t0 = Instant::now();
        let (logits, padded) = ce.score_pairs(query, &refs, batch_size, length_sort)?;
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        times.push(dt);
        last_padded = padded;
        if iter == 0 {
            first_logits = logits;
        } else {
            assert_eq!(
                first_logits, logits,
                "non-deterministic cross-encoder logits"
            );
        }
    }
    times.sort_by(|a, b| a.total_cmp(b));
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    let p50 = percentile(&times, 0.50);
    let p95 = percentile(&times, 0.95);
    println!(
        "{{\"model\":\"{}\",\"threads\":{},\"max_len\":{},\"batch\":{},\"sort\":{},\"load_ms\":{:.2},\"p50_ms\":{:.2},\"p95_ms\":{:.2},\"mean_ms\":{:.2},\"padded_tokens\":{},\"top_idx\":{}}}",
        model_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown"),
        threads,
        ce.max_length,
        batch_size,
        length_sort,
        load_ms,
        p50,
        p95,
        mean,
        last_padded,
        first_logits
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map_or(0, |(i, _)| i),
    );
    Ok(())
}

#[test]
#[ignore]
fn bench_cross_encoder_eval_batch() -> Result<()> {
    if !env_enabled() {
        eprintln!("skipping bench_cross_encoder_eval_batch (set FOOTNOTE_RUN_BENCHES=1)");
        return Ok(());
    }
    let model_dir = PathBuf::from(
        std::env::var_os("FOOTNOTE_RERANK_MODEL_DIR").context("set FOOTNOTE_RERANK_MODEL_DIR")?,
    );
    let input_path = PathBuf::from(
        std::env::var_os("FOOTNOTE_RERANK_INPUT").context("set FOOTNOTE_RERANK_INPUT")?,
    );
    let output_path = PathBuf::from(
        std::env::var_os("FOOTNOTE_RERANK_OUTPUT").context("set FOOTNOTE_RERANK_OUTPUT")?,
    );
    let threads: usize = std::env::var("FOOTNOTE_RERANK_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let max_len: usize = std::env::var("FOOTNOTE_RERANK_MAX_LEN")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(384);
    let batch_size: usize = std::env::var("FOOTNOTE_RERANK_BATCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let length_sort = std::env::var("FOOTNOTE_RERANK_SORT").is_ok_and(|v| v != "0");

    let t_load = Instant::now();
    let mut ce = CrossEncoder::load(&model_dir, threads, max_len)?;
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    let reader = BufReader::new(fs::File::open(&input_path).context("open input jsonl")?);
    let rows: Vec<EvalInputRow> = reader
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(&l).context("parse input row"))
        .collect::<Result<Vec<_>>>()?;

    // Warmup on first query (excluded from steady-state timings).
    if let Some(first) = rows.first() {
        let refs: Vec<&str> = first.candidates.iter().map(|c| c.text.as_str()).collect();
        let _ = ce.score_pairs(&first.query, &refs, batch_size, length_sort)?;
    }

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut writer = BufWriter::new(fs::File::create(&output_path).context("create output jsonl")?);
    let mut lat_ms = Vec::with_capacity(rows.len());

    for row in &rows {
        let refs: Vec<&str> = row.candidates.iter().map(|c| c.text.as_str()).collect();
        let t0 = Instant::now();
        let (logits, padded) = ce.score_pairs(&row.query, &refs, batch_size, length_sort)?;
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        lat_ms.push(dt);
        let scores: Vec<CandidateScore> = row
            .candidates
            .iter()
            .zip(logits)
            .map(|(c, l)| CandidateScore {
                id: c.id.clone(),
                logit: l,
                prob: sigmoid(l),
            })
            .collect();
        let out = EvalOutputRow {
            qid: row.qid.clone(),
            rerank_ms: dt,
            padded_tokens: padded,
            scores,
        };
        serde_json::to_writer(&mut writer, &out)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;

    lat_ms.sort_by(|a, b| a.total_cmp(b));
    let mean = if lat_ms.is_empty() {
        0.0
    } else {
        lat_ms.iter().sum::<f64>() / lat_ms.len() as f64
    };
    println!(
        "{{\"model\":\"{}\",\"queries\":{},\"threads\":{},\"max_len\":{},\"batch\":{},\"sort\":{},\"load_ms\":{:.2},\"p50_ms\":{:.2},\"p95_ms\":{:.2},\"mean_ms\":{:.2}}}",
        model_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown"),
        rows.len(),
        threads,
        ce.max_length,
        batch_size,
        length_sort,
        load_ms,
        percentile(&lat_ms, 0.50),
        percentile(&lat_ms, 0.95),
        mean,
    );
    Ok(())
}
