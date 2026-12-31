# Footnote GGUF Plugin C ABI Contract (`footnote_gguf_*`)

This document specifies the versioned C ABI (`ABI_VERSION = 3`) between the Footnote engine (`footnote-search`) and any dynamically loaded GGUF runtime plugin (`crates/gguf-runtime` or an alternative backend implementing the same contract).

The canonical Rust definitions for all constants, symbol names, and function pointer types live in [`crates/gguf-runtime/src/abi.rs`](../crates/gguf-runtime/src/abi.rs), which is compiled into both the runtime crate and `footnote-search` so the two sides cannot drift.

## 1. Versioning, Library Naming, and Load Order

- **ABI version:** `ABI_VERSION = 3` (`u32`). Any change to a symbol name, parameter/return type, JSON schema, ownership rule, or behavioral contract bumps `ABI_VERSION`. The engine refuses any library whose `footnote_gguf_abi_version()` does not match `ABI_VERSION`.
- **Engine version:** `footnote_gguf_engine_version()` returns a static NUL-terminated UTF-8 string matching the Footnote workspace version (e.g. `"0.18.0"`). The engine refuses a plugin built for a different engine version.
- **Return codes:**
  - `OK = 0` (`c_int`)
  - `ERR = 1` (`c_int`)
- **Plugin library filename:**
  - Linux: `libfootnote_gguf.so`
  - Windows: `footnote_gguf.dll`
  - macOS: `libfootnote_gguf.dylib`
- **Reference dependency load order (`llama.cpp` backend):** When shipping dynamic `ggml`/`llama` dependencies beside the plugin, the engine loads them in dependency order before opening the plugin: `ggml-base`, `ggml`, `llama`, then `footnote_gguf`. Alternative backends that do not use `ggml` ship as standalone providers (below) with no dependency files.

### 1.1 Standalone single-file providers

A GGUF runtime provider (`footnote plugins add-provider <folder>`, then `select <id>`) may be one self-contained library. Its package holds `libfootnote_gguf.so` (`footnote_gguf.dll` on Windows) and its `.sig`, a signed `plugins-manifest.json` with a `provider` block whose `plugins` entries list that file alone for the platform, the manifest's `.sig`, and the optional license notice.

- A package without a `provider` block, or with the provider id `gguf-runtime`, is refused. A package that lists some but not all of the `llama.cpp` files is refused.
- Selecting it keeps a copy of the installed default, places the one library in the runtime folder and removes the `llama.cpp` files there once the swap has succeeded. A failed swap leaves the previous files. `footnote plugins reset` restores the kept default.
- Its receipt records the provider id and an empty `files` list. `footnote plugins verify` and the engine then require the library alone, with the same SHA-256, link, stray-library, policy, ABI, engine-version and platform checks. The default `gguf-runtime` still requires all its files.
- `footnote plugins list` reports `"standalone": true` or `false` on each entry of `gguf_providers.providers`.

## 2. Exported Symbols (12 Total)

10 symbols are **required** on all platforms. 2 are **optional**: `footnote_gguf_register_rocm` (Windows ROCm) and `footnote_gguf_init_ex` (host handshake).

| # | Symbol | Required | Signature (C) |
|---|---|---|---|
| 1 | `footnote_gguf_abi_version` | Yes | `uint32_t footnote_gguf_abi_version(void);` |
| 2 | `footnote_gguf_engine_version` | Yes | `const char *footnote_gguf_engine_version(void);` |
| 3 | `footnote_gguf_string_free` | Yes | `void footnote_gguf_string_free(char *s);` |
| 4 | `footnote_gguf_init` | Yes | `int footnote_gguf_init(const char *backend_dir, const char *vulkan, int verbose, char **err);` |
| 5 | `footnote_gguf_register_rocm` | Optional (Windows ROCm) | `int footnote_gguf_register_rocm(const char *module, char **err);` |
| 6 | `footnote_gguf_devices` | Yes | `int footnote_gguf_devices(char **out, char **err);` |
| 7 | `footnote_gguf_inspect` | Yes | `int footnote_gguf_inspect(const char *path, char **out, char **err);` |
| 8 | `footnote_gguf_load` | Yes | `int footnote_gguf_load(const char *path, const char *pooling, size_t max_len, size_t threads, size_t seqs, int64_t gpu_index, void **model, size_t *dimension, char **err);` |
| 9 | `footnote_gguf_embed_f32` | Yes | `int footnote_gguf_embed_f32(void *model, const uint8_t *const *texts, const size_t *lens, size_t n, float *vectors, uint8_t *cut, char **err);` |
| 10 | `footnote_gguf_rank_f32` | Yes | `int footnote_gguf_rank_f32(void *model, const uint8_t *query, size_t query_len, const uint8_t *const *docs, const size_t *doc_lens, size_t n, float *scores, uint8_t *cut, char **err);` |
| 11 | `footnote_gguf_free` | Yes | `void footnote_gguf_free(void *model);` |
| 12 | `footnote_gguf_init_ex` | Optional | `int footnote_gguf_init_ex(const char *backend_dir, const char *vulkan, int verbose, const FootnoteHostHandshake *handshake, char **err);` |

