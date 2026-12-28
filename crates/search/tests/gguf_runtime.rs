//! The optional GGUF runtime (#458), end to end: a built runtime installed in a test state folder as the plugin manager places it
//! (its library, llama.cpp's three and the one CPU module for this processor, with a receipt), then a tiny BERT embedding model
//! written here loads, is inspected and embeds through it.
//!
//! Needs `FOOTNOTE_GGUF_RUNTIME_DIR`: a folder holding a runtime build (`footnote_gguf`, `llama`, `ggml`, `ggml-base` and the
//! `ggml-cpu-*` modules: the outputs of `cargo build --release --manifest-path crates/gguf-runtime/Cargo.toml`). Without it the
//! test says so and passes; the engine gate builds no llama.cpp.
#![cfg(feature = "llama")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
#[allow(clippy::duplicate_mod)]
#[path = "../../../tests/support/skip.rs"]
mod test_skip;
use footnote_search::llama;
use std::path::{Path, PathBuf};

const N_EMBD: usize = 32;
const N_FF: usize = 64;
const N_CTX: usize = 64;
const N_VOCAB: usize = 128;

/// A GGUF v3 writer for the few value types the model needs.
struct Gguf {
    kv: Vec<u8>,
    n_kv: u64,
    tensors: Vec<(String, Vec<u64>, Vec<f32>)>,
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    b.extend((s.len() as u64).to_le_bytes());
    b.extend(s.as_bytes());
}

impl Gguf {
    fn key(&mut self, k: &str, ty: u32) {
        put_str(&mut self.kv, k);
        self.kv.extend(ty.to_le_bytes());
        self.n_kv += 1;
    }
    fn u32(&mut self, k: &str, v: u32) {
        self.key(k, 4);
        self.kv.extend(v.to_le_bytes());
    }
    fn f32(&mut self, k: &str, v: f32) {
        self.key(k, 6);
        self.kv.extend(v.to_le_bytes());
    }
    fn bool(&mut self, k: &str, v: bool) {
        self.key(k, 7);
        self.kv.push(u8::from(v));
    }
    fn str(&mut self, k: &str, v: &str) {
        self.key(k, 8);
        put_str(&mut self.kv, v);
    }
    fn strs(&mut self, k: &str, v: &[String]) {
        self.key(k, 9);
        self.kv.extend(8u32.to_le_bytes());
        self.kv.extend((v.len() as u64).to_le_bytes());
        for s in v {
            put_str(&mut self.kv, s);
        }
    }
    fn i32s(&mut self, k: &str, v: &[i32]) {
        self.key(k, 9);
        self.kv.extend(5u32.to_le_bytes());
        self.kv.extend((v.len() as u64).to_le_bytes());
        for x in v {
            self.kv.extend(x.to_le_bytes());
        }
    }
    fn tensor(&mut self, name: &str, dims: &[usize], data: Vec<f32>) {
        assert_eq!(dims.iter().product::<usize>(), data.len(), "{name}");
        self.tensors
            .push((name.into(), dims.iter().map(|&d| d as u64).collect(), data));
    }
    fn bytes(self) -> Vec<u8> {
        const ALIGN: usize = 32;
        let mut b = b"GGUF".to_vec();
        b.extend(3u32.to_le_bytes());
        b.extend((self.tensors.len() as u64).to_le_bytes());
        b.extend(self.n_kv.to_le_bytes());
        b.extend(self.kv);
        let mut offset = 0usize;
        for (name, dims, data) in &self.tensors {
            put_str(&mut b, name);
            b.extend((dims.len() as u32).to_le_bytes());
            for d in dims {
                b.extend(d.to_le_bytes());
            }
            b.extend(0u32.to_le_bytes()); // F32
            b.extend((offset as u64).to_le_bytes());
            offset += (data.len() * 4).div_ceil(ALIGN) * ALIGN;
        }
        b.resize(b.len().div_ceil(ALIGN) * ALIGN, 0);
        for (_, _, data) in &self.tensors {
            let start = b.len();
            for x in data {
                b.extend(x.to_le_bytes());
            }
            b.resize(start + (data.len() * 4).div_ceil(ALIGN) * ALIGN, 0);
        }
        b
    }
}

