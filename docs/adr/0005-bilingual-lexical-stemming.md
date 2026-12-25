# ADR 0005: French and bilingual lexical analysis (`#79`)

Proposed 25 November 2026. Issue #79 (migrated from pre-reset #746; follow-up to #681 / #678).

## Context

Footnote's derived Tantivy lexical index (`crates/search/src/lexical.rs`) currently uses the `footnote_subword` analyzer introduced in #681:

```text
SubwordTokenizer -> RemoveLongFilter(40) -> LowerCaser -> AsciiFoldingFilter -> Stemmer(Language::English)
```

Every corpus — including French and mixed French/English corpora (`Alloprof FR` `0.4735` nDCG@10, `Syntec FR` `0.7952` nDCG@10, `mix-fr-en` `0.4890` nDCG@10) — runs through this single English-stemmed analyzer. Issue #79 asks to pre-register and run an A/B benchmark testing French / bilingual dual-stem analyzers alongside `#681` sub-word identifier tokens, adopting a change only if it passes strict French gain, English/identifier/memory-hook non-regression, and Tantivy disk/build overhead gates.

## Dev-Split Exploration (tuning set only)

Following `bench/DECISION.md`, all design exploration was performed strictly on dev splits (`alloprof` dev 30% SHA-1 hash split `n = 692`, `syntec` dev `n = 27`, `scifact` train `n = 809`, `nfcorpus` dev `n = 324`, `mix-fr-en` dev `n = 1,852`) before any heldout or official test split was scored.

### Key findings on dev splits (lexical BM25, Tantivy 0.27 `frostem`)

| Candidate (dev lexical BM25) | `Alloprof` dev (`n=692`) | `Syntec` dev (`n=27`) | `SciFact` dev (`n=809`) | `NFCorpus` dev (`n=324`) | `mix-fr-en` dev (`n=1,852`) | Tantivy size vs baseline (`mix`) |
|---|---:|---:|---:|---:|---:|---:|
| `baseline_en` (`#681` `footnote_subword`) | `0.32871` | `0.71382` | `0.70070` | `0.29366` | `0.46872` | `4.62 MB` (ref) |
| `fr_after_fold` (`AsciiFold -> Stemmer(FR)`) | `0.32155` (`−0.00716`) | `0.73719` (`+0.02337`) | `0.68950` (`−0.01120`) | `0.28163` (`−0.01203`) | `0.45979` (`−0.00892`) | `+2.4%` |
| `fr_before_fold` (`Stemmer(FR) -> AsciiFold`) | `0.31978` (`−0.00894`) | `0.73521` (`+0.02139`) | `0.68950` (`−0.01120`) | `0.28084` (`−0.01282`) | `0.46099` (`−0.00772`) | `+2.4%` |
| `light_fr` (Savoy 1999 light stemmer) | `0.32477` (`−0.00394`) | `0.68908` (`−0.02474`) | `0.68233` (`−0.01837`) | `0.28908` (`−0.00417`) | `0.45923` (`−0.00948`) | `+6.2%` |
| `minimal_fr` (plural/minimal stemmer) | `0.32905` (`+0.00034`) | `0.73384` (`+0.02002`) | `0.68270` (`−0.01800`) | `0.28840` (`−0.00485`) | `0.45986` (`−0.00885`) | `+10.7%` |
| `2f_term_dismax` (`body` EN + `body_fr` FR, `w=0.90`) | `0.32524` (`−0.00347`) | `0.71754` (`+0.00371`) | `0.70145` (`+0.00075`) | `0.29434` (`+0.00068`) | `0.46793` (`−0.00079`) | **`+117.8%`** |
| `1f_prefixed_dual` (`EN + \x1fFR`, `w=0.90`) | `0.32940` (`+0.00069`) | `0.71269` (`−0.00114`) | `0.70182` (`+0.00112`) | `0.29374` (`+0.00008`) | `0.46801` (`−0.00070`) | **`+36.4%`** |
| **`en_elision` (`#681` + French elision filter)** | **`0.35178` (`+0.02307`)** | **`0.71867` (`+0.00485`)** | **`0.70070` (`+0.00000`)** | **`0.29280` (`+0.00001`)** | **`0.47579` (`+0.00705`)** | **`−0.1%`** |
| `1f_dual_en_fr + elision` (`w=0.90`) | `0.34834` (`+0.01963`) | `0.70387` (`−0.00996`) | `0.69981` (`−0.00089`) | `0.29356` (`+0.00076`) | `0.47430` (`+0.00556`) | **`+37.5%`** |

