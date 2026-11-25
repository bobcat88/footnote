//! Throughput of the GGUF encoder for one worker, one variant per process (#629, #76).
//!
//! Default mode benchmarks the shipped `Gguf::load_placed` / `embed_many` path:
//! `cargo run --release -p footnote-search --features llama --example embed_bench -- --model <dir> --chunks <chunks.json>
//!  [--count N] [--stride S] [--seqs B] [--threads T] [--batch-size M] [--kind passage|query] [--vectors out.f32] [--device cpu|gpu] [--probe]`
//!
//! Experimental sweep flags (`#76` / `INF-31`):
//! - `--exp`: bypass `Gguf` defaults to sweep `--budget K` (`n_batch = n_ubatch`), `--sort` (length-sorted packing),
//!   `--overlap` (background-thread CPU tokenization overlapped with GPU decode), `--workers W` (concurrent contexts sharing one
//!   `LlamaModel`), `--fa auto|on|off` (Flash Attention policy, `--features gpu-module`), and `--verbose` (llama.cpp logs).
//! - `--sqlite-bench`: measure end-to-end `semantic::rebuild` and SQLite `write_tx` phase overhead in a temporary database.
//!
//! `--device gpu` (a `--features vulkan` or `--features gpu-module` build with `ggml-vulkan.dll`) puts the model on the discrete
//! Vulkan GPU `device::pick` chooses, with the GPU's own default tuning unless `--seqs` or `--threads` is given; `--device cpu`
//! (the default) keeps everything on the CPU, with the Vulkan instance never created unless `--probe` asks for it (#657).
//!
//! `chunks.json` is a JSON array of chunk texts (heading, newline, text: what `rebuild-embeddings` embeds). Every `S`-th chunk is
//! kept, up to `N`. The passage (or query) prefix comes from the model's manifest. Eight untimed chunks warm the model first.
//! One JSON line is printed.
use footnote_search::device;
use footnote_search::llama::{GPU_TUNING, Gguf, Place, Tuning};
use llama_cpp_2::context::params::{LlamaContextParams, LlamaPoolingType};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

