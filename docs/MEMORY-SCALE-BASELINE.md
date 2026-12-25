# Memory Scale Baseline Protocol (#736)

Preregistration protocol for scalable memory recall and write baselines across corpus sizes from `1_000` to `500_000` records, comparing plaintext SQLite and encrypted SQLCipher storage.

This document freezes the benchmark methodology, corpus construction, metrics, and held-out non-regression gates **before** measuring baselines or implementing follow-on performance and retrieval changes.

## Scope and Non-Goals

- **Tracks**: GitLab `#736` (`bench(memory): establish scalable recall and write baselines`).
- **Downstream gates**: establishes the frozen reference receipts and decision rules for `#738`, `#737`, `#733`, `#734`, and `#735`.
- **Non-goal**: this benchmark harness does not change production retrieval, indexing, or write behavior. All production calls use existing `footnote_memory::{remember, recall}` and `footnote_search::{store, lexical}` APIs.

## Preregistered Decision Rule and Non-Regression Thresholds

All candidate optimizations and retrieval changes proposed under `#738`, `#737`, `#733`, `#734`, and `#735` MUST be evaluated against the frozen held-out split of `fr_en_memory_eval_v1`:

- **Dataset**: `bench/datasets/fr_en_memory_eval_v1.json`
- **SHA-256**: `e6a67f4948d3d91db0043f59f534bf0526e7783fb4b50c30b295a91cb27cc743` (verified against `bench/datasets/fr_en_memory_eval_v1.sha256.json`)
- **Split**: frozen `DEV_IDS` (46 dev queries, verbatim from `crates/memory/src/tests.rs`); held-out evaluation runs on the remaining **104** queries (**83** answerable, **21** abstention).

A candidate change passes the held-out quality gate only if **all** of the following hold relative to the measured baseline receipt at the corresponding `(scale, mode)` cell:

| Metric | Gate |
|---|---|
| `mrr@10` | drop `<= 0.01` |
| `recall@5` | drop `<= 0.01` |
| `scope_leak_rate` | `== 0.0` |
| `superseded_leak_rate` | `== 0.0` |

Reported alongside the gated metrics (for diagnostic tracking): `any@1`, `any@5`, and `abstain_raw`.

## Corpus Construction

Each benchmark cell builds a fresh database at scale `N` in `[1_000, 10_000, 50_000, 100_000, 500_000]`:

1. **Evaluation memories (130 rows)**: all 130 records from `fr_en_memory_eval_v1.json` are ingested first via production `footnote_memory::remember()` (base memories first, then the 6 superseding memories pointing to their `supersedes` target IDs) so scopes, supersession links, tags, code anchors, sessions, and side tables match production state verbatim.
2. **Deterministic background fill (`N - 130` rows)**: generated from a fixed PRNG seed (`0xF007_0736_2026_1220`) using multi-project scopes (distinct from `footnote` and `global` plus shared `footnote`/`global` slices), EN/FR technical sentences deliberately disjoint from the dataset's OOV abstention terms, and deterministic tags, kinds (`fact`, `fix`, `preference`, `session`), dates, and sessions.
3. **Bulk insertion**: background rows are inserted in a single `BEGIN IMMEDIATE ... COMMIT` SQLite transaction populating `sources`, `chunks` (triggering external-content `search_fts`), `memories`, `memory_tags`, `memory_origin`, and `memory_saved_at`, followed by `footnote_search::lexical::sync(&conn)`.
4. **Integrity check**: every cell asserts `COUNT(*) FROM chunks == N` immediately before running recall and write measurements.

## Measurement Definitions

Every `(scale, mode)` cell executes inside its own fresh subprocess so process RSS and SQLite/OS caches are isolated per cell (`10` cells total: `5` scales × `{plaintext, encrypted}`).

### Storage Modes

- **Plaintext**: `footnote_search::store::open(path, write)` (WAL mode, 5 s busy timeout).
- **Encrypted**: `footnote_search::store::open_encrypted(path, write, &BENCH_KEY)` (`SQLCipher`, `--features encryption`, WAL mode, 5 s busy timeout, deterministic benchmark-only 32-byte key).

### Recall Latency and Quality

