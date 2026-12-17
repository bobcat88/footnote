# ADR 0021: Evaluation of splitting built-in tree-sitter grammars into `#388` plugins

Accepted 16 December 2026. Issue `#651` (follow-up to [ADR 0017](0017-light-first-install-and-side-downloads.md)).

**Decision:** **No-Go** on splitting any of the 7 built-in tree-sitter grammars (`typescript`, `rust`, `c`, `python`, `java`, `javascript`, `go`) into `#388` dynamic plugins. Keep all 7 built-in for zero-regression cold-start indexing and offline everyday repo coverage; reserve `#388` grammar plugins for heavy or specialized grammars such as `lang-cpp` (`#386`) and future additions like `csharp` (`#302`).

---

## Context

[ADR 0017](0017-light-first-install-and-side-downloads.md) recorded `11.35 MiB` pre-link `.rlib` size for `tree-sitter` plus its 7 built-in C grammars in [`crates/code/Cargo.toml`](../../crates/code/Cargo.toml), and flagged a post-`#386` follow-up (`#651`) to measure the actual stripped release binary contribution of each grammar and evaluate whether `tree-sitter-typescript` or other grammars should follow `lang-cpp` ([`crates/lang-cpp/Cargo.toml`](../../crates/lang-cpp/Cargo.toml), [`crates/code/src/ts/cpp_plugin.rs`](../../crates/code/src/ts/cpp_plugin.rs)) into signed `#388` side-download plugins.

All 7 built-in grammars are used directly by [`crates/code/src/ts/mod.rs`](../../crates/code/src/ts/mod.rs) for indexing, and 6 of the 7 (`rust`, `typescript`/`tsx`, `javascript`, `python`, `java`, `go`) are also used by the AST refactor planner in [`crates/code/src/refactor/mod.rs`](../../crates/code/src/refactor/mod.rs).

---

## Measured Windows release binary contribution

