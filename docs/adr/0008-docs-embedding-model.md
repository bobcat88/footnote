# ADR 0008: Larger embedding model for documentation only (`library.docs_models`)

Proposed 26 November 2026. Issue `#15` (migrated from pre-reset `#108`; parent `#84`), companion to [`bench/DECISION.md`](../../bench/DECISION.md) (`#15` rules) and [`BENCHMARKS.md`](../../BENCHMARKS.md) (`DOC-21`).

## Context

Issue `#15` asks whether Footnote Library should use a larger embedding model exclusively for technical documentation — keeping Footnote Memory on the lightweight shared default pair (`bekko-a8m` fp32 + `gte-small` int8 ONNX, `199.2 MB` combined, `294.2 MiB` resident MCP RSS, `14.5 / 15.9 ms` warm CPU query `p50 / p95`).

Earlier diagnostics on Grounded Docs' `docs-confirm` pages (`40` questions on Pydantic/Svelte, 16 Nov) saw `embeddinggemma-300m` (`0.545` `nDCG@5`) trail the shipped ONNX pair (`0.557`), while Grounded Docs itself runs `embeddinggemma-300m` Q8_0 (`333.6 MB`). With `llama.cpp` (`--features gpu-module`, Vulkan bulk offload) and newer permissive `0.6B` models now available, `#15` evaluates five larger GGUF models cleanly on **both** a blind unseen held-out documentation benchmark (`60` queries) and `4` established documentation sets (`85` queries) before adding any per-docs configuration knob (`library.docs_models`).

### Pre-registered adoption gates (`bench/DECISION.md`)

1. **Unseen held-out quality (`docs-model-heldout-v1`, `n = 60`):** Pooled `Δ nDCG@5 >= +0.015` over `shipped-pair` (`bekko-a8m` + `gte-small`) with 10,000-resample paired bootstrap 95% CI strictly above `0` (`ci_low > 0`), AND no individual held-out library regressing by `> 0.010` `nDCG@5`.
2. **Established docs guard (`n = 85` across 4 libraries):** Pooled `Δ nDCG@5 >= 0.000` (no regression vs `shipped-pair`).
3. **Determinism & CPU query cost:** Bit-identical top-10 rankings across repeated runs (`0` diffs), warm resident single-query CPU latency `p95 <= 2.0×` `shipped-pair` (`<= 31.9 ms`) AND `<= 75.0 ms`.
4. **Footprint:** Single model artifact `<= 800 MB` on disk.
5. **Adoption tiers:**
   - **Default for documentation:** Requires a commercial-safe permissive license (`MIT` or `Apache-2.0`) clearing all 4 gates.
   - **Opt-in `library.docs_models`:** Ships if any candidate clears all 4 gates while permissive models miss.
   - **Defer (keep shared models):** Otherwise keep shared models without adding `library.docs_models`.

---

## Diagnostic Bug Fix During Setup (`llama_decode` on causal Qwen3 GGUFs)

During pre-benchmark sanity testing on `footnote 0.12.0` (`cfa9d4f` baseline), all three `qwen3`-architecture GGUF models (`qwen3-embedding-0.6b`, `harrier-oss-v1-0.6b`, `jina-v5-small`) crashed with Windows access violation `0xC0000005` on both CPU and Vulkan GPU during `rebuild-embeddings`.

- **Root cause (`crates/search/src/llama.rs`, `Gguf::decode_group`):** Footnote previously called `self.ctx.encode(&mut batch)` first and fell back to `self.ctx.decode(&mut batch)` only on `Err`. In `llama-cpp-sys-2 0.1.161` (`llama-context.cpp:1542, 1714–1718`), calling `encode()` on a causal decoder architecture without an encoder (`LLM_ARCH_QWEN3`) runs `LLM_GRAPH_TYPE_ENCODER` with `mctx = nullptr` and segfaults inside `llama.cpp`, whereas calling `decode()` directly automatically delegates to `encode()` whenever `!memory` (EuroBERT / `jina-v5-nano` and `gemma-embedding` / `embeddinggemma-300m`).
- **Fix verified:** Routing `Gguf::decode_group` (and `crates/search/examples/embed_bench.rs`) directly through `decode()` eliminated all `0xC0000005` crashes on Qwen3 models, preserved exact **`1.000000`** vector cosine parity against pre-fix `0.12.0` on both `jina-v5-nano` and `embeddinggemma-300m` (`33`-chunk parity suite), and passed Vulkan GPU vs CPU vector parity (`cos_min >= 0.99943`) on all 5 GGUF candidates:
  - `jina-v5-nano`: `cos_min 0.999499` (`mean 0.999809`, `pre-fix 1.000000`)
  - `embeddinggemma-300m`: `cos_min 0.999536` (`mean 0.999668`, `pre-fix 1.000000`)
  - `qwen3-embedding-0.6b`: `cos_min 0.999430` (`mean 0.999658`)
  - `harrier-oss-v1-0.6b`: `cos_min 0.999639` (`mean 0.999713`)
  - `jina-v5-small`: `cos_min 0.999722` (`mean 0.999866`)