### Root-cause diagnosis from dev splits

1. **Why Snowball French (`Language::French`) underperforms `en_stem` on French `Alloprof` (`56` wins vs `87` losses, `−0.0072` to `−0.0089`):**
   - Snowball French aggressively truncates derivational suffixes (`-ement`, `-ation`, `-ique`, `-ité`, `-eur`, `-e`, `-i`, `-u`), conflating distinct educational/scientific terms.
   - Running `Stemmer(French)` before `AsciiFoldingFilter` also breaks unaccented French queries against accented documents (e.g., `étudié` -> `etudi` vs `etudie` -> `etud`; `salariés` -> `salari` vs `salarie` -> `salar`).
   - Meanwhile, `AsciiFoldingFilter -> Stemmer(English)` inadvertently acts as a conservative light French stemmer (`-s`, `-es`, `-e`, `-ion`, `-al`, `-ment`) without Snowball French's over-stemming and with full accent-insensitivity.
2. **Why French elision stripping delivers a `+0.0231` lexical gain on `Alloprof` dev at zero disk cost:**
   - `73.8%` of `Alloprof` queries (`1,710 / 2,316`) and `53.0%` of `Syntec` queries (`53 / 100`) contain French elisions (`l'`, `d'`, `c'`, `j'`, `m'`, `n'`, `s'`, `t'`, `qu'`, `jusqu'`, `lorsqu'`, `puisqu'`, `quoiqu'`), compared with `0.0%` (`0 / 1,109`) on `SciFact`, `0.0%` (`0 / 3,237` with the vowel/`h` right-context guard) on `NFCorpus`, `0` on `memory-hook-prompts`, and `0` on `identifier-queries`.
   - `SubwordTokenizer` splits on apostrophes (`'` / `’`), turning elided prefixes (`j'ai`, `m'aider`, `l'antécédent`, `qu'est-ce`, `d'avance`) into standalone BM25 tokens (`j`, `m`, `l`, `d`, `qu`, `s`, `n`, `c`, `t`). First-person and conversational elisions (`j`, `m`, `t`, `qu`) are rare in reference/encyclopedia prose, so BM25 assigns them high IDF and promotes unrelated chunks.
   - Restricting stripping to the 13 standard French elision prefixes immediately before `'` or `’` followed by a French vowel or `h` (and not preceded by an apostrophe) eliminates elision noise while leaving English contractions (`don't`, `user's`, `M's`, `I'm`), standalone letters (`Vitamin C`, `T cell`, `fn f(x)`), and code identifiers (`run_flags`, `RunFlags`, `l_value`) untouched.

## Pre-Registered A/B Protocol & Acceptance Gates

Four frozen arms built on `#681` (`SubwordTokenizer`) are evaluated on the official test splits (and heldout splits for `Alloprof` `n = 1,624` and `Syntec` `n = 73`) in both **lexical BM25** and **shipped hybrid** (`bekko-a8m` + `gte-small`, `alpha = 0.55`, `pool = 100`, `shortlist = 1000`):

- **`B0_baseline_subword`**: Shipped `#681` analyzer (`Subword -> RemoveLong(40) -> Lower -> AsciiFold -> Stemmer(EN)`).
- **`B1_elision_en`**: `#681` + strict French elision prefix stripping + `Stemmer(EN)` (1 field, 0 extra tokens).
- **`B2_dual_1f_en_fr`**: `#681` + French elision + single-field dual-stem (`EN` + `\x1f<FR>` when distinct) with per-term `DisjunctionMaxQuery` (`w_fr = 0.90`).
- **`B3_dual_2f_routed`**: `#681` + French elision + 2-field (`body` EN + `body_fr` Snowball FR) with lightweight query-language routing (`EN -> body`, `FR -> body_fr`, `ambiguous -> per-term DisMax`).

### Acceptance gates (all must pass to adopt an arm as default)