/// A one-layer BERT embedding model with small fixed pseudo-random weights and mean pooling.
fn tiny_bert() -> Vec<u8> {
    let mut seed = 0x2545_f491_u32;
    let mut rand = |n: usize| -> Vec<f32> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.2
            })
            .collect()
    };
    let ones = |n: usize| vec![1.0f32; n];
    let zeros = |n: usize| vec![0.0f32; n];
    let words = [
        "hello", "world", "the", "a", "b", "c", "test", "footnote", "model", "vector", "search",
        "memory",
    ];
    let mut tokens: Vec<String> = (0..N_VOCAB).map(|i| format!("[unused{i}]")).collect();
    tokens[0] = "[PAD]".into();
    tokens[100] = "[UNK]".into();
    tokens[101] = "[CLS]".into();
    tokens[102] = "[SEP]".into();
    tokens[103] = "[MASK]".into();
    for (i, w) in words.iter().enumerate() {
        tokens[1 + i] = (*w).into();
    }
    let types: Vec<i32> = (0..N_VOCAB)
        .map(|i| {
            if [0, 100, 101, 102, 103].contains(&i) {
                3
            } else {
                1
            }
        })
        .collect();

    let mut g = Gguf {
        kv: Vec::new(),
        n_kv: 0,
        tensors: Vec::new(),
    };
    g.str("general.architecture", "bert");
    g.str("general.name", "tiny-bert-test");
    g.u32("bert.context_length", N_CTX as u32);
    g.u32("bert.embedding_length", N_EMBD as u32);
    g.u32("bert.feed_forward_length", N_FF as u32);
    g.u32("bert.block_count", 1);
    g.u32("bert.attention.head_count", 2);
    g.f32("bert.attention.layer_norm_epsilon", 1e-12);
    g.bool("bert.attention.causal", false);
    g.u32("bert.pooling_type", 1);
    g.str("tokenizer.ggml.model", "bert");
    g.strs("tokenizer.ggml.tokens", &tokens);
    g.i32s("tokenizer.ggml.token_type", &types);
    g.u32("tokenizer.ggml.token_type_count", 2);

    g.tensor(
        "token_embd.weight",
        &[N_EMBD, N_VOCAB],
        rand(N_EMBD * N_VOCAB),
    );
    g.tensor("token_types.weight", &[N_EMBD, 2], rand(N_EMBD * 2));
    g.tensor(
        "position_embd.weight",
        &[N_EMBD, N_CTX],
        rand(N_EMBD * N_CTX),
    );
    g.tensor("token_embd_norm.weight", &[N_EMBD], ones(N_EMBD));
    g.tensor("token_embd_norm.bias", &[N_EMBD], zeros(N_EMBD));
    for t in ["attn_q", "attn_k", "attn_v", "attn_output"] {
        g.tensor(
            &format!("blk.0.{t}.weight"),
            &[N_EMBD, N_EMBD],
            rand(N_EMBD * N_EMBD),
        );
        g.tensor(&format!("blk.0.{t}.bias"), &[N_EMBD], zeros(N_EMBD));
    }
    for t in ["attn_output_norm", "layer_output_norm"] {
        g.tensor(&format!("blk.0.{t}.weight"), &[N_EMBD], ones(N_EMBD));
        g.tensor(&format!("blk.0.{t}.bias"), &[N_EMBD], zeros(N_EMBD));
    }
    g.tensor("blk.0.ffn_up.weight", &[N_EMBD, N_FF], rand(N_EMBD * N_FF));
    g.tensor("blk.0.ffn_up.bias", &[N_FF], zeros(N_FF));
    g.tensor(
        "blk.0.ffn_down.weight",
        &[N_FF, N_EMBD],
        rand(N_FF * N_EMBD),
    );
    g.tensor("blk.0.ffn_down.bias", &[N_EMBD], zeros(N_EMBD));
    g.bytes()
}