## 3. Data Layouts & JSON Schemas

The only `#[repr(C)]` struct that crosses the FFI boundary is the optional `FootnoteHostHandshake` (§3.5). Complex metadata is exchanged as UTF-8 JSON strings (`*mut c_char`), model instances are opaque handles (`*mut c_void`), and bulk tensors are flat caller-allocated primitive buffers.

### 3.1 `footnote_gguf_devices` JSON Schema

On `OK`, `*out` is a NUL-terminated UTF-8 JSON array of device objects:

```json
[
  {
    "index": 0,
    "name": "CPU",
    "backend": "CPU",
    "discrete": false,
    "memory_free": 17179869184
  }
]
```

| Field | JSON Type | Meaning |
|---|---|---|
| `index` | unsigned integer (`usize`) | Device index passed as `gpu_index` to `footnote_gguf_load` |
| `name` | string | Human-readable device description (falls back to device name if empty) |
| `backend` | string | Backend identifier (e.g. `"CPU"`, `"Vulkan"`, `"Metal"`, `"ROCm"`) |
| `discrete` | boolean | `true` for discrete GPU devices, `false` otherwise |
| `memory_free` | unsigned integer (`u64`) | Reported free device memory in bytes |

### 3.2 `footnote_gguf_inspect` JSON Schema

On `OK`, `*out` is a NUL-terminated UTF-8 JSON object describing an embedding GGUF model:

```json
{
  "name": "jina-embeddings-v5-text-nano",
  "pooling": "mean",
  "dimension": 768,
  "context": 8192
}
```

| Field | JSON Type | Meaning |
|---|---|---|
| `name` | string | `general.name` metadata (empty string if absent) |
| `pooling` | string | One of `"mean"`, `"cls"`, or `"last"` (models without an embedding pooling type must be rejected with `ERR`) |
| `dimension` | unsigned integer (`usize`) | Positive output embedding width (`> 0`) |
| `context` | unsigned integer (`usize`) | Model context length (`<arch>.context_length`, default `512` if absent) |

### 3.3 `footnote_gguf_embed_f32` Buffer Layout

- **Inputs:**
  - `texts`: array of `n` pointers (`const uint8_t *`), each pointing to `lens[i]` valid UTF-8 bytes (no NUL terminator required). When `lens[i] == 0`, `texts[i]` may be null.
  - `lens`: array of `n` byte lengths (`size_t`).
- **Outputs (caller-allocated, initialized, non-aliasing):**
  - `vectors`: row-major `float` buffer of length `n * dimension`. Vector `i` occupies `vectors[i * dimension .. (i + 1) * dimension]`.
  - `cut`: `uint8_t` buffer of length `n`. `cut[i]` is `1` if text `i` was truncated to fit `max_len`, otherwise `0`.
- **Bounds & alignment:** All non-empty slice pointers must be non-null, properly aligned for their element type, and satisfy `len * sizeof(T) <= isize::MAX`.

### 3.4 `footnote_gguf_rank_f32` Buffer Layout

- **Inputs:**
  - `query` / `query_len`: valid UTF-8 byte slice (no NUL terminator required). When `query_len == 0`, `query` may be null.
  - `docs` / `doc_lens`: `n` valid UTF-8 byte slices (same rules as `texts`/`lens`).
- **Outputs (caller-allocated, initialized, non-aliasing):**
  - `scores`: `float` buffer of length `n`. `scores[i]` receives the raw finite logit for `(query, docs[i])`.
  - `cut`: `uint8_t` buffer of length `n`. `cut[i]` is `1` if the `(query, docs[i])` pair was truncated to fit `max_len`, otherwise `0`.

### 3.5 `FootnoteHostHandshake`