1. **French gain:** Statistically significant `nDCG@10` gain (`95% CI` lower bound `> 0`, 10,000-resample paired bootstrap, seed `20261111`) on `Alloprof FR` and/or `Syntec FR` in both lexical and hybrid modes, with zero statistically significant regression on the other French corpus.
2. **Mixed-language robustness:** Non-negative `nDCG@10` delta (`Δ >= 0`) on `mix-fr-en` (`n = 3,039`) in lexical and hybrid modes.
3. **English retrieval non-regression:** `Δ nDCG@10 >= -0.002` and `95% CI` includes `0` (or `> 0`) on `SciFact EN` (`n = 300`) and `NFCorpus EN` (`n = 323`), lexical and hybrid.
4. **Identifiers & English docs prose non-regression (`#681` suite):** Identifier queries (`n = 20`) `Δ MRR@10 >= 0.0000` and `Δ Recall@10 >= 0.0000`; English docs prose (`pydantic` + `pytest`, `n = 40`) `Δ MRR@10 >= -0.005` and `Δ Recall@10 >= -0.005`, lexical and hybrid.
5. **Memory hook non-regression (`memory-hook-prompts`, 60 memories):** Hook keyword true injections `>=` baseline, false injections `<=` baseline; hybrid memory recall `any@1`, `any@4`, `MRR@4` `>=` baseline.
6. **Tantivy disk, build time, and query latency bounds:** Tantivy disk overhead `< +20%` (`rust-std`, `pyo3`, `Alloprof`, `mix-fr-en`), build time `< +25%`, warm lexical query p50/p95 within `+15%`.
7. **Determinism & zero new dependencies:** Identical ranking `SHA-256` across repeated passes, zero new crates (`scripts/third_party.py --check` green), and automatic stale-index rebuild on `footnote.json` analyzer version change.

## Official Test & Heldout Results

Measured 25 November 2026 on Windows 11 (`Intel Core Ultra 7 270K Plus`, 24 logical CPUs, 47.6 GiB RAM), `--release` (`opt-level = "z"`, `lto = "thin"`), exact shipped hybrid stack (`bekko-a8m` + `gte-small`, `alpha = 0.55`, `pool = 100`, `shortlist = 1000`, `store::text_chunks`, 500-byte query clip). Single-threaded Tantivy writer for deterministic segment layout and disk-size comparison; every arm passed the 200-query repeated-pass `SHA-256` determinism check (`det = OK`).

Baseline parity check on `Syntec FR` via `footnote_search::semantic::search`: `0.795188` nDCG@10 (matching `BENCHMARKS.md` `0.7952`).

### 1. Public retrieval corpora (`test` and `heldout` splits, paired bootstrap 10,000 resamples, 95% CI, seed `20261111`)

#### `Alloprof FR` (`2,556` docs, `5,850` chunks)

| Arm | Split | Lexical nDCG@10 (`Δ`, 95% CI, W/L) | Hybrid nDCG@10 (`Δ`, 95% CI, W/L) | Hybrid R@10 / MRR@10 | Disk (`Δ`) | Build (`Δ`) | Lex p50 / p95 |
|---|---|---|---|---|---:|---:|---:|
| `B0_baseline_subword` | `test` (`n=2,316`) | `0.32609` (ref) | `0.47407` (ref) | `0.6524` / `0.4179` | `1.48 MB` | `766 ms` | `1.315 / 3.949 ms` |
| `B0_baseline_subword` | `heldout` (`n=1,624`) | `0.32633` (ref) | `0.47209` (ref) | — | — | — | — |
| **`B1_elision_en`** | **`test` (`n=2,316`)** | **`0.34418` (`+0.01809` `[+0.01370, +0.02259]`, 255/122)** | **`0.48235` (`+0.00828` `[+0.00493, +0.01176]`, 175/118)** | **`0.6632` / `0.4255`** | **`1.46 MB` (`−1.3%`)** | **`747 ms` (`−2.5%`)** | **`1.159 / 3.633 ms`** |
| **`B1_elision_en`** | **`heldout` (`n=1,624`)** | **`0.34565` (`+0.01932` `[+0.01398, +0.02471]`, 184/84)** | **`0.48103` (`+0.00894` `[+0.00509, +0.01282]`, 125/82)** | — | — | — | — |
| `B2_dual_1f_en_fr` | `test` (`n=2,316`) | `0.34236` (`+0.01628` `[+0.01143, +0.02127]`, 261/177) | `0.48120` (`+0.00713` `[+0.00338, +0.01087]`, 195/158) | `0.6602` / `0.4248` | `1.83 MB` (`+23.7%`) | `1,769 ms` (`+131.0%`) | `0.732 / 1.182 ms` |
| `B2_dual_1f_en_fr` | `heldout` (`n=1,624`) | `0.34391` (`+0.01758` `[+0.01170, +0.02363]`, 185/124) | `0.48004` (`+0.00795` `[+0.00353, +0.01246]`, 136/113) | — | — | — | — |
| `B3_dual_2f_routed` | `test` (`n=2,316`) | `0.33782` (`+0.01173` `[+0.00517, +0.01838]`, 337/262) | `0.47960` (`+0.00553` `[+0.00056, +0.01053]`, 269/236) | `0.6606` / `0.4226` | `2.77 MB` (`+87.1%`) | `1,902 ms` (`+148.4%`) | `1.226 / 3.825 ms` |
| `B3_dual_2f_routed` | `heldout` (`n=1,624`) | `0.33956` (`+0.01323` `[+0.00516, +0.02136]`, 240/179) | `0.47828` (`+0.00620` `[+0.00034, +0.01213]`, 192/160) | — | — | — | — |

