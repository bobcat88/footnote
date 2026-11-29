# ADR 0011: Keep Footnote's Two-Tier Code Graph Over Bespoke Language-Native Impact Tool Adapters

Accepted 26 November 2026. Issue `#147` (parent `#5`; related `#12`, `#68`), companion to [`docs/CODE-GRAPH-DESIGN.md`](../CODE-GRAPH-DESIGN.md) and [`BENCHMARKS.md`](../../BENCHMARKS.md) (`COD-13`).

## Context

`footnote code-impact` (symbol mode and `--diff` mode in [`crates/code/src/lib.rs`](../../crates/code/src/lib.rs)) uses a two-tier SQLite call graph:

1. **Default tier (`tree-sitter`):** zero-build local parsing plus Footnote's intra-repo resolution rules (`receiver_type`, inheritance walk, local `return_type`).
2. **Compiler-upgraded tier (opt-in SCIP):** `rust-analyzer scip`, `@sourcegraph/scip-typescript`, `@sourcegraph/scip-python`, or a user-supplied SCIP overlay via `FOOTNOTE_CODE_SCIP=<file>`.

Issue `#147` evaluates whether integrating external language-native impact, affected-test selection, or bug-targeting tools alongside or beneath `footnote code-impact` across **Rust, Python, TypeScript/JavaScript, and Java** provides enough accuracy improvement to outweigh dependency weight, security risk, workspace mutation, install friction, and latency overhead.

### Pre-registered adoption gates

An external tool or adapter earns adoption (or a follow-up adapter issue under `#5`) only if it clears all three gates:

1. **Supply chain, license, safety, and fallback:** permissive license (MIT, Apache-2.0, BSD, or ISC — no copyleft runtime dependency), no mandatory new runtime or package manager in Footnote's single binary, non-executing static analysis (no running untrusted repository code or leaving workspace edits behind), and clean fallback to Footnote's zero-build `tree-sitter` graph when unavailable.
2. **Measured accuracy lift:** `>= +0.10` F1 improvement on affected-test or caller targeting over Footnote's existing two-tier stack (`tree-sitter` + SCIP upgrade), excluding recall drops caused solely by bugs inside Footnote's own SQLite query layer.
3. **Operational ergonomics:** interactive query latency `<= 250 ms` warm p50, acceptable cold/warm rebuild times on Windows, macOS, and Linux, and no requirement for a full workspace compilation or Maven/Gradle classpath where Footnote currently works zero-build.

---

## Environment, Toolchains, and Protocol

Measured 26 November 2026 on a single Windows 11 workstation (Intel Core Ultra 7 270K Plus, 24 cores / 24 logical CPUs, `47.4 GiB` RAM) using isolated `FOOTNOTE_STATE_DIR` directories in `%TEMP%`.