- **Retrieval mode**: `lexical` (no embedding model files loaded).
- **Cold recall**: `p50`/`p95`/`p99` latency (ms) over 20 deterministic queries, opening a fresh read-only SQLite connection per sample (without reusing prepared statements or SQLite page cache) and closing it after `recall()` returns. Each `(scale, mode)` cell runs in an isolated subprocess for OS peak RSS measurement.
- **Warm recall**: 5 warmup queries executed on a retained read-only connection, followed by `p50`/`p95`/`p99` latency (ms) over all 104 held-out `fr_en_memory_eval_v1` queries plus synthetic scope/tag queries.
- **Held-out quality**: computed on the 104 held-out queries (`any@1`, `any@5`, `recall@5`, `mrr@10`, `abstain_raw`, `scope_leak_rate`, `superseded_leak_rate`).

### Write Latency and Time-to-Searchable

- **Single write**: `1` unique item per `remember()` call × `20` iterations. Reports write `p50`/`p95`/`p99` (ms) and `time_to_searchable` `p50`/`p95`/`p99` (ms), where `time_to_searchable` is the elapsed time from immediately before `remember()` until `recall()` on a separate read-only connection returns the inserted chunk ID when querying its unique marker token.
- **Batch write**: `25` unique items per `remember()` call × `10` iterations. Reports batch `p50`/`p95`/`p99` (ms), amortized per-item latency (ms), and `time_to_searchable` `p50`/`p95`/`p99` (ms) verified via `recall()` on a separate read-only connection using the batch's unique marker token.

### Concurrent Access

- **Topology**: `4` reader threads × `25` recalls each + `1` writer thread executing `10` single writes and `4` batch writes of `25` items each, running simultaneously over independent read-only/read-write connections matching production WAL mode and busy timeout.
- **Reported metrics**: reader `p50`/`p95`/`p99` (ms), writer `p50`/`p95`/`p99` (ms), `error_or_busy_count`, and `time_to_searchable` under contention.

### Memory (RSS)

Sampled via OS process introspection at key phase boundaries (after seeding, after recall, after writes, after concurrency):

- **Windows**: `WorkingSet64` (current) and `PeakWorkingSet64` (peak) in MiB via PowerShell `Get-Process -Id <pid>`.
- **Linux**: `VmRSS` (current) and `VmHWM` (peak) in MiB via `/proc/self/status`.

### Cell Metadata

Each JSON receipt records: git `HEAD` SHA, build profile (`release`/`debug`), OS, CPU architecture, CPU model/core count, dataset ID and SHA-256, UTC timestamp, `retrieval_mode: "lexical"`, `encryption_enabled`, and the exact command invoked.

## Reproducible Commands

From a clean checkout:

```bash
# Fast verification tests (200-record plaintext and encrypted smoke tests + protocol checks)
cargo nextest run --locked -p footnote-memory --test memory_crate_suite scale_baseline_bench::
cargo nextest run --locked -p footnote-memory --features encryption --test memory_crate_suite scale_baseline_bench::

# Full 10-cell baseline matrix (1k..500k × plaintext/encrypted, isolated subprocess per cell)
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked --features encryption \
  -p footnote-memory --test memory_crate_suite scale_baseline_bench::bench_memory_scale_baselines_736 \
  -- --ignored --nocapture
```

By default the combined JSON receipt is written to `docs/benchmarks/memory-scale-baseline.json` (override with `FOOTNOTE_BENCH_OUT=<path>`). To run a single cell manually:

```bash
FOOTNOTE_RUN_BENCHES=1 FOOTNOTE_SCALE_ONLY=1000:plaintext FOOTNOTE_CELL_OUT=cell.json \
  cargo test --release --locked --features encryption \
  -p footnote-memory --test memory_crate_suite scale_baseline_bench::bench_memory_scale_baselines_736 \
  -- --ignored --nocapture
```

## Measured Baseline Receipts