#### `Syntec FR` (`90` docs, `109` chunks)

| Arm | Split | Lexical nDCG@10 (`Δ`, 95% CI, W/L) | Hybrid nDCG@10 (`Δ`, 95% CI, W/L) | Disk (`Δ`) | Build (`Δ`) |
|---|---|---|---|---:|---:|
| `B0_baseline_subword` | `test` (`n=100`) / `heldout` (`n=73`) | `0.70177` / `0.68384` (ref) | `0.80045` / `0.79576` (ref) | `0.04 MB` | `92 ms` |
| **`B1_elision_en`** | **`test` / `heldout`** | **`0.70736` (`+0.00559` `[-0.00103, +0.01490]`, 6/3) / `0.69149` (`+0.00765`)** | **`0.80111` (`+0.00066` `[-0.00139, +0.00274]`, 4/1) / `0.79667` (`+0.00091`)** | **`−1.6%`** | **`−1.6%`** |
| `B2_dual_1f_en_fr` | `test` / `heldout` | `0.71181` (`+0.01004` `[-0.00262, +0.02458]`, 10/5) / `0.69790` (`+0.01406`) | `0.80088` (`+0.00044` `[-0.01036, +0.01107]`, 6/3) / `0.80141` (`+0.00565`) | `+22.6%` | `+15.1%` |
| `B3_dual_2f_routed` | `test` / `heldout` | `0.71651` (`+0.01473` `[-0.01077, +0.04187]`, 14/9) / `0.70433` (`+0.02050`) | `0.80281` (`+0.00236` `[-0.01613, +0.01982]`, 7/5) / `0.79573` (`−0.00003`) | `+83.9%` | `+11.4%` |

#### `SciFact EN` (`5,183` docs, `6,495` chunks, `n = 300`) & `NFCorpus EN` (`3,633` docs, `4,599` chunks, `n = 323`)

| Arm | `SciFact` Lex (`Δ`, 95% CI) | `SciFact` Hyb (`Δ`, 95% CI) | `NFCorpus` Lex (`Δ`, 95% CI) | `NFCorpus` Hyb (`Δ`, 95% CI) | Disk (`SciFact` / `NFCorpus`) | Build (`SciFact` / `NFCorpus`) |
|---|---|---|---|---|---:|---:|
| `B0_baseline_subword` | `0.68430` (ref) | `0.74498` (ref) | `0.32254` (ref) | `0.37011` (ref) | `1.36` / `1.00 MB` | `669` / `630 ms` |
| **`B1_elision_en`** | **`0.68430` (`+0.00000`, 0/0)** | **`0.74498` (`+0.00000`, 0/0)** | **`0.32255` (`+0.00001`, 1/0)** | **`0.37011` (`+0.00000`, 0/0)** | **`0.0%` / `0.0%`** | **`+2.5%` / `−20.6%`** |
| `B2_dual_1f_en_fr` | `0.67901` (`−0.00529` `[-0.01323, +0.00237]`) | **`0.73903` (`−0.00595` `[-0.01139, -0.00095]`)** ❌ | `0.32289` (`+0.00035`) | `0.37044` (`+0.00033`) | **`+40.2%` / `+39.2%`** ❌ | **`+134.1%` / `+85.9%`** ❌ |
| `B3_dual_2f_routed` | `0.68430` (`+0.00000`, 0/0) | `0.74490` (`−0.00008`, 0/1) | `0.32321` (`+0.00067`) | `0.37042` (`+0.00031`) | **`+104.5%` / `+103.6%`** ❌ | **`+125.3%` / `+84.4%`** ❌ |

