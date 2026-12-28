// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: search-06977c256509e419
// One does not simply grep into Mordor: the index has walked there first.

//! Footnote's search engine: storage, keyword index (Tantivy), embeddings and fusion, records (ADR 0001).
pub mod device;
pub mod embed_cache;
pub mod encoder;
pub mod lexical;
pub use lexical::IdSet;
#[cfg(feature = "llama")]
pub mod llama;

/// Whether GGUF models can run now: a build with the GGUF loader (`--features llama`) and the optional GGUF runtime installed and
/// verified (#458). Loads nothing.
pub fn gguf_runtime_ready() -> bool {
    state::state_dir().is_ok_and(|s| gguf_runtime_ready_in(&s))
}

/// `gguf_runtime_ready` for the state folder `state`.
pub fn gguf_runtime_ready_in(state: &std::path::Path) -> bool {
    #[cfg(feature = "llama")]
    {
        llama::verify_runtime(state).is_ok()
    }
    #[cfg(not(feature = "llama"))]
    {
        let _ = state;
        false
    }
}

/// Whether ONNX models can run now: statically linked builds are always ready; `ort-dynamic` builds need the optional
/// ONNX Runtime plugin installed and verified (or a valid `ORT_DYLIB_PATH` in debug/test builds) (#649, #1219). Loads nothing.
pub fn onnx_runtime_ready_in(state: &std::path::Path) -> bool {
    #[cfg(feature = "ort-dynamic")]
    {
        encoder::resolve_ort_dylib_at(
            state,
            footnote_core::config::policy_path(),
            std::env::var_os("ORT_DYLIB_PATH").as_deref(),
        )
        .is_ok()
    }
    #[cfg(not(feature = "ort-dynamic"))]
    {
        let _ = state;
        true
    }
}
pub mod manifest;
pub mod records;
pub mod rerank;
pub mod semantic;
pub mod store;

/// Maximum internal candidate over-fetch limit for callers that post-filter ranked hits (e.g. per-session diversity).
pub const MAX_INTERNAL_LIMIT: usize = 60;

use footnote_core::{metrics, state};

/// Tests that count what the process-wide caches (open indexes, vector matrices) hold, or that unload them, take this, so no
/// other test's `unload` empties a cache in the middle of theirs.
#[cfg(test)]
pub(crate) static CACHES: std::sync::Mutex<()> = std::sync::Mutex::new(());
