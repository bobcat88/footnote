# Footnote — Setup & Testing How-To (Linux & Windows)

This guide is written for **both humans and AI coding agents** (Claude Code, Codex CLI, Antigravity CLI, Cursor, Windsurf, Zed, Cline). Point an LLM at this file and ask it to set up or verify Footnote on Linux or Windows.

---

## Instructions for AI Agents Following This Guide

If you are an LLM setting up or testing Footnote on a user's machine:

1. **Detect OS and shell first** (`uname -s` on Linux/macOS; `$PSVersionTable` on Windows). Never mix POSIX and PowerShell syntax in one command.
2. **Preview before mutating agent configs:** always run `footnote install ... --dry-run` first and show the user which files will be edited. Footnote backs up every file it touches (`*.footnote-backup`) and never overwrites an existing `footnote` entry.
3. **Never pollute live user state during tests:** set `FOOTNOTE_STATE_DIR` to a temporary folder for every smoke test.
4. **Trust check before Rust `code-index`:** on Rust workspaces (`Cargo.toml`), `rust-analyzer scip` compiles build scripts and proc-macros. Only run `footnote code-index` on repositories the user trusts.
5. **Report concrete verification results** (pass/fail per step, binary path, OS, and any error output verbatim).

---

## 1. Prerequisites

| Requirement | Linux | Windows | Needed for |
|---|---|---|---|
| **Rust 1.101+** (`rustup`) | `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \| sh` | `winget install Rustlang.Rustup` | Building `footnote` from source |
| **C toolchain / linker** | `sudo apt install build-essential` (or distro equivalent) | Visual Studio Build Tools (Desktop C++ workload) | Linking Rust + SQLite / tree-sitter |
| **Git** | `sudo apt install git` | `winget install Git.Git` | Cloning the repo and `git` integration tests |
| **Node.js + npm** *(optional)* | `sudo apt install nodejs npm` | `winget install OpenJS.NodeJS.LTS` | Compiler-grade Code graphs for TS/JS (`scip-typescript`) and Python (`scip-python`) |
| **Python 3.11+** *(optional)* | `python3 --version` | `python --version` | Scanned/diagram PDF & raster image OCR fallback only (`requirements-extract.lock`, Pillow 13.0+) — **not** needed to build, install models, extract digital PDFs or Office docs natively, or run Memory, Code, or Lean |

> **Note on optional encryption builds:** default builds need no OpenSSL or Perl. Building with `--features encryption` adds pure-Rust SQLCipher v4 (`aes`/`cbc` page encryption) plus Windows DPAPI with no OpenSSL or Perl required.

---

## 2. Build & Install the Binary

### Linux (bash / zsh)

```bash
git clone https://gitlab.com/johanproust/footnote.git
cd footnote
cargo build --locked --release

mkdir -p "$HOME/.local/bin"
cp target/release/footnote "$HOME/.local/bin/footnote"
chmod +x "$HOME/.local/bin/footnote"

# Add to PATH if not already present:
export PATH="$HOME/.local/bin:$PATH"
# Persist in ~/.bashrc or ~/.zshrc:
#   echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc

footnote --version
```

### Windows (PowerShell 7 / `pwsh`)

```powershell
git clone https://gitlab.com/johanproust/footnote.git
Set-Location footnote

# Keep sccache if you use it. Only if the build fails with `os error 206` or `sccache: error:`,
# run `$env:RUSTC_WRAPPER = ''` and build again.
cargo build --locked --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE); see 'Docker (when Windows blocks local builds)' below" }

$binDir = "$env:LOCALAPPDATA\Programs\footnote"
New-Item -ItemType Directory -Force -Path $binDir | Out-Null
Copy-Item .\target\release\footnote.exe "$binDir\footnote.exe" -Force

# Add to current session PATH (and optionally persist to User PATH):
$env:PATH = "$binDir;$env:PATH"
# [Environment]::SetEnvironmentVariable('Path', "$binDir;" + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')

footnote --version
```

### Upgrading & Rollback (Zero-Downtime)

After pulling updates and running `cargo build --locked --release`:

```bash
# Linux
footnote update --from ./target/release/footnote
# Windows
footnote update --from .\target\release\footnote.exe
```

`footnote update` verifies the new binary runs, keeps the previous binary beside it (`footnote.replaced-*`), and swaps cleanly even while agents are active. Run `footnote rollback` to revert. User data lives outside the binary folder (`~/.local/state/footnote` on Linux, `%LOCALAPPDATA%\footnote` on Windows, or `$FOOTNOTE_STATE_DIR`) and is never touched by updates.

### Docker (when Windows blocks local builds)

Windows **Smart App Control** or a managed **WDAC / AppLocker** policy stops `cargo build` at the first build script (`os error 4551`). Run Footnote in a hardened Linux container instead (Docker Desktop, WSL 2 backend); one daemon serves all your agents, MCP server and memory hooks. Everything is in **[DOCKER.md](DOCKER.md)**: install, agent registration, any other MCP host, daily use, update, backup and restore, and the limits.

