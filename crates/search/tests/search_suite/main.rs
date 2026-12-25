//! Footnote Search integration tests, linked once.

mod shared;

#[path = "../bilingual_stemming_bench.rs"]
mod bilingual_stemming_bench;
#[path = "../encrypted_store.rs"]
mod encrypted_store;
#[path = "../gguf_runtime.rs"]
mod gguf_runtime;
#[path = "../gpu_embedding.rs"]
mod gpu_embedding;
#[path = "../model2vec_bench.rs"]
mod model2vec_bench;
#[path = "../reranker_bench.rs"]
mod reranker_bench;
