# Footnote Benchmarks

Public scorecard of verified, shipped measurements for **Footnote** (`v0.11.0` baseline and November 2026 release verification).

Every number below is copied verbatim from recorded receipts and pre-registered reports. Changes to retrieval, chunking, ranking, or compaction ship only after meeting a written decision rule on held-out data. Failed experiments stay recorded as dead ends rather than being omitted.

## Environment & Grading

- **Reference machine (unless noted):** Intel Core Ultra 7 270K Plus, 24 logical CPUs, 47.6 GiB RAM, Windows 11.
- **Release profile:** `cargo build --locked --release` (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`).
- **Default local embedding pair:** `bekko-a8m` (multilingual) + `gte-small` (English), `int8` quantized, running locally on CPU through ONNX Runtime.
- **Evidence grades:**
  - **S** — Safe to state directly.
  - **C** — State with its caveat next to the figure.
  - **N** — Do not quote as a claim.

---

## 1. Library Quality & Speed (`L1`–`L8`, `LIB-44`, `LIB-45`, `LIB-46`)

### Retrieval quality (`L1`) — Grade `S`

Official test splits, shipped binary (`shipped-ensemble-mcp`, `bekko-a8m` + `gte-small`), single machine.

| Corpus | Language | Queries | Published BM25 | Footnote nDCG@10 | Last measured | Notes |
|---|---|---:|---:|---:|---|---|
| Alloprof | FR | 2,316 | — | **0.473** (`0.4735`) | 2026-11-25 | Post-#681 (`a6d80ea`); was `0.478` (`0.4784`) on 14 Nov (`Δ −0.0049`, 95% CI `[−0.0078, −0.0021]`) |
| Syntec | FR | 100 | — | **0.795** (`0.7952`) | 2026-11-25 | Post-#681 (`a6d80ea`); kept (`Δ +0.0000 [+0.0000, +0.0000]`) |
| SciFact | EN | 300 | 0.665 | **0.747** (`0.7467`) | 2026-11-14 | 25 Nov re-check blocked by upstream BEIR host timeout |
| NFCorpus | EN | 323 | 0.325 | **0.368** (`0.3680`) | 2026-11-14 | 25 Nov re-check blocked by upstream BEIR host timeout |
| FR + EN mix | FR + EN | 3,039 | — | **0.489** (`0.4890`) | 2026-11-14 | 25 Nov re-check blocked by upstream BEIR host timeout |

> **Caveat (`L1`):** Public benchmark corpora may overlap with upstream embedding model training data. On 25 November 2026, `public.ukp.informatik.tu-darmstadt.de` timed out (`curl` exit 28 / `WinError 10060`) on `scifact.zip` and `nfcorpus.zip`, so SciFact, NFCorpus, and FR+EN mix retain their 14 November 2026 measurements until the upstream host recovers.

### Embedding model comparison

Held-out hybrid `nDCG@10` and latency comparison across Footnote's shipped default pair, optional GGUF candidates (`--features llama`), and single-model baselines (`C` unless noted):

| Model | Mixed (`nDCG@10`, `Δ vs pair`) | English (`nDCG@10`, `Δ vs pair`) | French (`nDCG@10`, `Δ vs pair`) | Query latency / encode p95 | Status |
|---|---|---|---|---|---|
| `bekko-a8m` + `gte-small` (default pair, int8 ONNX) | **0.489** (reference) | **0.747** (reference) | **0.473** (Alloprof) / **0.795** (Syntec) | Search p95 **42 ms**, encoding p95 **17 ms** | Shipped default |
| `jina-v5-nano` (`Q8_0` GGUF) | **0.572** (`+0.083 vs pair`) | — | **0.578** (`+0.103 vs pair`) | Search p95 **69 ms** (vs pair **42 ms**) | Recommended for French / mixed (`CC-BY-NC-4.0`) |
| `jina-v5-small` (`Q8_0` GGUF) | **0.579** (`+0.080 vs pair`) | — | **0.589** (`+0.100 vs pair`) | Encoding p95 **98 ms** (vs pair **17 ms**) | Highest French score, slowest (`CC-BY-NC-4.0`) |
| `embeddinggemma-300m` (`Q8_0` GGUF / ONNX) | **0.560** (`+0.061 vs pair`) / **0.562** ONNX (`+0.063 vs pair`) | **0.786** (`+0.040 vs pair`) | — | Encoding p95 **61 ms** (vs pair **17 ms**) | Best English score (importable GGUF candidate) |
| `e5-small`, `minilm` | Below default pair | Below default pair | Below default pair | — | Evaluated; did not beat default pair |

### Head-to-head, speed, docs crawl & extraction (`L2`–`L8`, `LIB-44`, `LIB-45`, `LIB-46`, `DOC-20`, `DOC-21`, `DOC-22`)

| Claim | Grade | Verified measurement | Date | Caveat / Scope |
|---|---|---|---|---|
| **L2** Head-to-head quality | `C` | Best nDCG@10 on **5 of 5** corpora vs `mem0`, `Cognee` (chunk index), and `ICM` (keyword-only); significantly better in **24 of 26** paired comparisons (2 ties with `mem0` on English sets). On 25 Nov 2026, all **12 of 12** re-checked comparisons (6/6 Syntec FR, 6/6 Alloprof FR) remained significantly in Footnote's favor. | 2026-11-14 / 2026-11-25 | One run per config; paired bootstrap 10,000 resamples, 95% CI, no multiplicity correction. `mem0` without LLM extraction; `Cognee` on chunk index (crashed on mixed set); `ICM` keyword-only. Footnote loses on index build time (`L5`). Remaining 14 comparisons await BEIR host availability. |
| **L3** MCP query latency | `C` | End-to-end over MCP (300 real queries): **p50 20 ms** (5k chunks), **45 ms** (40k chunks), **52 ms** (100k chunks, **p95 79 ms**). | 2026-11-12 | 40k and 100k rows use random vectors: measures speed, not precision. |
| **L4** Lexical engine | `C` | Tantivy lexical index **3.0 ms** vs SQLite FTS5 **423 ms** at 1M documents. | 2026-11-12 | Synthetic text; speed only; never quote as "100x faster than other tools". |
| **L5** Index build time | `S` | Stated weakness: Footnote **280 s** vs `mem0` **162 s** (SciFact); **712 s** vs **336 s** (FR+EN mix); `ICM` **6 to 7×** faster. | 2026-11-14 | Local CPU encoding of two embedding models is slower to build than single-model or keyword-only indexes. |
| **L6** Docs crawl & query speed | `C` | Docs crawl **10.1 s** vs **160.6 s** (Scrapy) and **7.6 s** vs **121.8 s** (pytest), about **16×** faster; median query **1.15 s** vs **1.83 s** (−37%). | 2026-11-20 | Sealed protocol, 2 Sphinx sites, 40 questions. Footnote stored 200 pytest pages vs 95. Two sites only. |
| **L7** Docs search quality | `N` / `C` | vs Grounded Docs: **inconclusive** — nDCG@5 **0.768** vs **0.721** (+6.5%, 95% CI `[−0.054, +0.155]`); earlier 59-query set **0.564** vs **0.635**. | 2026-11-20 | Grade `N` for "better"; grade `C` only as "level within noise on four Sphinx sites". Sealed sets are spent. See `DOC-22` for the post-#48 60-query sealed comparison. |
| **L8** Streaming docs ingest | `C` | First docs hit usable at **5.9 s** (Serde, keyword-only); all 8 libraries keyword-searchable at **44.1 s**; fully embedded at **567.5 s**. | 2026-11-20 | One run, CPU. Total ingest time did not improve (567 s vs 548 s). State as "usable in seconds", never "faster ingest". |
| **LIB-44** Native Office extraction | `C` | Pure-Rust `native-office-v1` (`.docx`, `.pptx`, `.xlsx`, `.xls`, `.ods`): **1.0000** token recall vs `python-docx`, **0** `U+FFFD` replacement chars, **0.02 ms** p50 (vs **73.68–74.38 ms** Python subprocess), zero Python subprocesses, `+569,344` bytes (`+556 KiB`, `+1.24%`) release binary delta. | 2026-11-25 | Synthetic EN/FR Office corpus (2 `.docx` timed, plus `.pptx`/`.xlsx` unit/integration tests). `.pdf` remains on `pypdfium2` + `rapidocr-onnxruntime` fallback. |
| **DOC-20** Cross-version doc chunk reuse (#107) | `C` | Shipped `03d7b5e` pipeline (`crawl` + `index` + `text_chunks`): **30.25%** normalized SHA-256 reuse overall (`2,488 / 8,226` chunks; **36.70%** on matched URLs) and **44.21%** across Sphinx upgrades (**60.84%** Django 5.0 → 5.1, **26.56%** Python 3.12 → 3.13); React 18 → 19 dropped to **1.91%** (HTML vs `llms.txt` MDX). | 2026-11-25 | Clears `>= 30%` gate for a content-addressed vector cache (#744); cross-version DB storage (#107) skipped. |
| **DOC-21** Larger docs-only embedding model evaluation (#15, ADR 0008, **not adopted**) | `C` | Pre-registered 7-arm hybrid evaluation (`145` queries across `7` real `.pages` corpora, `19,051` chunks, `serve --mcp` CPU query / RX 6800 Vulkan GPU bulk): **shipped pair** (`bekko-a8m` + `gte-small`, `199.2 MB`, `294.2 MiB` RSS, `14.5 / 15.9 ms` `p50 / p95`) hits **`0.7481`** `nDCG@5` (`+0.0867*` vs Tantivy BM25 `0.6614`) on unseen held-out `docs-model-heldout-v1` (`n = 60`: `duckdb`, `ruff`, `vitest`) and **`0.7674`** (`+0.1174*` vs BM25 `0.6500`) on `4` established sets (`n = 85`). **0/5 larger GGUF candidates clear all gates:** `harrier-oss-v1-0.6b` (MIT) reaches `0.7778` (`+0.0297 [−0.0096, +0.0695]`) held-out / `0.7859` est. at **`833.5 MiB` RSS** and **`78.9 ms` p95** (`4.9×`); `jina-v5-small` (`CC-BY-NC-4.0`) hits `0.7761` (`+0.0280 [−0.0101, +0.0675]`) at `812.5 MiB` RSS / `50.3 ms` p95; `jina-v5-nano` (`CC-BY-NC-4.0`) hits `0.7693` (`+0.0212 [−0.0187, +0.0647]`, `ruff −0.0169`) at `211.4 MiB` RSS / `15.6 ms` p95; `qwen3-embedding-0.6b` (`Apache-2.0`) hits `0.7610` (`+0.0129`) at `82.2 ms` p95; `embeddinggemma-300m` jumps on established sets (`0.8086`, `+0.0412*`) yet ties unseen held-out (`0.7527`, `+0.0046`, `ruff −0.0387*`). Fixed `crates/search/src/llama.rs` `decode()` segfault on causal Qwen3 GGUFs (`cos_min >= 0.9994` GPU/CPU parity, `1.0` pre-fix parity). | 2026-11-26 | `DEFER`: keep shared models and defer `library.docs_models`; full per-corpus tables & CIs in [`docs/adr/0008-docs-embedding-model.md`](docs/adr/0008-docs-embedding-model.md). |
| **DOC-22** Docs URL-slug Tantivy indexing & 60-query blind sealed final vs Grounded Docs `3.4.1` and Context7 (#48, ADR 0009) | `C` | **Dev A/B (`n = 140` real `.pages` queries across 7 corpora):** kept **URL-slug field weight `1.0`** (`SCHEMA_VERSION = 2`), lifting hybrid `nDCG@5` **0.7599 → 0.7848** (`+0.0249* [+0.0042, +0.0460]`) and lexical **0.6444 → 0.7314** (`+0.0871* [+0.0431, +0.1300]`, `MRR@10 +0.1065*`), fresh `.tantivy` disk **+7.78%** (`rust-std`) / **+9.44%** (`docsrs-pyo3`), warm `rust-std` lexical p50 **16.28 → 11.46 ms** (p95 `31.07 ms`), and code identifiers (`20` q) & memory hooks/recall (`40` p) **bit-exact** (`0.0000`). Rejected Sphinx pilcrow stripping (`−0.0108`), query rewriting (`+lib −0.0200`, `−lib +0.0023`), and `ALPHA` shifts. **Blind sealed final (`n = 60` across `uv`, `typer`, `ratatui`, alternating crawl + `>= 300 s` cool-down, `20/20` primary URLs crawled on all 3 sites, `0` determinism diffs):** Footnote `v2` hybrid (`bekko-a8m + gte-small`, CPU `serve --mcp`, **14.06 ms** p50 / **15.79 ms** p95) hits **`0.8926`** `nDCG@5` (**`0.9222`** `MRR@5`, **`1.0000`** `Hit@3`: `uv 0.8104`, `typer 0.9362`, `ratatui 0.9313`), beating pre-`#48` Footnote `v1` (`0.8632`, **`+0.0294* [+0.0011, +0.0598]`** hyb; lexical **`+0.0930* [+0.0435, +0.1480]`** `0.7287 → 0.8216` at **4.76 ms** p50), **Grounded Docs `3.4.1`** GPU hybrid (`embeddinggemma-300M` RX 6800: `0.8151` raw / `0.8298` page-grouped, **`+0.0775* [+0.0258, +0.1345]`** raw / **`+0.0628* [+0.0119, +0.1183]`** grouped; same-text grouped `0.8828` vs `0.8298`, **`+0.0530* [+0.0019, +0.1093]`**; lexical `0.8216` vs GD FTS `0.6142`, **`+0.2074* [+0.1232, +0.2917]`**), and **Context7** (`/api/v2/context`: `0.7348` raw / `0.7479` grouped, **`+0.1579* [+0.0834, +0.2354]`** raw / **`+0.1447* [+0.0714, +0.2216]`** grouped). Total crawl time **`13.22 s`** (`+ 92.78 s` CPU embed) vs Grounded Docs **`475.09 s`** (**`35.9×`** faster crawl). | 2026-11-26 | Three EN `< 200`-page static sites, one run per engine, author-written blind set (now **spent**); latency compares warm resident CPU `serve --mcp` against per-CLI `npx` (`2,036.49 ms` p50) and remote HTTPS REST (`888.92 ms` p50). Full tables & receipts in [`docs/adr/0009-docs-search-url-slugs-and-sealed-final.md`](docs/adr/0009-docs-search-url-slugs-and-sealed-final.md). |
| **LIB-45** French & bilingual lexical analysis (#79, ADR 0005) | `C` | Pre-registered 4-arm A/B on `#681` `SubwordTokenizer` (`bekko-a8m` + `gte-small`, paired bootstrap 10,000 resamples): **adopted `footnote_subword_v2`** (strict 13-prefix French elision stripping + `en_stem`) — **Alloprof FR** (`n = 2,316`) lexical **0.3261 → 0.3442** (`+0.0181`, 95% CI `[+0.0137, +0.0226]`), hybrid **0.4741 → 0.4824** (`+0.0083`, `[+0.0049, +0.0118]`; unseen heldout `n = 1,624` `+0.0193` lex / `+0.0089` hyb); **Syntec FR** (`n = 100`) `+0.0056` lex / `+0.0007` hyb; **mix-fr-en** (`n = 3,039`) lexical **0.3454 → 0.3578** (`+0.0124`, `[+0.0087, +0.0159]`), hybrid **0.4851 → 0.4890** (`+0.0039`, `[+0.0013, +0.0065]`); **SciFact EN** (`0.0000` lex / `0.0000` hyb), **NFCorpus EN** (`+0.00001` lex / `0.0000` hyb), **`#681` identifiers** (`n = 20`: `0.9250` R@10 / `0.8300` lex & `0.8583` hyb MRR@10, `0/0` W/L), **docs prose** (`pydantic` + `pytest`, `n = 40`: `0.8417` / `0.5394` lex & `0.9542` / `0.7146` hyb, `0/0` W/L), and **`memory-hook-prompts`** (`19` true / `1` miss / `12` false hook; `0.950` `any@1` / `1.000` `any@4` / `0.9667` `MRR@4` hyb) all bit-exact; Tantivy disk **−1.3%** (Alloprof), **−0.5%** (mix), **−0.23%** (`rust-std`), **−0.02%** (`pyo3`), and lex p50 **−5.7% to −11.9%**. **Rejected Snowball FR dual-stem arms:** 1-field prefixed dual (`+23.7–40.2%` disk, `+85.9–150.8%` build, significant SciFact hybrid regression `−0.0060`, `[−0.0114, −0.0010]`) and 2-field routed (`+83.9–104.5%` disk, `+84.4–163.7%` build, lower Alloprof/mix nDCG@10 than elision+`en_stem`). | 2026-11-25 | Full 4-arm tables and `#681` identifier/prose/hook regression receipts in [`docs/adr/0005-bilingual-lexical-stemming.md`](docs/adr/0005-bilingual-lexical-stemming.md). |
| **LIB-46** Native dynamic PDF extraction (#109, ADR 0004) | `C` | Dynamic `pdfium-render 0.9.6` (`native-pdfium-v1;chunker-v2`) with refined `< 80` chars / `>= 25%` image-area OCR escalation and transparent `tools/extract.py` fallback: controlled digital fixtures (`text-layer.pdf`, French diacritics, `/Rotate 90` + Form XObject, digital + `< 25%` logo) extract in **0.529–0.707 ms** p50 vs **149.3–157.1 ms** Python subprocess (**212×–282×** faster, `0` `U+FFFD`, `0` Python spawns), encrypted/malformed fail closed in **0.001–0.008 ms** (`0` panics), 23-char watermarked scans escalate cleanly (`ocr_used=True`), and stripped release `footnote.exe` grows by **+376,320 B (+367.5 KiB, +0.79%)** (`47,519,744 → 47,896,064 B`, `5.5×` under `+2 MB` gate). | 2026-11-25 | Controlled synthetic fixtures on Windows 11 (`FOOTNOTE_RUN_BENCHES=1`, `--release`); requires runtime `pdfium` shared library (`.venv/pypdfium2_raw`, `<state>/modules/pdfium/`, `FOOTNOTE_PDFIUM_PATH`, or system path), else transparently falls back to `tools/extract.py`. |

---

## 2. Memory (`M1`, `M6`, `MEM-24`, `MEM-25`, `MEM-28`, `MEM-29`, `MEM-30`, `MEM-31`)

| Claim | Grade | Verified measurement | Date | Caveat / Scope |
|---|---|---|---|---|
| **M1** LongMemEval-S (500 questions) | `C` | Shipped binary, 25 Nov 2026 post-#681 (`a6d80ea`, **kept**): `any@5` **0.978**, `all@5` **0.910**, `any@10` **0.992**, `all@10` **0.970**, `nDCG@10` **0.941** (`0.940953`). Baseline 14 Nov (`MEM-01`): `0.978` / `0.908` / `0.992` / `0.970` / `0.939` vs `ICM` keyword-only `0.952` / `0.820` / `0.875`. | 2026-11-25 | Earlier 12 Nov figures (`0.966` / `0.970` on 470 questions, `MEM-02`) are **SUPERSEDED** and must never be quoted. |
| **M6** vs ICM published hybrid | `C` | Against ICM's own published hybrid run (multilingual E5-large): Footnote better on `all@10` and `nDCG@10`; tied on `any@5`, `all@5`, and `any@10`. | 2026-11-14 | Vendor-published run on different hardware and software: always attribute it as ICM's published run. |
| **MEM-24** Activation & priors (#667) | `C` | Soft tag boosts, bi-temporal decay, locked/error-fix priors (`+All(0.35)`): zero regression on `memory-hook-prompts` (`any@1` **0.950**, `any@4` **1.000**, `MRR@4` **0.9667**); on 10-query synthetic activation suite, `any@1` **0.500 → 0.700**, `MRR@3` **0.7500 → 0.8500** (`any@3` **1.000**). | 2026-11-24 | Synthetic 10-query activation suite + 20-prompt `memory-hook-prompts` regression set (60 memories). |
| **MEM-25** Associative 1-hop PPR (#668) | `C` | 1-hop Personalized PageRank (`alpha = 0.35`) + batch SQLite hydration: zero regression on `memory-hook-prompts` (`0.950` / `1.000` / `0.9667`); 4-cluster synthetic multi-decision suite `all@4` **0.000 → 1.000**, `rec@4` **0.667 → 1.000** (`MRR@4` **1.0000**); latency overhead on 210-memory DB **+1.58 ms** (`1.639 ms → 3.222 ms` p50, p95 `10.960 ms`). | 2026-11-25 | Synthetic 4-cluster multi-decision suite; latency measured in lexical mode (50 warmup + 200 timed calls). |
| **MEM-28** Startup & tool-moment hooks (#513) | `C` | Compact startup **810 bytes** (3 records, 0 unrelated preferences; down from 3,926 B / 12 records); follow-up recall surfaces all 3 decision analogues (`#268`, `#217`, `#228`); tool-moment hooks inject **295 B** (file edit), **195 B** (failed command), **215 B** (issue create), **0 B** on misses/repeats, **0** `personal` leaks. | 2026-11-25 | Deterministic replay fixtures on isolated databases. |
| **MEM-29** Auto-anchoring backfill (#512) | `C` | On an isolated read-only copy of local `memory.db` (375 active memories), `backfill_anchors()` raised anchored memories from **48 (12.8%)** to **163 (43.5%, +115)** and `memory_anchors` rows from **139** to **442 (+303**: 262 path, 161 issue/PR `#NNN`, 19 symbol), with **0** rows added on idempotent re-run. | 2026-11-25 | Single real-world database snapshot (`n = 375` active memories). |
| **MEM-30** Joined MCP lookup (#512) | `C` | One `footnote_recall(query: "crates/code/src/lib.rs", all: true, project: "footnote", limit: 5)` call returned **10,213 bytes**: 5 memory hits, 5 library hits, 5 code symbol hits, 1 code-map block (`crates/code`), and 5 unified ranked results with bidirectional cross-links. | 2026-11-25 | Single isolated snapshot check; measures payload structure and cross-linking. |
| **MEM-31** FR & FR/EN code-switching memory recall baseline (#81) | `C` | Frozen 150-query set (`bench/datasets/fr_en_memory_eval_v1.json`, SHA-256 `e6a67f4948d3…`, 130 memories: 112 active, 6 superseded, 12 cross-project distractors; 120 answerable + 30 abstention negatives) on shipped `--release` resident MCP (`footnote_memory_recall`, 2-pass deterministic): **Hybrid (`bekko-a8m` + `gte-small`)** `any@1` **0.7917** (**+97.9%** vs lexical), `any@5` **0.9250** (**+23.3%**), `all@5` **0.8250** (**+33.8%**), `any@10` **0.9417**, `all@10` **0.8667**, `nDCG@10` **0.8433** (**+43.7%**), `MRR@10` **0.8460**, p50 **13.68 ms** (p95 **15.57 ms**); slices: `fr_en_code_switch` (`n=45`) `any@5` **1.0000** / `nDCG@10` **0.9746**, `fr_pure` (`n=30`) `0.9667` / `0.9546`, `fr_en_multi_hop` (`n=20`) `any@5` **0.9500** / `all@5` **0.6500** / `nDCG@10` **0.8231**, `fr_cross_lingual_en_mem` (`n=25`) `any@1` **0.1600** / `any@5` **0.7200** / `nDCG@10` **0.4895**. **Lexical-only (Tantivy `en_stem` OR)**: `any@1` **0.4000**, `any@5` **0.7500**, `all@5` **0.6167**, `nDCG@10` **0.5867**, p50 **3.79 ms** (p95 **4.29 ms**); `fr_pure` `nDCG@10` **0.5892**, `fr_cross_lingual_en_mem` `any@1` **0.0000** / `nDCG@10` **0.2098**. **Safety & abstention**: **0 / 150** scope leaks and **0 / 150** superseded leaks in both modes; unthresholded `abstain_raw` **0.0000**; hybrid `top1_cosine` AUROC **0.9136** (`top1_score` **0.8858**), operating points `cos >= 0.60` (**40.0%** abstain, **0.9250** gated `any@5`) and `cos >= 0.65` (**86.7%** abstain, **13.3%** FTR, **0.8750** gated `any@5`). | 2026-11-25 | Author-curated, source-grounded FR & FR/EN developer evaluation set (150 queries); isolates bilingual lexical/cross-lingual recall and abstention headroom for future multilingual memory work. |

---

## 3. Code Graph (`C1`–`C6`, `COD-12`)

| Claim | Grade | Verified measurement | Date | Caveat / Scope |
|---|---|---|---|---|
| **C1** Rust conflict rate | `C` | **28 of 7,707** held-out links conflict with the compiler (**0.4%**). 15 projects, `rust-analyzer` SCIP as ground truth. | 2026-11-18 | Recall is **0.04 to 0.20** per project; independent no-edge review remains open. |
| **C2** TypeScript & Python conflict rate | `C` | **6 of 13,449** held-out comparable links conflict with the compiler (**0.04%**). | 2026-11-18 | "Conflict rate" (`C2`) and "analyzed precision" (`C6`) are distinct metrics — always name which one is quoted. |
| **C3** Java precision & recall | `C` | Precision **1.00**, recall **0.70 to 0.85** (`gson`, `jsoup`, `commons-lang`), `javac` as ground truth. | 2026-11-19 | Three projects only. |
| **C4** Rust head-to-head | `C` | One Rust repository (without tests): Footnote **0.98 precision / 0.50 recall** vs CodeGraph 1.6.3 **0.88 / 0.55** vs `codebase-memory-mcp` 0.12.1 **0.61 / 0.41**. | 2026-11-17 | **Heavy caveat:** `n = 1`, the repository the rules were tuned on. Never claim "most accurate". |
| **C6** Analyzed precision & recall | `C` | Default tier: TypeScript precision **0.934** / recall **0.581**; Python precision **0.865** / recall **0.455**. Follow-up `field_type` rule (`COD-12`, 6 fixtures, 24 Nov 2026): Python precision `0.864 → 0.865`, recall `0.460 → 0.466` (`+54` links, `0` errors); TypeScript precision `0.938 → 0.937`, recall `0.609 → 0.622` (`+80` links, `0` conflicts). | 2026-11-19 / 2026-11-24 | Label explicitly as analyzed precision and recall, not conflict rate (`C2`). |

---

## 4. Lean & Skill Routing (`T1`, `T8`, `LEAN-18`, `LEAN-B`, `LEAN-C1`, `HOOK-BUDGET`, `MCP-61`)

| Claim | Grade | Verified measurement | Date | Caveat / Scope |
|---|---|---|---|---|
| **T8** Lean D (`footnote run`) | `C` | **100.0% failure-marker recall (99 of 99)** across 6 shipped command families, 13 cases; bytes saved **22.5%** (`search`) to **88.8%** (`cargo-test`), **0** bloat, **0** credential leaks. | 2026-11-20 | 13 cases; pre-registered gate against RTK 1.2.0, not a broad field test. |
| **T1** Lean B output rules | `C` | Output tokens **20 to 34% lower**, runs **15 to 22% faster**, total tokens **0 to 7% lower** (`claude-opus-5-5`, low reasoning, ladder L1 and L2, 6 runs per arm, list price $3.70). | 2026-11-20 | Small pilot; Opus, not Haiku; rules are opt-in and off by default. |
| **LEAN-B** 7-arm rule & prose benchmark (#45) | `C` | 7-arm `claude-haiku-5-5` single-turn benchmark (6 tasks × 3 runs = 18/arm, 126 calls, `$0.0894` spend): **`lean_b_lite`** **$0.000803** / accepted (**−237.4** output tok `[−442.2, −32.6]` vs Control **$0.000867**; Ponytail **$0.000871**; Caveman **$0.001058** with **50.0%** acceptance) and **`lean_b_off` / `lite` / `full`** hit **6/6 (100%)** on durable-prose exclusions; `lean_b_full` was **$0.000903** / accepted and paired cost 95% CIs vs Control and Ponytail crossed zero, so **`memory.lean_rules` stays `false` (opt-in)** with `memory.lean_prose = "full"`. | 2026-11-25 | Single model (`claude-haiku-5-5`), single-turn harness; full multi-turn/multi-model report in [`docs/LEAN-B-BENCHMARK.md`](docs/LEAN-B-BENCHMARK.md). |
| **HOOK-BUDGET** Unified hook + MCP turn budget & shared shown-log (#60, #242) | `C` | Deterministic replay of 154k-token session (`TurnAllocator` + push-or-pull + parent-process/daemon-HMAC shared shown-log): `SessionStart` drops from **6,267 B → 2,688 B** (**−57.1%**, cap `3,400 B`), prompt turns hold **982 B** (Turn 1) and **734 B** (Turn 2) strictly under `1,200 B`, hook↔MCP duplicate full deliveries drop to **0** (**−100%**), and identical sessions remain **byte-identical**. | 2026-11-25 | Replay fixture modeled on #60; design, thresholds, and replay measurements in [`docs/HOOK-MCP-BUDGET.md`](docs/HOOK-MCP-BUDGET.md). |
| **MCP-61** MCP tool surface & `#512` backfill (#61, #512) | `S` / `C` | **`Decision: KEEP`** 8-tool MCP surface (**3,979 B** `tools/list`, `1,021 B` under `5,000 B` cap vs 4-tool **3,425 B**, `−554 B` / `0` discovery round trips saved on common coding loops); `#512` backfill on isolated 422-memory snapshot raises anchored coverage from **89 (21.1%) → 206 (48.8%, +117)** with **61/61** repo paths and **110/110** `#NNN` issues anchored (`0` changes on pass 2). | 2026-11-25 | Live multi-model tool-choice accuracy unmeasured (`S` schema/determinism, `C` single-snapshot backfill); details in [`bench/MCP-TOOLS.md`](bench/MCP-TOOLS.md). |
| **LEAN-18** Skill suggestions (#278, #469) | `C` | Held-out 60-prompt set at 100 skills: `extract_task_query` alone raises right suggestions from **44.4% (16/36)** to **88.9% (32/36)**; `dense_cosine >= 0.65` meaning gate alone reaches **83.3% (30/36)**; both combined reach **94.4% (34/36)**, with wrong suggestions at **2.8% (1/36, ≤ 4%)** and plain-prompt suggestions at **0.0% (0/24, ≤ 7%)** in every arm. | 2026-11-25 | 100-skill corpus (seed `0`) with 60 held-out prompts (36 target, 24 plain). |
| **LEAN-C1** Graph-first reads (#46) | `C` | Paired 8-task pre-edit suite (Rust, TypeScript, Python + unindexed TOML control, tree-sitter index): read+search bytes **112,422 → 7,250 (−93.6%)**, estimated tokens **28,109 → 1,815 (−93.5%)**, turns before first edit **27 → 10 (−63.0%)**, task success **8/8 vs 8/8** (exact answer parity; unindexed control adds 1 fallback probe turn and falls back cleanly to normal Read). | 2026-11-25 | Deterministic 8-task multi-language paired fixture (`tests/lean_graph_reads.rs`), not a live multi-model LLM trial. |
| **Skill edit cost** (#456) | `C` | Opt-in `memory.skill_rewrite`: each triggered edit request adds ~1 extra agent turn (~3× context in prompt-cache reads plus ~2k written and ~1k output tokens, roughly 1/3 session context as fresh input). | 2026-11-21 | Measured on two live Sonnet sessions; opt-in and off by default. |

---

## 5. Runtime Footprint & Latency (`INF-21`, `INF-22`, `INF-23`, `INF-26`, `INF-29`, `INF-30`, `INF-31`, `INF-32`, `INF-33`)

| Claim | Grade | Verified measurement | Date | Caveat / Scope |
|---|---|---|---|---|
| **INF-21** Multi-corpus `footnote_recall(all: true)` (#670) | `C` | 24 corpora, no live fetch: warm latency **363 ms → 100 ms** at `limit: 5` (**71 KB → 4.2 KB**); at `limit: 20`, **refused (> 256 KB) → 134 ms and 16 KB**; warm single-DB (`python`, 9.8k chunks) **17 ms → 11 ms**; after `unload()`, held RAM **137 MB → 26 MB**; **30 of 30** answer parity across 6 DBs × 5 queries. | 2026-11-24 | Offline (`FOOTNOTE_NO_LIVE_FETCH=1`), one machine, one run per arm; cold model load (~2.3–2.5 s) unchanged. |
| **INF-22** Windows hook latency (#671) | `C` | Pure-Rust `.git`/worktree reader + single-RPC anchor recall + pipelined daemon handshake (Windows 11, 30 warm iterations): `UserPromptSubmit` (`hook.recall`) **p50 16.41 ms** (p95 **17.42 ms**) standard repo / **p50 16.66 ms** (p95 **17.54 ms**) worktree; `SessionStart` (`hook.context`) **p50 19.34 ms** (p95 **20.24 ms**) standard repo / **p50 19.55 ms** (p95 **22.21 ms**) worktree; **0 `git.exe` spawns**. | 2026-11-24 | Isolated temp DB/repo/daemon on Windows 11; prior live `metrics.jsonl` baseline was p50 52.7 ms (`hook.recall`) / 60.4 ms (`hook.context`). |
| **INF-23** Lock-free zero-work rebuild (#669) | `C` | Clean DB (100 chunks, 50 records, `minilm` ONNX): `semantic::needs_rebuild` completes in **0.647 ms** median (0.889 ms max) with **0** SQLite write locks; zero-work `semantic::rebuild` acquires **0** write locks; 1–2 `"passage"` texts after `"query"` reuse the 2-thread `query` ONNX session without allocating `bulk`. | 2026-11-24 | Unit/integration benchmark on a 100-chunk clean database. |
| **INF-26** AVX2 `dot_i8` scan (#424) | `S` | Runtime-dispatched AVX2 `dot_i8` under `opt-level = "z"` (`N = 50,000`, 15 alternating rounds after 2 warmup): `Dense::scan` median **5.845 ms → 2.100 ms (2.78×)** at `dim = 384` and **10.663 ms → 3.205 ms (3.33×)** at `dim = 768` (microbenchmark `dot_i8`: **5.59×** / **5.30×**), with bit-exact `i32` parity. | 2026-11-25 | x86_64 CPUs with AVX2; non-AVX2 / non-x86_64 targets fall back to exact scalar `dot_i8`. |
| **INF-29** Launcher tray RAM & reopen (#516) | `C` | `footnote-launcher.exe --tray` uses **11.43 MB** working set (**2.08 MB** private, **0** `msedgewebview2.exe`; **12.78 MB** detached steady state) vs **306.18 MB** (**297.31 MB** private, **6** `msedgewebview2.exe`) before #719 (**−96.3%**). Close-to-tray drops working set from **388.10 MB** median (5 WebView2) to **27.42 MB** median (max **27.48 MB**, **6.98 MB** private, **0** WebView2). Reopen-to-first-paint: **265.0 ms** median (**p95 267.4 ms**, range **255–268 ms**, 5 measured rounds after 298 ms warmup). | 2026-11-25 | Windows 11 Pro, release build with `--features custom-protocol`. |
| **INF-30** Parallel `Dense::scan` & ARM64 NEON `dot_i8` (#743) | `S` | Zero-copy `DenseMeta::Matrix(Arc<Matrix>)` + `std::thread::scope` gated at `PARALLEL_SCAN_THRESHOLD = 65_536` (`max_threads = 16`): at `N = 250,000`, median latency drops from **8.158 ms → 3.661 ms (2.23×)** at `dim = 384` and **12.883 ms → 4.945 ms (2.61×)** at `dim = 768` with zero regression at `N <= 50,000` (`1.131 ms` at 384d) and bit-exact parity; baseline AArch64 NEON `dot_i8` uses `vmull_s8` + `vpadalq_s16` + `vaddvq_s32`. | 2026-11-25 | `--release` (`opt-level = "z"`), 24 logical CPUs, 15 alternating rounds; `SCAN_LIMIT` remains `50,000` to preserve daemon RAM budget. |
| **INF-31** Vulkan GPU multi-chunk batching & CPU/GPU overlap (#76, **not adopted**) | `C` | AMD Radeon RX 6800 (`ggml-vulkan.dll`, `jina-v5-nano` Q8_0 EuroBERT, 512 Footnote-chunker markdown chunks, mean 283 tok, 3 alternating rounds): warm `seqs=1` baseline **83.79–85.04 chunks/s** (`166 MiB` VRAM; end-to-end `semantic::rebuild` **84.97 chunks/s**). Naive `seqs=4/8` regressed (**0.99× / 0.80×**, `220–340 MiB`) due to llama.cpp's `O(n_tokens²)` non-causal `self_kq_mask`. Capped `n_ubatch=1024` + length-sorted packing (`fa=auto`) reached **110.12 chunks/s (1.31×, `166 MiB`)**; adding 2 concurrent contexts + overlapped tokenization reached **123.25 chunks/s (1.45×, `216 MiB`)** vendor-neutral (only **1.20×** on Syntec, **1.07×** on 490-tok chunks; **2.19×** only on 85-tok short chunks; RDNA2-only `fa=off` barely touched **127.55 chunks/s, 1.50×, `256 MiB`**). CPU tokenization (**1.9%**) + SQLite `write_tx` (**1.4%**) leave `< 3.7%` overlap headroom (**1.02×** measured). Cosine parity passed (`min ≥ 0.999735` vs CPU, `0` `< 0.9995`) and Syntec `nDCG@10` stayed exact (**0.900911**). Production `GPU_TUNING` stays `seqs = 1`. | 2026-11-25 | Pre-registered `≥ 1.5×` gate not met without vendor-specific hacks; revisit only if upstream llama.cpp adds per-sequence non-causal encoder attention stream splitting (`[TAG_NO_CACHE_PAD]`). |
| **INF-32** Global content-addressed embedding cache (#77) | `C` | Bounded WAL SQLite cache (`<state>/embed-cache.db`, default `250k` entries / `256 MiB`, deterministic LRU, `(model_sha256, content_key)` isolation, `personal` scope & encrypted DB excluded): on isolated `N = 2,000` fixtures (`bench_global_embed_cache_77`, `--release`), batch put **16.30 ms** (`384d`) / **20.56 ms** (`768d`), batch lookup **33.34 ms** (`384d`) / **59.07 ms** (`768d`), 100%-overlap worktree `semantic::rebuild` **84.68 ms (23,620 chunks/s)** at `384d` and **75.50 ms (26,492 chunks/s)** at `768d` with **0** encoder sessions; simulated `44.2%` doc-upgrade overlap (`DOC-20` Sphinx reuse) cut re-embeds by **44.20%** (`884 / 2,000` cache hits; `2.68 MB` / `3.87 MB` on disk for `3,116` entries) with bit-identical vectors and search rankings. | 2026-11-25 | Isolated synthetic fixture (`N = 2,000`, `--release`); real-world wall-clock speedup scales directly with corpus overlap (`DOC-20`: 30.25% overall, up to 60.84% across Sphinx doc upgrades, ~100% across worktrees/re-crawls). |
| **INF-33** Pure-Rust BERT GEMM & Model2Vec evaluation (#52, **not adopted**) | `C` | **Pure-Rust BERT GEMM:** `candle 0.11.1` & `tract 0.23.10` match ORT `1.31` on f32 weights (`1.0000` tract, `0.99972` candle `bekko-a8m` min), fail parity on shipped int8 `gte-small` (`0.9876` / `0.9941`), and run **3.2–7.4× slower** at 12t indexing (`67×` slower for `tract` int8) and **1.7–4.9× slower** per query (`tract` harness binary `30.6 MiB` vs ORT `27.4 MiB`). **Model2Vec static lookup (`potion-base-2M/8M/32M`, `potion-multilingual-128M`):** pure-Rust `safetensors` + `tokenizers 0.23.2` hits **11,794–21,355 chunks/s** @12t (**443–803×** vs ORT shipped pair `26.6 chunks/s`) and **32.0–61.2 µs** query encode (`4.89 ms` ORT pair), deterministic (`det=OK`), `7.86–124.65 MiB` disk for `2M/8M/32M` (`506.38 MiB` disk / `994.7–1,590.4 MiB` WS for `128M`), yet **0/4 clear the quality gate**: dense collapses below Tantivy BM25 on all 4 corpora (`−0.045` to `−0.291`), best EN `potion-base-32M` hybrid ties BM25 on `SciFact` (`0.6950` vs `0.6843`) / `NFCorpus` (`0.3232` vs `0.3232`) while hurting `Alloprof` (`−0.0586*`), and `potion-multilingual-128M` regresses `NFCorpus` (`−0.0438*`) while blowing past the RAM cap. | 2026-11-26 | See [`docs/adr/0007-pure-rust-bert-and-model2vec.md`](docs/adr/0007-pure-rust-bert-and-model2vec.md); ONNX Runtime + shipped neural pair stay default alongside Tantivy instant keyword search (`L8`). |

---

## Do-Not-Quote List

- Ledger grade **N** claims: `L9`, `L10`, `L11`, `M3`, `M5`, `C5`, `T3`, `T6`, `T7`, and `L7` framed as "better".
- Any row marked `SUPERSEDED` (such as the 12 Nov 470-question LongMemEval-S numbers `0.966` / `0.970`) or `WORK IN PROGRESS`.

---

## Reproducing Public Claims

Build the release binary once:

```bash
cargo build --locked --release
```

Selected reproducible checks included in this repository:

```bash
# INF-26: AVX2 vs scalar dot_i8 and N=50,000 Dense::scan parity + timing
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_simd_dot_i8_424 -- --ignored --nocapture

# INF-33: Pure-Rust Model2Vec retrieval & throughput spike (#52, requires datasets + HF potion models)
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search --test model2vec_bench bench_model2vec_52 -- --ignored --nocapture

# LIB-45: French and bilingual lexical stemming pre-registered A/B (#79, requires datasets + local models)
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search --test bilingual_stemming_bench bench_preregistered_ab_79 -- --ignored --nocapture

# INF-32: Global content-addressed embedding cache throughput & doc-upgrade reuse
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_global_embed_cache_77 -- --ignored --nocapture

# MEM-25: 1-hop associative PPR ablation and latency overhead
cargo test --release --locked -p footnote-memory ablation_associative_ppr_eval -- --ignored --nocapture

# MEM-31: Frozen 150-query FR & FR/EN code-switching memory recall baseline (#81)
cargo test --locked --test fr_en_eval
python scripts/eval_fr_en_memory.py --mode both

# L1 / L2: Library test-split benchmark and paired bootstrap comparison (requires local models)
python bench/run.py syntec shipped-ensemble-mcp
python bench/run.py alloprof shipped-ensemble-mcp
python bench/compare.py <receipt-a.json> <receipt-b.json>

# LIB-46: Dynamic pdfium-render digital PDF extraction vs Python fallback (#109)
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-library bench_pdf_extraction -- --ignored --nocapture

# LEAN-B: Lean B rule invariants, exclusions, and TurnAllocator coexistence (#45)
cargo test --locked --test lean_b

# HOOK-BUDGET: Deterministic replay of unified TurnAllocator + shared shown-log (#60, #242)
cargo test --locked --bin footnote replay_154k_session_measures_budget_and_zero_repeats_deterministically -- --nocapture

# LEAN-C1: Paired graph-first vs bare Read/Grep pre-edit comparison (#46)
cargo test --locked --test lean_graph_reads paired_benchmark_graph_first_reads_reduces_tokens_and_turns -- --nocapture

# Core correctness & regression suite
cargo test --locked --workspace
```

All public benchmark claims live in this file; reproduction scripts and protocol rules sit in [`bench/README.md`](bench/README.md) and [`bench/DECISION.md`](bench/DECISION.md).