---

## Experimental Setup

Measured 26 November 2026 on Windows 11 (`footnote.exe` `opt-level = "z"` release `--features gpu-module`, binary SHA-256 `19176510728ea943e6c68c840ab0d2d5f0ed9acaa1e4971f6b263b43c4c35a07`), AMD Radeon RX 6800 (Vulkan GPU bulk `rebuild-embeddings`; ONNX pair CPU bulk) and CPU-only persistent `footnote --db ... serve --mcp` (`footnote_recall` with `per_source = 1`, `limit = 10`, verified 3/3 bit-identical against CLI `footnote search --per-source 1 --limit 10` on `duckdb`). Every arm cloned identical pre-built `utf8-v3` SQLite + Tantivy base databases (`19,051` chunks total across 7 real crawled `.pages` corpora).

- **Unseen held-out set (`docs-model-heldout-v1`, `60` queries; LF SHA-256 `6beb136b021e3b8673c088c2848d471b5b292bf8ab9be2feaecd4f0eb37e16dc`, scored CRLF disk SHA-256 `0396217ef0266249a775a58963c3d6ba7ea83592249b9af1c5348afa8c573a3c`):** `duckdb` 1.5 (`20` q, `3,738` chunks), `ruff` 0.17 (`20` q, `1,604` chunks), `vitest` 5.1.1 (`20` q, `1,457` chunks), authored blind from page catalogs prior to scoring.
- **Established guard set (`85` queries):** `pydantic` 2.14 (`docs-confirm`, `20` q, `1,751` chunks), `pytest` 9 (`docs-sphinx-sealed2`, `20` q, `1,613` chunks), `python` 3.13 (`docs-sphinx-sealed`, `20` q, `7,246` chunks), `docsrs-numpy` 0.22.1 (`docsrs-numpy-hybrid`, `25` q, `1,642` chunks).

---

## Results

### Model footprint, indexing speed, warm CPU query latency, RAM & determinism

| Arm | License | Disk (`MB`) | Resident MCP RSS / Priv (`MiB`) | Warm CPU Query `p50 / p95` (`ms`) | Bulk Embed (`19,051 c`) | `2`-Pass Det (`vitest`) |
|---|---|---:|---:|---:|---:|---|
| **`lexical`** (Tantivy BM25) | MIT/Apache-2.0 | `0.00` | `17.2 / 5.4` | `5.13 / 6.04` | — | `PASS` |
| **`shipped-pair`** (`bekko-a8m` + `gte-small`) | MIT + MIT | `199.19` | `294.2 / 275.6` | `14.53 / 15.95` | `682.6 s` (`27.9 c/s`, CPU) | `PASS` |
| **`jina-v5-nano`** (`Q8_0`, 768d) | `CC-BY-NC-4.0` | `232.88` | `211.4 / 157.3` | **`13.42 / 15.64`** | `245.9 s` (`77.5 c/s`, Vulkan GPU) | `PASS` |
| **`embeddinggemma-300m`** (`Q8_0`, 768d) | Gemma Terms | `333.59` | `203.7 / 167.2` | `16.66 / 24.63` | `495.7 s` (`38.4 c/s`, Vulkan GPU) | `PASS` |
| **`qwen3-embedding-0.6b`** (`Q8_0`, 1024d) | `Apache-2.0` | `639.15` | `833.3 / 866.7` | `73.36 / 82.17` | `1,534.6 s` (`12.4 c/s`, Vulkan GPU) | `PASS` |
| **`harrier-oss-v1-0.6b`** (`Q8_0`, 1024d) | `MIT` | `639.44` | `833.5 / 867.4` | `70.93 / 78.86` | `1,365.7 s` (`14.0 c/s`, Vulkan GPU) | `PASS` |
| **`jina-v5-small`** (`Q8_0`, 1024d) | `CC-BY-NC-4.0` | `639.45` | `812.5 / 857.4` | `42.49 / 50.28` | `1,370.2 s` (`13.9 c/s`, Vulkan GPU) | `PASS` |

### Retrieval quality vs `shipped-pair` (10,000-resample paired bootstrap, seed `20261126`)

