<div align="center">

# Footnote<sup>1</sup>

**Local memory, docs search, code graph, and token-lean tooling for AI coding agents.**<br>
**One Apache-2.0 Rust binary. Every answer carries a footnote.**

Works with Claude Code, Codex CLI, Antigravity CLI (`agy`, including T3 Code), Grok, DeepSeek Harness, or any MCP stdio host.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-A8281C)](LICENSE)
[![Rust](https://img.shields.io/badge/built%20with-Rust-1B1915)](Cargo.toml)
[![MCP](https://img.shields.io/badge/protocol-MCP%20stdio-1B1915)](#connect-your-agent)
[![Releases](https://img.shields.io/gitlab/v/release/johanproust/footnote?include_prereleases&color=2F6B3A)](https://gitlab.com/johanproust/footnote/-/releases)

[Website](https://footnote-alpha.johanproust.workers.dev/) · [Install](#install) · [What it does](#what-it-does) · [Measured proof](#measured-proof) · [Architecture](#architecture) · [Status & limits](#status--limits) · [Setup Guide (`HOW-TO.md`)](HOW-TO.md)

**Footnote is developed on [GitLab](https://gitlab.com/johanproust/footnote):** issues, merge requests, CI and releases live there.<br>
[GitHub](https://github.com/bobcat88/footnote) is a read-only mirror that also gets the releases. Please open issues and merge requests on GitLab.

</div>

---

```text
agent ▸ footnote_recall("why does the WAL checkpoint stall under write load")

¹  Checkpoint latency is amortized through batching; a long reader holds the
   WAL open and the checkpoint cannot finish.
   notes/sqlite.md · §WAL · line 42 · rev 4 · current · sha256 3fa9c1d07b2e

²  After a reader-heavy night, run a passive checkpoint before the batch job starts.
   ops/runbook.md · page 3 · rev 1 · stale (file changed since indexing) · sha256 9b0e77a41c58
```

<sup>1</sup> *Illustrative output showing the real fields returned by the tools: `path`, `heading`, `page`, `line`, `revision`, `sha256`, `freshness`.*

---

## Install

### Windows: the installer (engine + desktop launcher)

Download `Footnote-Setup-<version>-x64.exe` from [GitLab Releases](https://gitlab.com/johanproust/footnote/-/releases) and run it.
It installs Footnote and its tray launcher for your user, with no administrator rights, adds a Start menu shortcut and, by
default, starts Footnote in the tray when you sign in. It is not code-signed: SmartScreen asks once (**More info**, then **Run
anyway**). Details and silent install: [installer/README.md](installer/README.md).

### Option A: Prebuilt binary (Windows x64 & Linux x64)

Download the latest archive or run the installer from [GitLab Releases](https://gitlab.com/johanproust/footnote/-/releases):

```powershell
# Windows (PowerShell). The engine needs the Visual C++ runtime, which the Setup installer above carries and a fresh
# Windows lacks; skip this line if Visual Studio or another app already installed it.
winget install --id Microsoft.VCRedist.2015+.x64 -e
irm https://gitlab.com/johanproust/footnote/-/releases/permalink/latest/downloads/footnote-installer.ps1 | iex
```

```bash
# Linux (x86_64): glibc 2.38 or newer (Ubuntu 24.04, Debian 13, Fedora 39 and later), with OpenMP and OpenSSL 3
sudo apt install libgomp1 libssl3t64   # Debian and Ubuntu; most desktops already have both
curl --proto '=https' --tlsv1.2 -LsSf https://gitlab.com/johanproust/footnote/-/releases/permalink/latest/downloads/footnote-installer.sh | sh
```

### Option B: Build from source

Requires **Rust 1.101+** to build the engine (the Tauri launcher in `apps/launcher` is a separate build and needs 1.101+). Office formats and digital PDFs extract natively; Python 3.11+ is optional and only used for scanned/diagram PDF OCR fallback.

```bash
git clone https://gitlab.com/johanproust/footnote && cd footnote
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
```

### Quick start (2 minutes)

```bash
# 1. One-time SHA-256 verified download of the two local embedding models (~200 MB, no Python needed)
footnote models install bekko-a8m gte-small
footnote models use bekko-a8m gte-small
# Optional: filter model recommendations by licence, language & machine (`docs/MODELS.md`)
# footnote models recommend --language fr --commercial

# 2. Wire Memory + Lean hooks and MCP config across every detected agent (preview with --dry-run)
footnote install

# 3. Optional: build a code graph for the current repo, or cache a docs site once for all projects
footnote code-index .
footnote docs add https://flask.palletsprojects.com/en/stable/ --site flask
```

- **C++ support** is optional. Run `footnote plugins install lang-cpp --yes` once, then `footnote code-index .`. Without the module, Footnote reports how many C++ files it skipped.
- **Selectable GGUF runtime providers:** add signed ABI v3 runtimes with `footnote plugins add-provider <folder> --yes`, switch with `footnote plugins select <id>`, or return to `llama.cpp` with `footnote plugins reset` (contract in [docs/GGUF-PLUGIN-ABI.md](docs/GGUF-PLUGIN-ABI.md)).
- **Keeping the code graph current:** after an agent edits a file, and before each code query, Footnote updates the graph for the files that changed (one file takes well under two seconds, in the background). Answers say when the graph was built and list any file it does not show yet. Run `footnote code-sync` to force an update, `footnote code-index` for a full rebuild (and to bring back compiler precision for re-parsed files), or set `FOOTNOTE_CODE_AUTOSYNC=0` to turn the automatic updates off. Run `footnote install` again so the edit hook is registered.
- **What the code graph leaves out:** files your `.gitignore` ignores; any folder whose name starts with a dot (`.claude`, `.venv`, `.next`…); dependency and build folders named `target`, `node_modules`, `dist`, `build`, `out`, `vendor`, `venv`, `__pycache__`, `.tox`, `.mypy_cache`, `.gradle`, `bin`, `obj` or `coverage`; and whatever a `.footnoteignore` file at the project root lists (`.gitignore` syntax, e.g. `skills/`). To keep a folder of scripts or skills off the map, add it there or start its name with a dot, then run `footnote code-index` again.
- **Local notes corpus:** run `footnote corpora index ~/notes` to index and register a local folder in one command under `<state>/corpora/`, or pass an explicit database with `footnote --db ~/.footnote/knowledge.db index --root ~/notes --allow ~/notes`, then `rebuild-embeddings` and `footnote --db ~/.footnote/knowledge.db install`. A re-run skips files whose size and timestamps are unchanged and re-checks about 1 in 16 of them each time; add `--rehash` to read and hash every file, for example after a sync tool rewrote files with their old modification time restored (the report's `hashed` equals the files scanned). Use `footnote corpora prune --missing` (or the Launcher's 2-click broom pill) to unregister confirmed-missing databases while preserving `Unreadable` unplugged/network volumes and leaving `.db` files on disk; scratch/temp DBs are skipped automatically. Run `footnote --help` for commands grouped by product (`Setup & Status`, `Library`, `Memory`, `Code`, `Lean & Usage`).
- **Update & rollback:** `footnote update --from <new-binary>` swaps binaries atomically while agents run. `footnote rollback` restores the previous one.
- **Uninstall:** `footnote uninstall --memory --lean` removes hooks and MCP entries while keeping your databases and backups.
- **Full OS & harness walkthrough:** see **[HOW-TO.md](HOW-TO.md)**.

### Keep startup memory small

Footnote starts a session with the most recent handoff for that project, worktree and available conversation ID, project facts and fixes tagged `project-context`, and preferences tagged `binding`, and surfaces local Code Graph availability and matching cached Library docs when present for the workspace. All hook channels share one byte budget (`TurnAllocator`) and automatically deduplicate with MCP calls in the same session, surface branch/worktree context-switch cues and instant `< 20 ms` fix recall after failed commands, and can assemble compact deterministic handoff packets with `footnote pack`. Mark an existing record with `footnote --db <memory-db> memory-tag <id> --add binding` or `--add project-context`. To restore broad startup selection, run `footnote config set memory.startup_pack full`. Use `footnote --db <memory-db> memory-pack --full` for a one-time preview without handoffs.

The Memory hook can suggest a project fix when a failed test passes after an edit or a `fix:` commit lands, asks for a save after a lot of tool work even in a one-prompt session, offers the files the session edited as code anchors, and surfaces same-scope `possible_supersedes` hints when `footnote_remember` detects close overlap (`cosine > 0.80`). [What each agent supports](HOW-TO.md#a-footnote-memory-persistent-cross-session-agent-memory)

Near-duplicate project memories can be merged (`footnote memory-clean --merge --dry-run` / `--approve all`), stale renamed or deleted file/symbol anchors can be reviewed and fixed safely (`footnote memory-clean --stale-anchors` with `--reanchor`, `--supersede`, or reversible `--archive`), and `footnote memory-restore <id>` undoes any merge or archive cleanly. For irreversible hard erasure and index compaction, use `footnote memory-clean --purge <id>` (see [Erasing a memory](SECURITY.md#erasing-a-memory)). Global and personal memories are never sent to a model or merged. For an opt-in local end-of-session observer (`memory.observer`, off by default), enable it with `footnote config set memory.observer true` and run `footnote install --memory`. [Memory cleaning](HOW-TO.md#a-footnote-memory-persistent-cross-session-agent-memory)

Save personal memories with `"scope":"personal"`. Pages and prompts outside the local personal view omit these records. Open that view with `footnote memory-list --project personal`; review agent proposals with `footnote memory-review`. [Memory scope and access details](SECURITY.md#personal-scope)

When an agent's session has read external content, the preferences and replacements it saves wait for your review, and its other memories are labelled with the source. [Memories saved after external reads](SECURITY.md#memories-saved-after-external-reads)

### Agent skill layer

Footnote tracks suggested skill reads and script runs passively at `Stop` (zero tokens, across Claude Code, Codex CLI, and Antigravity transcripts; inspect with `footnote skills stats`) and stops suggesting a skill after 10 checked suggestions without a read (`footnote skills unmute` resets it). When you opt in to `memory.skill_rewrite` (off by default — `footnote options` prints its warning; in [BENCHMARKS.md](BENCHMARKS.md) one follow-up fix turn added 3 model calls: ~3× context in cache reads, ~2k cache-write tokens, and ~1k output tokens), agents gain `footnote_skill_edit` to adapt copies under `<state>/skills/agent/` with full revision history while leaving curated skills untouched:

- **Trials and rollback:** each live or approved edit starts a 5-use trial (`memory.skill_trial_uses`) and rolls back automatically as a new revision if script failures rise or reads fall below half.
- **Review holds and untrusted-content guard:** script edits, broad rewrites of `SKILL.md` or a reference file, and **all edits (including Markdown) from sessions that read untrusted external content** (web fetch/search, external non-Footnote MCP tools, `curl`/`wget`) are held as `pending` with line-by-line diffs shown in `footnote memory-review` and `footnote skills diff` until approved (`footnote skills approve`) or rejected (`footnote skills reject`). Edits without a known session also wait for review if any recent session is marked untrusted. [Agent skill edit security](SECURITY.md#agent-skill-edits)

### Connect your agent

`footnote install` auto-detects Claude Code, Codex CLI, Antigravity CLI (`agy`, `~/.gemini/config` and T3 Code isolated providers), Grok, and DeepSeek Harness. It never overwrites existing entries and backs up every file it touches.

For any other MCP host (Cursor, Windsurf, Zed, VS Code, Cline):

```json
{
  "mcpServers": {
    "footnote": {
      "command": "/absolute/path/to/footnote",
      "args": ["--db", "/absolute/path/to/knowledge.db", "mcp"]
    }
  }
}
```

---

## What it does

Stacking separate MCP servers adds their tool schemas to your agent's context on every turn. **Footnote** packs four local, toggleable (`footnote config`) modules into one Rust binary with a default MCP tool list of **10 tools, 3,881 B** (cap 4,000 B, enforced by a test):

| Module | What you get |
|---|---|
| **Library** | Hybrid search (Tantivy BM25 + URL path-slug indexing + French elision `footnote_subword_v2` + local int8 ONNX or opt-in Vulkan GPU embeddings) over Markdown, text, Office docs (`.docx`/`.pptx`/`.xlsx`/`.xls`/`.ods`), native PDFium PDFs, local folders (`footnote corpora index`), read-only `.db`/`.fnbundle` imports, and crawled docs (`footnote docs add`, or strictly offline via `library.crawler_enabled = false`), backed by a global content-addressed embedding cache. Every hit carries file, line, SHA-256, and `current`/`stale` freshness. |
| **Memory** | Persistent per-machine agent memory (preferences, decisions, fixes, handoffs) with 1-hop associative recall, deterministic auto-anchoring, joined cross-product lookup (`footnote_recall(all: true)`), unified hook + MCP budget & shared shown-log, branch/worktree switch cues, failed-command fix recall, stale-anchor sweeper, Skills auto-discovery & Antigravity/Claude/Codex outcome tracking, and `footnote pack`. No second LLM reads your chat. |
| **Code** | Compiler-backed SCIP code graph (`rust-analyzer`, `scip-typescript`, and `scip-python`) with tree-sitter fallback: definitions, callers/callees, graph-first reads (`footnote_code(op="read")`), `code-impact --diff`, the impact radius of each edit shown to the agent before it lands, `code-map`, on-demand Inputs & Outputs map (`footnote code-io`), `footnote grep`, and deterministic repo checks (`footnote readiness`). |
| **Lean** | Shell output compaction (`footnote run`, `footnote hook lean`) with reversible raw handles (`footnote output <id>`), Antigravity `read_file`/`view_file`/`grep_search` interception + unchanged re-read guard, Turn-1 prefix bloat audit (`footnote audit-prefix`), opt-in Lean B write-less rules (`memory.lean_rules`), and local usage tracking (`footnote usage` with bundled offline LiteLLM pricing, `footnote gain`). |

The **Windows Desktop Launcher** (`footnote-launcher.exe`, launcher process tray idle RAM **11.4 MB**, **0** background WebView2 processes; the engine processes `footnote.exe` are not included and are measured in INF-35: about 280 MB once the embedding models are loaded, held once by the shared daemon) bundles all four modules plus an opt-in global Quick Palette (`Ctrl+Shift+Space`), Library offline crawler toggle, local folder indexer, read-only `.db`/`.fnbundle` import & safe 2-click Clear missing sweep, Skills prerequisites/sync & review workbench with diff & provenance, side-by-side Code Inputs & Outputs map, and a Usage Lean B toggle with clickable 4-bar effort pictogram.

---

## Measured proof

Every result below comes from the verified scorecard in [`BENCHMARKS.md`](BENCHMARKS.md). It was measured on the shipped binary, through a resident MCP session, with both local embedding models (`bekko-a8m` multilingual + `gte-small` English, int8 quantized). Each ID names the row that holds the full table and its caveats.

### Retrieval quality (nDCG@10)

| Benchmark | Language | BM25 baseline | Footnote |
|---|---|---:|---:|
| SciFact (300 queries) | EN | 0.665 | **0.747** |
| NFCorpus (323 queries) | EN | 0.325 | **0.368** |
| Alloprof (2,316 queries) | FR | - | **0.473** |
| Syntec (100 queries) | FR | - | **0.795** |
| Mixed EN + FR (3,039 queries) | EN + FR | - | **0.489** |

- Blending two small models beats a single-model hybrid by 0.012 to 0.019 nDCG@10 ([embedding model comparison](BENCHMARKS.md#embedding-model-comparison)). Rejected experiments are in [`bench/DECISION.md`](bench/DECISION.md).
- Stripping French elisions before stemming lifts Alloprof hybrid nDCG@10 from 0.4741 to 0.4824 ([`LIB-45`](BENCHMARKS.md)).
- Memory recall on LongMemEval-S reaches 0.978 any@5 ([`M1`](BENCHMARKS.md)).
- Associative recall lifts multi-decision all@4 from 0.000 to 1.000 ([`MEM-25`](BENCHMARKS.md)).
- On a frozen French and French/English set, memory recall hits 0.9250 any@5 with no scope or superseded leaks ([`MEM-31`](BENCHMARKS.md)).
- Against three other local memory tools on one machine, Footnote led nDCG@10 on all 5 sets, but its index builds are slower ([`L2`, `L5`](BENCHMARKS.md)).
- On 60 blind docs-search queries, Footnote scores 0.8926 nDCG@5 and beats two other docs-search tools ([`DOC-22`](BENCHMARKS.md), [ADR 0009](docs/adr/0009-docs-search-url-slugs-and-sealed-final.md)).

### Speed & token compaction

- Median hybrid search time is 20 ms at 5k chunks and 52 ms at 100k chunks ([`L3`](BENCHMARKS.md)).
- Vector scans run 2.78x to 3.33x faster with AVX2, and multi-threading adds up to 2.61x ([`INF-26`, `INF-30`](BENCHMARKS.md)).
- Searching 24 corpora at once drops from 363 ms to 100 ms ([`INF-21`](BENCHMARKS.md)).
- Office files are extracted in 0.02 ms and digital PDFs in under 0.71 ms, with no Python ([`LIB-44`, `LIB-46`](BENCHMARKS.md)).
- A shared embedding cache cuts re-embedding by 44.2% on a typical docs upgrade ([`INF-32`](BENCHMARKS.md)). The optional Vulkan GPU path is available; no speed-up is claimed until it has a [`BENCHMARKS.md`](BENCHMARKS.md) receipt.
- Windows hooks run in 16.4 to 19.3 ms and launch no `git.exe` ([`INF-22`](BENCHMARKS.md)).
- Session-start injection shrinks by 57.1% with no repeat deliveries ([`HOOK-BUDGET`](BENCHMARKS.md)).
- Graph-first code reads cut pre-edit tokens by 93.5% ([`LEAN-C1`](BENCHMARKS.md)).
- Skill suggestions reach 94.4% accuracy with no false triggers on plain prompts ([`LEAN-18`](BENCHMARKS.md)).
- The launcher tray process idles at 11.4 MB, down 96.3% from 306.2 MB ([`INF-29`](BENCHMARKS.md)). This is the launcher process only: the engine measures about 280 MB once the embedding models are loaded, held once by the shared daemon ([`INF-35`](BENCHMARKS.md)).
- The lexical engine answers in 3.0 ms where SQLite FTS5 needs 423 ms, at 1M documents ([`L4`](BENCHMARKS.md)).
- The docs crawler turns pages into Markdown 35.5% faster than the pipeline it replaced ([`L6`](BENCHMARKS.md)).
- `footnote run` keeps 100.0% of failure markers (99 of 99) while saving 22.5% to 88.8% of bytes ([`T8`](BENCHMARKS.md)). Opt-in Lean B write-less rules (`LEAN-B`) stay off by default.

---

## Architecture

![Footnote One Architecture](docs/architecture/footnote-overview.png)

*Source: [docs/architecture/footnote.c4](docs/architecture/footnote.c4) (LikeC4) · Editable export: [docs/architecture/footnote-overview.drawio](docs/architecture/footnote-overview.drawio)*

---

## Philosophy

1. **Verifiable over magical.** An agent that "remembers" is only trustworthy if it tells you *where* a fact came from and whether the source file changed since indexing.
2. **Local-first, zero cloud, zero telemetry.** SQLite + Tantivy + local CPU embeddings inside the binary. Your documents are strictly **read-only** for agents; every MCP call is appended to a local HMAC-chained audit log.
3. **Token sobriety.** Fixed prompt overhead is re-read on every turn. Footnote keeps its MCP `tools/list` under 4,000 bytes, compacts noisy test/build/git output without hiding errors or edit anchors, and triggers session handoffs before huge contexts burn your budget.
4. **Measured before shipped.** Changes to retrieval, chunking, or compaction only land if they beat a decision rule written down *before* running the benchmark. Failed experiments stay in the log.

---

## Security & network honesty

Footnote assumes retrieved text is **untrusted data** that may contain prompt injections:

- **Read-only corpora:** No MCP tool can write to your documents; memory write tools refuse any document database.
- **Network calls:** Search, memory, code graph, and MCP tools stay offline (and `footnote usage` reads the bundled offline LiteLLM snapshot) except for:
  1. Explicit commands you run: `footnote models install`, `footnote gpu enable`, `footnote update --check`, `--download`, `--refresh-plugins`, or `--from` (which refreshes already-installed plugins automatically unless `--no-refresh-plugins` is passed, never installing new plugins; Windows installer and Launcher upgrades do the same while keeping pinned Ed25519 signature, SHA-256, manifest, and `policy.json` checks), `footnote usage --sync-prices`, `footnote docs add`, `footnote docs refresh`, `footnote docs install <url>`, `footnote crawl`, `footnote docs auto <project> --yes` (only after you agree for that project; it asks `crates.io`, `pypi.org`, `registry.npmjs.org` and `pkg.go.dev` where a library's docs live, then crawls them), and `footnote code-index --deep` (runs an indexer install command only if you confirm or pass `--yes`).
  2. The Launcher's automatic update check: one request to GitLab's releases 4 s after it opens and every six hours, sending nothing about you or your data. Turn it off with `footnote config set launcher.update_check false` or the switch in the Launcher's Options; the update button and `footnote update --check` still check on demand.
  3. Optional live fetch-on-miss in `footnote find` (and MCP `footnote_recall` with `all=true`): when cached docs have no strong match, it fetches up to 3 in-scope pages (honoring `robots.txt`, never sending your query text). With more than two corpora it does so only when the whole library found fewer hits than you asked for, and only from the (at most two) corpora whose name or site the query mentions. `find` answers with the best `limit` hits of all corpora together. Set `FOOTNOTE_NO_LIVE_FETCH=1` — or `footnote config set library.crawler_enabled false` (also a toggle in Launcher Library) — to block both doc crawls and live fetches completely.
  4. Memory cleaning, every 7 days at a session start: Footnote asks your own agent's model, through that agent's CLI and sign-in, to tidy up to 400 project memories (each cut to 300 characters; never conversations, global or personal memories). It is the one scheduled call that carries your content. Turn it off with `footnote config set memory.clean_days 0`.

  The full list, with where each call goes, is on the wiki's [Privacy and data](docs/wiki/Privacy-and-data.md#network-calls-and-how-to-turn-them-off) page.
- **Private local state.** Footnote restricts the state folder to your account. The daemon checks the connecting process's Windows user SID or Unix effective UID and requires both sides to prove they hold the same token using HMAC. Verify the tamper-evident audit log with `footnote audit verify`. New keyed records authenticate the full entry. See [audit log compatibility and verification limits](SECURITY.md#audit-log).

---

## Status & limits

**Available today:**
- Single-binary CLI + MCP server (`Library`, `Memory`, `Code`, `Lean`) on Windows x64 and Linux x64.
- Automatic hook & MCP registration for Claude Code, Codex CLI, Antigravity CLI (`agy`, including T3 Code), Grok, and DeepSeek Harness.
- Token/cost & missed-command telemetry (`footnote usage`, `footnote gain`) for Claude Code, Codex, DeepSeek Harness, and Antigravity.
  `footnote gain` reports observed Lean hook rewrite rates and pass reasons by agent. `footnote gain --missed` estimates coverage of completed transcript calls with the same rewrite rules. The rotating decision log stores tool and known program names, with command text excluded. Disable the Lean ledgers with `footnote config set usage.lean_log false`.

**Work in progress / known limits:**
- **Desktop Launcher (`apps/launcher`, Tauri 2):** ships in the Windows installer with the engine ([installer/README.md](installer/README.md)) and builds from source ([apps/launcher/README.md](apps/launcher/README.md)).
- **macOS prebuilt releases:** not in CI yet (build from source with Cargo).
- **Managed Windows / App Control:** unsigned local `.exe` builds can be blocked by corporate policies; use the hardened Docker image ([DOCKER.md](DOCKER.md)), MCP server and memory hooks included, or Footnote inside WSL 2 for your Windows agents ([WSL.md](WSL.md)). In Docker and WSL, `footnote personal` (DPAPI) is not available.
- **Encrypted memory store (`--features encryption`):** experimental pure-Rust SQLCipher v4 provider (`footnote-sqlcipher-rust`, zero OpenSSL/Perl/NASM build deps). `footnote personal` is Windows-only for now; Linux builds the SQLCipher crate only. Agent transcripts on disk remain plain text.
- **French & English lexical analysis (`footnote_subword_v2`):** strips 13 French elision prefixes before English stemming, outperforming Snowball French dual-stemming on both pure French (`Alloprof FR`) and mixed EN/FR corpora while keeping code identifiers and English bit-exact.

---

## Support

Questions, bugs and ideas: [GitLab issues](https://gitlab.com/johanproust/footnote/-/work_items). Security problems: private reporting, see [SECURITY.md](SECURITY.md). Contributing: [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Apache-2.0. See [LICENSE](LICENSE), [NOTICE](NOTICE), and [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