```c
typedef struct {
    uint32_t version;          /* HANDSHAKE_VERSION = 1 */
    uint32_t flags;            /* 0 */
    const uint8_t *host_id;    /* "footnote", not NUL-terminated */
    size_t host_id_len;
    const uint8_t *host_version; /* engine version, not NUL-terminated */
    size_t host_version_len;
    const uint8_t *nonce;      /* random bytes from the OS */
    size_t nonce_len;          /* at least HANDSHAKE_MIN_NONCE_LEN = 16; Footnote sends 32 */
} FootnoteHostHandshake;
```

The struct and its byte slices are valid only for the duration of the call. The handshake deters casual reuse of a runtime; it does not authenticate the host.

## 4. Per-Symbol Behavioral Contract

### `footnote_gguf_abi_version`
- Returns `ABI_VERSION` (`3`). Never fails, never allocates, safe before `footnote_gguf_init`.

### `footnote_gguf_engine_version`
- Returns a non-null pointer to a static NUL-terminated UTF-8 string. Never fails, safe before `footnote_gguf_init`. Caller **must not** pass this pointer to `footnote_gguf_string_free`.

### `footnote_gguf_string_free`
- Releases a `*mut c_char` previously allocated by the runtime (`*out` or `*err`).
- Passing `NULL` is a documented safe no-op.
- Must be called at most once per returned string; double-free is undefined behavior.

### `footnote_gguf_init`
- Initializes the runtime once per process before any call to `devices`, `inspect`, `load`, or `register_rocm`.
- `backend_dir`: required NUL-terminated UTF-8 absolute path to the verified directory holding the CPU backend module(s).
- `vulkan`: optional (`NULL` or NUL-terminated UTF-8 absolute path to the Vulkan backend module). A relative path or unloadable Vulkan module must not abort initialization; the runtime falls back to CPU.
- `verbose`: `0` suppresses backend stderr logging; non-zero keeps logs enabled.
- **Idempotency & late GPU registration:** Subsequent calls after a successful CPU-only `init` succeed (`OK`). If a subsequent call supplies a non-null `vulkan` path and Vulkan has not yet been attempted, the runtime attempts to register it once under the registry write lock.

### `footnote_gguf_init_ex` (Optional)
- When a runtime exports it, the host calls it **instead of** `footnote_gguf_init`, including for late Vulkan registration; otherwise the host calls `footnote_gguf_init`. It is additive and does not change `ABI_VERSION`. `footnote_gguf_init` must still be exported.
- `backend_dir`, `vulkan`, `verbose`, idempotency and late GPU registration are as for `footnote_gguf_init`.
- Returns `ERR`, initializing nothing, for a `handshake` whose `version` is not `1` or whose `nonce_len` is below `16`.
- A runtime may refuse plain `footnote_gguf_init` with `ERR` and initialize only through this symbol.

### `footnote_gguf_register_rocm` (Optional)
- Present only on builds that enable Windows ROCm support (`all(windows, feature = "rocm")`). Callers must resolve this symbol optionally.
- Requires `footnote_gguf_init` to have succeeded first.
- `module`: required NUL-terminated UTF-8 absolute path to `ggml-hip.dll`. The caller pre-verifies and preloads dependent DLLs before calling.

### `footnote_gguf_devices`
- Requires `footnote_gguf_init` (or `_init_ex`) to have succeeded; calling before returns `ERR`.
- Rejects `out == NULL` with `ERR`.
- On `OK`, writes a newly allocated JSON array string to `*out` (owned by caller; free with `footnote_gguf_string_free`).

### `footnote_gguf_inspect`
- Requires `footnote_gguf_init` to have succeeded; calling before `init` returns `ERR`.
- Rejects `path == NULL`, `out == NULL`, invalid UTF-8 paths, missing files, unreadable/non-GGUF files, and GGUF files lacking a supported embedding pooling type (`mean`, `cls`, `last`) with `ERR`.
- Loads weights on the CPU only and frees them before returning.
- On `OK`, writes a newly allocated JSON object string to `*out` (owned by caller; free with `footnote_gguf_string_free`).