| Arm | Held-out (`n = 60`) `nDCG@5` (`Δ`, 95% CI, `W/L/T`) | Held-out `MRR@10` / `R@10` | Established (`n = 85`) `nDCG@5` (`Δ`, 95% CI, `W/L/T`) | Combined (`n = 145`) `nDCG@5` (`Δ`, 95% CI) |
|---|---|---|---|---|
| **`lexical`** | `0.6614` (`−0.0867* [−0.1414, −0.0367]`, `7/26/27`) | `0.6803` / `0.9111` | `0.6500` (`−0.1174* [−0.1737, −0.0644]`, `8/35/42`) | `0.6547` (`−0.1047* [−0.1430, −0.0660]`) |
| **`shipped-pair`** | **`0.7481`** (reference) | `0.7954` / `0.9389` | **`0.7674`** (reference) | **`0.7594`** (reference) |
| **`jina-v5-nano`** | `0.7693` (`+0.0212 [−0.0187, +0.0647]`, `13/13/34`) | `0.7978` / `0.9528` | `0.7754` (`+0.0080 [−0.0295, +0.0459]`, `17/13/55`) | `0.7729` (`+0.0135 [−0.0149, +0.0419]`) |
| **`embeddinggemma-300m`** | `0.7527` (`+0.0046 [−0.0370, +0.0480]`, `13/14/33`) | `0.7839` / **`0.9611`** | **`0.8086`** (`+0.0412* [+0.0015, +0.0799]`, `24/12/49`) | `0.7855` (`+0.0261 [−0.0034, +0.0559]`) |
| **`qwen3-embedding-0.6b`** | `0.7610` (`+0.0129 [−0.0259, +0.0513]`, `15/11/34`) | `0.7769` / `0.9528` | `0.7727` (`+0.0053 [−0.0262, +0.0354]`, `17/11/57`) | `0.7678` (`+0.0084 [−0.0161, +0.0320]`) |
| **`harrier-oss-v1-0.6b`** | **`0.7778`** (`+0.0297 [−0.0096, +0.0695]`, `13/10/37`) | **`0.8111`** / `0.9444` | `0.7859` (`+0.0185 [−0.0139, +0.0513]`, `18/13/54`) | `0.7826` (`+0.0232 [−0.0021, +0.0495]`) |
| **`jina-v5-small`** | `0.7761` (`+0.0280 [−0.0101, +0.0675]`, `16/11/33`) | `0.8042` / `0.9528` | `0.7829` (`+0.0155 [−0.0183, +0.0497]`, `16/11/58`) | `0.7801` (`+0.0207 [−0.0043, +0.0465]`) |

### Per-corpus `nDCG@5` breakdown

| Corpus (`n`) | `lexical` | `shipped-pair` | `jina-v5-nano` (`Δ`) | `embeddinggemma-300m` (`Δ`) | `qwen3-0.6b` (`Δ`) | `harrier-0.6b` (`Δ`) | `jina-v5-small` (`Δ`) |
|---|---:|---:|---|---|---|---|---|
| `duckdb` (`20`, heldout) | `0.5303` | `0.6512` | `0.7271` (`+0.0758`) | `0.6827` (`+0.0315`) | `0.6596` (`+0.0084`) | `0.7191` (`+0.0679`) | `0.6894` (`+0.0382`) |
| `ruff` (`20`, heldout) | `0.7697` | **`0.8152`** | `0.7983` (`−0.0169`) | `0.7765` (`−0.0387*`) | `0.8116` (`−0.0036`) | `0.8097` (`−0.0055`) | **`0.8399`** (`+0.0247`) |
| `vitest` (`20`, heldout) | `0.6841` | `0.7779` | `0.7826` (`+0.0046`) | `0.7990` (`+0.0211`) | **`0.8118`** (`+0.0339`) | `0.8047` (`+0.0268`) | `0.7988` (`+0.0209`) |
| `pydantic` (`20`, est.) | `0.5496` | `0.6794` | **`0.7232`** (`+0.0438`) | `0.7100` (`+0.0306`) | `0.6736` (`−0.0057`) | `0.7025` (`+0.0232`) | `0.7203` (`+0.0410`) |
| `pytest` (`20`, est.) | `0.5721` | `0.7824` | `0.7622` (`−0.0202`) | **`0.8109`** (`+0.0286`) | `0.7888` (`+0.0064`) | `0.7574` (`−0.0250`) | `0.7774` (`−0.0050`) |
| `python` (`20`, est.) | `0.7810` | `0.8078` | `0.8233` (`+0.0156`) | `0.8389` (`+0.0312`) | `0.7979` (`−0.0099`) | **`0.8593`** (`+0.0515*`) | `0.7984` (`−0.0094`) |
| `docsrs-numpy` (`25`, est.) | `0.6879` | `0.7935` | `0.7894` (`−0.0042`) | **`0.8614`** (`+0.0678*`) | `0.8188` (`+0.0253`) | `0.8169` (`+0.0233`) | `0.8249` (`+0.0314`) |

