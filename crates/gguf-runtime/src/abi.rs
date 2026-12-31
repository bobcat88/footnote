//! The C ABI between the engine and the optional GGUF runtime (#458).
//!
//! One source for both sides: the runtime compiles this module, and `footnote-search` includes the same file with `#[path]`, so
//! the symbol names, signatures and version cannot drift apart. Any change to a name, a signature or the meaning of an argument
//! bumps `ABI_VERSION`; the engine refuses a runtime that reports another (and the plugin receipt records it).
//!
//! Conventions: strings are NUL-terminated UTF-8. A function that can fail returns `OK` or `ERR`; on `ERR` it stores a message in
//! `*err`, allocated by the runtime and released with `footnote_gguf_string_free`. JSON results are returned the same way.
#![allow(dead_code)]

use std::ffi::{c_char, c_int, c_void};

/// The ABI this file describes.
pub const ABI_VERSION: u32 = 3;

/// `FootnoteHostHandshake::version` this host writes. The handshake is optional and additive: it does not change `ABI_VERSION`.
pub const HANDSHAKE_VERSION: u32 = 1;
/// `FootnoteHostHandshake::host_id` this host writes.
pub const HANDSHAKE_HOST_ID: &str = "footnote";
/// The shortest nonce a runtime accepts.
pub const HANDSHAKE_MIN_NONCE_LEN: usize = 16;

/// What the host says about itself to `footnote_gguf_init_ex`. The byte slices are not NUL-terminated, and are only valid
/// for the duration of the call. It deters casual reuse of a runtime; it proves nothing about the caller.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FootnoteHostHandshake {
    pub version: u32,
    pub flags: u32,
    pub host_id: *const u8,
    pub host_id_len: usize,
    pub host_version: *const u8,
    pub host_version_len: usize,
    pub nonce: *const u8,
    pub nonce_len: usize,
}

pub const OK: c_int = 0;
pub const ERR: c_int = 1;

/// `footnote_gguf_abi_version() -> u32`: `ABI_VERSION` as the runtime was built.
pub const SYM_ABI_VERSION: &[u8] = b"footnote_gguf_abi_version\0";
pub type AbiVersionFn = unsafe extern "C" fn() -> u32;

/// `footnote_gguf_engine_version() -> *const c_char`: the engine version the runtime belongs to (static, never freed).
pub const SYM_ENGINE_VERSION: &[u8] = b"footnote_gguf_engine_version\0";
pub type EngineVersionFn = unsafe extern "C" fn() -> *const c_char;

/// `footnote_gguf_string_free(s)`: release a string the runtime returned.
pub const SYM_STRING_FREE: &[u8] = b"footnote_gguf_string_free\0";
pub type StringFreeFn = unsafe extern "C" fn(s: *mut c_char);

/// `footnote_gguf_init(backend_dir, vulkan, verbose, err)`: once per process, before anything else. Registers the CPU backend
/// module found in `backend_dir` (the runtime's own, verified folder) and, when `vulkan` is not null, ggml's Vulkan module at
/// that verified path. `verbose` != 0 keeps llama.cpp's logs.
pub const SYM_INIT: &[u8] = b"footnote_gguf_init\0";
pub type InitFn = unsafe extern "C" fn(
    backend_dir: *const c_char,
    vulkan: *const c_char,
    verbose: c_int,
    err: *mut *mut c_char,
) -> c_int;

/// `footnote_gguf_init_ex(backend_dir, vulkan, verbose, handshake, err)`: optional. `footnote_gguf_init` with a host
/// handshake; the host calls it instead whenever a runtime exports it.
pub const SYM_INIT_EX: &[u8] = b"footnote_gguf_init_ex\0";
pub type InitExFn = unsafe extern "C" fn(
    backend_dir: *const c_char,
    vulkan: *const c_char,
    verbose: c_int,
    handshake: *const FootnoteHostHandshake,
    err: *mut *mut c_char,
) -> c_int;

/// Optional Windows ROCm extension: register a verified HIP module by absolute path after `init`.
/// The caller has verified its DLLs and data, and preloaded any dynamically resolved dependencies.
pub const SYM_REGISTER_ROCM: &[u8] = b"footnote_gguf_register_rocm\0";
pub type RegisterRocmFn =
    unsafe extern "C" fn(module: *const c_char, err: *mut *mut c_char) -> c_int;

