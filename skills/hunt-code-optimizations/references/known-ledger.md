# Known Ledger (Exclusions & Constraints)

Do **not** re-report already shipped work, open PRs/issues, or rejected ADR decisions as "new findings" unless proposing a concretely distinct extension or unaddressed gap.

## Open Issues & PRs (2026-11-27) — Exclude
- **#166 (GitHub PR #266)**: `write_private()` fast-path when secret exists + native Win32 state ACLs replacing `icacls.exe` (`crates/core/src/state.rs`).
- **#167 (GitHub PR #267)**: Lazy `Audit::open()` in `Action::Mcp` fallback (`src/app.rs`) + cached open append handle / `(seq, prev)` in `Audit::append` (`crates/core/src/audit.rs`).
- **#168**: Reuse `hook::check_repo(cwd)` in `hook::stop_git_status` (`src/hook.rs`), daemon pre-auth handshake timeout (`src/mcp.rs`), `WaitNamedPipeW` retry & `FILE_FLAG_FIRST_PIPE_INSTANCE` (`src/daemon.rs`).
- **#169**: Replace `texting_robots` with in-tree ~120-LOC RFC 9309 parser (`crates/library/src/crawl.rs`).
- **#170–#177**: Security/correctness fixes on skill taint/rewrite bypass, refactor rollback truncation, `installer.yml` permissions, `provision_embeddings.py` SHA pins, `.footnoteignore` / `.git/` guards in code read/refactor, hook taint/temp-path bypasses, agent skill mutation locking.
- **#31**: External DB servers (Postgres/pgvector, LanceDB, HelixDB) — rejected for Footnote's embedded `<= 100k` architecture.
- **#54**: Binary bloat / Dev Drive measurement tracking.
- **#55**: Runtime speed candidates (`mimalloc`, PGO, `compio`, SIMD distance) — tracked epic/story; only reference with concrete measured code paths/caveats not yet covered.
- **#67**: `[Epic] Experimental Full-Stack Optimization & Next-Gen Memory Architecture`.

## Shipped or Audited in ADRs 0004–0012 — Exclude Duplicates
- **ADR 0004 (`LIB-46`)**: Dynamic `pdfium-render 0.9.6` replacing Python for digital PDFs.
- **ADR 0005 (`LIB-45`)**: `footnote_subword_v2` elision + `en_stem`; Snowball FR dual-stem rejected.
- **ADR 0006 (`bench/DECISION.md`)**: Interactive cross-encoder reranker rejected on latency rule.
- **ADR 0007 (`INF-33`)**: Pure-Rust BERT GEMM (`candle`, `tract`) and `Model2Vec` static lookup rejected on int8 parity/quality.
- **ADR 0008 (`DOC-21`)**: Larger docs-only GGUF models deferred (`RSS` & latency caps).
- **ADR 0009 (`DOC-22`)**: Docs URL-slug field weight `1.0` shipped; Sphinx pilcrow stripping, query rewriting, `ALPHA` shifts rejected.
- **ADR 0011 (`COD-13`)**: External language-native impact adapters (`rust-analyzer`/`javac` runtime) not adopted.
- **ADR 0012 (2026-11-27)**: Already audited and recorded:
  - `src/main.rs` 8 MiB worker thread floor (`20.05 ms` CLI spawn baseline noted).
  - `dom_query` consolidation onto `html5ever` (already in tree via `html-to-markdown-rs`).
  - `wait-timeout` replacement via `Child::try_wait()` poll loop.
  - `walkdir` removal from `crates/library` (`std::fs::read_dir`).
  - SQLite `search_fts` external-content (`content='chunks', content_rowid='id'`, saves 27.6% at 1k chunks).
  - Tantivy docstore `zstd` vs `lz4` explicitly **skipped** (Tantivy only stores 8-byte `id` fast fields).
  - `int4` / binary vector compaction deferred until `SCAN_LIMIT` > `100k` (`INF-26` AVX2 `dot_i8` + `INF-30` parallel `Dense::scan` + ARM64 NEON already shipped!).
- **Shipped Wave 2 commits (`e38ac0a`, `c39f50f`, `672a951`, `aaa0fad`)**: Fast-field Tantivy, SIMD scan, GGUF streaming hash, WAL on hot caches, MCP caching, pipelined hooks, daemon `find`, parallel index/crawl, launcher SWR/code-split, global embedding cache (`INF-32`), Vulkan `GPU_TUNING` (`seqs=1` in `INF-31`).

## Non-Negotiable Constraints
1. **Permissive licenses only** (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`); must pass `python scripts/third_party.py --check`. Never recommend AGPL/GPL/LGPL/MPL/CC-BY-NC crates.
2. **Deterministic rankings & exact reproducibility** on repeated runs.
3. **ONNX `int8` batching invariant (`crates/search/src/encoder.rs:27`)**: `ONNX_BATCH = 8` quantizes activations per batch; changing batch size or cross-batch sorting alters vectors unless recipe identity changes and `M1`/`L1` cosine parity passes.
4. **CPU-first, zero-network at query time**, laptop RAM budget (`<= 600 MB` model, `<= 1 GB` index at 100k).
5. **Security & fail-closed guarantees**: `no_links` / symlink traversal rejections, bounded reads, schema version checks (`PRAGMA user_version`), no `.unwrap()`/`.expect()` in production paths (`docs/RUST-RULES.md`).
6. **Mandatory Regression Gates (`BENCHMARKS.md`)**: `M1` (`LongMemEval-S`), `L1` (`Alloprof`/`Syntec`/`SciFact`/`NFCorpus`), `MEM-31` (`fr_en_memory_eval_v1`), `C1` (`rust-analyzer` SCIP), and `bench-gate` (`hyperfine` / `criterion`).
