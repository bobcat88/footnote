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

Pending execution in Commit 2 after this preregistration commit merges. Measured receipts will be recorded at `docs/benchmarks/memory-scale-baseline.json` and summarized here.

| Scale | Mode | Cold Recall p50/p95/p99 (ms) | Warm Recall p50/p95/p99 (ms) | Single Write p50/p95/p99 (ms) | Batch (25) p50/p95/p99 (ms) | Peak RSS (MiB) | MRR@10 | Recall@5 | Scope Leak | Superseded Leak |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1_000 | plaintext | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 1_000 | encrypted | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 10_000 | plaintext | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 10_000 | encrypted | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 50_000 | plaintext | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 50_000 | encrypted | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 100_000 | plaintext | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 100_000 | encrypted | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 500_000 | plaintext | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
| 500_000 | encrypted | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD | TBD |
