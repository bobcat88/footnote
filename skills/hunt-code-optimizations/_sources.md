---
skill_hash: 7d8996bc549f12ba
reviewed: 2026-12-10
---

# Sources

## Footnote Primary Architecture & Rules
- `docs/ARCHITECTURE.md` — crate layering, schema migrations (`PRAGMA user_version` v5), SQLite & Tantivy invariants.
- `docs/RUST-RULES.md` — ownership, panic hygiene, `OnceLock`, `NonZeroU*`, benchmark-first rules.
- `docs/adr/0004-pdf-extraction.md` through `docs/adr/0012-dependency-ipc-storage-audit.md` — prior evaluations, dependency audit, and Windows hook/daemon measurements.
- `BENCHMARKS.md` and `bench/DECISION.md` — held-out retrieval/code gates (`M1`, `L1`, `MEM-31`, `C1`, `LIB-44..46`, `INF-21..33`).

## External Systems & arXiv Sources (Research Batches 1–3)
- Gao & Long (SIGMOD 2024): *RaBitQ: Quantizing High-Dimensional Vectors with a Theoretical Error Bound for Approximate Nearest Neighbor Search* — `arXiv:2405.12497`.
- Gao et al. (SIGMOD 2025): *Practical and Asymptotically Optimal Quantization of High-Dimensional Vectors in Euclidean Space for Approximate Nearest Neighbor Search* (Extended RaBitQ) — `arXiv:2409.09913`.
- Gao et al.: *ADSampling* (randomized dimension-by-dimension early termination for inner product / DCO pruning) — `arXiv:2303.00851` / `SIGMOD 2023`.
- Yang et al. (IEEE TKDE 2024): *Efficient Algorithms for Personalized PageRank Computation: A Survey* — `arXiv:2403.05198`.
- Cui, Wei & Yang (2026): *Accelerating the Local Push Primitive for Personalized PageRank* — `arXiv:2609.12076`.
- ONNX Runtime CPU Transformer Deployment & Sequence Bucketing guidelines (`onnxruntime.ai` docs & BERT CPU throughput literature).
- Block-Max WAND (Ding & Suel, SIGIR 2011; Tantivy `TopDocs` collector, `LogMergePolicy`, fast fields, `IndexWriter` RAM budget docs).
- Rust fast hashing (`foldhash` Zlib, `rustc-hash` v2 MIT/Apache-2.0, `ahash` MIT/Apache-2.0); `lol_html` vs `html5ever` streaming HTML parsing; Cargo `[profile.release.package.*]` `opt-level = "z"` vectorization tradeoffs (`rustc` / `rust-embedded`).
- SQLite `PRAGMA mmap_size`, `temp_store = MEMORY`, `WITHOUT ROWID`, covering indexes, and `rusqlite` `rarray` (`carray`) vs `json_each` (`sqlite.org`, `rusqlite` docs).
- SimSIMD / Faiss / USearch AVX-VNNI `VPDPBUSD` signed `i8` dot product (`^ 0x80` unsigned bias trick + `sum(doc)` correction) and 4x accumulator unrolling + `_mm_prefetch`.
- OpenSSL `EVP_CipherInit_ex` / SQLCipher cipher context reuse pattern (caching expanded AES-256 key schedule & HMAC key across per-page IV swaps in `provider_ctx`).
- BoringSSL (`ring`) hardware SHA-NI / AVX2 assembly vs pure-Rust `sha2` (without `asm` feature) under `opt-level = "z"`.
- Incremental Tree-Sitter file-hash skipping paired with flat CSR (`Vec<u32>`) + `Vec<u64>` bitset BFS reachability.