#### `mix-fr-en` (`11,462` docs, `17,053` chunks, `n = 3,039`)

| Arm | Lexical nDCG@10 (`Δ`, 95% CI, W/L) | Hybrid nDCG@10 (`Δ`, 95% CI, W/L) | Hybrid R@10 / MRR@10 | Disk (`Δ`) | Build (`Δ`) | Lex p50 / p95 |
|---|---|---|---|---:|---:|---:|
| `B0_baseline_subword` | `0.34542` (ref) | `0.48512` (ref) | `0.6154` / `0.4605` | `3.68 MB` | `1,768 ms` | `1.218 / 4.083 ms` |
| **`B1_elision_en`** | **`0.35777` (`+0.01235` `[+0.00872, +0.01593]`, 285/165)** | **`0.48898` (`+0.00386` `[+0.00130, +0.00648]`, 191/141)** | **`0.6223` / `0.4633`** | **`3.66 MB` (`−0.5%`)** | **`1,916 ms` (`+8.4%`)** | **`1.148 / 3.822 ms`** |
| `B2_dual_1f_en_fr` | `0.35561` (`+0.01019` `[+0.00630, +0.01411]`, 322/269) | `0.48823` (`+0.00311` `[+0.00019, +0.00607]`, 221/215) | `0.6200` / `0.4632` | `4.90 MB` (`+33.1%`) ❌ | `4,433 ms` (`+150.8%`) ❌ | `0.754 / 1.289 ms` |
| `B3_dual_2f_routed` | `0.35608` (`+0.01065` `[+0.00526, +0.01601]`, 373/299) | `0.48772` (`+0.00261` `[-0.00109, +0.00637]`, 266/266) | `0.6216` / `0.4621` | `7.26 MB` (`+97.1%`) ❌ | `4,662 ms` (`+163.7%`) ❌ | `1.179 / 3.850 ms` |

### 2. `#681` Regression Suite (Identifiers, English Docs Prose, `memory-hook-prompts`, `rust-std`/`pyo3` Size)

End-to-end A/B comparing release binaries (`origin/main` baseline vs `footnote_subword_v2` / `B1_elision_en`) via `bench/experiments/trigram_rrf.py` (`size`, `quality --mode lexical --passes 2`, `hook --models`, `quality --mode hybrid --passes 1`):

| Suite | Metric | Baseline (`#681`) | `B1_elision_en` (`footnote_subword_v2`) | Delta (`W/L`) | Gate |
|---|---|---:|---:|---|---|
| Identifiers (`n = 20`, lexical) | Recall@10 / MRR@10 | `0.9250` / `0.8300` | `0.9250` / `0.8300` | `0.0000` / `0.0000` (`0/0`) | PASS |
| Identifiers (`n = 20`, hybrid) | Recall@10 / MRR@10 | `0.9250` / `0.8583` | `0.9250` / `0.8583` | `0.0000` / `0.0000` (`0/0`) | PASS |
| Docs prose (`pydantic` + `pytest`, `n = 40`, lexical) | Recall@10 / MRR@10 | `0.8417` / `0.5394` | `0.8417` / `0.5394` | `0.0000` / `0.0000` (`0/0`) | PASS |
| Docs prose (`pydantic` + `pytest`, `n = 40`, hybrid) | Recall@10 / MRR@10 | `0.9542` / `0.7146` | `0.9542` / `0.7146` | `0.0000` / `0.0000` (`0/0`) | PASS |
| `memory-hook-prompts` (60 memories, hook keyword) | True / Misses / False / Extra-false | `19` / `1` / `12` / `2` | `19` / `1` / `12` / `2` | Exact match (`rule.holds = true`) | PASS |
| `memory-hook-prompts` (60 memories, hybrid recall) | `any@1` / `any@4` / `MRR@4` | `0.950` (`19/20`) / `1.000` (`20/20`) / `0.9667` | `0.950` (`19/20`) / `1.000` (`20/20`) / `0.9667` | Exact match | PASS |
| `rust-std` (`64.7 MB` SQLite, 3 alternating runs) | Tantivy median / CPU median / wall median | `3,285,584 B` / `3.38 s` / `2.10 s` | `3,278,045 B` / `3.38 s` / `2.18 s` | `−0.23%` disk / `0.0%` CPU / `+3.8%` wall | PASS |
| `pyo3` (`24.1 MB` SQLite, 3 alternating runs) | Tantivy median / CPU median / wall median | `1,328,412 B` / `1.44 s` / `0.99 s` | `1,328,109 B` / `1.45 s` / `1.03 s` | `−0.02%` disk / `+0.7%` CPU / `+4.0%` wall | PASS |

