# ADR 0009: Documentation URL-Slug Indexing and Sealed Final vs. Grounded Docs & Context7

Proposed 26 November 2026. Issue `#48` (migrated from pre-reset `#277`; parent `#84`), companion to [`bench/DECISION.md`](../../bench/DECISION.md) (`#48` rules) and [`BENCHMARKS.md`](../../BENCHMARKS.md) (`DOC-22`).

---

## Context

Earlier documentation evaluations established that Footnote trails or ties competitors on Sphinx/legacy HTML sets (`L7`: `0.768` vs Grounded Docs `0.721` `[−0.054, +0.155]` at `n = 40`; initial `59`-query set `0.564` vs `0.635` `[−0.203]` under an older pipeline). By 26 November 2026, four candidate optimization tracks had already been tested and resolved:

| Track | Prior decision | Where recorded |
|---|---|---|
| Cross-encoder rerankers (10 INT8 ONNX models) | **Rejected:** best English (`+0.0257`) hurt FR `-0.0282`, added `269 ms`–`6.2 s` query cost | [`ADR 0006`](0006-cross-encoder-reranker.md) |
| Documentation link & chrome stripping (`#634`/`#637`) | **Kept:** `-54.65%` chunks, `4.64×` faster embed, `Recall@10` `1.0000` (`DOC-18`) | `footnote-lab` (`DOCS-LINK-CLEANING-HYBRID-2026-11-25.md`) |
| Page aggregation (`MaxP + SumTop3` vs `MaxP`) | **Rejected:** `-0.0013` `nDCG@5`, missed `+0.015` gate (`DOC-19`) | `footnote-lab` (`DOCS-PAGE-AGGREGATION-2026-11-25.md`) |
| Additive `heading` (`0.1`) + `url` (`2.0`) BM25F | **Rejected:** regressed repo identifier `Recall@10` `-0.0250` and grew `rust-std` `.tantivy` `+53.3%` (`DOC-17`) | `footnote-lab` (`LEXICAL-BM25F-HEADING-2026-11-25.md`) |
| Dedicated larger GGUF docs model (`library.docs_models`) | **Deferred:** `0/5` models cleared held-out CI and CPU latency/RAM gates over shipped pair (`DOC-21`) | [`ADR 0008`](0008-docs-embedding-model.md) |

Issue `#48` targeted the remaining structural retrieval levers — led by **isolating the `url`-slug field alone without touching headings** — followed by a blind sealed comparison against both **Grounded Docs (`@arabold/docs-mcp-server@3.4.1`)** and **Context7 (`/api/v2/context`)**.

### Pre-registered adoption gates (`bench/DECISION.md`, `#48` Phase A)

1. **Dev quality (`n = 140` real `.pages` queries across 7 corpora, shipped `bekko-a8m` + `gte-small`):** Pooled hybrid `Δ nDCG@5 >= +0.010` with 10,000-resample paired bootstrap 95% CI strictly above zero (`ci_low > 0`), OR pooled lexical `Δ MRR@10 >= +0.030` (`ci_low > 0`) AND pooled hybrid `Δ nDCG@5 >= +0.005` without regressing any single corpus by `> 0.010` hybrid `nDCG@5`.
2. **Non-docs guards:** Repository identifier queries (`20` q) `Δ MRR@10 >= -0.005` and `Δ Recall@10 >= 0.000`; memory hook & hybrid `memory-recall` (`40` prompts on `orchard-api`) bit-exact (`0.0000`).
3. **Disk & latency:** `.tantivy` folder growth `< 25%` on **both** `docsrs-pyo3` and `rust-std`; warm CPU latency delta `<= +10%` (or `<= +2 ms`).

---

## Phase A: Dev A/B Evaluation (`n = 140`)

