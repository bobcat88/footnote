# Multi-Pass Hunt Playbook (10 Passes Max)

Two parallel research hunters split the codebase:
- **Domain A:** `crates/core`, `crates/search`, `crates/memory`, `crates/library`, `crates/sqlcipher-rust`
- **Domain B:** `crates/code`, `src/`, `apps/launcher/src-tauri`, `apps/launcher/src`, `tools/`

## Pass Schedule
1. **Pass 1 — Mechanical Hotspots:** Run `scan_hotspots.py`; confirm unhoisted regexes, loop allocations/I/O/SQL, uncached `prepare`, `&Vec`/`&String` params, `.unwrap()`, `env::var` in hot loops.
2. **Pass 2 — Data Structures & Memory Layout:** Audit `size_of`, enum bloat (`Box`), `Vec<Vec<_>>` flattening, `String`/`PathBuf` HashMap keys vs integer/slice interning, `Cow<'_, str>`, `SmallVec`/stack buffers, `NonZeroU*`, iterator fusion.
3. **Pass 3 — Storage, I/O, Caching & Concurrency:** SQLite schemas, `WITHOUT ROWID`, covering indexes, `EXPLAIN QUERY PLAN` smells, `PRAGMA`s (`cache_size`, `mmap_size`, `temp_store`), transaction scope; Tantivy merge policy/fast-fields/reloaders; mutexes held across I/O; syscall storms.
4. **Pass 4 — Best-in-Class Algorithms & arXiv Transfer:** Map verified arXiv/VLDB/SIGMOD/NeurIPS techniques from [research-radar.md](research-radar.md) onto Footnote's actual retrieval, graph, tokenization, parsing, and cryptographic loops.
5. **Pass 5 — Dependencies, Feature Flags, Compile Speed & Binary Size:** Run `audit_deps.py`; eliminate duplicate crates, proc-macros, feature bloat, redundant sub-parsers, `Cargo.toml` profile bottlenecks (`opt-level = "z"` vs hot crate `opt-level = 3`).
6. **Pass 6 — Zero-Cost Robustness & Monster-File Simplification:** Inspect multi-thousand-line files (`hook.rs`, `memory/lib.rs`, `refactor.rs`, `semantic.rs`, `ts.rs`, `run.rs`, `mcp.rs`, `code/lib.rs`, `crawl.rs`, `main.rs` launcher) for UTF-8 slice panics, unchecked `as` casts, silent `let _ =` drops, TOCTOU, missing `#[must_use]`/typestates, and copy-pasted logic across modules.
7. **Pass 7 — Cross-Crate End-to-End Journeys:** Trace full calls across crate boundaries (bulk ingest/embed, hybrid+PPR recall, cold hook→daemon→MCP→audit, code graph build→read/impact/refactor→launcher) to kill serialization ping-pong, duplicate file hashing/canonicalize, and unbatched IPC.
8. **Pass 8 — Lightly Covered Files & Contrarian Pass:** Audit remaining small modules + ask contrarian questions:
   - *What work done at query time can move to index/compile/build time?*
   - *What exact upper bound or cheap sketch prunes 90% of work with zero recall loss?*
   - *What OS/process/linker default wastes cycles on every invocation?*
9. **Pass 9 — Adversarial Cross-Verification (Swapped Domains):** Agent A verifies Domain B candidates; Agent B verifies Domain A candidates against exact disk lines, invariants, and the project's optional known ledger. Label each `VERIFIED | REVISED | ALREADY-COVERED | REJECTED`.
10. **Pass 10 — Conditional Convergence Resolution:** Run only if Pass 9 leaves contested high-value findings or under-explored crates; otherwise stop at 9.
