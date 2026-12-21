# ADR 0012: Dependency Footprint, Hook/Daemon IPC Latency, and Embedded Index/Security Audit

Recorded 27 November 2026. Evaluates GitHub Issue `#151` (parent `#11`; related `#33`, `#56`, `#57`, `#69`, `#154`, `#161`), measured at `origin/main` (`413df94`, `footnote 0.13.0`) on Windows 11.

## Executive Summary

At `footnote 0.13.0` (`413df94`), the shipped release engine (`49,053,696 B` / `46.78 MiB`, `411` normal+build packages on `x86_64-pc-windows-msvc`, `437` entries across `19` duplicated crate names in [`Cargo.lock`](../../Cargo.lock)) already incorporates single-stack `rustls` TLS (`#161`, `native-tls` verified absent) and Wave 2 daemon caching/pipelining (`#240`). End-to-end profiling across Windows named pipes (`\\.\pipe\footnote-...`), `footnote mcp`, and `footnote hook` in isolated `%TEMP%` state directories shows that **raw named-pipe IPC and JSON-RPC framing are already sub-millisecond (`0.636 ms` p50)**, whereas **six concrete hotspots exceed `5 ms` (`p50` or `p95`)**:

1. **Windows CLI process-spawn + 8 MiB worker thread floor (`20.05 ms` p50 / `24.39 ms` p95)** on every `footnote hook` and CLI invocation ([`src/main.rs`](../../src/main.rs#L74-L84)).
2. **Eager full-file `Audit::open` (`verify`) inside `Action::Mcp` (`46.70 ms` p50 at `4 KiB` -> `122.46 ms` p50 / `136.05 ms` p95 at `4.88 MiB`)** even when `footnote mcp` immediately proxies to a running resident daemon and never writes to its own `Audit` instance ([`src/app.rs`](../../src/app.rs#L1355-L1365)).
3. **Unconditional NTFS `FlushFileBuffers` (`sync_all`) in `write_private()` (`5.73 ms` p50 / `9.55 ms` p95 vs `0.035 ms` read)** executed on every `load_or_create_token()` and `load_or_create_key()` call even when the secret file already exists ([`crates/core/src/state.rs`](../../crates/core/src/state.rs#L201-L260)).
4. **Windows `icacls.exe` subprocess inside `SessionStart` (`11.01 ms` p50 / `16.98 ms` p95 standalone)** driving `SessionStart` to **`41.01 ms` p50 / `85.64 ms` p95** even when the state directory ACL is already restricted ([`crates/core/src/state.rs`](../../crates/core/src/state.rs#L101-L148), [`src/hook/mod.rs`](../../src/hook/mod.rs)).
5. **Unmigrated `git config --show-scope` + `git status --porcelain` spawns in `Stop` (`47.96 ms` + `50.21 ms` standalone; `Stop` `44.03 ms` p50 / `137.28 ms` p95)** where `git_status_with` ([`src/hook/git.rs`](../../src/hook/git.rs)) bypasses in-process `hook::check_repo(cwd)` and unconditionally spawns `git config --show-scope`.
6. **Per-call `Audit::append()` lock + 64 KiB tail seek + flush (`+1.45 ms` p50 / `+10.24 ms` p95 on `footnote_recall`)**, shifting warm pipe `p95` from `2.49–3.47 ms` (`--no-audit`) to `11.70–18.24 ms` (and `47.10 ms` p95 over stdio `mcp`).

On the dependency and storage side, replacing just **`texting_robots`** (Code Ladder rung 2) and consolidating **`dom_query`** onto `html5ever` eliminates **`17` unique crates** and **4 duplicate version splits** (`bstr`, `regex-automata`, `thiserror`, `bit-set`/`bit-vec`), while switching SQLite `search_fts` to external-content (`content='chunks'`) reclaims **`27.6%` (`225,280 B` per `1,000` chunks)** of redundant SQLite storage with zero new dependencies. External DB servers (`#33`) remain out of scope because Footnote's resident daemon uses **`18.9 MiB` RSS (`4.6 MiB` private)** and serves warm pipe calls in **`1.89–3.45 ms` p50**.

---

## 1. Environment, Toolchains, and Protocol

Measured **27 November 2026** against [`origin/main@413df94`](../../Cargo.toml) (`footnote 0.13.0`):

- **Workstation:** Microsoft Windows 11 Pro (`10.0.28000` build `28000`), Intel Core Ultra 7 270K Plus (`24` cores / `24` logical CPUs), `47.37 GiB` RAM.
- **Release binary under test:** `footnote 0.13.0` built once with `cargo build --locked --release --bin footnote` (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`): **`49,053,696 B` (`46.78 MiB`)**, SHA-256 `049C7730BABEDBD72AC925D4B7FDD79327D30667AFA54ECC8AE277678F00F939`.
- **Isolation:** All timings ran in fresh `%TEMP%` directories with explicit `FOOTNOTE_STATE_DIR` and `FOOTNOTE_NO_LIVE_FETCH=1` (deleted cleanly afterward, `0` temporary directories retained and `%LOCALAPPDATA%\Footnote` untouched). Process/CLI suites ran `3` warmups + `25` (`N = 25`) or `20` (`N = 20`) timed runs; direct Win32 named-pipe (`CreateFileW` / `ReadFile` / `WriteFile`) and NTFS probes ran `5` warmups + `30` (`N = 30`) timed iterations.
- **Linux caveat:** Debian WSL (`wsl -l -q`) has neither `rustc`/`cargo` nor a Linux `footnote` binary installed (`wsl_exit=1`). Linux Unix-domain-socket timings are therefore marked open; pipe/syscall comparisons reflect Windows 11 directly.

---

## 2. Dependency Footprint & Duplicate-Crate Audit

### Workspace & Lockfile Summary

| Metric | Value | Source / Verification |
|---|---:|---|
| Total packages in [`Cargo.lock`](../../Cargo.lock) | `437` | `Cargo.lock` (`19` duplicated crate names) |
| Resolved non-dev packages (default `footnote`) | `406` | `cargo metadata --locked` (`400` external across `384` unique names + `6` workspace crates) |
| Windows target graph (`normal,build`) | `411` (`439` `--all-features`) | `cargo tree --locked --target x86_64-pc-windows-msvc -e normal,build` |
| Build scripts / proc-macros (default graph) | `74` / `35` | `cargo metadata --locked` (`custom-build` / `proc-macro`) |
| Direct external dependencies (workspace manifests) | `47` | Root [`Cargo.toml`](../../Cargo.toml) + `crates/*/Cargo.toml` |
| `native-tls` / `curl-sys` / `onig` / `mimalloc` | `0` | Verified absent in `Cargo.lock` post-`#161` (`python scripts/third_party.py --check` exit `0`) |

> **Note:** The Tauri desktop wrapper ([`apps/launcher/src-tauri/Cargo.toml`](../../apps/launcher/src-tauri/Cargo.toml)) maintains its own separate `[workspace]` and lockfile so GUI dependencies never enter the engine graph. `footnote-sqlcipher-rust` ([`crates/sqlcipher-rust/Cargo.toml`](../../crates/sqlcipher-rust/Cargo.toml)) activates only under `--features encryption`.

### Duplicated Crates Root-Cause Inventory (`19` Names in `Cargo.lock`)

In the default non-dev `footnote` graph, **`14`** crate names resolve multiple versions simultaneously (plus **`5`** dev/optional-feature-only splits: `cpufeatures`, `crypto-common`, `itertools`, `prettyplease`, `shlex`):

| Duplicate crate | Versions in `Cargo.lock` | Triggering parents | Resolution / Owner |
|---|---|---|---|
| `windows-sys` | `0.52.0`, `0.59.0`, `0.61.2` | `ring 0.17.14` (`0.52.0`), `tantivy -> fs4 0.13.1` (`0.59.0`), `footnote` / `footnote-core` / `interprocess` / `tempfile` / `zip` (`0.61.2`) | Upstream `ring` / `tantivy->fs4` alignment; workspace already pinned to `0.61` |
| `getrandom` | `0.2.17`, `0.3.4`, `0.4.3` | `ring 0.17.14` + `ahash`/`const-random` (`0.2`), `tokenizers`/`rand 0.9` (`0.3`), workspace/`tempfile`/`zip`/`uuid`/`jobserver` (`0.4`) | Drives duplicate **`r-efi` (`5.3.0`, `6.0.0`)** in metadata |
| `syn` | `2.0.119`, `3.0.10` | `zeroize_derive`, `thiserror 1`, `derive_builder`, `phf_macros`, `derive_more` (`syn 2`) vs `serde_derive`, `clap_derive`, `thiserror 2`, `bon` (`syn 3`) | Shrinks naturally as `texting_robots` / `dom_query` / proc-macro consumers drop or bump |
| `darling` / `_core` / `_macro` | `0.20.11`, `0.24.1` | `tokenizers -> derive_builder` (`0.20`) vs `tantivy -> bon` (`0.24`) | Upstream `tokenizers` / `tantivy` macro builders |
| `thiserror` / `-impl` | `1.0.69`, `2.0.21` | **`texting_robots 0.2.2`** (`1.0.69`) vs `tantivy`, `tokenizers`, `html-to-markdown-rs` (`2.0.21`) | Eliminated if `texting_robots` is replaced in-tree |
| `regex-automata` | `0.1.10`, `0.4.19` | **`texting_robots -> bstr 0.2.17`** (`0.1.10`) vs `regex` / `ignore` / `grep-regex` (`0.4.19`) | Eliminated if `texting_robots` is replaced in-tree |
| `bstr` | `0.2.17`, `1.13.1` | **`texting_robots 0.2.2`** (`0.2.17`) vs `ignore`, `grep-*` (`1.13.1`) | Eliminated if `texting_robots` is replaced in-tree |
| `bit-set` & `bit-vec` | `0.8.0` vs `0.11.1` / `0.10.2` | `tokenizers -> fancy-regex 0.17` (`0.8`) vs **`dom_query 0.30`** (`0.11.1` / `0.10.2`) | Eliminated if `dom_query` is consolidated onto `html5ever` |
| `base64` | `0.13.1`, `0.23.1` | `tokenizers -> spm_precompiled 0.1.4` (`0.13`) vs `tantivy`, `ureq`, `html-to-markdown-rs` (`0.23`) | Upstream `spm_precompiled` inside HF `tokenizers` |
| `cpufeatures` / `crypto-common` | `0.2`/`0.3`, `0.1`/`0.2` | `dev-dependencies` (`aes`, `cbc` for SQLCipher tests) vs `sha2 0.11` | Test/optional `--features encryption` only |
| `itertools` / `prettyplease` / `shlex` | `0.13`/`0.14`, `0.2`/`0.3`, `1.3`/`2.0` | `bindgen` under `--features llama` (`llama-cpp-sys-2`) vs `tantivy`/`pdfium-render` | Only materialized under optional `--features llama` |

### Heavy & Low-Reuse Direct Crates vs Production Callsites

Cross-referencing resolved subtrees (non-dev default graph), compiled `.rlib` / `.lib` archive sizes in `D:\t\w2\release\build`, and `use` / qualified callsite counts outside `#[cfg(test)]` across [`src/`](../../src/) and [`crates/*/src/`](../../crates/):

| Direct crate | Subtree (`unique`*) | Compiled archive size (build dir) | Prod refs / files | Concrete Role & Code-Ladder Assessment |
|---|---:|---:|---:|---|
| `ort` (`ort-sys`) | `109` (`11`) | `361.1 MB` (`libort_sys.rlib`) | `4` / `1` ([`encoder.rs`](../../crates/search/src/encoder.rs#L13-L14)) | **KEEP:** Local ONNX int8 inference (`INF-33` rejected pure-Rust GEMM). Note `ort-sys` `[build-deps]` builds `ureq`+`rustls` a second time for host |
| `tantivy` | `153` (`48`) | `51.3 MB` (`libtantivy.rlib`) + `8.9 MB` (`columnar`) | `3` / `1` ([`lexical/mod.rs`](../../crates/search/src/lexical/mod.rs#L16-L19)) | **KEEP:** `3.0 ms` vs `423 ms` FTS5 at 1M docs (`L4`). Pulls `windows-sys 0.59` via `fs4` |
| `tokenizers` | `87` (`29`) | `16.5 MB` (`libtokenizers.rlib`) | `1` / `1` ([`encoder.rs`](../../crates/search/src/encoder.rs#L22)) | **KEEP:** Exact HF WordPiece/SentencePiece parity (`#369` moved regex backend to `fancy-regex`) |
| `pdfium-render` | `58` (`21`) | `23.4 MB` `.lib` + `15.4 MB` `.rlib` | `1` / `1` ([`pdf.rs`](../../crates/library/src/pdf.rs#L18)) | **KEEP / DEFER:** Drives `212×–282×` PDF extraction (`LIB-46`); brings `chrono 0.4.45` alongside `time 0.3.55` |
| `dom_query` | `52` (`11`) | `3.2 MB` (`html-to-markdown-rs`: `12.5 MB`) | **`1` / `1`** ([`crawl.rs`](../../crates/library/src/crawl.rs#L826)) | **CONSOLIDATE (Rung 2–3):** Parses HTML a *second* time before `html-to-markdown-rs`; replacing CSS selector pass with direct `html5ever` walk (already in tree) drops **`11` unique crates** & `bit-set`/`bit-vec` dups |
| `texting_robots` | `51` (`6`) | bundled | **`2` / `1`** ([`crawl.rs`](../../crates/library/src/crawl.rs#L613-L618)) | **REPLACE (Rung 2):** ~120-line in-tree `robots.txt` parser drops **`6` unique crates** (`nom`, `lazy_static`, `bstr 0.2`, `regex-automata 0.1`, `thiserror 1`) and clears **3 duplicate crate versions** |
| `ureq` | `92` (`0`*) | `14.1 MB` (`librustls.rlib`) | `73` / `5` | **KEEP:** Sole HTTP client post-`#161` (`rustls` + `platform-verifier`); note `schannel` / `openssl-probe` remain as OS cert-store readers, not TLS stacks |
| `zip` + `calamine` + `quick-xml` | `60` (`5`) | — | `5` / `1` (`office.rs`) | **KEEP:** `LIB-44` pure-Rust Office (`0.02 ms` p50). Note `zip` `deflate-flate2` pulls `zlib-rs`, `zopfli`, and `zeroize` (`zeroize_derive -> syn 2`) |
| `flate2` | `7` (`0`) | — | `3` / `1` ([`miss.rs`](../../crates/library/src/miss.rs#L77-L80)) | **KEEP (zero unique cost):** Shared via `zip` and `ureq` (`gzip`) |
| `wait-timeout` | `2` (`1`) | tiny | `4` / `4` (`hook`, `clean`, `projects`, `extract`) | **REPLACE (Rung 2):** ~25-line `Child::try_wait()` poll loop removes `wait-timeout` cleanly |
| `walkdir` | `5` (`0`) | — | `8` / `6` | **CONSOLIDATE:** `ignore` already pulls `walkdir`; removing direct `walkdir` from `crates/library` (`1` file) using a ~35-line `std::fs::read_dir` + `is_link` walker shrinks library surface |
| `grep-searcher` + `grep-regex` | `24+14` (`3`) | — | `1`+`1` / `1` ([`grep.rs`](../../src/grep.rs#L10-L11)) | **LOW PRIORITY:** `ignore`, `regex`, and `memchr` are already in tree; keep unless SIMD throughput parity is proved with `bench/` |
| `widestring` | `1` (`0`) | tiny | `1` / `1` ([`daemon.rs`](../../src/daemon.rs#L77)) | **KEEP:** Already pulled by `interprocess 2.4.9`; only converts one static ASCII SDDL literal (`D:P(A;;GA;;;SY)(A;;GA;;;OW)`) |
| `clap` | `21` (`14`) | — | `16` / `3` | **KEEP:** Powers CLI surface and help schema |
| `anyhow`, `serde`, `serde_json`, `rusqlite`, `time`, `sha2`, `ring`, `zstd`, `regex`, `url`, `tempfile`, `interprocess`, `getrandom`, `tree-sitter*` | `1–43` | — | Core workspace spine | **KEEP:** `anyhow` (`225` refs / `60` files), `serde_json` (`252` / `55`), `rusqlite` (`124` / `24`), `time` (`105` / `45`), `interprocess` (`4` / `3`) |

*\*`unique` = resolved non-dev crates dropped from the default `footnote` graph if that single direct workspace dependency were removed without replacement (`ureq` shows `0` unique only because `ort-sys` pulls it as a build dependency; `zip` shares its subtree with `calamine`; `walkdir` shares its subtree with `ignore`).*

---

## 3. Measured Windows Hook, Proxy & Daemon Pipe Latency

All measurements used `D:\t\w2\release\footnote.exe` (`46.78 MiB`) on an isolated git repo + indexed `code.db` + populated `footnote.db` (`40` memories unless noted).

### Table A: End-to-End CLI & Hook Wall-Clock Latency (`N = 25` after 3 warmups)

| Benchmark | Mode / Workload | p50 (`ms`) | p95 (`ms`) | Min / Max (`ms`) | `> 5 ms`? |
|---|---|---:|---:|---:|---|
| `cli_version_spawn` | `footnote --version` (process + 8 MiB stack spawn + `clap`) | `20.048` | `24.393` | `15.40 / 25.38` | **YES** (floor) |
| `hook_disabled_floor` | `footnote hook` (`memory.enabled = false`) | `22.289` | `25.966` | `15.34 / 34.34` | **YES** |
| `hook_session_start` | `SessionStart` (`40` memories + code graph + `fix_private_dir`) | `41.013` | `85.644` | `28.43 / 99.27` | **YES** |
| `win_icacls_standalone` | Standalone `icacls <state>` invoked by `SessionStart` | `11.010` | `16.977` | `8.11 / 19.51` | **YES** |
| `hook_user_prompt_submit_local` | `UserPromptSubmit` (`40` mem, local SQLite + Tantivy, no daemon) | `27.582` | `36.904` | `20.25 / 42.19` | **YES** |
| `hook_user_prompt_local_1000_mem` | `UserPromptSubmit` (`1,000` mem, local SQLite + Tantivy) | `26.780` | `38.513` | `17.28 / 42.30` | **YES** |
| `hook_post_tool_read_skip` | `PostToolUse` (`Read`, early non-shell return) | `19.874` | `24.379` | `14.84 / 24.64` | **YES** |
| `hook_post_tool_bash_pass` | `PostToolUse` (`Bash`, exit 0 branch-check) | `20.158` | `36.419` | `14.80 / 36.67` | **YES** |
| `hook_post_tool_failure_match` | `PostToolUseFailure` (`Bash`, `error[E0382]` match) | `24.718` | `27.046` | `18.29 / 29.21` | **YES** |
| `hook_stop_clean_repo` | `Stop` (`every_turns` periodic `stop_git_status`) | `44.033` | `137.282` | `25.95 / 239.50` | **YES** |
| `git_config_scope_actual` | Standalone `git config --show-scope --get-regexp ^filter\.` | `47.960` | `67.128` | `42.77 / 70.18` | **YES** |
| `git_status_porcelain_no_fsmon` | Standalone `git status --porcelain --ignore-submodules=all` | `50.205` | `75.411` | `44.98 / 78.58` | **YES** |
| `cli_find_no_daemon` | `footnote find target_fn` (`40` mem + code graph, cold) | `25.454` | `109.730` | `16.96 / 149.35` | **YES** |
| `cli_find_no_daemon_1000_mem` | `footnote find target_fn` (`1,000` mem, cold) | `22.253` | `37.066` | `16.73 / 51.45` | **YES** |
| `cli_find_warm_daemon_audited` | `footnote find target_fn` against audited resident daemon | `24.096` | `30.669` | `18.49 / 46.32` | **YES** |
| `cli_find_warm_daemon_no_audit` | `footnote find target_fn` against `--no-audit` daemon | `19.975` | `23.410` | `14.42 / 24.30` | **YES** |

### Table B: Direct Named-Pipe Stage Breakdown & Stdio Proxy Scaling (`N = 30` pipe, `N = 20–25` stdio)

Measured directly over Windows named pipe `\\.\pipe\footnote-<digest16>` (`N = 30` after `5` warmups) and via persistent/fresh `footnote mcp` stdio sessions:

| Stage / Operation | Audited daemon p50 / p95 (`ms`) | `--no-audit` daemon p50 / p95 (`ms`) | Stage verdict (`> 5 ms`?) |
|---|---:|---:|---|
| `CreateFileW` named-pipe connect | `0.032 / 0.037` | `—` | Clean (`< 0.04 ms`) |
| Server `accept()` + `thread::spawn` + `hello` nonce | `0.261 / 0.534` | `—` | Clean (`< 0.6 ms`) |
| Mutual HMAC-SHA256 challenge (`auth` + `ready`) | `0.145 / 0.278` | `—` | Clean (`< 0.3 ms`) |
| MCP `initialize` + `notifications/initialized` | `0.198 / 0.379` | `—` | Clean (`< 0.4 ms`) |
| `tools/list` over warm pipe | `3.217 / 3.470` | `3.925 / 13.499` | Clean at p50 (`< 4 ms`) |
| `tools/call` `footnote_recall` over warm pipe | `4.481 / 13.716` | `3.032 / 3.472` | **p95 `> 5 ms` (`Audit::append`)** |
| `tools/call` `footnote_recall` (`2,000`-line audit log) | `4.676 / 6.152` | `—` | **p95 `> 5 ms` (`Audit::append`)** |
| `tools/call` `footnote_code(op=symbol)` over pipe | `3.685 / 18.242` | `3.449 / 3.746` | **p95 `> 5 ms` (`Audit::append`)** |
| `tools/call` `footnote_code(op=impact)` over pipe | `2.677 / 11.696` | `—` | **p95 `> 5 ms` (`Audit::append`)** |
| `tools/call` `footnote_find` over pipe | `2.106 / 12.137` | `1.886 / 2.491` | **p95 `> 5 ms` (`Audit::append`)** |
| `2×` pipelined calls (`memory_recall` + `recall`) on 1 pipe | `11.794 / 51.030` | `8.100 / 9.387` | **YES (`2 × Audit::append` + 2 tools)** |
| Warm persistent `footnote mcp` stdio: `tools/list` | `3.170 / 3.476` | `—` | Clean (`+0 ms` proxy pump cost) |
| Warm persistent `footnote mcp` stdio: `footnote_recall` | `7.132 / 47.096` | `—` | **YES (`Audit::append` + pump hop)** |
| Warm persistent `footnote mcp` stdio: `footnote_code` | `3.889 / 37.355` | `—` | **p95 `> 5 ms`** |
| Fresh `footnote mcp` startup (`no daemon`, in-process) | `100.768 / 186.747` | `—` | **YES** (process + `Audit::open` + DB/Tantivy cold open) |
| Fresh `footnote mcp` proxy (`10` audit lines, `4 KiB`) | `46.697 / 57.644`* | `—` | **YES** (process + 2× `write_private` + pipe + `tools/call`) |
| Fresh `footnote mcp` proxy (`2,000` audit lines, `975 KiB`) | `55.555 / 71.991` | `—` | **YES** (eager `Audit::verify` even though daemon serves!) |
| Fresh `footnote mcp` proxy (`10,000` audit lines, `4,881 KiB`) | `122.462 / 136.048` | `—` | **YES (`+75.8 ms` pure wasted `Audit::verify`)** |
| NTFS `write_private` probe (`FlushFileBuffers`+`hard_link`) | `5.731 / 9.546` | `0.035 / 0.066` (read) | **YES (`164×` slower than read!)** |

*\*Note: `mcp_proxy_startup_audit_{10,2000,10000}` ran `initialize` + `tools/list` (`N = 20`), whereas the earlier uncached `mcp_stdio_proxy_warm_audit_small` (`153.25 ms` p50 / `640.89 ms` p95) also ran `tools/call(footnote_recall)` on a freshly started audited daemon.*

Resident daemon footprint after all warm Search + Code + Memory calls (`--no-audit`): **`19,861,504 B` (`18.9 MiB`) Working Set** / **`4,870,144 B` (`4.6 MiB`) Private Bytes**.

### Diagnostic Summary of Bottlenecks `> 5 ms`

1. **Per-invocation `footnote.exe` spawn (`20.05 ms` p50)** dominates every single-shot hook (`PostToolUse` skip `19.87 ms`, `UserPromptSubmit` `27.58 ms`, `cli find` `19.98–24.10 ms`). Because `mcp` sessions stay open across an entire agent conversation (warm stdio `tools/list` `3.17 ms`), short-lived CLI/hook callers should never spawn helper binaries when avoidable (e.g., `icacls.exe`, `git config`), and should never pay duplicate filesystem syncs (`load_or_create_token`).
2. **Eager proxy `Audit::verify` ([`src/app.rs`](../../src/app.rs#L1355-L1365)):** `Action::Mcp` invokes `managed_audit()` -> `Audit::open()` ([`crates/core/src/audit.rs`](../../crates/core/src/audit.rs#L261-L309)) **before** `daemon::proxy()` checks whether a resident daemon already owns auditing. On a `4.88 MiB` (`10,000`-line) `audit.jsonl`, every agent startup wastes **`~75.8 ms` p50** verifying an audit instance that `proxy_over_stream` discards immediately unless the daemon dies. Moving `open_audit()` lazily inside the fallback branches eliminates this `O(N)` scaling entirely.
3. **Unconditional `write_private()` fsync ([`crates/core/src/state.rs`](../../crates/core/src/state.rs#L201-L260)):** Both `load_or_create_token()` and `load_or_create_key()` call `write_private(path, ...)` (`write_unique_temp(..., sync=true)`) without checking if a non-symlink file already exists, paying `FlushFileBuffers` + `hard_link` failure + `unlink` (**`5.73 ms` p50 / `9.55 ms` p95** vs **`0.035 ms`** read) on every `daemon::call` / `call_many_over` and twice on every `Action::Mcp` startup.
4. **Windows `icacls.exe` spawn on `SessionStart` ([`crates/core/src/state.rs`](../../crates/core/src/state.rs#L101-L148)):** Spawning `icacls <dir>` adds **`11.01 ms` p50 / `16.98 ms` p95** to `SessionStart` (`41.01 ms` -> ~`30 ms` if native) and leaves a brief ACL-inheritance TOCTOU window between `create_dir_all` and `icacls`. Using Win32 `GetNamedSecurityInfoW` + `CreateDirectoryW(..., lpSecurityAttributes)` via `windows-sys` (`Win32_Security`, already in workspace `Cargo.toml`; enable on `crates/core/Cargo.toml`) removes both cost and race.
5. **`Stop` hook `git config` spawn ([`src/hook/git.rs`](../../src/hook/git.rs)):** `src/projects.rs` ([`git_state`](../../src/projects.rs#L627-L636)) calls in-process `hook::check_repo(cwd)` first and only falls back to `git_has_untrusted_filter` on `RepoCheck::AskGit`, whereas `hook::git_status_with` (`stop_git_status`) unconditionally calls `git_has_untrusted_filter_with`, spawning `git config --show-scope` (**`47.96 ms` p50 / `67.13 ms` p95**) before `git status`.
6. **Per-call `Audit::append()` I/O (`+10.24 ms` p95 on `recall`):** Because `Audit::append` re-opens `audit.jsonl`, takes a mandatory OS file lock, seeks backwards 64 KiB (`last_entry`), JSON-parses the previous line, computes SHA-256 + HMAC, writes, and flushes on every `tools/call`, tail latency spikes on Windows (`p95 = 11.7–18.2 ms` vs `2.49–3.75 ms` `--no-audit`). When the resident daemon is the sole writer under `Shared::audit`, caching `(seq, prev)` and keeping an open append handle (or re-checking `len` / `mtime` before re-seeking `last_entry`) removes redundant `open`/`seek`/parse overhead while retaining single-writer lock safety.
7. **Named-pipe burst contention (`ERROR_PIPE_BUSY = 231`):** Under immediate close-and-reconnect loops on Windows (`0.032 ms` connect), `CreateFileW` encountered `ERROR_PIPE_BUSY (231)` because the single-listener `interprocess` accept loop ([`src/daemon.rs`](../../src/daemon.rs#L134)) re-creates the pipe instance only after `accept()` returns; client-side `WaitNamedPipeW` / short retry handles bursts cleanly.

---

## 4. Storage, Compression, Indexing & IPC Security Horizon

### Embedded Storage Footprint (`1,000`-Chunk Benchmark)

On `1,000` distinct developer memories (`89,890 B` raw `text + heading`):
- **Tantivy index** (`footnote.db.tantivy`): **`65,509 B` across `53` files** (`0.73×` raw text) — small because [`crates/search/src/lexical/analyzer.rs`](../../crates/search/src/lexical/analyzer.rs#L232-L246) stores only `u64 id` (`STORED | FAST`), leaving chunk text in SQLite.
- **Vacuumed SQLite (with `search_fts`):** **`815,104 B`** (`9.07×` raw text).
- **Vacuumed SQLite (after `DROP TABLE search_fts; VACUUM`):** **`589,824 B`** -> **`search_fts` alone consumes `225,280 B` (`27.6%` of the database)** because [`crates/search/src/store/mod.rs`](../../crates/search/src/store/mod.rs#L15) defines a standard content-storing FTS5 virtual table (`CREATE VIRTUAL TABLE search_fts USING fts5(text,heading,...)`) rather than an external-content FTS5 table (`content='chunks', content_rowid='id'`), duplicating every chunk's body/heading inside `search_fts_content`.

### Horizon Candidates & Mandatory Benchmark Gating (`M1` / `L1` / `C1`)

External database servers (`Postgres + pgvector`, `LanceDB`, `HelixDB` tracked in `#33`) remain **rejected** for Footnote's embedded `<= 100k` chunk architecture (`L3` `20–52 ms` MCP query, `18.9 MiB` resident RSS). Only in-process Rust/SQLite optimizations apply:

1. **External-content SQLite FTS5 (`content='chunks', content_rowid='id'`):** Zero external deps; preserves [`store::search`](../../crates/search/src/store/search.rs#L351) and [`memory::match_error_signatures`](../../crates/memory/src/lib.rs#L1863-L1876) legacy fallback while cutting SQLite disk bloat (`~27.6%` on 1k chunks). **Gate:** schema migration v6 + equivalence tests for `insert`/`update`/`delete` triggers + zero regression on `L1`/`M1`.
2. **Dense vector compaction (`int4` packed nibbles vs `int8` BLOB; schema type `BLOB`):** Today `embeddings.vector` ([`semantic::MIGRATION`](../../crates/search/src/semantic/mod.rs#L34) declares `vector TEXT NOT NULL`; [`quantize`](../../crates/search/src/semantic/quant.rs#L4-L19) stores `[scale: f32 LE][dim x i8]`, `388 B` at 384d / `772 B` at 768d). Keeping `int8` AVX2/NEON scan (`2.100 ms` at `50k × 384d`, `INF-26`) is fast enough below `50,000` vectors; `int4` nibble packing or binary Hamming pre-shortlist (`2×–8×` RAM reduction) should only be pursued if `SCAN_LIMIT` grows past `100k–250k` rows. **Strict Gate ([`BENCHMARKS.md`](../../BENCHMARKS.md) / [`bench/DECISION.md`](../../bench/DECISION.md)):** no candidate may ship unless paired bootstrap (95% CI) shows zero statistically significant regression against the shipped baselines on frozen **`M1`** (`LongMemEval-S`: `any@5` `0.978`, `nDCG@10` `0.941`), **`L1`** (`Alloprof` `0.473`, `Syntec` `0.795`, `SciFact` `0.747`, `NFCorpus` `0.368`), **`MEM-31`** (`FR/EN`: `any@5` `0.9250`, `nDCG@10` `0.8433`), and **`C1`** (`rust-analyzer`/SCIP conflict rate `28 / 7,707` = `0.4%`).
3. **Tantivy docstore compression (`zstd` vs `lz4`):** Because Tantivy already omits `body` `STORED` text and stores only 8-byte `id` fast fields (`64 KiB` at 1k chunks), switching docstore compression (`lz4_flex` -> `zstd`) yields negligible disk savings while risking extra reader CPU; **skip**. Segment count (`53` files) is better bounded via periodic `LogMergePolicy` tuning on bulk library builds.
4. **IPC & State Security Hardening (Zero Behavioral Cost):**
   - **Pre-auth read timeout (`src/mcp.rs:288-304`):** `handshake_line` blocks indefinitely before auth completes; 64 silent local connections exhaust `MAX_SESSIONS = 64` ([`src/daemon.rs`](../../src/daemon.rs#L144)). Adding a short (`1 s`) handshake read timeout closes Slowloris DoS.
   - **Single-instance Windows pipe (`FILE_FLAG_FIRST_PIPE_INSTANCE`) & peer identity check:** Enforce `FILE_FLAG_FIRST_PIPE_INSTANCE` when creating the daemon listener (blocking concurrent pipe-squat listeners) and optionally cross-check `GetNamedPipeClientProcessId` / Unix `SO_PEERCRED` peer SID/UID alongside the mutual HMAC token.
   - **Atomic Windows state directory ACLs:** Replace post-create `icacls` (`create_dir_all` -> `icacls` TOCTOU window) with Win32 `CreateDirectoryW` + DACL `SECURITY_ATTRIBUTES`.

---

## 5. Prioritized Decision & Follow-Up Plan

All findings below stay strictly within existing Epics (`#11`, `#12`, `#56`, `#57`, `#69`) with zero speculative rewrites of working retrieval paths:

| Priority | Action / Follow-up candidate | Measured / Audit Basis | Expected Gain | Risk / Gate |
|---:|---|---|---|---|
| **P0** | Fast-path `write_private()` when secret exists (`crates/core/src/state.rs`) | `5.73 ms` p50 / `9.55 ms` p95 fsync vs `0.035 ms` read | `-5.7 ms` p50 on every daemon RPC (`cli find`, hook) & `-11.5 ms` on `mcp` proxy | Verify `no_links` + file permissions (`0600` / user-only) on fast path |
| **P0** | Lazy `Audit::open()` in `Action::Mcp` fallback only (`src/app.rs`) | `46.7 ms` (`4 KiB`) -> `122.5 ms` p50 (`4.88 MiB`) on live-daemon proxy | Eliminates `~15.5 ms/MiB` startup stall on long-lived agent `audit.jsonl` | Existing `mcp` + daemon fallback integration tests |
| **P0** | Win32 `GetNamedSecurityInfoW` / `CreateDirectoryW` DACL replacing `icacls.exe` | `icacls` `11.01 ms` p50 / `16.98 ms` p95 inside `SessionStart` (`41.01 ms`) | `-11 ms` p50 on `SessionStart` + closes ACL creation TOCTOU | Existing `state_files_are_private_to_the_current_user` ACL tests |
| **P1** | Reuse `hook::check_repo(cwd)` in `hook::stop_git_status` (`src/hook.rs`) | `git config --show-scope` takes `47.96 ms` p50 / `67.13 ms` p95 | `-48 ms` on `Stop` `SAVE`/`HANDOFF` turns | Existing `git_queries_never_run_programs_named_by_the_repository` test |
| **P1** | Daemon handshake read timeout + `WaitNamedPipeW` retry + `FIRST_PIPE_INSTANCE` | `MAX_SESSIONS=64` blocks without timeout; `ERROR_PIPE_BUSY` under bursts | Eliminates Slowloris slot exhaustion & pipe burst flakiness | New timeout + concurrent burst unit tests in `src/daemon.rs` |
| **P1** | Keep open `Audit` append handle / cached `(seq, prev)` under daemon lock | `Audit::append` adds `+10.24 ms` p95 (`2.49->12.14 ms` `find`) | Cuts warm daemon `p95` back near `3–4 ms` | Existing `audit::verify` hash+MAC chain tests |
| **P1** | Drop `texting_robots` (`120`-LOC parser) + consolidate `dom_query` onto `html5ever` | `-17` unique crates (`6+11`) & eliminates `4` duplicate version splits | Shrinks `Cargo.lock`, proc-macros, & clean build time | Crawl/robots unit + doc extraction parity tests (`#48` corpus) |
| **P2** | Replace `wait-timeout` & `crates/library` `walkdir`; consider FTS5 `content='chunks'` | `wait-timeout` (`4` calls) + `27.6%` (`225,280 B`/1k) SQLite FTS5 duplication | `-2` unique crates + `~27%` smaller corpus DBs | Schema v6 migration + `L1`/`M1`/`C1` & `LIB-*` benchmark gate |
| **P3** | Defer `int4`/binary vector compaction & `mimalloc`/`cargo-pgo` (`#57`) | `int8` AVX2 scan already `< 3 ms` at `50k`; daemon private RAM `4.6 MiB` | Revisit only if `SCAN_LIMIT` > `100k` or bulk embed benches (`#57`) show net win | Strict `M1` / `L1` / `C1` paired bootstrap gate (`BENCHMARKS.md`) |

---

## Verification

- `python scripts/check_repo_hygiene.py --strict` — `0` violations, `0` broken relative docs links.
- `python scripts/third_party.py --check` — exit `0`.
- `cargo tree --locked --duplicates` / `cargo metadata --locked --format-version 1` — verified `437` lockfile packages, `406` default non-dev packages (`384` unique external + `6` workspace), `0` `native-tls`.

---
<img src="https://gitlab.com/johanproust/footnote/-/raw/main/docs/assets/agents/gemini.svg" width="16" height="16" align="absmiddle" alt="Gemini" /> **Antigravity · Gemini 4 Neon**
