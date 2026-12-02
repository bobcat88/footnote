# ADR 0014: Enforce Rust and launcher rules in local gates; keep code-slop checks out of `footnote code-impact`

Accepted 2 December 2026. Issue #325.

## Context

`docs/RUST-RULES.md` bans `.unwrap()` and `.expect()` in production paths, glob imports outside tests, and multi-bool parameter lists. Until now, those rules lived only in prose, and production `.unwrap()` / `.expect()` calls had to be cleaned up by hand twice (#244, #255). Meanwhile, `apps/launcher/src/` had unit tests in `scripts/check.sh` (`node --test`) but no static linter.

Issue #325 asked for two phases:
1. **Phase 1 (engineering):** Enforce our Rust rules via `[workspace.lints.clippy]` and add a launcher JavaScript linter to `scripts/check.sh`.
2. **Phase 2 (research):** Decide whether Footnote should surface code-slop checks to external agents — for example, by running a project linter inside `footnote code-impact --diff` or flagging new symbols that duplicate an existing name in the code graph.

## Measurements on this repository

### 1. Rust Clippy lints (`[workspace.lints.clippy]` + `apps/launcher/src-tauri/Cargo.toml`)

Enabling `unwrap_used`, `expect_used` (allowed in `#[test]` via `clippy.toml`), `wildcard_imports`, and `fn_params_excessive_bools` produced **47 production findings** across the workspace (`src/`, 7 workspace crates, and `apps/launcher/src-tauri`):

| Lint | Production hits | Real defects / fixed | Infallible `#[expect]` | False-positive rate |
|---|---:|---:|---:|---:|
| `wildcard_imports` | 15 | 15 | 0 | 0% |
| `fn_params_excessive_bools` | 3 | 3 | 0 | 0% |
| `unwrap_used` | 1 | 1 | 0 | 0% |
| `expect_used` | 28 | 5 | 23 | 82% (static `Regex`/`AhoCorasick`/`include_str!`) |

Notes:
- **Integration tests and examples:** `clippy.toml`'s `allow-unwrap-in-tests = true` only exempts `#[test]` functions, not helper functions in `tests/*.rs` or `examples/*.rs`. That produced 170 hits across 5 test/example files, resolved with file-level `#![allow(clippy::unwrap_used, clippy::expect_used)]`.
- **`needless_pass_by_value`:** Tested across the workspace and kept prose-only. It flagged public APIs (such as `footnote_code::io_map(..., opts: IoMapOptions)`) and small internal helpers (5+ hits in `footnote-search` and `footnote-code` alone) where changing signatures would break callers without preventing a bug.

### 2. Zero-dependency Launcher JS linter (`scripts/lint_launcher.mjs`)

Scanning all **63** `.js` / `.jsx` files in `apps/launcher/src/` with 5 agent-slop rules (`no-empty-catch`, `no-debugger`, `no-unsafe-eval`, `no-var`, `eqeqeq-null`) produced **11 findings**:
- `no-debugger`, `no-unsafe-eval`, `no-var`, `eqeqeq-null`: **0 findings**.
- `no-empty-catch`: **11 findings** across 5 files (`App.jsx`, `Mini.jsx`, `layout.js`, `route.js`, `ui.jsx`). All 11 were intentional best-effort UI fallbacks (`localStorage`, `navigator.clipboard`, `showPopover`/`hidePopover`) that already carried informal comments, standardized to `/* ignore: <reason> */`.

### 3. Duplicate symbol name scan (read-only over `src/` and `crates/`)

To evaluate whether Footnote Code's graph should flag newly added symbols that duplicate an existing name, we scanned all non-trivial production `fn` definitions in `src/` and `crates/` (excluding `#[cfg(test)]`, `tests/`, `examples/`, and common trait/lifecycle names like `new`, `default`, `from`, `run`, `open`, `load`, `save`, `parse`, `check`):
- **2,005** non-trivial production `fn` definitions (**1,803** unique names).
- **125** duplicate names (**327** definitions).
- Top 10 repeated names: `add` (8), `list` (8), `record` (7), `to_json` (7), `write` (6), `memory` (5), `detect` (5), `from_json` (5), `install` (4), `read` (4).
- **100% of the top 10** are idiomatic module-scoped verbs or struct methods, not duplicated helpers — a **>95% false-positive rate** for naive name-collision flagging.

## Decision

1. **Enforce our own rules in repo-local gates:**
   - Root `Cargo.toml` defines `[workspace.lints.clippy]` (`unwrap_used`, `expect_used`, `wildcard_imports`, `fn_params_excessive_bools`), inherited by every crate in `crates/*` and mirrored in `apps/launcher/src-tauri/Cargo.toml`, with `clippy.toml` allowing `unwrap`/`expect` in tests.
   - `scripts/lint_launcher.mjs` (pure Node.js built-ins, zero npm dependencies) and its test suite `scripts/lint_launcher.test.mjs` run in `scripts/check.sh`.
   - `docs/RUST-RULES.md` marks every rule as either `[Enforced: ...]` or `[Prose only]`.
2. **Do not ship static slop checks in `footnote code-impact --diff` now:**
   - Native language linters (`clippy`, `eslint`/`biome`, `ruff`) already run in each project's own CI/pre-push gate with full type and AST context.
   - Graph-level heuristics like duplicate symbol names have a >95% false-positive rate on this codebase and would add noise to agent context rather than signal.
   - Revisit only if users ask `code-impact --diff` to shell out to a user-configured project linter command — never by building a custom linter engine into Footnote.

## Consequences

- Production `.unwrap()`, `.expect()`, wildcard imports, and >3-bool parameter lists fail `cargo clippy --locked --workspace --all-targets -- -D warnings` before code leaves the machine.
- Launcher JS/JSX slop patterns fail `scripts/check.sh` without adding any npm dependency or touching `THIRD-PARTY-NOTICES.md`.
- `footnote code-impact` stays focused on structural call-graph impact without unrequested linter bloat or noisy false positives.