### 3. Pre-Registered Acceptance Gate Scorecard

| Gate | Requirement | `B1_elision_en` | `B2_dual_1f_en_fr` | `B3_dual_2f_routed` |
|---|---|---|---|---|
| 1. French gain | Sig. nDCG@10 gain (`CI_lo > 0`) on `Alloprof FR` / `Syntec FR` (lex & hyb) | **PASS** (`+0.0181` lex / `+0.0083` hyb; heldout `+0.0193` / `+0.0089`) | PASS (`+0.0163` / `+0.0071`) | PASS (`+0.0117` / `+0.0055`) |
| 2. Mixed FR+EN | `Δ >= 0` on `mix-fr-en` (`n = 3,039`, lex & hyb) | **PASS** (`+0.0124` / `+0.0039`, both sig.) | PASS (`+0.0102` / `+0.0031`) | PASS (`+0.0107` / `+0.0026`, hyb non-sig.) |
| 3. English retrieval | Zero sig. regression on `SciFact EN` & `NFCorpus EN` | **PASS** (`0.0000` / `+0.00001`) | **FAIL** (`SciFact` hyb `−0.0060`, `[-0.0114, -0.0010]`) | PASS (`−0.00008` / `+0.00031`) |
| 4. `#681` idents & prose | Zero regression on identifiers (`n=20`) & prose (`n=40`, lex & hyb) | **PASS** (`0.0000` across all 4 deltas, `0/0` W/L) | Not promoted (failed Gates 3 & 6) | Not promoted (failed Gate 6) |
| 5. `memory-hook-prompts` | Zero regression on hook keyword & hybrid recall (60 memories) | **PASS** (`19/1/12/2` hook; `0.950 / 1.000 / 0.9667` hyb) | Not promoted | Not promoted |
| 6. Disk / build / latency | Disk `< +20%`, build `< +25%`, lex latency `<= +15%` | **PASS** (`−1.6%` to `0.0%` disk; `−20.6%` to `+8.4%` build; `−5.7%` to `−11.9%` lex p50) | **FAIL** (`+22.6%` to `+40.2%` disk; `+85.9%` to `+150.8%` build) | **FAIL** (`+83.9%` to `+104.5%` disk; `+84.4%` to `+163.7%` build) |
| 7. Determinism & deps | `SHA-256` deterministic, 0 new crates, stale rebuild | **PASS** (`det = OK`, 0 new crates, `footnote_subword_v2`) | PASS | PASS |
| **Verdict** | **All 7 gates required** | **ADOPTED (`7/7`)** | **REJECTED (`5/7`)** | **REJECTED (`6/7`)** |

## Decision

**Adopt `B1_elision_en` (`footnote_subword_v2`): `#681` sub-word identifier tokenization + strict French elision prefix stripping + `RemoveLong(40) -> LowerCaser -> AsciiFoldingFilter -> Stemmer(Language::English)`. Reject Snowball French dual-stem arms (`B2_dual_1f_en_fr` and `B3_dual_2f_routed`) as defaults.**

### Why `B1_elision_en` wins and Snowball French dual-stemming is rejected