Evaluated on Windows 11 with isolated temp databases rebuilt from 7 crawled `.pages` corpora (`60` held-out: `duckdb 1.5`, `ruff 0.17`, `vitest 5.1.1`; `80` established: `pydantic 2.14`, `pytest 9`, `python 3.13`, `docsrs-numpy 0.22.1`, `20` queries each, `0` qrel URL misses), persistent `serve --mcp` (`limit = 10`, `per_source = 1`), and 10,000-resample paired bootstrap (`seed = 20261126`). Note: `bench/DECISION.md` initially noted `25` queries for `docsrs-numpy` (`145` total); the actual JSON dataset holds `20` entries (`140` total).

### Lever A: Tantivy `url` slug field (`crates/search/src/lexical.rs`, `SCHEMA_VERSION = 2`)

Adds a `url` text field (`IndexRecordOption::Basic`, doc IDs only without positions) populated from `<dir>/urls.json` beside crawled Markdown (`sources`-aware indexing; `repo.db` and `memory.db` leave `url` empty). URL path segments are tokenized with `footnote_subword_v2` after stripping scheme, host, query/fragment, `.html`/`.htm`/`.md`/`.txt`, and trailing `index`.

| Arm | Overall `nDCG@5` (`Δ`, 95% CI, `W/L/T`) | Held-out (`n = 60`) | Established (`n = 80`) | `MRR@10` | `Recall@10` |
|---|---|---:|---:|---:|---:|
| **`base_lex`** (BM25 baseline) | `0.6444` (ref) | `0.6614` | `0.6316` | `0.6517` | `0.8976` |
| `url-0.5_lex` | `0.7171` (`+0.0728* [+0.0418, +0.1044]`, `46/11/83`) | `0.6943` | `0.7343` | `0.7319` | `0.9250` |
| **`url-1.0_lex`** | **`0.7314`** (`+0.0871* [+0.0431, +0.1300]`, `54/24/62`) | **`0.6976`** | **`0.7568`** | **`0.7582`** | **`0.9286`** |
| `url-1.5_lex` | `0.7094` (`+0.0650* [+0.0171, +0.1117]`, `50/35/55`) | `0.6723` | `0.7372` | `0.7328` | `0.9155` |
| `url-2.0_lex` | `0.6768` (`+0.0325 [−0.0222, +0.0867]`, `49/43/48`) | `0.6401` | `0.7044` | `0.6935` | `0.9036` |
| **`base_hyb`** (`ALPHA = 0.55`) | `0.7599` (ref) | `0.7481` | `0.7687` | `0.7797` | `0.9536` |
| `url-0.5_hyb` | `0.7654` (`+0.0055 [−0.0044, +0.0148]`, `19/8/113`) | `0.7427` | `0.7824` | `0.7839` | `0.9536` |
| **`url-1.0_hyb` (adopted)** | **`0.7848`** (`+0.0249* [+0.0042, +0.0460]`, `29/12/99`) | `0.7473` | **`0.8129`** | **`0.8074`** | `0.9464` |
| `url-1.5_hyb` | `0.7721` (`+0.0122 [−0.0133, +0.0383]`, `32/21/87`) | `0.7277` | `0.8053` | `0.7973` | `0.9500` |
| `url-2.0_hyb` | `0.7595` (`−0.0004 [−0.0292, +0.0280]`, `35/31/74`) | `0.7152` | `0.7926` | `0.7854` | `0.9500` |

Per-corpus hybrid `nDCG@5` (`base_hyb -> url-1.0_hyb`): `pydantic` `0.6794 -> 0.7383` (`+0.0589`), `pytest` `0.7824 -> 0.8254` (`+0.0430`), `python` `0.8078 -> 0.8356` (`+0.0278`), `docsrs-numpy` `0.8054 -> 0.8523` (`+0.0469`), `ruff` `0.8152 -> 0.8318` (`+0.0166`), `vitest` `0.7779 -> 0.7764` (`-0.0015`), `duckdb` `0.6512 -> 0.6337` (`-0.0175`; top-level `url-1.0_hyb` clear of per-corpus gate only applies to the secondary `lex MRR +0.030 & hyb +0.005` branch, while `url-1.0_hyb` cleared the primary `+0.010` pooled hybrid gate directly).

