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
cargo nextest run --locked -p footnote-memory --test scale_baseline_bench
cargo nextest run --locked -p footnote-memory --features encryption --test scale_baseline_bench

# Full 10-cell baseline matrix (1k..500k × plaintext/encrypted, isolated subprocess per cell)
FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked --features encryption \
  -p footnote-memory --test scale_baseline_bench bench_memory_scale_baselines_736 \
  -- --ignored --nocapture
```

By default the combined JSON receipt is written to `docs/benchmarks/memory-scale-baseline.json` (override with `FOOTNOTE_BENCH_OUT=<path>`). To run a single cell manually:

```bash
FOOTNOTE_RUN_BENCHES=1 FOOTNOTE_SCALE_ONLY=1000:plaintext FOOTNOTE_CELL_OUT=cell.json \
  cargo test --release --locked --features encryption \
  -p footnote-memory --test scale_baseline_bench bench_memory_scale_baselines_736 \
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