Measured on Windows `x86_64` (`0.27.0`, `[profile.release]`: `opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `--locked`) built into `D:\t\fn-651` with MSVC `/MAP` (`footnote.map`) symbol/object attribution:

- **Stripped `footnote.exe`:** `53,348,352 B` (`50.88 MiB`).
- **ICF overlap note:** Only `5,853 B` across the binary are ICF-shared between `tree_sitter*` objects and non-`tree_sitter` objects.

| Grammar / Component | `.rlib` (pre-link) | Stripped `.text` | Stripped `.rdata` | `.data` + `.pdata` | Total stripped in `footnote.exe` | % of `footnote.exe` |
|---|---:|---:|---:|---:|---:|---:|
| `tree-sitter-typescript` (TS + TSX) | 3,520,898 B | 47,104 B | 2,786,884 B | 716 B | **2,834,704 B** (2.70 MiB) | **5.31%** |
| `tree-sitter-rust` | 1,428,596 B | 19,504 B | 1,088,108 B | 60 B | **1,107,672 B** (1.06 MiB) | **2.08%** |
| `tree-sitter-c` | 910,118 B | 57,228 B | 555,872 B | 36 B | **613,136 B** (599 KiB) | **1.15%** |
| `tree-sitter-python` | 681,706 B | 17,264 B | 436,512 B | 84 B | **453,860 B** (443 KiB) | **0.85%** |
| `tree-sitter-java` | 680,122 B | 16,808 B | 381,160 B | 11,608 B | **409,576 B** (400 KiB) | **0.77%** |
| `tree-sitter-javascript` | 639,232 B | 22,448 B | 382,656 B | 72 B | **405,176 B** (396 KiB) | **0.76%** |
| `tree-sitter-go` | 395,246 B | 10,900 B | 202,672 B | 24 B | **213,596 B** (209 KiB) | **0.40%** |
| **Sum of 7 built-in grammars** | **8,255,918 B** | **191,256 B** | **5,833,864 B** | **12,600 B** | **6,037,720 B** (5.76 MiB) | **11.32%** |
| `tree-sitter` core (`0.27.2`) | 1,521,298 B | 116,589 B | 32,748 B | 2,680 B | **152,017 B** (148 KiB) | **0.28%** |
| `lang-cpp` (`footnote_lang_cpp.dll`, `#386`) | — | — | — | — | **3,526,144 B** (3.36 MiB, side DLL) | *(6.61% equiv.)* |

### Key observations from the measurements

1. **6 of the 7 built-in grammars are small (`0.20–1.06 MiB` stripped):** `go` (`0.40%`), `javascript` (`0.76%`), `java` (`0.77%`), `python` (`0.85%`), `c` (`1.15%`), and `rust` (`2.08%`) together account for `3,203,016 B` (`3.05 MiB`, `6.00%` of `footnote.exe`). Splitting any individual grammar in this group saves at most `~1.06 MiB`.
2. **`tree-sitter-typescript` (`2,834,704 B` / `2.70 MiB` / `5.31%`) is actually two parsers:** MSVC `/MAP` object attribution shows `1,433,280 B` (`parser.o`) + `1,492 B` (`scanner.o`) for TypeScript and `1,400,272 B` (`parser.o`) + `1,492 B` (`scanner.o`) for TSX. Even combined, it is smaller than `footnote_lang_cpp.dll` (`3,526,144 B`) and ~8x smaller than the `ort-dynamic` savings (`−21.50 MiB` / `−42.99%`, [ADR 0018](0018-onnx-runtime-dynamic-plugin.md)).
3. **Combined footprint is bounded:** All 7 grammars together represent `5.76 MiB` (`11.32%`) of `footnote.exe`, and `96.6%` of those bytes (`5.83 MiB`) are read-only `.rdata` parse tables that the OS demand-pages only when a language is parsed.

---

## Cold-start indexing latency and UX trade-offs

| Aspect | Built-in static grammar (`.rdata`) | `#388` dynamic plugin (`cpp_plugin.rs` pattern) |
|---|---|---|
| **First-use initialization** | Zero syscalls; static `TSLanguage` pointer in `.rdata` | `no_links` path checks, policy check, `installed.json` receipt parse, streamed SHA-256 verification of multi-MB DLL, `LoadLibrary`/`dlopen`, ABI & symbol lookup |
| **Non-matching repos** | OS does not fault unused `.rdata` parse-table pages into RAM | Zero cost (plugin not loaded unless files are detected) |
| **Offline first-run UX** | Works out of the box for `code-index`, `code-map`, `code-impact`, and `refactor` | Requires prior `footnote plugins install <id> --yes` or network download; otherwise files are skipped |
| **Release & CI matrix** | Zero extra per-OS release artifacts | Requires building, signing (Ed25519), and publishing 4 platform shared libraries per grammar |

Because `ts.rs` and `refactor/mod.rs` expect everyday languages (`typescript`/`javascript`, `rust`, `python`, `go`, `c`, `java`) to work offline with zero setup, converting any of them to `#388` plugins would either regress first-run offline completeness or add cold-start verification/loading overhead on every default repository.

---

## Decision

1. **No-Go on splitting the 7 built-in grammars:**
   - Keep `tree-sitter-typescript`, `tree-sitter-rust`, `tree-sitter-c`, `tree-sitter-python`, `tree-sitter-java`, `tree-sitter-javascript`, and `tree-sitter-go` statically linked in [`crates/code/Cargo.toml`](../../crates/code/Cargo.toml).
   - **Zero regression guarantee:** Default repositories experience zero change to cold-start `code-index` latency, zero extra disk I/O or DLL verification on startup, and uninterrupted offline code-graph and AST refactoring support.
2. **Adopt a clear split threshold for additional grammars:**
   - **Built-in:** Core everyday languages already in the default 7 (`<= ~1.5 MiB` per parser, or `typescript` TS+TSX at `2.70 MiB`).
   - **`#388` dynamic plugins:** Heavy or specialized grammars outside the core 7—already established by `lang-cpp` (`#386`, `3,526,144 B` DLL via [`crates/lang-cpp/src/lib.rs`](../../crates/lang-cpp/src/lib.rs) and [`crates/code/src/ts/cpp_plugin.rs`](../../crates/code/src/ts/cpp_plugin.rs)) and the planned pattern for future grammars such as `csharp` (`#302`). Any new grammar adding `>= ~2.0 MiB` stripped or serving a specialized ecosystem must ship as a `#388` plugin rather than inflating `footnote.exe`.
3. **Trigger to revisit:**
   - Re-evaluate splitting `tree-sitter-typescript` only if `ort-dynamic` ([ADR 0018](0018-onnx-runtime-dynamic-plugin.md)) becomes the default *and* binary-size targets require reclaiming `~2.7 MiB`, or if a future `tree-sitter-typescript` upgrade pushes its stripped footprint past `~4 MiB`.