- **Binary under test:** `footnote 0.12.0` built once via `cargo build --locked --release` (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`), SHA-256 `0F1560E3AB39CF4A5F43F423CB743CD8BE6BBC2119F8887561EA0929DAD93F31`.
- **Installed local tools benchmarked directly:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `rust-analyzer 1.100.0 (0ef1bc386 2026-11-09)`, `@sourcegraph/scip-typescript 0.6.2` (bundling `typescript 6.0.3`), `@sourcegraph/scip-python 0.6.8`, Eclipse Adoptium `javac 21.0.13.1` / `java 21.0.13.1`, `Python 3.12.10`, `Node.js v26.13.1`, and `ripgrep` (`rg`).
- **Pre-existing non-functional local binary inspected:** `scip-java` at `%LOCALAPPDATA%\Programs\scip-java\scip-java` (`84,813,734 B`), a POSIX `#!/usr/bin/env sh` launcher that fails in native Windows PowerShell (`Cannot run a document in the middle of a pipeline`).
- **Surveyed tools (not installed locally — clearly labeled in tables):** `cargo-nextest` (`Apache-2.0 OR MIT`), `cargo-mutants` (`MIT`), `pytest-testmon` (`MIT`), `pyright` (`MIT`), `ruff` (`MIT`), `tach` (`MIT`), `vitest` (`MIT`), `jest` (`MIT`), `knip` (`ISC`), `ts-morph` (`MIT`), `scip-java` (`Apache-2.0`), and `eclipse.jdt.ls` (`EPL-2.0`).

### Three ground-truth answer keys

1. **Mutation-broken test oracle:** inject a single deterministic semantic fault into each target function/method and record the exact set of failing test files.
2. **Compiler / bytecode / language API oracle:** compare callers and affected tests against `rust-analyzer scip`, `cargo check --tests` signature-break errors, TypeScript `6.0.3` Compiler API (`createLanguageService.findReferences`), `javac 21` Compiler Tree API + Class Hierarchy Analysis (CHA), `javap -c` bytecode CHA, Python `ast` transitive import closure, and Python `sys.settrace` dynamic runtime tracing.
3. **Real git history co-change replay:** replay `11` real commits from `johanproust/footnote` (`6` Rust, `4` JavaScript launcher, `1` Python) via `footnote code-impact --diff` at `<C>~1` against co-changed files and test files in `<C>`.

### Measurement caveats

- **Background load:** the clean sequential timing pass ran with zero competing Cargo builds at `37% -> 34%` Windows system CPU load (`1` cold build, median of `3` warm rebuilds, `10` timed `code-impact` runs for `p50`/`p95`, and `5` timed `--diff` runs for `p50`).
- **Cargo default fail-fast on Rust root integration tests:** during root integration mutation runs (`cargo test --locked --test audit --test config --test lean_graph_reads --test code`), Cargo's default fail-fast stopped after `tests/audit.rs` failed on `hex_lower`, `hash`, and `bounded_read` before executing `tests/lean_graph_reads.rs`. Accordingly, `tests/lean_graph_reads.rs` predictions on those three symbols are reported explicitly alongside that stop caveat rather than treated as guaranteed false positives.
- **Fixture scale:** `py-scripts` (`26` `.py` files, `24` real unit tests), `js-launcher` (`47` files, `15` test files / `68` real tests), and `rust-repo` (`johanproust/footnote`, `230` source files) are real codebases; `py-multi`, `ts-multi`, and `java-repo` are compact multi-module fixtures designed to stress inheritance, overloads, path aliases, barrel re-exports, generics, and dispatch tables, complemented by existing large-repo Java `javac` receipts (`BENCHMARKS.md` `C3`).

---

## Clean Sequential Index, Query Latency, and Footprint

| Repository (source files / bytes) | Tier (`origin`) | Cold index | Warm index (median of 3) | `code-impact` p50 / p95 | `--diff` p50 | SQLite DB (`×` source) | Symbols / Refs |
|---|---|---:|---:|---:|---:|---:|---:|
| `rust_repo` (`230` / `5,385,556 B`) | `base_ts` (`resolved`) | `2,119.9 ms` | `2,141.0 ms` | `10.7 / 12.1 ms` | `128.7 ms` | `5,947,392 B` (`1.1×`) | `4,423` / `9,611` |
| `rust_repo` (`230` / `5,385,556 B`) | `rust-analyzer scip` (`compiler`) | `7,867.5 ms`* | `7,858.4 ms` | `11.2 / 11.8 ms` | `132.9 ms` | `3,485,696 B` (`0.7×`) | `6,479` / `20,802` |
| `py_scripts` (`26` `.py` / `217,413 B`; `64` idx) | `base_ts` (`resolved`) | `965.8 ms` | `1,329.3 ms` | `10.8 / 12.0 ms` | `103.5 ms` | `499,712 B` (`2.3×`) | `499` / `725` |
| `py_scripts` (`26` `.py` / `217,413 B`; `64` idx) | `scip-python 0.6.8` (`compiler`) | `4,136.3 ms` | `4,718.1 ms` | `11.6 / 12.1 ms` | `110.5 ms` | `552,960 B` (`2.5×`) | `922` / `2,122` |
| `py_multi` (`9` / `3,423 B`) | `base_ts` (`resolved`) | `548.5 ms` | `574.5 ms` | `10.2 / 10.7 ms` | `97.8 ms` | `77,824 B` (`22.7×`) | `25` / `20` |
| `py_multi` (`9` / `3,423 B`) | `scip-python 0.6.8` (`compiler`) | `1,582.9 ms` | `1,899.3 ms` | `11.0 / 21.2 ms` | `96.4 ms` | `94,208 B` (`27.5×`) | `64` / `103` |
| `js_launcher` (`47` / `510,338 B`) | `base_ts` (`resolved`) | `804.6 ms` | `779.0 ms` | `11.4 / 12.9 ms` | `98.4 ms` | `368,640 B` (`0.7×`) | `415` / `803` |
| `js_launcher` (`47` / `510,338 B`) | `scip-typescript 0.6.2` (`compiler`) | `2,127.7 ms` | `2,021.4 ms` | `10.9 / 12.1 ms` | `109.3 ms` | `1,159,168 B` (`2.3×`) | `3,969` / `2,733` |
| `ts_multi` (`8` / `2,659 B`) | `base_ts` (`resolved`) | `667.4 ms` | `659.1 ms` | `11.3 / 12.3 ms` | `114.1 ms` | `77,824 B` (`29.3×`) | `14` / `6` |
| `ts_multi` (`8` / `2,659 B`) | `scip-typescript 0.6.2` (`compiler`) | `1,058.2 ms` | `1,083.8 ms` | `11.6 / 11.9 ms` | `112.9 ms` | `77,824 B` (`29.3×`) | `40` / `67` |
| `java_repo` (`13` / `6,875 B`) | `base_ts` (`resolved`) | `517.5 ms` | `571.6 ms` | `11.4 / 12.2 ms` | `109.8 ms` | `86,016 B` (`12.5×`) | `37` / `24` |

*\*First cold `rust-analyzer scip` run on the fresh Rust clone before OS/Cargo cache warm-up took `26,416.8 ms` (`26.4 s`); subsequent clean-state rebuilds completed in `7,867.5 ms`.*

Every `footnote code-impact` query stays between **`10.2 ms` and `11.6 ms` p50** (`<= 21.2 ms` p95) regardless of language or tier, and `code-impact --diff` stays within **`96.4–132.9 ms` p50**.

---

## Per-Language Head-to-Head Findings

### 1. Rust (`johanproust/footnote`, 8 targets across `crates/core` and `crates/code`)

Targets tested: `hex_lower`, `hash`, `map_with_spec`, `bounded_read`, `parse_unified_diff`, `estimate_tokens`, `parse_symbol_query`, `is_test_caller`. (`rust-analyzer scip` stored `17,992` compiler refs + `2,810` resolved polyglot refs = `20,802` total.)

| Engine / Mode | Benchmark scope | TP / FP / FN | Precision | Recall | F1 | Latency / Cost |
|---|---|---:|---:|---:|---:|---|
| `footnote` `base_ts` vs `rust-analyzer` (`depth=3`) | Caller `(name, path)` | `450 / 58 / 202` | `0.886` | `0.690` | `0.776` | `10.7 ms` p50 |
| `footnote` `base_ts` vs `rust-analyzer` (`depth=3`) | Caller file paths | `111 / 8 / 38` | `0.933` | `0.745` | `0.828` | `10.7 ms` p50 |
| `footnote` `rust-analyzer` (`.tests` only) | All test-bearing files (mutation truth) | `1 / 2 / 11` | `0.333` | `0.083` | `0.133` | `11.2 ms` p50 |
| `footnote` `rust-analyzer` (`callers+tests`) | All test-bearing files (mutation truth) | `6 / 14 / 6` | `0.300` | `0.500` | `0.375` | `5/5` inline unit test files hit |
| `footnote` `base_ts` (`callers+tests`) | All test-bearing files (mutation truth) | `5 / 14 / 7` | `0.263` | `0.417` | `0.323` | `4/5` inline unit test files hit |
| `cargo check --workspace --tests` (sig-break) | All test-bearing files (mutation truth) | `5 / 2 / 7` | `0.714` | `0.417` | `0.526` | `446.9–787.5 ms` inc. (`233.8–415.8 ms` pkg) |
| `footnote` `base_ts` / `rust-analyzer` (`.tests`) | Root integration tests only | `1 / 2 / 6` | `0.333` | `0.143` | `0.200` | Stops at `audit.rs` before `lean_graph_reads.rs` |
| `rg` lexical grep | Root integration tests only | `1 / 0 / 6` | `1.000` | `0.143` | `0.250` | `11.2–15.7 ms` |

Key observations:
- **Most `base_ts` "false positives" vs `rust-analyzer scip` are real calls omitted by default SCIP:** default `rust-analyzer scip` skips non-enabled feature blocks (`#[cfg(feature = "llama")]` / `#[ignore]` files such as `crates/search/tests/gpu_embedding.rs` and `model2vec_bench.rs`), whereas `tree-sitter` parses and resolves them.
- **Why `cargo check --tests` fails as an impact tool (`0.526` F1):** mutating a signature only surfaces direct 1-hop type errors (`0` transitive hops), edits workspace files, and **halts on the first failing upstream crate** — e.g., breaking `hash` in `crates/core` aborted compilation in `crates/core/src/audit.rs`, producing `0` diagnostics for downstream `crates/code`, `src/`, and `tests/`.
- **Why CLI subprocess integration tests remain invisible to static call graphs:** `tests/code.rs`, `tests/audit.rs`, `tests/mcp.rs`, and `tests/memory.rs` spawn `cargo_bin!("footnote")` subprocesses; no static Rust analyzer can link a helper inside `crates/core` across an OS process boundary to `tests/code.rs`.
- **Internal classification bug in `crates/code/src/lib.rs:973-979`:** `is_test_caller(file, name)` classifies inline Rust `#[test]` unit tests inside `src/*.rs` `mod tests` (whose names rarely start with `test_`, e.g., `maps_windows_host_path_to_container_prefix`) under `callers` instead of `tests`. Counting `callers+tests` hits **`5 / 5`** mutated crate unit-test files under `rust-analyzer`, while `.tests` hits `0 / 5`.

**Verdict (Rust):** **Keep/Fallback** `tree-sitter` base + existing `rust-analyzer scip` opt-in upgrade. **Skip** `cargo-nextest` (crate-level `rdeps` only), `cargo-mutants` (slow CI mutation oracle), live `rust-analyzer` LSP daemon (same underlying analyzer as `rust-analyzer scip`, heavy resident RAM), and any `cargo check` signature-break adapter.

---

### 2. Python (`py-scripts` 24 real unit tests + `py-multi` 6 tests with inheritance & `HANDLERS[kind]` dispatch)

| Corpus | Method | TP / FP / FN | Precision | Recall | F1 | Build / Cold / Query time |
|---|---|---:|---:|---:|---:|---|
| `py-scripts` (`8` targets) | `footnote` `base_ts` (`.tests` / DB) | `8 / 0 / 0` | `1.000` | `1.000` | `1.000` | `965.8 ms` cold / `10.8 ms` q p50 |
| `py-scripts` (`8` targets) | `footnote` `scip-python 0.6.8` | `8 / 0 / 0` | `1.000` | `1.000` | `1.000` | `4,136.3 ms` cold / `11.6 ms` q p50 |
| `py-scripts` (`8` targets) | Python `ast` import closure | `8 / 0 / 0` | `1.000` | `1.000` | `1.000` | `56.2 ms` full AST build |
| `py-scripts` (`8` targets) | Python `sys.settrace` coverage | `8 / 0 / 0` | `1.000` | `1.000` | `1.000` | `25,645.0 ms` trace build (**`136×`** slower than `188.2 ms` suite) |
| `py-multi` (`5` targets) | `footnote` `base_ts` (`.tests` / DB) | `6 / 0 / 1` | `1.000` | `0.857` | `0.923` | `548.5 ms` cold / `10.2 ms` q p50 |
| `py-multi` (`5` targets) | `footnote` `scip-python 0.6.8` | `6 / 0 / 1` | `1.000` | `0.857` | `0.923` | `1,582.9 ms` cold / `11.0 ms` q p50 |
| `py-multi` (`5` targets) | Python `ast` import closure | `7 / 0 / 0` | `1.000` | `1.000` | `1.000` | `4.1 ms` AST build (file-level imports) |
| `py-multi` (`5` targets) | Python `sys.settrace` coverage | `7 / 0 / 0` | `1.000` | `1.000` | `1.000` | `45.2 ms` trace build (`19×` slower than `2.4 ms` suite) |

Key observations:
- Both `base_ts` and `scip-python` reach `1.000` F1 on `py-scripts` and `0.923` F1 on `py-multi` (correctly resolving `BaseProcessor` / `StrictProcessor` inheritance; missing only dynamic `HANDLERS[kind]` dict dispatch).
- Dynamic execution tracing (`sys.settrace` / `pytest-testmon`) catches `HANDLERS[kind]` (`7/7`), but requires executing untrusted project code, writes `.testmondata` artifacts, returns zero non-test callers, and costs **`25.6 s` vs `188.2 ms`** just to record cold traces on `py-scripts`.
- Running `scip-python` directly on Windows crashed with `SyntaxError: Invalid regular expression: /\/g` in `PythonEnvironment.ts:4`, confirming Footnote's shipped [`crates/code/src/scip_python_windows.cjs`](../../crates/code/src/scip_python_windows.cjs) + `without_python_stub()` shims are essential and sufficient.

**Verdict (Python):** **Keep/Fallback** `tree-sitter` base + existing `scip-python` opt-in upgrade (with Windows shims). **Skip** `pytest-testmon` / coverage tracing (untrusted code execution, zero non-test callers, severe tracing overhead) and standalone `pyright` / `ast` / `ruff` / `tach` adapters (`scip-python` already embeds Pyright, and import graphs yield file-level coarse edges with no symbol callers).

---

### 3. TypeScript & JavaScript (`js-launcher` 15 real test files / 68 tests + `ts-multi` 3 test files)

| Corpus | Method | TP / FP / FN | Precision | Recall | F1 | Notes / Latency |
|---|---|---:|---:|---:|---:|---|
| `js-launcher` (`8` targets) | `footnote` `base_ts` `code-impact` `.tests` | `0 / 0 / 10` | `—` (`1.0*`) | **`0.000`** | **`0.000`** | Dropped by `INNER JOIN` on `caller_id` |
| `js-launcher` (`8` targets) | `footnote` `base_ts` **DB `refs` (incl. `caller_id IS NULL`)** | `10 / 0 / 0` | **`1.000`** | **`1.000`** | **`1.000`** | `11.4 ms` query p50 (`257/803` test refs had `NULL` caller) |
| `js-launcher` (`8` targets) | `footnote` `scip-typescript` `code-impact` `.tests` | `0 / 0 / 10` | `—` (`1.0*`) | **`0.000`** | **`0.000`** | Dropped by `INNER JOIN` on `caller_id` |
| `js-launcher` (`8` targets) | `footnote` `scip-typescript` **DB `refs` (incl. `caller_id IS NULL`)** | `10 / 0 / 0` | **`1.000`** | **`1.000`** | **`1.000`** | `10.9 ms` query p50 (`654/2,733` test refs had `NULL` caller) |
| `js-launcher` (`8` targets) | `TS 6.0.3` Compiler API (`findReferences`) | `10 / 0 / 0` | `1.000` | `1.000` | `1.000` | `368.1 ms` build; `207.7 ms` 1st / `8.7 ms` med query |
| `js-launcher` (`8` targets) | ESM `import` closure | `10 / 0 / 0` | `1.000` | `1.000` | `1.000` | `7.2 ms` parse (vs `1,732.2 ms` `node --test` loop) |
| `ts-multi` (`5` targets) | `footnote` `base_ts` `impact()` `.tests` | `2 / 0 / 5` | `1.000` | `0.286` | `0.444` | Misses barrel `src/index.ts`, `@/*`, `DISPATCH` |
| `ts-multi` (`5` targets) | `footnote` `base_ts` **DB `refs` (incl. `NULL`)** | `3 / 0 / 4` | `1.000` | `0.429` | `0.600` | Top-level test refs recovered; misses barrel alias |
| `ts-multi` (`5` targets) | `footnote` `scip-typescript` `impact()` `.tests` | `4 / 0 / 3` | `1.000` | `0.571` | `0.727` | Drops top-level `test()` callbacks |
| `ts-multi` (`5` targets) | `footnote` `scip-typescript` **DB `refs` (incl. `NULL`)** | `6 / 0 / 1` | **`1.000`** | **`0.857`** | **`0.923`** | **Beats TS Compiler API (`0.833`)**; misses only `DISPATCH[kind]` |
| `ts-multi` (`5` targets) | `TS 6.0.3` Compiler API (`findReferences`) | `5 / 0 / 2` | `1.000` | `0.714` | `0.833` | `130.1 ms` build / `3.3 ms` med q; misses `src/index.ts` barrel & `DISPATCH` |
| `ts-multi` (`5` targets) | ESM `import` closure | `7 / 1 / 0` | `0.875` | `1.000` | `0.933` | `1.0 ms` parse; `1` barrel false positive (`core.test.ts` on `parseRecord`) |

*Precision on an empty prediction set (`TP=0, FP=0`) is convention-defined; recall is `0.000`.*

Key observations — **critical internal finding (no external tool needed):**
- On `js-launcher` across **all impacted source+JSX+test files**, `scip-typescript` DB `refs` (including `caller_id IS NULL`) achieved `TP = 36, FP = 5, FN = 1` vs TS Compiler API (`R = 0.973`), where the 5 extra edges were real JSX callers (`src/App.jsx`, `src/main.jsx`) and the 1 miss was `num` in `src/Skills.jsx`.
- On `ts-multi`, Footnote's existing `scip-typescript` SQLite DB (`0.923` F1) **already beats a custom TypeScript `6.0.3` Compiler API `findReferences` tool (`0.833` F1)** because `scip-typescript` follows barrel re-exports in `src/index.ts` (`parseRecord -> tests/score.test.ts`), whereas single-hop `findReferences` stops at the barrel file!
- The only reason `footnote code-impact` returned `0 / 10` on `js-launcher` and `4 / 7` on `ts-multi` is a **1-line SQLite join choice in [`crates/code/src/lib.rs:1001,1504`](../../crates/code/src/lib.rs#L1000-L1002):** `impact()` and `impact_from_diff()` use `JOIN symbols cs ON cs.id = r.caller_id`, silently discarding references where `caller_id IS NULL` — which covers **`654 / 2,733`** (`scip-typescript`) and **`257 / 803`** (`base_ts`) test-file references inside `js-launcher`'s anonymous `node:test` callbacks (`test("...", () => ...)`). Notably, [`file_dependents()` (`crates/code/src/lib.rs:752`)](../../crates/code/src/lib.rs#L752-L770) already keeps `caller_id IS NULL` references via `JOIN files rf ON rf.id = r.file_id`.

**Verdict (TypeScript / JavaScript):** **Keep/Fallback** `tree-sitter` base + existing `scip-typescript` opt-in upgrade. **Skip** `vitest --changed`, `jest --findRelatedTests` (require repo `node_modules`, return file-level test lists only), standalone TS Compiler API / `ts-morph` (`scip-typescript` already outperforms single-hop `findReferences` through barrels), and `knip` (dead-code finder, not reverse impact).

---

### 4. Java (`java-repo` 13 files / 4 test classes + shipped large-repo `javac` oracle `C3`)

| Corpus | Method | Scope | TP / FP / FN | Precision | Recall | F1 | Latency / Notes |
|---|---|---|---:|---:|---:|---:|---|
| `java-repo` (`6` targets) | `footnote` `base_ts` (`tree-sitter`) | Affected tests (mutation truth) | `10 / 1 / 4` | `0.909` | `0.714` | `0.800` | Zero JDK/classpath, `11.4 ms` q p50 (`517.5 ms` cold) |
| `java-repo` (`6` targets) | `footnote` `base_ts` + `GUESSES=1` | Affected tests (mutation truth) | `10 / 1 / 4` | `0.909` | `0.714` | `0.800` | `11.0 ms` q p50; identical predictions |
| `java-repo` (`6` targets) | `footnote` `base_ts` vs `javac`+CHA | Callers `(class, method)` excl. runner | `19 / 2 / 9` | `0.905` | `0.679` | `0.776` | Same-name `format` & `total` edge gaps |
| `java-repo` (`6` targets) | `javac 21` Compiler Tree API + CHA | Affected tests (mutation truth) | `14 / 0 / 0` | `1.000` | `1.000` | `1.000` | `380.9 ms` cold / `377.4 ms` warm; requires build classpath |
| `java-repo` (`6` targets) | `javap -c` bytecode CHA | Affected tests (mutation truth) | `12 / 0 / 2` | `1.000` | `0.857` | `0.923` | `637.1 ms` compile+disasm (baseline build+test `514.7 ms`); requires `.class` |
| `gson` / `jsoup` / `commons-lang` / `Spring` (`C3`) | `footnote` `base_ts` vs `javac` (`CODE-GRAPH-DESIGN.md`) | Real Java repos (zero classpath) | `—` | **`1.00`** | **`0.70–0.85`** | `—` | `0.5 s` (`gson`), `0.7 s` (`jsoup`), `2.0 s` (`commons-lang`), `4.7 s` (`Spring`, `2,057` files) |

Key observations:
- On `java-repo`, zero-build `base_ts` achieved `0.800` affected-test F1 (`0.776` caller F1) with `0` JDK calls and `0` compiled `.class` artifacts. Its `4` misses trace to equal-arity overloads (`require(Object, Supplier)` vs `require(Object, String)`), generic chained receivers (`List<Order>.get(i).total()`), and abstract template dispatch (`AbstractFormatter.formatBody` -> `JsonFormatter.formatBody`); its `1` FP occurred because `code-impact format` seeded both `format` overloads. `javap -c` hit `12/14` (`0.923` F1, missing `MemoryRepository.save` through `CachedRepository` bytecode bridge edge), while `javac` Compiler Tree API + CHA hit `14/14` (`1.000` F1).
- On real-world Java repositories (`Maven` / `Gradle`), neither `javac` Tree API nor `javap -c` can run zero-build: both require resolving external JAR dependency classpaths or compiling `.class` output first, and JDK tooling brings a `GPL-2.0-with-Classpath-exception` runtime outside Footnote's single binary.
- `scip-java` (Apache-2.0) ships an `84.8 MB` POSIX shell launcher that does not run natively in Windows PowerShell, while `FOOTNOTE_CODE_SCIP=<file>` already lets Linux/macOS/CI pipelines import pre-built `scip-java` indexes with zero runtime coupling. `eclipse.jdt.ls` (`EPL-2.0`) requires a stateful JVM language server + workspace build import.

**Verdict (Java):** **Keep/Fallback** zero-build receiver-typed `tree-sitter` default + existing `FOOTNOTE_CODE_SCIP=<file>` overlay for pre-built `scip-java` indexes. **Skip** bespoke `javac`, `javap -c`, managed Windows `scip-java`, and `eclipse.jdt.ls` adapters.

---

### 5. Real Historical Git Co-Change Replay (`11` commits on `johanproust/footnote`)

Each commit `<C>` was indexed at `<C>~1` and queried via `footnote code-impact --diff` (comparing diff-changed symbols against actual existing co-changed files and test files in `<C>`):

| Language | Commits tested | `code-impact --diff` `.tests` hits on existing tests | DB `refs` (incl. `caller_id IS NULL`) hits | Why missed or hit |
|---|---:|---:|---:|---|
| **Rust** | `6` (`cb38ba7`, `7638877`, `4eca886`, `e9eeb77`, `da8439c`, `dcc3505`) | `0 / 5` commits with existing tests (`8` files) | `0 / 5` | Binary-crate edits (`src/mcp.rs`, `src/hook.rs`, `src/find.rs`, `src/app.rs`) only reach `tests/*.rs` across CLI subprocess (`Command::new`) or Tauri IPC boundaries |
| **JS launcher** | `4` (`cb38ba7`, `5fc338e`, `da8439c`, `dcc3505`) | **`0 / 3`** edits to existing fns (`0 / 4` all) | **`3 / 3` (`100%`)** (`layout.test.js`, `models.test.js`, `corpora.test.js`) | Existing functions are directly exercised inside `test()` callbacks with `caller_id IS NULL`; `da8439c` added brand-new functions (`activeIndexJobs`, `corporaDirView`) absent at `<C>~1` |
| **Python** | `1` (`301108c`) | `0 / 1` (`scripts/test_next_version.py`) | `0 / 1` | `test_next_version.py` loads `scripts/next-version.py` dynamically via `importlib.util.spec_from_file_location` (hyphenated script name) |

---

## Master Tool & Decision Matrix

| Tool / Tier | Lang(s) | Status in eval | Impact F1 / Accuracy | Cold / Warm / Query speed | Install & build friction | License | Code-exec / Security posture | Decision |
|---|---|---|---|---|---|---|---|---|
| Footnote `tree-sitter` base | All | **Measured** | `0.776` Rust caller, `1.000` py-scripts / `0.923` py-multi, `1.000` js-launcher DB / `0.600` ts-multi DB, `0.800` Java test | `0.52–2.12 s` cold, `0.57–2.14 s` warm, **`10.2–11.4 ms`** q | Zero install, zero build | `Apache-2.0` / `MIT` | Pure static AST + SQLite | **KEEP (Default + Fallback)** |
| `rust-analyzer scip` (opt-in tier) | Rust | **Measured** | Caller ref truth; `5/5` broken inline crate unit-test files | `26.4 s` 1st / `7.87 s` cold / `7.86 s` warm, **`11.2 ms`** q | External `rust-analyzer`; needs valid `Cargo.toml` | `Apache-2.0 OR MIT` | Runs Cargo metadata/proc-macros on project | **KEEP (Opt-in SCIP)** |
| `scip-python 0.6.8` (opt-in tier) | Python | **Measured** | `1.000` py-scripts, `0.923` py-multi (`1,514` vs `3,043` unres refs) | `1.58–4.14 s` cold, `1.90–4.72 s` warm, **`11.0–11.6 ms`** q | External Node CLI; needs Footnote Win shims | `Apache-2.0` | Static Pyright AST analysis | **KEEP (Opt-in SCIP)** |
| `scip-typescript 0.6.2` (opt-in tier) | TS / JS | **Measured** | **`1.000`** js-launcher DB, **`0.923`** ts-multi DB (beats TS API) | `1.06–2.13 s` cold, `1.08–2.02 s` warm, **`10.9–11.6 ms`** q | External Node CLI | `Apache-2.0` | Static TypeScript compiler analysis | **KEEP (Opt-in SCIP)** |
| `FOOTNOTE_CODE_SCIP=<file>` (`scip-java`) | Java / JVM | **Inspected** | Reads compiler-resolved SCIP (`scip-java` broken natively on Win PS) | Same SQLite query (`~11 ms`) | User supplies `index.scip` | `Apache-2.0` (`scip-java`) | Read-only protobuf ingest | **KEEP (Overlay)** |
| `cargo check --tests` (sig-break oracle) | Rust | **Measured** | `0.526` F1 (`0` multi-hop; stops at upstream crate break) | `71.4 s` cold; `447–788 ms` inc | Full Cargo toolchain + target dir | `MIT OR Apache-2.0` | Mutates files & builds build scripts | **SKIP** |
| `cargo-nextest` | Rust | **Surveyed** | Workspace crate `rdeps` only (no intra-crate fn graph) | Crate test scheduling overhead | Extra Cargo subcommand | `Apache-2.0 OR MIT` | Runs compiled test binaries | **SKIP** |
| `cargo-mutants` | Rust | **Surveyed** | Mutation testing (ground truth oracle, not fast query) | Minutes–hours per workspace | Extra Cargo subcommand | `MIT` | Repeatedly edits & executes code | **SKIP** |
| Live `rust-analyzer` LSP daemon | Rust | **Surveyed** | Same underlying analyzer as `rust-analyzer scip` | Long-lived multi-hundred-MB daemon | External binary + Cargo project | `Apache-2.0 OR MIT` | Runs Cargo proc-macros / build.rs | **SKIP** |
| `pytest-testmon` / `sys.settrace` | Python | **Measured** (`sys.settrace`) | `1.000` py-scripts, `1.000` py-multi (tests only; `0` callers) | `25.6 s` trace vs `0.19 s` suite (`136×`) | Needs Python venv + `.testmondata` | `MIT` | **Executes project test code** | **SKIP** |
| `pyright` / `ruff` / `tach` / `ast` | Python | **Measured** (`ast`) / **Surveyed** | `1.000` file-level (`ast`), `0` symbol callers beyond Pyright | `4–56 ms` (`ast`), `1–4 s` (`scip-python`) | Redundant with embedded Pyright | `MIT` | Static analysis | **SKIP** |
| `TS Compiler API 6.0.3` / `ts-morph` | TS / JS | **Measured** (TS API) / **Surveyed** | `1.000` js-launcher, `0.833` ts-multi (misses barrels) | `130–368 ms` build; `3–9 ms` q | Requires Node + TypeScript runtime | `Apache-2.0` / `MIT` | Pure compiler analysis (plus TS plugins) | **SKIP** |
| `vitest --changed` / `jest --findRelatedTests` / `knip` | TS / JS | **Surveyed** | File-level module graph (`vitest`/`jest`) or dead-code (`knip`) | Runner startup + module graph walk | Requires project `node_modules` | `MIT` / `MIT` / `ISC` | Config loading may run JS | **SKIP** |
| `javac 21` Compiler API + CHA | Java | **Measured** | `1.000` java-repo (`0.70–0.85` zero-build already on `C3`) | `381 ms` synthetic; requires full JAR classpath on Maven/Gradle | Full JDK + build-tool classpath | `GPL-2.0-with-Classpath` | Annotation processors run during compile | **SKIP** |
| `javap -c` bytecode CHA | Java | **Measured** | `0.923` java-repo | `637 ms` compile+disasm; requires compiled `.class` | Full JDK + prior `mvn`/`gradle` build | `GPL-2.0-with-Classpath` | Reads compiled bytecode (post-build) | **SKIP** |
| `eclipse.jdt.ls` (`jdtls`) | Java | **Surveyed** | Full IDE compiler references | Heavy JVM startup & project import | Separate JDK + JDT.LS install | `EPL-2.0` | Imports Maven/Gradle build scripts | **SKIP** |

---

## Internal Query-Layer Opportunities Identified (No External Tool Needed)

Benchmarking Footnote's SQLite index directly against language-native oracles uncovered two purely internal defects inside [`crates/code/src/lib.rs`](../../crates/code/src/lib.rs) that explain far more missing affected-test recall than any parser vs compiler gap:

1. **JS/TS `caller_id IS NULL` references dropped by `INNER JOIN` ([`crates/code/src/lib.rs:1001,1504`](../../crates/code/src/lib.rs#L999-L1003)):**
   - `impact()` and `impact_from_diff()` require `JOIN symbols cs ON cs.id = r.caller_id`, dropping every top-level module statement or anonymous callback (`test("...", () => ...)`) where `r.caller_id IS NULL`.
   - In `js-launcher`, `654 / 2,733` (`scip-typescript`) and `257 / 803` (`base_ts`) test-file references have `caller_id IS NULL`. Surfacing them recovers `js-launcher` from **`0.000` -> `1.000` F1 (`10 / 10`)**, `ts-multi` from **`0.727` -> `0.923` F1 (`6 / 7`)**, and historical JS commits from **`0 / 3` -> `3 / 3` (`100%`)**, matching `file_dependents()` ([`crates/code/src/lib.rs:752`](../../crates/code/src/lib.rs#L752-L770)) which already handles `caller_id IS NULL`.
2. **Rust inline `#[test]` functions classified outside `.tests` ([`crates/code/src/lib.rs:973-979`](../../crates/code/src/lib.rs#L973-L979)):**
   - `is_test_caller(file, name)` treats a symbol as a test only if its path contains `tests`, `test`, `__tests__`, `.test.`, `_test.` or `name.starts_with("test_")`. Rust `#[test]` unit tests inside `src/*.rs` `mod tests` rarely start with `test_`, so they appear under `callers` rather than `tests` (`5 / 5` broken crate unit-test files under `rust-analyzer` `callers+tests` vs `0 / 5` under `.tests`).

*(Note: this evaluation ADR records these measurements without modifying Rust source files; fixing both queries inside `crates/code` requires zero external dependencies.)*

---

## Decision

**Skip all bespoke external language-native impact, coverage-tracing, and bug-targeting tool adapters. Keep Footnote's existing two-tier code graph (`tree-sitter` zero-build default + opt-in SCIP compiler upgrade for Rust/Python/TS + `FOOTNOTE_CODE_SCIP` overlay for Java).**

Zero external candidates pass all three pre-registered gates:
- Static/compiler alternatives either already power Footnote's opt-in tier (`rust-analyzer scip`, `scip-python` = Pyright, `scip-typescript` — where Footnote's `scip-typescript` DB actually beats single-hop TS Compiler API `findReferences`), miss transitive calls and halt on upstream errors (`cargo check --tests`), or impose full JDK/Maven/Gradle classpath builds (`javac`, `javap -c`, `jdtls`).
- Dynamic test selectors (`pytest-testmon`, `sys.settrace`, `vitest --changed`, `jest --findRelatedTests`) execute repository code, leave state artifacts, give zero non-test callers, and can cost two orders of magnitude more than running a fast test suite cold (`136×` on `py-scripts`).
- **Follow-up issues under `#5`:** **zero new external-tool adapter issues filed**, as no external tool cleared Gate 2 (`>= +0.10` F1 lift unaccounted for by Footnote's internal query layer) alongside Gate 1 and Gate 3.

### Consequences & re-open conditions

- Footnote remains dependency-free in its shipped single binary for code impact (`10.2–11.6 ms` warm query p50 across all 4 languages) and never runs untrusted repository test suites or builds behind the user's back.
- Re-open only if:
  1. `scip-java` ships a native Windows executable (eliminating the POSIX shell launcher) with zero manual build setup, or
  2. A permissive zero-build static compiler analyzer emerges for Rust or Java that lifts `tree-sitter` / SCIP F1 by `>= +0.10` without requiring workspace compilation or external dependency classpaths.

---
<img src="https://gitlab.com/johanproust/footnote/-/raw/main/docs/assets/agents/gemini.svg" width="16" height="16" align="absmiddle" alt="Gemini" /> **Antigravity · Gemini 4 Neon**