### Non-docs, disk & latency hard guards (`url-1.0` candidate)

| Guard | Baseline (`v1`) | Candidate (`v2`, `url = 1.0`) | Delta / Verdict |
|---|---:|---:|---|
| `.tantivy` disk (`rust-std` fresh build) | `6,708,253 B` | `7,230,110 B` | **`+7.78%`** (`+521,857 B < 25%` gate; **PASS**) |
| `.tantivy` disk (`docsrs-pyo3` fresh build) | `2,495,509 B` | `2,731,178 B` | **`+9.44%`** (`+235,669 B < 25%` gate; **PASS**) |
| `rust-std` warm lexical CPU (`15` q, `p50 / p95`) | `16.28 / 30.78 ms` | `11.46 / 31.07 ms` | `-4.82 / +0.29 ms` (`<= +2 ms` gate; **PASS**) |
| `duckdb` warm hybrid CPU (`p50 / p95`, `base` vs `url-1.5`) | `15.13 / 16.79 ms` | `14.66 / 16.33 ms` | `-0.47 / -0.46 ms` (**PASS**) |
| Code identifiers (`20` q, lexical) | `0.9250` R@10 / `0.8300` MRR@10 | `0.9250` / `0.8300` | **`bit_exact: true`** (**PASS**) |
| Code identifiers (`20` q, hybrid) | `0.9250` R@10 / `0.8583` MRR@10 | `0.9250` / `0.8583` | **`bit_exact: true`** (**PASS**) |
| Memory hooks (`orchard-api` `20+20` + hybrid `memory-recall`) | `19` true / `1` miss / `12` false | `19` / `1` / `12` | **`bit_exact: true`** both hook & recall (**PASS**) |

### Rejected dev levers (`Phase A`)

| Lever | Result (`nDCG@5 Δ`, 95% CI, `W/L/T`) | Verdict |
|---|---|---|
| **Lever B:** Sphinx `"¶"` / `"#"` link stripping (`crates/library/src/clean.rs`, `40` Sphinx q) | Lex `0.6673` (`−0.0092 [−0.0277, 0.0000]`, `0/1/39`); hyb `0.7843` (`−0.0108 [−0.0312, 0.0000]`, `0/2/38`); `pilcrow+url-1.0_hyb` `0.8121` (worse than `url-1.0_hyb` `0.8305` alone) | **Rejected** |
| **Lever C (`+lib`):** Prepend library name when absent (`n = 140`, hybrid) | `0.7399` (`−0.0200 [−0.0473, +0.0063]`, `18/26/96`, `Recall@10 −0.0417*`) | **Rejected** |
| **Lever C (`-lib`):** Strip redundant library token (`n = 140`, hybrid) | `0.7622` (`+0.0023 [−0.0023, +0.0071]`, `5/2/133`); `+0.0010` marginal on top of `url-1.0` (`MRR@10` slightly lower `0.8038` vs `0.8074`) | **Rejected** |
| **Lever D (`ALPHA`):** Sweep `0.45 / 0.50 / 0.60` vs shipped `0.55` | `0.45` `−0.0121`, `0.50` `−0.0071`; `0.60` alone `+0.0066* [+0.0008, +0.0143]` misses `+0.010` gate, and `url-1.0 + 0.60` (`0.7835`) trails `url-1.0 + 0.55` (`0.7848`) | **Rejected** (keep `ALPHA = 0.55`) |

---

## Phase B: Blind Sealed Final vs. Grounded Docs `3.4.1` and Context7 (`n = 60`)