### `footnote_gguf_load`
- Requires `footnote_gguf_init` to have succeeded.
- Arguments:
  - `path`: required NUL-terminated UTF-8 path to the GGUF file.
  - `pooling`: required NUL-terminated UTF-8 string, one of `"mean"`, `"cls"`, `"last"`, or `"rank"`. Any other value returns `ERR`.
  - `max_len`: supported range is `8..=1024`; out-of-range values return `ERR`.
  - `threads`: must be `>= 1` and fit in `i32`; otherwise returns `ERR`.
  - `seqs`: must be in `1..=64` (`MAX_SEQS`); otherwise returns `ERR`.
  - `gpu_index`: `< 0` forces CPU-only execution (even if GPU backends are registered); `>= 0` selects the matching device index from `footnote_gguf_devices`.
  - `model`: required non-null out-pointer for the opaque model handle.
  - `dimension`: required non-null out-pointer for the output width (`> 0`; always `1` when `pooling == "rank"`).
- On `ERR`, neither `*model` nor any leaked model allocation is left behind.
- On `OK`, `*model` is non-null and owned by the caller until released via `footnote_gguf_free`.

### `footnote_gguf_embed_f32`
- Rejects `model == NULL` with `ERR`.
- If `n == 0` (with a valid non-null `model`), returns `OK` immediately without reading `texts`, `lens`, `vectors`, or `cut`.
- Rejects a handle loaded with `pooling == "rank"` with `ERR`.
- Rejects null `texts`, `lens`, `vectors`, `cut`, null `texts[i]` when `lens[i] > 0`, misaligned pointers, non-UTF-8 input bytes, or `n * dimension` overflow / `isize::MAX` violations with `ERR`.
- On `OK`, writes `n` unit vectors to `vectors` and `n` truncation flags (`0` or `1`) to `cut`.

### `footnote_gguf_rank_f32`
- Rejects `model == NULL` with `ERR`.
- If `n == 0` (with a valid non-null `model`), returns `OK` immediately without reading `query`, `docs`, `doc_lens`, `scores`, or `cut`.
- Rejects a handle loaded with an embedding pooling type (`"mean"`, `"cls"`, `"last"`) with `ERR`.
- Rejects null `docs`, `doc_lens`, `scores`, `cut`, null `query` when `query_len > 0`, null `docs[i]` when `doc_lens[i] > 0`, misaligned pointers, or non-UTF-8 bytes with `ERR`.
- On `OK`, writes `n` raw finite logits to `scores` and `n` truncation flags (`0` or `1`) to `cut`.

### `footnote_gguf_free`
- Releases an opaque handle returned by `footnote_gguf_load`.
- Passing `NULL` is a documented safe no-op.
- Must be called at most once per handle; using or freeing a handle after `footnote_gguf_free` is undefined behavior.

## 5. Ownership, Error Signaling, and Panic Safety

- **Error signaling:** Every fallible function returns `OK` (`0`) or `ERR` (`1`). On `ERR`:
  - If `err != NULL`, the runtime writes a newly allocated, NUL-terminated UTF-8 diagnostic message to `*err`. The caller must release `*err` with `footnote_gguf_string_free`.
  - If `err == NULL`, the runtime still returns `ERR` cleanly without dereferencing `err`.
  - On `OK`, `*err` is left untouched (callers should initialize `err = NULL` before calling).
  - On `ERR`, any caller-provided output buffers (`vectors`, `scores`, `cut`) have unspecified contents and must be discarded.
- **No unwinding across FFI:** Every `extern "C"` entry point wraps its body in `catch_unwind` (or equivalent panic/exception boundary). A Rust panic is caught and converted to `ERR` with an error message in `*err`; in `footnote_gguf_string_free` and `footnote_gguf_free`, panics are caught and suppressed.
- **Allocator boundary:** Strings allocated by the plugin must always be freed by the same plugin's `footnote_gguf_string_free`, never by the caller's `free()` or Rust allocator.

## 6. Thread Safety

| Operation | Thread-Safety Guarantee |
|---|---|
| `footnote_gguf_abi_version`, `footnote_gguf_engine_version`, `footnote_gguf_string_free` | Fully thread-safe. |
| `footnote_gguf_init`, `footnote_gguf_init_ex` | Thread-safe and idempotent. Serializes one-time backend initialization and late Vulkan registration. |
| `footnote_gguf_register_rocm` | Thread-safe. Acquires the backend registry write lock. |
| `footnote_gguf_devices`, `footnote_gguf_inspect`, `footnote_gguf_load` | Thread-safe. Acquire the backend registry read lock so they may run concurrently with each other while never racing with late GPU registration. |
| `footnote_gguf_embed_f32`, `footnote_gguf_rank_f32`, `footnote_gguf_free` | **Handle is `Send`, NOT `Sync`.** A given model handle may be moved across threads, but must only be accessed by **one thread at a time** (exclusive `&mut` semantics). Distinct model handles may execute concurrently on different threads. |