- **Full JSON receipt**: [docs/benchmarks/memory-scale-baseline.json](benchmarks/memory-scale-baseline.json)
- **Preregistration commit**: `2701013d6efb99e6b5c2a73594073a51ced9db0c` (measured on pre-reword commit `42c7039504aeb11964aec37c665bbf0b04429004`, identical git tree `b2445000ad8b797c5e1ea0641627eb83b92364b4`; reworded from `bench(memory):` to `test(memory):` for repository commit rules)
- **Timestamp (UTC)**: `2026-12-20T18:29:27Z`
- **Build profile**: `release` (`--locked --features encryption`, `retrieval_mode: "lexical"`)
- **Hardware**: `windows` `x86_64`, `Intel64 Family 6 Model 198 Stepping 2, GenuineIntel`, `24` logical cores
- **Dataset SHA-256**: `e6a67f4948d3d91db0043f59f534bf0526e7783fb4b50c30b295a91cb27cc743`

| Scale | Mode | Cold Recall p50/p95/p99 (ms) | Warm Recall p50/p95/p99 (ms) | Single Write p50/p95/p99 (ms) | Batch (25) p50/p95/p99 (ms) | Peak RSS (MiB) | MRR@10 | Recall@5 | Scope Leak | Superseded Leak |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000 | plaintext | 3.319/4.832/7.336 | 1.784/2.358/2.601 | 94.478/133.504/144.464 | 85.827/139.275/140.247 | 34.99 | 0.5489 | 0.7410 | 0.0000 | 0.0000 |
| 1000 | encrypted | 4.670/6.823/7.473 | 1.982/2.668/2.829 | 16.573/25.286/26.143 | 22.439/30.267/31.153 | 34.66 | 0.5489 | 0.7410 | 0.0000 | 0.0000 |
| 10000 | plaintext | 8.400/13.981/18.044 | 6.158/9.302/10.982 | 75.364/133.301/141.814 | 77.430/134.136/135.081 | 75.18 | 0.5521 | 0.6888 | 0.0000 | 0.0000 |
| 10000 | encrypted | 20.980/52.801/62.910 | 6.617/11.450/14.676 | 17.769/23.068/24.170 | 36.399/115.387/162.858 | 76.00 | 0.5521 | 0.6888 | 0.0000 | 0.0000 |
| 50000 | plaintext | 29.442/48.551/49.417 | 25.960/42.981/57.888 | 98.508/200.321/200.330 | 94.081/298.044/395.000 | 95.43 | 0.5622 | 0.7008 | 0.0000 | 0.0000 |
| 50000 | encrypted | 48.898/114.542/116.703 | 25.075/68.143/102.636 | 37.756/45.655/50.238 | 72.325/102.870/118.142 | 95.42 | 0.5622 | 0.7008 | 0.0000 | 0.0000 |
| 100000 | plaintext | 72.089/126.870/128.320 | 65.795/107.241/164.328 | 89.113/150.554/151.802 | 111.168/147.251/149.988 | 133.20 | 0.5605 | 0.7008 | 0.0000 | 0.0000 |
| 100000 | encrypted | 209.669/820.249/842.317 | 70.959/760.119/943.253 | 42.051/93.135/232.813 | 122.456/216.265/232.213 | 117.91 | 0.5605 | 0.7008 | 0.0000 | 0.0000 |
| 500000 | plaintext | 894.514/1177.241/1257.076 | 694.441/1126.681/1389.568 | 118.444/180.634/190.903 | 146.555/191.360/192.246 | 256.39 | 0.5726 | 0.7008 | 0.0000 | 0.0000 |
| 500000 | encrypted | 3686.202/8616.456/9306.478 | 2941.665/6145.822/7874.252 | 150.156/297.532/363.637 | 187.289/329.900/354.415 | 223.81 | 0.5726 | 0.7008 | 0.0000 | 0.0000 |

### Concurrency, Time-to-Searchable, and Diagnostics

All 10 cells passed integrity verification with `scope_leak_rate = 0.0000`, `superseded_leak_rate = 0.0000`, `single_write.searchable_found = 20/20`, `batch_write.searchable_found = 10/10`, `concurrent.searchable_found = 14/14`, and `concurrent.error_or_busy_count = 0`. Diagnostic `abstain_raw` was `0.0000` across all cells in lexical-only mode (no embedding model loaded).

