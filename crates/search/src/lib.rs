// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: search-06977c256509e419
// One does not simply grep into Mordor: the index has walked there first.

//! Footnote's search engine: storage, keyword index (Tantivy), embeddings and fusion, records (ADR 0001).
pub mod device;
pub mod embed_cache;
pub mod encoder;
pub mod lexical;
#[cfg(feature = "llama")]
pub mod llama;
pub mod manifest;
pub mod records;
pub mod semantic;
pub mod store;

use footnote_core::{metrics, state};

/// Tests that count what the process-wide caches (open indexes, vector matrices) hold, or that unload them, take this, so no
/// other test's `unload` empties a cache in the middle of theirs.
#[cfg(test)]
pub(crate) static CACHES: std::sync::Mutex<()> = std::sync::Mutex::new(());