```bash
cp .env.example .env              # then set FOOTNOTE_WORKSPACES (Windows: copy .env.example .env)
docker compose up -d              # builds the image, installs the models, starts the daemon
bash scripts/docker-agents.sh     # Windows: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\docker-agents.ps1
```

Or run it as a Linux program inside WSL 2 for your agents on Windows, one command from PowerShell (`scripts\wsl-agents.ps1`), fastest when your repositories live on WSL's own disk: **[WSL.md](WSL.md)**.

---

## 3. Install Local Embedding Models (Zero Python)

Hybrid retrieval blends Tantivy BM25 with two small local CPU models (~200 MB total, MIT-licensed, pinned revisions, SHA-256 verified on every load):

```bash
footnote models list
footnote models install bekko-a8m gte-small
footnote models use bekko-a8m gte-small
footnote models recommend --language fr --commercial   # filter by licence & language (see docs/MODELS.md)
```

- `models install` is one of the only explicit network commands in Footnote.
- Lexical-only search works without downloading any models.
- Full `licence × hardware × language` matrix and offline/BYO GGUF setups: [`docs/MODELS.md`](docs/MODELS.md).
- To add or switch signed ABI v3 GGUF runtime providers: `footnote plugins add-provider <folder> --yes`, `footnote plugins select <id>`, and `footnote plugins reset` (spec: [`docs/GGUF-PLUGIN-ABI.md`](docs/GGUF-PLUGIN-ABI.md)).

---

## 4. Connect Your Agent Harness

Always preview first with `--dry-run`, then apply without `--dry-run`.

### A. Footnote Memory (Persistent Cross-Session Agent Memory)

**Capture a fix after a test passes.** At the end of a Claude Code or Codex turn, the Memory hook can ask the agent to save one project fix when the same standalone test command failed and passed after a completed file edit in the same checkout. It offers repo-relative paths from the edit events, including paths already committed. The agent decides whether the fix is durable and which paths to save. Footnote reads the local transcript and keeps only the scan position, command fingerprints, timing and candidate relative paths in private hook state. Antigravity continues to use the periodic save and handoff requests.

**Ask by work, not only by prompts.** The periodic save request also counts finished tool calls. After `memory.every_steps` of them (25 by default, 0 turns it off) since the last request, the next Stop asks for a save even if fewer than `every_turns` prompts passed, so a one-prompt task that did a lot of work is asked once, not never. Any save, handoff or fix request restarts both counts, and at most one request is made per finished turn. Claude Code counts tool results and Codex counts command and file-change items from the local transcript; Antigravity counts its model steps. Lower the number to be asked more, raise it or set 0 to be asked less (`footnote options` lists the trade).

**Fix commits.** After a `git commit` command in the checkout, the next Stop reads the last 10 commits and asks once, per commit, to save a `fix` memory when a `fix:`, `fix(scope):` or `fix!:` commit was made since the session began. It does not ask again for files a test-recovery request already offered.

**Large diff slice cue.** Once per session, when the uncommitted diff in the checkout reaches `memory.diff_slice_lines` (400 lines by default, excluding lockfiles and generated files; `0` turns it off), the prompt hook adds a short reminder to check and commit the slice before continuing.

**Files the session edited.** Save, handoff and idle-handoff requests offer the files the session edited (repo-relative, inside the checkout, no hidden paths, at most 12) beside the working tree's changed files, so they can go in each memory's `code` field after the work is committed and `git status` is empty. The paths are kept in private hook state; file contents and command output are not.