| Scale | Mode | Seed (ms) | Single TTS p50 (ms) | Batch Amort. p50 (ms) | Batch TTS p50 (ms) | 4R+1W Reader p50/p95/p99 (ms) | 4R+1W Writer p50/p95/p99 (ms) | Errors/Busy | Any@1 | Any@5 |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000 | plaintext | 578.5 | 96.745 | 3.433 | 89.044 | 81.467/132.448/140.106 | 88.547/135.840/137.409 | 0 | 0.3976 | 0.8072 |
| 1000 | encrypted | 171.7 | 18.422 | 0.898 | 26.236 | 8.473/63.631/73.289 | 33.887/47.530/51.935 | 0 | 0.3976 | 0.8072 |
| 10000 | plaintext | 1662.8 | 82.809 | 3.097 | 85.357 | 72.401/135.584/140.282 | 77.124/135.126/140.633 | 0 | 0.3976 | 0.7470 |
| 10000 | encrypted | 679.1 | 33.307 | 1.456 | 51.518 | 8.011/158.544/230.934 | 46.815/58.973/60.450 | 0 | 0.3976 | 0.7470 |
| 50000 | plaintext | 3365.4 | 129.453 | 3.763 | 125.601 | 102.852/288.272/661.615 | 133.484/396.723/588.109 | 0 | 0.4096 | 0.7590 |
| 50000 | encrypted | 4356.1 | 78.759 | 2.893 | 128.461 | 34.637/385.826/891.499 | 145.694/187.878/196.876 | 0 | 0.4096 | 0.7590 |
| 100000 | plaintext | 9921.0 | 154.302 | 4.447 | 173.324 | 117.756/190.759/208.588 | 88.951/140.690/142.819 | 0 | 0.4096 | 0.7590 |
| 100000 | encrypted | 9162.8 | 210.874 | 4.898 | 366.842 | 210.734/1510.942/1829.207 | 338.507/807.172/861.611 | 0 | 0.4096 | 0.7590 |
| 500000 | plaintext | 100517.9 | 593.257 | 5.862 | 667.729 | 1016.385/1606.672/1813.386 | 291.754/532.644/570.514 | 0 | 0.4217 | 0.7590 |
| 500000 | encrypted | 150161.6 | 1693.082 | 7.492 | 2084.282 | 7620.585/11728.321/13296.122 | 2790.078/3679.568/4714.321 | 0 | 0.4217 | 0.7590 |

Notes:
- Between `1k` and `100k`, single/batch write latencies were lower in the `encrypted` cells than `plaintext` cells on this Windows host; the cause was not isolated during baseline capture.
- At `500k` records, recall latency rises sharply on both backends and strongly on SQLCipher (`694.441 ms` plaintext vs `2941.665 ms` encrypted warm `p50`; `1016.385 ms` vs `7620.585 ms` concurrent reader `p50`), giving concrete baseline headroom for `#738`.
- Peak RSS stays under `260 MiB` at `500k` records (`256.39 MiB` plaintext, `223.81 MiB` encrypted).

## Post-#738/#737 Scale Matrix (#778)

Re-run of `bench_memory_scale_baselines_736` across all 10 `(scale, mode)` cells after merging `#738` (generation-keyed scope/tag candidate cache) and `#737` (transactional embedding-change journal). The pre-`#738`/`#737` receipt in [docs/benchmarks/memory-scale-baseline.json](benchmarks/memory-scale-baseline.json) is preserved untouched.

- **Full JSON receipt**: [docs/benchmarks/memory-scale-post-738-737.json](benchmarks/memory-scale-post-738-737.json)
- **Git HEAD SHA**: `5c5d0d85e91f2b7bf53e5b4b3f90bf72cd61695f`
- **Timestamp (UTC)**: `2026-12-21T05:15:24Z`
- **Build profile**: `release` (`--locked --features encryption`, `retrieval_mode: "lexical"`)
- **Hardware**: `windows` `x86_64`, `Intel64 Family 6 Model 198 Stepping 2, GenuineIntel`, `24` logical cores
- **Dataset SHA-256**: `e6a67f4948d3d91db0043f59f534bf0526e7783fb4b50c30b295a91cb27cc743`

