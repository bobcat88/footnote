//! Throughput of the GGUF encoder for one worker, one variant per process (#629, #76).
//!
//! Default mode benchmarks the shipped `Gguf::load_placed` / `embed_many_into_vectors` path:
//! `cargo run --release -p footnote-search --features llama --example embed_bench -- --model <dir> --chunks <chunks.json>
//!  [--count N] [--stride S] [--seqs B] [--threads T] [--batch-size M] [--kind passage|query] [--vectors out.f32] [--device cpu|gpu] [--probe]`
//!
//! The GGUF runtime (#458) must be installed (`footnote plugins install gguf-runtime --yes`).
//!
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
use std::path::Path;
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

pub fn main() -> anyhow::Result<()> {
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
    let batch_size: usize = arg("--batch-size", 64);
    let sqlite_bench = has_flag("--sqlite-bench");
    let vectors: String = arg("--vectors", String::new());
    let prefix_kind: String = arg("--kind", String::from("passage"));

    if sqlite_bench {
        return run_sqlite_bench(&model_dir, &chunks_path, count, stride, on_gpu);
    }
    if has_flag("--exp") {
        // The INF-31 sweep (#76) drove llama.cpp directly; since #458 the engine reaches llama.cpp only through the optional
        // runtime's C ABI. Its conclusion (seqs = 1 on the GPU) is `GPU_TUNING`; the sweep's code is in git history.
        anyhow::bail!(
            "--exp was removed with the optional GGUF runtime (#458); see the git history of this example"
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
            let d =
                device::pick_for_bulk(&found).map_err(|e| anyhow::anyhow!("no GPU to use: {e}"))?;
            device_name = format!("{} ({})", d.name, d.backend);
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
    g.embed_many_into_vectors(&texts[..1])?;
    let first = t.elapsed().as_secs_f64();
    for w in texts.iter().take(8) {
        g.embed_many_into_vectors(std::slice::from_ref(w))?;
    }
    let t = Instant::now();
    let mut out = footnote_search::encoder::Vectors::with_capacity(g.dimension(), texts.len());
    let mut cut = 0;
    for part in texts.chunks(batch_size) {
        let batch = g.embed_many_into_vectors(part)?;
        out.append(&batch.vectors)?;
        cut += batch.truncated_at_limit;
    }
    let secs = t.elapsed().as_secs_f64();
    if !vectors.is_empty() {
        let mut bytes = Vec::with_capacity(out.len() * g.dimension() * 4);
        for v in out.rows() {
            for x in v {
                bytes.extend_from_slice(&x.to_le_bytes());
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
            "cut": cut,
            "vram_used_mb": vram_free_before.saturating_sub(vram_free_after) as f64 / (1024.0 * 1024.0),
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
