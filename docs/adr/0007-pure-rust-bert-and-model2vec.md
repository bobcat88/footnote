# ADR 0007: Pure-Rust BERT GEMM (zero-ORT) and static lookup embeddings (Model2Vec)

Proposed 26 November 2026. Issue `#52` (migrated from `#358`; parent `#94`), companion to `bench/DECISION.md` (`#52` rules) and `BENCHMARKS.md` (`INF-33`).

## Context

`crates/search/Cargo.toml` statically links ONNX Runtime 1.31 (`ort = "=2.0.0-rc.15"`) with `tokenizers = "=0.23.2"` to run Footnote's shipped default bi-encoder pair (`bekko-a8m` fp32 + `gte-small` int8, ~`26.6 chunks/s` combined 12-thread bulk throughput on `SciFact`, `4.89 ms` combined 2-thread query p50). Issue `#52` evaluates two alternatives to reduce binary size, runtime dependencies, or initial indexing time:

1. **Pure-Rust BERT GEMM encoders (`zero-ORT`):** Can pure-Rust tensor runtimes (`candle` or `tract`) reproduce Footnote's ONNX Runtime embeddings cleanly without ONNX Runtime's binary weight (`~27.4 MiB` isolated search crate)?
2. **Static lookup embeddings (`Model2Vec`):** Can MIT-licensed pre-computed token lookup tables (`minishlab/potion-*`) deliver ultra-fast sub-second initial vector indexing or replace neural embeddings on `SciFact`, `NFCorpus`, `Syntec`, and `Alloprof`?

### Pre-registered adoption gates (`bench/DECISION.md`)

1. **Pure-Rust BERT GEMM:** cosine similarity `>= 0.9999` vs shipped ONNX Runtime on both `gte-small` (int8) and `bekko-a8m` (`0` texts `< 0.9999`), bulk throughput `>= 0.75x` ONNX Runtime at 12 threads, 2-thread query p50 `<= 1.25x` ONNX Runtime, no binary-size regression, permissive license.
2. **Model2Vec static lookup:** MIT/Apache-2.0 license, disk `<= 150 MB`, peak working-set RAM `<= 300 MiB`, deterministic 2-pass rankings, indexing throughput `>= 10x` shipped ONNX pair, AND hybrid (`Model2Vec + Tantivy BM25`) beating Tantivy BM25 (`footnote_subword_v2`) by `>= +0.020` `nDCG@10` (10,000-resample 95% paired bootstrap CI > `0`) on both English (`SciFact`, `NFCorpus`) and French (`Syntec`, `Alloprof`) without regressing any corpus below BM25.

> **Repository layout note:** References in `#52` to `bench/INDEX.md` and `scripts/check_bench_index.py` correspond to this repository's consolidated public structure: verified headline metrics in [`BENCHMARKS.md`](../../BENCHMARKS.md), pre-registered rules in [`bench/DECISION.md`](../../bench/DECISION.md), and hygiene verification via `scripts/check_repo_hygiene.py --strict`.

---

## Part 1: Pure-Rust BERT GEMM (`candle` and `tract` vs ONNX Runtime `1.31`)