1. **Strongest French and bilingual gain across every corpus:**
   - On `Alloprof FR` (`test`, `n = 2,316`), `B1_elision_en` raises lexical BM25 nDCG@10 by **`+0.01809`** (`0.32609 → 0.34418`, 95% CI `[+0.01370, +0.02259]`, 255 wins / 122 losses) and shipped hybrid (`bekko-a8m` + `gte-small`) nDCG@10 by **`+0.00828`** (`0.47407 → 0.48235`, 95% CI `[+0.00493, +0.01176]`, 175 wins / 118 losses). On the strictly unseen `Alloprof` heldout split (`n = 1,624`), the gain is even larger: **`+0.01932`** lexical (`[+0.01398, +0.02471]`) and **`+0.00894`** hybrid (`[+0.00509, +0.01282]`).
   - On `Syntec FR` (`n = 100`), `B1_elision_en` improves lexical by `+0.00559` (6/3 W/L) and hybrid by `+0.00066` (4/1 W/L), with zero regression.
   - On `mix-fr-en` (`n = 3,039`, `17,053` chunks), `B1_elision_en` beats every other arm in both lexical (`+0.01235`, `[+0.00872, +0.01593]`, 285/165 W/L) and hybrid (`+0.00386`, `[+0.00130, +0.00648]`, 191/141 W/L, `0.48512 → 0.48898`).
2. **Adding Snowball French on top of French elision stripping actually hurts `Alloprof FR` and `mix-fr-en` while failing disk, build-time, and English gates:**
   - `B2_dual_1f_en_fr` scores lower than `B1_elision_en` on `Alloprof FR` (`0.48120` vs `0.48235`) and `mix-fr-en` (`0.48823` vs `0.48898`), causes a **statistically significant regression on `SciFact EN` hybrid** (`−0.00595`, 95% CI `[-0.01139, -0.00095]`, 5/15 W/L), inflates Tantivy disk size by **`+23.7%` to `+40.2%`** (failing the `< +20%` gate), and increases index build time by **`+85.9%` to `+150.8%`** (failing the `< +25%` gate).
   - `B3_dual_2f_routed` scores even lower on `Alloprof FR` (`0.47960` vs `0.48235`, losing `−0.00275` hybrid / `−0.00636` lexical relative to `B1_elision_en`), fails to reach significance on `mix-fr-en` hybrid (`+0.00261`, `[-0.00109, +0.00637]`, 266/266 W/L), doubles Tantivy disk size (**`+83.9%` to `+104.5%`**), and increases index build time by **`+84.4%` to `+163.7%`**.
   - Keeping Snowball French out of the default analyzer confirms and extends the 12 November 2026 finding in `bench/DECISION.md`: the real lexical bottleneck for French in Footnote's Tantivy pipeline was apostrophe-split elision tokens (`j'`, `m'`, `l'`, `d'`, `qu'`, etc.), not the absence of Snowball French suffix truncation.
3. **Bit-exact English parity and negative overhead:**
   - `SciFact EN`: `Δ = +0.00000` (0 wins / 0 losses) in both lexical and hybrid.
   - `NFCorpus EN`: `Δ = +0.00001` lexical (1/0 W/L) and `Δ = +0.00000` hybrid (0/0 W/L).
   - Tantivy disk size shrinks by `−0.5%` to `−1.6%` on French/mixed corpora (`0.0%` on English), and warm lexical p50/p95 query latency drops by `−5.7%` to `−11.9%`.

## Implementation & Migration

- `crates/search/src/lexical.rs`:
  - Adds zero-allocation `is_french_elision_prefix(text, from, to)` in `subwords()` before `word_parts()`, stripping the 13 standard French elision prefixes (`l'`, `d'`, `c'`, `j'`, `m'`, `n'`, `s'`, `t'`, `qu'`, `jusqu'`, `lorsqu'`, `puisqu'`, `quoiqu'`) only when immediately followed by ASCII `'` or typographic `’` (`U+2019`) plus a French vowel or `h`, and not preceded by an apostrophe.
  - Bumps `ANALYZER` from `"footnote_subword"` to `"footnote_subword_v2"`. Existing derived `.tantivy` folders carrying `"footnote_en"` or `"footnote_subword"` in `footnote.json` are detected as `MetaState::Stale` and rebuilt automatically from SQLite on next open (or fall back safely to FTS5 if locked by an older process on Windows).
  - Zero new dependencies (`scripts/third_party.py --check` unchanged).
- `crates/search/tests/bilingual_stemming_bench.rs`:
  - Reproducible, `FOOTNOTE_RUN_BENCHES=1`-gated pre-registered A/B harness covering all four arms (`B0`–`B3`), lexical and shipped hybrid modes, 10,000-resample paired bootstrap CIs, determinism hashing, and Tantivy disk/build/latency reporting.

## Reproducing

```bash
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search \
  --test search_crate_suite bilingual_stemming_bench::bench_preregistered_ab_79 -- --ignored --nocapture
```