**What each agent can do.** Claude Code and Codex run every signal above: Stop reads their transcripts. Antigravity runs the periodic save, handoffs (via `PLANNER_RESPONSE` tokens/timestamps), the work count, and `transcript.jsonl` scanning for skill reads, script runs, `footnote_skill_edit` requests, and unread-skill muting; its `Stop` hook still skips `fix_capture` (`test-recovery` / `fix-commit` / session-edited files, though the working tree's `git status` still applies). Grok and DeepSeek Harness register the same hooks through their Claude Code bridge, but their transcripts are not verified here, so assume the periodic save only. Not seen by any agent: a session that never reaches Stop, tool calls made by a subagent inside the session, Codex MCP and web-search calls (not counted as work), and files changed by shell commands (counted as work, not listed as edited).


Registers `footnote-memory` MCP server, session/prompt hooks (`footnote hook`), and `/remember` across detected agents (Claude Code, Codex CLI, Antigravity `agy`, Grok, DeepSeek Harness). Claude Code profiles kept with `CLAUDE_CONFIG_DIR` get the same setup in their own `settings.json` and `.claude.json`: the variable's folder, and any other `~/.claude*` folder holding both `projects/` and `.claude.json`, so a profile is found even when the installer runs without the variable. `footnote status` lists each one as `claude-code (<folder>)`. On each prompt, recall also checks code-anchored memories for any file paths or symbols named in the prompt (prioritizing past `fix` records), and logs recall hits, misses, and skips in `memory-hook/activity.jsonl` (ids and reasons only, never prompt text) while `memory.activity` is on.

**Optional strict prompt-recall floor (`cos_floor` in `memory.json`).** By default, `cos_floor` is `null` (`Off` — push-or-pull and the `1,200 B` turn budget already filter weak hits). To turn on model-calibrated noise suppression at `0 ms` extra latency and `0 B` RAM, set `"cos_floor": "auto"` in `<state>/memory.json` (or a fixed number in `[-1.0, 1.0]`). `"auto"` resolves to `0.65` for the **shipped MIT pair (`bekko-a8m + gte-small`)** (`top1_cosine` AUROC `0.9292`, `86.7%` negative abstention, `13.3%` FTR, `0.8833` `any@5`, `ADR 0006`) and to `0.48` for opt-in **`jina-v5-nano`** (`top1_cosine` AUROC `0.9581`, `80.0%` negative abstention, `20.0%` FTR, `0.9250` `any@5`, `0.8000` FR->EN `any@5`; `BENCHMARKS.md` `MEM-37`). Uncalibrated custom models resolve to `null` (fail safe) unless `"cos_floor"` is set in their `manifest.json`. Leave `cos_floor` as `null` in lexical-only mode or when high recall matters more than prompt quietness.

If you previously used standalone Gemini CLI, run `footnote uninstall --memory --lean` and then reinstall Footnote to clean up its old entries. Antigravity CLI uses `~/.gemini/config`.

```bash
footnote install --memory --dry-run
footnote install --memory
```

To repair one agent, use `footnote install --memory --agent codex`. Use the agent ID shown by `footnote status` for the exact profile you want to reconnect.

Optional skill suggestions (off by default): index the skills of one theme (at most 100), then switch the option on. On each prompt the hook extracts the task sentence (skipping pasted logs and code) and adds at most 2 skills (name, path, one line) when the top match passes the meaning gate (`dense_cosine >= 0.65` with resident models) or holds 40% of the prompt's topic words (held-out at 100 skills: 88.9% right lexical, 94.4% right hybrid, 2.8% wrong, 0% on plain prompts; `BENCHMARKS.md`).

```bash
footnote skills sync            # discover local Claude/Codex/Agents/Antigravity/T3 Code skill folders
footnote skills index web ~/.claude/skills/transitions-dev ~/.claude/skills/impeccable
footnote config set memory.skills true
footnote skills list            # themes switched on; `footnote skills remove web` switches one off
footnote skills stats           # per skill: times suggested, read by the agent, script runs and failures
```

In the Windows Launcher (**Skills** tab), a Prerequisites strip shows `memory.skills` and any detected local skill themes not yet indexed, with one-click **Enable** / **Sync**.

While `memory.activity` is on (the default), the hook records what the agent did with each suggested skill: whether it read the `SKILL.md`, and how the skill's scripts ran. It reads only the agent's session file, and only the part written since its last check. The log at `memory-hook/skill-outcomes.jsonl` holds skill names, themes, projects and counts, never a prompt, path or command. It costs no tokens. Session files are read for Claude Code, Codex (its rollout file, which Codex names in the hook payload), and Antigravity (`transcript.jsonl` `PLANNER_RESPONSE` / `GENERIC` steps). Other agents log only the suggestion.

A skill suggested 10 times without ever being read is muted: it is no longer suggested, and the theme's next match can take its place. This costs no tokens either. Only suggestions in sessions whose file Footnote can read count toward the 10, so agents whose files it cannot read never mute a skill. `footnote skills stats` lists muted skills. `footnote skills unmute <name>` brings one back, and only unread suggestions after that count toward a new mute.

**Agent skills.** A skill can have an agent version: a copy adapted from use, suggested in place of the curated skill of the same name. A version made for one project is used in that project only, before the version for every project. The curated folder is never written. The first change copies it, leaving out files whose names start with `_` or `.`, and every revision is kept in full.

```bash
# Change a skill for one project (JSON on stdin: path inside the skill folder -> new text, null deletes the file)
echo '{"SKILL.md": "..."}' | footnote skills revise css-transitions --project my-app --reason "this repo uses View Transitions"
footnote skills revisions css-transitions --project my-app   # every revision, with the live one
footnote skills restore css-transitions 1 --project my-app   # make revision 1 live again, as a new revision
footnote skills drop css-transitions --project my-app        # back to the curated skill; revisions are kept
footnote skills list            # agent skills too, with `behind` when the curated skill changed since the copy
```

**Memory health.** Handoffs and session notes leave recall on their own once past their lifetime: `memory.handoff_ttl_hours` (48, counted from the save time) and `memory.session_ttl_days` (14). The daemon checks when it starts and once a day; the Launcher's Memory screen shows the last check and has a **Run now** button. Retired memories stay as history; global and personal memories are never retired.

```bash
footnote memory health --dry-run             # what it would retire; changes nothing
footnote memory health                       # retire now (add --handoff-ttl <hours> to override for one run)
footnote config set memory.handoff_ttl_hours 72
```

**Model ladder.** Footnote can tell which provider your agent host runs under (from the MCP client name, then the host's environment) and hold that provider's ordered model ladder, cheapest to strongest. A host it cannot recognise uses `routing.provider` (`auto` by default, meaning none). You set the ladder in `routing.json` in the state folder; none ships, so an unset ladder is empty. The `footnote_route` MCP tool runs in shadow mode: it classifies a task's tier, returns an advisory model/provider without enforcing, and logs the decision to `routing.jsonl`.

```bash
footnote config set routing.provider openai   # anthropic, openai, google or auto
# routing.json: {"ladders": {"openai": ["<cheapest model>", "<next>", "<strongest model>"]}}
```

**Opt-in `SessionEnd` observer.** Set `footnote config set memory.observer true` and run `footnote install --memory` to let a local OpenAI-compatible model (`127.0.0.1:11434` by default, configured via flat `observer_endpoint` / `observer_model` keys in `memory.json`) review a finished Claude Code or Codex session once and save up to 5 missed discoveries at zero agent-token cost. Off and offline by default (`memory.observer_allow_remote` is `false` unless you explicitly allow one HTTPS `observer_remote_host`).

**Permanent erasure.** `footnote memory-clean --purge <id>` (repeatable) permanently deletes a memory, rebuilds FTS5 and Tantivy indexes, removes matching `embed-cache.db` entries, vacuums both databases, and verifies no copy remains (fails closed while another process holds the store open; `footnote memory-clean --compact` reruns index rebuild and vacuum alone). See [SECURITY.md](SECURITY.md#erasing-a-memory).

**Memory cleaning.** Every 7 days, the next session start uses Claude Code with Haiku, when selected, to review stale project memories: finished work, decisions a later memory replaces, repeats. With Codex selected, cleaning invokes the Codex CLI LLM via `codex exec` when `codex` is on `PATH`; only when it is absent does it fall back to local rules. Those rules retire exact duplicates, handoffs older than `memory.handoff_ttl_hours` (48) and session notes older than `memory.session_ttl_days` (14). A model review costs about 40k input tokens on your subscription, and never sends conversations or global memories. A failed run (no tokens left, CLI missing) is retried the next day, up to 7 times. `footnote status` shows the next run and any warning.

```bash
footnote memory-clean --dry-run              # what it would retire, and why
footnote memory-clean --agent codex          # use Codex if installed; keep this choice for later runs
footnote memory-restore 354                  # bring one back
footnote config set memory.clean_days 0      # turn the schedule off
```

**Merging near-duplicates.** The same saved fact in different words, or a series of handoffs on one topic, crowds recall. `footnote memory-clean --merge` finds clusters of project memories of one scope and kind that share many words, asks the same tool-free agent to merge the ones that state the same thing, and checks every answer in code: a group needs two or more distinct memories of one project scope and one kind, so an id the agent was not sent, a global or personal memory, or a group that mixes scopes is dropped. The merged memory carries the union of the sources' tags and code anchors (a group whose union would pass 10 tags or 20 anchors is refused, not trimmed), and the sources are kept as history, marked superseded. Global and personal memories are never sent and never merged. Only clusters of near-duplicate project memories are sent, each memory in full (a memory over 800 characters is not a candidate); a scheduled run saves a proposal for approval unless `footnote config set memory.clean_merge false`. Retired and merged memories count together against the 15% cap of live memories: a run over it changes nothing.

```bash
footnote memory-clean --merge --dry-run      # proposed groups: source ids and text, replacement, tags and anchors; changes nothing
footnote memory-clean --merge --approve all  # apply the pending groups (or --approve 1,3 to skip group 2)
footnote memory-clean --merge                # show the pending proposal, or ask the agent to prepare one
footnote memory-restore 388                  # any source id: undoes that whole merge, the sources come back and the merged memory is retired
```

Recall shows only the first 500 characters of a memory, so a long merged memory hides its end from the excerpt; the agent reads the rest with `footnote_get` (tested in `tests/memory_clean_merge_recall.rs`).

**Letting agents change skills (opt-in).** `footnote config set memory.skill_rewrite true` gives agents the `footnote_skill_edit` tool. It costs agent tokens: one extra turn for each change, and later sessions re-read the changed skill; `footnote options` gives the details. A change to Markdown files must pass the skill-check rules (description of at most 1024 characters, SKILL.md of at most 500 lines, links that resolve inside the skill). It goes live when it changes at most 6 lines of `SKILL.md`, or a quarter of it for a skill over 24 lines; renumbered steps and trailing spaces do not count. That is room for fixing one step, which is what the edit request asks for. A bigger rewrite waits for you, as does a change that touches anything else, such as a script; Footnote never runs it:

```bash
footnote memory-review                       # `skills_pending`: what changes, why, and the folder to read
footnote skills diff css-transitions         # the change line by line, against the version it would replace
footnote skills approve css-transitions      # serve it (add --project for a project's version)
footnote skills reject css-transitions       # refuse it; it stays in the history as rejected
```

**When agents are asked to change a skill.** With `skill_rewrite` on, the hook asks at most once per session, and only on evidence: the agent read a suggested skill and one of that skill's scripts then failed. This needs `memory.activity`, which is on by default, because it relies on the outcome log above. The request comes at the end of a turn, alone. It goes before the periodic save request, which then waits one Stop. The agent judges whether the skill was wrong or its own code was. If the skill was right, it changes nothing.

What one request costs:
- **The request text:** about 560 characters, roughly 150 tokens.
- **The extra agent turn:** the agent re-reads its whole context, at the prompt-cache price when the cache is warm, may read the skill, and writes the full text of any file it changes. Measured on two real Claude Code sessions (Sonnet 5.5), the request caused 3 more model calls:
  - at a 40k-token context: 121k tokens read from the cache, 2k written, 0.8k output;
  - at a 148k-token context: 444k read, 2k written, 1k output.

  That is about 3 times the context in cache reads. Where a cache read costs a tenth of a fresh input token, that is about the price of sending 30% of the context once as fresh input, plus about 1k output tokens (see `BENCHMARKS.md`).
- **Later sessions:** they read the changed skill when it is suggested.

**Trials.** Each agent edit that goes live, or that you approve, is on trial against the version it replaced. For a first edit, that is the curated skill. Once the edit has been suggested `memory.skill_trial_uses` times (5 by default), the next Stop compares those suggestions with the last 5 of the version it replaced. If the edit's scripts fail more often, or it is read less than half as often, it is rolled back as a new revision; otherwise it is kept. A trial costs no tokens: it only reads the outcome log. Trials run only while `skill_rewrite` is on, and your own `revise`, `restore` or `drop` ends one. With 5 uses this catches clear regressions, not small ones; it is a guardrail, not a statistical test. `footnote skills stats` lists the trials in progress, and `footnote skills revisions <name>` shows each verdict with its counts.

### B. Footnote Lean (Shell Compaction, Token Accounting & Prefix Audit)

Installs the fast `PreToolUse` hook (`footnote hook lean`) so eligible shell commands (`cargo`, `git`, `pytest`, `jest/vitest`, `rg/grep`, linters, `gh`, and builds and listings such as `npm ci`, `npx tauri build`, `uv sync`, `make`, `ls` and `find`) automatically run through `footnote run` with reversible handles. Agents rarely send one bare command, so each part of a compound line is handled on its own: `cd x && cargo test 2>&1 | head -40` becomes `cd x && footnote run -- cargo test 2>&1 | head -40`, and `Set-Location x; git status && git diff` gets both `git` parts wrapped. Every other byte is kept, so `&&`, `||` and `;` behave as before. A part is left alone when its output goes to a file or it pipes into anything but `head`, `tail` or `Select-Object -First/-Last` with a line count. Before `tail` and `-Last` it runs as `footnote run --no-footer`, so the closing `[footnote: …]` note does not take one of the last lines. When the part sends stderr elsewhere (`2>/dev/null`, `2>$null`, `2>err.txt`) it runs as `footnote run --raw-stderr`, which leaves the program's stderr out of the filtered output so the redirect still applies. Global options such as `git -C <dir>` and `cargo +nightly` are skipped when finding the subcommand, and so are the bash keywords that can start a part (`then`, `do`, `else`, `time`). A part holding a subshell, script block, `$(…)` or input redirect is left alone, and the parts around it are still rewritten: in `if ($LASTEXITCODE -eq 0) { cargo test }` followed by `git push`, only the `git push` line is wrapped. Commands that wait on the user or keep running are never wrapped: `git commit` without a message, `git rebase -i`, `git add -p`, dev servers (`npm run dev`, `npx vite`) and followed logs (`docker logs -f`). A line with a heredoc, here-string or backtick is left whole, and so is a loop whose output is piped or redirected (`done | grep x`). In PowerShell `ls` is `Get-ChildItem`, so it is wrapped only in bash. On Windows `footnote run` finds the program on `PATH` the way the shell does, so `npx` and `npm` (`.cmd` shims) start, and `find` is the shell's `find`, not `C:\Windows\System32\find.exe`. Claude Code's `Bash` and `PowerShell` tools, Codex and Antigravity get the same rules. In Claude Code it also sees `Read`: a whole-file read of a file over 500 lines that `footnote code-index` indexed is answered with the file's outline (definitions and line ranges), and the agent then reads only the part it needs with `offset` and `limit`. A whole-file read of a file the graph does not index (a log, a JSON dump, a CSV) that reaches 2,000 lines or 128 KiB gets its size, line count and first and last lines instead, with a note to page it or search it with Grep; a file you named or attached in the session, an image, a PDF and a notebook are left alone (#645):

```bash
# Preview, then wire Memory + Lean + User PATH in one command:
footnote install --memory --lean --add-to-path --dry-run
footnote install --memory --lean --add-to-path
# If migrating from RTK, preview cleanup of legacy hooks, MCP entries and the Codex RTK rule:
footnote install --lean --remove-rtk --dry-run
footnote install --lean --remove-rtk
```

**Reading a stored handle.** A shortened run ends with `full: footnote output h-<id>`. The full text is kept for 24 hours (at most 200 handles, at most 512 MiB total; 8 MiB kept in memory per handle, spooled streams capped at 64 MiB each, never when a credential is detected in it). `footnote output <id>` prints it all; `--grep <regex>` keeps the matching lines; `--head N`, `--tail N` and `--lines a:b` take a slice. The most useful part of a failed build or test log is usually at the end, in blocks that repeat, so there is also a search by block:

```bash
footnote output h-a1b2c3d4e5f6 --search "panicked at"          # plain substring, case-sensitive
footnote output h-a1b2c3d4e5f6 --search "E0[0-9]+" --regex     # regular expression
footnote output h-a1b2c3d4e5f6 --search "timeout" --skip 12    # next page
```

`--search` cuts the text into blocks: a `---- <test> stdout ----` section, a pytest `____ test ____` section, a Rust panic with its note and backtrace, a rustc or cargo `error`/`warning` with its `-->`, `|`, `= note` and `= help` lines, a Python `Traceback`, and any other line on its own. A block that holds the pattern is a hit. Hits come back newest first, and a block that repeats is printed once, as `x14 (first at line 40)`, with the lines of its newest occurrence. Two hits count as the same block when they are equal after removing what changes between runs: colour codes, timestamps and clock times, durations such as `0.12s` or `35ms`, thread ids (`ThreadId(7)`, `thread 'x' (4121)`), process ids, hexadecimal addresses, hashes of 16 or more hex digits (including `::h<hash>` symbols) and temp-folder names. Other numbers, such as line numbers, are kept, so a panic at another line is another block. A page holds at most 16 KiB of text (always at least one block), a block is cut after 40 lines (the result gives the `--lines` range for the rest) and a line after 300 characters. The reply says how many blocks matched (`blocks`), how many hits they cover (`matches`) and, when more follow, the `next_skip` to pass as `--skip`. `--search` cannot be combined with `--grep`, `--head`, `--tail` or `--lines`. It refuses text over the 8 MiB store cap or text that looks like a credential, which the store never keeps.

Experimental write-less rules (`rules/lean/LEAN-B.md`, off by default until benchmarked): `footnote config set memory.lean_rules true` injects a shorter `SessionStart` digest generated by `render_lean_rules_for` (`src/hook/budget.rs:1298-1333`) with the code ladder, never-cut list, and reply prose rules once at `SessionStart`, while `rules/lean/LEAN-B.md` is the full reference contract checked by a unit test (`src/hook/tests/budget.rs:1659`); `footnote config set memory.lean_prose off|lite|full|ultra` picks the reply prose level (`off` injects code rules only, and durable text such as docs, commits, and PR bodies always stays in complete prose).

Local usage and savings accounting work offline out of the box across Claude Code, Codex, Antigravity, and DeepSeek Harness:

```bash
footnote --help                 # commands grouped by Setup & Status, Library, Memory, Code, Lean & Usage
footnote usage --days 7         # prices tokens locally using the bundled LiteLLM snapshot
footnote usage --sync-prices    # optional: refresh local litellm_prices.json from LiteLLM
footnote gain --missed          # Lean rewrite savings + uncovered shell command candidates
```

### C. Footnote Library (Local Notes, PDFs & Shared Docs Cache)

Index a local folder of Markdown, text, or PDF files:

```bash
# Linux
mkdir -p "$HOME/.footnote"
DB="$HOME/.footnote/knowledge.db"
footnote --db "$DB" index --root "$HOME/notes" --allow "$HOME/notes"
footnote --db "$DB" rebuild-embeddings
footnote --db "$DB" install --dry-run
footnote --db "$DB" install
```

```powershell
# Windows
New-Item -ItemType Directory -Force -Path "$env:USERPROFILE\.footnote" | Out-Null
$DB = "$env:USERPROFILE\.footnote\knowledge.db"
footnote --db $DB index --root "$env:USERPROFILE\notes" --allow "$env:USERPROFILE\notes"
footnote --db $DB rebuild-embeddings
footnote --db $DB install --dry-run
footnote --db $DB install
```

Re-running `index` skips files whose size and timestamps match the last run and re-hashes about 1 in 16 of them each time. After files were rewritten with their old modification time restored (some sync tools, `touch -r`), or for a verified full pass, add `--rehash` to read and hash every file: `footnote --db "$DB" index --root "$HOME/notes" --allow "$HOME/notes" --rehash`. The report's `hashed` then equals the number of files scanned, and `previous_scan_partial` reports whether the previous scan of that root failed or was interrupted mid-run.

Index any local folder directly into `<state>/corpora/` offline (or use the Launcher Library **Index local folder** / read-only **Import** buttons for existing `.db` or `.fnbundle` corpora), add shared crawled docs once per machine, and keep stale entries tidy:

```bash
footnote corpora index ./docs                       # index a local folder offline and register it
footnote corpora index ./docs --no-embed            # keyword index only, skip background embeddings
footnote docs add https://docs.rs/rusqlite/latest/rusqlite/ --site rusqlite
footnote docs list
footnote corpora prune --missing --dry-run          # preview gone registrations (keeps Unreadable drives)
footnote corpora prune --missing                    # unregister confirmed-missing paths; .db files stay on disk
```

To keep Library strictly offline (blocking `docs add`, `docs refresh`, `docs auto`, `crawl`, and live-fetch-on-miss), toggle **Offline (crawler off)** in Launcher Library or run:

```bash
footnote config set library.crawler_enabled false
```

The Launcher Library's 2-click **Clear missing** broom pill matches `corpora prune --missing`: unplugged drives and offline network shares render as `Unreadable` and are never unregistered, and scratch/temp databases are automatically skipped from corpus registration.

### D. Footnote Code (Compiler-Grade / Tree-Sitter Code Graph & Native Grep)

Inside any trusted project repository:

```bash
# Build the code graph (uses rust-analyzer / scip-typescript / scip-python if installed, else built-in tree-sitter):
footnote code-index .

# Check whether compiler-grade SCIP indexers are available (never installs without --yes):
footnote code-index --deep --no-install .

# Optional compiler-grade indexers:
#   Rust:       rustup component add rust-analyzer
#   TS / JS:    npm install -g @sourcegraph/scip-typescript
#   Python:     npm install -g @sourcegraph/scip-python

# Query symbols, architecture map, impact radius, and symbol-annotated native ripgrep:
footnote code-map .
footnote grep "enclosing_symbols" . --glob "*.rs"
```

### E. Manual MCP Entry (Cursor, Windsurf, Zed, VS Code, Cline)

Use **absolute paths** (GUI MCP hosts rarely inherit your interactive shell `PATH`):

```json
{
  "mcpServers": {
    "footnote-memory": {
      "command": "/ABSOLUTE/PATH/TO/footnote",
      "args": ["--db", "/ABSOLUTE/PATH/TO/memory.db", "mcp"]
    }
  }
}
```

Default `memory.db` path:
- **Linux:** `$HOME/.local/state/footnote/memory.db`
- **Windows:** `%LOCALAPPDATA%\footnote\memory.db` (use forward slashes in JSON/TOML, e.g. `C:/Users/<user>/AppData/Local/footnote/memory.db`).

### F. Shared Background Daemon (Optional)

- **Windows:** `footnote --db <DB> install` registers a logon task via `schtasks` automatically.
- **Linux:** `footnote --db <DB> mcp` starts the shared daemon itself when none runs (unless `memory.resident` is off), so several agents share one copy of the models. To start it yourself:
  ```bash
  footnote --db "$HOME/.local/state/footnote/memory.db" serve --mcp --daemon
  ```
  (Or wrap that command in a `~/.config/systemd/user/footnote-memory.service` unit.)

---

## 5. Cross-Platform Harness Smoke Test (Linux & Windows)

Run this checklist to validate a clean install or test a branch on Linux and Windows without touching real user state.

### Step 1 — Automated Rust Test Suite

```bash
# Linux (from repo root)
cargo test --locked --test run --test lean_d2 --test grep --test audit_prefix --test usage --test mcp
cargo clippy --locked --workspace --all-targets -- -D warnings
```

```powershell
# Windows (from repo root). If a command fails with `os error 206` or `sccache: error:`,
# run `$env:RUSTC_WRAPPER = ''` and run it again.
cargo test --locked --test run --test lean_d2 --test grep --test audit_prefix --test usage --test mcp
cargo clippy --locked --workspace --all-targets -- -D warnings
```

### Step 2 — Live Binary Smoke Test in Isolated `FOOTNOTE_STATE_DIR`

#### Linux (`bash`)

```bash
TMP_STATE="$(mktemp -d)"
export FOOTNOTE_STATE_DIR="$TMP_STATE"

# 1. Status & options
footnote status
footnote options | head -c 300; echo

# 2. Code graph + native ripgrep with enclosing symbol annotations
footnote code-index .
footnote grep "enclosing_symbols" . --glob "*.rs"

# 3. Lean shell compaction + handle storage + retrieval
footnote run -- git log -n 20
footnote gain --days 7

# 4. Lean PreToolUse hook rewrite (filtered parts rewritten; a pipe into sort left untouched)
echo '{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"cargo test --workspace"}}' | footnote hook lean
echo '{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"rg foo src | sort"}}' | footnote hook lean

# 5. Turn-1 fixed prefix & MCP schema audit (read-only)
footnote audit-prefix --root . --probe-mcp

# 6. Uncovered shell command discovery from local Claude/Codex transcripts (prefixes & counts only)
footnote gain --missed --days 7

# Cleanup sandbox
rm -rf "$TMP_STATE"
unset FOOTNOTE_STATE_DIR
```

#### Windows (`pwsh`)

```powershell
$tmpState = Join-Path ([IO.Path]::GetTempPath()) ("footnote-smoke-" + [guid]::NewGuid().ToString("N").Substring(0,8))
New-Item -ItemType Directory -Force -Path $tmpState | Out-Null
$env:FOOTNOTE_STATE_DIR = $tmpState

try {
    # 1. Status
    footnote status

    # 2. Code graph + native ripgrep with enclosing symbol annotations
    footnote code-index .
    footnote grep "enclosing_symbols" . --glob "*.rs"

    # 3. Lean shell compaction + savings ledger
    footnote run -- git log -n 20
    footnote gain --days 7

    # 4. Lean PreToolUse hook rewrite
    '{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"cargo test --workspace"}}' | footnote hook lean
    '{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"rg foo src | sort"}}' | footnote hook lean

    # 5. Turn-1 fixed prefix & MCP schema audit (read-only)
    footnote audit-prefix --root . --probe-mcp

    # 6. Uncovered shell command discovery (prefixes & counts only)
    footnote gain --missed --days 7
} finally {
    Remove-Item Env:FOOTNOTE_STATE_DIR -ErrorAction SilentlyContinue
    Remove-Item -Recurse -Force $tmpState -ErrorAction SilentlyContinue
}
```

### Step 3 — Verify MCP `tools/list` Byte Budget (`<= 4,000 B`)

Verify the MCP server responds to JSON-RPC `initialize` + `tools/list` cleanly on your OS:

```bash
# Linux (or Git Bash)
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}\n{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n' \
  | footnote --db "$HOME/.local/state/footnote/memory.db" serve --mcp
```

Expected: two JSON-RPC `2.0` responses, with 10 tools in `tools/list` totaling about 3,881 bytes (cap `4,000`, enforced by a test).

---

## 6. Uninstall

Remove hooks and MCP registrations cleanly without deleting your databases or settings:

```bash
footnote uninstall --memory --lean --dry-run
footnote uninstall --memory --lean
```

To also remove all local data, indexes, and downloaded models, delete the state folder (`~/.local/state/footnote` on Linux, `%LOCALAPPDATA%\footnote` on Windows) and the binary.

---

## 7. Platform Gotchas & Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `cargo build` fails with `An Application Control policy has blocked this file (os error 4551)` | Windows Smart App Control / WDAC blocks unsigned build scripts (and an unsigned `footnote.exe`); self-signing does not get past it | Use Docker ([DOCKER.md](DOCKER.md)); do not weaken the policy (turning Smart App Control off cannot be undone without reinstalling Windows). Through Footnote Lean (`footnote run -- cargo …`), the run ends at the first block and shows that one, and the next cargo command in the same folder within 15 s is not started (the rest of a chain such as `cargo clippy; cargo test`) |
| `install` says config file changed while updating | Agent (e.g. Claude Code) rewrote its settings file mid-write | Close the agent session and re-run `footnote install ...` |
| MCP host fails to spawn `footnote` | Non-interactive GUI host does not inherit shell `PATH` | Use the absolute path to `footnote` / `footnote.exe` (or `docker.exe` in Docker mode) in MCP config |
| `cargo` fails with `os error 206` or `sccache: error:` on Windows | Long worktree paths overflow the command line under `sccache`, or its server drops the connection | Run `$env:RUSTC_WRAPPER = ''`, then the command again; otherwise keep `sccache` enabled |
| Linux state dir permission warning | Private state folder expects owner-only mode (`0700`) | `chmod 700 ~/.local/state/footnote` |
| `footnote code-index` slow on first Rust run | `rust-analyzer scip` builds the workspace on first index | Expected for compiler-grade Rust graphs; tree-sitter runs in milliseconds on non-Rust projects |
| Need strictly offline testing | `footnote find` or `docs` commands may reach cached doc origins | Set `FOOTNOTE_NO_LIVE_FETCH=1` or run `footnote config set library.crawler_enabled false` |
| `scip-python` regex crash on Windows | Upstream `scip-python` path-separator bug | Footnote automatically applies an in-memory Node compatibility shim without editing the installed npm package |

---

## 8. Reporting Test Findings

When opening an issue or MR fix after testing on Linux or Windows, include:

1. OS + architecture + shell (e.g. `Ubuntu 24.04 x86_64 / bash`, `Windows 11 x64 / pwsh 7.4`)
2. `footnote --version` and `git rev-parse --short HEAD`
3. Agent harness tested (Claude Code, Codex CLI, Antigravity CLI, Cursor, etc.)
4. Exact command run, exit code, and sanitized output (never paste credentials or private paths)