Measured 21 November 2026 on Windows 11 (Intel Core Ultra 7 270K Plus, 24 logical CPUs, release profile, machine idle ~6% CPU) using an isolated out-of-workspace benchmark crate (`candle-encoder-bench`): `candle 0.11.1` (`candle-transformers` BERT for `gte-small` f32 safetensors, ModernBERT for `bekko-a8m` bf16 widened to f32) and `tract 0.23.10` (`tract-onnx` + `tract-linalg` with `multithread-mm` directly on Footnote's `model.onnx` files) against `footnote_search::encoder::Encoder` (ONNX Runtime `1.31`).

- **Fixture:** `350` passages (`300` single paragraphs + `50` long runs hitting the `512`-token window) and `100` heading queries, matching Footnote's exact tokenizer, `max_length = 512`, batch-of-8 padding, attention-mask mean pooling, and `f64` L2 normalization (`12` bulk threads, `2` query threads).

### Vector parity vs ONNX Runtime (`350` passages; `top-10` neighbor overlap on first `50`)

| ONNX reference model | Pure-Rust engine | Cosine min | Cosine mean | Texts `< 0.9999` | Top-10 overlap | Gate (`>= 0.9999`) |
|---|---|---:|---:|---:|---:|---|
| `gte-small` (f32) | `candle 0.11.1` (f32 weights) | `1.0000000` | `1.0000000` | `0 / 350` | `100%` | PASS (f32 only) |
| `gte-small` (f32) | `tract 0.23.10` (f32 ONNX) | `1.0000000` | `1.0000000` | `0 / 350` | `100%` | PASS (f32 only) |
| `gte-small` (int8, shipped) | `candle 0.11.1` (f32 weights) | `0.98764` | `0.99786` | **`350 / 350`** | `88%` | **FAIL** |
| `gte-small` (int8, shipped) | `tract 0.23.10` (int8 ONNX) | `0.99405` | `0.99867` | **`350 / 350`** | `90%` | **FAIL** |
| `bekko-a8m` (fp32, shipped) | `candle 0.11.1` (bf16->f32) | `0.99972` | `0.99990` | **`122 / 350`** | `98%` | **FAIL** |
| `bekko-a8m` (fp32, shipped) | `tract 0.23.10` (fp32 ONNX) | `1.0000000` | `1.0000000` | `0 / 350` | `100%` | PASS |

### Throughput, query latency, RAM, and binary size

| Model | ORT `1.31` passages/s (`12t`) | `candle` passages/s (`12t`) | `tract` passages/s (`12t`) | ORT query p50 (`2t`) | `candle` query p50 (`2t`) | `tract` query p50 (`2t`) |
|---|---:|---:|---:|---:|---:|---:|
| `gte-small` int8 (shipped) | **67.8** | `9.2` (`7.4×` slower, f32) | `1.0` (`67×` slower) | **1.78 ms** | `8.77 ms` (`4.9×`) | not run (`67×` slower bulk) |
| `gte-small` f32 | **44.6** | `9.2` (`4.9×` slower) | `11.6` (`3.9×` slower) | **3.98 ms** | not run | `7.41 ms` (`1.9×`; `4.2×` vs int8) |
| `bekko-a8m` fp32 (shipped) | **121.6** | `31.1` (`3.9×` slower) | `38.2` (`3.2×` slower) | **1.42 ms** | `2.52 ms` (`1.8×`) | `2.34 ms` (`1.7×`) |

- **AVX2 build check (`candle` with `-C target-cpu=x86-64-v3`):** `9.3` passages/s on `gte-small` f32 and `31.0` on `bekko-a8m` (no gain over baseline).
- **Thread scaling (`tract` on `bekko-a8m`):** `12.7/s` (`1t`) -> `28.6/s` (`4t`) -> `37.7/s` (`12t`) -> `39.5/s` (`24t`); flattens past 12 threads due to single-threaded non-GEMM ops.
- **Peak memory (query runs):** `bekko-a8m` `596 MiB` ORT / `823 MiB` candle / `515 MiB` tract; `gte-small` int8 `158 MiB` ORT / `207 MiB` candle (`gte-small` f32 `471 MiB` ORT / `269 MiB` tract).
- **Stripped release harness binary size:** `candle` `6.0 MiB`, `footnote-search` with ORT `27.4 MiB`, `tract` **`30.6 MiB`** (larger than ORT).

### Part 1 Reading

`tract` matches ONNX Runtime bit-for-bit (`1.0000000`) on f32 models, confirming the ONNX exports are clean, while `candle` loses small precision (`0.99972` min on `bekko-a8m` ModernBERT/bf16). However, neither crate supports fast quantized int8 BERT inference (`tract` is `67×` slower on shipped `gte-small` int8; `candle` lacks int8 BERT kernels), and even on f32 weights both are **`3.2×–7.4×` slower at bulk indexing** and **`1.7×–4.9×` slower per query** due to missing fused transformer attention/LayerNorm and tuned int8 SIMD GEMM kernels. With the earlier glibc 2.38 / CRT build issues already resolved, trading `3–7×` slower indexing for a `67×` int8 regression (or doubling `gte-small` model downloads to f32) is rejected. Custom hand-written SIMD int8 transformer kernels were also declined given high maintenance cost across CPU architectures (`x86_64` AVX2/AVX-512/VNNI, ARM64 NEON/dotprod) and zero product bottleneck under the global embedding cache (`INF-32`).

---

## Part 2: Static Lookup Embeddings (`Model2Vec`)

Measured 26 November 2026 in release mode (`--release`, `opt-level = "z"`, Windows 11, Intel Core Ultra 7 270K Plus, 24 logical CPUs) using [`crates/search/tests/model2vec_bench.rs`](../../crates/search/tests/model2vec_bench.rs). Zero dependencies were added to `Cargo.toml` or `Cargo.lock` (uses existing `tokenizers = "=0.23.2"`, bounds-checked `f32` `safetensors` parser, `unk_token_id`/`unk_id` filtering, `max_length = 512`, `add_special_tokens = false`, `f64` mean pooling + L2 normalization).

### Candidates evaluated (Hugging Face Hub, MIT licence)

| Candidate | Pinned Commit | Dim | Vocab | Disk (`safetensors` + `tokenizer`) | Steady / Peak WS RAM (`MiB`) | Load time (`ms`) | `12t` Bulk (`chunks/s`) | `1t` Query encode (`p50 / p95`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **`potion-base-2M`** | `389b9f64be5a` | 64 | 29,528 | **7.86 MiB** (`7.21 + 0.65`) | `22.5 / 34.7` | 27.9 | **21,355** (`803×` ORT pair) | **32.0 / 56.6 µs** |
| **`potion-base-8M`** | `bf8b056651a2` | 256 | 29,528 | **29.49 MiB** (`28.84 + 0.65`) | `44.2 / 78.0` | 39.1 | **18,854** (`709×` ORT pair) | **38.0 / 69.8 µs** |
| **`potion-base-32M`** | `1e5a03f8eeb2` | 512 | 63,091 | **124.65 MiB** (`123.22 + 1.42`) | `144.6 / 278.7` | 125.1 | **17,793** (`669×` ORT pair) | **41.3 / 80.1 µs** |
| **`potion-multilingual-128M`** | `73908c3438cf` | 256 | 500,353 | **506.38 MiB** (`488.63 + 17.75`) | **`994.7 / 1,590.4`** | 1,273.3 | **11,794** (`443×` ORT pair) | **61.2 / 109.8 µs** |
| **ORT shipped pair** (`bekko-a8m` + `gte-small`) | pinned in `src/models.rs` | 384+384 | — | `190.0 MiB` (`164.5 + 34.7 MB`) | `~137 MB` daemon (`26 MB` unloaded) | ~2,300 | **26.6** (`bekko 81.2`, `gte 39.6`) | **4.89 ms** (`1.98 + 2.92 ms`) |

*Throughput fixture:* All `6,495` Footnote-chunker chunks from `SciFact` (`5,183` docs) and `200` `SciFact` queries (after warmup). ORT baseline measured on the first `400` passages (`60` queries) with `footnote_search::encoder::Encoder` at `bulk_threads() = 12` / `2` query threads and scaled proportionally to `6,495` passages (`243.9 s` combined vs `0.304–0.551 s` for `Model2Vec`). `potion-multilingual-128M` peak working set reaches `1,590.4 MiB` during file-buffer + `f32`-table load and `994.7 MiB` steady state after dropping the file buffer (far over the `300 MiB` gate).

### Retrieval quality vs Tantivy BM25 (`footnote_subword_v2`) & shipped ORT pair (`L1` / `LIB-45`)

All runs use Footnote's production SQLite chunker + Tantivy `footnote_subword_v2` OR shortlist (`1,000`) and exact `POOL = 100`, `ALPHA = 0.55` z-score fusion (`bench/DECISION.md` shipped hybrid pipeline). Two-pass ranking SHA-256 determinism checks passed (`det = OK`, `0` discrepancies) for every configuration.

| Corpus (`test_queries`) | Tantivy BM25 | Shipped ONNX pair (`L1` / `LIB-45`) | `potion-base-2M` Dense / Hybrid (`Δ vs BM25`) | `potion-base-8M` Dense / Hybrid (`Δ vs BM25`) | `potion-base-32M` Dense / Hybrid (`Δ vs BM25`) | `potion-multilingual-128M` Dense / Hybrid (`Δ vs BM25`) |
|---|---:|---:|---|---|---|---|
| **SciFact** EN (`300 q`) | **0.6843** (`R@10 0.8208`) | **0.7467** | `0.3936` / `0.6462` (`−0.0381*` `[−0.0612, −0.0154]`) | `0.5272` / `0.6744` (`−0.0099` `[−0.0319, +0.0119]`) | `0.5953` / `0.6950` (`+0.0107` `[−0.0095, +0.0312]`) | `0.4692` / `0.6820` (`−0.0023` `[−0.0282, +0.0244]`) |
| **NFCorpus** EN (`323 q`) | **0.3232** (`R@10 0.1549`) | **0.3680** | `0.1989` / `0.2892` (`−0.0341*` `[−0.0489, −0.0195]`) | `0.2548` / `0.3137` (`−0.0095` `[−0.0223, +0.0032]`) | `0.2783` / `0.3232` (`−0.0000` `[−0.0122, +0.0123]`) | `0.1782` / `0.2795` (`−0.0438*` `[−0.0573, −0.0305]`) |
| **Syntec** FR (`100 q`) | **0.7074** (`R@10 0.8900`) | **0.7952** | `0.4216` / `0.7147` (`+0.0074` `[−0.0247, +0.0401]`) | `0.4735` / `0.7271` (`+0.0198` `[−0.0083, +0.0496]`) | `0.4675` / `0.7213` (`+0.0139` `[−0.0136, +0.0437]`) | `0.6379` / `0.7585` (**`+0.0511*`** `[+0.0160, +0.0868]`) |
| **Alloprof** FR (`2,316 q` full) | **0.3441** (`R@10 0.5043`) | **0.4824** | `0.0771` / `0.2800` (`−0.0642*` `[−0.0728, −0.0554]`) | `0.1085` / `0.2809` (`−0.0632*` `[−0.0719, −0.0543]`) | `0.1194` / `0.2855` (`−0.0586*` `[−0.0677, −0.0495]`) | `0.2293` / `0.3532` (`+0.0091` `[−0.0012, +0.0192]`) |
| **Alloprof** FR (`1,624 q` heldout) | **0.3456** | **0.4785** | `0.0813` / `0.2817` (`−0.0639*` `[−0.0743, −0.0534]`) | `0.1110` / `0.2836` (`−0.0619*` `[−0.0727, −0.0511]`) | `0.1216` / `0.2876` (`−0.0580*` `[−0.0688, −0.0471]`) | `0.2302` / `0.3534` (`+0.0078` `[−0.0041, +0.0200]`) |

*\*95% paired bootstrap confidence interval (10,000 resamples vs Tantivy BM25 `footnote_subword_v2`) excludes zero.*

### Part 2 Reading

1. **Speed & latency are extraordinary (`443×–803×` faster indexing, `80×–153×` faster query encode):** Pure-Rust lookup + mean pooling saturates memory bandwidth rather than transformer GEMMs, indexing `6,495` real scientific chunks in `0.304–0.551 s` (`11,794–21,355 chunks/s` @12t) vs `243.9 s` (`26.6 chunks/s`) for the shipped ONNX pair, and encoding queries in `32–61 µs` vs `4.89 ms`.
2. **Dense-only accuracy collapses across every corpus (`−0.045` to `−0.291` below BM25):** Bag-of-subword averaging discards word order, compositional structure, negation, and cross-term constraints. Even the largest English table (`potion-base-32M`) trails plain keyword BM25 by `−0.0890` on `SciFact` (`0.5953` vs `0.6843`), `−0.0449` on `NFCorpus`, and `−0.2248` on `Alloprof`.
3. **Hybrid fusion fails to clear the quality gate on both EN and FR (`0 / 4` candidates qualify):**
   - `potion-base-2M` and `potion-base-8M` fail to improve EN hybrid over BM25 (`−0.0381*` and `−0.0099` on `SciFact`, `−0.0341*` and `−0.0095` on `NFCorpus`) and hurt French `Alloprof` badly (`−0.0642*`, `−0.0632*`).
   - `potion-base-32M` (best English static model, `124.7 MiB`) achieves zero statistically significant improvement over BM25 on `SciFact` (`+0.0107`, CI crosses `0`) and `NFCorpus` (`0.0000`), trails the shipped ONNX pair by `−0.052` on `SciFact` (`0.695` vs `0.747`) and `−0.045` on `NFCorpus` (`0.323` vs `0.368`), and **actively degrades** French `Alloprof` (`−0.0586*`) because English WordPiece tokenization fragments French words onto noisy vector table entries.
   - `potion-multilingual-128M` lifts `Syntec` (`0.7585`, `+0.0511*`), ties BM25 on `Alloprof` (`+0.0091`, CI crosses `0`; `−0.129` behind shipped ONNX pair) and `SciFact` (`−0.0023`), **significantly regresses `NFCorpus` (`−0.0438*`)**, and breaks both footprint gates (`506.4 MiB > 150 MB` disk, `994.7 / 1,590.4 MiB > 300 MiB` RAM) due to its `500,353`-entry XLM-R-style vocabulary table.
4. **Why a static warm-up pass is unnecessary in Footnote:** Footnote's progressive indexing architecture (`BENCHMARKS.md` `L8`, `crates/library` + Tantivy `footnote_subword_v2`) **already** makes newly crawled docs and indexed folders searchable in seconds using Tantivy BM25 (`0 MB` extra model download, `0.684` `SciFact`, `0.707` `Syntec`, `0.344` `Alloprof`) while full ONNX neural embeddings (`0.747` / `0.795` / `0.482`) finish in the background with content-addressed caching (`INF-32`). Adding a Model2Vec intermediate phase would spend disk, RAM, and SQLite write I/O for a signal that rarely beats (and often regresses) Tantivy BM25 alone.

---

## Gate Scorecard

| Gate (`bench/DECISION.md`) | `candle 0.11.1` BERT GEMM | `tract 0.23.10` ONNX GEMM | `potion-base-2M/8M/32M` (EN Model2Vec) | `potion-multilingual-128M` (Multi Model2Vec) |
|---|---|---|---|---|
| **Parity / Quality** | **FAIL** (`0.9876` on shipped int8 `gte-small`; `0.9997` on `bekko-a8m`) | **FAIL** on int8 (`0.9941`; `1.000` on f32 only) | **FAIL** (`0/3` clear `>= +0.020` on EN/FR; regress FR `−0.059..−0.064*`) | **FAIL** (wins `Syntec +0.051*`, regresses `NFCorpus −0.044*`, ties `SciFact`/`Alloprof`) |
| **Speed / Latency** | **FAIL** (`3.9–7.4×` slower bulk, `1.8–4.9×` slower query) | **FAIL** (`3.2–67×` slower bulk, `1.7–4.2×` slower query) | **PASS** (`669–803×` ORT bulk; `32–41 µs` query) | **PASS** (`443×` ORT bulk; `61 µs` query) |
| **Disk, RAM & Binary Size** | **PASS** (`6.0 MiB` harness) / `823 MiB` `bekko` query | **FAIL Size** (`30.6 MiB` > `27.4 MiB` ORT) | **PASS** (`7.9–124.7 MiB`, `35–279 MiB` peak) | **FAIL** (`506.4 MiB` disk, `995–1,590 MiB` WS) |
| **License & Determinism** | **PASS** (MIT/Apache-2.0) | **PASS** (MIT/Apache-2.0) | **PASS** (MIT, 2-pass exact) | **PASS** (MIT, 2-pass exact) |
| **Verdict** | **Do not adopt** | **Do not adopt** | **Do not adopt** | **Do not adopt** |

## Decision

**DEFER — Keep ONNX Runtime `1.31` and Footnote's shipped default neural pair (`bekko-a8m` + `gte-small`) paired with Tantivy BM25 (`footnote_subword_v2`).**

Neither pure-Rust BERT GEMM replacement (`candle`, `tract`) nor static Model2Vec lookup embeddings (`potion-base-2M/8M/32M`, `potion-multilingual-128M`) meets Footnote's quality, speed, and footprint rules. Re-open only if:
- Pure-Rust quantized int8 transformer kernels achieve `>= 0.9999` cosine parity with ONNX Runtime at `>= 0.75×` bulk throughput without expanding release binary size, OR
- A compact multilingual static/sparse encoder (`<= 100 MB` disk, `<= 200 MiB` RAM) proves `>= +0.020` hybrid `nDCG@10` gains over Tantivy BM25 across both English and French benchmarks without per-corpus regressions.

---
<img src="https://github.com/bobcat88/footnote/blob/main/.github/assets/agents/gemini.svg?raw=true" width="16" height="16" align="absmiddle" alt="Gemini" /> **Antigravity · Gemini 4 Neon**
