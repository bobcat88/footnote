//! Throughput of the GGUF encoder for one worker, one variant per process (#629).
//!
//! `cargo run --release -p footnote-search --features llama --example embed_bench -- --model <dir> --chunks <chunks.json>
//!  [--count N] [--stride S] [--seqs B] [--threads T] [--vectors out.f32] [--device cpu|gpu] [--probe]`
//!
//! `--device gpu` (a `--features vulkan` build) puts the model on the discrete Vulkan GPU `device::pick` chooses, with the GPU's own
//! default tuning unless `--seqs` or `--threads` is given; `--device cpu` (the default) keeps everything on the CPU, with the Vulkan
//! instance never created unless `--probe` asks for it (the cost of the backend in a process that does not use it, #657).
//!
//! `chunks.json` is a JSON array of chunk texts (heading, newline, text: what `rebuild-embeddings` embeds). Every `S`-th chunk is
//! kept, up to `N`. The passage prefix comes from the model's manifest. Chunks go to the encoder 64 at a time, as
//! `semantic::encode` hands them over. Eight untimed chunks warm the model first. One JSON line is printed.
use footnote_search::device;
use footnote_search::llama::{GPU_TUNING, Gguf, Place, Tuning};
use std::time::Instant;

fn arg<T: std::str::FromStr>(name: &str, default: T) -> T {
    let a: Vec<String> = std::env::args().collect();
    a.iter()
        .position(|x| x == name)
        .and_then(|i| a.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() -> anyhow::Result<()> {
    let model: String = arg("--model", String::new());
    let chunks: String = arg("--chunks", String::new());
    let (count, stride, seqs): (usize, usize, usize) =
        (arg("--count", 256), arg("--stride", 16), arg("--seqs", 1));
    let on_gpu = arg("--device", String::from("cpu")) == "gpu";
    let defaults = if on_gpu {
        GPU_TUNING
    } else {
        Tuning::default()
    };
    let threads: usize = arg("--threads", defaults.threads);
    let seqs: usize = if std::env::args().any(|a| a == "--seqs") {
        seqs
    } else {
        defaults.seqs
    };
    let vectors: String = arg("--vectors", String::new());
    let started = Instant::now();
    let mut device_name = String::from("CPU");
    let mut place = Place::Cpu;
    if on_gpu || std::env::args().any(|a| a == "--probe") {
        device::allow_gpu_for_bulk();
        let found = footnote_search::llama::gpu_candidates()?;
        if on_gpu {
            let d = device::pick(&found).map_err(|e| anyhow::anyhow!("no GPU to use: {e}"))?;
            device_name = format!("{} (Vulkan)", d.name);
            place = Place::Gpu(d.index);
        }
    }
    let probe_seconds = started.elapsed().as_secs_f64();

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(format!("{model}/manifest.json"))?)?;
    let prefix = manifest["passage_prefix"].as_str().unwrap_or("");
    let all: Vec<String> = serde_json::from_slice(&std::fs::read(&chunks)?)?;
    let texts: Vec<String> = all
        .iter()
        .step_by(stride.max(1))
        .take(count)
        .map(|t| format!("{prefix}{t}"))
        .collect();

    let t = Instant::now();
    let mut g = Gguf::load_placed(
        std::path::Path::new(&format!("{model}/model.gguf")),
        manifest["pooling"].as_str().unwrap_or("last"),
        manifest["max_length"].as_u64().unwrap_or(512) as usize,
        Tuning { threads, seqs },
        place,
    )?;
    let load = t.elapsed().as_secs_f64();
    let t = Instant::now();
    g.embed(&texts[0])?; // the first decode builds the device's pipelines: the cold-cache cost is here
    let first = t.elapsed().as_secs_f64();
    for w in texts.iter().take(8) {
        g.embed(w)?;
    }
    let t = Instant::now();
    let mut out = Vec::with_capacity(texts.len());
    for part in texts.chunks(64) {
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
        })
    );
    Ok(())
}