fn arg<T: std::str::FromStr>(name: &str, default: T) -> T {
    let a: Vec<String> = std::env::args().collect();
    a.iter()
        .position(|x| x == name)
        .and_then(|i| a.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn has_flag(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

type Tokenized = (Vec<llama_cpp_2::token::LlamaToken>, bool);
type WorkerRow = (usize, Vec<f64>, bool);

fn tokenize_one(model: &LlamaModel, text: &str, max_len: usize) -> anyhow::Result<Tokenized> {
    let vocab = model.vocab();
    let mut cut = false;
    let mut bytes = text.as_bytes().to_vec();
    if bytes.len() >= max_len - 4 {
        let plain = vocab.tokenize(&bytes, false, false);
        if plain.len() > max_len - 4 {
            bytes = vocab.detokenize(&plain[..max_len - 4], false, false);
            cut = true;
        }
    }
    let tokens = vocab.tokenize(&bytes, true, true);
    if tokens.is_empty() || tokens.len() > 1024 {
        anyhow::bail!("embedding input bound exceeded");
    }
    Ok((tokens, cut))
}

fn make_groups(
    toks: &[(Vec<llama_cpp_2::token::LlamaToken>, bool)],
    seqs: usize,
    budget: usize,
    sort: bool,
) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..toks.len()).collect();
    if sort {
        order.sort_by_key(|&i| toks[i].0.len());
    }
    let mut groups = Vec::new();
    let mut start = 0;
    while start < order.len() {
        let mut g = Vec::new();
        let mut sum = 0usize;
        while start < order.len()
            && g.len() < seqs
            && (g.is_empty() || sum + toks[order[start]].0.len() <= budget)
        {
            sum += toks[order[start]].0.len();
            g.push(order[start]);
            start += 1;
        }
        groups.push(g);
    }
    groups
}

fn main() -> anyhow::Result<()> {
    let model_dir: String = arg("--model", String::new());
    let chunks_path: String = arg("--chunks", String::new());
    let count: usize = arg("--count", 256);
    let stride: usize = arg("--stride", 16);
    let on_gpu = arg("--device", String::from("cpu")) == "gpu";
    let defaults = if on_gpu {
        GPU_TUNING
    } else {
        Tuning::default()
    };
    let threads: usize = arg("--threads", defaults.threads);
    let seqs: usize = if has_flag("--seqs") {
        arg("--seqs", 1)
    } else {
        defaults.seqs
    };
    let budget: usize = arg("--budget", (seqs * 512).max(1024));
    let workers: usize = arg("--workers", 1);
    let fa_mode: String = arg("--fa", String::from("auto"));
    let sort_lens = has_flag("--sort");
    let batch_size: usize = arg("--batch-size", 64);
    let verbose = has_flag("--verbose");
    let custom_mode = has_flag("--exp");
    let overlap_tok = has_flag("--overlap");
    let sqlite_bench = has_flag("--sqlite-bench");
    let vectors: String = arg("--vectors", String::new());
    let prefix_kind: String = arg("--kind", String::from("passage"));

    if sqlite_bench {
        return run_sqlite_bench(&model_dir, &chunks_path, count, stride, on_gpu);
    }

    if custom_mode {
        return run_experimental(
            &model_dir,
            &chunks_path,
            count,
            stride,
            on_gpu,
            threads,
            seqs,
            budget,
            workers,
            &fa_mode,
            sort_lens,
            overlap_tok,
            batch_size,
            verbose,
            &vectors,
            &prefix_kind,
        );
    }

    let started = Instant::now();
    let mut device_name = String::from("CPU");
    let mut place = Place::Cpu;
    let mut gpu_idx = 0usize;
    let mut vram_free_before: u64 = 0;

    if on_gpu || has_flag("--probe") {
        device::allow_gpu_for_bulk();
        let found = footnote_search::llama::gpu_candidates()?;
        if on_gpu {
            let d = device::pick(&found).map_err(|e| anyhow::anyhow!("no GPU to use: {e}"))?;
            device_name = format!("{} (Vulkan)", d.name);
            place = Place::Gpu(d.index);
            gpu_idx = d.index;
            vram_free_before = d.memory_free;
        }
    }
    let probe_seconds = started.elapsed().as_secs_f64();

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(format!("{model_dir}/manifest.json"))?)?;
    let prefix = if prefix_kind == "query" {
        manifest["query_prefix"].as_str().unwrap_or("")
    } else {
        manifest["passage_prefix"].as_str().unwrap_or("")
    };
    let pooling_str = manifest["pooling"].as_str().unwrap_or("last");
    let max_len = manifest["max_length"].as_u64().unwrap_or(512) as usize;
    let all: Vec<String> = serde_json::from_slice(&std::fs::read(&chunks_path)?)?;
    let texts: Vec<String> = all
        .iter()
        .step_by(stride.max(1))
        .take(count)
        .map(|t| format!("{prefix}{t}"))
        .collect();

    let t = Instant::now();
    let mut g = Gguf::load_placed(
        Path::new(&format!("{model_dir}/model.gguf")),
        pooling_str,
        max_len,
        Tuning { threads, seqs },
        place,
    )?;
    let load = t.elapsed().as_secs_f64();
    let vram_free_after = if on_gpu {
        footnote_search::llama::gpu_candidates()
            .ok()
            .and_then(|l| l.into_iter().find(|c| c.index == gpu_idx))
            .map_or(0, |c| c.memory_free)
    } else {
        0
    };
    let t = Instant::now();
    g.embed(&texts[0])?;
    let first = t.elapsed().as_secs_f64();
    for w in texts.iter().take(8) {
        g.embed(w)?;
    }
    let t = Instant::now();
    let mut out = Vec::with_capacity(texts.len());
    for part in texts.chunks(batch_size) {
        out.extend(g.embed_many(part)?);
    }
    let secs = t.elapsed().as_secs_f64();
    if !vectors.is_empty() {
        let mut bytes = Vec::with_capacity(out.len() * g.dimension * 4);
        for (v, _) in &out {
            for x in v {
                bytes.extend_from_slice(&(*x as f32).to_le_bytes());
            }
        }
        std::fs::write(&vectors, bytes)?;
    }
    println!(
        "{}",
        serde_json::json!({
            "chunks": out.len(), "seconds": secs, "chunks_per_s": out.len() as f64 / secs,
            "seqs": seqs, "threads": threads, "load_seconds": load, "device": device_name,
            "probe_seconds": probe_seconds, "first_vector_seconds": first,
            "to_first_vector_seconds": probe_seconds + load + first,
            "cut": out.iter().filter(|(_, c)| *c).count(),
            "vram_used_mb": vram_free_before.saturating_sub(vram_free_after) as f64 / (1024.0 * 1024.0),
        })
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_experimental(
    model_dir: &str,
    chunks_path: &str,
    count: usize,
    stride: usize,
    on_gpu: bool,
    threads: usize,
    seqs: usize,
    budget: usize,
    workers: usize,
    fa_mode: &str,
    sort_lens: bool,
    overlap_tok: bool,
    batch_size: usize,
    verbose: bool,
    vectors: &str,
    prefix_kind: &str,
) -> anyhow::Result<()> {
    if !verbose {
        llama_cpp_2::send_logs_to_tracing(
            llama_cpp_2::LogOptions::default().with_logs_enabled(false),
        );
    }
    #[cfg(feature = "gpu-module")]
    {
        llama_cpp_2::llama_backend::load_backends();
        let registered =
            !unsafe { llama_cpp_sys_2::ggml_backend_reg_by_name(c"Vulkan".as_ptr()) }.is_null();
        if !registered
            && let Some(vk) = device::gpu_backend()
            && let Ok(cpath) = std::ffi::CString::new(vk.to_string_lossy().as_bytes())
        {
            let _ = unsafe { llama_cpp_sys_2::ggml_backend_load(cpath.as_ptr()) };
        }
    }
    static BACKEND: OnceLock<LlamaBackend> = OnceLock::new();
    let b = BACKEND.get_or_init(|| {
        let mut b = LlamaBackend::init().expect("backend init");
        if !verbose {
            b.void_logs();
        }
        b
    });
    let list_candidates = || -> Vec<device::Candidate> {
        use llama_cpp_2::{LlamaBackendDeviceType as T, list_llama_ggml_backend_devices};
        list_llama_ggml_backend_devices()
            .into_iter()
            .map(|d| device::Candidate {
                index: d.index,
                name: if d.description.is_empty() {
                    d.name.clone()
                } else {
                    d.description.clone()
                },
                backend: d.backend,
                discrete: d.device_type == T::Gpu,
                memory_free: d.memory_free as u64,
            })
            .collect()
    };
    let mut device_name = String::from("CPU");
    let mut gpu_idx = 0usize;
    let mut vram_free_before = 0u64;
    if on_gpu {
        let found = list_candidates();
        let d = device::pick(&found).map_err(|e| anyhow::anyhow!("no GPU to use: {e}"))?;
        device_name = format!("{} (Vulkan)", d.name);
        gpu_idx = d.index;
        vram_free_before = d.memory_free;
    }

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(format!("{model_dir}/manifest.json"))?)?;
    let prefix = if prefix_kind == "query" {
        manifest["query_prefix"].as_str().unwrap_or("")
    } else {
        manifest["passage_prefix"].as_str().unwrap_or("")
    };
    let pooling_str = manifest["pooling"].as_str().unwrap_or("last");
    let max_len = manifest["max_length"].as_u64().unwrap_or(512) as usize;
    let all: Vec<String> = serde_json::from_slice(&std::fs::read(chunks_path)?)?;
    let texts: Vec<String> = all
        .iter()
        .step_by(stride.max(1))
        .take(count)
        .map(|t| format!("{prefix}{t}"))
        .collect();

    let pooling = match pooling_str {
        "last" => LlamaPoolingType::Last,
        "mean" => LlamaPoolingType::Mean,
        "cls" => LlamaPoolingType::Cls,
        _ => anyhow::bail!("bad pooling"),
    };
    let mparams = if on_gpu {
        LlamaModelParams::default()
            .with_n_gpu_layers(999)
            .with_devices(&[gpu_idx])
            .map_err(|e| anyhow::anyhow!("{e}"))?
    } else {
        LlamaModelParams::default()
            .with_n_gpu_layers(0)
            .with_devices(&[])
            .map_err(|e| anyhow::anyhow!("{e}"))?
    };

    let t = Instant::now();
    let model = Arc::new(
        LlamaModel::load_from_file(b, Path::new(&format!("{model_dir}/model.gguf")), &mparams)
            .map_err(|e| anyhow::anyhow!("load: {e}"))?,
    );
    let dim = usize::try_from(model.n_embd_out())?;
    let n_ctx = (budget as u32).max(1024);

    let make_ctx_params = || {
        #[allow(unused_mut)]
        let mut p = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(n_ctx))
            .with_n_seq_max(seqs as u32)
            .with_n_batch(budget as u32)
            .with_n_ubatch(budget as u32)
            .with_n_threads(threads as i32)
            .with_n_threads_batch(threads as i32)
            .with_embeddings(true)
            .with_pooling_type(pooling);
        #[cfg(feature = "gpu-module")]
        {
            let policy = match fa_mode {
                "on" | "enabled" => llama_cpp_sys_2::LLAMA_FLASH_ATTN_TYPE_ENABLED,
                "off" | "disabled" => llama_cpp_sys_2::LLAMA_FLASH_ATTN_TYPE_DISABLED,
                _ => llama_cpp_sys_2::LLAMA_FLASH_ATTN_TYPE_AUTO,
            };
            p = p.with_flash_attention_policy(policy);
        }
        p
    };

    let mut ctxs = Vec::with_capacity(workers);
    for _ in 0..workers {
        ctxs.push(
            model
                .new_context(b, make_ctx_params())
                .map_err(|e| anyhow::anyhow!("ctx: {e}"))?,
        );
    }
    let load = t.elapsed().as_secs_f64();

    let vram_free_after = if on_gpu {
        list_candidates()
            .into_iter()
            .find(|c| c.index == gpu_idx)
            .map_or(0, |c| c.memory_free)
    } else {
        0
    };

    // Warmup every context
    let t_first = Instant::now();
    let warm_tok = tokenize_one(&model, &texts[0], max_len)?;
    for ctx in &mut ctxs {
        let mut batch = LlamaBatch::new(warm_tok.0.len(), 1);
        batch.add_sequence(&warm_tok.0, 0, true)?;
        ctx.clear_kv_cache();
        if ctx.encode(&mut batch).is_err() {
            ctx.decode(&mut batch)?;
        }
        let _ = ctx.embeddings_seq_ith(0)?;
    }
    let first = t_first.elapsed().as_secs_f64();
    for w in texts.iter().take(8) {
        let tok = tokenize_one(&model, w, max_len)?;
        let mut batch = LlamaBatch::new(tok.0.len(), 1);
        batch.add_sequence(&tok.0, 0, true)?;
        ctxs[0].clear_kv_cache();
        if ctxs[0].encode(&mut batch).is_err() {
            ctxs[0].decode(&mut batch)?;
        }
        let _ = ctxs[0].embeddings_seq_ith(0)?;
    }

    let t_all = Instant::now();
    let mut tok_secs = 0.0f64;
    let mut decode_secs = 0.0f64;
    let mut total_tokens = 0usize;
    let mut total_groups = 0usize;
    let mut out: Vec<(Vec<f64>, bool)> = Vec::with_capacity(texts.len());

    let parts: Vec<&[String]> = texts.chunks(batch_size).collect();
    let mut next_tok_rx: Option<std::sync::mpsc::Receiver<anyhow::Result<Vec<Tokenized>>>> = None;

    for (pi, part) in parts.iter().enumerate() {
        let tt = Instant::now();
        let toks = if let Some(rx) = next_tok_rx.take() {
            rx.recv().map_err(|e| anyhow::anyhow!("tok recv: {e}"))??
        } else {
            part.iter()
                .map(|s| tokenize_one(&model, s, max_len))
                .collect::<anyhow::Result<Vec<_>>>()?
        };
        tok_secs += tt.elapsed().as_secs_f64();
        total_tokens += toks.iter().map(|(t, _)| t.len()).sum::<usize>();

        // Overlap tokenization of next 64-chunk batch on a background CPU thread while GPU runs.
        if overlap_tok && pi + 1 < parts.len() {
            let (tx, rx) = std::sync::mpsc::channel();
            let model_cl = Arc::clone(&model);
            let next_texts: Vec<String> = parts[pi + 1].to_vec();
            std::thread::spawn(move || {
                let res = next_texts
                    .iter()
                    .map(|s| tokenize_one(&model_cl, s, max_len))
                    .collect::<anyhow::Result<Vec<_>>>();
                let _ = tx.send(res);
            });
            next_tok_rx = Some(rx);
        }

        let groups = make_groups(&toks, seqs, budget, sort_lens);
        total_groups += groups.len();
        let mut part_out: Vec<Option<(Vec<f64>, bool)>> = vec![None; part.len()];

        let td = Instant::now();
        if workers == 1 {
            let ctx = &mut ctxs[0];
            let mut batch = LlamaBatch::new(budget, 1);
            for g in &groups {
                batch.clear();
                for (si, &idx) in g.iter().enumerate() {
                    batch.add_sequence(&toks[idx].0, si as i32, true)?;
                }
                ctx.clear_kv_cache();
                if ctx.encode(&mut batch).is_err() {
                    ctx.decode(&mut batch)?;
                }
                for (si, &idx) in g.iter().enumerate() {
                    let v = ctx.embeddings_seq_ith(si as i32)?;
                    let norm = v
                        .iter()
                        .map(|x| (*x as f64).powi(2))
                        .sum::<f64>()
                        .sqrt()
                        .max(1e-12);
                    let unit: Vec<f64> = v.iter().map(|x| *x as f64 / norm).collect();
                    part_out[idx] = Some((unit, toks[idx].1));
                }
            }
        } else {
            let next_group = std::sync::atomic::AtomicUsize::new(0);
            let results: Vec<anyhow::Result<Vec<WorkerRow>>> = std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                for ctx in &mut ctxs {
                    let toks_ref = &toks;
                    let groups_ref = &groups;
                    let next_ref = &next_group;
                    handles.push(s.spawn(move || -> anyhow::Result<Vec<WorkerRow>> {
                        let mut local = Vec::new();
                        let mut batch = LlamaBatch::new(budget, 1);
                        loop {
                            let gi = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if gi >= groups_ref.len() {
                                break;
                            }
                            let g = &groups_ref[gi];
                            batch.clear();
                            for (si, &idx) in g.iter().enumerate() {
                                batch.add_sequence(&toks_ref[idx].0, si as i32, true)?;
                            }
                            ctx.clear_kv_cache();
                            if ctx.encode(&mut batch).is_err() {
                                ctx.decode(&mut batch)?;
                            }
                            for (si, &idx) in g.iter().enumerate() {
                                let v = ctx.embeddings_seq_ith(si as i32)?;
                                let norm = v
                                    .iter()
                                    .map(|x| (*x as f64).powi(2))
                                    .sum::<f64>()
                                    .sqrt()
                                    .max(1e-12);
                                let unit: Vec<f64> = v.iter().map(|x| *x as f64 / norm).collect();
                                local.push((idx, unit, toks_ref[idx].1));
                            }
                        }
                        Ok(local)
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("worker panicked"))
                    .collect()
            });
            for res in results {
                for (idx, unit, cut) in res? {
                    part_out[idx] = Some((unit, cut));
                }
            }
        }
        decode_secs += td.elapsed().as_secs_f64();

        for item in part_out {
            out.push(item.expect("missing item"));
        }
    }
    let secs = t_all.elapsed().as_secs_f64();

    if !vectors.is_empty() {
        let mut bytes = Vec::with_capacity(out.len() * dim * 4);
        for (v, _) in &out {
            for x in v {
                bytes.extend_from_slice(&(*x as f32).to_le_bytes());
            }
        }
        std::fs::write(vectors, bytes)?;
    }

    println!(
        "{}",
        serde_json::json!({
            "chunks": out.len(),
            "seconds": secs,
            "chunks_per_s": out.len() as f64 / secs,
            "tokens": total_tokens,
            "tokens_per_s": total_tokens as f64 / secs,
            "avg_tokens": total_tokens as f64 / out.len() as f64,
            "groups": total_groups,
            "seqs": seqs,
            "budget": budget,
            "workers": workers,
            "fa": fa_mode,
            "sort": sort_lens,
            "overlap": overlap_tok,
            "batch_size": batch_size,
            "threads": threads,
            "tok_seconds": tok_secs,
            "decode_seconds": decode_secs,
            "load_seconds": load,
            "first_vector_seconds": first,
            "vram_used_mb": vram_free_before.saturating_sub(vram_free_after) as f64 / (1024.0 * 1024.0),
            "device": device_name,
            "cut": out.iter().filter(|(_, c)| *c).count(),
        })
    );
    Ok(())
}

fn run_sqlite_bench(
    model_dir: &str,
    chunks_path: &str,
    count: usize,
    stride: usize,
    on_gpu: bool,
) -> anyhow::Result<()> {
    if on_gpu {
        device::allow_gpu_for_bulk();
    }
    let all: Vec<String> = serde_json::from_slice(&std::fs::read(chunks_path)?)?;
    let texts: Vec<String> = all.into_iter().step_by(stride.max(1)).take(count).collect();
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("ingest.db");
    let mut c = footnote_search::store::open(&db_path, true)?;
    let t_insert = Instant::now();
    {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/doc.md','h1',1,'indexed','md')",
            [],
        )?;
        for (i, t) in texts.iter().enumerate() {
            let (h, b) = t.split_once('\n').unwrap_or(("", t.as_str()));
            footnote_search::store::add_chunk(&tx, 1, h, None, i as i64 + 1, b, "")?;
        }
        tx.commit()?;
    }
    let insert_secs = t_insert.elapsed().as_secs_f64();

    // Warmup model once via semantic::rebuild on a 16-chunk DB
    let warm_db = tmp.path().join("warm.db");
    {
        let mut wc = footnote_search::store::open(&warm_db, true)?;
        let tx = wc.transaction()?;
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/w.md','hw',1,'indexed','md')",
            [],
        )?;
        for (i, t) in texts.iter().take(16).enumerate() {
            let (h, b) = t.split_once('\n').unwrap_or(("", t.as_str()));
            footnote_search::store::add_chunk(&tx, 1, h, None, i as i64 + 1, b, "")?;
        }
        tx.commit()?;
        let _ =
            footnote_search::semantic::rebuild(&mut wc, &[std::path::PathBuf::from(model_dir)])?;
    }

    // Now time full semantic::rebuild on the 512-chunk DB (encoder already warm & resident)
    let t_rebuild = Instant::now();
    let report =
        footnote_search::semantic::rebuild(&mut c, &[std::path::PathBuf::from(model_dir)])?;
    let rebuild_secs = t_rebuild.elapsed().as_secs_f64();

    // Also measure pure SQLite write_tx cost for 8 batches x 64 quantized 768d blobs
    c.execute(
        "INSERT OR REPLACE INTO embedding_models VALUES('bench','{}','h',768)",
        [],
    )?;
    let fake_blob = vec![0u8; 4 + 768];
    let t_sql = Instant::now();
    for batch_idx in 0..(texts.len().div_ceil(64)) {
        c.execute_batch("BEGIN IMMEDIATE")?;
        for j in 0..64 {
            let id = (batch_idx * 64 + j) as i64 + 1;
            if id as usize > texts.len() {
                break;
            }
            c.execute(
                "INSERT OR REPLACE INTO embeddings VALUES('bench','chunk',?1,'sig',?2)",
                rusqlite::params![id, &fake_blob],
            )?;
        }
        c.execute_batch("COMMIT")?;
    }
    let sqlite_write_secs = t_sql.elapsed().as_secs_f64();

    println!(
        "{}",
        serde_json::json!({
            "chunks": texts.len(),
            "device": device::used(),
            "insert_chunks_seconds": insert_secs,
            "rebuild_seconds": rebuild_secs,
            "rebuild_chunks_per_s": texts.len() as f64 / rebuild_secs,
            "sqlite_write_tx_seconds": sqlite_write_secs,
            "sqlite_write_pct": 100.0 * sqlite_write_secs / rebuild_secs,
            "embedded": report["embedded"],
        })
    );
    Ok(())
}