## 7. Numerical Expectations (Cosine & Logits)

### Embeddings (`footnote_gguf_embed_f32`)
- **Normalization:** Every output vector `v` of length `dimension` is L2-normalized to unit length (`||v||_2 ≈ 1.0`, computed in `f64` with denominator floored at `1e-12` to prevent division by zero). Because vectors are unit-normalized, the dot product `dot(u, v)` equals cosine similarity.
- **Finiteness:** Every element of `vectors` must be finite (`!is_nan() && !is_infinite()`). Any non-finite value must fail the call with `ERR`.
- **Consistency:** Identical inputs produce identical (or near-identical, cosine `>= 0.999`) vectors.
- **Truncation:** When raw token count exceeds `max_len - 4`, the text is truncated, re-framed with the model's special tokens, and `cut[i]` is set to `1`.

### Cross-Encoder Ranking (`footnote_gguf_rank_f32`)
- **Raw logits:** `scores[i]` is the raw, unnormalized scalar logit emitted by the cross-encoder for `(query, docs[i])`. The plugin **must not** apply L2 normalization or sigmoid activation.
- **Finiteness:** Every `scores[i]` must be finite (`is_finite()`). Any non-finite value must fail the call with `ERR`.
- **Dimension:** A handle loaded with `pooling = "rank"` always reports `dimension == 1`.
- **Pair framing & truncation:** Pairs are framed as `[bos..., query..., pair_sep..., doc..., eos...]` within `max_len`, capping query tokens to at most half the available budget so long queries do not starve the document. If either query or document is truncated, `cut[i]` is set to `1`.

## 8. Conformance Test Harness

`crates/gguf-runtime/examples/abi_conformance.rs` is a standalone conformance harness that dynamically loads any `libfootnote_gguf.{so,dll,dylib}` shared library and verifies the contract above, reporting `[PASS]`, `[FAIL]`, or `[SKIP]` per check.

When the library exports `footnote_gguf_init_ex`, the harness also checks that a wrong handshake version and a short nonce are refused and that a valid handshake initializes.

### Running against the built reference runtime

```bash
# 1. Build the shared library (cdylib)
cargo build --manifest-path crates/gguf-runtime/Cargo.toml --locked

# 2. Run contract checks (no GGUF model or GPU required)
cargo run --manifest-path crates/gguf-runtime/Cargo.toml --locked --example abi_conformance -- \
  crates/gguf-runtime/target/debug/libfootnote_gguf.so
```

### Running with real GGUF models (optional)

Pass model paths via CLI flags or environment variables to enable the model-backed `inspect`, `load`, `embed_f32`, and `rank_f32` checks:

```bash
FOOTNOTE_GGUF_LIB=/path/to/libfootnote_gguf.so \
FOOTNOTE_GGUF_BACKEND_DIR=/path/to/backend/dir \
FOOTNOTE_GGUF_EMBED_MODEL=/path/to/embedding-model.gguf \
FOOTNOTE_GGUF_RANK_MODEL=/path/to/reranker-model.gguf \
cargo run --manifest-path crates/gguf-runtime/Cargo.toml --locked --example abi_conformance
```

Supported CLI flags and environment variables:

| CLI Flag | Environment Variable | Purpose |
|---|---|---|
| `<lib_path>` (positional) | `FOOTNOTE_GGUF_LIB` | Path to `libfootnote_gguf.{so,dll,dylib}` (required) |
| `--backend-dir <dir>` | `FOOTNOTE_GGUF_BACKEND_DIR` | Directory passed to `footnote_gguf_init` (defaults to `<lib_path>`'s parent directory) |
| `--vulkan <path>` | `FOOTNOTE_GGUF_VULKAN` | Optional Vulkan backend module path for `footnote_gguf_init` |
| `--embed-model <path>` | `FOOTNOTE_GGUF_EMBED_MODEL` | Optional embedding GGUF model to test `inspect`, `load`, and `embed_f32` |
| `--embed-pooling <name>` | `FOOTNOTE_GGUF_EMBED_POOLING` | Optional pooling override (`mean`, `cls`, `last`); auto-detected via `inspect` if omitted |
| `--rank-model <path>` | `FOOTNOTE_GGUF_RANK_MODEL` | Optional cross-encoder GGUF model to test `load("rank")` and `rank_f32` |
| `--gpu-index <i64>` | `FOOTNOTE_GGUF_GPU_INDEX` | Device index for model loading (default `-1` for CPU) |