Committed commit `7a8b71c` (production code) and `54e0697` (`bench/DECISION.md` frozen manifest) **before** contacting or searching any system on the three unseen sealed libraries (`max_pages = 200`, Grounded Docs exclude `/llms-[a-z]+\.txt$/`, alternating order `uv=fn, typer=gd, ratatui=fn`, per-host cool-down `>= 300 s`, Context7 queried via `/api/v2/context`).

- **Frozen artifact digests (SHA-256):**
  - `dataset.json` (`60` q: `uv` 20, `typer` 20, `ratatui` 20; `34` `api-lookup`, `12` `conceptual`, `8` `troubleshooting`, `6` `comparison`): `e06604691c6cd8c5af54fe3bea91c3e060cd9edf6787d3caf8908d208ee4afa3`
  - `recipe.json`: `e8a102acbf421f8ddfb866ac634ded14c3550c903102c9517c4b2d6399df45e6`
  - Frozen `fn_v2` binary (`7a8b71c`, `opt-level = "z"`): `44cc4e223b88c55d04828965aab79cc2028914093443a4ef57f6bf252c31af64`
  - Pre-`#48` `fn_v1` binary: `847369cd1c59b9f958e006a28e182ff2b0ecfd72a5555c8710c603dac0a4d7db`
- **Coverage, determinism, & runtime hygiene:** `20/20` primary gold URLs crawled on every library by both Footnote and Grounded Docs (`84/84` `uv`, `76/74` `typer`, `161/161` `ratatui` normalized unique URLs; all gold hits `29/29, 27/27, 26/26` Footnote vs `29/29, 26/27, 26/26` Grounded Docs). Cool-down waited `255.4 s` before `uv` Round 2 (`typer` & `ratatui` exceeded `300 s` naturally between rounds). `fn_v2_hyb` and `fn_v2_lex` showed **`0`** rank diffs across two full passes; Context7 returned **`0`** empty responses (`102/200` anonymous quota remaining after query `60`).

### Crawl, index, and query speed

| System | Crawl (`uv` / `typer` / `ratatui`) | Index + Embed (`uv` / `typer` / `ratatui`) | Query `p50 / p95` (`ms`) | Transport / Compute |
|---|---|---|---|---|
| **`Footnote v2` (hybrid)** | **`4.00 / 3.25 / 5.97 s`** (**`13.22 s`** total) | `39.96 / 23.93 / 28.89 s` (**`92.78 s`** total CPU) | **`14.06 / 15.79`** | Warm resident `serve --mcp`, CPU int8/fp32 ONNX (`bekko-a8m + gte-small`) |
| **`Footnote v2` (lexical)** | same (`13.22 s`) | `0.56 / 0.49 / 0.53 s` (`1.58 s` total) | **`4.76 / 7.71`** | Warm resident `serve --mcp`, Tantivy BM25 |
| **`Context7`** (`/api/v2/context`) | hosted | hosted | `888.92 / 2,278.28` | Remote HTTPS REST API (`type=json`) |
| **`Grounded Docs 3.4.1` (hybrid)** | `101.54 / 38.58 / 334.97 s` (`475.09 s` total) | included in scrape (`llama-server` GPU) | `2,036.49 / 2,103.77` | Per-query CLI `npx search --output json` + `embeddinggemma-300M` RX 6800 Vulkan |
| **`Grounded Docs 3.4.1` (FTS)** | same (`475.09 s`) | included in scrape | `2,019.12 / 2,084.93` | Per-query CLI `npx search --output json` (full-text only) |

### Sealed retrieval quality (`n = 60`, dual views)