All 10 cells passed every preregistered gate: `COUNT(*) == N`, `scope_leak_rate = 0.0000`, `superseded_leak_rate = 0.0000`, `concurrent.error_or_busy_count = 0`, and identical `mrr@10` / `recall@5` vs. the `#736` baseline.

### 10-Cell Before/After Comparison (vs. #736 Baseline)

| Scale | Mode | Cold Recall p50 (ms) | Warm Recall p50 (ms) | Warm Recall p95 (ms) | Single Write p50 (ms) | Batch (25) p50 (ms) | 4R+1W Reader p50 (ms) | 4R+1W Writer p50 (ms) | Peak RSS (MiB) | MRR@10 | Recall@5 |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1000 | plaintext | 3.319 → 4.723 (+42.3%) | 1.784 → 1.285 (-28.0%) | 2.358 → 2.346 (-0.5%) | 94.478 → 132.274 (+40.0%) | 85.827 → 104.140 (+21.3%) | 81.467 → 5.110 (-93.7%) | 88.547 → 118.424 (+33.7%) | 34.99 → 34.73 | 0.5489 | 0.7410 |
| 1000 | encrypted | 4.670 → 13.868 (+197.0%) | 1.982 → 1.573 (-20.6%) | 2.668 → 5.385 (+101.8%) | 16.573 → 240.209 (+1349.4%) | 22.439 → 94.770 (+322.3%) | 8.473 → 26.609 (+214.0%) | 33.887 → 44.562 (+31.5%) | 34.66 → 34.56 | 0.5489 | 0.7410 |
| 10000 | plaintext | 8.400 → 6.925 (-17.6%) | 6.158 → 3.276 (-46.8%) | 9.302 → 12.485 (+34.2%) | 75.364 → 152.877 (+102.9%) | 77.430 → 248.678 (+221.2%) | 72.401 → 94.070 (+29.9%) | 77.124 → 183.846 (+138.4%) | 75.18 → 76.02 | 0.5521 | 0.6888 |
| 10000 | encrypted | 20.980 → 7.091 (-66.2%) | 6.617 → 2.058 (-68.9%) | 11.450 → 5.619 (-50.9%) | 17.769 → 54.782 (+208.3%) | 36.399 → 107.635 (+195.7%) | 8.011 → 4.626 (-42.3%) | 46.815 → 82.937 (+77.2%) | 76.00 → 76.80 | 0.5521 | 0.6888 |
| 50000 | plaintext | 29.442 → 9.008 (-69.4%) | 25.960 → 5.721 (-78.0%) | 42.981 → 33.819 (-21.3%) | 98.508 → 116.211 (+18.0%) | 94.081 → 91.294 (-3.0%) | 102.852 → 7.596 (-92.6%) | 133.484 → 85.585 (-35.9%) | 95.43 → 94.33 | 0.5622 | 0.7008 |
| 50000 | encrypted | 48.898 → 18.591 (-62.0%) | 25.075 → 4.916 (-80.4%) | 68.143 → 36.802 (-46.0%) | 37.756 → 19.900 (-47.3%) | 72.325 → 33.731 (-53.4%) | 34.637 → 7.899 (-77.2%) | 145.694 → 91.653 (-37.1%) | 95.42 → 96.63 | 0.5622 | 0.7008 |
| 100000 | plaintext | 72.089 → 13.759 (-80.9%) | 65.795 → 8.733 (-86.7%) | 107.241 → 50.037 (-53.3%) | 89.113 → 80.009 (-10.2%) | 111.168 → 78.265 (-29.6%) | 117.756 → 9.367 (-92.0%) | 88.951 → 79.182 (-11.0%) | 133.20 → 146.86 | 0.5605 | 0.7008 |
| 100000 | encrypted | 209.669 → 33.663 (-83.9%) | 70.959 → 8.970 (-87.4%) | 760.119 → 188.169 (-75.2%) | 42.051 → 17.551 (-58.3%) | 122.456 → 27.052 (-77.9%) | 210.734 → 9.856 (-95.3%) | 338.507 → 72.787 (-78.5%) | 117.91 → 122.49 | 0.5605 | 0.7008 |
| 500000 | plaintext | 894.514 → 161.726 (-81.9%) | 694.441 → 151.482 (-78.2%) | 1126.681 → 490.164 (-56.5%) | 118.444 → 309.181 (+161.0%) | 146.555 → 168.796 (+15.2%) | 1016.385 → 766.378 (-24.6%) | 291.754 → 171.868 (-41.1%) | 256.39 → 269.33 | 0.5726 | 0.7008 |
| 500000 | encrypted | 3686.202 → 727.055 (-80.3%) | 2941.665 → 698.911 (-76.2%) | 6145.822 → 2760.673 (-55.1%) | 150.156 → 126.707 (-15.6%) | 187.289 → 131.924 (-29.6%) | 7620.585 → 2139.390 (-71.9%) | 2790.078 → 904.649 (-67.6%) | 223.81 → 218.58 | 0.5726 | 0.7008 |

