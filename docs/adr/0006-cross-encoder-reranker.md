# ADR 0006: Lightweight INT8 ONNX cross-encoder reranker on top-15 hybrid hits

Proposed 25 November 2026. Issue #80 (refs `#277` docs search quality, `#101` memory recall abstention v2).

## Context

Footnote's shipped default retrieval stack fuses Tantivy BM25 (`en_stem`, OR semantics) with an in-process ONNX bi-encoder ensemble (`bekko-a8m` multilingual + `gte-small` English) using convex z-score combination (`0.55 * z_dense + 0.45 * z_lex` over top `POOL = 100`). Prior bi-encoder fusion tweaks (BM25F field weighting, `SumTop3`, 510-token overlap windows) failed to beat this shipped hybrid baseline, leaving two open questions tracked under `#80`:

1. **Documentation ranking quality (`#277`):** Whether a tiny INT8 ONNX cross-encoder reranking only the top-15 hybrid candidates within a strict `<= 25 ms` CPU budget can lift `nDCG@5`, `nDCG@10`, and `MRR@10` across English technical docs (`pydantic`, `pytest`), public English BEIR corpora (`SciFact`, `NFCorpus`), and public French MTEB corpora (`Syntec`, `Alloprof`).
2. **Calibrated memory abstention (`#101`):** Because `semantic::fuse` outputs query-relative z-scores, the top hit of an unanswerable query still receives a high positive z-score (`BENCHMARKS.md` `MEM-31`: `abstain_raw = 0.0000`, `top1_score` AUROC `0.8858`). Whether absolute cross-encoder logits provide a calibrated, cross-corpus transferable abstention signal that materially improves on Footnote's already-shipped zero-cost `dense_cosine` floor (`0.9136` AUROC on `fr_en_memory_eval_v1`).

### Current implementation surface

| Component | Location | Responsibility |
|---|---|---|
| Hybrid search & z-score fusion | `crates/search/src/semantic/search.rs:72-317`, `crates/search/src/semantic/fuse.rs:420-523` | Single retrieval funnel: Tantivy BM25 shortlist (`SHORTLIST = 1000`), exact AVX2/NEON `dot_i8` dense scan up to `SCAN_LIMIT = 50_000`, z-score fusion (`POOL = 100`, `ALPHA = 0.55`), attaches both `fusion_score` and mean raw `dense_cosine` |
| In-process ONNX runtime & tokenizer | `crates/search/src/encoder.rs:187-208,214-428` | Statically linked ONNX Runtime 1.31 (`ort = "=2.0.0-rc.15"`) + `tokenizers = "=0.23.2"` (`fancy-regex`), SHA-256 verified loading from memory, lazy 2-thread `query` vs `bulk_threads()` sessions |
| Memory activation & 1-hop PPR | `crates/memory/src/lib.rs:3726,3750-3860` | Calls `semantic::search(..., limit = 20)`, applies soft tag boost, temporal decay, locked/fix priors (`MEM-24`), and 1-hop associative PPR (`MEM-25`), propagating `score` and `dense_cosine` |
| Hook relevance floors | `src/hook.rs:1710-1724,2874,3479,3851` | Optional dual gate `passes_floors(m, cos_floor, inject_floor)` filtering recalled memories on `dense_cosine` and hybrid `score` before prompt injection (`INF-22` hook p50 `16.41 ms`) |
| Skill meaning gate | `src/skills.rs:17,275-285,546` | Uses `MEANING_COSINE_GATE = 0.65` on `dense_cosine` (`LEAN-18`: `94.4%` right suggestions, `0.0%` plain-prompt false triggers) |
| Model catalog & daemon footprint | `src/models.rs:40-156`, `BENCHMARKS.md` `INF-21` | SHA-256-pinned HF downloads (`bekko-a8m` `164.5 MB` + `gte-small` `34.7 MB`, opt-in `jina-v5-nano` `232.9 MB` GGUF); warm resident daemon holds `137 MB` RAM (`26 MB` unloaded) |
| Callers of `semantic::search` | `src/mcp.rs:1524`, `src/find.rs:373`, `src/app.rs:1942` | Single-corpus `footnote_recall`, multi-corpus `footnote_recall(all: true)`, and CLI `footnote search` |

Because `crates/search` already links `ort = "=2.0.0-rc.15"` and `tokenizers = "=0.23.2"`, adding an in-process ONNX cross-encoder requires **zero new Cargo dependencies** and negligible binary-size delta (`~+20 KiB` of Rust code). The binding engineering constraints are therefore **per-query CPU latency**, **bilingual retrieval quality**, **abstention calibration & transfer**, **model disk download**, and **resident daemon RAM**.

### Pre-registered adoption gates (Issue #80 & `bench/DECISION.md`)

A lightweight INT8 ONNX cross-encoder reranker is adopted into Footnote's **default interactive retrieval path** (`footnote_recall` and/or `footnote_memory_recall`) **only if all five gates pass**:

1. **CPU latency budget:** `<= 25 ms` p50 (and `<= 35 ms` p95) on CPU for reranking the top-15 hybrid candidates using Footnote's in-process Rust `ort` 1.31 stack, zero GPU.
2. **Docs & public retrieval quality (`bench/DECISION.md`):** `>= +0.010` nDCG@10 (or nDCG@5) gain with a 95% paired bootstrap confidence interval excluding zero on documentation/public benchmarks, **without regressing** (`Δ nDCG@10 >= -0.010`) on either English (`SciFact`, `NFCorpus`, `pydantic`, `pytest`) or French (`Syntec`, `Alloprof`) corpora.
3. **Calibrated memory abstention:** Statistically clear AUROC and operating-point gain over Footnote's zero-cost shipped `dense_cosine` (`0.9136` AUROC on `fr_en_memory_eval_v1`, `1.0000` on `memory-hook-prompts`), **including blind cross-dataset threshold transfer** (one absolute logit threshold `τ` calibrated on one memory corpus achieving `FTR <= 10%` and high `gated_any@5` on the other) with zero regression on bilingual/cross-lingual memory ranking.
4. **Footprint, RAM & license:** Commercial-safe permissive license (`MIT` or `Apache-2.0` — no `CC-BY-NC-4.0`), `0` new Cargo dependencies, disk artifact `<= 150 MB`, and incremental resident peak working-set RAM `<= 300 MiB` (preserving Footnote's lightweight daemon envelope).
5. **Determinism:** Bit-identical logits and rankings across repeated runs.

## Candidates Evaluated

Ten INT8 ONNX cross-encoder models spanning ultra-tiny English (`5.2 MB`), canonical MiniLM/JinaBERT English (`16.5–40.3 MB`), DeBERTa-v3 (`95.9 MB`), French-only CamemBERT (`56.7 MB`), lightweight multilingual XLM-R MiniLM (`135.4 MB`), and a 306M multilingual quality ceiling (`357.9 MB`) were downloaded into an isolated temporary harness (`<temp>/rerank-eval-80`) and executed directly through Footnote's Rust `ort 2.0.0-rc.15` + `tokenizers 0.23.2` runtime:

| Candidate ID | Hugging Face Artifact (INT8 ONNX) | Arch (`L × H`) | Max Tok | ONNX + Tok (MB) | Peak WS / Commit (MiB) | Languages | Upstream License | ONNX SHA-256 (12) |
|---|---|---|---:|---:|---:|---|---|---|
| `tinybert-l2` | `cross-encoder/ms-marco-TinyBERT-L2-v2` (`onnx/model_quint8_avx2.onnx`) | BERT `2 × 128` | 512 | **5.23** (4.52 + 0.71) | **94.9 / 98.5** | EN | Apache-2.0 | `a1ebdfe09dc8` |
| `minilm-l2` | `cross-encoder/ms-marco-MiniLM-L2-v2` (`onnx/model_quint8_avx2.onnx`) | BERT `2 × 384` | 512 | **16.51** (15.79 + 0.71) | 251.3 / 308.8 | EN | Apache-2.0 | `2c7f4c682cf9` |
| `minilm-l4` | `cross-encoder/ms-marco-MiniLM-L4-v2` (`onnx/model_quint8_avx2.onnx`) | BERT `4 × 384` | 512 | **20.21** (19.50 + 0.71) | 257.2 / 314.3 | EN | Apache-2.0 | `74118ad9ab2b` |
| `minilm-l6` | `cross-encoder/ms-marco-MiniLM-L6-v2` (`onnx/model_quint8_avx2.onnx`) | BERT `6 × 384` | 512 | **23.91** (23.20 + 0.71) | 261.1 / 318.6 | EN | Apache-2.0 | `c80a8b34256e` |
| `jina-v1-tiny` | `jinaai/jina-reranker-v1-tiny-en` (`onnx/model_int8.onnx`) | JinaBERT ALiBi `4 × 384` | 8192 | **35.46** (33.42 + 2.03) | 194.3 / 201.6 | EN | Apache-2.0 | `5fa850852882` |
| `jina-v1-turbo` | `jinaai/jina-reranker-v1-turbo-en` (`onnx/model_int8.onnx`) | JinaBERT ALiBi `6 × 384` | 8192 | **40.33** (38.30 + 2.03) | 200.9 / 208.0 | EN | Apache-2.0 | `3defdef1ae34` |
| `mxbai-xsmall` | `mixedbread-ai/mxbai-rerank-xsmall-v1` (`onnx/model_quantized.onnx`) | DeBERTa-v3 `12 × 384` | 512 | **95.89** (87.25 + 8.65) | 427.9 / 486.5 | EN | Apache-2.0 | `15ef19a6de90` |
| `camembert-l4-fr` | `sneko/crossencoder-camembert-L4-mmarcoFR-onnx` (`onnx/model_quantized.onnx`) | CamemBERT `4 × 768` | 514 | **56.66** (54.24 + 2.42) | 284.7 / 369.8 | FR | MIT | `1a790b7bc434` |
| `mmarco-mminilm-l12` | `keisuke-miyako/mmarco-mMiniLMv2-L12-H384-v1-onnx-int8` (`model_quantized.onnx`; upstream `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1`) | XLM-R MiniLM `12 × 384` | 514 | **135.36** (118.28 + 17.08) | **618.0 / 659.1** | **Multilingual (14 langs, EN+FR)** | Apache-2.0 | `e170efd82667` |
| `gte-multi-base` | `onnx-community/gte-multilingual-reranker-base` (`onnx/model_int8.onnx`; upstream `Alibaba-NLP/gte-multilingual-reranker-base`) | GTE-Multi `12 × 768` | 8192 | **357.94** (340.86 + 17.08) | **1,331.1 / 1,670.9** | **Multilingual (70+ langs, EN+FR)** | Apache-2.0 | `ccf51dba7f8a` |

*Excluded prior to full scoring:* `jinaai/jina-reranker-v2-base-multilingual` (`279.6 MB` INT8, `CC-BY-NC-4.0` — fails commercial-safe license hard gate); `BAAI/bge-reranker-v2-m3` (`570.7 MB` INT8, `24 × 1024`, already recorded in `bench/DECISION.md:59` at `1.4–2.8 s/query` on CPU); `sno-lab/multilingual-reranker-small-int8` (`171.4 MB` ONNX + `34.4 MB` tokenizer, 22-layer ModernBERT, `> 200 MB` disk and deeper than 12-layer `mmarco-mminilm-l12`).

## Benchmark Methodology

- **Reference machine:** Intel Core Ultra 7 270K Plus (24 logical CPUs, AVX2 + AVX-VNNI), 47.6 GiB RAM, Windows 11, Rust `1.100.0`, release profile (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`).
- **Reproducible Rust ONNX harness:** [`crates/search/tests/reranker_bench.rs`](../../crates/search/tests/reranker_bench.rs) (gated behind `#[ignore]` and `FOOTNOTE_RUN_BENCHES=1`, zero changes to `Cargo.toml` or `Cargo.lock`). Every latency measurement and every logit across all 8 corpora was computed directly by Footnote's compiled Rust `ort 2.0.0-rc.15` + `tokenizers 0.23.2` binary:

```bash
# Latency & determinism check (any directory containing model.onnx + tokenizer.json + config.json):
FOOTNOTE_RUN_BENCHES=1 FOOTNOTE_RERANK_MODEL_DIR=/path/to/model \
  FOOTNOTE_RERANK_THREADS=8 FOOTNOTE_RERANK_MAX_LEN=384 FOOTNOTE_RERANK_BATCH=5 FOOTNOTE_RERANK_SORT=1 \
  cargo test --release --locked -p footnote-search --test search_crate_suite reranker_bench::bench_cross_encoder_top15_latency -- --ignored --nocapture

# Batch scoring over harvested top-15 JSONL candidates:
FOOTNOTE_RUN_BENCHES=1 FOOTNOTE_RERANK_MODEL_DIR=/path/to/model \
  FOOTNOTE_RERANK_INPUT=candidates.jsonl FOOTNOTE_RERANK_OUTPUT=scores.jsonl \
  cargo test --release --locked -p footnote-search --test search_crate_suite reranker_bench::bench_cross_encoder_eval_batch -- --ignored --nocapture
```

- **Exact shipped-baseline candidate harvest:** All 8 corpora were indexed and embedded into isolated temp databases (`FOOTNOTE_EMBED_CACHE=0`, isolated `FOOTNOTE_STATE_DIR`) using the shipped release binary with the default model pair (`bekko-a8m` + `gte-small`). Top-15 hybrid candidates were harvested over resident MCP (`footnote_recall` / `footnote_memory_recall`) and verified to reproduce `BENCHMARKS.md` baselines before any reranking ran:

| Corpus | Type / Language | Queries | Passage Chars p50 / p95 | Passage Words p50 / p95 | Harvested Baseline | `BENCHMARKS.md` Reference | Top-15 Recall Ceiling |
|---|---|---:|---:|---:|---:|---:|---:|
| `pydantic` (`2.14`) | Technical docs (EN) | 20 | 1,012 / 2,409 | 137 / 304 | `nDCG@10` **0.6962** (`@5` 0.6683) | `docs-confirm` pydantic slice | **0.9250** |
| `pytest` (`9.x`) | Technical docs (EN, Sphinx) | 20 | 1,912 / 3,061 | 236 / 358 | `nDCG@10` **0.7955** (`@5` 0.7870) | `docs-sphinx-sealed2` pytest slice | **0.9333** |
| `SciFact` (test) | Public BEIR (EN, `mteb/scifact`) | 300 | 1,418 / 2,113 | 201 / 312 | `nDCG@10` **0.7464** (`@5` 0.7221) | `L1`: `0.7467` (14 Nov) | **0.9019** |
| `NFCorpus` (test) | Public BEIR (EN, `mteb/nfcorpus`) | 323 | 1,438 / 2,097 | 209 / 315 | `nDCG@10` **0.3690** (`@5` 0.4082) | `L1`: `0.3680` (14 Nov) | **0.1960** |
| `Syntec` (test) | Public MTEB (FR) | 100 | 1,234 / 1,994 | 190 / 325 | `nDCG@10` **0.7952** (`@5` 0.7786) | `L1`: `0.7952` (exact) | **0.9700** |
| `Alloprof` (test) | Public MTEB (FR) | 2,316 | — | — | `nDCG@10` **0.4735** (`@5` 0.4447) | `L1`: `0.4735` (exact) | **0.6852** |
| `fr_en_memory_eval_v1` | Memory (FR & FR/EN, 120 pos + 30 neg) | 150 | 174 / 227 | 27 / 36 | `nDCG@10` **0.8433**, cos AUROC **0.9136** | `MEM-31`: `0.8433` / `0.9136` (exact) | — |
| `memory-hook-prompts` | Memory (EN, 20 pos + 46 neg) | 66 | 102 / 138 | 16 / 21 | `any@1` **0.9500**, `MRR@4` **0.9667** | `MEM-24/25`: `0.950` / `0.9667` (exact) | — |

- **Ranking & statistical protocol:** Every docs/public corpus is evaluated in both **pure rerank** (sort top-15 by cross-encoder logit) and **RRF blend (`blend50`)** (`1/(10 + hybrid_rank) + 1/(10 + ce_rank)`), plus a **top-5 / top-10 / top-15 pool-size ablation**. Deltas vs the shipped hybrid baseline report 10,000-resample paired bootstrap 95% confidence intervals (matching `bench/compare.py`). All latency numbers below were collected in a dedicated **zero-contention** pass (single process, post-warmup, verified deterministic).

## Measured Results

### 1. CPU Latency, Length-Sorted Micro-Batching & RAM Footprint

#### Effect of length-sorted micro-batching (`b = 15` unsorted vs `b = 5` sorted, `t = 4`, `max_len = 384`)

Sorting the 15 `(query, chunk)` pairs by token length before chunking into micro-batches of 5 eliminates cross-candidate padding waste (`5,760 → 3,505–4,560` padded tokens) and cuts CPU inference latency by **33%–73%** with **bit-identical logits**:

| Model | Unsorted `b=15` p50 (ms) | Length-Sorted `b=5` p50 (ms) | Speedup | Padded Tokens |
|---|---:|---:|---:|---:|
| `tinybert-l2` | 20.21 | **13.45** | **1.50×** (−33%) | 5,760 → 3,935 |
| `minilm-l2` | 78.49 | **44.87** | **1.75×** (−43%) | 5,760 → 3,935 |
| `minilm-l4` | 155.81 | **84.58** | **1.84×** (−46%) | 5,760 → 3,935 |
| `minilm-l6` | 225.05 | **122.06** | **1.84×** (−46%) | 5,760 → 3,935 |
| `jina-v1-tiny` | 189.09 | **103.66** | **1.82×** (−45%) | 5,370 → 3,570 |
| `jina-v1-turbo` | 280.82 | **145.89** | **1.92×** (−48%) | 5,370 → 3,570 |
| `mxbai-xsmall` | 1,078.33 | **510.83** | **2.11×** (−53%) | 5,760 → 3,505 |
| `mmarco-mminilm-l12` | 427.86 | **248.57** | **1.72×** (−42%) | 5,760 → 4,040 |
| `gte-multi-base` | 3,344.65 | **895.71** | **3.73×** (−73%) | 5,760 → 4,040 |

#### Zero-contention real-corpus latency (`t = 8`, length-sorted `b = 5`) & Peak RAM

Real Footnote memory entries (`p50 = 16–27` words) are **6×–10× shorter** than real Footnote docs chunks (`p50 = 137–236` words), creating a sharp latency split between docs reranking and memory gating:

| Model | Cold Load (ms) | Real Docs Top-15 (`ml=384`, p50 / p95 ms) | Real Docs Top-15 (`ml=256`, p50 / p95 ms) | Real Docs Top-5 (`ml=384`, p50 / p95 ms) | Real Memory Top-15 (`ml=256`, p50 / p95 ms) | Real Memory Top-5 (`ml=256`, p50 / p95 ms) | Peak WS RAM (MiB) | `<= 25 ms` Top-15 Docs? |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `tinybert-l2` | 118.8 | **17.45 / 19.89** | **11.32 / 12.72** | **5.80 / 6.71** | **5.11 / 5.89** | **2.30 / 2.83** | **94.9** | **PASS** |
| `minilm-l2` | 154.7 | 47.03 / 53.84 | **24.07** / 28.66 | **18.00 / 19.57** | **10.56 / 12.71** | **3.85 / 4.72** | 251.3 | Borderline (`ml=256` only) |
| `minilm-l4` | 151.5 | 81.21 / 102.01 | 45.66 / 49.60 | 32.34 / 36.17 | **19.43 / 22.28** | **7.01 / 8.45** | 257.2 | **FAIL** (3.2×) |
| `minilm-l6` | 167.4 | 118.70 / 142.03 | 64.05 / 74.99 | 45.42 / 51.85 | 27.63 / 31.29 | **10.32 / 12.60** | 261.1 | **FAIL** (4.7×) |
| `jina-v1-tiny` | 208.0 | 132.63 / 165.35 | 62.63 / 71.83 | 53.75 / 60.79 | **23.17** / 28.44 | **8.56 / 11.66** | 194.3 | **FAIL** (5.3×) |
| `jina-v1-turbo` | 224.4 | 183.95 / 231.97 | — | 77.21 / 81.44 | 35.23 / 41.94 | — | 200.9 | **FAIL** (7.4×) |
| `camembert-l4-fr` | 206.0 | 192.48 / 216.75 | — | — | 39.72 / 48.03 | **14.19 / 17.32** | 284.7 | **FAIL** (7.7×) |
| `mmarco-mminilm-l12` | 647.2 | 237.96 / 324.45 | 118.78 / 136.29 | 100.01 / 107.29 | 53.52 / 59.48 | **18.94 / 23.42** | **618.0** | **FAIL** (9.5×; top-5 mem PASS) |
| `gte-multi-base` | 864.4 | 719.06 / 829.45 | — | — | 165.53 / 196.84 | 63.30 / 77.03 | **1,331.1** | **FAIL** (28.8×) |
| `mxbai-xsmall` | 1,406.8 | 836.34 / 1,188.84 | — | — | 116.07 / 133.14 | — | 427.9 | **FAIL** (33.5×) |

*Thread scaling on real docs top-15 (`ml=384`):* Moving from `t = 4` to `t = 8` reduces latency by `1.59×–1.67×` (`minilm-l2`: `74.66 → 47.03 ms`, `minilm-l6`: `194.95 → 118.70 ms`, `mmarco-mminilm-l12`: `397.51 → 237.96 ms`); `t = 12` yields only ~`6–8%` further gain (`minilm-l6`: `76.75 → 71.04 ms` on the synthetic sweep) and risks CPU contention with concurrent agent work.
*Why `mmarco-mminilm-l12` uses `618 MiB` peak WS despite a `118 MB` ONNX file:* XLM-R carries a `250,002`-token embedding table (`~384 MB` unpacked in ORT) plus a `17.1 MB` Unigram tokenizer parsed into Rust `tokenizers` tables, plus the `commit_from_memory` load buffer.
*Why `mxbai-xsmall` (`70M`) is slower than `gte-multi-base` (`306M`):* DeBERTa-v3's disentangled relative-position attention generates heavy un-fused CPU scatter/gather ops in ONNX Runtime.

### 2. Documentation & Public Retrieval Quality (`3,079` Queries Across 6 Corpora)

#### 2a. English technical documentation (`pydantic` n=20, `pytest` n=20)

| Model | `pydantic` Pure `nDCG@5 / @10 / MRR@10` | `pydantic` `blend50` `nDCG@10` (`Δ`, 95% CI) | `pytest` Pure `nDCG@5 / @10 / MRR@10` | `pytest` `blend50` `nDCG@10` (`Δ`, 95% CI) |
|---|---|---|---|---|
| **Shipped hybrid baseline** | **0.6683 / 0.6962 / 0.6708** | **0.6962** (reference) | **0.7870 / 0.7955 / 0.7583** | **0.7955** (reference) |
| `tinybert-l2` | 0.6633 / 0.6933 / 0.6546 | 0.6868 (`-0.0094 [-0.0596, +0.0449]`) | 0.7097 / 0.7192 / 0.6583 | 0.7323 (`-0.0633 [-0.1380, +0.0012]`) |
| `minilm-l2` | 0.6661 / 0.7076 / 0.6767 | 0.7187 (`+0.0225 [-0.0254, +0.0814]`) | 0.7308 / 0.7403 / 0.6750 | 0.8018 (`+0.0062 [-0.0487, +0.0601]`) |
| `minilm-l4` | 0.6805 / 0.7120 / 0.6808 | 0.7352 (`+0.0390 [-0.0119, +0.1050]`) | 0.7490 / 0.7591 / 0.7208 | 0.7988 (`+0.0032 [-0.0457, +0.0405]`) |
| `minilm-l6` | 0.7211 / 0.7626 / 0.7642 | 0.7522 (`+0.0560 [-0.0046, +0.1275]`) | 0.7721 / 0.7822 / 0.7500 | 0.7916 (`-0.0039 [-0.0483, +0.0290]`) |
| `jina-v1-tiny` | 0.6864 / 0.7262 / 0.7058 | **0.7492** (`+0.0530 [+0.0060, +0.1087]`) | 0.6528 / 0.6591 / 0.5792 | 0.7670 (`-0.0285 [-0.1070, +0.0459]`) |
| `jina-v1-turbo` | **0.7478 / 0.7784 / 0.7750** | **0.7768** (`+0.0806 [+0.0136, +0.1573]`) | 0.6707 / 0.6944 / 0.6389 | 0.7936 (`-0.0019 [-0.0761, +0.0741]`) |
| `mxbai-xsmall` | 0.6902 / 0.7172 / 0.6975 | 0.6832 (`-0.0130 [-0.0809, +0.0543]`) | 0.7754 / 0.7849 / 0.7417 | 0.8126 (`+0.0170 [-0.0383, +0.0706]`) |
| `mmarco-mminilm-l12` | 0.6900 / 0.7467 / 0.7292 | 0.7504 (`+0.0542 [-0.0085, +0.1272]`) | 0.7778 / 0.7868 / 0.7417 | 0.8027 (`+0.0072 [-0.0673, +0.0829]`) |
| `gte-multi-base` | 0.7180 / 0.7617 / 0.7625 | — *(pure `+0.0655 [-0.0069, +0.1425]`)* | 0.7579 / 0.7579 / 0.7000 | — *(pure `-0.0377 [-0.1409, +0.0621]`)* |

*Why `pydantic` improved while `pytest` regressed:* `pydantic` chunks are shorter (`p50 = 137` words) and several conceptual queries (`discriminated union`, `generate a JSON schema`, `tips to speed up validation`) were promoted from rank 2–3 to rank 1, whereas `pytest` Sphinx pages are nearly 2× longer (`p50 = 236` words, `p95 = 3,061` chars) with dense code blocks where truncating at 384 tokens and applying MS-MARCO web-QA rerankers actively degraded ranking (even 306M `gte-multi-base` dropped `-0.0377` pure).

#### 2b. Public English BEIR (`SciFact` n=300, `NFCorpus` n=323)

| Model | `SciFact` Pure `nDCG@10` (`Δ`, 95% CI) | `SciFact` `blend50` `nDCG@10` (`Δ`, 95% CI) | `SciFact` Pure `MRR@10` | `NFCorpus` Pure `nDCG@10` (`Δ`, 95% CI) | `NFCorpus` `blend50` `nDCG@10` (`Δ`, 95% CI) | `SciFact` Rerank p50 (ms) |
|---|---|---|---|---|---|---:|
| **Shipped hybrid baseline** | **0.7464** (`@5` 0.7221) | **0.7464** | **0.7085** | **0.3690** (`@5` 0.4082) | **0.3690** | 0.00 |
| `tinybert-l2` | 0.6929 (`-0.0535 [-0.0788, -0.0295]`) | 0.7325 (`-0.0139 [-0.0272, -0.0009]`) | 0.6468 | 0.3490 (`-0.0200 [-0.0312, -0.0098]`) | 0.3630 (`-0.0061 [-0.0127, +0.0003]`) | **15.16** |
| `minilm-l2` | 0.6942 (`-0.0522 [-0.0772, -0.0277]`) | 0.7367 (`-0.0097 [-0.0228, +0.0030]`) | 0.6519 | 0.3510 (`-0.0180 [-0.0283, -0.0087]`) | 0.3652 (`-0.0039 [-0.0105, +0.0024]`) | 39.89 |
| `minilm-l4` | 0.7246 (`-0.0217 [-0.0457, +0.0021]`) | 0.7451 (`-0.0013 [-0.0148, +0.0119]`) | 0.6831 | 0.3620 (`-0.0071 [-0.0172, +0.0023]`) | 0.3718 (`+0.0027 [-0.0037, +0.0088]`) | 73.82 |
| `minilm-l6` | 0.7153 (`-0.0311 [-0.0564, -0.0068]`) | 0.7388 (`-0.0076 [-0.0213, +0.0057]`) | 0.6749 | 0.3612 (`-0.0079 [-0.0182, +0.0019]`) | 0.3673 (`-0.0017 [-0.0080, +0.0043]`) | 108.04 |
| `jina-v1-tiny` | 0.7505 (`+0.0041 [-0.0173, +0.0253]`) | 0.7482 (`+0.0018 [-0.0104, +0.0139]`) | 0.7213 | 0.3614 (`-0.0076 [-0.0186, +0.0026]`) | 0.3708 (`+0.0018 [-0.0052, +0.0086]`) | 108.92 |
| `jina-v1-turbo` | 0.7528 (`+0.0064 [-0.0141, +0.0270]`) | 0.7518 (`+0.0054 [-0.0055, +0.0161]`) | 0.7182 | 0.3599 (`-0.0091 [-0.0202, +0.0016]`) | 0.3695 (`+0.0004 [-0.0062, +0.0070]`) | 162.27 |
| `camembert-l4-fr` | 0.6136 (`-0.1327 [-0.1632, -0.1027]`) | 0.7045 (`-0.0419 [-0.0607, -0.0235]`) | 0.5508 | 0.3343 (`-0.0347 [-0.0489, -0.0212]`) | 0.3589 (`-0.0101 [-0.0178, -0.0030]`) | 173.36 |
| `mmarco-mminilm-l12` | 0.7251 (`-0.0213 [-0.0441, +0.0012]`) | 0.7387 (`-0.0077 [-0.0196, +0.0039]`) | 0.6829 | 0.3523 (`-0.0167 [-0.0284, -0.0056]`) | 0.3644 (`-0.0047 [-0.0115, +0.0020]`) | 233.34 |
| `mxbai-xsmall` | 0.7190 (`-0.0274 [-0.0507, -0.0038]`) | 0.7395 (`-0.0069 [-0.0196, +0.0058]`) | 0.6741 | — | — | 567.60 |

**Zero out of nine candidates cleared `+0.010` nDCG@10 on either SciFact or NFCorpus.** Every model under `<= 100 ms` either regressed significantly (`tinybert-l2`, `minilm-l2`, `minilm-l6`) or tied within bootstrap noise (`minilm-l4`, `jina-v1-tiny`).

#### 2c. Public French MTEB (`Syntec` n=100, `Alloprof` n=2,316)

| Model | `Syntec` Pure `nDCG@10` (`Δ`, 95% CI) | `Syntec` `blend50` `nDCG@5 / @10` | `Alloprof` Pure `nDCG@10` (`Δ`, 95% CI) | `Alloprof` `blend50` `nDCG@5 / @10` (`Δ@10`, 95% CI) | `Alloprof` (`ml=256`) Rerank p50 / p95 (ms) |
|---|---|---|---|---|---:|
| **Shipped hybrid baseline** | **0.7952** (`@5` 0.7786) | **0.7786 / 0.7952** | **0.4735** (`@5` 0.4447) | **0.4447 / 0.4735** | 0.00 / 0.00 |
| `tinybert-l2` | 0.6153 (`-0.1799 [-0.2320, -0.1286]`) | 0.7149 / 0.7372 | 0.3490 (`-0.1245 [-0.1367, -0.1125]`) | 0.3980 / 0.4370 (`-0.0365 [-0.0439, -0.0290]`) | **9.31 / 10.95** |
| `minilm-l2` | 0.6138 (`-0.1814 [-0.2372, -0.1269]`) | 0.7128 / 0.7385 | 0.3474 (`-0.1261 [-0.1386, -0.1140]`) | 0.3976 / 0.4352 (`-0.0383 [-0.0461, -0.0308]`) | **22.74** / 25.72 |
| `minilm-l6` | 0.6875 (`-0.1077 [-0.1535, -0.0649]`) | 0.7335 / 0.7622 | 0.3748 (`-0.0987 [-0.1106, -0.0872]`) | 0.4115 / 0.4460 (`-0.0275 [-0.0347, -0.0201]`) | 59.55 / 68.80 |
| `camembert-l4-fr` | 0.7458 (`-0.0493 [-0.1037, +0.0044]`) | 0.7808 / 0.7905 | 0.3989 (`-0.0745 [-0.0866, -0.0628]`) | 0.4337 / 0.4634 (`-0.0101 [-0.0174, -0.0028]`) | 108.24 / 152.13 |
| `mmarco-mminilm-l12` | **0.8350** (`+0.0398 [-0.0081, +0.0879]`) | **0.8102** (`+0.0316*`) / 0.8200 | 0.4596 (`-0.0139 [-0.0251, -0.0030]`) | **0.4582 / 0.4827** (`+0.0092 [+0.0025, +0.0160]`) | 133.87 / 259.34 |
| `gte-multi-base` | **0.8566** (`+0.0614 [+0.0268, +0.0978]`) | **0.8251 / 0.8427** (`+0.0475*`) | — *(> 15 min on 2,316 q)* | — | — |

*\*95% CI excludes zero.* Every English-only cross-encoder catastrophically regresses French (`-0.099` to `-0.181` pure, `-0.028` to `-0.070` even when blended). `mmarco-mminilm-l12` in `blend50` achieves only `+0.0092` nDCG@10 on Alloprof at `133.9 ms` p50 (`259.3 ms` p95), whereas Footnote's already-shipped opt-in bi-encoder `jina-v5-nano` (`BENCHMARKS.md`) achieves **`+0.103` (`0.578` vs `0.473`)** at **`69 ms` total search p95**.

#### 2d. Pool-size ablation (`Top-5` vs `Top-10` vs `Top-15` pure rerank `nDCG@10`)

Restricting lightweight cross-encoders to `Top-5` consistently outperformed `Top-15` across corpora (`pydantic` `tinybert-l2`: `0.7406` at top-5 vs `0.6933` at top-15; `minilm-l6`: `0.7729` vs `0.7626`; `SciFact` `jina-v1-tiny`: `0.7572` vs `0.7505`, `minilm-l6`: `0.7348` vs `0.7153`; `Alloprof` `mmarco-mminilm-l12`: `0.4701` vs `0.4596`). Small cross-encoders suffer from **false-positive promotion of noisy rank 6–15 distractors** — independently corroborating the 2026-11-12 observation in `bench/DECISION.md:59` — yet even at top-5 none cleared the cross-corpus quality gate on `SciFact`, `NFCorpus`, `pytest`, or `Alloprof`.

### 3. Memory Recall & Calibrated Absolute-Logit Abstention

#### 3a. Frozen FR & FR/EN code-switching set (`bench/datasets/fr_en_memory_eval_v1.json`, 120 answerable + 30 negatives)

| Signal / Model (Top-15) | `any@1` | `any@5` | `all@5` | `nDCG@10` (`Δ`, 95% CI) | `fr_cross_lingual` `nDCG@10` | Abstention AUROC (`All 30 / OOV 20 / WrongScope 10`) | `@FTR<=5%` (`96.7%` abs): `gated_any@5` (`τ`) | Zero-Contention Rerank p50 / p95 (ms) |
|---|---:|---:|---:|---:|---:|---:|---|---:|
| **Baseline `dense_cosine`** | 0.7917 | 0.9250 | 0.8250 | **0.8433** | 0.4895 | **0.9136** (0.9058 / 0.9292) | 0.7750 (`τ=0.678`) | **0.00 / 0.00** |
| **Baseline `hybrid_score` (z)** | 0.7917 | 0.9250 | 0.8250 | 0.8433 | 0.4895 | 0.8858 (0.8692 / 0.9192) | 0.6667 (`τ=4.132`) | 0.00 / 0.00 |
| `tinybert-l2` | 0.6667 | 0.7667 | 0.5667 | 0.6803 (`-0.1630 [-0.2099, -0.1183]`) | 0.0609 | 0.8494 (0.8063 / 0.9358) | 0.4917 (`τ=+2.93`) | **5.11 / 5.89** |
| `minilm-l2` | 0.6667 | 0.7583 | 0.5583 | 0.6756 (`-0.1677 [-0.2162, -0.1225]`) | 0.0500 | 0.9147 (0.8979 / 0.9483) | 0.6417 (`τ=-1.32`) | **10.56 / 12.71** |
| `minilm-l6` | 0.7250 | 0.8083 | 0.6167 | 0.7280 (`-0.1153 [-0.1521, -0.0811]`) | 0.1599 | 0.9161 (0.9087 / 0.9308) | 0.6500 (`τ=-2.02`) | 27.63 / 31.29 |
| `jina-v1-turbo` | 0.6833 | 0.8250 | 0.6250 | 0.7332 (`-0.1101 [-0.1464, -0.0754]`) | 0.2811 | 0.9419 (0.9363 / 0.9533) | 0.6667 (`τ=-0.41`) | 35.23 / 41.94 |
| `mxbai-xsmall` | 0.7417 | 0.8667 | 0.7000 | 0.8011 (`-0.0422 [-0.0834, -0.0010]`) | 0.3642 | 0.8572 (0.8567 / 0.8583) | 0.5917 (`τ=-2.63`) | 116.07 / 133.14 |
| `camembert-l4-fr` | 0.7000 | 0.9250 | 0.7250 | 0.7936 (`-0.0497 [-0.0965, -0.0016]`) | 0.5814 | 0.8947 (0.9133 / 0.8575) | 0.6167 (`τ=-0.76`) | 39.72 / 48.03 |
| **`mmarco-mminilm-l12` (top-15)** | **0.9083** | **0.9583** | **0.8417** | **0.9077** (`+0.0644 [+0.0295, +0.1034]`) | **0.8135** | **0.9672** (0.9625 / 0.9767) | **0.8417** (`τ=-3.66`) | 53.52 / 59.48 |
| **`mmarco-mminilm-l12` (top-5)** | **0.8833** | 0.9250 | — | **0.8886** (`+0.0453`) | — | **0.9494** | **0.8250** (`τ=-3.66`) | **18.94 / 23.42** |
| **`gte-multi-base` (top-15)** | **0.9083** | **0.9583** | **0.8417** | **0.9105** (`+0.0672 [+0.0311, +0.1076]`) | **0.7907** | **0.9706** (0.9675 / 0.9767) | **0.8750** (`τ=-0.34`) | 165.53 / 196.84 |

#### 3b. `memory-hook-prompts` (20 pos + 46 neg) & Bidirectional Blind Cross-Dataset Threshold Transfer

To test whether a single absolute threshold transfers without per-corpus tuning, we calibrated `τ` on `memory-hook-prompts` (English `orchard-api` domain, `FTR <= 5%`) and applied it **blind** to `fr_en_memory_eval_v1` (bilingual FR/EN `footnote` domain), and vice versa (`fr_en` `FTR <= 10%` → blind `memory-hook`):

| Signal / Model | `memory-hook` `any@1 / MRR@4` | `memory-hook` AUROC (All 46) | Calib on `hook` (`FTR<=5%`) → Blind `fr_en` (`abs / FTR / gated@5`) | Calib on `fr_en` (`FTR<=10%`) → Blind `hook` (`abs / FTR / gated@5`) | Top-1 Hybrid Gate Only AUROC (`fr_en`, 1 pair) |
|---|---:|---:|---|---|---:|
| **Baseline `dense_cosine`** | 0.9500 / 0.9667 | **1.0000** | `τ=0.569`: **30.0% / 70.0% FTR** / 0.9333 *(fails transfer)* | `τ=0.642`: 100.0% / 0.0% / 0.9000 | 0.9136 |
| **Baseline `hybrid_score` (z)** | 0.9500 / 0.9667 | 0.9902 | `τ=2.880`: **60.0% / 40.0% FTR** / 0.8083 *(fails transfer)* | `τ=3.841`: 100.0% / 0.0% / 0.7500 | 0.8858 |
| `tinybert-l2` / `minilm-l2` / `minilm-l6` | 0.9500 / 0.950–0.975 | 0.995–1.000 | `τ=-9.6..-8.7`: **0–20% / 80–100% FTR** *(logit scale drift)* | `τ=-5.3..+1.6`: 100% / 0% / 0.65–0.95 | 0.885–0.903 |
| **`mmarco-mminilm-l12` (top-15)** | 0.9000 / 0.9500 | 0.9935 | **`τ=-3.60`: 96.7% / 3.3% FTR / 0.8333** *(clean transfer!)* | `τ=-4.37`: 82.6% / 17.4% / 0.9500 | 0.9119 |
| **`mmarco-mminilm-l12` (top-5)** | — | — | **`τ=-3.60`: 96.7% / 3.3% FTR / 0.8167** (`18.94 ms` p50!) | — | — |
| **`gte-multi-base` (top-15)** | **1.0000 / 1.0000** | 0.9957 | **`τ=-0.38`: 93.3% / 6.7% FTR / 0.8750** *(clean transfer!)* | **`τ=-0.47`: 93.5% / 6.5% / 0.9500** | 0.9150 |

**Three key findings on memory abstention:**
1. **Multilingual cross-encoders validate the calibrated-logit thesis:** `mmarco-mminilm-l12` (`τ = -3.60`) and `gte-multi-base` (`τ ≈ -0.40`) reject hard in-domain near-miss negatives that fool dense cosine — e.g. `q-121` (*"Quelle version de DirectML ou TensorRT est activée pour accélérer ONNX Runtime sur GPU..."*): `dense_cosine = 0.726` (false positive even above `0.65`) vs `mmarco-mminilm-l12` `logit = -3.79` (rejected); `q-129` (*"Tesseract 5 `fra.traineddata`"*): `dense_cosine = 0.678` vs `logit = -7.35` — while rescuing cross-lingual memories (`q-079` rank `13 → 1`, `q-093` rank `11 → 1`, lifting `fr_cross_lingual_en_mem` `nDCG@10` from `0.4895 → 0.8135`).
2. **Scoring only hybrid's `#1` hit is insufficient:** Top-1-only gating drops `mmarco-mminilm-l12` AUROC from `0.9672 → 0.9119` (no better than zero-cost `dense_cosine` `0.9136`) because on cross-lingual queries the true memory sits at hybrid rank 2–15 (`any@1 = 0.1600`, `any@5 = 0.7200`).
3. **Zero-logit (`τ = 0.0` / `sigmoid = 0.50`) is NOT universally calibrated:** MS-MARCO-trained cross-encoders emit shifted negative logits on developer memories (`@τ = 0.0`, `mmarco-mminilm-l12` reaches `100%` abstention but drops `gated_any@5` to `0.5167`). An explicit model-specific calibrated threshold (`τ = -3.60` for `mmarco-mminilm-l12`, `τ = -0.40` for `gte-multi-base`) is still required.

## Gate Scorecard

| Gate | `tinybert-l2` / `minilm-l2` (EN) | `minilm-l6` / `jina-v1-turbo` (EN) | `mxbai-xsmall` (EN) | `mmarco-mminilm-l12` Top-15 (Multi) | `mmarco-mminilm-l12` Top-5 Mem (Multi) | `gte-multi-base` (Multi) |
|---|---|---|---|---|---|---|
| **1. CPU latency (`<= 25 ms` p50)** | **PASS** (`17.5 ms` / `24.1 ms` `ml=256`) | **FAIL** (`118.7` / `184.0 ms` docs) | **FAIL** (`836.3 ms` docs) | **FAIL** (`238.0 ms` docs; `53.5 ms` mem) | **PASS on mem** (`18.94 ms` p50 / `23.42 ms` p95); **FAIL on docs** (`100.0 ms`) | **FAIL** (`719.1 ms` docs; `165.5 ms` mem) |
| **2. Docs quality (`>= +0.010`, no EN/FR regression)** | **FAIL** (regresses SciFact `-0.053`, NFCorpus `-0.020`, pytest `-0.076`, FR `-0.125..-0.181`) | **FAIL** (wins `pydantic` only; ties/regresses SciFact/NFCorpus/pytest; destroys FR `-0.10..-0.11`) | **FAIL** (regresses SciFact `-0.027`, FR `-0.040`) | **FAIL** (regresses SciFact `-0.021`, NFCorpus `-0.017`; Alloprof `+0.0092` blend only) | **FAIL on docs** (`-0.003` to `-0.048` pure) | **Partial** (`Syntec +0.061`, `pydantic +0.066`, `pytest -0.038`) |
| **3. Calibrated memory abstention & transfer** | **FAIL** (collapses FR/EN `-0.165`, transfer FTR `100%`) | **FAIL** (collapses FR/EN `-0.115`, transfer FTR `80–100%`) | **FAIL** (`AUROC 0.857`, regresses FR/EN `-0.042`) | **PASS** (`AUROC 0.9672`, `+0.0644` nDCG@10, blind transfer `3.3%` FTR) | **PASS** (`AUROC 0.9494`, `+0.0453` nDCG@10, blind transfer `3.3%` FTR) | **PASS** (`AUROC 0.9706`, `+0.0672` nDCG@10, bidirectional `6.5–6.7%` FTR) |
| **4. Size (`<= 150 MB`), RAM (`<= 300 MiB`), License** | **PASS** (`5–17 MB`, `95–251 MiB`, Apache-2.0) | **PASS** (`24–40 MB`, `201–261 MiB`, Apache-2.0) | **FAIL RAM** (`96 MB`, `428 MiB`) | **FAIL RAM** (`135 MB` disk, **`618 MiB` peak WS** = 4.5× daemon) | **FAIL RAM** (**`618 MiB` peak WS**) | **FAIL Disk & RAM** (`358 MB`, **`1,331 MiB` peak WS**) |
| **5. Determinism** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** |

## Decision

**DEFER adopting a cross-encoder reranker in Footnote's default interactive retrieval path (`footnote_recall` and `footnote_memory_recall`).**

1. **Docs & Library search (`footnote_recall`):** Do **not** ship a cross-encoder reranker by default. No evaluated INT8 ONNX model satisfies both `<= 25 ms` CPU latency and cross-language docs ranking quality. Every sub-25 ms model degrades English BEIR (`SciFact`, `NFCorpus`), Sphinx docs (`pytest`), and French corpora (`Syntec`, `Alloprof`). Even `100–240 ms` models fail to consistently beat Footnote's shipped `bekko-a8m` + `gte-small` + Tantivy BM25 baseline on English corpora, while users wanting higher French/mixed docs quality already have a dramatically stronger, faster opt-in upgrade in Footnote's shipped bi-encoder `jina-v5-nano` (`+0.103` French / `+0.083` mixed at `69 ms` total search p95 vs `+0.009` Alloprof at `134–238 ms` rerank-only for `mmarco-mminilm-l12`).
2. **Memory recall & abstention (`footnote_memory_recall` / `UserPromptSubmit` hook):** Do **not** enable a cross-encoder by default.
   - Zero-cost `dense_cosine` (`src/hook.rs:1710` `cos_floor`) already provides `0.9136` AUROC on `fr_en_memory_eval_v1` and `1.0000` on `memory-hook-prompts` at `0.00 ms` latency and `0 B` RAM.
   - Although `mmarco-mminilm-l12` on **top-5** memory candidates clears the `<= 25 ms` CPU latency budget (`18.94 ms` p50 / `23.42 ms` p95) and proves strong bilingual abstention (`0.9494` AUROC, blind cross-dataset transfer `96.7%` abstain / `3.3%` FTR / `0.8167` `gated_any@5`, `+9.2 pp` `any@1`), its **`618.0 MiB` peak working-set RAM** (4.5× Footnote's warm `137 MB` daemon), `135.4 MB` extra download, `~740 ms` cold load, and doubling of `UserPromptSubmit` hook latency (`16.4 ms → ~35.4 ms` p50) violate Footnote's default daemon footprint and interactive hook latency targets.

### Re-Evaluation Triggers & Optional Follow-Up Path

1. **Immediate zero-cost improvement (`#101`):** Calibrate and document recommended `cos_floor` defaults (e.g., `0.62–0.65` in `memory.json`, verified against `fr_en_memory_eval_v1` and `memory-hook-prompts`) using the already-shipped `dense_cosine` path (`0 ms`, `0 B` RAM).
2. **Opt-in high-precision bilingual memory reranker (only if `#101` explicitly requests an opt-in heavy tier):** If users opt into a `135 MB` download / `+618 MiB` daemon RAM budget for cross-lingual FR/EN recall and blind-transfer abstention, the vetted recipe is:
   - Model: `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1` INT8 ONNX (`Apache-2.0`, SHA-256-pinned in `src/models.rs`), lazy-loaded in a resident `ort` session with `intra_threads = 8`, `inter_threads = 1`, `max_length = 256`, length-sorted micro-batching (`b = 5`).
   - Scope: strictly opt-in, **memory top-5 candidates only** (`18.94 ms` p50 / `23.42 ms` p95), default calibrated logit gate `τ = -3.60` (configurable), automatically bypassed on docs/library search and on cold-start timeout.
   - Unload integration: hook into `semantic::unload()` (`crates/search/src/semantic/mod.rs:85`) so idle daemons release the `~618 MiB` session back to `26 MB`.
3. **Re-evaluation trigger for default-on adoption:** Re-open this ADR **only when** a commercial-safe (`MIT`/`Apache-2.0`) **multilingual** INT8 ONNX cross-encoder with a compact vocabulary (`<= 65k` tokens, avoiding XLM-R's `384 MB` embedding matrix) simultaneously clears:
   - `<= 25 ms` p50 on top-15 docs (`max_len = 384`, CPU),
   - `<= 200 MiB` incremental peak daemon working-set RAM,
   - `>= +0.015` nDCG@10 (95% CI > 0) on **both** EN (`SciFact`, `pydantic`, `pytest`) and FR (`Syntec`, `Alloprof`) with zero corpus regressing by `> 0.010`, and
   - `>= 0.95` AUROC with blind cross-dataset transfer (`FTR <= 10%`) on `fr_en_memory_eval_v1` and `memory-hook-prompts`.

## 2026-12-26 Update (#1101)

The default interactive retrieval path remains unchanged (reranking **OFF** by default: `0 ms`, `0 B`, zero Vulkan or ONNX Runtime initialization when unset).

What changed is an **opt-in** local cross-encoder reranker backed by two commercial-safe (`Apache-2.0`) pinned recipes and fixed **z-score blending** (`z_hyb + w * z_ce`) over the top `pool` candidates (default `10`, bounds `2..=20`):

- **Root cause addressed:** Earlier `pure_ce` and `rrf10` blending discarded calibrated hybrid z-score margins, causing negative deltas on corpora where the bi-encoder ensemble already separated the top hit cleanly. Fixed z-score blending keeps margins intact and turned both evaluated models non-negative across every DEV suite (`bench/DECISION.md`, `#1101`).
- **GGUF GPU/CPU path (`bge-reranker-v2-m3`, `Q8_0`, `ml = 512`, default `w = 1.0`):** Uses the optional GGUF runtime (ABI v3, `pooling = "rank"`, `dimension = 1`) with XLM-R double-separator pair framing (`[0] q [2, 2] d [2]`), discrete GPU selection via `device::pick`, and graceful fallback to CPU.
- **ONNX CPU path (`mmarco-mminilm-l12`, `INT8`, `ml = 384`, default `w = 0.5`):** Uses Footnote's existing `ort` runtime with length-sorted micro-batches of 5 (`intra_threads <= 8`, `inter_threads = 1`).
- **Zero new Cargo dependencies** and full teardown via `semantic::unload()`.
- **Surface:** Opt-in via `--reranker` / `--rerank-pool` on `footnote search` and `footnote memory-recall`, `reranker` / `rerank_pool` on `search --batch -`, `library.reranker` setting (default `""`), and installed-name-only `reranker` / `rerank_pool` on MCP `footnote_recall`.
- **Sealed held-out verification (`LIB-51`, `5,898` queries, `docs/assets/optin-reranker-1101.json`):** `bge-reranker-v2-m3` passed every pre-registered gate with zero negative metrics across all 8 suites (`LoCoMo` MIT `+6.23 pp*`, `LoCoMo` `jina` `+4.98 pp*`, `Alloprof` `+0.0298*`, `fr_en_memory` `+0.0307*` with AUROC `0.9903`, `SciFact` test `+0.0147*`, `Syntec` test `+0.0325*`, `NFCorpus` test `+0.0010`, `LongMemEval-S` `jina` `+1.43 pp` H@1 / `+1.72 pp` All@5; `200 / 200` bit-exact Vulkan logits; ONNX parity `r = 0.997645`). `mmarco-mminilm-l12` passed on short-chunk suites (`LoCoMo` `+2.49 / +2.10 pp*`, `Alloprof` `+0.0129*`, `fr_en_memory` `+0.0180*`, AUROC `0.9717`) and missed `LongMemEval-S` `jina` Hit@1 (`-1.15 pp`, `0W/4L`, `90.4%` pairs truncated at `ml = 384`, while All@5 rose `+0.86 pp`); it is retained opt-in with short-chunk guidance, while `bge-reranker-v2-m3` is recommended for long-session and general use.