| System | `as-returned nDCG@5` | `grouped nDCG@5` | `MRR@5` (raw / grp) | `Recall@5` (raw / grp) | `Recall@10` | `Hit@3` (raw / grp) | Per-lib `nDCG@5` (`uv` / `typer` / `ratatui`, grp) |
|---|---:|---:|---:|---:|---:|---:|---|
| **`fn_v2_hyb`** (own, `#48`) | **`0.8926`** | **`0.8926`** | **`0.9222` / `0.9222`** | **`0.9083` / `0.9083`** | **`0.9667`** | **`1.0000` / `1.0000`** | `0.8104` / **`0.9362`** / **`0.9313`** |
| `fn_v2_sametext_hyb` (GD export) | `0.8614` | `0.8828` | `0.9042` / `0.9153` | `0.8667` / `0.9000` | `0.9167` | `0.9667` / `0.9833` | **`0.8117`** / `0.9238` / `0.9128` |
| `fn_v1_hyb` (own, pre-`#48`) | `0.8632` | `0.8632` | `0.8861` / `0.8861` | `0.8917` / `0.8917` | `0.9583` | `1.0000` / `1.0000` | `0.8093` / `0.8930` / `0.8874` |
| **`gd_hyb`** (`3.4.1` GPU) | `0.8151` | `0.8298` | `0.8625` / `0.8694` | `0.8083` / `0.8333` | `0.8333` | `0.9500` / `0.9667` | `0.7257` / `0.8734` / `0.8904` |
| **`c7`** (Context7 `/api/v2/context`) | `0.7348` | `0.7479` | `0.7792` / `0.7917` | `0.7500` / `0.7500` | `0.7500` | `0.9167` / `0.9333` | `0.7798` / `0.7955` / `0.6686` |
| `fn_v2_lex` (`#48` keyword) | `0.8216` | `0.8216` | `0.8528` / `0.8528` | `0.8917` / `0.8917` | `0.9500` | `0.9833` / `0.9833` | `0.7734` / `0.8216` / `0.8699` |
| `fn_v1_lex` (pre-`#48` keyword) | `0.7287` | `0.7287` | `0.7233` / `0.7233` | `0.8333` / `0.8333` | `0.8917` | `0.9000` / `0.9000` | `0.6498` / `0.7774` / `0.7587` |
| `gd_fts` (full-text only) | `0.6142` | `0.6340` | `0.6497` / `0.6672` | `0.6917` / `0.7083` | `0.7500` | `0.7667` / `0.8167` | `0.4569` / `0.7280` / `0.7170` |

### Paired bootstrap comparisons (`n = 60`, `10,000` resamples, `95% CI`, `seed = 20261126`)

| Comparison | `Δ nDCG@5` | `95% CI` | `W / L / T` | `Δ MRR@5` | `Δ Recall@5` |
|---|---:|---|---:|---:|---:|
| **`fn_v2_hyb − gd_hyb` (as-returned)** | **`+0.0775*`** | `[+0.0258, +0.1345]` | `22 / 7 / 31` | `+0.0597` (`[−0.0028, +0.1278]`) | **`+0.1000*`** (`[+0.0417, +0.1667]`) |
| **`fn_v2_hyb − gd_hyb` (page-grouped)** | **`+0.0628*`** | `[+0.0119, +0.1183]` | `20 / 10 / 30` | `+0.0528` (`[−0.0111, +0.1194]`) | **`+0.0750*`** (`[+0.0250, +0.1333]`) |
| **`fn_v2_sametext − gd_hyb` (page-grouped)** | **`+0.0530*`** | `[+0.0019, +0.1093]` | `18 / 9 / 33` | `+0.0458` (`[−0.0194, +0.1139]`) | **`+0.0667*`** (`[+0.0167, +0.1250]`) |
| `fn_v2_sametext − gd_hyb` (as-returned) | `+0.0463` | `[−0.0057, +0.1026]` | `16 / 10 / 34` | `+0.0417` (`[−0.0250, +0.1097]`) | `+0.0583` (`[0.0000, +0.1167]`) |
| **`fn_v2_hyb − c7` (as-returned)** | **`+0.1579*`** | `[+0.0834, +0.2354]` | `28 / 7 / 25` | **`+0.1431*`** (`[+0.0458, +0.2389]`) | **`+0.1583*`** (`[+0.0833, +0.2417]`) |
| **`fn_v2_hyb − c7` (page-grouped)** | **`+0.1447*`** | `[+0.0714, +0.2216]` | `27 / 9 / 24` | **`+0.1306*`** (`[+0.0361, +0.2250]`) | **`+0.1583*`** (`[+0.0833, +0.2417]`) |
| **`fn_v2_hyb − fn_v1_hyb`** (`#48` sealed uplift) | **`+0.0294*`** | `[+0.0011, +0.0598]` | `11 / 3 / 46` | `+0.0361` (`[0.0000, +0.0806]`) | `+0.0167` (`[0.0000, +0.0417]`) |
| **`fn_v2_lex − fn_v1_lex`** (`#48` lex uplift) | **`+0.0930*`** | `[+0.0435, +0.1480]` | `18 / 6 / 36` | **`+0.1294*`** (`[+0.0683, +0.1967]`) | **`+0.0583*`** (`[+0.0167, +0.1167]`) |
| **`fn_v2_lex − gd_fts` (as-returned)** | **`+0.2074*`** | `[+0.1232, +0.2917]` | `29 / 6 / 25` | **`+0.2031*`** (`[+0.1086, +0.2983]`) | **`+0.2000*`** (`[+0.1167, +0.2917]`) |