---

## Gate Scorecard & Analysis

| Gate (`bench/DECISION.md`) | `jina-v5-nano` | `embeddinggemma-300m` | `qwen3-embedding-0.6b` | `harrier-oss-v1-0.6b` | `jina-v5-small` |
|---|---|---|---|---|---|
| **Held-out Quality (`>= +0.015`, `ci_low > 0`, min `>= -0.010`, est `>= 0`)** | **FAIL** (`ci_low −0.0187`, `ruff −0.0169`) | **FAIL** (`+0.0046`, `ci_low −0.0370`, `ruff −0.0387*`) | **FAIL** (`+0.0129`, `ci_low −0.0259`) | **FAIL** (`+0.0297`, `ci_low −0.0096`) | **FAIL** (`+0.0280`, `ci_low −0.0101`) |
| **Warm CPU Query Cost (`<= 2.0×` `15.95 ms` & `<= 75 ms`)** | **PASS** (`15.64 ms`) | **PASS** (`24.63 ms`) | **FAIL** (`82.17 ms`, `5.15×`) | **FAIL** (`78.86 ms`, `4.94×`) | **FAIL** (`50.28 ms`, `3.15×`) |
| **Artifact Footprint (`<= 800 MB`)** | **PASS** (`232.9 MB`) | **PASS** (`333.6 MB`) | **PASS** (`639.2 MB`) | **PASS** (`639.4 MB`) | **PASS** (`639.5 MB`) |
| **Determinism (`0` diffs)** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** |
| **Verdict** | **Do not adopt** | **Do not adopt** | **Do not adopt** | **Do not adopt** | **Do not adopt** |

1. **Generalization gap on unseen vs seen documentation:** `embeddinggemma-300m` looked strong on the established sets (`+0.0412*`, including Grounded Docs' `pydantic` and Sphinx `python`/`pytest`), yet essentially tied `shipped-pair` (`+0.0046`, `95% CI [−0.0370, +0.0480]`) on blind unseen held-out docs (`docs-model-heldout-v1`) and significantly regressed `ruff` (`−0.0387* [−0.0862, −0.0011]`). That confirms why testing on freshly authored unseen corpora is mandatory before shipping model switches.
2. **Shipped lightweight ONNX pair holds its own at a fraction of RAM/CPU cost:** `bekko-a8m` + `gte-small` captures **`+0.0867` to `+0.1174` `nDCG@5`** over Tantivy BM25 (`p < 0.001`) while running warm CPU queries in `14.5 / 15.9 ms` (`p50 / p95`) inside `294 MiB` RSS. Even the strongest permissive `0.6B` model (`harrier-oss-v1-0.6b`, `MIT`, `+0.0297 [−0.0096, +0.0695]`) failed statistical significance on held-out, inflated resident RAM to **`833.5 MiB`** (`+539 MiB`), slowed CPU queries **`4.9×`** (`78.9 ms p95`), and cut Vulkan bulk throughput to `14.0 chunks/s` (~`22.8 min` for `19,051` chunks).
3. **Why no separate `library.docs_models` knob is warranted:** Power users on non-commercial workflows can already configure `jina-v5-nano` (`77.5 chunks/s` GPU bulk, `15.6 ms` CPU query, `211 MiB` RSS, `CC-BY-NC-4.0`) globally if they choose, whereas documentation quality gains of `>= +0.02–0.05+` come from structural retrieval levers (issue `#48`) rather than swapping the embedding model.

## Decision

**DEFER — Keep shared embedding models (`bekko-a8m` + `gte-small` default pair) and do not add `library.docs_models` (close `#15`). Keep the `crates/search/src/llama.rs` `decode()` crash fix so `qwen3`-architecture GGUF imports (`qwen3-embedding-0.6b`, `harrier-oss-v1-0.6b`, `jina-v5-small`) run cleanly without segfaulting.**

Re-open only if a sub-350 MB commercial-safe (`MIT`/`Apache-2.0`) model clears `>= +0.015` `nDCG@5` with 95% bootstrap `ci_low > 0` on unseen held-out documentation sets while staying within `<= 2.0×` query latency and `<= 350 MiB` resident RSS.

---
<img src="https://github.com/bobcat88/footnote/blob/main/.github/assets/agents/gemini.svg?raw=true" width="16" height="16" align="absmiddle" alt="Gemini" /> **Antigravity · Gemini 4 Neon**
