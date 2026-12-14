# Rust coding & performance rules

Footnote prioritizes small, predictable binaries, memory safety, and evidence-backed changes. These rules complement `CONTRIBUTING.md` and `docs/DEFINITION-OF-DONE.md`.

## 1. Ownership & API design

- **Slice-first parameters** `[Enforced: clippy::ptr_arg (default); needless_pass_by_value is prose only]`: Accept `&[T]`, `&str`, or `&Path` rather than `&Vec<T>`, `&String`, or `&PathBuf` unless the callee specifically mutates the container or transfers ownership.
- **Defer `.clone()`** `[Prose only]`: Keep references across read/filter paths and clone only at the boundary where an owned value or mutation is genuinely required.
- **Stream with iterators** `[Prose only]`: Prefer iterator chains and single-pass folds over allocating intermediate `Vec`s when transforming or filtering query hits.
- **`#[must_use]` on pure & result-producing helpers** `[Prose only]`: Mark constructors, builders, pure score/ranking functions, and validation results `#[must_use]` so silently dropped values fail CI clippy/compiler checks.
- **`#[non_exhaustive]` on evolving public types** `[Prose only]`: Add `#[non_exhaustive]` to public enums and error types that cross crate boundaries when new variants are expected.
- **Use `NonZeroU*` niches where zero is invalid** `[Prose only]`: Limits, shard counts, ports, and window capacities that cannot validly be zero should use `NonZeroUsize` / `NonZeroU32` / `NonZeroU64` so `Option<NonZeroU*>` occupies a single word and invalid zero states become unrepresentable.
- **Avoid multi-bool parameter lists** `[Enforced: clippy::fn_params_excessive_bools]`: Replace functions taking two or more adjacent `bool` arguments with two-variant enums or a typed options struct. (Clippy enforces >3 bools; 2-3 bools remain prose-reviewed.)
- **Zero glob imports in production code** `[Enforced: clippy::wildcard_imports]`: Spell out imported symbols explicitly outside `mod tests`.

## 2. Static initialization & panic hygiene

- **Hoist compiled regexes** `[Prose only]`: Compile static regular expressions once via `std::sync::OnceLock<Regex>` rather than calling `Regex::new` inside request or indexing loops.
- **No `.unwrap()` or `.expect()` in production paths** `[Enforced: clippy::unwrap_used, clippy::expect_used]`: Library and CLI code must propagate errors via `Result` with actionable context; reserve `.unwrap()` and `.expect()` strictly for tests (allowed via `clippy.toml`). Truly infallible static initializers (`Regex::new` / `AhoCorasick::new` on literals) carry a reasoned `#[expect(clippy::expect_used, reason = "...")]`.

## 3. Correctness & index/store discipline

- **Single source of truth for semantic rules** `[Prose only]`: Filter predicates, visibility scopes, cutoffs, and limits live in one shared helper rather than being duplicated across fast paths and slow paths.
- **Fast-path equivalence tests** `[Prose only]`: Any optimization that adds an early cutoff, bounded `SCAN_LIMIT`, or prefilter fast path must include a test asserting exact equivalence against the unoptimized full scan on edge cases.
- **Fail closed on index or store corruption** `[Prose only]`: If secondary index metadata or sidecar state is missing, truncated, or schema-mismatched, return a structured error (or force a verified rebuild path) instead of silently serving partial or empty results.

## 4. Benchmark-first performance gate

Never adopt a new crate or rewrite a hot path on intuition alone. Every performance change (`ignore` vs `walkdir`, `jiff` vs `time`, allocation pruning, concurrency changes) requires:

1. A benchmark hypothesis and decision rule written before measurement (`bench/DECISION.md`).
2. Dev and held-out latency/memory measurements (`bench/README.md`) with paired comparison intervals (`bench/compare.py`).
3. Proof that accuracy or precision does not regress alongside latency gains.

## 5. Windows MSVC & local build speed

These optional settings speed up local Windows developer iterations in `~/.cargo/config.toml` without changing `Cargo.lock` or release builds:

- Linker: `lld-link` (via LLVM/Visual Studio toolchain) to shrink incremental link times.
- Compiler cache: `RUSTC_WRAPPER = "sccache"` to share compiled dependencies across worktrees.
- Lighter debug symbols in dev profiles: `debug = "line-tables-only"` when full variable inspection is unnecessary.
- Test runner: `cargo nextest run` for parallel per-binary test scheduling.