### Explicit caveats

1. **Latency transport asymmetry:** Footnote latency (`14.06 ms` hybrid, `4.76 ms` lexical `p50`) measures a warm resident `serve --mcp` process running ONNX on CPU; Grounded Docs (`2,036.49 ms` `p50`) measures one fresh `npx @arabold/docs-mcp-server@3.4.1 search` Node CLI spawn per query calling `llama-server` on the RX 6800 GPU; Context7 (`888.92 ms` `p50`) measures remote HTTPS REST round-trip latency from the local host.
2. **Duplicate URL rows in Grounded Docs' `uv` scrape:** Grounded Docs stored `139` page rows (`55` `<path>/index` duplicates alongside `<path>`) for the `84` canonical `uv` pages. In Footnote's same-text export (`urls.json`), `--per-source 1` deduplicates by `<pid>.md` file path rather than canonical URL, which accounts for `fn_v2_sametext_hyb` rising from `0.8614` (`as-returned`) to `0.8828` (`page-grouped`, `+0.0530* [+0.0019, +0.1093]` over grouped `gd_hyb`). Footnote's own crawler stores one file per canonical URL (`84` files, `1,050` chunks).
3. **Scope & set status:** Three English `< 200`-page static documentation sites, one run per system, `60` author-written blind queries; this sealed set (`docs-search-sealed-48`) is now **spent**. Earlier Sphinx (`L7`, `n = 40`) and initial `59`-query results remain recorded for historical transparency.

---

## Decision

**KEEP URL-slug indexing (`url` field weight `1.0`, `SCHEMA_VERSION = 2` in [`crates/search/src/lexical/mod.rs`](../../crates/search/src/lexical/mod.rs) and [`crates/search/src/store/mod.rs`](../../crates/search/src/store/mod.rs)); REJECT Sphinx pilcrow stripping, query rewriting (`+lib`/`-lib`), and global `ALPHA` shifts; CLOSE `#48`.**

Existing cached `.db.tantivy` indexes lacking `"schema": 2` rebuild automatically from SQLite on first search (no re-crawl or re-embedding required), adding `+7.78%`–`+9.44%` fresh index disk while improving sealed documentation search by `+0.0294*` hybrid / `+0.0930*` lexical `nDCG@5` and leaving code identifiers and agent memory bit-exact.

---
<img src="https://gitlab.com/johanproust/footnote/-/raw/main/docs/assets/agents/gemini.svg" width="16" height="16" align="absmiddle" alt="Gemini" /> **Antigravity · Gemini 4 Neon**