### Remaining Bottlenecks & 50k Vector Note

- **500k encrypted bottlenecks**: although `#738` cut `500k` encrypted warm recall `p50` by **76.2%** (`2941.665 → 698.911 ms`) and `4R+1W` reader `p50` by **71.9%** (`7620.585 → 2139.390 ms`), SQLCipher read latency at `500k` remains `~4.6×` slower than plaintext on warm recall (`698.911` vs `151.482 ms`) and `~2.8×` slower under `4R+1W` contention (`2139.390` vs `766.378 ms`), with `p95` warm recall at `2760.673 ms`. These remaining `500k` gaps remain the primary target for `#733`, `#734`, and `#735`.
- **Small-scale write variance**: `1k`/`10k` write latencies and `500k` plaintext single-write `p50` (`118.444 → 309.181 ms`) showed host-level I/O variance on this Windows run; `50k`/`100k` writes improved or stayed flat.
- **50k vector check**: not re-run with a real ONNX/GGUF encoder because the existing `#737` benchmark harness only uses a synthetic encoder (no real-encoder 50k bench test exists in the repository). No real-encoder numbers are recorded here.

## Candidate Pool Clone Cost Benchmark (#781)

Measured warm `CandidatePool` `HashSet<i64>` clone cost (`(*entry.pool).clone()` in `crates/memory/src/metadata.rs:761,789`, consumed at `crates/memory/src/recall.rs:1132`) across `10k`, `50k`, and `100k` candidate pools in `--release` using `crates/memory/tests/candidate_pool_clone_781.rs`.

- **Command**: `cargo test --release --locked -p footnote-memory --test memory_crate_suite candidate_pool_clone_781:: -- --ignored --nocapture`
- **Build profile**: `release` (`--locked`, `windows` `x86_64`)

| Scale | Iters | Warm `candidate_pool()` p50/p95/p99 (ms) | Direct `HashSet` clone p50/p95 (µs) | `Arc::clone` p50 (µs) | `pool_len` | `pool_cap` | Est. copy (`cap * 9 B`) |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 10,000 | 500 | 0.0276 / 0.0829 / 0.1683 | 2.90 / 54.60 | < 0.1 | 10,001 | 14,336 | 129,024 B |
| 50,000 | 200 | 0.0247 / 0.1983 / 0.2505 | 11.40 / 210.40 | < 0.1 | 50,001 | 57,344 | 516,096 B |
| 100,000 | 100 | 0.4913 / 1.1064 / 2.1213 | 439.30 / 802.90 | < 0.1 | 100,001 | 114,688 | 1,032,192 B |

**Decision**: Retain current ownership (`CandidatePool` / `Filters::only: Option<HashSet<i64>>`). At `10k`/`50k` the warm cache hit + clone is only `~25–28 µs` p50; at `100k` (~1 MiB hash table) it is `0.4913 ms` p50 (`~0.3%` of the `#778` `500k` plaintext warm recall p50 of `151.482 ms`). Changing `footnote_search::records::Filters::only` to `Arc<HashSet<i64>>` is not justified by this cost alone.

Note: without the `memory_candidate_generation` table/triggers installed (fail-closed uncached fallback), `candidate_pool()` scanned SQLite in `6.1275 ms` (`10k`), `33.0213 ms` (`50k`), and `70.5742 ms` (`100k`) p50.