## 6. Agent-directing lint rules

Rules that agents (and people) break in the same few ways are enforced by small, deterministic, dependency-free checks that run first in `scripts/check.sh`, each in well under a second. A failure prints `file:line: rule: message`, then one line saying what to write instead and which section here explains it. A pass prints one line. Each check has unit tests with a passing and a failing fixture (`scripts/test_agent_lint.py`, `scripts/lint_launcher.test.mjs`, `scripts/test_check_repo_hygiene.py`).

| Rule | Check | Mode |
|---|---|---|
| Dropped results on writes | `scripts/lint_rust_rules.py` (`let-underscore-write`) | ratchet |
| `unsafe` needs `// SAFETY:` | `scripts/lint_rust_rules.py` (`undocumented-unsafe`) | ratchet |
| Untrusted-input parsers | `scripts/lint_rust_rules.py` (`parser-indexing`, `parser-arithmetic`) | ratchet |
| Network boundary | `scripts/check_network_boundary.py` | error |
| Crate layering | `scripts/check_crate_layering.py` | error |
| Python scripts | `scripts/lint_python_rules.py` (`py-blind-except`, `py-shell-true`, `py-network-timeout`) | ratchet (`py-shell-true` already 0) |
| Launcher JavaScript | `scripts/lint_launcher.mjs` (`no-module-mock`, `colocated-test`, `component-filename`, `raw-color`, `raw-size`) | ratchet (`colocated-test` already 0) |
| Where tests live | `scripts/check_repo_hygiene.py --strict` (`misplaced_tests`) | error |

### Lint ratchet

A rule that existing code already breaks starts at today's count, per file, in `scripts/lint-baseline.json`, and the count only goes down:

- A file with more findings than its recorded count (a new file: zero) fails, and every finding in that file is listed with `file:line`.
- A file with fewer findings than recorded fails too, until you lower the baseline: run the check with `--update-baseline` (`python scripts/lint_rust_rules.py --update-baseline`, `python scripts/lint_python_rules.py --update-baseline`, `node scripts/lint_launcher.mjs --update-baseline`) and commit the file. The flag never raises a count.
- A rule with no entry, or `{}`, is an error at the first finding. Burn a rule down to zero and it is one.
- A site that is right and cannot follow the rule gets `// lint-ignore: <rule> - <reason>` (Python: `# lint-ignore: <rule> - <reason>`) on its line or the line above. Keep the reason specific.

The Rust checks are text scanners over source with comments and strings masked. They approximate `clippy::let_underscore_must_use`, `undocumented_unsafe_blocks`, `indexing_slicing` and `arithmetic_side_effects`, which cannot be enabled workspace-wide yet: each fires hundreds of times (mostly in tests and the SQLCipher FFI crate) and `scripts/check.sh` runs clippy with `-D warnings`. Where a module reaches zero, also turn the clippy lint on for it (`#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]`), which sees types the scanner cannot.

### Dropped results on writes

`[Enforced: scripts/lint_rust_rules.py let-underscore-write, ratchet]` Do not write `let _ = file.write_all(..)`, `let _ = fs::write(..)`, `let _ = writeln!(..)`, `.flush()`, `.sync_all()`, `.set_len(..)`, `.persist(..)`. A failed write is lost data: propagate it with `?` and `.with_context(..)`, or handle it. A write that is truly best-effort (a diagnostic on a closed stderr) gets `// lint-ignore: let-underscore-write - <why losing it is safe>`. Test code is exempt.

### `unsafe` needs a `// SAFETY:` comment

`[Enforced: scripts/lint_rust_rules.py undocumented-unsafe, ratchet]` Every `unsafe { .. }` block and `unsafe impl` has `// SAFETY: <the invariant that makes it sound>` on the line above (or on the same line, or first inside the block). Say which invariant holds and why, not "this is fine". Applies to test code too.

### Untrusted-input parsers

`[Enforced: scripts/lint_rust_rules.py parser-indexing and parser-arithmetic, ratchet]` The SCIP, PDF and Office parsers (`crates/code/src/scip.rs`, `crates/library/src/pdf.rs`, `crates/library/src/office.rs`) read bytes the user did not write. In them:

- Read with `.get(i)`, `.get(a..b)`, `split_at_checked`, `chunks_exact` or `first_chunk`, never `buf[i]` or `buf[a..b]`, and turn `None` into an error.
- Compute offsets and sizes with `checked_add` / `checked_sub` / `checked_mul` / `checked_div` (and `saturating_*` where clamping is right), never bare `+ - * / %` (a non-zero literal divisor is fine).

Add a parser module to `PARSER_MODULES` in `scripts/lint_rust_rules.py` when it reads untrusted input. `#[cfg(test)]` code is exempt.

### Network boundary

`[Enforced: scripts/check_network_boundary.py, error]` Footnote is local-first ([ADR 0001](adr/0001-repository-structure.md), [SECURITY.md](../SECURITY.md)): only `footnote-library` (documentation crawl) and the `footnote` binary (model and bundle downloads) may depend on an HTTP, WebSocket or socket crate (`ureq`, `reqwest`, `hyper`, `tokio-tungstenite`, `surf`, `isahc`, `curl`, ...; the full list is `NETWORK_CRATES` in the script). The check reads `cargo metadata` and fails with the manifest, crate and dependency. Move network code into one of the two allowed crates behind its feature flag, or take the fetched bytes as a parameter. To allow another crate, change `ALLOWED_CRATES` in the same merge request as an ADR.

### Crate layering

`[Enforced: scripts/check_crate_layering.py, error]` Dependencies point one way ([ARCHITECTURE.md](ARCHITECTURE.md#crates), [ADR 0001](adr/0001-repository-structure.md)): `footnote-fellowship` and `footnote-sqlcipher-rust` → `footnote-core` → `footnote-search` → `footnote-library`, `footnote-memory`, `footnote-code` → the `footnote` binary. A crate may depend only on a strictly lower layer, so products never depend on each other and nothing depends on the binary. Move shared code down into the lower crate instead of adding an upward or sideways dependency. A new crate gets a layer in `LAYERS` (`scripts/check_crate_layering.py`) and a row in ARCHITECTURE.md in the same merge request.

### Python scripts

`[Enforced: scripts/lint_python_rules.py, ratchet]`

- **No bare or blind `except`.** Catch the exceptions you expect (`except (OSError, ValueError) as err:`) and say what you do with them. `except Exception` that re-raises is fine.
- **No `shell=True`, `os.system` or `os.popen`.** Pass an argument list to `subprocess.run([...], check=True, timeout=..)`.
- **A timeout on every network call:** `urlopen`, `urlretrieve` (has none: use `urlopen(..., timeout=)`), `HTTPConnection` / `HTTPSConnection`, `socket.create_connection`, `requests.*`.

### Launcher JavaScript

`[Enforced: scripts/lint_launcher.mjs, ratchet]` On top of the five absolute rules of [ADR 0014](adr/0014-code-slop-checks.md):

- **No module mocking in tests** (`no-module-mock`): no `vi.mock`, `vi.doMock`, `jest.mock` or `mock.module`. Take the dependency as a parameter or prop and pass a plain fake.
- **A colocated test for every logic module** (`colocated-test`): `format.js` has `format.test.js` beside it, run by `node --test` in `scripts/check.sh`. `fixtures.js` is exempt.
- **A component file is named after its export** (`component-filename`): `Library.jsx` exports `Library` (default or named). Lowercase `.jsx` files such as `ui.jsx` and `main.jsx` are exempt.
- **No raw colors or sizes** (`raw-color`, `raw-size`): the tokens are the custom properties in `apps/launcher/src/styles.css` (`DESIGN.md` section 11). Write `var(--acc)`, `var(--t-m)`, `var(--r-card)`, not `#5fd3c3`, `13px` or `9px` radii. Colors are checked everywhere in `apps/launcher/src` outside `--token:` declarations, tests and `fixtures.js`; sizes are checked in string literals and in `font-size` and `border-radius` declarations (spacing lengths in CSS are not tokenised yet and are out of scope).

`scripts/check.sh` fails, instead of skipping, when Launcher or site files changed (or `origin/main` is missing so that cannot be told) and `node` is not installed.

### Where tests live

`[Enforced: scripts/check_repo_hygiene.py --strict, error]` See [CONTRIBUTING.md](../CONTRIBUTING.md#where-tests-live).