/// `footnote_gguf_devices(out, err)`: the backend devices as a JSON array of
/// `{"index", "name", "backend", "discrete", "memory_free"}`.
pub const SYM_DEVICES: &[u8] = b"footnote_gguf_devices\0";
pub type DevicesFn = unsafe extern "C" fn(out: *mut *mut c_char, err: *mut *mut c_char) -> c_int;

/// `footnote_gguf_inspect(path, out, err)`: load the weights on the CPU and describe the model as JSON
/// `{"name", "pooling", "dimension", "context"}`; refuses a model without an embedding pooling type.
pub const SYM_INSPECT: &[u8] = b"footnote_gguf_inspect\0";
pub type InspectFn = unsafe extern "C" fn(
    path: *const c_char,
    out: *mut *mut c_char,
    err: *mut *mut c_char,
) -> c_int;

/// `footnote_gguf_load(path, pooling, max_len, threads, seqs, gpu_index, model, dimension, err)`: load a model and its context.
/// `pooling` is "mean", "cls", "last" or "rank"; `gpu_index` < 0 keeps the model on the CPU, otherwise it is a device index from
/// `footnote_gguf_devices`. On `OK`, `*model` is an opaque handle released with `footnote_gguf_free`.
pub const SYM_LOAD: &[u8] = b"footnote_gguf_load\0";
pub type LoadFn = unsafe extern "C" fn(
    path: *const c_char,
    pooling: *const c_char,
    max_len: usize,
    threads: usize,
    seqs: usize,
    gpu_index: i64,
    model: *mut *mut c_void,
    dimension: *mut usize,
    err: *mut *mut c_char,
) -> c_int;

/// `footnote_gguf_embed_f32(model, texts, lens, n, vectors, cut, err)`: one unit vector per text (UTF-8, `lens[i]` bytes, no NUL),
/// written to `vectors[i * dimension ..]` (`n * dimension` values), and whether it was cut at `max_len` to `cut[i]`.
/// The output buffers must be initialized and must not alias each other or the inputs. On error, discard both outputs.
pub const SYM_EMBED: &[u8] = b"footnote_gguf_embed_f32\0";
pub type EmbedFn = unsafe extern "C" fn(
    model: *mut c_void,
    texts: *const *const u8,
    lens: *const usize,
    n: usize,
    vectors: *mut f32,
    cut: *mut u8,
    err: *mut *mut c_char,
) -> c_int;

/// `footnote_gguf_rank_f32(model, query, query_len, docs, doc_lens, n, scores, cut, err)`: score each `(query, docs[i])` pair
/// with a cross-encoder loaded using `pooling = "rank"`. Writes one raw finite logit to `scores[i]` (no L2 normalization) and
/// whether the pair was truncated at `max_len` to `cut[i]`. Output buffers must be initialized and distinct.
pub const SYM_RANK: &[u8] = b"footnote_gguf_rank_f32\0";
pub type RankFn = unsafe extern "C" fn(
    model: *mut c_void,
    query: *const u8,
    query_len: usize,
    docs: *const *const u8,
    doc_lens: *const usize,
    n: usize,
    scores: *mut f32,
    cut: *mut u8,
    err: *mut *mut c_char,
) -> c_int;

/// `footnote_gguf_free(model)`: release a model handle (null is ignored).
pub const SYM_FREE: &[u8] = b"footnote_gguf_free\0";
pub type FreeFn = unsafe extern "C" fn(model: *mut c_void);

/// The runtime's library file name on this platform (`footnote_gguf.dll`, `libfootnote_gguf.so`).
pub fn library_name() -> String {
    format!(
        "{}footnote_gguf{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

/// The llama.cpp libraries the runtime links, in load order (each one's imports before it).
pub fn dependency_names() -> Vec<String> {
    ["ggml-base", "ggml", "llama"]
        .iter()
        .map(|n| {
            format!(
                "{}{n}{}",
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_SUFFIX
            )
        })
        .collect()
}
