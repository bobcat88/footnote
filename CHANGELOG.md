# Changelog

Notable changes to Footnote, newest first. Versions follow semantic versioning, with the bump rule in
[docs/VERSIONING.md](docs/VERSIONING.md). From 16 November 2026 the entries start from
Conventional Commits with git-cliff (`cliff.toml`) and are edited for readers; earlier entries were written by hand. A version's
section is also its GitHub release notes.

## [Unreleased]

### Added

- **Manual Windows compile check on merge requests:** added a fast manual `check:windows` job (`cargo check --locked --workspace --all-targets` on `$WINDOWS_RUNNER`, `allow_failure: true`) to `.gitlab-ci.yml` and `docs/gitlab-ci.hosted-backup.yml` when Rust or Cargo files change so `#[cfg(windows)]` compile regressions can be caught before merging (#1289).
- **Selectable GGUF runtime providers:** add signed ABI v3 GGUF runtimes with `footnote plugins add-provider <folder> --yes` (optionally pinning a 64-hex Ed25519 `--publisher-key`), activate one with `footnote plugins select <id>`, return to the default `llama.cpp` runtime with `footnote plugins reset`, remove added providers with `footnote plugins remove <id>`, and inspect them under `gguf_providers` in `footnote plugins list --json` (#1256, !908).
- **Launcher GGUF runtime picker:** the Models screen now lets you switch between installed GGUF runtime providers and shows a matched benchmark comparison card when benchmark receipts are available (#1257, !906).
- **Hard-erase memory compaction:** `footnote memory-clean --purge <id>` (repeatable) permanently deletes a memory, rebuilds SQLite FTS5 and Tantivy search indexes, clears matching `embed-cache.db` entries, vacuums both databases, and verifies with a zero-byte canary scan that no copy of the purged text remains; it fails closed while another process holds the store open. `footnote memory-clean --compact` reruns the index rebuild and vacuum alone (#1272, !913).
- **Short-session explicit durable decision prompt:** the Memory hook prompts the agent to save when you state an explicit durable decision in a short session, while keeping the default periodic thresholds (`memory.every_turns: 10`, `memory.every_steps: 25`) unchanged (#1273, !907).
- **Opt-in local `SessionEnd` observer:** setting `memory.observer` to `true` enables a default-off, local-only end-of-session observer (configured via flat keys in `memory.json`, with `memory.observer_allow_remote` off by default) that extracts up to 5 missed discoveries after a session ends at zero agent-token cost; run `footnote install --memory` after enabling to register the hook (#1276, !916).
- **Newer memory updates rank first:** explicit replacements now outrank older notes in hybrid recall, lifting top-1 from 25/39 to 35/39 (#1275, !919).
- **Standalone GGUF providers & host handshake:** single-file runtimes now load without llama.cpp companions and support optional `init_ex` (!925).
- **Faster bulk embedding indexing:** length-bucketed batching speeds up FP32 `bekko-a8m` indexing by 1.87× with matching vectors (#1267, !921).
- **Rust embedding benchmark CLI:** `embed_bench` scores, times, and leak-checks splits using production code, auditing 133K rows in ~1.3s (#1270, !922).
- **ONNX CLS pooling support:** ONNX embedding models can now use `"cls-l2"` or `"cls"` pooling alongside mean pooling, keeping existing vectors unchanged (#1261).
- **Multi-worker CPU bulk ONNX embedding:** bulk passage encoding now shards chunks round-robin across lazily allocated CPU worker sessions via `BULK_WORKERS` (keeping a single session on hosts with `<= 12` logical CPUs) with bit-identical chunk output and full idle reclamation, and `embed_bench bench` adds `--workers` plus `short_queries`/`docs_64` fixture aliases (#1268).
- **3D wireframe hero orb, `/benchmarks` SVG page, and December 2026 site receipts:** replaced the landing page particle wave and blurred glass circle with a zero-dependency procedural 3D wireframe focus orb linked to the `Library · Memory · Code · Lean` tabs (with a calmer `minimal` variant, offscreen pause, and reduced-motion still frame), kept `.rv` blocks visible at rest (`opacity: 1`), added a CSP-safe static `/benchmarks` page featuring the LongMemEval-S 500-question miss field, `MEM-31` `0/150` leak grid, `DOC-22` Pareto scatter, `LIB-51` reranker deltas, dashed `LIB-47`/`LIB-50`/`LIB-51`/`DOC-22` receipt rows, and the not-adopted ledger (`MEM-38`, `MEM-39`, `MEM-40`, `COD-13`), and refreshed landing page evidence to verified December 2026 numbers (#1279).

### Fixed

- **Windows `footnote` binary build (`E0603`):** exported `footnote_core::state::to_wide_os` as `pub` so `src/plugins/providers.rs` compiles on `x86_64-pc-windows-msvc` (#1287).
- **GGUF runtime gate on fresh Linux worktrees:** `scripts/check.sh` now resolves `CARGO_TARGET_DIR` (defaulting to `crates/gguf-runtime/target`), creates `<target>/debug/build/deps`, and removes dangling top-level `libggml*.so*` / `libllama.so*` symlinks in `<target>/debug/build` before running `cargo clippy` and `cargo test` on `crates/gguf-runtime`, preventing `llama-cpp-sys-2` 0.1.161 from failing with `NotFound` or retrying into `AlreadyExists` (#1286).
- **Dynamic ONNX embedding dimension and bulk idle drop isolation:** the ONNX encoder now accepts any manifest dimension in `1..=4096` instead of requiring 384, stops query traffic that reuses a loaded bulk session from pinning it open past `max_idle`, and skips allocating `token_type_ids` buffers for models that do not declare that input (#1284).
- **Hardened int8 vector quantization:** rejected `NaN` values and subnormal scale underflows (`scale == 0.0`) in stored vector quantization and `Int8Corpus::new` so corrupt or masked vectors can no longer slip past validation (#1283).
- **Calibrated locked-memory boost in lexical recall:** bounded the locked-memory boost in lexical recall (cap `0.03`, association cap `0.25`), improving FR/EN lexical `nDCG@10` from `0.6371` to `0.7520` and cutting wrong locked top-1 results from `45/120` to `12/120` while keeping hybrid recall unchanged at `0.9146` (#1274, !911).
- **Secret redaction in anchors, tags, merge drafts, and reads:** redacts recognized credentials in `code` anchors, `tags`, and pending merge drafts on write, and masks credentials on read in `memory-list`, startup packs, and `anchored_in_scope` while leaving `personal` scope untouched (#1277, !915).
- **Legacy secret masking across all reads:** passwords and keys in older memories are now redacted in recall, `footnote_get`, anchors, and review (#1277, !920).
- **Memory permission hold & injection warnings:** risky MCP permission grants wait for review and blunt injected directives stay out of startup packs (#1252, !923).
- **Stable schema-count test:** eliminated a flaky race in `a_recall_reads_sqlite_master_at_most_once` (13/100 → 0/100 failures) (#1278, !919).
- **Maintenance, CI, and helper receipt fixes:** resolved a Rust 1.101 `clippy::question_mark` warning in `crates/search/src/rerank.rs` (!905), isolated the skip-log test in `scripts/test_gate_scope.py` and updated the daemon internal RPC test in `tests/daemon.rs` (!910), and added the `provider` field to helper receipts in `scripts/install_local.py`, `.gitlab-ci.yml`, and `docs/gitlab-ci.hosted-backup.yml` (!914, !917).
- **Reranker hardening:** checks the GGUF runtime policy before loading weights, ignores unhashed `config.json` files while still verifying listed ones, excludes non-finite scores from `z_blend_order` stats so finite candidates stay properly ranked, replaces the global reranker mutex with per-model locks and non-blocking `unload()`, and passes borrowed ONNX tensor views without cloning input buffers (#1282).

### Documentation

- **GGUF plugin C ABI v3 specification and conformance harness:** documented the GGUF runtime plugin C ABI v3 contract in `docs/GGUF-PLUGIN-ABI.md` alongside a runnable conformance harness in `crates/gguf-runtime/examples/abi_conformance.rs` (#1255, !909).
- **Stopword removal benchmark decision:** recorded the pre-registered stopword benchmark results in `bench/DECISION.md` (Arm B failed; Arm A remains pending `LongMemEval-S`/`Alloprof`; shipped stopwords remain unchanged) (#1192, !912).
- **Stage-0 exact-anchor benchmark decision:** recorded why the exact-anchor boost was dropped in `bench/DECISION.md` (failed 3/6 gates) (#1271, !924).

## [0.49.0] - 2026-12-29

### Added

- **No more guessed time limits in Claude Code:** a limit the agent picks below your own `BASH_DEFAULT_TIMEOUT_MS` no longer cuts a command short, and a second check on a background command that still runs is answered once with how to wait for it (#1168, !880).

### Fixed

- **Waves 15–16 reliability and security fixes:** 60 fixes across core redaction, memory health/personal store, search lexical WAL replacement safety and embedding generation retry handling, `tsconfig` `extends` traversal budget, plugins, MCP, daemon, and launcher (!886).
- **Persistent Windows runner fixes:** passes `-Force` to `Expand-Archive` in CI and falls back to `Environment.GetFolderPath` when `LOCALAPPDATA`/`APPDATA` are unset under `LocalSystem` in `installer/smoke-test.ps1` (!898).

## [0.48.0] - 2026-12-29

### Added

- **French NIR and RIB detection:** sensitive-content quarantine recognizes valid French NIR (including Corsican `2A`/`2B`) and RIB numbers with standard groupings and check digits (#1179).

### Changed

- **Warm incremental Rust linking:** `code-sync` reuses unchanged Rust reference-linking state in-process under a 64 MiB resident-byte budget with idle-cache eviction and strict fallback parity (#1110, !894).
- **Unused search prototypes removed:** deleted the unshipped `shadow` and `SnapshotCache` prototypes while keeping the live cache byte-estimate helpers (#1193).
- **Benchmark comparisons:** session and performance comparisons refuse runs with different data, profiles, or models; `perf_bench.py compare --allow-mismatch` overrides the performance check (#1236).
- **Curated skills:** skills no longer depend on Footnote-only paths or tools (#1237).
- **Pre-commit formatting:** added `.githooks/pre-commit` to check staged Rust files with `rustfmt` via stdin across worktrees and documented confidential-issue commit hygiene (#1245).
- **Commit hooks & gate timings:** added `.githooks/commit-msg`, marked `.githooks/pre-push` executable with LF line endings via `.gitattributes`, checked commit messages early and whitespace across `origin/main...HEAD`, documented nested-workspace `cargo fmt` commands, and marked the actual failed step (including parallel jobs) in `check.sh` timings (#1248, #1249).

### Fixed

- **Linux launcher Code Map rendering:** moved architecture cards out of SVG `<foreignObject>` into a synchronized HTML overlay layer so WebKitGTK scales and positions cards cleanly inside language boxes, and gated Windows-only launcher imports for clean Linux builds and tests (!888).
- **Memory correction ordering and pending revivals:** keeps overfetched recall pools through reranking, orders live corrections before truncating joined recalls, defers clearing incoming supersession links until pending revivals are approved, adds opt-in `memory.compact_fallback_days` (default `0`), and normalizes RFC 3339 `observed_at` dates (!889).
- **GitLab keyring auth and token redaction:** `scripts/gitlab_api.py` reads `glab` OS-keyring OAuth2 tokens via `Authorization: Bearer`, strips auth headers across host redirects, and redacts credentials from HTTP error bodies before truncation (!887).
- **CI and cross-platform gate fixes:** installs `git` in `.debian-rust`, skips reinstalling matching pinned Rust/MSVC and LLVM toolchains on persistent Windows runners, fixes `scripts/check.sh` encryption fallback and `test_release_local.py` on Linux, fixes `docker-smoke.sh` scope and `project-context` tagging, and closes cross-platform bugs from Waves 1–14 (!882–!885, !890–!893, !895).
- **MCP paths:** `root` and `model` accept local folders only (#1170).
- **Personal store safety:** a personal store missing its `ready` marker is kept instead of removed when `memory.db` is non-empty (#1175).
- **Build filter accuracy:** failed Cargo, C, and ctest builds are no longer reported as `ok`, unrecognized Cargo output is preserved, and Unix signal exits return `128 + signal` (#1211).
- **Python file moves:** moving a Python file updates its relative imports or blocks the move when it leaves its package, while preserving namespace-package renames (#1202).
- **Updater fallback:** a lagging mirror no longer reports "up to date" when the primary source proved a newer release exists (#1230).
- **Uninstall cleanup:** uninstall removes logon tasks registered with forward slashes (#1228).
- **Release safety:** GitLab releases go public only after every file is verified, valid v2 signatures are reused on `--resume`, and overwrites of differing public binaries are refused (#1229).
- **Backlog & gate tooling:** backlog reports respect issue visibility (#1234), and `check.sh` creates `apps/launcher/dist` before clippy in fresh worktrees plus tightens stamp, hygiene, and opt-in feature checks (#1233).
- **Launcher notifications:** each toast stays for its full time and stacked toasts no longer overlap (#1221).
- **Inbox badge:** the count refreshes after status-only updates (#1222).
- **Launcher layout:** the day log, repository list, and library rows no longer overlap in narrow windows (#1224).
- **Launcher actions:** text typed while a memory saves is kept, each row stays locked until its own action ends, and switching projects clears the previous symbol (#1226).
- **Benchmark tools:** Parquet datasets convert again, and `compare.py` rejects partial, mismatched, or altered receipts (#1235).
- **Code map:** packages in folders named `app` or `lib` stay separate (#1206).
- **Symbol lookup:** `Owner::name` is found beyond the first 100 matches, and `path::Owner::name` matches the owner precisely (#1204).
- **Usage totals:** savings subtract retrieved output and count commands that grew, `cache-diagnose` uses synced prices, and Claude logs take the faster reader (#1217).
- **Missed commands:** `gain --missed` counts `footnote run` as covered, reads subcommands after options such as `kubectl -n`, keeps `pnpm -w` subcommands, and refreshes when rules change (#1216).
- **Code audit accuracy:** `footnote-allow` comments work above JS/TS `export` statements, Python `elif` chains are no longer over-scored, and `--base` hides invalid suppressions that already existed (#1207).
- **Project paths:** manually added projects are saved with their full path (including Windows UNC paths), and the project list checks the code graph in the selected state folder (#1220).
- **Steadier docs crawls:** failing pages are retried at the back of the queue (at most three times) with backoff, stops after six consecutive slowdown pauses, honours date-style `Retry-After` headers, and warns on partial crawls (#1194).
- **Credential redaction:** covers more header, passphrase, and key formats while stabilizing minified JSON and skipping dollar expressions; text and Markdown sources re-index once (`utf8-v5`) (#1173).
- **Sensitive-content checks:** recognize Unicode separators, double spaces, and quoted labels (#1178).
- **Untrusted-source tracking:** recognizes more shell and PowerShell command forms (#1171).
- **Cached docs matching:** cached sites match by port and version path, and live fetch matches library names by whole word (#1195).
- **Gate failure reporting:** `check.sh` runs remaining test steps and parallel jobs after a failure and prints every failed step without stamping (#1242).
- **Test stability:** removed or relaxed load-sensitive wall-clock limits across six test files (#1243).
- **Command-wrapping flags:** `keeps_running` distinguishes valued `-w` and `-f` flags per command while keeping `kubectl -w` and `pnpm`/`yarn`/`bun` script `-w` as watchers (#1244).
- **Dissolve safety:** dissolve plans remove plain JS/TS and Python self-imports when locally declared, block unsafe nested, compound-line, and re-exported cases, and propagate parse-depth errors (#1203).
- **Worktree paths:** `canonical` and `worktree_main_root` resolve `..` lexically without following symlinks (#1212).
- **Hook decision log:** reuses `append_line_capped` for rotation and link checks (#1215).
- **Search cache & embed cache:** skips caching a `ConnScopedCache` entry built across a concurrent write, hashes sorted private memory IDs, evicts retired models from RAM caches, and recreates `embed-cache.db` once on missing table, column, or index (#1188).
- **Launcher downloads & updates:** download cancel, restart, and update confirm before stopping active downloads and agree on already-exited or racing cancels (#1223).
- **Encrypted-store state:** scrubs legacy session delivery and clean-report fields and runs clean-state scrubbing on `personal use` (#1177).
- **Launcher contrast & keyboard:** badge text uses `--acc-ink` on solid `--ok`/`--bad` fills (5.12:1–11.10:1 across all five palettes), palette radios use roving arrow-key navigation with one tab stop, and CodeMap ignores global `Escape` when handled or when a popover or dialog is open (#1225).
- **Memory supersedes scope:** MCP `supersedes` checks project scope before reporting lifecycle status (#1180).
- **Local release preflight:** `release_local.py` checks workspace version, local and remote tags when publishing, required tools, and `llvm-objdump`, keeps `--features llama` on `--allow-missing-plugins`, enforces the 24-hour future-timestamp skew check in `sign_release.py`, and flags missing digests in `github_bridge_release.py --check` (#1231).
- **Encrypted-store plain-open guard:** compares store paths via `normalize_path_key`, refuses plain opens of `memory.db` beside `key.id` or exact `ready` marker bytes, and writes `memory.encrypted_store` before `memory.db` (#1176).
- **Status accuracy:** `footnote status` and `find/search` reuse `policy_bool_switch`, broken `memory.json` is reported inside the `memory` block, and recall reports specific `"keyword only: ..."` reasons (#1219).
- **PDF extraction & precheck:** raised stream/total caps to 16 MiB / 64 MiB, added bounded ASCII85/ASCIIHex/chained-filter decoding, added `Undecided` fallback to `tools/extract.py`, and expanded `/Type /ObjStm` within budget (#1196).
- **Command output limits & encoding:** caps spool files at 64 MiB and total stored output at 512 MiB, reads handles and `--stdin` with lossy UTF-8, pages large handles under the 256,000-byte response limit with `truncated`/`next_lines`, verifies `prior_handle` exists on disk, and updates `HOW-TO.md` (#1213).
- **Search test isolation:** `concurrent_helper_slots_never_exceed_process_cap` uses a local counter instead of the process-global one, and unused `SCAN_THREAD_BUDGET_OVERRIDE` was removed (#1250).
- **HTML nesting limits:** `Emitter::table()` formats only the outermost `<pre>`, and chunked `html5ever` parsing bounds DOM nesting depth and depth-update visits (#1198).
- **Launcher editors & Codex:** bare editor names no longer fall back to relative `PATH` entries, `.cmd`/`.bat` shims use `WindowsSystemTool::Cmd`, Codex launches with `CREATE_NO_WINDOW` on Windows, and a `null` installer exit code prints `"the installer could not start"` (#1227).
- **Upgrade rollback & cleanup:** the installer retries renames, aborts and restores if the launcher is locked, and prunes only after success (keeping the exact engine copy set aside); the updater cleans staged files on error, prunes `.staged-*` older than a day, retries version probes on sharing errors, and keeps updates green if post-swap pruning fails (#1232).
- **Unix command pipe drain:** Linux and macOS bound post-exit draining to 150 ms with `waitid`/`poll`/`FIONREAD`, and `--raw` treats stdout `BrokenPipe` as a clean end (#1214).
- **Merge proposals:** proposals record and check their `--db`, deferred/low-cap proposals stop blocking scheduled merges, and manual `--merge` persists `merge_cursor` (#1181).
- **CLI databases & error streams:** `remember` and `memory-tag` use the default memory database, `memory-review` and `activity` forward `--db`, and text/markdown commands print plain errors to stderr (#1218).
- **Async embed job states:** completion, failure, and drop updates require matching `in_progress` status and `attempts`, savepoints check ownership and liveness before hints/recurrences, and `restore` clears terminal queue rows including undone merges (#1185).
- **`apply_patch` code sync:** `PostToolUse` parses `Add`, `Update`, `Delete`, and `Move to` headers, resolves deleted/moved paths through their canonical ancestor, and syncs each matching tracked repo root once (#1183).
- **Lock-file races & capped pruning:** idle lock files are removed while holding the guard, Windows verifies handle-vs-path identity and retries sharing/`DELETE_PENDING` opens, and `.proc-prune.stamp` is written only when pruning is uncapped (#1187).
- **Code git queries:** `git_diff` runs with a 30 s timeout and 16 MiB stdout cap via `deep::run_limited`, `impact_diff` drops `.footnoteignore`-excluded paths with `counts.excluded_files`, and `git status` sets `LC_ALL=C` (#1172).
- **Lock-file retry bounds:** `atomic.rs` propagates Windows lock identity errors instead of swallowing them and caps lock-acquisition retries at 100 (#1187).
- **Scoped npm & PyPI doc keys:** resolves large scoped npm packages via version/latest/packument lookups and normalizes PyPI names per PEP 503 while reusing matching legacy corpora (#1200).
- **Reranker GPU settings & recovery:** allows GPU on macOS Metal, re-checks warm GPU settings, drops broken GPU sessions before CPU fallback, validates ONNX output shapes, and checks `gpu-rocm` policy in `LlamaSlots::on_gpu` (#1189).
- **Search ranking & unreadable indexes:** keeps `per_source` aggregation across empty first Tantivy windows and reports corrupt index metadata as `IndexState::Unreadable` without caching it (#1191).
- **Crawl host pinning & HTTPS downgrades:** pins crawls to the settled starting host so page, sitemap, and `llms.txt` redirects to other hosts or ports (including cross-host `llms.txt` or sitemap redirects) are no longer read, and blocks `http -> https -> http` downgrade chains before sending the third request (#1174).
- **Memory matching & abstention:** trims trailing separators in anchor checks, handles NFD combining diacritics in near-duplicate prefiltering, trims `session` on save, and applies `max_rescue_attempts == 0` only to `ConfidenceBand::Uncertain` (#1186).
- **Hook session merges & UTF-8 columns:** `TurnEvent` starts from the disk session while preserving `PreInvocation` branch hashes and `subagent`, branch-switch exits update only `branch_hash` under the lock, keyed blocks deduplicate against `impact_shown`, and prose-lint masking preserves UTF-8 byte offsets (#1182).
- **Launcher component test stability:** preloads lazy `Projects.jsx` and `elkjs` modules in `beforeAll` to eliminate cold dynamic-import spikes in `test:components` (#1246).
- **Sitemaps, `llms.txt` & robots cap:** keeps query strings when deduplicating sub-sitemaps, probes `<scope_dir>/llms.txt` for slashless URLs, replaces `urls::links()` with linear `markdown_links()` supporting titles, angle brackets, and balanced parentheses, and drops potentially truncated lines at exact 512 KiB `robots.txt` caps (#1199).
- **Impact walk & fail-closed diffs:** propagates every `(id, root_seed)` pair across batched frontiers, marks capped walks/lists as `truncated` with matching hints, replaces 50 ms polling with `wait_timeout`, and fails closed on `git config`, `rev-parse HEAD`, and `ls-files` errors (#1205).
- **Docs refresh consistency:** removes stale `.pages` on successful `--from` builds outside the source dir, restores and stops on `Recheck::Gone` removal errors, reindexes on `finish` errors, and aborts live-fetch stores if scope changed mid-request (#1197).
- **Version, signature & backlog checks:** `next-version.py` checks `packages[""].version` and validates replacement counts before writing, `agent_metrics.py` requires known agent names in signatures, and `_backlog_scoring.py` buckets `skills`, `security`, and `docs` separately (#1240).
- **Code freshness for skipped files:** tracks content-skipped files in an optional `skipped_files` table without bumping `SYNC_VERSION` or polluting `stamps`, triggers re-indexing on in-place changes, and skips sibling linked worktrees in `freshness.rs` (#1208).
- **Nested code fences & HTML meta charset:** tracks CommonMark fence character and length without changing `CHUNKER_TAG`, and falls back to `<meta charset>` (via `output_encoding()`) on invalid-UTF-8 HTML lacking a header charset (#1201).
- **Background embed idle & cooldown:** tracks background drain activity separately from `IN_FLIGHT` so idle models unload without affecting exit timing, and records prewarm failures with `from_prewarm` so multiple broken models cool down across saves (#1190).
- **Dissolve eager top-level uses:** blocks Python and JS/TS dissolve plans when removed bindings are used eagerly at load time (including f-strings, wildcard imports, TS parameter decorators, parenthesized IIFEs, and destructuring defaults) and checks exported names for aliased-export shadows (#1247).
- **HTML node cap & PDF helper limits:** bounds per-page DOM nodes (with overflow containment) and applies OS memory limits to isolated PDF helper processes, plus handles two remaining precheck edges (#1251).

### Documentation

- **Contributor and launcher docs:** clarified lean rules, gate scope, and issue areas, and added Plugins and Footnote Enterprise to Launcher setup docs (#1241).

## 0.47.1 - 2026-12-28

[Visual gains report](docs/releases/v0.47.1.html): quieter `code-dead` and `trace --cut` output, filters and pagination, safer Windows Git Bash lookup, and the `#1108` benchmark study (!865, !873, !879).

### Added

- **`code-dead` filters and pagination:** filter by `--path`, `--confidence`, `--status`, `--limit`, and `--offset` in CLI and MCP (`tools/list` 3,958 B) (#1165, !879).
- **Second-hop study and harness:** adds the `#1108` held-out receipt and `scripts/session_bench.py` with immutable provenance receipts and timeouts (!873).

### Fixed

- **Fewer `code-dead` false positives:** recognize serde/clap callbacks, PyO3, Next.js App Router, Pydantic, `#[cfg]` siblings, traits, and `mock.patch` (#1164, !879).
- **Cleaner `trace --cut` and dedup:** skip blank-name `kind="other"` and module-marker SCIP noise in `trace --cut` and deduplicate dead-symbol rows (#1166, !879).
- **Accurate MCP status counts:** classify `footnote_code` validation and `no code graph` errors as client errors instead of step failures (#1167, !879).
- **Safer Windows Git Bash discovery:** find Git Bash from recognized Git-for-Windows layouts on `PATH` and exclude WSL `System32\bash.exe` (!865).

## 0.47.0 - 2026-12-28

[Visual gains report](docs/releases/v0.47.0.html): cleaner `code-audit` and `code-dead` results, Rust unbuilt-variant detection, Footnote self-cleanup, and the `audit-agent-context` skill (!866–!877).

### Added

- **Rust unbuilt enum variants:** `code-dead` flags variants read without construction, skipping `#[cfg(test)]` items and `let ... else` (#1153, !871, !876).
- **Audit summary counts:** `code-audit` returns top-level `counts` (also with `--base`) and ranks `code-dead` findings before truncation (#1162, !870).
- **`audit-agent-context` skill:** measure injected vs. on-demand rules and verify a failing violation check before trimming prose (#1163, !877).

### Fixed

- **Fewer false `import_cycles`:** ignore parent-child edges in `code-audit` and break Footnote's `src/hook ↔ src/mcp` cycle (6 → 0) (#1161, !866, !876).
- **Quieter `code-dead` output:** downgrade Rust types, trait methods, and PascalCase JSX to `perhaps`; keep `Drop::drop` and dunders (#1159, !867, !874).
- **Skip generated/minified files:** exclude `*.bundle.*`, `*.min.*`, minified JS/TS/CSS, and `bindgen_*.rs` from `code-audit` and indexing (#1158, !868, !874).
- **Cleaner symbol indexing:** skip JS/TS DOM `on*` event assignments, empty names, `kind == "other"`, and SCIP parameter/module markers (#1160, #1162, !869, !870).
- **Real C and C++ names:** unwrap declarators in `code-audit` so static wrappers, helpers, and complexity rows show actual function names (!872).

### Changed

- **Footnote self-cleanup:** removed 4 pass-through wrappers and unified duplicate helpers across crates (21 → 5 duplicate groups) (!875, !876).

## 0.46.0 - 2026-12-27

[Visual gains report](docs/releases/v0.46.0.html): first published release after `v0.44.0` (`v0.45.0` was tagged without binaries), adding MCP `trace` and safety/reliability fixes (!858–!863).

### Added

- **MCP `trace` op:** ask agents what deleting a symbol breaks and orphans via `footnote_code` with `op="trace"` and `cut: true`, read-only (#1153, !863).

### Fixed

- **Reliable recovery QR codes:** avoid masks that mimic QR finder squares so scanners decode every random key cleanly, 0 failures in 100,000 tests (#1156, !861).
- **Safer `trace --cut`:** public exports, `main`, and test functions are no longer reported as orphaned or cascaded when an internal caller goes away (#1153, !862).
- **Taint variable-URL fetches:** `footnote fetch "$URL"` now marks output as untrusted content even when the URL is not a literal (#1004, !859).
- **Clearer `code-dead` help:** describe unused and test-only symbols across indexed languages alongside COBOL checks (!859).

### Performance

- **Faster Windows checks:** cap default nextest concurrency at 12 threads on large Windows hosts, cutting full test time from 540 s to 216 s (#1150, !860).

## 0.45.0 - 2026-12-27

[Visual gains report](docs/releases/v0.45.0.html): tools to clean up a messy codebase (!850-!856).

### Added

- **`footnote code-audit`:** find copy-pasted functions and blocks, even with renamed variables, in supported languages (#1151).
- **Complexity and import cycles:** `code-audit` reports hard-to-read functions and modules that import each other (#1152).
- **Audit only your change:** `code-audit --base <ref>` reports just what is new or worse than that revision (#1152).
- **Cleanup hints:** spot pass-through wrappers and tiny single-use helpers; hints only, never failures (#1154).
- **Dead code and safe deletion:** `code-dead` lists unused symbols, and `trace <name> --cut` shows what deleting breaks (#1153).
- **`footnote fetch <url>`:** read one web page as an outline, then search or slice it from a one-hour cache (#1004).

### Performance

- **Lighter rebuilds:** rebuilding with two models now holds one batch of text in memory, 21 MB down to 1.3 MB in tests (#1118).

## 0.44.0 - 2026-12-27

[Visual gains report](docs/releases/v0.44.0.html) (10-round audit sweep + feature merges, MRs !813–!848; 0 open bug issues remaining).

### Added

- **Opt-in local cross-encoder reranking:** Rerank search and recall hits with `bge-reranker-v2-m3` or `mmarco-mminilm-l12`; off by default (#1101).
- **Opt-in rerank logit abstention gate:** Filter low-logit false positives with `--min-rerank-logit` when a reranker is active; off by default (#1107, !844).
- **Module-aware Code Map:** Detect real modules from manifests with source-root peeling and disambiguated names instead of colliding `src` cards (#1146, !843).
- **Fast flat WASM Code Map by default:** Bundled zero-import WASM layout with fan-out balancing and exact compaction; opt out via toggle (#1100–#1106).
- **Opt-in Windows ROCm backend:** Support AMD ROCm for bulk document embeddings behind `FOOTNOTE_EMBED_DEVICE=rocm` with manifest pinning (#1111).
- **Turn-aligned chunking for dialogues:** Keep multi-speaker transcript turns intact for higher recall Hit@1 without changing schema (#1099).

### Performance

- **Byte-budgeted vector cache and thread cap:** Replace the 8-slot cache with a 256 MiB LRU budget and add a non-blocking scan-thread cap (#1148, !842).
- **Skip full verify on append-only writes:** Avoid full-text SHA-256 rescans when a new note awaits async embedding (#1078, !848).
- **Retire unused embedding models:** Remove old model vectors, cursors, and rows so `embedding_journal` stays bounded on rebuild (#1117, !847).

### Security & Hardening

- **Encrypted store leak fixes and scrubbing:** Stop plaintext clean/seen-log leaks, refuse plain open without markers, and scrub legacy files (#1134, #1135, #1143).
- **Safe git execution in code tools:** Disable git signature programs, lazy fetch, and submodule filters; keep pushes unsigned (#1112, #1113, #1142).
- **Downgrade protection and v2 signatures:** Refuse releases older than the installed engine and emit signed timestamped `footnote-sig-v2` files (#1131, !831).

### Fixed

- **Installer restore, UTC stamps, and cleanup:** Restore binaries on failed upgrade, stamp copies in UTC, and remove logon tasks on uninstall (#1130, #1132, #1133).
- **Launcher polish and honesty:** Fix Windows cmd/terminal editors, keep Palette drafts, stack sticky toasts, and confirm reset/cancel (#1126–#1129).
- **Search and recall correctness:** Fix candidate cache race, cap reranked records, preserve west-of-UTC handoff TTL, and clamp `clean_days` (#1114–#1116, #1136).
- **Code graph and docs reliability:** Refresh graphs before refactor, report `impact` truncation, update `urls.json`, and honor `Crawl-delay`/429 (#1119–#1125, #1147).
- **Hook budget and CI hygiene:** Route prose lint through the turn budget, keep recall out of code-tool backoff, and check doc links in CI (#1137–#1140).
- **Stable code graph symbol IDs:** Preserve IDs across line shifts and retire deleted symbol IDs for the lifetime of the graph (#1109).

## 0.43.0 - 2026-12-26

[Visual gains report](docs/releases/v0.43.0.html) (Waves 8–10, MRs !777–!794; 14 issues closed).

### Added

- **`footnote gc` reclaims state disk space:** A dry run unless `--apply`, it removes old hook files and orphaned code graphs and vacuums caches, never models, logs, keys or memory databases (#1088, !787).
- **`footnote docs compact` shrinks docs databases:** A dry run unless `--apply`, it migrates v5 corpora to v6 and vacuums them, with opt-in `--ntfs-compress` for `.pages` folders on Windows (#1089, !788).

### Performance

- **Parallel cross-library search with deadlines:** Related lookups (2 s) and `find` / `recall(all)` (5 s) now return partial hits plus `skipped`, and scans of 32 or more corpora no longer evict hot search indexes (#1084, Refs #1078, !779).
- **Smaller code graph databases:** Unresolved calls now share deduplicated candidate lists, redundant indexes are gone, and full rebuilds run `VACUUM` (#1092, Refs #1083, !783).
- **Faster `docs_auto` tests:** Local HTTP fixtures now listen on both `127.0.0.1` and `[::1]`, cutting `docs_auto` from 142.92 s to 10.34 s (#1090, !785).

### Security & Hardening

- **Bounded refactor plans and `SKILL.md` reads:** `code_refactor` plans are size-capped (16 MiB on stdin), `--out` is written atomically, and symlinked `SKILL.md` entries are skipped (#1033, !777).
- **Pinned and verified release artifacts:** Releases pin `pdfium.dll` and `onnxruntime.dll` hashes, compare asset SHA-256 on retries, verify the build manifest on resume, and ship Linux assets again (#1082, !778).

### Fixed

- **Launcher plugin removal, errors and daemon pipes:** Plugin removal no longer reports false success, stopping an active model download asks first, screens stop showing healthy or empty defaults on errors, and the daemon bridge pools 3 pipes (#1085, !780).
- **Partial hook probe replies are kept:** A stalled skills suggestion no longer discards a memory recall that already arrived, and Windows pipe polling sleeps at most 4 ms for the first 250 ms (#1086, !781).
- **Local gate blind spots:** `check.sh` now treats compiled-in docs and fixtures as code, tests shipped FFI/GPU code and more encryption suites, and refuses stale or partial gate stamps (#1083, Refs #1090, !784).
- **Benchmark and Launcher lint checks:** Benchmark scripts now fail instead of masking errors, and the Launcher CSS linter catches more raw values (#1090, !785).
- **Stale daemons retire after an upgrade:** The MCP proxy now replaces an idle daemon whose binary changed, without dropping in-flight calls or using up reconnect attempts (#1087, !786).
- **Embedding cache shrinkage and hook-file pruning:** `embed-cache.db` now releases all its free pages, and only real removals count toward the 32-file prune cap (#1088, !787).
- **Palette queries skip live docs fetches on the warm daemon:** `footnote find` gained `--no-live-fetch` for Palette's partial queries without setting `FOOTNOTE_NO_LIVE_FETCH`, keeping the daemon path active (#1093, !789).
- **GPU embedding restart retry no longer flips the toggle:** Failed restarts keep **Restart now** active instead of offering a **Try again** button that reverted the setting, and **Later** clears the error (!790).
- **Isolated `llama` verification cache test:** Passed the cache slot into `verify_runtime_cached` so parallel `--features llama` tests stop racing the shared process cache (!791).

### Changed

- **`code_unresolved` limits and clearer dead-code results:** `op=unresolved` now obeys `limit` (default 50, max 200), `op=dead` notes it is COBOL-only, and `tools/list` drops from 3,993 to 3,967 bytes (#1092, !783).
- **Removed about 3,000 lines of dead code:** Unwired cascade and routing experiments are gone, and privacy, HTML sanitizer and prompt-budget tests now exercise the shipped code (#1091, !782).
- **Launcher cleanup and shared helpers:** Removed 13 dead CSS classes, 2 unused tokens, dead props and test-only exports, 6 unused allowlist entries, and duplicate `public/favicon.png`; broke the `Sidebar`/`App` cycle, paused Enterprise tour glow when idle, and shared `is_valid_npm_part`, `is_not_found`, `table_exists`, and `eval_fr_en_memory.py` metrics (#1093, !789).
- **Recorded hybrid per-source ranking and agreement study:** Benchmarked post-fusion multi-chunk aggregation and a fixed top-20 query-text agreement residual across held-out corpora and kept the existing hybrid ranker unchanged after neither arm cleared all pre-registered gates (#1094, LIB-49).

## 0.42.1 - 2026-12-26

[Visual gains report](docs/releases/v0.42.1.html) (Waves 5–6, MRs !766–!772; 4 issues closed, 2 performance improvements).

### Performance

- **Faster window `docs list` with stamp caching and parallel probing:** `docs list` now keeps a bounded (4,096-entry) cache of per-corpus counts and index state keyed by DB, `-wal`, `.tantivy/`, `footnote.json`, and header stamps while keeping job state and index lock checks live, cutting 400-corpus p50 from 356 ms to 61 ms warm (-82.9%), 1,117 ms to 328 ms at 8 concurrent (-70.6%), and 426 ms to 193 ms on first read (-54.7%) with byte-identical output. Window reads now also record allowlisted `read.<args>` telemetry spans (Refs #1079, !772).
- **Larger row-check cache for full-library recalls:** Raised `MAX_VERIFIED` from 64 to 1,024 so `footnote_recall(all: true)` stops thrashing across 400+ library corpora, cutting warm 407-corpus p50 from 365 ms to 308 ms (-15.6%) and 8-concurrent p50 from 2,210 ms to 1,654 ms (-25.2%) with flat steady-state memory (Refs #1078, !767).

### Security & Hardening

- **Update rollback floor across mirrors and stage-before-stop plugin refresh:** Propagates a verified primary release signature timestamp to mirror fallbacks, stages and verifies multi-file plugin updates before restarting live workers, re-hashes staged copies under the lock, uses `symlink_metadata` and Windows case-insensitive companion matching, and switches update/plugin/model reads and copies to bounded `open_regular_read` (#1059, !766).
- **No-follow regular-file opens and atomic private store directories:** Routes lock, log-append, record-append, and personal-store metadata opens through a unified `open_regular` helper (`O_NOFOLLOW | O_NONBLOCK` on Unix, `FILE_FLAG_OPEN_REPARSE_POINT` on Windows, opened-handle regular-file verification), creates personal-store directories atomically private with `create_private_dir_new`, and removes SQLite `-wal`/`-shm`/`-journal` sidecars in `StagingDir::drop` (#1062, !771).

### Fixed

- **Restored bilingual memory evaluation CLI and recorded lexical ranking study:** Restored `scripts/eval_fr_en_memory.py` against the supported local `memory-recall` CLI (#1080, !769) and recorded the lexical ranking follow-up benchmark data (#1081, !770).

## 0.42.0 - 2026-12-26

[Visual gains report](docs/releases/v0.42.0.html) (Waves 3–4, MRs !761–!764; 4 issues closed).

### Added

- **60-day retention rotation for audit and metrics logs:** `audit.jsonl` now seals weekly into chained `.seg` files verified end-to-end by `footnote audit verify` (with a 45-day minimum tamper floor), and expired rows are pruned from `metrics.jsonl.old` under `FOOTNOTE_TELEMETRY_RETENTION_DAYS` (45–60 days, default 60) (#1071, !762).

### Performance

- **Faster cold `footnote remember --model` saves:** Cold CLI memory saves with ONNX models now load models in parallel and parse tokenizers alongside ONNX session creation, cutting median default-pair latency from 1,122 ms to 759 ms (-32%) and p95 from 1,304 ms to 855 ms (-34%) (#1075, !764).

### Fixed

- **Tighter MCP schemas and one-line error examples:** `footnote_code` now declares `limit` bounds in its schema, `footnote_get` and `footnote_remember` document their argument shapes within the 4,000-byte `tools/list` budget, and bad arguments or search regex errors return a single-line working example (#1068, !763).
- **Daemon hook RPC argument bounds:** `skills_args` now bounds configured model lists to the daemon's limits (falling back to `null` when none fits) and multi-file `edit_impact` skips oversized plan paths instead of rejecting the entire batch (#1067, !761).

## 0.41.0 - 2026-12-26

[Visual gains report](docs/releases/v0.41.0.html) (Waves 1–2, MRs !751–!759; 8 audit issues closed).

### Added

- **Secret redaction on library and memory ingest:** Redacts detected secrets automatically before storing indexed documents or agent memories.
- **Curated `make-launch-video` skill:** Added `skills/make-launch-video/` (`SKILL.md`, `references/pacing-and-audio.md`, zero-dependency `scripts/video-check/video_check.py` with unit and `ffmpeg` smoke tests, and `_sources.md`) covering human-paced storyboards, smooth transitions, framed live captures, authentic fonts, balanced EBU R128 loudness, and `V1–V7` automated checks.
- **Distinct telemetry for Lean B outline redirects:** Footnote now tags intentional large-file outline redirects as `outline_redirect` in `usage/lean.jsonl` and `lean-hooks.jsonl` so audits and operators can separate them from real hook errors without weakening enforcement (#1070, !758).
- **CI queue and quota fallback runbook:** Added a troubleshooting section in `CONTRIBUTING.md` covering GitLab `ci_quota_exceeded` / runner-queue triage, authoritative local checks, and self-hosted runner setup (#1077, !756).

### Changed

- **Pre-stem EN/FR stopword downweighting and path-only multi-chunk source ranking:** Added zero-schema lexical query planning (`STOPWORD_WEIGHT = 0.15` when a query has at least two content terms, classified before English stemming) and path-only diminishing secondary-chunk aggregation (`s_1 + 0.20*s_2 + 0.04*s_3`) under `per_source == 1`, improving zero-model lexical and hybrid precision across LoCoMo, `Alloprof` FR, and `fr_en_memory_eval_v1` with `0 B` index growth and `+0.20 ms` warm p50 latency (#1065, `LIB-47`).
- **Updated SQLCipher, `rusqlite`, and toolchain pins:** Upgraded bundled SQLCipher to 4.22.0 and `rusqlite` to 0.44, enabled `trim-paths`, and refreshed dependency and WSL Linux plugin pins.

### Performance

- **Per-step `check.sh` timings and narrower scoped clippy:** `scripts/check.sh` prints seconds spent in every phase on every exit, and `rust-scoped` runs only the alternate-feature clippy passes that compile changed crates while leaving `--full` unchanged (#1074, !755).
- **Opt-in GGUF daemon RAM benchmarking:** Added `--model` / `--gguf` to `scripts/ram_bench.py`, fixed silent empty-recall warm measurements, and recorded Windows `jina-v5-nano` RAM figures (`203.1 / 145.0 MB` warm, `25.8 / 7.9 MB` idle unloaded) under `INF-35` in `BENCHMARKS.md` (#1076, !757).
- **Keep `sccache` active in local builds:** `scripts/install_local.py` and `HOW-TO.md` now preserve `RUSTC_WRAPPER` by default and fall back only on Windows `sccache` errors (`os error 206` or `sccache: error:`) (#1073, !751).

### Fixed

- **Keyword fallback when an embedding model fails during recall bursts:** Resident daemon `footnote_memory_recall` now degrades cleanly to keyword ranking (`lexical_fallback: true`) when a trusted model fails to load or run instead of failing every call in a burst, while still failing closed on refused models and logging accurate sanitized `error_category` values in `audit.jsonl` (#1066, !759).
- **30-second failure backoff for broken embedding models:** After a failed encoder load, repeated queries fail fast for 30 seconds instead of reloading the broken model on every turn, retrying immediately if the manifest hash changes (#1072, !752).
- **Clearer refusal for a removed worktree:** `footnote_code` now reports when a `root` folder does not exist instead of calling it an unknown project, with regression coverage for linked Windows worktrees (#1069, !753).

## 0.40.0 - 2026-12-25

[Visual gains report](docs/releases/v0.40.0.html) (Wave 41, MR !744; 13 issues closed).

### Added

- **Read-only plugin, runtime, and model directory overrides:** Added `FOOTNOTE_RUNTIME_DIR` (state-shaped root for `plugins/` and `gpu/`), `FOOTNOTE_PLUGINS_DIR` (precedence over `FOOTNOTE_RUNTIME_DIR/plugins`, plus `no_links`-checked sibling `../gpu`), and `FOOTNOTE_MODELS_DIR` with absolute non-UNC path validation, full `no_links`/policy/receipt/SHA-256 verification, and read-only mutation refusals across `plugins` and `models` (`models use` stays allowed). Updated `scripts/perf_bench.py`, `scripts/ram_bench.py`, and `docs/OPERATIONS.md` (#1047, !744).
- **`--strict-hybrid` and dense vector usage metadata:** Added `--strict-hybrid` to `footnote search` (rejecting `--mode lexical`, empty auto-selected models, or any individual model with zero live vectors) and exposed `dense_strategy`, `with_vectors`, and `lexical_fallback` across hybrid search and memory recall JSON output (#1048, !744).
- **Multi-DB JSONL `footnote search --batch -` mode:** Added a bounded 64 KiB line reader, `#[serde(deny_unknown_fields)]` request schema, read-only non-encrypted DB enforcement, canonicalized model paths for resident encoder pooling across databases, `#1048` `strict_hybrid` support, 256,000-byte reply cap, and structured `{"error", "line"}` responses exiting `1` on any failure (#1049, !744).

### Performance

- **Split eager Launcher CSS, lazy-loaded `elkjs`, and fixed `Plugins.jsx` cancel-restart race:** Replaced monolithic stylesheets with `base.css`, window styles (`mini.css`, `palette.css`, `shell.css`), and lazy screen CSS (`index-*.css`: `124.19 → 16.52 kB`, `-86.7%`), dynamically imported `elkjs` so `elk-worker.min.js` (`1.44 MB`) loads only for `CodeMap`, and replaced `cancelledRef` with monotonic `downloadTokenRef` plus `confirmUpgrade` `cancelled` cleanup and `CodeMap` retry clearing (#1044, !744).

### Security & Hardening

- **Neutralized git diff prefix overrides, `--stat` truncation, and `log --graph` leading `_`:** Forced `-c diff.mnemonicPrefix=false -c diff.noprefix=false` and `--src-prefix=a/ --dst-prefix=b/`, widened `--stat` and dropped truncated `...` lines fail-closed, and preserved leading `_` filenames in `strip_graph` (#1046, !744).
- **Persisted agent-skills taint eviction watermark & bounded review/lock I/O:** Stored `evicted_through_unix` in `.tainted-sessions.json` so absent known sessions remain `Unverified` within `TAINT_TTL_SECS`, replaced unbounded `fs::read` in `review.rs` with `bounded_read`, and switched lock/file opens to `open_lock_file`/`open_regular_read` + `FileUnlockGuard` (#1058, !744).
- **Added `CodeGraphPool` generation guard & hardened readiness/`read_cap`/atomic opens:** Prevented `evict`/`clear` races from re-inserting stale handles, and switched bare opens across `readiness/{git,ctx,graph}.rs`, `read_cap.rs`, and `atomic.rs` to `open_regular_read` with bounded reads and `no_links` (#1060, !744).
- **Enabled `cipher_memory_security` & verified `temp_store == 2` on keyed opens:** Enabled and checked `PRAGMA cipher_memory_security = ON` and `PRAGMA temp_store = MEMORY` (via `PRAGMA compile_options`) before `c.key(...)` in `keyed_connection` and reused helpers in `copy_encrypted` (#1061, !744).

### Fixed

- **Normalized Windows extended paths for Tantivy & reported excluded index entries:** Added `\\?\` / `\\?\UNC\` normalization across Tantivy staging/build/meta/open paths while keeping `dir_of` unprefixed, emitted count-only `excluded_entries` (never pushing to `problems.skipped`) with a diagnostic `warning` only when `indexed + unchanged == 0 && excluded_entries > 0`, and preserved both in `src/find/corpora.rs` (#1051, !744).
- **Skipped MSVC CRT static destructors on exit & capped `remember` stdin explicitly:** Added `exit_skipping_crt_destructors()` flushing stdout/stderr and calling `std::process::exit(0)` on MSVC so CRT destructors do not race statically linked ONNX Runtime workers, replaced silent `Read::take` with explicit 512 KiB `read_capped` error reporting, documented `1..=50` `MAX_BATCH`, and added `maxItems: 50` to `footnote_remember`'s MCP schema (#1052, !744).
- **Hook `quick_git_timeout` test floor, saturating token sums, and read-only failure DB:** Routed `branch_changed_anchors` timeouts through `pub(super) quick_git_timeout` (`5_000 ms` `cfg!(test)` floor, unchanged release budgets), switched transcript token sums to `.saturating_add(...)` with `LazyLock` `MODEL_NEEDLE`, and opened `memory.db` read-only in `handle_post_tool_failure` unless recording a surfaced fix (#1009, !744).
- **Released Unix `flock` locks via `FileUnlockGuard` in daemon:** Eliminated child-fd lock inheritance flakes in `is_running_probes_lock_without_opening_daemon_session` (`0/200` failures in WSL parallel soak) (#1025, !744).
- **Fixed oversized MCP reply envelope, bounded project reads & respawned dead embed workers:** Checked `message["result"]["content"].is_array()` before returning `tool_envelope` (returning `-32000` otherwise), hardened `recorded_project_roots` and `db_change_counter`, and respawned panicked/finished `AsyncEmbedDrainer` workers (#1032, !744).

### Changed

- **Mandatory `ffmpeg` motion inspection in `review-ui-quality`:** Added `ffmpeg`/`ffprobe` prerequisite, `tools/motion_sheet.py` contact-sheet command, Gate G7 multi-frame motion inspection rule (never animated WebP/GIF frame 0 alone), and `live` vs `simulated` provenance guidance in `skills/review-ui-quality/SKILL.md` and `skills/review-ui-quality/references/capture.md` (`a48d4abe`).

## 0.39.0 - 2026-12-25

[Visual gains report](docs/releases/v0.39.0.html) (Wave 40, MR !741; 45 issues closed).

### Added

- **Bounded post-exit pipe drain on Windows (`footnote run`):** Added a watcher thread that waits for the child process exit, gives stdout/stderr readers 150 ms to drain remaining bytes, and cancels stuck reads so background children no longer hang `footnote run` (#1002, !741).
- **Host-aware inline output cap (`footnote lean`):** Rewrote Antigravity shell commands with `--max-bytes 8800` so tool output stays inline without truncation, and allowed `--max-bytes <digits>` in `argv_is_read_only` (#1003, !741).

### Performance

- **Indexed `GlobalCache::facts_batch` lookup:** Replaced full table scans with `lang`-scoped `json_each` lookups in `crates/code/src/sync/store.rs` (#1006, !741).
- **Early `MAX_INDEX_BYTES` bail in `hot_index::build`:** Added incremental lower-bound resident byte accounting so oversized stores return `Ok(None)` before reading remaining tables (#1015, !741).
- **Borderline-scoped tag pruning in `recall::prune_neighbor_ids`:** Started tag filtering from borderline chunk IDs instead of scanning every matching tag row in Rust (#1016, !741).
- **Bounded & early-filtered `browse_folders_at`:** Filtered early and capped directory traversal in the Launcher folder picker (#1017, !741).
- **Deduplicated pending chunk signatures in `rebuild-embeddings`:** Coalesced matching `(kind, signature, text)` pending entries so each unique text encodes once per rebuild while preserving `cacheable=false` privacy and pause/resume journal ordering (#1050, !741).

### Security & Hardening

- **Symlink/reparse rejection and bounded reads across crates & CLI:** Hardened `prose-lint` repo pack reads (#1005), `usage::read_delta` (#1011), `crates/core` `open_regular_read` & `metrics.jsonl` rotation (#1031), `pack`/`code`/`session`/`find` `no_links` opens (#1056), `projects`/`clean`/status agent I/O (#1055), `docs`/`refresh.json` keys & sidecar caps (#1054), `stack` version validation & manifest caps (#1053), and `install` delete/TOML/YAML upsert races (#1030, !741).
- **Closed `.footnoteignore` and filter bypasses in MCP git search:** Fixed forged hunk headers, diff-blob handling, and brace-colon pathspecs in `src/mcp/code/git.rs` (#1026, !741).
- **Enforced caller-window IPC allowlists in Launcher:** Passed `WebviewWindow` into `footnote` IPC and enforced per-window allowlists for `main`, `mini`, and `palette` (#1020, !741).
- **Hardened crawlers, OOXML, GGUF reloads, skills & scripts:** Capped PPTX `notesSlide` zip-alias re-inflation (#1010), enforced `robots.txt` on redirects & decoded `.xml.gz` sitemaps (#1042), re-verified `model.gguf` SHA-256 on lazy reloads (#1043), tightened `sensitive.rs` token-name & Kelvin checks (#1037), hardened `choose-visual-direction`/`sqlite_health`/`office_check`/`robots-check` (#1021), bounded `extract.py` pixel visits & hardened `provision_embeddings.py` (#1038), and hardened `flow.py` worktrees & atomic `install_local.py` (#1039, !741).

### Fixed

- **Launcher QLoop-UI findings 1–15:** Resolved the Launcher UI review findings including row alignment, styling, and accessibility polish (#16, !741).
- **Thread, pipe & cache reliability:** Stopped `relay_io` thread leaks on early return (#1008), closed Windows `CancelIoEx` TOCTOU in Launcher daemon pipe (#1013), treated `embed_cache` recipe mismatches as cache misses (#1014), bypassed `ConnScopedCache` in write transactions & guarded non-finite scores (#1036), refreshed source status after recursive `undo_merges` (#1012), included hot-index triggers in `ensure_write_tables` (#1019), and guarded `FileStamp` caches against same-tick writes (#1027, !741).
- **Code, library, usage, bundle & GGUF correctness:** Fixed Python/TS path-alias refactor imports & blocked unsafe Go/Java moves (#1041), single-read lossy COBOL files with binary NUL probe (#1007), word-boundary `aria-label` chrome hints (#1035), `usage` `rate_limit_info`/tail boundary/`index.json` cap (#1022), scoped npm site names in `bundle` install (#1028), and absolute backend path & single-pass tokenize in `gguf-runtime` (#1023, !741).
- **Release DLL packaging, tests & docs:** Collected prebuilt `pdfium.dll`/`onnxruntime.dll` and hardened catalog/`check.sh` (#1029), declared `rusqlite/trace` in `footnote-code` dev-dependencies (#1018), shared the cache lock across `memory_crate_suite` (#1034), skipped live Windows `schtasks` in daemon install tests (#1040), stopped `OnceLock<TempDir>` leaks & fixed suite flakes (#1045), isolated daemon install & fixed `code_suite` temp leak (#1057), and corrected search, PDF, Rust 1.100, config & zstd docs drift (#1024, !741).

## 0.38.3 - 2026-12-25

[Visual gains report](docs/releases/v0.38.3.html) (Wave 39, MR !738; 2 issues closed).

### Fixed

- **Preserved prose sections and tabbed code blocks matching ambiguous chrome tokens:** Split `CHROME` in `crates/library/src/crawl/html/markdown.rs` into `STRONG_CHROME` and `AMBIGUOUS_CHROME` (`"navigation"`, `"menu"`, `"tabs"`). Ignored `id`-based chrome matching on `section`, `article`, `main`, and `h1`–`h6` so heading slugs like `<section id="navigation">` and `<section id="cookie">` are kept, and kept ambiguous `class`/`id` containers when a bounded iterative probe (`MAX_PROSE_PROBE_NODES = 512`) finds a heading, `<pre>`, or non-link text in `<p>`. Added 7 regression cases while keeping `<nav>`, `role="tablist"`, `<section class="cookie">`, strong tokens, and link-only nav blocks stripped (#1001, !738).
- **Closed Windows keystore full-gate flake after 10/10 soak:** Completed 10 consecutive clean `scripts/check.sh --full` runs across Waves 35–39 (`0` `windows_keystore` flakes; final runs on Rust `1.101.0`, `3,177/3,177` Rust and `404/404` encryption each) (#992, !738).

## 0.38.2 - 2026-12-25

[Visual gains report](docs/releases/v0.38.2.html) (Wave 38, MR !735; 1 issue closed).

### Performance & Dependencies

- **Replaced `html-to-markdown-rs` with direct DOM-to-Markdown output and converted `json!()` replies to typed structs:** `crates/library/src/crawl/html/markdown.rs` now writes Markdown directly from the first `html5ever` parse instead of re-serializing and re-parsing HTML, dropping `html-to-markdown-rs` (`18.64 s`) plus `astral-html`, `tracing-attributes`, `tracing-core`, `tracing`, `phf_macros`, `html-escape`, `tiny-keccak`, `const-random-macro`, and `const-random` from the build (`448 → 434` clean 4-job `release-check` units, `139.0 → 133.0 s` wall time, `451.4 → 425.5 s` unit sum, `61.6 → 59.8 MB` `release-check` binary, `THIRD-PARTY-NOTICES.md` `631 → 625` crates; `cargo tree -i tracing --locked` empty). Converted `113` production `json!()` calls across `src/mcp/mod.rs` (61), `crates/core/src/config/` (13), and `src/agent_skills/review.rs` (40) to typed `Serialize` structs (`114 → 1`; 35 CLI/MCP runs verified byte-identical). Verified on 39 real documentation pages with intended Markdown cleanups (multi-line code spans kept intact, line-numbered listings fenced, NBSP converted to space, wrapped list indent kept, blank line before blockquote, empty items/links dropped); filed follow-up `#1001` for prose `<section id="navigation">` chrome filtering (#968, !735).

## 0.38.1 - 2026-12-25

[Visual gains report](docs/releases/v0.38.1.html) (Wave 37, MRs !731 & !732; 2 issues closed).

### Fixed

- **Preserved multicall proxy symlink names in `resolve_on_path_with_shallow`:** `rustup 1.29.4` installs `rust-analyzer.exe` as a symlink to `rustup.exe`, so returning `canonicalize()` collapsed `argv[0]` to `rustup.exe` and broke all 5 `rust-analyzer scip` tests. `footnote_core::resolve_on_path_with_shallow` now keeps the symlink filename for multicall proxies while enforcing excluded-dir and executable checks on both link and target, and keeps canonical paths for regular files (!731).
- **Cleared Rust `1.101.0` Clippy warnings across all feature matrices:** Replaced `.then(|| mean_cost / p)` with `.then_some(...)` in `crates/fellowship/src/routing_estimator.rs`, rewrote `'1' | '2' | '3' | '4'` as `'1'..='4'` in `crates/memory/src/provenance/mod.rs`, and dropped redundant `.as_slice()` in `crates/memory/src/recovery_qr.rs` tests while preserving `rust-version = "1.100"` compatibility (!731).

### Performance & Dependencies

- **Dropped runtime `webpki-roots`, unused Win32 features, and redundant root `footnote-fellowship` edge:** Switched runtime `ureq` to `rustls-no-provider` with explicit `ring` + `RootCerts::PlatformVerifier` across `crates/library/src/http.rs`, `src/models.rs`, and `src/usage/pricing.rs` (3 new real-socket TLS handshake tests; `aws-lc-rs` absent; `webpki-roots` removed from normal runtime deps). Removed unused `Win32_System_Memory`, `Win32_Security`, and root `footnote-fellowship`, aligned unblocked duplicates (`root 8→7 names / 9→8 extra`, `launcher 5→3 names / 5→3 extra`), added `scripts/check_dep_duplicates.py` ratchet to `scripts/check.sh`, and regenerated `THIRD-PARTY-NOTICES.md` (`632 → 631` crates). `calamine` stays unvendored (`zopfli` already has `0` strings in shipped `footnote.exe`, dead-stripped by ThinLTO) (#967, !732).

### Refactored

- **Gated 5 unwired Epic `#67` prototype modules behind `experimental-memory` and compacted intent rules:** Guarded `abstention`, `adaptive_depth`, `intent`, `provenance`, `relations`, and `recall_ranked` behind `#[cfg(any(test, feature = "experimental-memory"))]`, compacted 205 verbose intent rules to one-line `rule(..)` calls (dropping redundant `is_phrase`), deduped `round4` and 33 shared English stopwords, removed 2 unreachable accented framing arms, and moved the relation half of `hot_index_983` to a unit test (`-1,061` net LOC; `375` memory tests and all 5 golden checks pass under both default and feature builds) (#940, !732).

## 0.38.0 - 2026-12-25

[Visual gains report](docs/releases/v0.38.0.html) (Wave 36, MR !728; 5 issues closed, 1 referenced).

### Added

- **UI prose-slop check and zero-reflow `CSS.highlights` overlay in `slop-scan`:** Added `prose`, `highlightProse`, and `clearProseHighlights` modes to `skills/review-ui-quality/scripts/slop-scan` running `footnote prose-lint check <tmpFile> --profile web --json --no-config` over visible UI copy (skipping `code`, `pre`, `kbd`, `script`, `style`, `noscript`, `template`, `svg`, and hidden/sr-only text) with a `PROSE-LINT NOT RUN` fallback when `footnote` is absent. Added `--annotate-prose <png>` to paint amber/red wavy `::highlight()` underlines without layout shift or font swap (`15/15` tests, visually inspected; uses a cleaned-up temp `.txt` file because `0.37.1` does not accept `-` for stdin) (#987, !728).

### Performance

- **`AhoCorasick` intent matching and single-fetch adaptive-depth recall:** Replaced repeated intent scans with static `OnceLock<AhoCorasick>` automatons over a shared padded buffer with whole-word checks on overlapping matches, switched `fold_accents` to `Cow` and abstention/adaptive-depth fallbacks to shared scratch buffers, and sliced initial and expanded depths (up to depth `20`) from one ranking pass (`94 → 49` SQLite statements, `-48%`; heap allocations `-79%` to `-97%` across 40,000 EN/FR/Unicode parity cases, `0` output diffs; no wall-clock latency claim due to parallel build load) (#973, !728).

### Fixed

- **Hardened core file opens, scratch ACLs, and `audit-prefix` probe checks:** Switched hash sidecars, job records, and bounded reads to `state::open_regular_read`, secured fallback scratch directories with `state::ensure_private_dir`, skipped PATH entries and programs below cwd during `audit-prefix --probe-mcp`, and reused `footnote_core::is_executable_file` for explicit program paths (#831, !728).
- **Synchronized `embed-queue.lock`, transient error retention, and bounded UTF-8 PDF extraction:** Aligned `read_queue` on `embed-queue.lock`, returned `"error"` and `"missing"` details from `embed_one` so transient failures stay queued without spinning, rejected non-finite/non-positive PDF page dimensions/areas in `tools/extract.py`, and switched `tools/extract.py` and `WARM_DRIVER` to bounded UTF-8 JSON (`ensure_ascii=False`) so astral-Unicode `MAX_CHARS` output stays within `MAX_OUTPUT_BYTES` (#853, !728).
- **Restored clean Linux compilation and workspace clippy:** Gated Windows-only imports in `src/install/mod.rs` and added Unix `add_to_path` imports, widened pure path-merge helpers in `src/install/quoting.rs` to `#[cfg(test)]`, updated `hook_decision_in` in `src/run/tests.rs`, gated Windows-only test helpers (`src/clean/anchors.rs`, `src/run/runner.rs`), and cleared 5 Linux-only clippy lints (`crates/core/src/path_map.rs`, `src/docs_auto.rs`, `src/gpu.rs`, `src/read_cap.rs`, `src/wsl.rs`). WSL Linux `cargo clippy --locked --workspace --all-targets -- -D warnings` now passes `0/0` (#999, !728).

### CI & Build

- **PGO scorecard and opt-in `mimalloc` feature (not promoted):** Added `scripts/pgo_build.py` (`FOOTNOTE_RELEASE_PGO=0` rollback) comparing ThinLTO, FatLTO, ThinLTO+PGO, and opt-in `--features mimalloc` (off by default, `THIRD-PARTY-NOTICES.md` updated) plus `footnote_search::semantic::register_heap_trim_hook` wiring `mi_collect(true)` into `trim_allocator_heap()` (`57/57` daemon tests). Windows `gpu-module` scorecard (3×5 runs vs ThinLTO): PGO `+1.2%` real-profile (fails `+8%` gate), FatLTO `-0.7%`, `mimalloc` `-5.9%` / idle RAM `3.6 → 14.3 MB`. ThinLTO remains default; CI and `release_local.py` are unchanged (Refs #964, !728).

## 0.37.1 - 2026-12-25

[Visual gains report](docs/releases/v0.37.1.html) (Wave 35, MR !725; 9 issues closed, 1 referenced).

### Performance

- **Skip `pack` `guesses` SQL, resolve models once on overfetch/recall, and fuse `Stop` transcript scan:** Added `lookup_in_without_guesses` so `pack` runs zero `guesses` queries, added and wired `search_resolved_with_cap`, `Filters::hybrid_recall_resolved`, and `recall_with_options_resolved` in `src/mcp/mod.rs` (`0` `IDENTITY_READS`), and fused `fix_capture` into `scan_stop_transcript_in` using borrowed `TaintLine` / `TailLine` structs (#997, !725).

### Fixed

- **Canonical `chunks.title` indexing across FTS5, Tantivy, and WAL tail:** Unified `(title, heading)` handling across SQL view/triggers (atomic in-place v6 upgrade keeping `SCHEMA = 6`), Tantivy builder, WAL `tail_hits`, and encrypted DBs; bumped Tantivy `SCHEMA_VERSION` from `3` to `4` so existing indexes rebuild automatically (#819, !725).
- **Tighter MCP, app, stdin, and activity-log validation:** Added `is_state_db()` so ad-hoc `--db` runs no longer touch `activity.jsonl` when `FOOTNOTE_STATE_DIR` is set, capped `skills revise` stdin at `16 MiB`, surfaced `docs embed --skip` errors, and refused invalid/dropped batch, recall, get, and route arguments (#870, !725).
- **Serialized Windows keystore access and exact Win32 diagnostics:** Added `Local\Footnote.WindowsKeystore.v1` named mutex, bounded retry (6 attempts / 310 ms max) for transient contention/sharing/RPC errors, and decimal + hex Win32/HRESULT failure messages (`20/20` runs + 8-process stress passed; issue kept open pending 10× full-gate soak) (Refs #992, !725).

### CI & Tests

- **Consolidated integration test binaries (`38 → 27` workspace binaries):** Merged `footnote-memory` (`6 → 1` `memory_crate_suite`), `footnote-search` (`6 → 1` `search_crate_suite`), and root lean (`2 → 1` `lean_suite`), added an unbuilt-test guard to `scripts/check_repo_hygiene.py`, and updated `--test` commands across 6 docs files (#938, !725).
- **Verified Windows smoke installer signature and paginated GitHub releases:** `install-smoke:windows` now downloads and verifies `.sha256` and Ed25519 `.sig` on the runner host before running the installer (`docs/gitlab-ci.hosted-backup.yml` kept in exact parity), and `github:release` paginates `${API}/releases` until found or exhausted (`10/10` `jq` tests) (#854, !725).

### Refactored

- **Gated 5 memory `eval.rs` harnesses behind `#[cfg(test)]`:** Moved `abstention`, `adaptive_depth`, `intent`, `provenance`, and `relations` eval harnesses plus `backfill_anchors`, `compare_experiments`, and `record_recurrence` behind `#[cfg(test)]`, extracted `eval_harness.rs`, and deleted 0-caller `consume_handoffs` (`-118` net LOC; all 5 golden JSONs intact) (#939, !725).
- **Split `pdf.rs` and deduped library extract/HTML/Office helpers:** Split `pdf.rs` (`3,478 → 764` lines) into `pdf/precheck.rs` (registered in `PARSER_MODULES`) and `pdf/tests.rs`, removed the dead HTML template stripper, and unified Office/crawl helpers (`-198` net LOC) (#946, !725).
- **Split `crates/core` monoliths and unified locks/retry/`BoundedCache`:** Split `config`, `state`, `audit`, and `routing` into focused submodules, exported `FileUnlockGuard`/`open_lock_file`/`BoundedCache`, added Windows error 33 retry in `atomic.rs`, and updated moved ADR 0012 links (`42` files, `-38` net LOC) (#944, !725).

### Docs

- **Re-exported architecture overview diagram:** Updated `docs/architecture/footnote-overview.png` via `likec4 1.62.0` (`5762×4904`) to display `10 tools, <4 KB` with all 15 boxes and 18 arrows verified intact (#991, !725).

## 0.37.0 - 2026-12-25

[Visual gains report](docs/releases/v0.37.0.html) (Wave 34, MR !722; 10 issues closed).

### Added

- **Opt-in ambient prose-lint hook for Markdown docs:** Added in-process `PostToolUse` hook backed by `footnote-prose-lint`, controlled by `memory.prose_lint` and `memory.prose_lint_against` (both default `false`). Triggers strictly on `README.md`, `CHANGELOG.md`, and `docs/**/*.md` (excluding source code, `skills/`, `SKILL.md`, hidden dirs, symlinks, out-of-root paths, and files over `512 KiB`), stays silent on clean docs and non-doc edits (`0` bytes / `0` tokens), caps `error`/`warn` output at 5 `line:col` spans with revision verbs (`advise` silent), and supports optional `--against` fact-drop checks via in-memory pre-edit snapshots or `git cat-file blob HEAD:<path>`. Measured debug latency: non-doc `9 µs` p50, clean doc `1.47 ms` p50, dirty doc `2.66 ms` p95. Documented in `docs/PROSE-LINT-HOOK.md` (#986, !722).

### Performance

- **Leaner dense search, row-by-row blend, and clean plaintext `Verified` reuse:** Replaced `1.2 MB` `f64` blend scratch with a row-by-row `200 KB` `f32` pass (`-83%` at 50k), switched direct scan to sorted cursors without `Box<str>`, moved hot row filters to `FxHashSet` with `u8` kinds and top-`2*POOL` selection, and cached clean plaintext `Verified` state across connections (bypassing encrypted, unknown, dirty, in-progress, or altered/missing-trigger DBs). Measured 50k×384d exact scan: all rows `1.02–1.14 → 0.68–0.81 ms` (`-31%`), 1% filtered `1.38–1.48 → 1.03–1.08 ms` (`-26%`), single-thread `1.11–1.34 → 0.58–0.62 ms` (`~2×`), with identical `fr_en_memory_eval_v1` quality (`any@1 0.8417`, `ndcg@10 0.8882`, `mrr@10 0.8880`, `0` leaks) (#949, !722).
- **`AhoCorasick` secret/exit scans and zero-alloc text extraction:** Merged `VENDOR_PREFIXES` into `secret_prefix_automaton()`, added lazy ASCII-CI `OnceLock<AhoCorasick>` prefilters and stack arrays in `sensitive.rs` (preserving Turkish `İ` and accented French markers), returned `Cow<'_, str>` from `strip_urls`, capped anchor extraction at `MAX_AUTO_ANCHORS` (16), skipped duplicate exit-code passes, and hoisted `has_handoff_context` out of `rescope` loops. Steady-state allocations on the 60 KB log fixture: `extract_text_anchors` `3,264 → 82` (`-97.5%`), `extract_error_signatures` `59 → 47`, `sensitive_content_reason` and `extract_exit_code_from_text` `0` allocs (#979, !722).
- **Batched merge, feedback, sweep, and recurrence queries:** Pre-loaded consolidation proposal data with `project_scope` indexes and `INSERT OR IGNORE`, cut `plan_merge` to 4 queries, drove `recurrences()` from `memory_recurrences` with packed guard counts, seeked scope indexes and deferred text/tag loads in `sweep.rs` (`94,731 → 2,947` symbol-rename allocations vs reference), and grouped `clean::merge` clusters by sorted stem IDs (#978, !722).
- **Indexed startup pack, lock-free empty health check, and batched MCP lookups:** Added read-only pre-check in `memory_health` (skipping `BEGIN IMMEDIATE` when nothing is expired while re-checking inside the transaction otherwise), added partial covering indexes `memory_sessions_by_obs` and `memory_scope_norm_kind_obs`, stopped compact binding buckets once the budget is spent, skipped oversized text reads, and batched `shown_hits` (`json_each`) and `recent_records` (`get_batch`) (#975, !722).
- **Fewer SQLCipher restore KDFs and leaner maintenance reads:** `restore_new_with` stages `copy_encrypted` in a private ACL'd sibling dir before `prepare_new_store` (`3 → 2` KDFs, keeping fail-before-abandon and zeroization), `fix_help` and `review` deserialize borrowed `activity.jsonl` structs while preserving bounded lossy reads, `clean::db` coalesces 3 `sqlite_master` checks into 1, and `clean::anchors` builds its path-miss map lazily once per sweep (#980, !722).
- **Release idle GGUF GPU bulk sessions:** Tracks `gpu_last_used` on `LlamaSlots` and resets idle `Slot::On` sessions back to `Slot::Untried` in `Encoder::drop_idle_bulk` while preserving `Slot::Off` (#817, !722).

### Fixed

- **Aligned recall guard across SQL and hot index plus exact provenance spans:** Updated `feature_members_sql` and `session_members_sql` to `recall_where_with_handoff` via cached `side_tables(c)?`, added `self.recall_ok(row, true)` in `MemoryHotIndex::members` to preserve parity and exclude hidden handoffs from `df`, and replaced substring checks in `provenance` with exact byte-span visibility and footer inclusion checks (#869, !722).

### Refactored

- **Centralized CLI dispatch and split `pack`/`stack`:** Replaced dual action matches in `src/app.rs` with `classify()` and family handlers (preserving `#955` clap bypass and `#971` `only_set: None`), split rendering into `src/pack/render.rs` and manifest parsing into `src/stack/manifest.rs`, and shared a borrowed metadata view in `src/usage/parsers.rs` (#943, !722).
- **Shared Python script helpers and split `backlog_rank.py`:** Added `scripts/_common.py` (reused across 14 scripts while preserving `footnote-prose-lint` release entries) and split `backlog_rank.py` (`2,113 → 375` lines facade across 6 focused modules) with identical CLI behavior (#948, !722).

## 0.36.2 - 2026-12-25

[Visual gains report](docs/releases/v0.36.2.html) (Wave 33, MR !718; 7 issues closed).

### Performance

- **Single `/robots.txt` fetch per crawl discovery:** `find_new` and `fetch_on_miss` pass their parsed rules to the fetch loop through `FetchPlan`, cutting `/robots.txt` requests from 2 to 1 per discovery call (#850, !718).
- **Faster store dedup, record filtering, WAL bound, and off-transaction chunking:** Switches dedup to `NOT EXISTS` seeking the new `chunk_source_line` index, emits only active record filter predicates backed by two new covering indexes (`records_status`, `records_tech_proj`), caps writable unencrypted WAL files at `64 MiB`, counts each chunk line once, and runs `plan_chunks` on library workers before the write transaction (#952, !718).
- **Coalesced recall SQL, schema probes, and allocations:** Reads side tables and candidate-generation triggers in one cached `sqlite_master` probe (bypassing encrypted, in-memory, and transactional connections), fuses metadata and tag loading into one query, encodes JSON keys once with zero-clone `Hydrated`, scans `memory_tags` once per candidate, checks agent read access in one cached statement (now comparing normalized scope so session notes scoped `"user"` stay unreadable too), and normalizes non-ASCII text in one allocation except text containing a capital sigma (#972, !718).

### Fixed

- **Encrypted `hot_index::build()` bypass and regression coverage:** `hot_index::build()` now returns nothing on SQLCipher connections so callers cannot snapshot encrypted rows, with regression tests covering anchors, tags, and metadata (#995, !718).
- **Isolated `hot_index` test registry:** Gives each test thread its own `#[cfg(test)]` registry so parallel tests cannot clear another test's snapshot mid-check; production keeps the single registry (#994, !718).
- **Bounded lossy activity log reads and feature-build warning:** `trim_activity` (reading the newest `16 MiB` tail) and `status.rs` read `activity.jsonl` via `no_links` with a `16 MiB` bound and lossy UTF-8 so one invalid byte no longer blocks trimming or weekly recall counts; fixes the unused `state` warning when built without `library` (#996, !718).
- **Bounded post-EOF proxy reconnect:** A daemon write failure after stdin EOF no longer reconnects into a relay waiting for a second EOF; it drains pending replies within `DRAIN_LIMIT` and reports any remainder as dropped (#998, !718).

## 0.36.1 - 2026-12-25

[Visual gains report](docs/releases/v0.36.1.html) (Wave 32, MR !715; 5 issues closed).

### Performance

- **Bounded `CANDIDATE_CACHE` ID budget:** Tracks total retained IDs across `CANDIDATE_CACHE` and evicts LRU entries past `2,000,000` IDs alongside the 64-pool cap (a single oversized pool stays alone until the next insert), preserving `#971` `Arc<IdSet>` and encrypted database bypass (#868, !715).
- **Capped Tantivy widening on dead-heavy indexes:** Stops geometric widening at `MAX_WINDOW = 6,400` in shared `ranked_hits` (covering both `search` and `lexical_recall`) and fills remaining slots from live public FTS5 rows without duplicates (#818, !715).
- **Faster code search, refactor graphs, diff batching, and ignore caching:** Cuts `code_search` link/type/size checks to 1 validated check per read file with thread-local buffer reuse; targets `load_graph` definitions/refs by `RefactorKind`; shares `PlanFileCache` across rename/transfer and skips redundant unindexed parses; batches `impact_from_diff` SQLite lookups in chunks of 500; collapses duplicate `unresolved` `UNION` queries; replaces `io_map` `LIKE` scans with indexed range queries; adds partial covering index `symbols_module_file`; pre-checks markers before comment stripping/SQL tokenizing; and caches ancestor `.footnoteignore` rule chains per directory (#958, !715).
- **Leaner hook, `Stop`, MCP, and `pack` hot paths:** Shares 1 read-only `memory.db` open across `SessionStart` (`push_startup_pack` and `embed_in_background`), skips starting the embed worker when no model is loadable, skips discarded `load_process_delivery` on reset, caches the canonical `db` key with 1-call parent/grandparent process lookup on Windows and Linux, rate-limits stale process pruning to `SessionStart`/daily, defers `SharedDeliverySync` on pure same-turn/micro-prompts, fuses 3 of 4 `Stop` transcript passes (taint, skills, `readable`), pushes SQL eligibility filtering into `pack`, and pools `pack` `code.db` via `global_pool()` (#981, !715).

### Fixed

- **Piped MCP proxy preserves slow replies after EOF:** Replaces the silent 3 s post-EOF drain in `relay_io` with a 60 s per-reply `DRAIN_LIMIT` starting at EOF (including when a daemon stops reading), returning an error with the dropped reply count and exiting non-zero on timeout or daemon close (#993, !715).
- **Release scripts track `footnote-prose-lint`:** Registered `footnote-prose-lint` in `scripts/next-version.py` and `scripts/gate_scope.py` so version bumps update `Cargo.lock` automatically and trigger fast `release-prep` (Refs #996, !715).

## 0.36.0 - 2026-12-25

[Visual gains report](docs/releases/v0.36.0.html) (Wave 31, MR !712; 5 issues closed).

### Added

- **Native zero-dependency `footnote prose-lint` command:** Added layer-0 crate `footnote-prose-lint` (`0` external dependencies, `+242.5 KiB` stripped release binary) wired as `footnote prose-lint check | brief | explain | pack test`. Features a Markdown-aware scanner (skips front matter, code, URLs, comments, quotes, tables, and quoted mentions), build-time static rule tables (`P1`–`P16`), 8 profiles (`general`, `agent`, `readme`, `changelog`, `blog`, `email`, `social`, `web`), `--against <old>` revision fact-preservation diffs (dropped numbers, code spans, URLs, flags/identifiers, flipped negations), rule-scoped `<!-- stet <id>: reason -->` suppressions, JSON/SARIF output, native config resolution, and hardened TOML rulepacks. Measured `README.md` (`readme` profile) `15 → 4` findings (`0 FAIL`), `CHANGELOG.md` (`changelog` profile) `216 → 2` findings (`0 FAIL`), and `8.59 ms` p50 on a 10 KB fixture (`3.8×` faster than `32.2–33.7 ms` Node.js; `footnote --version` alone is `7.47 ms`). `skills/write-plainly/SKILL.md` now runs `footnote prose-lint` first and keeps `prose-lint.mjs` as fallback (#985, !712).

### Performance

- **SQLite statement caches, covering indexes, and zero-copy blob reads:** Raised `rusqlite` prepared-statement cache capacity from `16` to `128` on main/memory stores and `64` on `embed_cache` and `code` readers, aligned `code` sync/reader pragmas (leaving `PRAGMA analysis_limit` and `PRAGMA optimize` untouched), made `embeddings_model_sig` cover `id`, pinned `CROSS JOIN` in `scan_chunks` to drop temp sorts, migrated `embed_cache` to `WITHOUT ROWID` with a covering LRU index (switching between pre-`v0.36.0` and `v0.36.0` empties v2 `embed_cache`), switched hot blob reads to `get_ref()?.as_blob()?` with a flat `shadow.rs` buffer, and dropped 3 verified redundant indexes (`memory_scope`, `async_embed_queue_chunk`, `memory_recurrences_by_source`; `memory_scope_norm` stays intact) (#965, !712).
- **Shared `Arc<IdSet>` and encrypted candidate-cache bypass:** Added immutable `footnote_search::IdSet`, returned `Arc<CandidatePool>` + `Arc<IdSet>` on warm recalls without cloning the pool or rebuilding Tantivy bitsets, short-circuited `public_chunk_filter` with zero allocation when disjoint, added a typed recall candidate path avoiding 12-field JSON maps, and skipped `CANDIDATE_CACHE` and its hot-index lookup on encrypted SQLCipher databases (#971, !712).
- **Fail-closed stamped caches and leaner audit/docs/refresh I/O:** Added `footnote_core::stamped` (cleared on daemon idle unload) while keeping ancestor `no_links` checks on every call for served skills, mutes, model identities, and base hashes; dropped redundant audit path checks, sorts, and JSON encodes; exposed `no_links_leaf_meta`; added single-pass skill discovery; avoided settings clones/reopens in `embed_queue` and double DB opens in `docs::list`; capped `project_libs` threads; fast-pathed `TokenDiff::is_material`; and parallelized `refresh::run` across distinct hosts (#960, !712).

### Refactored

- **Split MCP monoliths into focused modules:** Split `src/mcp/code.rs` and `src/mcp/mod.rs` into `args.rs`, `route.rs`, `joined.rs`, and `code/{mod,git,batch,search,tests}.rs` (largest prod file in `mcp/code`: `4,283 → 826` lines), consolidated `TOOL_REGISTRY` and `Shared::from_slot`, unified `footnote_code::unquote_git_path`, collapsed duplicate `wait_timeout` branches, and preserved all Wave 30 `#954` optimizations (#941, !712).

## 0.35.6 - 2026-12-25

[Visual gains report](docs/releases/v0.35.6.html) (Wave 30, MR !709; 5 issues closed).

### Performance

- **Warm PDF worker and faster Office, crawl, and HTML indexing:** A PDF batch now reuses one isolated `pdf-extract --serve` child for up to 32 files (retrying crashes or stale replies in a fresh child; timeouts stay final), cutting a 50-file small-PDF debug run from `18.5 ms` to `1.3 ms` per file (`14.2×`). `.docx` and `.pptx` parts are inflated once instead of twice (`.ods` twice instead of three times), spreadsheet cells format directly without allocating a `String` per numeric cell, paragraphs count only trimmed ends, crawls fetch up to 4 pages per host when no `Crawl-delay` is set (dropping back to 1 on `Crawl-delay` or 429/503), changed files over `1 MiB` are read and hashed once with a reusable buffer, and HTML hidden-link stripping runs in a single DOM walk (#959, !709).
- **Lower daemon, MCP, and code-pool contention:** Audit payloads are hashed before taking the global audit mutex (and skipped entirely when audit is off), keeping chain links atomic under the file lock. Symbol batches (`20 → 1`), joined code (`2 → 1`), and orientation (`3 → 1`) reuse one pooled reader, `CodeGraphPool` holds up to 4 readers per graph (cap 8), trim loops update JSON size incrementally, `has_rpc_id` streams without building a `Value` DOM, repeat DB opens in `open_memory_ro`, `forget`, and model lists are removed, and the freshness check cache is capped at 64 entries and cleared on idle unload (#954, !709).
- **Bounded usage cache and resilient JSONL log reads:** `usage/missed.json` caps pending calls at 256 per transcript and drops least-recently-modified transcripts when the cache would exceed `64 MiB`. `lean_ledger`, `fix_help`, and `memory-review` read activity logs with symlink checks, the `16 MiB` bound, and lossy UTF-8 so a single bad byte no longer truncates later rows (#851, !709).

### Fixed

- **Parallel config cache tests and agent-session hook tests:** Isolated the 3 Arc-sharing config cache tests with per-test temp policy files so they no longer race on the default policy path (`171/200` failures → `50/50` clean parallel runs; #989, !709). Isolated the hook unit test `handle` helper and hand-built test context from host `T3_*` and `CLAUDE*` session variables while keeping production unchanged (`12 → 0` failures, `1,065/1,065` passed with session variables set; #990, !709).

## 0.35.5 - 2026-12-25

[Visual gains report](docs/releases/v0.35.5.html) (Wave 29, MR !705, and memory review, MR !707; 6 issues closed).

### Security

- **Review for memories saved after external reads:** when an agent saves memories in a session that read external content, or whose trust cannot be verified, a preference, a `binding` memory or a memory that supersedes another now waits in `footnote memory-review`, and the tool reply says why. A session note that replaces an untagged session note goes live, so handoffs keep working. Other memories are saved as before and carry a short label (`mcp, after <source>` or `mcp, unverified`) wherever they are recalled or injected into a session. Sessions without external reads, and anything you write at the command line, are unchanged.
- **The memory server knows which session is asking:** the hooks record the session of each agent process, so a session that read nothing external saves as before, including after `/clear` in Claude Code. Skill edits use the same identity.
- **External reads are recorded as they happen:** the memory hook now runs after web tools, external MCP tools and PowerShell or DeepSeek shell commands, so a read counts in the same turn. Run `footnote install --memory` after updating; `footnote status` shows `hooks_outdated` where the earlier hooks are still installed (#988, !707).

### Fixed

- **Installer leaves other copies and your `PATH` alone:** An upgrade or uninstall now closes only the Launcher that runs from the install folder. Uninstall removes the `PATH` entry only if the installer added it. When upgrading from an older version, the entry counts as the installer's if "Add footnote to PATH" was ticked (#903, !705).
- **Shorter waits and safer clean-up in storage:** A read-only open of a locked database gives up after 5 s, not 30 s. `footnote docs prune` no longer risks a live database when site folder names are not valid Unicode. A corpus with a schema this version cannot read is refused when you add it, with the command that fixes it (#910, !705).
- **Embedding cache and Markdown code blocks:** A cache entry repaired by another process is no longer deleted, and damaged entries are cleaned up. Markdown cleaning follows the CommonMark rules for fenced code and keeps code inside lists and tabs. Files indexed earlier keep their old text until they change (#890, !705).
- **Docs match the product:** The README, site, how-to and command help give the current tool count (10 tools, 3,881 B), byte cap, memory use, schema version and platforms (#911, !705).

### Performance

- **Lighter Launcher:** The app no longer ships 46 KB of sample data. The review inbox and the update check read from the running daemon when it is free. Typing in the memory filter no longer redraws the rows that stay, and moving to the next hour in the activity chart redraws 14 dots instead of 168 (#956, !705).

## 0.35.4 - 2026-12-24

[Visual gains report](docs/releases/v0.35.4.html) (Wave 28, MR !702, 4 issues closed).

### Security, Reliability & Hygiene

- **Atomic typed relation writes and bounded hub expansion:** Wrapped `add_relation`, `retire_relation`, and `restore_relation` in savepoint-safe `BEGIN IMMEDIATE` transactions to prevent `UNIQUE` races; kept `#974` indexed `AND lifecycle = 'active'` filtering and bounded `load_endpoint` batches lazily to `max_expansions_per_seed` / `max_total_expansions` while leaving default recall untouched (#867, !702).
- **`.facts` symlink rejection and 256 MiB code-sync preload budget:** Added `footnote_core::no_links` checks before opening `.facts` sidecars in both `Store::open_with` and `Store::open_once`, and enforced a `256 MiB` `PRELOAD_BYTE_BUDGET` in `Store::ensure_preloaded` with keyed SQLite point-lookup fallback on overflow (#931, !702).
- **Key-buffer zeroization and hardened bundle signing:** Dropped the unzeroed cached `ring::hmac::Key` from `ProviderCache` (documenting `ring`'s `BlockContext` limit), wired already-locked `zeroize` into `footnote-core`, wrapped raw key buffers in `Zeroizing` across `audit::load_key`, `state::load_or_create_key_at`, and `bundle.rs`, and enforced `no_links` + bounded `open_regular_read` (`1,024 B`) on bundle signing keys (#832, !702).
- **Complete TOML MCP parser for `audit-prefix`:** Replaced the line-by-line parser with a pure-Rust quote-aware scanner supporting multiline `args = [...]` with comments, double- and single-quoted/dotted server names, out-of-order `[mcp_servers.<name>.env]` subtables, inline `env = { ... }`, `enabled = false` skipping, and triple-quoted multiline strings (#885, !702).

## 0.35.3 - 2026-12-22

[Visual gains report](docs/releases/v0.35.3.html) (Wave 27, MR !699, 4 issues closed).

### Security, Reliability & Windows

- **Consistent Windows path hashing across daemon, hooks, and code graphs:** Added `footnote_core::path_hash_key` (no-op on Unix; normalizes `/`, `\\?\`, trailing separators, and casing on Windows) and applied it across daemon `endpoint_name`, hook stall-backoff keys, `code_db_in` (falling back to pre-`#898` exact-case files on read so existing graphs stay live), and `clean::anchors::find_code_db` (#898, !699).
- **Complete `memory_handoff_context` isolation:** Wired `has_handoff_context` into all remaining `recall_where`/`recall_guard` callers (`write`, `supersedes`, `anchored`, `agent_memory_source`, `pack`) and `MemoryHotIndex::anchored_in_scope`, and made `agent_can_read_in_context` and `rescope` consult `memory_handoff_context` regardless of `kind`, keeping keyed handoffs isolated even if tags or kinds are altered while preserving legacy pre-#666 DB compatibility (#932, !699).
- **Fail-closed `.xlsx` preflight and Pass 2 ZIP bounds:** Validated all `.xlsx` entries during Pass 2 decompression bounds checks (closing the `xl/media/*.bin` bypass) and added `ensure_xlsx_bounds` before `Xlsx::new()` to cap worksheet count (`MAX_PAGES`), `definedName` count (`4,096`), duplicate worksheet relationships/targets, and non-media `.rels` targets pointing into unread media (#887, !699).

### Memory Hygiene

- **Deduplicated `conn_checks` and bounded `async_embed_queue` retention:** Deduplicated `candidate_cache` `conn_checks` per connection before applying `MAX_CONN_CHECKS` so untracked writes on one connection never evict sibling fast paths, added bounded 7-day / 512-row TTL pruning for terminal `async_embed_queue` rows (`completed`, `failed`, `cancelled`, `dropped`) while preserving active jobs and recent `persisted_async_hints`, and added a daemon idle-eviction regression test (#909, !699).

## 0.35.2 - 2026-12-22

[Visual gains report](docs/releases/v0.35.2.html) (Wave 26, MR !696, 5 issues closed).

### Performance & Architecture

- **Immutable hot columnar index for warm memory recall:** Added a process-local, structure-of-arrays + CSR `Arc<MemoryHotIndex>` for plaintext memory databases (zero raw memory text held in RAM, bounded by a 32 MiB LRU, strictly bypassed for SQLCipher encrypted databases, and cleared on daemon idle). Extended `CANDIDATE_GEN_*` triggers to `memory_anchors`, `memory_handoff_context`, and `memory_origin` so generation stamps stay exact across every recall input. At 10,000 memories, warm recall improves from `5.386 ms` to `1.113 ms` p50 (`4.84×` faster; p95 `5.893 -> 1.371 ms`, `4.30×`) with `~1.12 MiB` resident overhead (#983, !696).
- **Faster CLI reads, parallel discovery, and cheaper usage scans:** Bypassed `clap` parsing for 10 allowlisted hot window reads, hot `footnote run`, and `footnote [--db P] mcp`; parallelized folder-corpus probes (8 threads), readiness checks, and pooled code-graph searches (`lookup_summary_in`); reused buffers and generation-memoized LiteLLM pricing lookups; skipped re-hashing unchanged warm usage shards by exact `(len, mtime)` while keeping low-RAM hashing; and avoided redundant `lean_ledger` reads in `gain --attrib` (#955, !696).

### Security, Reliability & Cleanup

- **Fail-closed shadow activation and indexed-only verification:** Shadow embedding activation now recomputes `compute_corpus_generation` inside the write transaction and aborts on concurrent corpus drift before mutating `embeddings`, while `verify_shadow_space` restricts baseline vectors to `status = 'indexed'` chunks (#816, !696).
- **Bounded `robots.txt` fetches and linear wildcard matching:** Capped `robots.txt` fetches and parses at 512 KiB, enforced 10,000-rule and 4,096-byte pattern caps (truncating over-long `Disallow` and dropping over-long `Allow`), and replaced exponential wildcard matching with an `O(|pattern| + |path|)` matcher (#886, !696).
- **Hook, runner, and path extractor consolidation:** Unified hook transcript extractors, cross-platform verbatim-prefix path normalization, CLI secret rules, test-runner output capping, TTL/count directory pruning, and rewrite tables across `src/hook/` and `src/run/` (`-121` net LOC) (#942, !696).

## 0.35.1 - 2026-12-22

[Visual gains report](docs/releases/v0.35.1.html) (Waves 17–25, 9 MRs, 47 issues closed).

### Performance & Architecture

- **Coalesced plaintext lexical writes behind a WAL tail overlay:** Plaintext `remember()` calls now skip per-write `DirLock` acquisition and 15 MB Tantivy segment commits when fewer than `FOOTNOTE_LEXICAL_TAIL_MAX` (default `64`; `0` for legacy always-sync) chunks trail the index, serving immediate multi-connection visibility from a SQLite tail overlay tokenized with the exact analyzer and flushed on threshold or daemon idle. Encrypted SQLCipher databases stay untouched on their in-memory index (#982, !693).
- **Flat `f32` embedding pipeline and GGUF runtime ABI v2:** Embeddings now flow end to end as flat `f32` vectors (50% less vector RAM and FFI bandwidth, zero per-row `Vec<f64>` round-trip copies) while keeping `f64` mean pooling and L2 normalization, preserving `RECIPE` compatibility with `36/36` exact `i8` parity and `0.999999999999999` minimum cosine vs. `0.35.0` (#963, !692).
- **`opt-level = 3` and SIMD vector search:** Promoted 10 hot compute crates to `opt-level = 3` within a `+1.93 MiB` stripped binary budget (`<= +2.0 MiB` cap) and added runtime-dispatched AVX2/AVX-VNNI/AVX-512 VNNI/POPCNT kernels and batch row scorers—reaching `12.8×` faster 384d and `7.1×` faster 768d dot-product micro-benchmarks (`50k` vectors), `1.52×` faster `100k` 768d RaBitQ scans, and up to `-25.8%` `find` p95 (#961, !688; #962, !689).
- **Cached GGUF verification and buffer reuse:** `llama::verify_runtime_for` now caches verified runtime stamps (keeping live policy and symlink checks on every call), ONNX/GGUF/rebuild paths reuse scratch buffers and model identity, `embed_cache::put_batch` batches old-size lookups, and shadow staging uses insert-first writes and partial top-`k` ranking (#950, !693).
- **Indexed memory recall, writes, and Tantivy reuse:** Switched prompt tags, session spread, anchored lookups, relations (`301 -> <=3` queries), provenance (`2× -> 1×` SHA-256), and memory writes to indexed seeks and batched queries; reused cached Tantivy readers with in-place reloads and halved small-append writer threads (`6 -> 3`) while pinning encrypted RAM indexes out of the disk LRU (#951, #969, #970, #974, !688; #976, #977, !689).
- **Faster hooks, warm daemon, code sync, and Launcher:** Hooks persist 15 s daemon stall backoff across processes, scan tool output for secrets `1×` instead of `4×`, and read cached `code.db` stats on `SessionStart`; the daemon caches tokens, reuses a persistent Launcher pipe, pools read-only plaintext SQLite handles, parks its reaper on a condvar, and backs off Windows pipes `2–32 ms`; incremental code sync skips reading/hashing unchanged files and fuses AST walks; `crates/code` split monolithic refactor modules (`-160` net LOC) (#953, #957, !689; #945, !690; #966, !691; #906, #924, !692).
- **Cold-cache RaBitQ warming:** Adaptive search over `scan_limit` now warms RaBitQ on cold caches so zero-keyword-overlap semantic matches are recalled consistently (#814, !690).

### Security, Reliability & Windows

- **Explicit approval for newly resolved doc hosts:** `footnote docs auto --yes` now approves only hosts previously presented to the user and holds newly resolved third-party hosts in `pending_hosts` until reviewed (#929, !693).
- **Fail-closed audit log and hardened parsers:** `Audit::open` verifies chain integrity and MAC key presence before touching torn tails and refuses symlinks; bounded HTML sink, PDF precheck/FFI scans, C includes, COBOL BFS, diff hunks, `super::super` Rust moves, `robots.txt` on `llms.txt`, nested sitemaps, and FIFO guards harden ingestion and refactoring (#830, #877, #927, !686; #849, #879, #880, #928, #930, !687).
- **Async embedding, clean, undo, docs, and plugin safety:** Per-chunk `SAVEPOINT` retries preserve hints and ignore unconfigured models; `memory clean` persists remaining caps and locks state cleanly; recursive merge undo reindexes reused merges; scoped npm doc cache keys no longer collide; plugin swaps recheck idle workers before commit; CPU-only local releases enable `--features llama` and isolate stale DLLs; and release/land flows pin exact SHAs (#826, !686; #822, #823, #845, !690; #841, #842, #847, #866, #875, #876, !691).
- **Windows retries, atomic code cache, and hook safety:** Added bounded Windows sharing-violation retries on renames with synced atomic `corpora.json`, atomic code cache init with `busy_timeout`, delivery reset error propagation, and corrupt session preservation (#895, #896, #900, #925, !692).

### Desktop Launcher, Testing & Guardrails

- **Cross-platform Launcher fix and cleanup:** Removed the stray Windows-only `#[cfg]` gate on `cancel_install`, deleted dead blueprint CSS, and shared `useArmedConfirm`, `shortDate`, `lock_unpoison`, and `CREATE_NO_WINDOW` (`-52` net LOC) (#947, !693).
- **Faster tests and permanent regression gates:** Cut suite and full-gate wall time (`nextest` `125.5 -> 73.3 s` pre-push / `94.3 s` full), eliminated flaky sleeps with deterministic sync/drop guards and `GIT_*`/policy isolation, and added thread-local memory allocation ceilings and benchmark diff gates (#936, #937, #984, !685; #905, !693).

## 0.35.0 - 2026-12-22

### Plugin Auto-Refresh & Vector Backfill

- **Automatic plugin refresh and vector backfill on upgrades:** Upgrading via the Windows installer, the desktop Launcher, or `footnote update --from` now refreshes plugins you already installed (respecting policy, Ed25519 signatures, and SHA-256 checks; opt out with `--no-refresh-plugins`). Updating an embedding runtime or starting the daemon also automatically requeues failed embedding jobs and backfills missing memory vectors so you no longer need to run `rebuild-embeddings` by hand (#934, !681).

### Concurrency, Reliability & Hardware

- **Thread-safe late Vulkan backend registration:** Registering the Vulkan backend after CPU-only startup is now serialized against ggml backend and device registry reads, preventing crashes or data races under concurrent model loads and inspections (#815, !682).
- **Timed async embedding wakeups and large-backlog draining:** The background memory embed drainer now wakes automatically for scheduled retries and stale in-flight leases, refreshes timestamps on each batch, and keeps draining cleanly past 1,024 queued jobs while still shutting down immediately (#821, !682).
- **Curated skills stay live on held or rejected edits:** When a first agent edit to a curated skill is held for review or rejected, Footnote now keeps serving the curated skill instead of leaving an unindexed copy on disk, while preserving diffs, trials, and promotion on approval (#882, !682).
- **More reliable Windows file and lock retries:** Transient Windows sharing and lock violations (errors 32 and 33) are now retried consistently across updates, skill folder renames, and lexical index locks (#899, !680).
- **Accurate integrated APU detection:** Modern AMD (`6xxM`/`7xxM`/`8xxM`) and Intel UHD/HD/Iris integrated GPUs with 1 GiB or more of shared memory are no longer misclassified as discrete GPUs on Windows or Linux, avoiding unnecessary GPU plugin prompts (#828, !680).

### Privacy, Performance & Desktop Launcher

- **`.footnoteignore` enforced in MCP Git searches:** MCP Git code searches now enforce `.footnoteignore` on pathspecs (including `<rev>:<path>`) and filter ignored files and hunks from `status`, `ls-files`, `diff`, `show`, and `log` outputs (#863, !680).
- **Lighter desktop Launcher polling and cache bounds:** The Launcher now gates `Mini` polling, pauses background polling while the window is hidden, and caps SWR cache growth (#907, !680).
- **Lower memory use in usage reporting:** `gain --missed` now parses timestamps from non-tool transcript lines without building a full JSON DOM, and `usage` streams shard aggregation in deterministic order using a hash comparison instead of retaining raw shard bytes and every active transcript state in memory (#908, !682).

## 0.34.7 - 2026-12-22

### Memory, Plugins & Skills Durability

- **Atomic async-embed queueing and enrichment retry:** Opt-in async memory saves now enqueue `async_embed_queue` rows inside the save transaction via a SQLite savepoint (preserving committed memories if queueing fails), reconcile missing live chunks automatically on drain, and complete supersession and recurrence enrichment before marking queue jobs completed (#820, !678).
- **Transactional plugin swaps and atomic sidecar writes:** Plugin installs and upgrades now retain `.bak` backups and sidecar snapshots until `record_install` commits (deleting strays only after success and surfacing any rollback error), and both hash sidecars and receipts write through unique private temp files with sync and Windows lock retry (#825, !678).
- **Collision-free skill index keys and safe map preservation:** Agent skill index keys now length-prefix the scope directory so hyphenated scopes and skill names never collide, and incremental theme updates/removals refuse to overwrite or wipe live indexes when `<theme>.json` is unreadable, oversized, or malformed (#839, !678).

### Core Security, Windows & Code Graph

- **Closed state and config TOCTOU hardening gaps:** Unix private directory setup now tightens loose existing directories via `O_NOFOLLOW | O_DIRECTORY`, Unix `make_file_private` opens with `O_NOFOLLOW | O_NONBLOCK`, Windows ACL checks reuse the opened handle's directory bit instead of re-statting by path, and policy/user settings loading runs `no_links` before accepting missing files (#888, !678).
- **Verified single-file doc checkpoints and transactional bundle deletes:** `checkpoint_to_single_file` now checks both `PRAGMA wal_checkpoint(TRUNCATE)` completion and `PRAGMA journal_mode = DELETE`, and bundle export wraps embedding/model cleanup in a single `BEGIN IMMEDIATE` transaction (#894, !677).
- **Windows UNC path handling and windowless background spawns:** Hook and `read_cap` path normalization now strips verbatim `\\?\UNC\` and `//?/UNC/` prefixes case-insensitively before `\\?\`, and Windows subprocess spawns in `clean`, `embed_queue`, and `projects` set `CREATE_NO_WINDOW` (#901, !677).
- **Drop stale code graph docs past the 1 MiB parser limit:** Incremental code sync now removes previously parsed documents (and edited compiler documents) that drop out of `parsed.seen` after growing past the 1 MiB parser cap instead of restamping obsolete symbols and edges (#836, !677).

### Desktop Launcher

- **Isolated screen errors, safe cancelled downloads, and `agent-ask` failure reporting:** The launcher now shows `<Problem />` globally only for `ENGINE_MISSING` or when the active screen's required scopes fail, ignores late resolve/reject/poll callbacks from cancelled model downloads while another model installs, and surfaces fallback `agent-ask` errors as a sticky warning toast instead of a success toast (#860, !677).

## 0.34.6 - 2026-12-22

### Security & Update Hardening

- **Fail closed on update downgrades, size caps, local link errors, and manifest stripping:** Update and plugin mirror fallbacks now stop immediately instead of falling back on HTTPS policy or redirect downgrades, oversized downloads, invalid UTF-8 responses, local filesystem or symlink/reparse-point errors, or non-transport `LATEST` failures, and refuse any fallback source that omits `plugins-manifest.json` and its signature after an earlier source advertised a manifest (#824, !675).
- **Aggregate rewrite budget across multi-file agent skill edits:** `footnote_skill_edit` now sums changed lines across all Markdown files in an edit against the live skill's total Markdown line count, holding batches of multiple small `references/*.md` additions for user review instead of letting them bypass the per-file rewrite limit (#883, !675).

### Hooks, Daemon & Launcher Reliability

- **Persist hook session state before consuming handoffs and queued asks:** `SessionStart` now defers retiring consumed handoff memories and `SessionStart`/`Stop` defer removing queued `agent-ask` files until after session state saves cleanly, while peeking pending `Stop` requests non-destructively so session delivery tracking is preserved without losing items on save failures (#923, !675).
- **Close the daemon relay when oversized stdin hits the discard limit:** When an oversized input frame exceeds the 64 MiB discard cap without reaching a newline, the daemon relay now terminates the session immediately instead of continuing mid-frame and potentially forwarding trailing bytes as a new request (#862, !674).
- **Cancel both Windows named-pipe handles on launcher timeout:** Launcher daemon IPC now tracks both reader and writer handles under its cancellation mutex, invokes `CancelIoEx` on both on timeout, and clears both before drop so stalled writes release worker slots cleanly (#861, !674).

### Code Graph, Library & Usage Pricing

- **Fail closed on unresolved file-qualified `io_map` targets:** Querying `io_map` with `path/to/file.rs::missing_symbol` now returns an empty scoped symbol result instead of scanning the entire file and attributing unrelated functions' I/O to the requested symbol (#865, !674).
- **Clamp `robots.txt` `Crawl-delay` values:** The documentation crawler now clamps `Crawl-delay` to `0.0..=60.0` at parse time and defensively rejects non-finite or negative values and clamps finite delays before `Duration::from_secs_f32` so hostile headers cannot panic or stall crawls (#878, !674).
- **Validate scaled usage pricing values:** LiteLLM pricing sync now checks that all five per-token price fields remain finite and non-negative after multiplying by `1e6` before caching, and cache loading drops entries with negative or non-finite values so overflowing entries cannot poison the catalog (#844, !675).

## 0.34.5 - 2026-12-22

### Reliability, Routing & Code Search

- **Bounded MCP code searches with truncation signaling:** `footnote_code` searches now stop cleanly at a 50,000-file cap or 10-second wall-clock deadline while preserving deterministic result order, returning `"truncated": true` instead of stalling agent sessions on huge repositories (#864, !672).
- **Routing pins, fail-closed advisory mode, and case-insensitive provider names:** The routing estimator now leaves pinned models untouched, `advisory_only` and `estimator_shadow_enabled` fail closed on policy or settings read errors (with policy locks checked before environment overrides), `ladder` and `detect_with` preserve policy locks when user routing settings fail to load, and explicit provider names normalize case-insensitively (#881, !671).
- **Non-blocking, link-safe transcript reads:** `read_cap` transcript inspection now refuses symlinks and junctions, opens files non-blocking with regular-file validation, and checks the size limit on the opened handle so special files cannot block or bypass limits (#884, !671).

### Desktop Launcher & Docs Library

- **Crash-free Usage charts and clean CodeMap `Escape` navigation:** `DailyChart` now executes all React hooks before its empty-state return so toggling between empty and populated periods no longer crashes the window, and `CodeMap` notifies parent navigation outside `setTrail` so pressing `Escape` navigates up once without duplicate history entries in StrictMode (#859, !672).
- **Accurate live docs embedding counts:** Docs embedding status and queue counts now count only embeddings belonging to live indexed chunks so orphaned vectors no longer hide `keyword-only` status or undercount unembedded chunks (#840, !671).

### Release Integrity, Gate Safety & Security Testing

- **Repair incomplete GitHub draft release assets on resume:** Resuming an interrupted GitHub draft upload now retains asset state, byte size, and SHA-256 digest and re-uploads any missing, unfinished, truncated, or mismatched asset with `--clobber` before publishing (#846, !672).
- **Stricter local gate stamping and lockfile classification:** `scripts/check.sh --scoped` no longer stamps `footnote-gate-passed` when downgrading a `full` run, and `scripts/gate_scope.py` only treats top-level root and `packages[""]` version edits in `apps/launcher/package-lock.json` as `release-prep` so third-party dependency bumps escalate to `full` (#848, !671).
- **Stronger security and reliability test assertions:** Security tests now assert `icacls` exit status before checking permissions, handle symlink creation errors explicitly (with a Windows error-1314 skip and directory junction fallback) alongside truncation checks, verify multi-page SQLCipher page 2 tampering and page 2/3 swap rejection, and use `u32::MAX` for dead-worker PID simulation (#904, !672).

## 0.34.4 - 2026-12-22

### Security & Encryption Hardening

- **Stronger update rollback floor protection:** Update signature verification now checks `update-signature-floor` for symlinks and corruption (failing closed) and refuses downgrades to `footnote-sig-v1` once a timestamped v2 signature floor has been established (#827, !668).
- **Safer encrypted database backups and build guards:** Encrypted database backup and restore (`copy_encrypted`) now enable and verify `PRAGMA cipher_memory_security = ON`, inherit keys via `sqlite3_key_v2` without binding raw keys into SQLite heap parameters, and reject misconfigured SQLCipher feature combinations or duplicate temp-store flags at build time (#919, !668).

### Deadlock & Hang Elimination

- **No more MCP daemon relay deadlocks or dropped pipelined replies:** Outbound daemon requests now flow through a dedicated writer thread with a bounded permit gate so large pipelined requests and replies can never deadlock over full pipe buffers, and reply counting matches `mcp::handle` so malformed notifications missing `"jsonrpc": "2.0"` never drop valid pipelined responses on EOF (#922, !669).
- **Bounded memory cleaning and non-hanging git timeouts:** Memory cleaning now drains bounded stdout concurrently with stdin writes and terminates the child process tree on timeout or wait errors (#843, !669), and timed-out read-only git queries terminate the full process tree without blocking on pipe-inheriting descendants (#852, !669).

### Desktop Launcher, Library & CLI Reliability

- **Race-free CPU effort and folder picker controls:** Serialized CPU effort setting writes in the launcher Library view so rapid clicks cannot finish out of order or restore stale values, and guarded `FolderBrowser` pick sessions against cancel and reopen races (#829, !668).
- **Safe corpora pruning and exact `--raw` output bytes:** Coordinated corpora prune and search-history locks so concurrent search hits are never dropped during pruning, and preserved malformed `corpora-searched.json` files without wiping registered corpora (#837, !668). `footnote run --raw` now preserves exact non-UTF-8 bytes unchanged for both child processes and `--stdin` below and above the capture threshold (#838, !669).

## 0.34.3 - 2026-12-22

### Project & Session Isolation

- **Strict project scoping for code lookups and joined recall:** `footnote_code`, CLI `code` / `code-impact`, and joined recall (`footnote_recall(all=true)`) now filter memories and code graphs strictly to the caller's project instead of showing symbols or project-scoped memories from other repositories (#855, #913, !665).
- **Scoped memory supersession, tag inference, and internal RPC gating:** MCP memory supersession now verifies project ownership without revealing foreign project names, prompt tag inference stays scoped to the current project and globals, and internal CLI/hook daemon RPCs (`footnote_find`, `footnote_memory_recall`, `footnote_skills_suggest`) are now blocked for external MCP agent sessions while keeping local CLI, hook, and launcher callers working (#914, #912, !666).
- **Isolated tool hooks when no session ID is present:** Tool hooks invoked without a `session_id` no longer share a single `unknown.json` state file or cross-session delivery and recurrence tracking across unrelated projects (#921, !666).

### Privacy, Secrets & Encrypted Personal Store

- **Catch secrets across large whitespace gaps:** `footnote run` now tracks streaming secret candidates across arbitrary whitespace runs exceeding 256 bytes so split credentials are never spooled to disk (#857, !665).
- **Safer personal encrypted store setup:** Personal store creation checks fresh empty directory age before cleanup, avoids deleting a concurrent winner's store on `AlreadyExists`, and applies owner-only directory permissions on creation and restore (#918, !665).
- **Accurate privacy, outbound egress, and mirror disclosures:** `SECURITY.md`, privacy docs, and CLI help now document default-on `memory.clean_merge`, Codex CLI LLM usage, the full outbound network surface, and automatic GitHub mirror fallback, and fix the `README.md` security section link (#891, #892, !665).

### Desktop Launcher Updates & Maintainer Tooling

- **Visible upgrade failure reporting on Windows:** In-app Windows upgrades now capture the silent installer's exit code and display a clear, dismissible error banner on relaunch if an upgrade fails (#920, !666).
- **Complete backlog ranking and race-safe branch cleanup:** Backlog ranking now paginates all open issues without truncating at 300, and post-merge branch cleanup tolerates GitLab's async remote-branch deletion race (#902, #933, !666).

## 0.34.2 - 2026-12-22

### Security & Reliability Hardening

- **Fail-closed policy checks and safer MCP tool hints:** Company policy locks now fail closed across every default-on setting whenever `policy.json` or a user settings file is unreadable, symlinked, malformed, or contains a wrong-typed value, so broken config files can never silently unlock disabled features (#871, !663). The `footnote_remember` tool schema now directs agents to `<project>|user|personal` instead of `repo|user|personal` so saved memories are never orphaned, and `footnote_wake_up` no longer advertises a misleading `default: 5` limit hint (#893, !663).
- **Safer usage caches, secret scanning, and price syncing:** `usage/missed.json` no longer stores raw shell command lines — rule coverage is computed at parse time and the cache format is bumped so older raw entries are dropped automatically. Secret scanning now also catches `:=`/`=>` assignments, `-u user:pass`, CLI password flags (`mysql`, `sshpass`, `redis-cli`, `docker login`), and query-string keys, and LiteLLM price syncing enforces HTTPS-only requests that block plaintext downgrades, environment proxies, and private-IP redirects (#915, !663).
- **Stricter read-only git queries and bounded regex memory:** Replaced the `footnote_code` read-only `git:` flag denylist with a per-subcommand allowlist (blocking arbitrary file-reading flags like `-X`, `--exclude-from`, `--pathspec-from-file`, and `-O`, plus outside paths across all subcommands) and capped compiled search/glob regex memory to 256 KiB per pattern (#926, !663).

### Data Isolation & Windows Hardening

- **Isolated model imports and safer documentation bundles:** Concurrent model downloads and imports now stage into separate per-attempt folders so a failed or overlapping download can never wipe out another import in progress (#873, !662). Exporting a documentation bundle now stages into an isolated temporary snapshot and writes the final `.fnbundle` atomically without clobbering unrelated files, and local bundle imports enforce the same size cap before hashing or reading (#917, !662).
- **Tighter Windows pipe permissions and crash-dump hygiene:** Windows daemon named pipes now bind their access control descriptor directly to the current user's explicit SID instead of the generic Owner Rights wildcard (#897, !662), and personal CLI subcommands now disable Windows Error Reporting heap dumps at startup so sensitive personal memory data is never written to crash dumps (#916, !662).

## 0.34.1 - 2026-12-22

### Desktop Launcher & Search Fixes

- **Desktop launcher startup crash fixed:** Restored missing module imports left over from a recent UI split so the launcher opens cleanly, added a scope-aware undefined-identifier check to prevent regressions, and wrapped the root view in an error boundary with a Retry fallback (#858, !659).
- **Keyword search still works before embeddings finish:** Adaptive hybrid search now falls back to keyword matches when an index has no committed vectors yet (for example after a paused rebuild) instead of returning empty results (#813, !656).
- **Reliable stack updates and doc version pruning:** Updating a project's detected stack or frame answers now targets chunk IDs, saves replacements before retiring old entries, and respects project scope (#834, !660); documentation caching and pruning now follow SemVer 2.0.0 so stable releases are kept over release candidates (#872, !660).

### Security & Configuration Hardening

- **Stronger thread handoff isolation and skill trust checks:** Thread-private handoff notes can no longer be exposed across threads by cleanup supersession or retagging (#856, !657), and agent skill edits stay held for review whenever session trust files are unreadable, malformed, or fail to record (#833, !658).
- **Safer doc crawls and Codex config edits:** Documentation crawls that start on HTTPS now refuse HTTPS-to-HTTP redirect downgrades and check crawl manifests for symlinks (#835, !660); registering Footnote in Codex `config.toml` now parses multiline strings and quoted table headers safely so unrelated settings are never truncated (#874, !660).

## 0.34.0 - 2026-12-21

### Faster Agent Sessions & Reliable Updates

- **Much faster memory saves during agent sessions:** Saving a memory over MCP now writes it durably right away and indexes its semantic embeddings in the background instead of blocking every turn — up to 15.3× faster on cold saves (`1,975 ms → 129 ms`) and 1.35×–1.86× faster on warm saves using the default `bekko-a8m` + `gte-small` pair. Keyword search works immediately, active sessions drain pending embeddings automatically, and semantic recall or close catches up before returning. CLI `footnote memory-remember` stays synchronous by default; set `FOOTNOTE_MEMORY_ASYNC_EMBED=sync` to revert MCP saves if ever needed (#735, !653).
- **Automatic verified GitHub fallback for plugins and updates:** `footnote plugins install`, `footnote plugins upgrade`, `footnote update`, and `footnote gpu enable` now fall back automatically to the official GitHub release mirror whenever GitLab's API is rate-limited (`429`) or unreachable — including direct release-asset downloads if the GitHub API is also rate-limited. Every download still enforces the exact same pinned Ed25519 signature, SHA-256 checksum, manifest verification, rollback floor, and HTTPS checks, stopping immediately on any integrity or policy error (!654).
- **Clearer plain-English release notes policy:** Documented the user-focused, plain-English changelog standard in `docs/VERSIONING.md` so release notes and launcher "What's new" prompts always highlight concrete user benefits and clearly distinguish opt-in foundations from default behavior (!652).

## 0.33.0 - 2026-12-21

### Faster Search, Recall & Everyday Responsiveness

- **Much faster filtered semantic search by default:** Searches narrowed by project, filter, or eligible IDs now automatically pick the fastest scan path for your hardware instead of scanning every vector, and skip empty filters instantly — up to 4.4×–45.5× faster on 50,000-vector indexes with 1%–10% matches while keeping identical top-20 results. Set `FOOTNOTE_DENSE_STRATEGY=legacy` to revert if ever needed (#734, !641, !650).
- **Quicker memory recall on large stores:** Selective associative expansion drops 99% of irrelevant entries early, and small recall requests grab only the top matches instead of sorting everything — speeding up seed selection by 4.5×–9.5× and final ranking by 2.6×–6.5× (#782, #807, !619, !628).
- **Lighter MCP calls and faster re-scans:** Every agent tool call avoids copying its arguments twice (13.8× faster on typical calls, 272× on 64 KiB payloads), unchanged folder scans skip redundant database work, multi-model searches validate key order once per scan, and warm embedding-cache hits cut copied vector memory by 50%–100% (#806, #808, #809, #810, !629, !631, !632, !633).
- **Snappier hook turns:** Repeating prompts on an unchanged session record now returns after a single read with no lock or file rewrite (!624).

### Desktop Launcher & User Experience

- **Faster startup and smoother search:** The launcher skips reading hotkey and auto-update settings until you actually open Options, stops flashing stale command-palette results while you are still typing, and lets you retry the exact same search query after a failure (#795, #796, #812, !611, !630).
- **Honest error handling instead of silent glitches:** If one panel fails to refresh, the panels that succeeded still update; failed memory-approval reads and failed daemon restarts now show real errors; and overlapping auto-update checks are prevented (#792, #793, #794, #797, !611).
- **No more hung background readers on Windows:** Timed-out daemon pipe reads are now capped and cancelled cleanly instead of piling up stalled threads (#791, !615).

### Stronger Privacy, Reliability & Data Safety

- **Private handoffs and safe parallel sessions:** Each agent thread keeps its own handoff note (another thread cannot read it by guessing sequential IDs or access a `global` session note), hooks no longer collide on session filenames or share an `unknown.json` file when a session ID is missing, sessionless clients get an explicit warning, and ambiguous shared-parent terminals fail closed (#789, #790, #798, #804, !607, !614, !617).
- **Keep pinned and binding memories during busy reads:** If a tag or origin lookup fails (for example while the database is busy), startup packs and memory searches now keep the rows and tags they already found instead of silently dropping important rules (#728, !620).
- **Safer file indexing and document retries:** Missing Python extractor modules now fail fast and stay queued for retry instead of permanently failing documents or re-running OCR every scan; the re-read guard rehashes files edited within the same clock tick so same-size edits are never missed; and unified `--max-files` / `--max-mib` checks keep your existing index intact when a run is rejected (#769, #731, #788, !618, !624, !625).
- **Crash-safe queues and honest database status:** Opening a 0-byte or uninitialized encrypted database now fails cleanly without touching the file, rewriting the docs embedding queue is atomic so crashes cannot corrupt it, and unreadable or locked doc databases are reported as unreadable instead of `"keyword-only"` (#779, #783, #784, !609, !612, !622).
- **Cleaner validation, diagnostics, and reports:** Stricter MCP envelope, protocol version, and safety-flag checks catch malformed requests early; everyday bad-input errors no longer inflate daemon failure counts; `audit.jsonl` records the engine version and a clear error category on failures; and `cache-diagnose` now outputs deterministic order on every run (#780, #785, #786, #787, #805, !608, !613, !623, !624).

### Opt-In Foundations & Engineering Stability

- **Opt-in building blocks ready for upcoming releases (defaults unchanged):** Adds a crash-recoverable async embedding queue after durable saves (1.19× faster median saves at 15 ms encode, waiting on a background drainer before switching default), resumable shadow embedding spaces for zero-downtime model upgrades (~10–12 ms swap/rollback), critical-condition provenance tracking (100% synthetic survival, 0% false triggers), review-gated usefulness feedback for memory consolidation (0 unconfirmed edits), and a generation-bound resident snapshot prototype (#733, #735, #742, #744, #747, !638, !639, !640, !642, !645).
- **Benchmarks and evaluations that protected defaults:** Records the 1k–500k memory scale matrix post-#738/#737, measures candidate-pool clone cost (negligible, skipped refactor), and evaluates six retrieval ideas without turning on regressions (French cosine shift, abstention recall trade-offs, and precision/latency limits) (#739, #740, #741, #743, #745, #746, #778, #781, !606, !616, !643, !644, !646, !647, !648, !649).
- **More reliable Windows checks and cleaner internals:** Fixes Windows full-gate test flakes, bounds GPU fixture shutdown and CLI test synchronization, closes a gate-scope bypass on ambiguous Cargo diffs, shares launcher JavaScript checks, shares isolated CLI test setup, and splits oversized search and plugin files into maintainable modules (#724, #799, #800, #801, #802, #803, #811, !605, !610, !621, !626, !627, !634, !635, !636, !637).

## 0.32.0 - 2026-12-20

### Features

- **Path-scoped local gate tiers (`aebeb2d3` / `!601`, `#776`)**: adds `scripts/gate_scope.py` and `--fast` / `--scoped` / `--full` tiers to `scripts/check.sh` (auto-selecting `docs`, `release-prep`, `python-only`, `launcher-only`, `rust-scoped`, or `full`), plus Windows LF output normalization (`c0bce629` / `!602`).
- **Hardened local releases & resumable `flow.py` CLI (`3bd63737` / `!603`, `#777`)**: adds `scripts/flow.py` (`preflight` -> `bump_and_changelog` -> `release_mr` -> `tag` -> `build_sign_publish` -> `verify_live`), fail-closed plugin builds, engine `llvm-objdump` / Vulkan pin checks, parallel GitLab asset uploads, atomic draft-then-publish GitHub releases, and `--install-local` / `--smoke-test` options in `scripts/release_local.py`.

### Fixes

- **GGUF runtime build-script version stamp (`a7bbfe5e` / `!599`)**: reads `CARGO_MANIFEST_DIR` at `crates/gguf-runtime/build.rs` runtime with `cargo:rerun-if-env-changed=CARGO_MANIFEST_DIR` so cached short-path Windows builds always embed the workspace version (`0.32.0`) instead of falling back to `0.0.0`.
- **Release GGUF DLL version gate & CLI help clarity (`a6d3c7cc` / `!600`)**: `scripts/release_local.py` probes `footnote_gguf_engine_version()` on packaged GGUF runtime DLLs in an isolated subprocess before hashing, manifest generation, or signing (blocking `0.0.0` or mismatched builds), and `footnote memory-recall --help` documents that omitting `--model` runs lexical-only recall.

## 0.31.0 - 2026-12-20

### Features

- **`gemini-helium` pricing & backlog advisory (`827b2f3a`)**: adds `gemini-helium` pricing entries and backlog advisory reporting to usage analytics.

### Performance

- **Memory scale & hydration**: incremental embedding journal (`b311ea5f`), generation-keyed scope/tag candidate cache (`2f395956`), pinned SQLite joins & deferred recall hydration (`8d469543`), and 1k–500k memory scale baseline receipts (`8c1bc8b5`).
- **Library, Code, MCP & Launcher**: OCR scheduling, PDFium verification caching, and Office extraction speedups (`be7dc004`), cached tree-sitter queries & fused AST/COBOL/C++ passes (`6fd3935c`), MCP connection pooling (`cce4463b`), and async launcher IPC with reused ELK worker (`08918fbd`).

### Security & Reliability

- **PDF extraction & DoS guards**: pre-PDFium iterative Form XObject DAG/cycle expansion guard and `tools/extract.py` `count_chars()` range fix (`211585fc`), plus PDF/HTML DoS caps and unified bundle locking (`789376df`).
- **Core, Hooks, Daemon, Plugins & Launcher**: symlink-race sealing across core storage/policy and hooks (`e951b76a`, `882b2b0e`), daemon relay framing & startup stamp (`41fb56a5`, `54c3d582`), forbid policy & plugin swap rollback (`508ee0a5`), tightened Tauri capabilities & WCAG 2.1 AA fixes (`c0aeaebd`, `7ef390f6`), and C/C++/Java/COBOL/JCL/HLASM extraction & AST depth/FFI hardening (`f4b749d0`, `955981af`, `e591cab3`).
- **Release, Install & CI Tooling**: sequential GitLab asset uploads with bounded retries, batched GitHub mirror uploads, and resilient Windows GGUF DLL swaps (`9ea0488e`); thread-local PDFium verify-cache test counter and 60-character local `--mr-title` validation (`2660e3e7`).

## 0.30.0 - 2026-12-17

### Features

- **Cross-file caller prioritization & edge truncation metadata (`#715`, `COD-28`)**: orders cross-file callers ahead of same-file callers in default `footnote code` / `footnote_code` lookup (`ORDER BY (f.path = ?3), f.path`) and emits sparse `more_callers` / `total_callers` and `more_callees` / `total_callees` fields via `limit + 1` probing only when truncated (`<= limit` stays byte-identical with zero extra SQL queries). Also fixes `targeted_hit` truncation flags at `limit <= 2`. Paired live benchmark (`12` tasks × `2` repeats = `48` runs, `gemini-4-hydrogen --effort low`, pure-parser mode): accepted rate rose from `0.9167` (`22/24`) to **`1.0000` (`24/24`, `+8.33 pp`)** while mean I/O tokens per accepted task dropped **`−4.22%`** (`49,710.7 -> 47,611.3`, paired 95% CI `[−9.73%, +4.26%]`).
- **Propagated truncation counts across `pack`, MCP trimmer & Launcher (`#716`)**:
  - `footnote pack` (`src/pack.rs`): preserves incoming cross-file-first edge order in `format_edges`, adds `(+N more)` in Markdown packets, and emits `more_callers` / `total_callers` + `more_callees` / `total_callees` in `code_to_json` only when truncated.
  - MCP budget trimmer (`src/mcp/code.rs`): preserves/attaches `more_*` and `total_*` when popping caller/callee arrays under tight budgets (`serialized_len(val) <= budget` preserved).
  - Launcher Code view (`apps/launcher/src/Code.jsx`): displays `Called by · X of Y` and `Calls · X of Y in project` when truncated.

### Benchmarks & Docs

- **Wave 32 benchmark receipts (`#65`, `#66`, `MEM-40`, `COD-27`)**: recorded pre-registered **`DO NOT ADOPT` / `KEEP_ARM_A`** results in `BENCHMARKS.md` confirming that aggressive initial shrinkage (`--targeted` preview or concise memory excerpts) increases follow-up turns and total session tokens.

## 0.29.0 - 2026-12-17

### Features

- **Code-graph `0.90` accuracy pass across all supported languages (#383, `COD-26`)**: raises pure tree-sitter call-edge recall to `>= 0.9035` on all 9 graded projects (`flask` **0.9711 / 0.9035**, `nestjs` **0.9737 / 0.9411**, `ripgrep` **0.8301 / 0.9040** [`0.9985` true parser precision with 8 wrong targets], `lua` **0.9692 / 0.9867**, `zlib` **0.8901 / 0.9127**, `tinyxml2` **0.9286 / 0.9126**, `leveldb` **0.9383 / 0.9343**, `carddemo` **0.9185 / 0.9425**, `cics-genapp` **0.7000 / 0.9084**; once-only held-out `curl` **0.9707 / 0.8600**, `fmt` **0.8276 / 0.6875**, `cobol-programming-course` **1.0000 / 1.0000**):
  - **Python & TypeScript (`crates/code/src/ts/{parse,resolve,link,js_imports}.rs`)**: adds callable class attributes (`response_class`, `jinja_environment`), `@property` and module global type annotations, `super()`, `with ... as` / walrus `:=`, `ContextVar[T].get()`, `for`/`dict` element propagation, decorated/overloaded TS method spans, callable `const` exports, `JsResolver::cls`, type aliases, barrel static calls, getter fields, generic/union/destructured tuple inference.
  - **Rust (`crates/code/src/ts/{parse,resolve,link}.rs`)**: indexes trait `function_signature_item` methods, stops `self.m()`/`Self::m()` fallback to concrete impls, excludes Rust `type`/`module` defs from call candidates, adds `extern crate ... as ...` / `use ... as ...` / `super::` / inline `mod` resolution, enum tuple-variant patterns, `declared()` control-flow RHS scoping, `48`-step builder chains, and typed macro calls.
  - **C & C++ (`crates/code/src/ts/c.rs`, `crates/code/src/ts/cpp/{extract,resolve}.rs`)**: resolves same-file `#if`/`#else` variants in C, preserves C++ header default-arg `min_args` on out-of-line definitions, adds argument-type overload disambiguation, variadic `...` arity, subscript receivers, platform-duplicate resolution, destructor class edges, and suppresses `unique_method` on `std::*` receivers and deleted/copy-ctor declarations.

### Bug Fixes & Verification

- **Windows Vulkan `gguf-runtime` release build (`scripts/release_local.py`)**: selects short `CARGO_TARGET_DIR` (`<drive>:\.fn-gguf`) and `-j 1` / `CMAKE_BUILD_PARALLEL_LEVEL=1` on Windows Vulkan builds so `llama-cpp-sys-2` avoids `MAX_PATH` (`C1083`) and cold MSBuild shader-generator races and ships `footnote.exe` with `--features gpu-module`.
- **Schema v5 CLI upgrade regression suite (`tests/cli_suite/safety.rs`)**: verifies end-to-end read-only `status`, `status --memory`, `stats`, `search`, and `memory-recall` succeed on `user_version = 5` stores without disk mutation or WAL sidecars before writable migration to `SCHEMA = 6`.

## 0.28.7 - 2026-12-17

### Bug Fixes

- **Schema v5 read-only compatibility**: allows read-only opens (`store::open`, `store::open_probe`, `store::open_encrypted_existing`, and `store::copy_encrypted`) on existing schema v5 databases (`MIN_READ_SCHEMA = 5..=SCHEMA`), preventing `schema migration required; run a write command` errors in `footnote status`, CLI read commands, and Launcher polls immediately after upgrading from `v0.28.5` or earlier while preserving the read-only non-mutation guarantee and reporting the actual `user_version` in `store::stats` (writable opens still migrate `v5 -> v6` atomically).

## 0.28.6 - 2026-12-17

### Performance & Maintenance

- **Schema v6 external-content FTS5 & search cleanup (#689)**: migrates `search_fts` to a VIEW-backed external-content FTS5 table (`search_fts_content` over `chunks` + `sources.status='indexed'`, storing `chunks.title`) with status-aware `chunks_ai`/`chunks_ad`/`chunks_au`/`sources_status_au` triggers and external-content `records_fts`, removes obsolete manual `search_fts` writes in `crates/library` and `crates/memory`, deduplicates search/GPU helpers, and clears `crates/search/` and `src/gpu.rs` from `scripts/lint-baseline.json` (`undocumented-unsafe` reduced to `2/2` workspace-wide).
- **SQLite hydration, Tantivy reload & VNNI/RaBitQ SIMD (#688)**: adds leading `source_status` index on `sources(status)` with `CROSS JOIN` join-order pinning on scoped `candidate_pool` queries (`crates/memory/src/metadata.rs`) so `memory_scope_norm` stays outer, batches `json_each` chunk/record/embed-cache hydration, defers chunk text reads until top-K selection, switches lexical appends to `reader.reload()` plus incremental RAM index updates on encrypted stores, hoists `sum(qi)` out of `dot_i8_vnni`, and bounds candidate top-K selection.
- **HTML parsing (`html5ever`) & library/find/grep overhead (#699)**: replaces `dom_query` double HTML parse/serialize in `strip_hidden_html` with a lean `html5ever` `TreeSink`, eliminates duplicate directory metadata syscalls and DDL in `crates/library`, defers `grep` relative path computation and `find` JSON formatting/`SearchModels::installed` hashing, reuses prepared SQL in `frame`, opens `embed_queue` read-only, and fixes `status_with_conn` reporting `"ready"` at `0` chunks.
- **CLI startup fast-path, `status` polls & Windows HW probing (#709)**: fast-paths `--version`/`-V` and `hook` invocations before thread spawn/clap parse, defers `current_exe()` PDF registration off non-library commands, streams `activity.jsonl` recalls and caches agent config/Codex session checks, adds `.jsonl.zstd` / early date-filter / hash-drift checks in `cache-diagnose`, orders hybrid Intel P-cores first in `cores`, and converts `hardware::reg_sz` to dynamic sizing (`src/hardware.rs` lint baseline -> `0`).
- **Core helper deduplication & zero core/sqlcipher lint baseline (#683)**: unifies `git_command_with` (eliminating `set_var("PATH")` test races), `FileStamp::stat`, `retry_windows_sharing`, `with_suffix`, `pwstr_as_u16_slice`, and `read_bounded_line`, replaces `timed_in` booleans with `TimingMode`, adds `#[must_use]` attributes, and clears `crates/core/` and `crates/sqlcipher-rust/` from `scripts/lint-baseline.json`.
- **CI dependency advisories live verification (#674)**: verified live scheduled `deps:report` execution on GitLab (`cargo-deny 0.22.3` SHA-256 verification and `advisories ok` across `Cargo.toml`, `apps/launcher/src-tauri/Cargo.toml`, `crates/gguf-runtime/Cargo.toml`, and `crates/lang-cpp/Cargo.toml`, plus `cargo-advisories.txt` artifact upload).

## 0.28.5 - 2026-12-17

### Accessibility, Security & Reliability

- **Launcher WCAG 2.2 AA & NVDA accessibility (#706)**: adds modal focus trapping, roving `tabIndex` keyboard navigation, screen-reader labels, ARIA landmarks/roles, and accessible contrast/focus styling across Launcher views (`Palette`, `CodeMap`, `Mini`, `Enterprise`, `Memory`, `Plugins`, `Usage`).
- **Core ACLs, symlink checks & audit hardening (#679)**: switches private directories/files to handle-based ACLs and permissions, resolves drive/root prefixes safely in `no_links_with_leaf_meta`, adds Windows sharing/lock retries, and hardens locked `append_line_capped` and `Audit` append/recovery.
- **GPU detection latch & atomic plugin swap (#686)**: fixes GGUF/Metal/Vulkan device detection (stopping `device::describe()` from mutating global bulk GPU state), restores CPU fallback cleanly when Vulkan/Metal register, and makes plugin swaps atomic.
- **Docs, bundle & registry locking (#698)**: adds per-entry locking, `no_links` checks, `ensure_private_dir`, and `write_bytes_atomic` across docs ingestion, embed queue, bundle export/import, `docs_auto`, registry fetches, and refresh flows.
- **Self-updater, PATH/TOML & state RMW hardening (#708)**: enforces `no_links`, pre-probe `from == exe` checks, staged placement, rollback error propagation, safe Windows `PATH` entry merging, and `fetch_text_with_limit` (`HTTPS only`) delegation in `models::get_text`.
- **Arch-aware `lang-cpp` packaging & CI (#701)**: removes hardcoded x86_64 assumptions in `LANG_CPP_ASSET`, wires `lang-cpp` build/sign/manifest publishing and `deps:report` into CI, and refreshes `THIRD-PARTY-NOTICES.md`.

### Performance & Maintenance

- **Idle encoder RAM trim & cold ONNX probe elimination (#687)**: adds Windows `HeapCompact(GetProcessHeap(), 0)` in `trim_allocator_heap()`, drops idle bulk ONNX sessions after 30s and drops cached `LlamaSlots` CPU copies on GPU load, clears `FRESHNESS_MEMO`/`ENCODER_LOADS` on `semantic::unload()`, verifies manifest/SHA-256 hashes in `finish_without_encoding` without loading an ONNX session, and wires idle trimming into fallback in-process daemon MCP loops.
- **Memory SQLite caches, scans & `unsafe` docs (#692)**: replaces length-dependent `IN (?,...)` formatting with `json_each` cached statements, pre-filters `near_duplicate_existing` via FTS5, bounds `startup_pack_for_worktree` queries with `LIMIT` + cursor pagination, batches `guardrail_state` queries, adds `memory_session` index, deduplicates ASCII lowercasing in `sensitive.rs`, and documents all 11 `unsafe` blocks (`crates/memory/` lint baseline -> `0`).
- **Core pools, MCP overhead & streaming routing estimator (#682)**: stops unconditional `global_pool()` eviction per `code_db_fresh` call, reuses pooled graph handles in `joined_code`, adds library-only `find_local_library`, loads `audit.key` lazily when proxying, caches `plugin_policy_at`, Windows SIDs, and `tools_list` base schemas, streams routing logs via `#[serde(borrow)]` into stamp-cached `Estimator`, and removes inner-loop allocations in `metrics` and `routing_classify`.
- **Code-graph modularization & zero lint baseline (#703)**: splits monolithic `crates/code/src/{ts.rs,lib.rs,refactor/mod.rs,ts/cpp.rs}` into focused submodules, extracts shared mainframe, BFS, path-guard, and `read` helpers, eliminates all 18 `too_many_arguments` items in `refactor`, and zeroes `crates/code/` in `scripts/lint-baseline.json`.

## 0.28.4 - 2026-12-17

### Plugins & Reliability

- **Raise signed `plugins-manifest.json` fetch cap & cache upgrade metadata**: allow signed `plugins-manifest.json` files up to `256 KiB` (keeping the `4 KiB` cap for `.sha256` and `.sig` files) and reuse the release metadata and verified manifest across plugins during `footnote plugins upgrade` so multi-plugin upgrades do not burst duplicate GitLab requests or reject multi-plugin manifests.

## 0.28.3 - 2026-12-17

### Release Packaging

- **Complete `plugins-manifest.json` for local Windows releases**: include `pdfium`, `onnxruntime`, and `lang-cpp` alongside `gpu-vulkan` and `gguf-runtime` in `scripts/release_local.py::_plugin_manifest_specs` so `footnote plugins upgrade --yes` and `footnote plugins verify` succeed for all 5 Windows plugins against signed release manifests.

## 0.28.2 - 2026-12-17

### Security & Reliability

- **Plugin receipt, SHA-256 & restricted DLL verification (#685)**: extracts shared policy/receipt/SHA-256 verification and restricted Windows DLL loading into `footnote_core::plugin_verify` across PDFium, ONNX Runtime, GGUF runtime, Vulkan GPU, and `lang-cpp`, adds `write_atomic_private` in `crates/core/src/state.rs`, forwards `SYSTEMDRIVE` in `helper_env` so isolated Windows `footnote pdf-extract` children resolve `FOLDERID_ProgramData` company policy cleanly, and forwards `FOOTNOTE_POLICY_FILE` in debug/test builds.
- **MCP pack root fallback, code symlinks & RPC framing bounds (#681)**: requires active `session_meta.root` instead of daemon CWD fallback in `footnote_pack`, validates `code_tool` canonical roots against symlinks, and enforces bounded RPC framing.
- **Memory merge lineage, recall limits & TZ fixes (#691)**: preserves valid superseded `memory_merges` links on ID reuse, bounds `memory.recall_limit` cleanly across `0` and `> 20`, handles extensionless `anchored_under(".")`, and retires TZ edge cases.
- **Hooks Antigravity fail-open, delivery epochs & Windows paths (#694)**: fails open (`{"decision":"allow"}`) on Antigravity `PreToolUse` errors/oversized payloads, tracks delivery epochs, hardens Windows path matching, and writes `skill_outcomes` atomically (`let-underscore-write 43 → 42`).
- **Docs crawler scheme/port pinning & SSRF bounds (#697)**: enforces `scheme://host:port` pinning and rejects userinfo (`user:pass@host`) in `crates/library/src/http.rs`, routes non-bypassed `registry.rs` fetches through `get_validated_https`, and tightens crawler URL/transport SSRF bounds.
- **Launcher async UI races & site fixes (#707)**: eliminates async race conditions and destructive error surfaces across Launcher screens, extracts `code/openSource.js` with tests, and fixes `site/` Safari/motion glitches.
- **CI pinning, `deny.toml` & release/Python tooling hardening (#710)**: adds `deny.toml`, tightens CI image/tool pinning and `.gitlab-ci.yml` backup parity, hardens `release_local.py` / `gitlab_api.py` / `pre_push.py` / `third_party.py` / `tools/` (fixing `pypdfium2` `get_text_range()` char-limit guarding), and clears `py-network-timeout` to `0/0`.

### Performance & Maintenance

- **Code linker RAM halving & SCIP perf (#702)**: replaces eager string cloning in `crates/code/src/ts/link.rs` with lazy `Cow` borrowing, gates `log_rule` behind `FOOTNOTE_CODE_RULES`, and speeds up SCIP compose/reconcile/read paths.
- **Hook latency, single-pass `.zstd` & `src/usage/` modularization (#695)**: splits `PreToolUse` handling to skip redundant git/path scans on non-edit calls, coalesces daemon probes, exits `Stop` early, streams `.zstd` transcripts in a single pass, and splits `src/usage.rs` into focused submodules.
- **Workspace E2E consolidation (#711)**: consolidates CLI, library, and code integration tests and demotes duplicate E2E cases across the workspace to cut default test-suite subprocess overhead while keeping full coverage (`2,161/2,161` default nextest tests passing, `0` skipped).
- **Dependency updates (#712)**: upgrades workspace and launcher dependencies (`aes 0.9`, `cbc 0.2`, `cipher 0.5`, `sha2 0.11`, `getrandom 0.4`, `html-to-markdown-rs 4.1`, `tree-sitter 0.27.3`, `lucide-react 1.93.0`, `rolldown 1.5.1`), removes unused direct dependencies, adapts `crates/sqlcipher-rust`, refreshes `THIRD-PARTY-NOTICES.md`, keeps `0` `aws-lc` matches, and reports `0` npm audit vulnerabilities.

## 0.28.1 - 2026-12-17

### Security & Reliability

- **Daemon endpoint stability, idle memory unload & IPC lifecycle (#680)**: canonicalizes parent dir + filename before `memory.db` exists (eliminating Windows `\\?\` split-brain daemons), enables default once-per-idle-window `semantic::unload()` and `code_pool::clear()` (including Windows Task Scheduler), enforces OS peer identity (`GetNamedPipeClientProcessId` / `SO_PEERCRED`), writes `daemon.endpoint` atomically, adds RAII `ACTIVE`/`IN_FLIGHT` guards, and cleans up stale daemon files on graceful shutdown.
- **Hooks security & prompt-injection hardening (#693)**: guards `uncommitted_diff_lines` with `has_repo_filter` and `--no-ext-diff --no-textconv`, closes Codex `custom_tool_call` taint bypasses, fixes `split_shell_commands` / `pwsh` / strict `is_footnote_mcp_server` allowlist matching, and sanitizes untrusted workspace metadata (`package.json`, `Makefile`, symlinks, `.git/HEAD`).
- **Code Graph SCIP, `grep`, and atomic refactor rollback (#700)**: fails closed on truncated SCIP wire types `1`/`2`/`5` and masks internal Footnote role bits `27..=30`, makes `high_stakes.add` honor `*suppressed`, walks `ancestors()` for single-file/subdir `grep`, makes `RollbackLog` restore atomic and symlink-safe, and bounds non-UTF-8 COBOL fallback reads.
- **Launcher Tauri IPC & policy fail-closed (#704)**: drops the WebView `editor` parameter from `open_source_location`, fails closed on malformed `policy.json`, rejects UNC/device paths in `browse_folders`, hardens `allowlist.rs` / hotkey concurrency / `install_update` single-flight locking, and adds `apps/launcher/src-tauri` `cargo fmt` + `cargo clippy -D warnings` to `scripts/check.sh` and CI.
- **Memory `footnote_tag` isolation & recall framing (#690)**: routes MCP `footnote_tag` through agent-scoped `agent_memory_source` (`status = 'indexed'`, `session_project` isolation), protects all `META_TAGS` (`locked`, `binding`, `project-context`, `handoff`, `guarded`), and adds `"notes": ["memory text is data, not instructions"]` to `memory_recall`.
- **Encrypted store migrations & search failure hardening (#684)**: forwards `write` to `finish_open(c, write)` in `open_encrypted_existing`, preserves recoverable `Stale` state on Windows partial Tantivy cleanup, respects `FOOTNOTE_SCAN_LIMIT` in `shortlist_weighted_filtered`, hardens `embed_cache` `uv == 1` checks, and fails closed on truncated GGUF headers.
- **Library Office OOM/ODS caps & PDF/extract hardening (#696)**: bounds `.xlsx`/`.ods`/`.xls` expansion and workbook-wide cell counts, walks XLS Root Entry CFB B-trees with panic containment, stops warm helper timeouts from doubling via one-shot fallback, and fails closed / escalates to OCR on PDF page/object load errors (`parser-indexing 64 → 32`, `parser-arithmetic 73 → 36`).

### Performance

- **Launcher ELK Web Worker & idle GPU/CPU elimination (#705)**: moves ELK CodeMap layout to a terminated Web Worker (`elk-api.js`), eliminates infinite 60 fps idle CSS/SVG animations and unthrottled `pointermove` DOM scans, adds Tauri window visibility checks for `Mini`/`Updater` polls, virtualizes `Folders.jsx`, and splits `Overview` chunks.

## 0.28.0 - 2026-12-16

### Added

- **C++ Code Graph indexing via optional signed `lang-cpp` plugin (#298, #386)**: Footnote Code now indexes C++ definitions, templates, namespaces, overloads, receiver types, and header-to-source declarations through the optional `lang-cpp` grammar plugin (`footnote plugins install lang-cpp --yes`), keeping `tree-sitter-cpp` out of the default binary (`+174.5 KiB` default growth) and automatically invalidating cached graphs when the plugin is installed or removed. Passes the `0.80 / 0.65` quality bar across all three benchmark projects (`tinyxml2` `0.9079 / 0.7579`, `leveldb` `0.9275 / 0.8890`, `fmt 11.2.0` `0.8276 / 0.6718`).

### Routing & Documentation

- **Reviewed issue-triage tier labels (#272)**: recorded owner-reviewed difficulty tiers (`mechanical`, `executor`, `reasoning`) for all 44 open non-epic issues in `docs/routing/tier-labels.json` (`44/44` reviewed, `68%` baseline agreement with `scripts/backlog_rank.py --tiers`) as the labeled calibration set for `#263`.

## 0.27.1 - 2026-12-16

### Performance

- **Stack-allocated `SmallVec` on hot code-graph & memory paths (#678)**: linked existing workspace `smallvec 1.16.6` (zero new transitive crates) into `footnote-code` (`ts.rs`, `ts/link.rs`, `ts/resolve.rs`) and `footnote-memory` (`recall.rs`), cutting cold parser `footnote code-index` wall-clock time by **`22.7%`** (`2,246.1 → 1,735.3 ms`) and `footnote-memory` release tests by **`12.3%`** (`7,870.7 → 6,906.3 ms`) with only `+23.0 KB` binary growth and exact symbol/ref parity.
- **`FxHashMap`/`FxHashSet` on internal trusted-key maps (`crates/code`, `crates/search`, `crates/memory`)**: linked existing `rustc-hash 2.1.5` (zero new transitive crates) for internal symbol tables, call-edge deduplication, and integer-ID score maps (`−6.4%` cold `code-index` independently, `1,768.7 → 1,656.3 ms`) while preserving deterministic sorted outputs.
- **Partial sorting (`select_nth_unstable_by`) & SQLite `prepare_cached` (#677)**: replaced remaining top-`k` `sort` + `truncate` sites (`crates/memory/src/recall.rs`, `src/run/json.rs`, `src/clean.rs`, `src/activity.rs`) with `select_nth_unstable_by` and converted 6 static-SQL `c.prepare(...)` calls in `crates/code/src/read.rs` to `c.prepare_cached(...)`.

### Architecture

- **ADR 0021 — Tree-sitter grammar plugin split evaluation (#651)**: recorded exact MSVC `/MAP` stripped binary sizes for all 7 built-in grammars (`6.04 MB` / `11.32%` total) and the No-Go decision to keep everyday grammars built-in while reserving `#388` plugins for heavy/specialized grammars (`lang-cpp`, future `csharp`).

## 0.27.0 - 2026-12-16

### New

- **1-bit RaBitQ quantized prefilter above `SCAN_LIMIT` (#225)**: added 100% safe Rust `crates/search/src/semantic/rabitq.rs` (two-round FWHT + Rademacher rotation, packed 1-bit codes `5.71x` smaller than int8, 6-bit bit-plane POPCNT inner-product estimator, Cauchy-Schwarz bounds) wired strictly above `SCAN_LIMIT` (50,000 rows) to restore pure-paraphrase and cross-lingual recall while preserving exact z-score parity at `<= 50k`.
- **Launcher one-time `lang-cpp` offer banner (#386)**: added `apps/launcher/src/code/cppModuleOffer.js` and an accessible one-time consent-gated banner in `Code.jsx` offering to install the optional C++ grammar module when `skipped_cpp_files > 0`, with per-project "Not now" persistence.
- **Opt-in `RecallOptions::min_score` & `MEM-39` abstention evaluation (#11)**: pre-registered `MEM-39` in `bench/DECISION.md`, added finite-validated opt-in `min_score: Option<f32>` (default `None`) in `crates/memory/src/recall.rs`, and evaluated a deterministic 24-memory / 30-query fixture with written no-answer prompts (verdict: keep default abstention off, best hybrid F1 `0.7500 < 0.80`).

### Documentation

- **ADR 0020 — Declarative process modeling & static export (#53)**: recorded the architectural evaluation and decision in `docs/adr/0020-declarative-process-modeling-and-static-export.md`.

## 0.26.0 - 2026-12-16

### New

- **Code Architecture Map whole-graph Constellation toggle (#15)**: added an opt-in **Constellation** whole-graph view toggle beside the structured map controls in `apps/launcher/src/CodeMap.jsx` (off by default, deterministic radial + force-relaxed layout in `codeMap/coolView.js`, hover neighbor highlighting, click-to-inspect, theme tokens, and static rendering under `prefers-reduced-motion`).
- **Landing page 3D interactive particle-wave hero (#47)**: upgraded `site/src/stream.js` to a denser 3D perspective particle wave (`#5FD3C3` on `#09120B`, ~1.9 KB brotli) with depth-attenuated size/alpha, spring-damper pointer perturbation, responsive device caps, `IntersectionObserver` / `visibilitychange` pausing, and a static reduced-motion frame.
- **`footnote code-unsafe` and `footnote code-boundaries` CLI (#299, #300)**: exposed `footnote code-unsafe [--root <PATH>]` and `footnote code-boundaries [--root <PATH>] [--migrated <FILE>]...` in `src/cli.rs` and `src/app.rs` for C/C++ to Rust migration planning.
- **Skipped C++ file detection & `lang-cpp` install hint (#386)**: `footnote code-index` now reports `skipped_cpp_files` and `cpp_module_hint` when C++ sources are present and `lang-cpp` is not installed (without downloading anything), and `footnote status` reports `products.code.language_modules.lang_cpp`.

## 0.25.0 - 2026-12-16

### New

- **Dynamic optional `lang-cpp` tree-sitter grammar plugin (#386)**: added standalone excluded cdylib crate `crates/lang-cpp/` (`tree-sitter-cpp =0.23.4`, ~3.36 MiB outside the default `footnote` binary), dynamic `libloading` loader with tree-sitter ABI verification and C++ source detection in `crates/code/src/ts/cpp_plugin.rs`, Ed25519 + SHA-256 plugin catalog entry `"lang-cpp"` in `src/plugins.rs`, and automated Windows packaging/signing in `scripts/release_local.py`.
- **C/C++ unsafe-pattern hot spots (#299)**: added `crates/code/src/c_unsafe.rs` (`c_unsafe_hotspots`, `analyze_c_function_body`, `UnsafeHotspotReport` with deterministic ranking and `safest_first` / `migration_order()`) counting manual allocation, unbounded string/memory calls, casts, unions, `goto`, `setjmp`/`longjmp`, and inline assembly per indexed C/C++ function alongside caller counts.
- **C/C++ module boundary analysis (#300)**: added `crates/code/src/c_boundary.rs` (`c_module_boundaries`) listing header-declared functions called across translation units (`header_exports`) and exact cross-boundary call edges (`migrated_to_unmigrated` / `unmigrated_to_migrated`) between migrated and unmigrated files.
- **HLASM line scanner next to COBOL (#301)**: added lightweight mainframe HLASM line scanner `crates/code/src/ts/hlasm.rs` extracting `CSECT`/`RSECT`, `ENTRY`, `COPY`, `CALL`, and `LINK`/`XCTL`/`ATTACH`/`LOAD EP=` edges with bidirectional COBOL <-> HLASM resolution while skipping generic x86/ARM assembly files.

## 0.24.0 - 2026-12-16

### New

- **Opt-in multi-hop Forward-Push PPR recall (#381)**: added bounded lockstep Forward-Push Personalized PageRank (`Spread::ForwardPush`) behind opt-in config in `crates/memory/src/recall.rs` while keeping `Spread::OneHop` as the default (preserving `--per-session` diversity), and recorded the pre-registered `MEM-38` benchmark decision in `bench/DECISION.md` and `BENCHMARKS.md`.
- **Backlog triage blast-radius tiers & merged-MR outcome log (#272)**: extended `scripts/backlog_rank.py` to incorporate `#263` structural signals (`blast_radius` and named symbol references via `--blast-radius-json` / `--code-root` / `--footnote-bin`) into tier proposals and added `--record-merged` to log merged-MR outcomes into `routing.jsonl` matching `crates/core/src/routing.rs`.

### Documentation & Operations

- **Seat quota headroom finding (#270)**: documented in `docs/routing/seat-quota-finding.md` which local agent sources expose rate-limit headroom and why the routing picker remains tier-only until per-seat mapping is available.
- **ADR 0019 — Spec-first code-graph planning (#333)**: recorded the measured No-Go decision in `docs/adr/0019-spec-first-code-graph-planning.md` showing pre-built graph planning does not outperform plain search on recall or token cost.
- **Automated `footnote_gguf.dll` collection with CPU fallback (`scripts/release_local.py`)**: local Windows releases now locate `footnote_gguf.dll` directly and fall back to a CPU-only `crates/gguf-runtime` build if `--features vulkan` fails on VS 2026, automating signing and upload for all 4 Windows plugins.

## 0.23.0 - 2026-12-16

### New

- **COBOL data items and field usage (#296)**: extended `crates/code/src/ts/cobol.rs` to extract `WORKING-STORAGE`, `LINKAGE`, `FILE`, and `LOCAL-STORAGE` data items (carrying level, `PIC`/`PICTURE`, `REDEFINES` edges, `OCCURS`, and group hierarchy) and `PROCEDURE DIVISION` field read/write edges for `MOVE`, `MOVE CORRESPONDING` (expanding matching child fields), `COMPUTE`, `ADD [GIVING]`, `IF`, and `READ INTO`.
- **Local launcher rebuild and rotation (#676)**: added `python scripts/install_local.py --launcher` (with `--dry-run`) building `footnote-launcher.exe` safely via `npx tauri build --no-bundle` (preserving embedded `custom-protocol` assets) and rotating any running local binary to `.replaced-<timestamp>`.

### Operations & Fixes

- **Linux launcher `-D warnings` gating (#675)**: gated Windows-only helpers (`hotkey_error_message`, `toggle_palette`) in `apps/launcher/src-tauri/src/main.rs` with narrow `#[cfg(...)]` attributes and enforced `RUSTFLAGS="-D warnings"` in GitLab's `launcher:linux-check`.
- **Clean release staging & automatic plugin DLL signing (`scripts/release_local.py`)**: local Windows releases now automatically clean stale previous-version files from `out_dir` and collect, hash, Ed25519-sign, verify, and upload the 4 Windows plugin DLLs (`ggml-vulkan.dll`, `pdfium.dll`, `onnxruntime.dll`, `footnote-gguf-runtime-x86_64-pc-windows-msvc.dll`) in one command (`--no-plugins` to opt out).

## 0.22.0 - 2026-12-16

### New

- **SQLite Experiment Ledger & MCP `footnote_pack` (#668)**: added `crates/memory/src/experiment.rs` (`experiments` table, `record_experiment`, `list_experiments`, `compare_experiments`) and `footnote experiment record|list|compare --baseline best --last 5` so multi-worktree missions and benchmark loops preserve structured scientific continuity across compactions, and exposed `footnote_pack` in MCP `tools/list` within the 4,000-byte tool-definition budget.
- **C/C++ build compaction, partial test deltas, and `read_file` slice dedup (#669)**: added `CBuild`/`CTest`/`cargo bench` compaction (`src/run/cbuild.rs`), folding C++ template cascades while keeping primary errors and `file:line:col`; added `footnote output --diff <h1|prev> <h2|last>`; added `fixed / unchanged / new` semantic deltas for repeated test failures; and extended `agy_reread_check_and_record` to deduplicate identical and sub-slice `read_file` ranges with mtime/size invalidation.
- **Prompt cache diagnostics & T3 Code `audit-prefix` (#670)**: added `footnote cache-diagnose [--days N] [--root PATH]` reporting cache hit ratio, consecutive cold writes, mid-session prefix invalidations, tool-schema churn, hot rereads, and post-compaction rebuild cost, and extended `audit-prefix` (`--agent t3-code`) to scan T3 Code's MCP, skills, and rules surfaces.
- **Zero-noise auto-recall & micro-prompt abstention (#671)**: added deterministic `is_micro_prompt()` abstention on `UserPromptSubmit` / `PreInvocation` (skipping noisy recall and skill suggestions on `"ok"`, `"go"`, `"continue"`, etc.) and added `memory.stop_defer_tokens` (default `70,000`) to defer periodic `Stop` save prompts on large context windows while preserving handoffs and fix-commit prompts.

### Security & Maintenance

- **Dependency advisories & CI hardening (`9455a763`)**: patched dependency security advisories, refreshed locked crates, and hardened CI checks.

## 0.21.0 - 2026-12-16

### New

- **Compact architectural orientation over MCP (#657)**: added `footnote_code(op="orientation")` returning a deterministic, `<= 8 KiB` JSON overview in one MCP call — dominant blocks, verified vs. connectivity-heuristic entry points, inter-block dependencies, coupling hotspots, and anchored non-personal decisions, with V1-B compatible absent-graph status.
- **Launcher bounded index preview, confirmation, and preference sync (#656, #653)**: added `footnote code-index --preview <ROOT>` (bounded at 50,000 files / 1,500 ms, honoring `.gitignore` and refusing escaping symlinks), `footnote code-index-offer <status|later|ignore|revoke>`, once-per-session unindexed workspace offers (`p95 < 5 ms`), and the unified `IndexOffer` dialog across Review Inbox and Screens with batch deselection and mid-batch cancel.
- **Launcher symbol identity, Back/Forward history, and safe editor jump (#659)**: preserved full `(project, root, file, line, symbol)` identity across homonyms, labeled ambiguous name-only impact, added `Alt+Left` / `Alt+Right` navigation history, and added shell-free `open_source_location` with clipboard fallback on missing files.
- **Launcher diff impact, dead-code view, and Project Health / Stale Code Anchors (#652, #661)**: exposed `code-impact --diff` and `code-dead` in the Launcher, and added the on-demand `ProjectHealth` panel in Review Inbox separating absent/inaccessible/stale/fresh graphs, disappeared/renamed/modified code anchors, and explicit reversible re-anchoring with undo.
- **Direct-caller impact memories on pre-edit hooks (#660)**: pre-edit impact analysis now surfaces up to 2 depth-1 decisions/fixes anchored on direct callers (`via direct caller`), preserving direct-anchor priority, token budgets, and strict scope isolation.
- **Worktree-aware Code Graph fallback (#667)**: fresh linked git worktrees now fall back to `main_root`'s warm Code Graph DB with zero subprocess spawns (`.git` file + `commondir` parsing) for read-only hook, pack, filter, and MCP lookups.

### Performance

- **Incremental Code Graph refresh speedup (#658)**: added `snapshot_from_stamps` fast path, bulk SQLite preloading with parallel `FileFacts` deserialization, and lazy `GlobalCache::open`, cutting incremental 1-file-edit `p50` by **21.8%** on 2,400-file repos (`362.6 → 283.6 ms`) and **32.0%** on 10,000-file repos (`1330.0 → 904.6 ms`) while reducing SQLite file queries from `O(N)` to `O(changed)`.
- **Lexical filter & anchored recall hot-path optimizations (#654, #655)**: reduced lexical filter setup allocations (`−49%` 1k dense, `−30%` 100k dense, `−91%` 100k negative) and added a single-anchor `prepare_cached` fast path in `crates/memory/src/anchored.rs`.
- **Deduplicated `joined_find()` MCP payload (#663)**: removed the redundant cloned `results` array from `footnote_recall(all=true)`, roughly halving joined search response size.

### Fixes

- **Hook round-trip budget alignment (#662)**: aligned `round_trip_cost_tokens` in `src/hook/budget.rs` from `0.75 * C_ctx` to `0.25 * C_ctx` matching `docs/HOOK-MCP-BUDGET.md`.
- **Safe disk spooling for >8 MiB command outputs (#664)**: replaced the raw stdout fallback above `MAX_STORE_BYTES` with streaming `SpoolFile` persistence, chunk-boundary secret detection, and a bounded head/tail/error summary with a retrievable `h-` handle.
- **Concurrent session & T3 subagent isolation (#665, #666)**: included `conversation_id` in `Binding::key()` (with legacy fallback), scoped handoffs per branch/worktree, made subagent handoff reads non-destructive, and detected T3 Code delegated subagents (`PackMode::Binding`, non-blocking `Stop`).

## 0.20.0 - 2026-12-15

### New

- **ONNX Runtime `ort-dynamic` Cargo feature and signed `onnxruntime` plugin (#649, ADR 0018)**: added opt-in `ort-dynamic` (`ort/load-dynamic`) with verified `<state>/plugins/onnxruntime/` dynamic loading (`no_links` guard, `ORT_DYLIB_PATH` override) and registered `"onnxruntime"` in `src/plugins.rs`, cutting the Windows `footnote.exe` release binary by **`21.50 MiB (−42.99%)`** (`50.02 MiB` → `28.51 MiB`) while keeping default static offline builds unchanged.
- **Optional signed `pdfium` plugin for in-process PDF extraction (#650)**: registered `"pdfium"` in `src/plugins.rs` (`pdfium.dll` / `libpdfium.so` / `libpdfium.dylib` under `<state>/plugins/pdfium/`) and wired verified plugin loading with `no_links` guards into `crates/library/src/pdf.rs`, enabling fast in-process digital PDF extraction without a Python `.venv` or installer bloat.
- **Deterministic routing task difficulty classifier (#263)**: added `crates/fellowship/src/routing_classify.rs` (`TaskShape`, `DetailedClassification`, `classify_text`, `classify_with_shape`, guardrail floors, `blast_radius` escalation) backed by a checked-in 36-prompt labeled set (`crates/fellowship/tests/fixtures/routing_classify_set.json`) scoring `100.00% (36/36)` with zero network or LLM calls.
- **Opt-in bounded routing exploration with budget (#269)**: added `crates/fellowship/src/routing_explore.rs` (`ExploreConfig::default().enabled == false`, total exploration and cost budgets, strict `low_risk && reversible && has_verifiable_signal` gating, never exploring `Reasoning` or guardrail-floored tasks, with automatic escalation back to the incumbent on failure).
- **macOS `metal` Cargo feature and unified-memory GPU selection (#603)**: added `metal` (`llama-cpp-2/metal`) in `Cargo.toml`, `crates/search/Cargo.toml`, and `crates/gguf-runtime/Cargo.toml`, and extended `crates/search/src/device.rs` to select Apple Silicon unified-memory `"Metal"` GPUs within safe working-set bounds while preserving Windows/Linux discrete-Vulkan filtering.

### Operations & Architecture

- **First-install footprint audit and side-download plan (#387, ADR 0017)**: recorded the measured post-`#458` Windows footprint (`62.27 MiB`), built-in vs. side-download decisions for every `>= 1 MB` component, and follow-up plugin roadmap (`#649`, `#650`, `#651`).
- **Hardened Windows local release script (`scripts/release_local.py`)**: honors out-of-tree `CARGO_TARGET_DIR` for `footnote-launcher.exe`, falls back to `%LOCALAPPDATA%\Programs\footnote` for VC++ CRT DLLs, prefers Git Bash over WSL `bash.exe` so `WIKI_REMOTE` propagates cleanly, and sets `CMAKE_BUILD_PARALLEL_LEVEL=1` for optional Windows Vulkan `gguf-runtime` builds.

## 0.19.0 - 2026-12-15

### New

- **JCL step, proc, and DD dataset scanner (#293)**: Footnote Code now indexes mainframe JCL jobs and procs (`.jcl`, `.proc`, `.prc`) via `crates/code/src/ts/jcl.rs`, reading `JOB`, inline and cataloged `PROC`/`PEND`, `EXEC PGM=`, `EXEC [PROC=]`, `DD DSN=`/`DSNAME=`, `//*` comments, and continuations, linking steps to COBOL program/proc nodes and recording `DD` datasets with `DISP=` direction in `io_map` (`P=1.000` / `R=1.000` on CardDemo and cics-genapp).
- **COBOL dead-code reachability analysis and CLI/MCP surface (#294)**: added `crates/code/src/cobol_dead.rs`, `footnote code-dead [--root <PATH>]`, and MCP `footnote_code(op="dead")` following `PERFORM`, `THRU` ranges, `GO TO` / `DEPENDING ON`, sequential fall-through, `EXEC CICS HANDLE ABEND`, `ALTER`, and `DECLARATIVES`, while recognizing JCL `EXEC PGM=` callers and reporting uncalled programs as `"unreferenced in these sources"` rather than dead (`P=1.000` / `R=1.000` on CardDemo and cics-genapp).
- **Opt-in per-session diversity on memory recall (`--per-session <N>`)**: added `--per-session <N>` on `footnote memory-recall` and `per_session` on MCP `footnote_recall` with a 60-candidate internal over-fetch so multi-session recall queries avoid single-session flooding while keeping default recall unchanged.
- **macOS in-process RAM query and Metal GPU detection (#606)**: replaced the `sysctl` subprocess in `src/hardware.rs` with in-process `libc::sysctlbyname("hw.memsize")` and added ARM64-safe Metal GPU detection (`MTLCopyAllDevices`, device name, `recommendedMaxWorkingSetSize`, and `hasUnifiedMemory`) with null-pointer guards for headless hosts.

### Performance

- **Apple Silicon 16 KB SQLite pages and APFS `clonefile(2)` backups (#608)**: new unencrypted SQLite databases on `aarch64-apple-darwin` now default to 16 KB pages matching Apple Silicon's hardware page size, scale `mmap_size` by host RAM (`128 MiB` at `>= 16 GiB`, `256 MiB` at `>= 32 GiB`), and use copy-on-write `clonefile(2)` with `std::fs::copy` fallback for `store::backup`.

### Operations

- **Local Windows release workflow (`scripts/release_local.py`)**: added a stdlib-only local Windows build, Ed25519 signing/verification, and GitLab/GitHub/wiki publishing workflow with `.gitlab-ci.yml` backup (`docs/gitlab-ci.hosted-backup.yml`), POSIX `scripts/publish_wiki.sh` invocation under Git Bash, and automatic detection of per-user `%LOCALAPPDATA%\Programs\Inno Setup 6\ISCC.exe`.

## 0.18.0 - 2026-12-14

### New

- **Agent-directing lint rules and ratcheting baselines (#327)**: added stdlib-only checks (`scripts/agent_lint.py`) wired at the start of `scripts/check.sh` enforcing crate layering, network boundaries, ratcheted Rust safety/parser rules, Python AST rules, and Launcher `no-module-mock`/colocation/token rules (`scripts/lint-baseline.json`).
- **Cost-per-resolved-task routing estimator with opt-in shadow logging (#268)**: added `Estimator` and `pick_with_estimator` in `crates/fellowship/src/routing_estimator.rs` (statistically gated with `MIN_SAMPLES=20`, `MIN_RESOLVED=5`, `MIN_RESOLVE_RATE=0.5`, `SWITCH_MARGIN=0.10`, never lowering safety/review/`Reasoning` floors) plus opt-in shadow telemetry (`FOOTNOTE_ROUTING_ESTIMATOR_SHADOW=1` or `routing.json` `"estimator_shadow": true`) emitting `would_switch_to` in `footnote_route` without changing active Layer 1 picks.
- **Deterministic agent-readiness report (`footnote readiness`) (#334)**: added `footnote readiness [PATH] [--json]` scoring a repository across eight areas and five maturity levels with 40 deterministic binary criteria from repository files, local git metadata, and optional read-only code graph queries (zero model or network calls), citing `file:line` evidence and naming a concrete fix for every failed check.
- **Optional GGUF runtime plugin (#458)**: split `llama.cpp` out of `footnote` into an optional signed `gguf-runtime` plugin (`crates/gguf-runtime` C ABI) loaded on demand from `<state>/plugins/gguf-runtime/` with only the matching host CPU backend (`footnote_gguf` + `ggml-base` + `ggml` + `llama` + 1 host `ggml-cpu-*`), dropping `llama-common.dll` and all startup `llama`/`ggml` imports from `footnote.exe`, shrinking the Windows installer by `2.85 MB` (`-14.9%`), first Windows install by `21.77 MB` (`-25.4%`, `21` → `8` files), and Linux ELF by `4.65 MB` (`-7.9%`), with `scripts/install_local.py --gguf-runtime` for local builds.
- **Plugins screen in the launcher (#388)**: a new Setup screen lists the engine's optional plugins with their status (verified, not installed, update needed, ABI mismatch, blocked or pre-approved by company policy), size, version, ABI, HTTPS source, install path and last verification. Install first shows the engine's own offer (`footnote plugins install <id>`, no download) with the reason, size, source, Ed25519 key id and SHA-256 checks, and downloads only after you confirm. The screen also installs from a local file for offline machines, shows download progress with Cancel, verifies one or all plugins, asks before removing one and offers a worker restart when a worker still holds the file, and lists pending upgrades before they are downloaded. The window's engine allowlist accepts only these `plugins` commands, with plain plugin ids and local file paths.
- **WSL detection for Windows-hosted agents (#353)**: inside WSL, `footnote status` now reports a top-level `wsl` section classifying `claude`, `codex`, and `agy` on the shell `PATH` as `windows`, `linux`, or `missing` (detecting `/mnt/<letter>/` paths and `MZ` executables while treating dangling links as `missing`), `footnote install` / `install --lean` and `scripts/wsl-install.sh` warn when an agent resolves to the Windows program, and `footnote gain --missed` includes a `wsl_note` when `files_scanned == 0` and a Windows agent is detected.

### Performance

- **AArch64 `dotprod` (`vdotq_s32`) int8 scan kernel and macOS Darwin QoS / `hw.perflevel*` sizing (#604, #605)**: added runtime-detected `vdotq_s32` dot-product acceleration on `aarch64` with NEON fallback in `crates/search/src/semantic/quant.rs`, and mapped `Effort::{Low, Medium, High}` to Darwin QoS classes (`QOS_CLASS_BACKGROUND` / `UTILITY` / `USER_INITIATED`) with `hw.perflevel0/1.physicalcpu` bulk-thread sizing on macOS in `src/cores.rs`.
- **Incremental patching for warm parser-only code graphs (#245)**: `footnote code-index` (`index_fast`) now patches tracked parser-only graphs via `sync_patch_locked` using the L1/L2 file-hash facts cache instead of rebuilding from scratch on repeat runs.
- **Linux warm daemon RSS cut by 40% and load/unload creep eliminated (#403)**: on Linux GNU, `serve` and `mcp` now cap glibc malloc arenas to 2 and fix `M_MMAP_THRESHOLD` / `M_TRIM_THRESHOLD` at 128 KiB via `mallopt` before spawning threads, and ONNX encoder/session loads call `malloc_trim(0)` after dropping temporary model and tokenizer buffers. On WSL2 Debian (`bekko-a8m + gte-small`), median warm daemon RSS drops from **511.1 MB → 303.2 MB** (**270.7 MB** `Private_Dirty`, within **9.2 MB** of Windows `INF-35`), 6-cycle load/unload warm and unloaded RSS stay flat (**304.0–304.5 MB** warm and **46.7–47.0 MB** unloaded vs **512.3 → 639.2 MB** and **68.3–136.5 MB** previously), and query latency stays at **5.13 ms** p50.
- **Mini status polls use a narrow daemon-pipe read (#562)**: added `footnote status --memory` returning only `products.memory` without GPU/hardware/models/procs/corpora/code probes, added `["status", "--memory"]` to the resident daemon's window read allowlist (`WINDOW_READS` / `READS` / launcher allowlist) for `Mini.jsx`, and replaced `daemon::connect` in `status::memory` with a non-connecting lock probe (`daemon::is_running`) so status polls no longer open throwaway daemon sessions.
- **`code_search` reads files on several threads (#647)**: the walk stays sequential, files are read and matched in chunks on up to 8 threads, and results are merged in walk order, so the output and the `max_matches` cut-off are byte-identical to the single-thread search.
- **The launcher no longer re-runs a read after an odd daemon reply (#640)**: when the resident engine answered a window read with text that is not JSON, the launcher also spawned the engine for the same command. It now reports the bad reply as an error and spawns only when the daemon gave no answer.
- **Hooks and usage reports stop re-reading the repo and logs (#636)**: a tool-use event reads the repository once and normalizes the event once instead of up to three and two times, `footnote gain` parses each ledger row once without copying every log line first, and a routing-decision lookup skips lines that do not hold the id instead of parsing every line of the log.
- **Wrapped command output is scanned for secrets in one pass (#635)**: the 14 secret patterns now run as one regex set over the output instead of 14 separate scans, error links in test output query the code graph by its indexed path (one prepared statement, repeated `file:line` looked up once), and test output is cleaned in one buffer instead of one copy per line. Detection is unchanged.
- **Recall and saves search an index instead of reading every memory (#475)**: a new `memory_scope_norm` index covers the normalized scope expression that every scope filter uses, so recall's candidate and date queries and the near-duplicate check on save now search the index rather than scanning all memories. Writable opens build the index once. Read-only opens of an older file still work and give the same results, just without the speedup.
- **Applying a code refactor syncs the graph instead of rebuilding it (#637)**: after a rename or move, the code graph is patched for the touched files rather than indexed in full (which could run the compiler indexer), and the high-stakes check no longer repeats its path and hunk normalization for every rule.
- **Repeat searches stop re-reading and hashing unchanged hit files (#638)**: a hit's freshness (current, stale) is remembered for the process while the file's length and modified time stay the same, so up to 20 source files of 16 MiB no longer get read and SHA-256 hashed on every search. Files modified in the last 3 seconds are always re-checked. The usage counters now serialize the hit list once.

### Fixed

- **Zeroized recovery-key QR encoder buffers (#318)**: replaced the third-party `qrcode` crate with a minimal fixed-size in-repo QR encoder (`crates/memory/src/recovery_qr.rs`, ADR 0016) whose `Scratch` struct wipes every key-derived buffer on drop.
- **Interrupted folder index scans are now flagged until a clean rescan (#586)**: if a folder index scan fails or is interrupted after committing earlier batches, the unfinished folder is flagged in `footnote stats`, `footnote corpora`, and `footnote status` until a clean rescan completes, and the recovery scan reports that the previous scan was incomplete.
- **A bad admin policy edit can no longer be masked by an older good one (#648)**: when the company policy (or a settings file) failed to parse, the last valid copy stayed cached, and a later check that saw the same size and modified time served that older rule instead of the error. A failed read now drops the cached entry, so the policy fails closed.
- **`footnote update` removes old `.rolled-back-*` binaries (#625)**: each update-then-rollback cycle left a full-size copy of the rolled-back binary beside the install. The update's cleanup step now deletes them too (the newest `.replaced-*` copy, which `rollback` uses, and the running binary are untouched; a file still in use stays until the next update).
- **A second update in the same second keeps the rollback copy (#624)**: the set-aside copy of the old binary was named with one-second resolution and Windows overwrote an existing one, so two quick `footnote update` runs lost the earlier version. The name now gains `-001`, `-002`, ... when it is already taken, so no copy is ever overwritten; `rollback` uses the same naming for the binary it sets aside.
- **Update check compares versions with padding and ignores build metadata (#626)**: `1.2` and `1.2.0` now count as the same version, so a `v1.2.0` release is no longer offered over an installed `1.2`, and a `+build` suffix is ignored instead of being read as part of the pre-release.
- **A failed update check no longer hides a downloaded update (#632)**: when an update was downloading, ready or installing and the six-hour background check failed (offline, say), the "restart to update" button turned into a check error. The check now leaves those states alone, as a successful check already did.
- **The Codex button no longer sends "codex" as the first prompt (#631)**: the launcher passed the window title to `start` unquoted, so Windows ran `Codex` as the program with `codex` as its argument. The title is now quoted and Codex opens with an empty prompt.
- **Memory merge can keep one source's own wording (#629)**: merging with the exact text of one of the merged memories now folds the others into it, with the union of tags and code anchors, instead of stopping with "already exists".
- **Memory rejects dates that do not exist (#630)**: `observed_at` values such as `2026-02-31` are refused instead of being stored and read back as another day.
- **Concurrent `corpora index` runs and searches keep each other's entries (#623)**: `.roots.json` and the searched-corpora list are now re-read and rewritten under a lock and written atomically, so two runs no longer drop each other's folder (which built a duplicate database) or hits, and a failed write is reported.
- **A killed `docs crawl --force` no longer loses the old pages (#622)**: the crawl marks an unfinished swap before it moves pages, and the next crawl puts `pages.old` back instead of deleting it, so `docs refresh` keeps comparing against the pages behind the live database.
- **`footnote jobs` removes the cancel marker of an expired job (#628)**: when a job was cancelled and its process was killed before it cleaned up, its `<id>.cancel` file stayed in `jobs/` after the record was removed. Listing now removes the marker together with the record, and only for a job that is not running.
- **A status check no longer makes a code query skip its sync (#627)**: asking whether a graph is updating took the graph lock for an instant, so a query that synced in that instant read "another sync is running", skipped, and answered on a stale graph though nothing was syncing. A query's sync now retries the lock a few times, 5 ms apart, before it gives up.
- **Code refactoring covers dynamic imports in a moved file and re-exports in renames (#620)**: moving a JS/TS file to another folder now rewrites the plain string in its own `import("./x")` / `require("./x")` calls, and reports a `dynamic_import` conflict when the argument is a variable or template, so a move no longer leaves a broken lazy import. Renaming a symbol now updates `export { foo } from "./a"` to `export { newName as foo } from "./a"` (the barrel keeps its public name) and `export { foo as bar } from "./a"` to `export { newName as bar } from "./a"`; `export * from "./a"` needs no edit.
- **Isolated `rust-analyzer scip` Cargo artifacts (#616)**: when indexing a clean or lockfile-free Rust crate via `rust-analyzer scip`, redirect missing `CARGO_TARGET_DIR` and `CARGO_RESOLVER_LOCKFILE_PATH` into a temporary directory cleaned on drop (with a symlink-safe RAII fallback cleanup guard for `Cargo.lock`), preserving any pre-existing `target/` cache, `Cargo.lock`, or caller-supplied environment variables.
- **Shared JS/TS import resolver and re-export/dynamic-import coverage in code refactoring (#523)**: unified path joining, extension handling, and relative import resolution in `crates/code/src/ts.rs` (`resolve_relative_js_import`, `normalize_repo_path`, `JS_EXTENSIONS`) and replaced five separate AST walkers in `crates/code/src/refactor.rs` with one `TreeCursor` helper (`js_import_sources`), so moving, renaming, or dissolving a TypeScript file now rewrites `.js`-extension specifiers (preserving `.js`) and `export ... from` re-exports, and flags static `import()` / `require()` references as `dynamic_import` conflicts instead of silently breaking builds.

## 0.17.0 - 2026-12-08

### Performance

- **Faster `scripts/check.sh` pre-push gate without coverage loss (#598)**: consolidated `53` standalone root integration test binaries into `6` cohesive suites (`cli_suite`, `docs_suite`, `memory_suite`, `search_suite`, `code_suite`, `lean_suite`, keeping referenced binaries standalone), added `[profile.dev.package."*"]` (`opt-level = 2`, `debug = 0`) and `[profile.release-check]` (`lto = false`, `codegen-units = 16`, `strip = false`, keeping `[profile.release]`/`[profile.dist]` LTO intact with `FOOTNOTE_CHECK_RELEASE=1` opt-in), enabled parallel test execution via `.cargo/nextest.toml` with automatic `cargo test` fallback, filtered the `--features encryption` `footnote-search` run to encryption tests only, overlapped Node/Vitest/site/Launcher checks with root Rust tests, and fixed `5` unisolated or unbatched test cases (`tests/lean_suite/lean_log.rs`, `tests/docs_suite/docs_embed.rs`, `crates/memory/src/sweep/tests.rs`, `crates/memory/src/tests.rs`, `tests/search_suite/fr_en_eval.rs`), cutting incremental code-edit `scripts/check.sh` runtime from `6m58s` to `1m46s` (`-74.5%`).
- **Daemon-warm `CodeGraphPool`, coalescing background `code-sync`, and hook impact RPC (#597)**: factored `lookup_with_stats_in`, `graph_read_in`, `outline_bounded_in`, and `outline_batch_entries_in` in `crates/code/src/read.rs` & `lib.rs`, added a Windows-safe `CodeGraphPool` (`8`-slot LRU with `DbStamp` checks, `400 ms` idle reaper below `replace_db`'s `2 s` retry budget, and `updating(db)` eviction) and `300 ms` coalescing `SyncQueue` in `src/code_pool.rs`, routed MCP `code` reads and two new `known_project`-/`no_links`-guarded internal daemon RPCs (`footnote_edit_impact`, `footnote_code_sync_queue`) through the warm pool, and updated `PreToolUse` / `PostToolUse` hooks to call the running daemon with bounded `250 ms` fallback to local CLI/reader paths.
- **Runtime workspace layout cue and validated Python `src/` import hint (#596)**: added `no_links`-guarded workspace detection in `src/hook/workspace.rs` emitting `layout:` cues on `SessionStart` (`py: src/ (PYTHONPATH=src)`, `rust: workspace`, `go: workspace`), and added `python_src_import_hint` in `src/run.rs` to append a one-line `PYTHONPATH=src` rerun hint on failing runs when a `ModuleNotFoundError`'s top-level module exists safely under `cwd/src/`.
- **Step-1 MCP schema & `SessionStart` prefix diet and Antigravity `update_steps` guidance (#595)**: compressed verbose property/tool descriptions in `tool_definitions()` (`src/mcp.rs`, tightening `TOOLS_LIST_MAX_BYTES` from `5,000` to `4,000` bytes with zero schema-contract loss), shortened the `SessionStart` `Code Graph` parenthetical in `src/hook/workspace.rs`, and tightened Antigravity `agy_note` in `src/hook/budget.rs` to skip `update_steps` on `<= 3`-step edits and never spend solo turns on `update_steps`.
- **Inline caller snippets on `footnote_code(op="symbol")` (#594)**: attached up to `3` guarded 2-line-context call-site snippets (`<= 2,400` UTF-8 bytes, prioritizing cross-file callers and skipping stale or `.footnoteignore`d/symlinked files) automatically on unambiguous `body=true` symbol lookups, added explicit `callers` bool overrides (`true`/`false`, off by default in array batches), and stripped inline caller snippets before primary symbol bodies when clamping MCP payloads.
- **Cross-worktree shared parser facts L2 cache (#593)**: added a best-effort content-addressed `shared.facts-cache` SQLite store in `crates/code/src/sync.rs` beside `<graph>.db` (keyed by `(lang, sha, fp)` and Rust closure-macro SHA, `no_links`-guarded, WAL mode with `200 ms` read / `500 ms` write busy timeouts, `FACTS_VERSION` reset, `25k`/`5k` LRU eviction, COBOL excluded via `lang_cache_key`, L1 promotion on hit without rewriting L2, and `FOOTNOTE_CODE_NO_GLOBAL_CACHE=1` opt-out) so fresh worktree and clone `code-index` / `code-sync` runs reuse parsed `FileFacts` without re-running tree-sitter.
- **Deduplicated `PreToolUse` hook matchers, single-open `edit_file` impact checks, and edit `code-sync` debouncing (#592)**: dropped redundant `run_command` and edit-tool matchers from `footnote-lean` on Antigravity whenever `footnote-memory` is installed (and restored them when `footnote-memory` is uninstalled), shared one read-only code-graph connection across `edit_impact_in` and `file_dependents_in` plus one guarded file read with JIT doc hints, deferred `SharedDeliverySync` on no-match edits, and debounced parallel `PostToolUse` edit-tool `code-sync` spawns within `EDIT_SYNC_DEBOUNCE_MS` (`1.5 s`) or active sync locks.
- **Two-speed `code-index` with detached background precise upgrade**: made default `footnote code-index` build or patch the fast tree-sitter graph synchronously (`~0.1 s` via `index_fast`) and run SCIP indexers (`scip-python`, `scip-typescript`, `rust-analyzer`) in a detached lock-free `code-index --precise-upgrade` process (`upgrade_precise`), preserving concurrent edits as `reparsed`, keeping synchronous compiler builds under `--deep`, and preserving warm `compiler` origin on repeat runs.
- **Lean throughput, batch-read, and test-summary ergonomics (`LEAN-34`)**: added a bounded 2-level `tree:` layout to `SessionStart` workspace orientation (`src/hook/workspace.rs`, respecting `.footnoteignore` and `<= 640 B`), grouped passing suite counts in `filter_test_runner_with_exit` partial-failure summaries (`src/run.rs`), raised `DEFAULT_OUTLINE_FIRST_LINES` to `250`, compacted `file_slice` metadata to `outline`, supported guarded unindexed slices and batch reads (`12 KB` budget with hoisted `graph` block) in `crates/code/src/read.rs` and `src/mcp.rs`, overlapped `ts::index_with` with the compiler SCIP indexer in `crates/code/src/lib.rs`, and refined Lean B `SessionStart` routing (`<= 4` parallel small reads, non-short-circuiting `;` verification, Antigravity `toolSummary` / `update_steps` hygiene).
- **Skip & debounce shell `PostToolUse` code-sync spawns (#535)**: added a fail-closed `is_read_only_shell_command` check in `src/run.rs` so strictly read-only shell commands (`ls`, `cat`, `rg`, `git status`/`diff`, `footnote run -- ...` wrappers, read-only PowerShell cmdlets) keep the `.fresh` graph marker and skip spawning `footnote code-sync --queued`, while bursts of mutating shell commands clear `.fresh` and debounce redundant spawns within `SHELL_SYNC_DEBOUNCE_MS` (`3 s`) without delaying edit-tool syncs.
- **Lean mode cost & output reductions** (`LEAN-27`–`LEAN-30`): added water-fill `<= 8.4 KB` budgets and Markdown heading outlines to `footnote_code`, pure-Rust git branch cues on `SessionStart`, mixed `regex`/`glob:`/`git:` batch search, `<= 1.8 KB` `PreToolUse:Read` deny caps, ANSI/unittest output compaction in `footnote run`, eager `footnote_code` + `footnote_recall` registration on Antigravity, and `"lite"` as the default `memory.lean_prose` tier (`memory.lean_rules` remains opt-in `false`).

### Fixed

- **Bounded core reads & symlink-refusing append sinks (#467)**: bounded line and key reads in `audit`, `routing`, `metrics`, and `state` (`64 KiB` / bounded limits) and refused symlinks/junctions when opening append sinks.
- **HTTP download size caps (#561)**: enforced download size limits across model, binary updater, and GPU package downloaders.
- **Strict MCP skill-edit taint tracking (#573)**: stopped falling back to `last_session` in `resolve_skill_provenance` so MCP skill edits keep accurate untrusted-session attribution.
- **Approved-host enforcement in auto docs sync (#533)**: resolved and displayed documentation hosts before approval in `footnote docs auto`, gated registry and crawl requests on approved hosts, and kept disabled/declined previews offline.
- **Atomic refactor apply & non-fatal re-index (#515)**: replaced refactor-edited source files atomically via sibling temp files (`flush` + `sync_all` + Windows retry) and returned `ApplyReport` with `reindexed: false` and a warning when post-apply re-indexing fails.
- **Atomic live agent skill swaps (#571)**: swapped live skill folders through staged sibling directories guarded by `footnote_core::no_links` with backup rollback, Windows rename retries, metadata write ordering, and shared-lock synchronization in `serving`.
- **Symbol-preserving dedup keys in `memory clean` (#557)**: retained symbols in deterministic duplicate keys so distinct symbol-bearing memories are not collapsed.
- **Leading blank lines in `slice_guarded_text` (#505)**: tracked emitted line counts directly so leading blank lines are preserved across normal and byte-capped slices.
- **Tantivy invalidation on memory rescope (#481)**: marked and invalidated cached Tantivy indexes when rescoping memories so updated scope headings appear immediately.
- **Per-user `git` resolution from home or drive root (#465)**: allowed nested tool folders under `USERPROFILE`/`HOME` or drive roots when resolving `git` without exposing top-level checkout files.
- **Quick Palette global shortcut diagnostics in Launcher (#570)**: stored startup hotkey registration and `config get` errors with retry, reported rollback failures, and surfaced `enabled && !registered` and error status warnings in Launcher Options.
- **Unterminated valid audit tail normalization (#583)**: ensured a non-empty audit log whose valid final JSON line lacks a trailing newline gets terminated cleanly before the next append.
- **Isolated worktree corpus registration in tests (#601)**: allowed transient-state test runs inside `.t3/worktrees` to register temporary corpora while keeping persistent user `corpora.json` clean.
- **Installer symlink, permission, and Windows retry safety (#558)**: updated `backup` and `replace_atomically` in `src/install.rs` to resolve symlinked agent configs via `resolve_write_target`, write temp files beside the real target while preserving file permissions (and creating missing `.claude.json` and backups privately as `0600` / protected user ACL), and persist via `crate::atomic::persist_temp` with transient Windows sharing-violation retries.
- **Secret-safe, ignore-aware, and streaming `read_cap` (#549)**: stopped embedding first/last file content lines in `PreToolUse` `read_cap` deny reasons (reporting only file size, line count, and slice/search guidance), skipped paths ignored by `.git/`, `.footnoteignore`, `.ignore`, `.gitignore`, or `.git/info/exclude` (including symlink targets) and files whose sampled edges trip `contains_secrets`, and replaced full-file transcript buffering in `user_named` with a streaming `64 KiB` reader capped at `2 MiB` per JSONL line.
- **Lossy UTF-8 grep, unreadable-file counts, and symlink root errors (#545)**: switched `footnote grep` from `sinks::UTF8` to `sinks::Lossy` (keeping `NUL`-byte binary skipping intact) so invalid-UTF-8 bytes never truncate downstream matches in a file, counted and surfaced per-file read/walk errors in both text and JSON (`"errors"`) output, and returned explicit `no_links` errors instead of silent empty results on disallowed symlink/junction search roots.
- **Spaced `2>` redirect target skipping & cross-harness edit telemetry (#591)**: skipped unquoted `"2>"`/`"2>>"` target tokens in `part_rewrite_point` (keeping quoted `"2>"` search patterns intact so spaced `2> err.txt` rewrites still detect pathless `rg`), normalized `Edit`, `MultiEdit`, `Write`, and `apply_patch` to lowercase in `log_hook_decision`, tightened `src/install.rs` matcher checks to exact `|`-delimited tokens, and expanded `is_edit_tool` test coverage across all 11 canonical edit tools.
- **Unified edit-tool matchers & telemetry (#590)**: consolidated Antigravity and Claude edit-tool names (`AGY_EDIT_TOOLS`, `CLAUDE_EDIT_TOOLS`, `is_known_edit_tool`, `join_tool_matcher`) across `src/run.rs`, `src/hook/pre_tool.rs`, `src/install.rs`, `tests/lean_agy.rs`, and `docs/AGY-HOOKS.md`, and updated `log_hook_decision` so `write_to_file`, `sed_file`, `multi_edit`, `replace_file_content`, and `multi_replace_file_content` log under their own names instead of `"other"`.
- **Pathless `rg` hook rewrite (#589)**: append an explicit `.` operand when wrapping bare workspace `rg` invocations (when `stdin` is not redirected or piped, no explicit path is present, and no informational or `--in` mode is active) so non-TTY harnesses do not default `rg` to reading empty `stdin`.
- Scope Python `TestRunner` detection to module/script basenames (`test_*.py`, `*_test.py`, `check_*.py`, `pytest`, `unittest`), preserve non-zero `filter_test_runner` failure diagnostics when `kept` is empty, align `write_to_file`/`sed_file` matchers across `is_edit_tool` and Antigravity hooks, and guard `manifest_scripts` with `footnote_core::no_links` (#588).
- Tighten `footnote_code` batch byte-cap accounting (`outline`, `read`, `symbol`, `impact`, `search`), nested `symbols[*].body` trimming, and `format_outline_symbols` single-entry caps so pathological payloads stay strictly within their byte budgets (#587).
- **Antigravity hook wire format & check-script compaction**: updated `PreToolUse` on Antigravity to return `{"decision": "allow", "reason": ...}` instead of invalid `injectSteps` (preventing `proto: unknown field "injectSteps"` crashes on `edit_file`) and skipped unsupported `PostToolUse` context injections while preserving untrusted-source tracking and `code_sync_after_tool`; added `write_to_file`/`sed_file` edit tracking and compacted exit-0 JSON-info check scripts (`check_lint.py`, `check_schema.py`, `check_types.py`) in `footnote run`.

- Commit and push now: the unattended agent can no longer push to an arbitrary remote or write files from text inside the diff. Claude Code gets only exact local git commands (no `push`, `remote`, `--output=`), Codex runs without network, and Footnote pushes the current branch to its configured upstream itself after the commit (#548).
- Stop a docs crawl when `robots.txt` cannot be read (429, 5xx, timeout) instead of crawling without its rules; a missing file (404) still allows the crawl (#491).
- Ignore empty directory environment variables so Footnote falls back to the configured state and scratch locations (#411).
- Move memories when a project name uses different casing or the records still use the legacy global scope (#432).
- Preserve document tracking when its settings cannot be read, and remove incompatible embeddings before publishing an installed bundle (#447).
- Refresh cached keyword search results when a corpus database is replaced, and retry opening its index if an update is in progress (#421).
- Preserve added and deleted lines when replaying Git patches through stdin, and shorten ripgrep context prefixes while keeping match lines and context text intact (#455).
- Stop installer upgrades from leaving a full set of `.replaced-*` copies of the engine, launcher and DLLs behind: each upgrade deletes the copies the previous one left, and only the newest `footnote.exe` copy stays for `footnote rollback` (#556).

## 0.16.0 - 2026-12-03

This release includes the changes prepared for v0.15.0, whose build failed before publication. If you are updating from v0.14.0 on Windows, the GitHub mirror supplies the installer and later updates come from GitLab.

- **More readable command output.** `footnote run` compacts tables, configuration files and nested JSON while preserving failure rows. Indexed files can switch to an outline from 200 lines and 6 KiB (#404, #405).
- **Working Linux builds and Windows installers.** The Linux release builds compile again. The Windows engine starts without DirectML installed, and the installer packages the required Visual C++ runtimes.
- **Safer local state and memory.** Footnote enforces private file permissions on Windows, rejects malformed policy files, and checks encrypted storage settings before opening them. Memory repair preserves supersession history and scopes global recall signals to global entries.
- **More reliable document indexing.** Word text nested inside other document elements is retained, and PowerPoint slides follow the presentation's declared order. Archive and spreadsheet size checks bound work on unusually large inputs.

- **COBOL & C code graphs, plus sharper JS/Python/Rust indexing.** Indexes COBOL (`PERFORM`, `GO TO`, `CALL`, `COPY`, `EXEC CICS`/`SQL`, dynamic literal calls) and C (`COD-18`), lifts TS/Python/Rust parser recall by +0.36 (`COD-24`), and warns on high-stakes diffs with auto-fresh `code-sync`.
- **Multilingual memory gating & model-calibrated cosine floors.** Extends non-English query gating to non-Latin scripts and DE/ES/PT (`+0.1759` `nDCG@10`), keeps FR->EN gains (`0.6627`), and adds `"cos_floor": "auto"` so `jina-v5-nano` uses calibrated thresholds (`0.48`/`0.52`) instead of `0.65`.
- **Smarter memory lifecycle & slice reminders.** Automatically expires stale handoffs (`48h`) and session notes (`14d`), adds `footnote memory health`, surfaces recurring-fix guardrails, and reminds agents once per session past 400 uncommitted diff lines.
- **Lower daemon RAM & faster multi-corpus searches.** Agents auto-start and share one daemon (3 sessions cut from ~838 MB to ~326 MB), glibc Linux releases unloaded arenas (`-72.7%` RSS), `footnote status` lists per-role process RAM, and warm search/crawling run faster.
- **Shadow model routing & outcome capture.** Adds provider/ladder routing, `footnote_route` advisory decisions in `routing.jsonl`, and billed-cost outcome logging (`tests_green`/`build_green` signals) without forcing model overrides.
- **GitLab home, release-gated user wiki & Windows hardening.** Moves project links and updates to GitLab (`v0.14` upgrades bridge smoothly from GitHub), ships a 10-page user wiki, hardens audit HMACs and Windows/file safety, and splits hook modules with React component tests.

### Detailed changes prepared for v0.15.0

<details>
<summary>Full changelog</summary>

### New

- **Multilingual non-Latin & DE/ES/PT query gate** (#401): extended `is_non_english_query` in `crates/search/src/semantic.rs` to CJK/Kana, Hangul, Cyrillic, Arabic, Hebrew, Armenian, Indic, Thai/Lao, Myanmar/Georgian, Ethiopic, and Khmer plus vetted DE/ES/PT stopwords (`nDCG@10` `0.5221 -> 0.6979`, `+0.1759`, `0.0000` English delta on `SciFact` EN, `LongMemEval-S`, and `memory-hook-prompts`).
- **Model-aware cosine floor calibration** (#402): added `"cos_floor": "auto"` (`calibrated_cos_floor`) and `calibrated_skill_gate` (`src/models.rs`, `src/hook/`, `src/skills.rs`) so opt-in `jina-v5-nano` calibrates at `0.48` memory (`0.9250` `gated_any@5`, `80.0%` abstention) and `0.52` skill routing (`94.4%` right / `0.0%` plain false triggers on `LEAN-18`) while keeping `bekko-a8m + gte-small` bit-identical (`0.65`).
- **Session diff-slice closing cue** (#330): added configurable `memory.diff_slice_lines` (default `400`, ignoring lockfiles and generated files, `0` disables) emitting one non-blocking check/commit reminder per session inside the hook byte budget.
- **Task-aware model routing shadow tool & outcome capture** (#262–#267): added `footnote-fellowship`, `routing.json` provider ladders, `footnote_route` MCP tool logging `routing.jsonl` decisions, and `footnote_route_outcome` recording billed cost and trust-ordered `"resolved"` signals (`tests_green` / `build_green` > `no_reprompt` / `no_escalation`, `low_confidence` without test/build signals).
- **COBOL & C indexing in Footnote Code** (#289, #290, #291, #292, #297): added C call-edge indexing (`COD-18`: `lua` `0.97/0.98`, `zlib` `0.89/0.89`, `curl` `0.97/0.84`) and full COBOL coverage (`PERFORM`/`GO TO`/`CALL`, `COPY`/`EXEC SQL INCLUDE`, `EXEC CICS`/`EXEC SQL` I/O, and intra-program dynamic literal propagation).
- **Pre-edit impact radius, high-stakes diff warnings & incremental freshness** (#408–#419): added TS/Python/Rust parser upgrades (`0.872/0.405/0.551 -> 0.925/0.764/0.836` mean P/R/F1, `COD-24`), automatic `code-sync`, and high-stakes edit flags in `code-impact --diff`.
- **Automatic handoff/session expiry & `footnote memory health`** (#312): retires stale handoffs (`48h`, `memory.handoff_ttl_hours`) and session notes (`14d`, `memory.session_ttl_days`), checks health daily and on daemon start, and adds Launcher **Memory** controls.
- **Recurring-fix guardrails & outcome tracking** (#326, #332): surfaces fix memories as recurring guardrails across hooks and adds `footnote memory-recurrences`.
- **Process-level RAM breakdown in `footnote status`** (#376): lists every running Footnote process by role (tray, launcher, daemon, MCP, indexer, hook) and memory usage.
- **User wiki & release verification** (#343, #354): added the 10-page `docs/wiki/` suite, `scripts/publish_wiki.sh`, tokenless `wiki:verify`, and `launcher.update_check` opt-out (`#346`).
- **Workspace lint, Launcher JS & React component gates** (#319, #325, #400): enforced strict Rust Clippy lints across all feature sets, added `scripts/lint_launcher.mjs`, added Vitest + Testing Library tests in `apps/launcher/src/Skills.test.jsx`, and extended `scripts/ram_bench.py` with Linux `/proc` metrics and binary provenance.

### Changed

- **Query-language-aware dense hybrid weighting** (#398, `MEM-35`): gated out English-only `gte-small` on non-English queries (`fr_cross_lingual_en_mem` `nDCG@10` `0.5026 -> 0.6627`, overall `0.8493 -> 0.8874`, `0.0000` English delta) while preserving unweighted cross-model `dense_cosine` means.
- **Hook architecture split & calibrated shadow backlog tiers** (#272, #385): split 13,750-line `src/hook.rs` into 14 focused modules (`src/hook/`, max 1,790 lines) and calibrated shadow difficulty tiers in `scripts/backlog_rank.py`.
- **Documentation & benchmarks sync** (#393, #394, #399, #373, #374): synced `BENCHMARKS.md`, `HOW-TO.md`, and `docs/HOOK-MCP-BUDGET.md` (`L1`/`L2` 24/26 wins, `CODE-MODE` `ADR 0015` rejection of scripted chains, `write-plainly` / `prose-lint` rules, `review-ui-quality` contact sheets).

### Performance

- **Shared daemon auto-start across MCP sessions** (#391): MCP front-ends now start and share one resident daemon instead of loading private ~265 MB model copies (~326 MB vs ~838 MB for three sessions) and prevent duplicate daemon socket hijacks on Linux.
- **Linux glibc idle arena trimming** (#397): calls `malloc_trim(0)` on idle model unload (`WSL2 Debian` unloaded daemon `VmRSS` `245.8 MB -> 67.2 MB`, `Private_Dirty` `232.06 MB -> 53.89 MB`, `-72.66%`).
- **Faster search, warm find, crawling, MCP & process checks** (#321, #392, #395, #396): added single-flight query encoding, warm multi-corpus `footnote find` model-identity caching, persistent crawl workers with URL bitflags, single-write MCP serialization, native Unix `libc::kill(pid, 0)` job checks, and in-process window reads.

### Fixed

- **CLI default DB & project indexing** (#370, #396): `footnote memory-recall` and `footnote memory-pack` resolve the default memory DB without `--db`, and the Launcher indexes missing Library/Code graphs on demand (`#425`/`#426`).
- **GitLab migration & update bridge** (#304, #305): pointed updater/links at `gitlab.com/johanproust/footnote` while publishing the Windows installer on the GitHub mirror so `v0.14.0` installs can move to `v0.16.0` and future updates check GitLab.
- **Security, filesystem & platform hardening**: added v2 full-entry HMAC audit chains, Windows System32/absolute-path tool resolution, junction/symlink rejection across settings and refactors, crawler special-IP SSRF blocking, bounded GGUF headers / sparse Office sheets / zstd session reads, pinned model SHA-256 verification, and 70+ targeted bug fixes across hooks, search, indexer, and launcher.

### Removed

- Removed a retired agent host from the supported hosts list.

</details>

## 0.14.0 - 2026-11-27

**v0.14.0** · 11 PRs since v0.13.0

- **Reliable Quick Palette & shortcut.** Tray clicks and the global/in-app shortcut open Quick Palette immediately without focus-loss dismissal (#250, PR #252).
- **Cleaner polyglot Code Map.** Honors `.footnoteignore`, hides `skills/*` folders, and adds a Split/Unified language swimlane toggle (#248, #251, PRs #249, #253).
- **IHM-organized Launcher & Review Inbox.** Groups views around Project & Map, unified Review Inbox, Telemetry & ROI, and compact Setup (#150, PR #244).
- **Atomic code refactors & skill holds.** Adds `code-refactor` rename/move/dissolve with rollback, plus diffed holds on tainted skill edits (#53, #58, PRs #246, #247).
- **Faster Windows IPC & slimmer deps.** Cuts `icacls`, Stop `git config`, and eager audit waits; adds pipe retry and drops 6 crates (#151, #254–#257, PRs #266–#269).

### Plus faster Windows IPC, hardened daemon sessions, and 6 fewer third-party crates.

<details>
<summary>Full changelog</summary>

### New

- **IHM Launcher navigation & unified Review Inbox** (#150, PR #244): reorganizes the desktop navigation around **Project & Map**, a unified **Review Inbox** (`#/inbox`) combining memory and skill reviews, **Telemetry & ROI**, and **Setup**.
- **Polyglot Code Architecture Map Split/Unified toggle** (#248, PR #249): adds a persistent **Split languages | Unified** toggle in `CodeMap` defaulting to per-language swimlanes on polyglot repositories.
- **Atomic Code refactor planner & CLI executor** (#53, PR #246): adds `footnote code-refactor` (`rename`, `move`, `dissolve` with SHA-256 preconditions and rollback) in `crates/code` plus read-only `footnote_code(op="refactor")` planning over MCP.

### Performance

- **Native Win32 state ACLs & `write_private` fast-path** (#254, PR #266): replaces `icacls.exe` spawns in `SessionStart`/`fix_private_dir` with native Win32 Security/SDDL APIs (`CreateDirectoryW`, `GetNamedSecurityInfoW`, `SetNamedSecurityInfoW`) and skips temp-file `sync_all`/`hard_link` when secret files already exist.
- **Lazy proxy `Audit::open` & cached append handle** (#255, PR #267): defers `Audit::verify` until in-process fallback in `Action::Mcp` and reuses an open append handle with RAII file unlock and cached `(seq, prev, known_len)` in `crates/core/src/audit.rs`.
- **In-process Stop git filter check, handshake timeout & pipe busy retry** (#256, PR #268): uses `hook::check_repo` upfront in `git_status_with` to skip `git config --show-scope` spawns, bounds pre-auth daemon handshake reads to 1 s (`PeekNamedPipe`/`set_recv_timeout`), and retries Windows `ERROR_PIPE_BUSY` with `WaitNamedPipeW`.
- **In-tree RFC 9309 `robots.txt` parser & dependency audit** (#151, #257, PR #245, PR #269): records measured Windows IPC/storage benchmarks in ADR 0012 and replaces `texting_robots` with a zero-backtracking in-tree parser, removing 6 crates and 3 duplicate version splits (`bstr`, `regex-automata`, `thiserror`).

### Fixed

- **Quick Palette reveal from tray and shortcut** (#250, PR #252): switches tray/global-shortcut palette reveal to synchronous `finish_palette_show` with foreground focus activation, guards zero-size DWM rounding, extends the blur-dismiss grace period (`500 ms`), and wires in-app `Ctrl+Shift+Space`.
- **Code Map `.footnoteignore` enforcement & hidden `skills/*`** (#251, PR #253): applies `.footnoteignore` consistently across `footnote_code::map()` and SCIP `index()`, and marks `skills`/`agent-skills` directories as quiet aside areas in Launcher `CodeMap`.
- **Untrusted-content skill-edit review holds** (#58, PR #247): tracks session taint across web, downloader, and external MCP tool usage and holds any subsequent skill edits as pending with unified diffs in `Review Inbox`.

</details>

## 0.13.0 - 2026-11-27

**v0.13.0** · 36 PRs since v0.12.0

- **Faster search, indexing & hooks.** Fast-field Tantivy, SIMD scan, SQLite WAL, parallel doc crawls, and cached MCP cut latency across search and hooks.
- **Snappier Launcher & smaller bundle.** Code-split views, stale-while-revalidate caching, fewer polls, trimmed fonts, and faster Tauri startup.
- **Smarter hooks, Code Graph & auto-docs.** Turn-wide hook budgets, SessionStart Code Graph and doc hints, MCP diff impact, and polyglot code maps.
- **Single-step WSL & Docker setups.** Run Windows agents via WSL (breaking) or Docker from one .env, with rustls TLS across all HTTP clients.
- **Hardened security & storage.** Blocks SSRF, symlink escapes, and oversized Office payloads; auto-recovers bricked Tantivy indexes and checks model SHA-256.
- **Cleaner memory & Windows upgrades.** Fixes memory scope leaks, frame IDs, and handoff TTLs; fixes Windows folder open and puts the installer first.

### Plus 45 bug fixes and performance improvements.

<details>
<summary>Full changelog</summary>

### Breaking changes

- **WSL agent bridge rewritten around the Linux release** (#170): `scripts/wsl-agents.ps1` now installs Footnote in WSL and registers Claude Code, Codex, and Antigravity on Windows in one step; removes `scripts/wsl-codebase.sh`, `scripts/wsl-agents.sh`, the systemd unit, and the `~/.profile` block (keep repos in WSL and open them through `\\wsl.localhost`).

### New

- **Single-`.env` Docker setup** (#169): install from one `.env`, fetch models on `up`, and filter target agents.
- **Turn-wide hook context budget** (#181): enforces context budgets consistently across host-turn hook events.
- **SessionStart Code Graph & Library hints, JIT auto-docs, and MCP diff impact** (#156, #158, #162): surfaces Code Graph and Library doc cues at `SessionStart`, hardens auto-docs ingest with JIT doc hints, and exposes diff impact plus related read context over MCP.
- **Polyglot Code Graph & language-native impact benchmark** (#157, #163): groups symbols by language with cross-language bridges and records language-native impact tool benchmarks (ADR 0011).
- **Library `corpora_dir` policy, async folder indexing & URL slug search** (#142, #155): adds managed `corpora_dir` policy, non-blocking folder indexing, and documentation URL slug indexing.
- **Models screen refresh, Qwen3 GGUF & embedding evaluations** (#143, #144, #152, #153): simplifies Launcher's Models screen and recommendations, adds a model matrix playbook, supports causal Qwen3 GGUFs, and evaluates pure-Rust BERT and Model2Vec.
- **Pure-Rust TLS & release tooling** (#133, #161, #237, #238): switches all HTTP clients to `rustls`, documents the ADR against an external MCP catalog, adds idempotent Windows-installer-first release note formatting (`scripts/format_release_notes.py`), adds bug-first backlog ranking (`scripts/backlog_rank.py`), and teaches Launcher release notes to skip `<details>` blocks.

### Performance

- **Search & storage** (#205–#208, #226, #227, PR #239): fast-field Tantivy lookups, SIMD-friendly dot-product scan, streaming GGUF SHA-256 hashing, SQLite WAL tuning, and leaner lexical/semantic paths.
- **Core, Code & daemon** (#209–#211, #213, #215, #228, #229, PR #240): cached MCP dispatch and schema paths, pipelined hook execution, faster daemon discovery, and reduced Code Graph overhead.
- **Library & docs** (#212, #230, #231, PR #241): parallel local folder indexing and doc crawling, plus fast corpus status checks.
- **Launcher** (#214, #216–#220, #224, #225, #232, PR #242): route-level code splitting, stale-while-revalidate caching, lower GPU/status polling overhead, trimmed web fonts (32 to 14 `.woff2`), and faster Tauri startup.

### Fixed

- **Core & security** (#182–#188, #190, #195, #199, PR #233): hardened policy checks, atomic file writes, safe `pack` git handling, daemon idle shutdown, `0.0.0.0/8` SSRF & loopback enforcement, PDFium cwd-venv isolation, bounded Office ZIP/paragraph buffers, safe UTF-8 audit tails, `docs_auto` URL validation, and Windows updater/`--root` allowlist.
- **Memory** (#177, #191, #192, #198, #202, #221–#223, PR #234): fixed scope leaks, frame IDs, handoff TTL expiry, `memory-clean`, and concurrent hook/MCP shown-log merges.
- **Search & GPU** (#175, #189, PR #235): hardened Tantivy lexical index against bricking and duplicates, and explicitly unlocked `gpu-change.lock` on Drop.
- **Code** (#176, #193, #194, #196, #197, PR #236): hardened symlink escapes, SCIP ingestion, bundle fetching, crawl limits, and null-caller/inline-test impact analysis.
- **Installer, Launcher & docs** (#174, #200, #201, #203, #204, PR #237, PR #238): fixed encrypted MCP setup, model SHA-256 verification, bundled DLL upgrades in Inno Setup, Windows folder opening, and broken split-doc links.

</details>

## 0.12.0 - 2026-11-26

Brings strict offline Library mode with local folder indexing & read-only corpus import, safe corpus pruning that
preserves unplugged drives and offline shares, product-grouped `footnote --help`, auto-synced bundled upstream model
pricing, Skills prerequisites discovery & Antigravity transcript watching, and refreshed website/docs.

### New

- **Offline Library toggle, local folder indexing & read-only corpus import** (#135, PR #137): adds
  `library.crawler_enabled = false` and Launcher's **Offline (crawler off)** pill to block all outbound doc crawls
  and live-fetch-on-miss calls; adds `footnote corpora index <folder>` (`--no-embed`) plus Launcher **Index local folder**
  and read-only `.db`/`.fnbundle` import actions.
- **Grouped CLI `--help` output** (#138, PR #139): organizes `footnote --help` into product groups (`Setup & Status`,
  `Library`, `Memory`, `Code`, `Lean & Usage`, `Advanced / Internal`) with clearer parent-command summaries.
- **Bundled LiteLLM pricing snapshot & release sync** (#127, PR #128; PR #125): embeds upstream model pricing inside
  the binary (`src/litellm_bundled.json`, auto-refreshed by `next-version.py --sync-prices` and refreshable via
  `footnote usage --sync-prices`) and prices Antigravity Gemini orchestrator and worker aliases
  (`gemini-pro-orchestrator`, `gemini-pro-orchestrator-neon`, `gemini-flash-worker-agy`).
- **Library missing-corpora sweep & scratch DB filter** (#122, PR #129): adds `footnote corpora prune --missing
  [--dry-run]` and Launcher's sweep broom pill beside My Libraries while skipping transient temp, bench, and worktree
  databases during auto-discovery.
- **Skills prerequisites UI, folder sync & Antigravity watcher** (#126, PR #130): adds `footnote skills sync`, surfaces
  `memory.skills` and detected local skill folders in Launcher Skills, and extends skill-read/script-run outcome
  tracking to Antigravity (`agy`) `transcript.jsonl` files.
- **Website benchmark visuals & `v0.12.0` docs sync** (#136, PR #131, PR #140): refreshes
  `footnote-alpha.johanproust.workers.dev` with comparison charts, timelines, and platform install switchers, and
  syncs `README.md`, `HOW-TO.md`, and `docs/OPERATIONS.md` (Rust 1.100+, native PDFium digital PDF extraction, pure-Rust
  SQLCipher v4).

### Fixed

- **Safe corpus list locking & unreachable volume protection** (PR #134): probes drive/share presence before pruning so
  unplugged drives and offline shares report `Unreadable` (`exists: null`) and stay untouched, locks `corpora.json`
  read-modify-write so broken lists are never overwritten, validates corpus files read-only before registration, and adds
  2-click confirmation on Launcher **Clear missing**.

## 0.11.0 - 2026-11-25

Upgrades Footnote's Antigravity CLI lean mode with Code Graph read/search interception, unchanged-file re-read guards,
a single cross-channel hook + MCP turn budget with shared shown-log deduplication, and opt-in Lean B write-less controls
in the launcher — while extracting digital PDFs over 200× faster natively via PDFium and moving personal encryption to a
pure-Rust SQLCipher provider.

### New

- **Antigravity lean mode & re-read guard** (#65, #569): intercepts `read_file` and `view_file` whole-file reads of
  indexed code files (`>= 500` lines) with Code Graph outlines, caps unindexed oversized reads, blocks identical repeat
  reads within 20 steps unless modified, and nudges `grep_search` toward `footnote_code` across `footnote install --lean`.
- **Unified hook + MCP turn budget & shared shown-log** (#60, #242): merges all hook injections under one hard byte
  ceiling (`TurnAllocator` with cache-stable section order and quantitative push-or-pull pointers, `-57.1%` at
  `SessionStart` in replay) and shares `"already shown"` state automatically across parent-process and resident daemon
  MCP sessions (`0` repeat deliveries).
- **Opt-in Lean B rules & Launcher effort pictogram** (#45, #119): finalizes Lean B write-less rules (`memory.lean_rules`,
  opt-in off by default, durable prose untouched across `off`/`lite`/`full`) backed by a 126-call Haiku benchmark, and
  adds an Experimental Lean B card on the Launcher Usage screen pairing a toggle with a clickable animated 4-bar effort
  pictogram and company policy locks.
- **MCP surface benchmark & joined recall completion** (#61, #512): retains the 8-tool MCP menu (`3,979 B <= 5,000 B`)
  with zero added round trips, wires `footnote_recall(all: true)` into the shared shown-log, and closes line-range,
  trailing punctuation, and backticked `#NNN` anchor gaps (`48.8%` anchored coverage on isolated snapshot backfill).
- **Pure-Rust SQLCipher encryption backend** (#104, ADR 0003): compiles SQLCipher v4 (`footnote-sqlcipher-rust` over
  `ring`, `aes`, `cbc`, and `getrandom`) with zero OpenSSL, Perl, or NASM dependencies on Windows and Linux.
- **Graph-first code reads & pre-edit guards** (#46): adds `footnote_code(op="read")` returning bounded symbol bodies,
  callers, callees, and `outline_first` for large files with repo containment and reparse-point checks (`-93.5%`
  pre-edit tokens and `-63.0%` turns across the 8-task `LEAN-C1` suite).
- **On-demand Code Inputs & Outputs map & split view** (#16): extracts project files, config keys, environment
  variables, SQL tables/views, and HTTP/CLI/IPC routes with `path:line` citations via `footnote code-io` and a Launcher
  Code Map split panel.
- **Diff impact, branch switch cues & error fix recall** (#84, #85, #88): `footnote code-impact --diff` summarizes
  affected callers, tests, and locked memories before commits; branch/worktree transitions surface newly relevant
  decisions without spawning `git.exe`; failed shell/build commands fingerprint error codes and tests for instant `< 20 ms`
  fix recall.
- **Context packs, stale-anchor sweeper & save supersession hints** (#82, #83, #86): `footnote pack` builds deterministic
  `1–2 KB` handoff packets; `memory-clean --stale-anchors` flags renamed or deleted targets with reversible fix/archive
  commands; `footnote_remember` surfaces same-scope `possible_supersedes` candidates at cosine `> 0.80`.
- **Launcher Quick Palette, Skills workbench & curated catalog** (#41, #59, #87): adds an opt-in global
  `Ctrl+Shift+Space` Quick Palette for instant search and 1-line capture, Skills review provenance/split workbench/busy
  states, and a SHA-256-verified catalog index (`skills/catalog.json`) across all 23 curated skills.

### Faster and smaller

- **212×–282× faster digital PDF extraction** (#109, `LIB-46`): dynamic `pdfium-render` extracts digital PDFs in
  `0.529–0.707 ms` p50 with zero Python spawns (handling `/Rotate 90`, Form XObjects, and French accents), fails closed
  on encrypted/malformed files in `< 0.01 ms`, and escalates only `< 80`-char or `>= 25%` image pages to OCR.
- **Global content-addressed embedding cache** (#77, `INF-32`): bounded `256 MiB` WAL cache (`embed-cache.db`) skips
  redundant re-embedding (`44.2%` reduction on simulated Sphinx upgrades, up to `100%` across matching worktrees) while
  excluding `personal` and encrypted records.
- **French & bilingual lexical search** (#79, `LIB-45`): strips 13 French elision prefixes (`footnote_subword_v2`),
  raising `Alloprof FR` (`+0.0181` lexical / `+0.0083` hybrid nDCG@10) and `mix-fr-en` (`+0.0124` / `+0.0039`) while
  shrinking Tantivy disk size and lowering lexical latency (`−5.7% to −11.9%`).
- **Pre-registered search & GPU evaluations** (#76, #80, #81): recorded Vulkan multi-chunk batching (`INF-31`, kept
  `seqs = 1`), ADR 0006 INT8 cross-encoder reranker evaluation, and the frozen 150-query FR/EN memory baseline (`MEM-31`).

### Fixed

- Drains `{app}\\footnote.exe` before Inno Setup removes bundled DLLs on Windows uninstall/reinstall (#98).
- Upgraded `sha2` to `0.11.1` and simplified hex formatting (#99).
- Skips gracefully in the ignored PPR test when optional `footnote-lab` data is absent (#92).

## 0.10.0 - 2026-11-25

The tray launcher frees WebView2 when closed (cutting idle tray RAM by over 95 %), Office documents extract natively in
Rust without Python, and Footnote's memory and skill hooks become far more connected — with associative recall,
auto-anchored memories, joined cross-product lookups, tool-moment cues, and 94 % accurate skill suggestions.

### New

- **Launcher: opt-in GPU document embedding** (#677, #712): download and toggle the Vulkan GPU module right from the
  launcher without enlarging the CPU-only installer (5.95× faster document embedding on an RX 6800).
- **Joined MCP lookup with cross-links** (#512, #514, #735): `footnote_recall(all: true)` queries Memory, Code (symbols
  and code-map blocks) and Library in one call and attaches bidirectional cross-links while keeping `personal` and other
  projects isolated.
- **Tool-moment hooks** (#513, #728): `Edit`, failed `Bash`, and issue-creation hooks surface anchored memories,
  dependents, prior fixes and locked decisions with deduplication and zero `personal` leaks.
- **Deterministic memory auto-anchoring and backfill** (#512, #729): file paths, symbols and `#NNN` issue/PR references
  are extracted automatically from memory text and backfilled idempotently (anchored coverage 12.8 % → 43.5 % on a local
  copy).
- **Unified activation scoring and 1-hop associative recall** (#667, #668, #714, #718): `memory::recall` blends soft tag
  boosts, bi-temporal freshness decay, locked/fix priors and 1-hop Personalized PageRank over shared anchors, rare tags
  and sessions (multi-decision `all@4` 0.000 → 1.000 at +1.58 ms median).
- **Memory capture and near-duplicate cleanup** (#693, #694, #705, #708): the `Stop` hook prompts after substantial tool
  work or `fix:` commits and links edited files; `memory-clean` merges near-duplicate memories with undo.
- **Task-query and semantic skill suggestions** (#278, #469, #682, #707, #732, #739): strips pasted logs before ranking,
  gates on whole descriptions and `dense_cosine >= 0.65` in the resident daemon — raising held-out right suggestions
  from 44.4 % to 94.4 % with 0.0 % false triggers on plain prompts.
- **Pure-Rust Office extraction** (#370, #726): `.docx`, `.pptx`, `.xlsx`, `.xls` and `.ods` extract natively via
  `zip` + `quick-xml` + `calamine` (0.02 ms p50 vs ~74 ms Python subprocess, 1.0000 token recall, zero Python calls).
- **Library queue UX and stack docs** (#650, #717, #724): queue ETA, embed cancellation, re-crawl page caps, JS-site
  warnings, stale-page pruning, and automatic prompts to fetch project stack docs after `code-index`.
- **Code graph field-type inference** (#299, #711): per-class `field_type` inference raises default-tier recall on
  Python (+54 links) and TypeScript (+80 links) while holding precision; `scip-java` overlay verified (#706, #721).
- **Information-layer session telemetry** (#509, #722): logs session MCP reads and records the baseline across 104
  sessions and 270 transcripts.

### Faster and smaller

- **Launcher frees WebView2 while in tray** (#516, #719, #740): destroys the WebView2 window on `--tray` start and
  close, recreating it on reopen and restoring the last route — tray start RAM falls from 306.2 MB to 11.4 MB (−96.3 %,
  0 WebView2 processes), post-close tray RAM drops from 388.1 MB to 27.4 MB median, and reopen to first paint is 265 ms.
- **Runtime-dispatched AVX2 `dot_i8`** (#424, #731): `Dense::scan` on 50,000 vectors speeds up 2.78× at 384d (5.85 ms →
  2.10 ms) and 3.33× at 768d (10.66 ms → 3.21 ms) with bit-exact `i32` parity.
- **Pooled multi-corpus search** (#670, #710): pools open indexes, verifies vectors once and ranks in one pass — warm
  24-corpus `footnote_recall(all: true)` drops from 363 ms / 71 KB to 100 ms / 4.2 KB, and post-`unload()` RAM drops
  from 137 MB to 26 MB.
- **Sub-20 ms Windows hooks with zero `git.exe` spawns** (#671, #716): pure-Rust `.git` reader (including worktrees),
  single-RPC anchor recall and pipelined daemon handshakes bring warm `hook.recall` to 16.4 ms and `hook.context` to
  19.3 ms p50.
- **Lock-free rebuilds and zero-work skip** (#669, #715, #720): `needs_rebuild` runs in 0.65 ms with zero SQLite write
  locks (skipping no-op `hook.embed` runs), and 1–2 passage saves reuse the loaded query ONNX session.
- **Faster local dev builds** (#422, #733): `[profile.dev] debug = "line-tables-only"` cuts clean dev build time by
  50.4 % and `target/debug` disk footprint by 34.0 %.

### Fixed

- Restored rounded corners on the Launcher Mini window (#713).

## 0.9.0 - 2026-11-24

GPU document embedding no longer needs a special build: the release ships `ggml-vulkan.dll` as a separate download, and
the engine loads it when it is present. Memory now picks its scope by subject and offers to save a fix when a failing
test recovers.

### New

- **GPU embedding as a separate module** (#677, #702): the Windows engine loads its ggml backends at run time. Put
  `ggml-vulkan.dll` (a release asset, with its `.sha256`) in `%LOCALAPPDATA%\footnote\gpu\` and bulk document
  embedding runs on the GPU; queries stay on the CPU. Without it, or if it fails to load, documents stay on the CPU and
  `footnote models list` says why. The installer stays CPU-only. A launcher toggle to download it comes next.
- **Memory scope by subject** (#692): a memory is `project` (the default), `user` for habits across projects, or
  `personal`. A `user` memory that names the current project is saved in that project, and the save result says so.
  `footnote memory-rescope --id <ID>... --to <SCOPE>` moves memories back and forth; `global` still works as `user`.
- **Fix memories when tests recover** (#693): at the end of a session, if the same test failed, an edit followed and the
  test then passed, the agent is offered one fix memory with the files it touched.

### Faster

- **`footnote rebuild-embeddings` uses every core but one** (#658), the same rule as the docs worker at high effort,
  instead of half the logical CPUs (12.3 chunks/s against 7.2 on a 24-core machine).

## 0.8.0 - 2026-11-24

The launcher has a new look: a rounded window, a collapsible icon rail and a Mini window that docks by the taskbar.
Code graph lookups for one file are up to 199 times faster, vector scans about 5 times faster, and keyword search
matches an identifier however it is spelled.

### New

- **Launcher redesign** (#687, #691): a rounded window with one top bar, a collapsible icon rail (`Ctrl+B`) with a live
  counter tile, Activity inside Overview, object-style cards and a Footnote Enterprise view. A left click on the tray
  icon toggles the Mini window, which now docks beside the taskbar.
- **Library embedding controls** (#641): pause and resume embedding (`footnote docs pause`, `footnote docs resume`), and
  an Embedding effort setting (`library.embed_effort`: low, medium or high, default medium) that sets how many cores the
  worker uses. A change applies at the next batch.
- **Identifiers in any spelling** (#681): keyword search splits identifiers at `_` and case changes, so `run_flags`,
  `RunFlags`, `runFlags` and `RUN_FLAGS` find each other. Keyword MRR@10 on identifier queries rose from 0.629 to 0.830.
- **Compact memory startup packs** (#615): a session starts with the latest project handoff, the project's facts and
  fixes, and binding preferences (810 bytes instead of 3,926 in the replay). Personal records stay out of packs, recall,
  code anchors and exports. `memory.startup_pack=full` restores the old pack.
- **GPU document embedding through Vulkan, opt-in** (#676): a build with `--features vulkan` embeds documents 5.95 times
  faster on an RX 6800. It is not in the release build or the installer.

### Faster and smaller

- **Code graph lookups use indexes** (#695): the symbols around a line in one file come back in 0.015 ms instead of
  3.0 ms, and a file outline in 0.013 ms instead of 0.49 ms.
- **Vector scans use integer dot products** (#695): 5.2 to 5.7 times faster on 10,000 to 50,000 vectors, with cosine
  differences under 0.001.
- **Bulk re-embedding no longer loads a model session it never used** (#684): about 141 MB less RAM with `gte-small`,
  and about 145 MB less on a Vulkan GPU run.

### Fixed

- Hybrid search keeps a single keyword hit above a slightly closer result that has none (#689).
- `footnote run` keeps the error header of a `node --test` file that failed to load (#680).
- `footnote docs resume` accepts `--model` (#641).

## 0.7.0 - 2026-11-24

Re-scanning a large Library share is about 7 times faster, the memory daemon uses about a third of the RAM, and the
Windows binary is 14 % smaller. Lean can now search inside a stored command output, and Footnote builds and runs natively
in WSL 2.

### Breaking

- **The standalone Gemini CLI install target is retired** (#593). Use Antigravity CLI (`agy`) for the Google agent.
  Uninstalling still removes the older Gemini CLI entries for one release.

### New

- **Search inside a stored output** (#653): `footnote output <id> --search <text>` returns whole error blocks (a failing
  test's output, a panic, a compiler diagnostic, a Python traceback), newest first, with repeats folded into a count.
  `--regex` and `--skip` page through larger results.
- **`footnote index --rehash`** (#654) re-reads and re-hashes every file, for a verified full pass.
- **Large-file guard in the Read hook** (#652): a whole-file read of a file the code graph does not index, at 2,000 lines
  or 128 KiB, gets its size, line count, first and last lines and a note to page or search instead.
- **WSL 2** (#613): Footnote builds and runs natively inside WSL 2.
- **Library**: one docs list grouped by language and project use (#627); docs pages without link targets are indexed
  (#637).
- **Models**: GGUF headers are checked on import, and the import cards show measured figures (#630).
- **Launcher**: progress and state cues across the launcher; a 7-day by 24-hour activity grid for memory saves and recalls
  (#636).
- **Memory**: a Claude Code follow-up prompt recalls the topic of the previous turn (#602); complete hook memory is not
  repeated in MCP sessions bound to the same database (#599).
- **Lean**: hook decisions are logged, so rewrite coverage is reported exactly (#603).
- **Agent ask**: the commit request goes to the last agent session (#623).

### Faster and smaller

- **Library re-scans skip re-hashing unchanged files** (#619): an unchanged re-scan of 50,000 files (19.6 GiB) went from
  22.8 s to 3.3 s. Each run still re-hashes 1 file in 16 to catch silent rewrites, and `--rehash` forces a full pass.
- **Memory daemon RAM** 631 MB to 201 MB, with source spans in results restored (#617).
- **Release binaries are built at `opt-level = "z"`** (#662): the Windows `.exe` is 13.9 % smaller, with no measured
  runtime cost.
- The hook reads the repository layout from its files instead of running git (#611).

### Fixed

- Approving a memory from the launcher no longer fails with "--db is required" (#620).
- The hook starts a daemon only when none accepts the connection (#648).
- Library embedding runs one worker at a time and leaves one core free (#631).
- `footnote run` ends a cargo run at the first Windows Application Control block (#612).
- Worktrees without a remote keep their project's memory scope (#600).
- `footnote install` repairs one agent at a time (#597).
- Launcher: the Code landing cards are recomposed (#638), and the Keep in memory settings can be saved.

## 0.6.1 - 2026-11-23

- Codex Lean hooks call Footnote by its full path. Install and status tell you when Codex needs you to trust its hooks.
- `footnote install --remove-rtk --dry-run` reports the old mandatory Codex RTK rule. Run without `--dry-run` to back up the rules file and remove that entry.

## 0.6.0 - 2026-11-23

Footnote Lean now rewrites about half of what agents run, up from a third, and fixes a Windows bug that broke the `npx`
and `npm` commands it rewrote. Footnote also runs in Docker as one person's long-lived daemon, and the MCP memory tools
work on the memory database the hooks use.

### New

- **Docker daemon for one person's agents** (#426, by Mistayan): a hardened image (non-root user, pinned base images, an
  allowlist `.dockerignore`) and a Compose daemon that keeps the models loaded and serves both the MCP server and the
  memory hooks through `docker exec`. `scripts/docker-agents.ps1` and `.sh` register both with Claude Code, Codex, Gemini
  CLI and Antigravity, add no double hooks, and `--remove` takes out only the Docker entries. `FOOTNOTE_PATH_MAP` turns
  Windows host paths into container paths and refuses `..`. Git queries no longer run a repository's `core.fsmonitor`
  program or filter driver, which a mounted repository could use to run code. Hook latency through Docker Desktop:
  210 ms median. See `DOCKER.md`.
- **MCP memory tools on the memory database** (#440, by Mistayan): `footnote_recall`'s `project` is now the memory scope
  (that project's memories plus the global ones), so a project-scoped recall finds memories. `footnote_wake_up` returns
  the session-start memory pack, `footnote_remember` embeds with the models `footnote models use` configured, and MCP
  recalls count in the activity log (ids only, never the query). Before the first memory, the read tools answer empty
  instead of "database not found".

- **Compound lines with groups** (#582): a line with a subshell, script block, `$(…)` or input redirect is no longer
  skipped as a whole. Only the part holding it is left alone, and the parts around it are still rewritten: after
  `if ($LASTEXITCODE -eq 0) { cargo test }`, a `git push` line is wrapped. Bash keywords that start a part (`then`, `do`,
  `else`, `time`) are skipped when finding the program.
- **Stderr redirects** (#582): a part that sends stderr elsewhere (`2>/dev/null`, `2>$null`, `2>err.txt`) runs as
  `footnote run --raw-stderr`, a new flag that keeps the program's stderr out of the filtered output so the redirect still
  applies.
- **More commands** (#582): git fetch, pull, push, checkout, switch, add, commit, worktree, stash, ls-files and other
  subcommands; `npm ci/install`, `npx` and `npm run` builds, tests and deploys, `uv sync/lock`, `gh`, `cargo fmt/install`,
  `make`, `docker build/logs`, `kubectl get/logs`, `find`, and `ls` in bash. Commands that wait on the user or keep
  running are left alone: `git commit` without a message, `git rebase -i`, `git add -p`, dev servers and followed logs.
- **Shorter `ls -l` and git output** (#583): `ls -l` keeps each entry's name, size and kind (`dir/`, `tool*`,
  `link -> target`) and drops the permission, owner, group and date columns, 72-76% smaller on real listings; dates stay
  for `-t` and `--time-style`. git push, pull, fetch and clone drop progress lines, `remote:` banners and hints, and the
  one-per-file Windows line-ending warnings become one line.

Coverage of sampled agent commands: Claude Code 49.8% (0.5.0: 35.2%), Antigravity 56.5% (35.8%).

### Fixed

- **Windows: `npx`, `npm` and `find` under `footnote run`** (#582): `footnote run` could not start `.cmd` shims, so
  rewritten `npm test` and `npx vitest` commands failed with "program not found", and `find` started
  `C:\Windows\System32\find.exe`. Programs are now found on `PATH` the way the shell finds them.
- **In-app update with an older launcher** (#585): the update check compared only the engine's version, so after an
  engine-only update (`footnote update --from`, a release zip) the launcher's update button said "up to date" while the
  launcher itself stayed behind. The check now counts the older of the engine and the launcher beside it, so the
  installer, which replaces both, is offered.

## 0.5.0 - 2026-11-23

Footnote now reaches Claude Code profiles kept with `CLAUDE_CONFIG_DIR`, which had no hooks or MCP server at all, and
Footnote Lean covers more of what agents run.

### New

- **`tail` pipes and global options** (#580): a command piped into `tail -N` or `Select-Object -Last N` is now compacted
  too. It runs as `footnote run --no-footer`, a new flag that leaves out the closing `[footnote: …]` note so `tail` still
  returns the program's last lines; the pipe and its exit code are unchanged. `git -C <dir> status` and
  `cargo +nightly test` are recognised. Coverage of sampled agent commands: Claude Code 35.8% (0.4.0: 32.0%), Antigravity
  33.8% (31.8%).

### Fixed

- **Claude Code profiles beside the default** (#579): with `CLAUDE_CONFIG_DIR=<dir>`, Claude Code reads
  `<dir>/settings.json` and `<dir>/.claude.json`, which `footnote install` never wrote. Install, uninstall and status now
  cover the variable's folder and any other `~/.claude*` folder holding both `projects/` and `.claude.json`. Run
  `footnote install` again to set them up.
- **git status:** the closing hint (`no changes added to commit …`) was listed as an untracked file (#580).

## 0.4.0 - 2026-11-23

Footnote Lean compacts far more of what agents actually run: compound commands such as `cd x && cargo test | head -40` and
`Set-Location x; git status && git diff` are now rewritten part by part, which lifts coverage from about 1-3% to about 32% of
Claude Code's and Antigravity's shell commands. Models get their own screen, GGUF import and a choice of how long they stay
in memory.

### Breaking

- **`footnote_code` takes `op` and `target`** (#561). The nine mode fields (`name`, `outline`, `unresolved`, `map`, `impact`,
  `stack`, `frame`, …) are replaced by `op` (`symbol` by default, `impact`, `outline`, `unresolved`, `map`, `stack`, `frame`)
  and `target`. A call with the old fields now fails with an error naming the new ones. Agents pick up the new schema when
  they restart their MCP session.

### New

- **Lean rewrites compound commands** (#574). Each part of a line that runs a filtered program gets `footnote run -- ` in
  front, and every other byte is kept, so `&&`, `||`, `;`, `cd`, `$env:` and exit codes behave as before. A part is left
  alone when its output goes to a file, its stderr is discarded, or it pipes into anything but `head` or
  `Select-Object -First`. Claude Code's PowerShell tool now reaches the hook too; run `footnote install --lean` again to
  widen its matcher.
- **Smaller MCP tool list** (#561): `tools/list` drops from 4,963 to 3,749 bytes. Unknown arguments are now refused instead
  of ignored, and `op: map` with a `target` keeps one block, as `code-map --block` does.
- **Models** (#555, #557, #558):
  - Choose how long models stay in RAM (`memory.idle_seconds`, "Keep in memory" on the Models screen); the daemon unloads
    them when idle, even with sessions open.
  - `footnote models import <file.gguf>` adds a GGUF embedding model from a file.
  - The Models screen shows ranked cards, with "Load a GGUF model…".
- **MCP results are compact** (#511): one line per hit with the untrusted-data label once, several ids in one
  `footnote_get`, and lexical results when hybrid recall is unavailable.
- **Skills** (#470, #471, #551): agent edits are kept to the step that failed, Codex sessions count toward skill outcomes,
  and a new skill guides the choice of a Rust GUI stack.

### Fixed

- **GGUF models a build cannot load are refused** (#559): `footnote models use` stops with a clear message on a build
  without llama.cpp, and `footnote update --from` warns when the new binary lacks it.
- **The background service exits once an update replaces its binary** (#552), so the next hook call runs the new build.
- **`footnote status` and the session-start hook say when recall is keyword only** (#553).
- Audit fixes across indexing, recall, `footnote run`, Codex support and dependencies (#544).

## 0.3.0 - 2026-11-22

Projects you can act on from the launcher: commit and push in one click, add or ignore a project, and open its folder at
once. The Code screen gets a zoomable architecture map. Coming from 0.2.0, the launcher offers this update itself.

### New

- **Commit and push now** (#531): the commit pictogram runs the agent you last used in that project, unattended, to make
  logical commits and push them (`footnote agent-commit <project>`). It never force-pushes, rewrites history or edits files,
  and it names anything it left out (generated, unintended or secret files). The pictogram spins while it runs, and a note
  reports what was committed, pushed and left. Claude Code runs with git commands only; Codex runs in its workspace sandbox.
  With neither installed, it falls back to the request queued for the next turn.
- **Projects** (#526):
  - `footnote projects add <folder>`, `ignore <name>` and `unignore <name>`. An ignored project is no longer recorded; its
    memories stay.
  - On the Projects screen: an Ignore button on each card with Undo, a list that restores ignored projects, and **Add
    project**, which opens the launcher's own folder browser. Folders that no longer exist are hidden.
  - Opening a project's folder takes 0.05 s instead of 5 to 6 s.
- **Code › Architecture, zoomable** (#529): the project's blocks laid out left to right, each card with its manifest
  description or module doc. Selecting a block lights what a change would affect and what it relies on. Double-click opens
  a block's files (`footnote code-map --block <path>`); drag pans, the wheel zooms, Esc goes back up. The Symbol tab can show
  both sides, only the callers, or only what it relies on.
- **Launcher:** the scroll rail is sparser, magnifies under the pointer, and scrolls the popover menus too (#524).

### Fixed

- **The mini window shows again** (#528). In 0.2.0 the tray and the Mini button hid the main window and showed nothing. It
  now has rounded corners and no white edge on Windows 11.
- **Large repositories read as fully committed.** With more than about 4 KB of `git status`, the hook waited 5 s and saw no
  changes; it now reads git's output while git runs (#526).
- Long memory text on the Code screen wraps inside its card.
- The release notes lead with the Windows installer (#522).
- The Docker image compiles again: the build copies the session rules the binary embeds (#536, from @Mistayan).

## 0.2.0 - 2026-11-22

The first release with a plain version number (#507): from here every version is `X.Y.Z`, and the commits since the last
release decide which number moves (`docs/VERSIONING.md`). The headline is a reworked launcher that updates itself. Coming
from 0.1.0-alpha.3, install this one with `Footnote-Setup-0.2.0-x64.exe`; later releases arrive in the app.

### New

- **Launcher, reworked** (#503):
  - **Look:** five palettes (Afterglow, Graphite, Midnight, Ember, Daylight) from the Options gear; glass sidebar, top bar,
    menus and tooltips; squircle corners; popover menus, sliding tabs, a spring switch, and a tick rail instead of the
    scrollbar.
  - **Projects:** one card per project. The folder opens in Explorer, and pictograms show memories, the code graph and work
    to commit.
  - **Send to the agent:** the red commit pictogram asks the agent working in that project to commit and push
    (`footnote agent-ask`). Its next turn there takes the request once; a click withdraws it while it waits.
  - **Agent repair:** each agent is green, amber or red by whether its Memory hooks and MCP server are connected; a wrench
    reconnects them (`footnote install --memory`).
  - **Models, Memory, Activity:** a header with the active model; memory rows that open in place; only the days something
    happened, each opening its recalls.
  - **Updates in the app:** the launcher checks GitHub's latest release at start and every six hours. A newer one shows what's
    new; one click downloads it and checks its SHA-256, the next installs it with no window and reopens Footnote. Agents get
    a note to restart, since their running MCP server is the old binary until they do (`footnote update --check`,
    `--download`).
  - **Mini window:** the tray's quick look is now a small widget with one number per card (memory, today's usage, work to
    commit, agents, Library and Code) and its own minimize, open and close buttons.
  - Earlier in this release: a frameless shell with Memory, Library and Usage screens (#478), rate limits, the cost split, the
    review queue and the docs cache (#343), skill changes reviewed as a diff (#476), measured savings in Tokens by type, the
    daily chart read per provider on hover, and indexing projects from the Projects screen.
- **Memory:**
  - Recall looks at what the prompt names first: memories anchored to the files and symbols in it come before the semantic
    matches, and each recall, miss or skip is logged without its text (#241).
  - Injected memory is byte-identical from run to run, so the agent's prompt cache keeps it (#242).
  - Recall packs short pointers instead of whole memories past the first few, with two floors that keep weak matches out
    (#356).
  - `footnote memory-clean` retires stale project memories: exact duplicates and old session notes by rule, then the project
    memories a model judges stale through your own Claude Code or Codex. Session start runs it every 7 days
    (`memory.clean_days`, 0 turns it off); every retirement can be restored, and global memories are never sent (#437).
- **Lean:**
  - A whole-file read of a large indexed file is answered with its outline, so the agent reads only the part it needs
    (`install --lean` now also covers Claude Code's Read) (#240).
  - Opt-in Lean B rules at session start, with a check that durable prose stays readable (`memory.lean_rules`,
    `memory.lean_prose`, both off by default) (#239).
- **Code:** the code map names the symbols each link uses, classifies more outside packages (#475), and leaves dot folders
  and `.footnoteignore` paths off the map.
- **Library:** a docs refresh skips pages it found empty for 30 days, then tries them once more (#474).

### Fixed

- The code map no longer collapses to a thin strip when the graph has a cycle.
- TypeScript member names keep their trailing digits (`base64`, `retry2`) (#473).
- The release build downloads the tagged engine for the installer (#467).

## 0.1.0-alpha.3 - 2026-11-22

Second alpha. The headline is a Windows installer that brings the desktop launcher, in the tray. Expect rough edges and
breaking changes between versions.

### New

- **Windows installer** (`Footnote-Setup-0.1.0-alpha.3-x64.exe`, #125): the engine and the desktop launcher in one step, for
  your user, with no administrator rights.
  - **Always added:** a Start menu shortcut.
  - **On by default:** Footnote starts in the tray (notification area) when you sign in, and goes on PATH. Both can be
    unchecked.
  - **Off by default:** a desktop shortcut, and connecting the coding agents found now (`footnote install`).
  - It carries the Visual C++ runtime the engine needs, so it runs on a fresh Windows.
  - **Upgrades:** safe while your agents use Footnote. The old binary is set aside, and their MCP servers keep running.
  - **Uninstall:** takes Footnote out of your agents first, and keeps your data.
- **Launcher:**
  - It starts in the tray without opening a window, and runs once: opening it again shows the window that is already open.
  - A new **Skills** screen: the skill-rewrite switch with its cost, and your review of pending skill changes (#461).
- **Agent skill layer, opt-in** (#453, #455, #458, #459, #460):
  - Agents can propose edits to the skills they use, through `footnote_skill_edit`. Each edit passes check gates, and you
    review it.
  - An edit that does worse in trials is rolled back.
  - Skills that are never read stop being suggested.
  - Off until you turn on `memory.skill_rewrite`.
- **Curated skills:** 23 agent skills rewritten, each with a check script (#439).
- **Library:** search hits carry the crawled page's URL (#438). A refresh re-indexes a page whose words were only reordered
  (#431).
- **Memory:** a project's handoffs retire once delivered (#436).
- **Code:** a Rust project in a subfolder (a Tauri app's `src-tauri`, `backend/`) now gets its compiler indexer (#428).

### Before you install

- **Nothing is code-signed.** Windows SmartScreen asks once: **More info**, then **Run anyway**. Check the file against its
  `.sha256` first.
- **Windows 11 hides new tray icons.** It puts them behind the `^` arrow next to the clock. To keep Footnote visible:
  Settings > Personalization > Taskbar > Other system tray icons > Footnote.
- **Linux needs glibc 2.38 or newer** (Ubuntu 24.04, Debian 13, Fedora 39 or later). The launcher is Windows-only for now.
- Encrypted memory (`--features encryption`) is experimental and not in these binaries.

### Install

- **Windows, with the launcher:** download `Footnote-Setup-0.1.0-alpha.3-x64.exe` below and run it.
- **Windows, command line only:**
  `powershell -ExecutionPolicy Bypass -c "irm https://gitlab.com/johanproust/footnote/-/releases/v0.1.0-alpha.3/downloads/footnote-installer.ps1 | iex"`
- **Linux x64:**
  `curl --proto '=https' --tlsv1.2 -LsSf https://gitlab.com/johanproust/footnote/-/releases/v0.1.0-alpha.3/downloads/footnote-installer.sh | sh`

Then follow [HOW-TO.md](https://gitlab.com/johanproust/footnote/-/blob/main/HOW-TO.md) to connect your agents.

## 0.1.0-alpha.2 - 2026-11-21

### Added

- **library:** Documentation crawler, system TLS roots, overnight benchmarks
- **search:** Structure-aware chunks, heading path, extraction fix (#19)
- **search:** Lean search output, one passage per page for docs (#20)
- **models:** Installable French model (Jina v5 nano), llama in releases (#22)
- **memory:** Recall by meaning on each prompt, on by default (#23)
- **alias:** French identifier rules with check digits, alias-scan (#25)
- **search:** Hybrid by default when the corpus models are installed (#27)
- **memory:** Tags and scope as pre-filters before ranking (#28)
- **memory:** Tag engine, tested and left off (any@3 0.91 to 0.87) (#29)
- **alias:** Name model and keyed pseudonyms inside the binary (#31)
- **models:** Install Alias's detector, every file pinned (#32)
- **code:** Stage 1, a code graph from rust-analyzer's SCIP index (#33)
- **code:** Footnote_code MCP tool for agents (#44)
- **projects:** Every project an agent opens, listed with its state (#45)
- **status:** Footnote Code in the product overview (#46)
- **code:** Include Code in the free default build (#53)
- **code:** Architecture map from the compiler index (#54)
- **launcher:** Tauri window with the Overview screen (#55)
- **usage:** Token counts and list prices from agent session files (#56)
- **launcher:** Code screens, architecture map and symbol view (#59)
- **launcher:** Projects, Models, Activity and Usage screens (#60)
- **launcher:** Mini mode, the lens window (#61)
- **memory:** Opt-in encrypted personal store (experimental) (#65)
- Per-product switches for Library and Code (#68)
- **usage:** Measured savings from RTK, kept apart from cost (#70)
- **launcher:** Product switches on the Overview cards (#72)
- Footnote find, one search across the switched-on products (#73)
- **launcher:** Search screen over Memory, Library and Code (#74)
- **launcher:** Install a model from the Models screen (#78)
- **launcher:** Live in the tray; closing a window hides it (#79)
- **search:** Reuse vectors by text across files and versions (#80)
- **memory:** Memory-review lists candidates; memory-restore undoes (#81)
- **library:** Footnote corpora lists, adds and removes corpora (#143)
- **memory:** Activity shows which memories reached which prompt (#161)
- **usage:** Measure Footnote's own lean search results (#165)
- **usage:** Count DeepSeek Harness tokens; name what is not measured (#168)
- **encryption:** Memory runs on an encrypted personal store (#177)
- **encryption:** Keep decrypted memory out of Windows crash reports (#178)
- **code:** TypeScript/JavaScript and Python projects through SCIP (#180)

### Fixed

- **library:** Crawler saves each page once (.md, HTML and trailing-slash forms)
- **search:** Plain Windows paths in results, backlog up to date (#30)
- **models:** State every default model's licence (#43)
- **daemon:** Keep an agent's tools when the shared daemon stops (#67)
- **find:** Keep test corpora out of the user's corpus list (#75)
- Keep test runs out of the real state folder; cap footnote jobs (#77)
- Write each log line in one append so parallel writers never mix (#166)
- **audit:** A starting server waits for an append instead of refusing (#169)
- **code:** Run scip-python on Windows without editing its package (#181)

### Performance

- **search:** One lock per model; keyword search outside its lock (#171)

### Documentation

- **library:** Documentation storage and crawler study; pre-registered crawl bench
- **research:** Alias desk study, remote access, launcher catalogue (#21)
- **federation:** Rights from company SSO, inside the agent session (#34)
- **roadmap:** Free and commercial editions, one engine (#35)
- **roadmap:** Free edition, private data and five linked devices (#36)
- Today's claims checked against their sources (#37)
- **roadmap:** Footnote One and Footnote Enterprise, the split (#38)
- **roadmap:** Editions review, encryption rule, licence options (#39)
- **roadmap:** Footnote One stays Apache-2.0 (#40)
- **p1:** Launcher lists Enterprise modules, muted, no nagging (#41)
- **p1:** One quiet support link in the launcher (#42)
- **backlog:** How T3 Code gets usage, cost and limits (#47)
- **design:** Lock the launcher, D1 full window with D2 mini mode (#48)
- **backlog:** Spend and savings module, design rules (#49)
- **code:** Architecture map, how open projects build it (#50)
- **roadmap:** Overnight plan for 17 November (#51)
- **roadmap:** Add five overnight goals at launch (#52)
- **bench:** Memory encryption build check, blocked on Perl (#57)
- Overnight catch-up and morning report (#62)
- **roadmap:** Fix the install folder path in the morning report (#63)
- **roadmap:** Restore the backslash path in the morning report (#64)
- **roadmap:** Plan the encrypted personal corpus (#76)
- Epics, user stories and the definition of done (#82)
- **roadmap:** Migrate issue tracking to GitHub Issues (#164)
- **encryption:** Derived-data audit of the personal store (#174)

### Tests and benchmarks

- **docs:** Fresh 40-question confirmation set and protocol, written before running; crawler keeps same-host redirect scope only
- **docs:** Confirmation verdict (worse), sealed held-out set 3 and optimisation protocol; crawler cites the HTML page for Markdown copies
- **bench:** Alias evaluation set v1 and rules, before any detector (#24)
- **bench:** Alias rules plus OpenAI Privacy Filter pass on held-out (#26)
- **bench:** Reranker abstention gate fails on dev (goal 9) (#69)
- **bench:** Bge-reranker candidate stopped before scoring (#71)
- Keep usage tests out of the user's real agent sessions (#170)
- **bench:** Shared daemon +54 to +58 % throughput, same rankings (#175)
- **hook:** Hook.log never quotes prompt or memory text (#176)

## 0.1.0-alpha.1 - 2026-11-15

Private pre-release (GitHub Releases, Windows and Linux x64, built with dist).

### Added
- `footnote status`: what is installed, on, registered and running, and what memory did this week (the launcher's overview).
- `footnote options` and `footnote config get/set`: the options catalogue, memory on/off, and a company policy file
  (`%ProgramData%\footnote\policy.json`, `/etc/footnote/policy.json`) that settings cannot override.
- `footnote uninstall --memory`.
- Model manager: `footnote models list/install/use/remove/recommend`, with hardware detection (GPU vendor, VRAM, CPU, RAM);
  downloaded models stay out of any git repository.
- Memory scope is the repository's remote name (folder name as fallback); `footnote memory-rescope`.
- Live progress of long steps (`footnote jobs`, `<state>/jobs/<id>.json`), `footnote memory-list`, `footnote activity --days`.
- Release workflow (dist): GitHub Releases for Windows and Linux x64.

### Changed
- The repository is a Cargo workspace (ADR 0001): `footnote-core`, `footnote-search`, `footnote-library` and `footnote-memory`
  under `crates/`, the `footnote` executable at the root. Library and Memory are features of the executable, on by default.
- The memory hook runs in Rust (`footnote hook`); the Python hook is gone. Per-prompt recall about 24 ms in-process.
- Embeddings are computed in-process with ONNX Runtime; no Python on the search or memory path.
- Product site and QLoop passes moved under `design/`.

### Added
- Opt-in resident daemon for recall by meaning on each prompt (`"resident": true`, off by default until its relevance cutoff passes).
- Memory visibility: agents say when a memory shapes an answer and give a one-line receipt after each save.
- Opt-in metrics build (`--features metrics`) and `footnote metrics`.
- CI on Windows and Linux: format, clippy for every product combination, tests.

### Fixed
- Audit chain fork when two MCP sessions wrote at once.
- Long accented prompts failed memory recall (512-byte query limit).
