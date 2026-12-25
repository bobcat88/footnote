//! The GPU path against the CPU path (#657). Needs `--features vulkan`, `FOOTNOTE_GPU_TEST_MODEL` set to a jina-v5-nano model
//! folder and, for the first test, a discrete Vulkan GPU. A test that finds none of them says so and passes, so a machine without a
//! GPU or the model skips the bodies (CI builds without the `vulkan` feature and does not compile this file). Since #677 the GPU
//! is used only with the Vulkan module installed: copy the runtime build's `ggml-vulkan.dll` into `target/test-state/gpu/`
//! first, with its SHA-256 in `ggml-vulkan.dll.sha256` beside it (#482). Since #458 the GGUF runtime must be installed there too
//! (`FOOTNOTE_STATE_DIR=target/test-state footnote plugins install gguf-runtime --from ...`).
#![cfg(feature = "vulkan")]
use footnote_search::device;
use footnote_search::encoder::Encoder;
use footnote_search::llama::{GPU_TUNING, Gguf, Place, Tuning};
use std::path::PathBuf;

const SAMPLE: [&str; 6] = [
    "Document: The Django ORM translates QuerySet filters into SQL, and evaluates them lazily.",
    "Document: Les migrations décrivent comment faire évoluer le schéma de la base de données.",
    "Document: A template inherits from a base template with the extends tag and overrides blocks.",
    "Document: fn main() { println!(\"hello\"); } compiles with rustc and runs on every platform.",
    "Document: Middleware is a framework of hooks into Django's request and response processing.",
    "Document: Authentication verifies who a user is; authorization decides what they may do.",
];

/// The model directory the test may read: `FOOTNOTE_GPU_TEST_MODEL` only. The test state folder (`target/test-state`, set for every
/// test) holds no models, and a test must not look into the user's real state.
fn model_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("FOOTNOTE_GPU_TEST_MODEL")?);
    dir.join("model.gguf").is_file().then_some(dir)
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| f64::from(x) * f64::from(y))
        .sum()
}

#[test]
fn gpu_vectors_match_cpu_vectors() {
    let Some(dir) = model_dir() else {
        eprintln!("skipped: no jina-v5-nano model on disk");
        return;
    };
    device::allow_gpu_for_bulk();
    let found = footnote_search::llama::gpu_candidates().expect("backend");
    let gpu = match device::pick(&found) {
        Ok(d) => d.clone(),
        Err(why) => {
            eprintln!("skipped: no usable Vulkan GPU ({why})");
            return;
        }
    };
    let file = dir.join("model.gguf");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let (pooling, max_len) = (
        manifest["pooling"].as_str().unwrap(),
        manifest["max_length"].as_u64().unwrap() as usize,
    );
    let mut cpu = Gguf::load_placed(
        &file,
        pooling,
        max_len,
        Tuning {
            threads: 4,
            seqs: 1,
        },
        Place::Cpu,
    )
    .expect("CPU model");
    let mut on_gpu = Gguf::load_placed(&file, pooling, max_len, GPU_TUNING, Place::Gpu(gpu.index))
        .expect("GPU model");
    for text in SAMPLE {
        let a = cpu.embed_many_into_vectors(&[text]).unwrap();
        let b = on_gpu.embed_many_into_vectors(&[text]).unwrap();
        let c = cosine(a.vectors.row(0), b.vectors.row(0));
        assert!(c >= 0.999, "cosine {c} on {text:?}");
    }
}

/// No Vulkan loader: the encoder loads, embeds on the CPU, and says why. Runs in a child process because the loader is looked up
/// once per process.
#[test]
fn a_missing_loader_falls_back_to_the_cpu() {
    if std::env::var_os("FOOTNOTE_GPU_TEST_CHILD").is_some() {
        return child_without_loader();
    }
    if model_dir().is_none() {
        eprintln!("skipped: no jina-v5-nano model on disk");
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "gpu_embedding::a_missing_loader_falls_back_to_the_cpu",
            "--exact",
            "--nocapture",
        ])
        .env("FOOTNOTE_GPU_TEST_CHILD", "1")
        .env(
            "FOOTNOTE_VULKAN_LOADER",
            "no-such-vulkan-loader-for-footnote.dll",
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("CHILD OK: CPU ("), "{stdout}\n{stderr}");
}

fn child_without_loader() {
    let Some(dir) = model_dir() else { return };
    device::allow_gpu_for_bulk();
    let mut e = Encoder::load(&dir).unwrap_or_else(|err| panic!("encoder loads: {err}"));
    let texts: Vec<String> = SAMPLE.iter().map(|t| t.replace("Document: ", "")).collect();
    let done = e
        .encode(&texts, "passage")
        .unwrap_or_else(|err| panic!("embeds on the CPU: {err}"));
    assert_eq!(done.vectors.len(), texts.len());
    assert_eq!(done.vectors.dim(), e.dimension());
    let used = device::used().unwrap_or_else(|| panic!("the device is recorded"));
    assert!(used.starts_with("CPU ("), "{used}");
    println!("CHILD OK: {used}");
}

/// A first batch under `MIN_FIRST_BATCH` documents stays on the CPU (no GPU start for a handful of chunks); a bigger one goes to
/// the GPU, and its vectors agree with the CPU's.
#[test]
fn a_handful_of_documents_stays_on_the_cpu_and_a_batch_goes_to_the_gpu() {
    let Some(dir) = model_dir() else {
        eprintln!("skipped: no jina-v5-nano model on disk");
        return;
    };
    device::allow_gpu_for_bulk();
    let found = footnote_search::llama::gpu_candidates().expect("backend");
    if let Err(why) = device::pick(&found) {
        eprintln!("skipped: no usable Vulkan GPU ({why})");
        return;
    }
    let texts: Vec<String> = SAMPLE
        .iter()
        .cycle()
        .take(device::MIN_FIRST_BATCH)
        .map(|t| t.replace("Document: ", ""))
        .collect();
    let mut e = Encoder::load(&dir).expect("encoder loads");
    let few = e.encode(&texts[..3], "passage").expect("embeds");
    let used = device::used().unwrap();
    assert!(used.starts_with("CPU ("), "{used}");
    let many = e.encode(&texts, "passage").expect("embeds");
    let used = device::used().unwrap();
    assert!(used.starts_with("GPU "), "{used}");
    for (a, b) in few.vectors.rows().zip(many.vectors.rows()) {
        assert!(cosine(a, b) >= 0.999);
    }
}