/// Place the built runtime as `footnote plugins install gguf-runtime` does: the files and the receipt.
fn install_runtime(built: &Path, state: &Path) {
    let dir = llama::runtime_dir(state);
    assert!(
        dir.starts_with(state),
        "runtime dir escapes test state: {} not under {}",
        dir.display(),
        state.display()
    );
    let receipt_path = llama::runtime_receipt_path(state);
    assert!(
        receipt_path.starts_with(state),
        "runtime receipt path escapes test state: {} not under {}",
        receipt_path.display(),
        state.display()
    );
    std::fs::create_dir_all(&dir).unwrap();
    let variant = llama::host_cpu_variant().expect("a CPU module for this processor");
    let mut companions = llama::runtime_dependency_files();
    companions.push(llama::cpu_module_file(variant));
    let mut files = Vec::new();
    for name in &companions {
        std::fs::copy(built.join(name), dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let bytes = std::fs::read(dir.join(name)).unwrap();
        files.push(serde_json::json!({"name": name, "sha256": footnote_core::hash(&bytes), "size_bytes": bytes.len()}));
    }
    let library = llama::runtime_library_file();
    std::fs::copy(built.join(&library), dir.join(&library)).unwrap();
    let bytes = std::fs::read(dir.join(&library)).unwrap();
    let receipt = serde_json::json!({
        "id": llama::RUNTIME_PLUGIN_ID, "name": "GGUF runtime (llama.cpp)",
        "platform": footnote_search::device::current_platform(), "version": env!("CARGO_PKG_VERSION"),
        "abi_version": llama::RUNTIME_ABI_VERSION, "sha256": footnote_core::hash(&bytes), "size_bytes": bytes.len(),
        "source": "test", "path": dir.join(&library), "installed_at": 0, "verified_at": 0,
        "signature_key_id": null, "manifest_verified": false, "files": files,
    });
    std::fs::write(&receipt_path, receipt.to_string()).unwrap();
}

#[test]
fn a_gguf_model_loads_and_embeds_through_the_installed_runtime() {
    const CHILD: &str = "FOOTNOTE_GGUF_RUNTIME_TEST_CHILD";
    let Some(built) = std::env::var_os("FOOTNOTE_GGUF_RUNTIME_DIR").map(PathBuf::from) else {
        test_skip::skip("FOOTNOTE_GGUF_RUNTIME_DIR names no runtime build");
        return;
    };
    if std::env::var_os(CHILD).is_none() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gguf_runtime::a_gguf_model_loads_and_embeds_through_the_installed_runtime",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("FOOTNOTE_STATE_DIR", &state)
            .env_remove("FOOTNOTE_RUNTIME_DIR")
            .env_remove("FOOTNOTE_PLUGINS_DIR")
            .env_remove("FOOTNOTE_MODELS_DIR")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    }
    let state = PathBuf::from(std::env::var_os("FOOTNOTE_STATE_DIR").unwrap());
    let t = tempfile::tempdir().unwrap();
    let model = t.path().join("tiny.gguf");
    std::fs::write(&model, tiny_bert()).unwrap();

    // Without the runtime: GGUF is unavailable with a reason, and nothing loads.
    assert!(!footnote_search::gguf_runtime_ready());
    let err = llama::Gguf::load(&model, "mean", 64).err().unwrap();
    assert!(format!("{err:#}").contains("not installed"), "{err:#}");

    install_runtime(&built, &state);
    let v = llama::verify_runtime(&state).unwrap();
    assert!(footnote_search::gguf_runtime_ready(), "{v:?}");

    let info = llama::inspect(&model).unwrap();
    assert_eq!(
        (
            info.name.as_str(),
            info.pooling.as_str(),
            info.dimension,
            info.context
        ),
        ("tiny-bert-test", "mean", N_EMBD, N_CTX)
    );
    let mut g = llama::Gguf::load(&model, "mean", 64).unwrap();
    assert_eq!(g.dimension(), N_EMBD);
    let texts = ["hello world", "the footnote search model", "hello world"];
    assert_eq!(llama::RUNTIME_ABI_VERSION, 3);
    let out = g.embed_many_into_vectors(&texts).unwrap();
    assert_eq!(out.vectors.len(), 3);
    assert_eq!(out.truncated_at_limit, 0);
    for v in out.vectors.rows() {
        assert_eq!(v.len(), N_EMBD);
        let norm = v.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6, "{norm}");
    }
    assert_eq!(
        out.vectors.row(0),
        out.vectors.row(2),
        "the same text gives the same vector"
    );
    assert_ne!(
        out.vectors.row(0),
        out.vectors.row(1),
        "different texts give different vectors"
    );
    let one = g.embed_many_into_vectors(&texts[..1]).unwrap();
    assert_eq!(one.vectors.row(0), out.vectors.row(0));
    // A long text is cut at max_length and says so.
    let long = "hello ".repeat(200);
    let mixed = g
        .embed_many_into_vectors(&[texts[0], &long, texts[1]])
        .unwrap();
    assert_eq!(mixed.truncated_at_limit, 1);
    assert_eq!(mixed.vectors.row(0), out.vectors.row(0));
    assert_eq!(mixed.vectors.row(2), out.vectors.row(1));
    // The device list holds the CPU.
    assert!(!llama::gpu_candidates().unwrap().is_empty());
    drop(g);
    // A file that is not a model is refused with a message, not a crash.
    let junk = t.path().join("junk.gguf");
    std::fs::write(&junk, b"GGUF not really").unwrap();
    assert!(llama::inspect(&junk).is_err());
}
