# Privacy and data

Use this page to check what Footnote reads, where it keeps it, what can leave your machine, and how to stop each network
call. Footnote has no accounts and no telemetry. Search, memory, the code graph and the MCP tools work offline.

## What Footnote reads

- **Folders you choose.** Library indexes only the folder you name. It never discovers vaults on its own, and agents
  cannot write to your documents.
- **Projects you index.** `footnote code-index` reads the source files of that project, minus the files it ignores
  (see [Footnote Code](Code.md)).
- **Your agents' session files**, on this computer: the hooks read Claude Code, Codex and Antigravity transcripts to
  count work and skill use, and `footnote usage` reads Claude Code, Codex, Antigravity and DeepSeek Harness transcripts
  to count tokens. Usage reports keep counts and structural session metadata (`cwd`, git branch and harness/subagent
  labels) for `by_activity`, never prompt text, assistant replies, thinking text or tool output.
- **Hook events** from the agents you connected (see [Connect your agent](Connect-your-agent.md)).

## What it stores, and where

Everything is in one state folder: `%LOCALAPPDATA%\footnote` on Windows, `~/.local/state/footnote` on Linux, or the
folder in `FOOTNOTE_STATE_DIR`. Footnote gives it user-only permissions.
An empty directory variable is treated as unset. If no directory can be determined, Footnote reports an error.

| What | Contents |
|---|---|
| Memory database (`memory.db`) | Your memories: text, kind, scope, date, tags, code anchors, history. Recognized credentials are masked to `[REDACTED]` before storage in text, tags, code anchors and pending merge drafts in non-personal scopes, and masked on read in `memory-list`, startup packs and `anchored_in_scope`; `scope: "personal"` stays unredacted. To permanently erase a memory and compact the store, use `footnote memory-clean --purge <id>` (see [Erasing a memory](../../SECURITY.md#erasing-a-memory)) |
| Library corpora and cached docs (`corpora/`, `docs/`) | Chunks of your documents and crawled docs, keyword indexes, embeddings. Recognized credentials are masked to `[REDACTED]` before chunking and indexing (`sources.sha256` hashes the raw file for change detection). Binary files are not copied: the path, hash and revision are |
| Models (`models/`) | The local embedding models |
| Code graphs | One per indexed project |
| Agent skill copies (`skills/agent/`) | Only if you turn on `memory.skill_rewrite`; every revision is kept |
| Hook logs | `memory-hook/activity.jsonl` records memory ids, projects, sessions, `fix_recovery` timestamps and times, never commands, tool output, file paths or what you asked (`memory.activity`). `skill-outcomes.jsonl` holds skill names and counts |
| Shell output handles | Full output of commands run through `footnote run`, kept 24 hours (at most 200 handles) and never when a credential is detected |
| Lean ledgers | Sizes and hook decisions, without commands or tool payloads (`usage.lean_log`) |
| Usage index (`usage/index.json`) | Per-file token counts, rate limits and structural session metadata (`cwd`, branch and harness/subagent labels) used for `by_activity`; never prompt or answer text |
| Missed-command cache (`usage/missed.json`) | Written by `footnote gain --missed`: for each transcript in the report window, the shell calls already read (date, tool name, command prefix and output size, never the output), so the next run reads only new transcript lines. A command is kept verbatim only when it is one line of at most 1 KiB with no credential the secret scan detects; the current hook rules are then applied to it again on each run. A command with a detected credential, several lines (a heredoc, say) or more than 1 KiB is not stored: the cache keeps only whether the hook would have rewritten it, decided when it was read. Stored command text never leaves this cache. Entries for transcripts that were deleted or have left the window are removed on the next `gain --missed` run |
| Audit log | An append-only, tamper-evident record of every MCP call, checked with `footnote audit verify` |
| Timings (`metrics.jsonl`) | Only when you turn on `memory.metrics`; stays local |

`footnote uninstall --memory --lean` removes hooks and MCP entries and keeps all of the above.

### Usage activity classification (`by_activity`)

`footnote usage` splits token spend under `by_activity` (and labels single sessions in `footnote usage --file <path>`
under `activity`) into four buckets: `reviewing`, `experimenting`, `building` and `unclassified`. It also computes
`fix_recall_helpfulness` locally from `memory-hook/activity.jsonl` (joining `tool_moment` recalls with `fix_recovery`
events in the same session and project, with no command/output/prompt text and no network call).

- **Metadata-only privacy guarantee:** Classification uses only structural session metadata: working directory (`cwd`),
  git branch and harness or subagent role/type labels (plus a `/subagents/` path component). Footnote never reads or
  stores prompt text, assistant replies, thinking blocks or tool output to classify activity.
- **Precedence:** `reviewing` > `experimenting` > `building` > `unclassified`. Explicit review or experiment signals win
  over a generic worktree path, and sessions matching none of the rules are counted under `unclassified`.
- **Default rules** (case-insensitive; `cwd` matches path segments, `branch` matches `/` or `-` prefixes or exact
  segments, and `label` matches exact labels or tokens split on `[-_ /:]`):
  - `reviewing`: `label` (`review`, `reviewer`, `code-review`, `pr-review`, `mr-review`, `audit`, `critic`), `branch`
    (`review/`, `pr-`, `mr-`, `audit/`), `cwd` (`review`, `reviews`).
  - `experimenting`: `label` (`research`, `experiment`, `explore`, `spike`, `bench`, `benchmark`, `eval`, `prototype`),
    `branch` (`exp/`, `experiment/`, `spike/`, `research/`, `bench/`, `poc/`, `proto/`), `cwd` (`scratch`, `sandbox`,
    `spike`, `exp`, `experiment`, `experiments`, `bench`, `lab`, `playground`, `tmp`, `temp`).
  - `building`: `label` (`build`, `builder`, `implement`, `implementation`, `coder`, `dev`, `fix`, `worker`), `branch`
    (`feat/`, `fix/`, `perf/`, `refactor/`, `chore/`, `ci/`, `build/`, `docs/`, `test/`, `release/`, `hotfix/`), `cwd`
    (`wt`, `worktree`, `worktrees`, `build`).
  - `unclassified`: any session that does not match the rules above.
- **Configuration:** Override any signal list per activity under `"activity_rules"` in `<state>/usage.json` (or force it
  machine-wide under `"usage.activity_rules"` in `policy.json`). Set a field to `[]` to disable that signal; missing or
  malformed entries fall back safely to the defaults. Rule changes apply on the next `footnote usage` run without
  re-reading session files.

```json
{
  "activity_rules": {
    "reviewing": { "cwd": ["review"], "branch": ["review/", "pr-"], "label": ["reviewer"] },
    "experimenting": { "cwd": ["scratch", "lab"], "branch": ["exp/", "spike/"], "label": ["research"] },
    "building": { "cwd": ["wt", "worktrees"], "branch": ["feat/", "fix/"], "label": ["builder"] }
  }
}
```

## What never leaves the machine

Your documents, memories, queries, code graphs and indexes are processed locally: SQLite, a local keyword index and
local CPU embeddings. Footnote sends no query text anywhere. No model reads your documents.

What your agent does with the results is a separate matter. Anything Footnote returns, such as a recalled memory or a
code snippet, enters your agent's context, and goes where your agent sends its context. Retrieved text is also treated as
untrusted data, since a document can contain instructions.

## Personal memories and encryption

A memory saved with the `personal` scope is kept out of start-up packs, recall, code anchors, chunk ids and counts shown
to agents. You read approved ones with `footnote memory-list --project personal`, and agent proposals wait for your
review ([Footnote Memory](Memory.md)). This is a rule in Footnote's retrieval, not encryption: anything that can read
the files can read a plain database or a backup. Backups made with `footnote backup` hold every memory in clear text, so
store them with the same care as the state folder.

An encrypted store (SQLCipher 4, with the key in Windows Credential Manager and a recovery key) exists as an experiment,
in builds made with `--features encryption`. It is not in the released binaries. Agent transcripts on disk remain plain
text in every case.

## Network calls and how to turn them off

Apart from the Launcher's automatic update check and the weekly memory cleaning (each on by default, each with one
setting to turn it off), a call happens only when you run its command, when you agreed to it for a project, or during a
search that finds no good cached match (fetch on miss).

| Call | When | Goes to | How to avoid |
|---|---|---|---|
| Model download | `footnote models install` | `huggingface.co`, pinned revisions checked by SHA-256 | Do not run it, or copy a prepared `models/` folder ([model guide](../MODELS.md)). Search then uses keywords only |
| GPU add-on and other plugins | `footnote gpu enable`, `footnote plugins install <id> --yes`, `footnote plugins upgrade --yes`, or automatically after an upgrade via the Windows installer, Launcher, or `footnote update --from` (unless `--no-refresh-plugins`) for **already-installed** plugins only | `gitlab.com` releases, with automatic fallback to `api.github.com` and `github.com` when needed (release file; SHA-256, signed manifest, and release signature checked). Without `--yes`, `plugins install` only shows the name, reason, size and source | Do not install plugins, pass `--no-refresh-plugins` with `update --from`, install from a file with `--from`, or forbid plugins in `policy.json` |
| Update check | `footnote update --check` or `--download`, and the Launcher on opening and every six hours | `gitlab.com` releases, with automatic fallback to the GitHub mirror (`api.github.com` and `github.com`) when needed | `footnote config set launcher.update_check false`, or the switch in the Launcher's Options, stops the automatic check. Otherwise do not run it |
| Docs crawl | `footnote docs add`, `docs refresh`, `docs ingest`, `crawl` | The docs site you name (respects `robots.txt`) | `footnote config set library.crawler_enabled false` |
| Automatic docs | `footnote docs auto <project> --yes`, only after you agree for that project | `crates.io`, `pypi.org`, `registry.npmjs.org` and `pkg.go.dev` to find a library's docs, then the docs site | `library.crawler_enabled false`, or `library.auto_docs false` to stop the offer |
| Fetch on miss | `footnote find`, and `footnote_recall` with `all: true`, when cached docs have no strong match | Up to 3 pages of an already cached docs site; your query is never sent | `FOOTNOTE_NO_LIVE_FETCH=1`, or `library.crawler_enabled false` |
| Bundle install | `footnote docs install <url>` | The https address you give; signature and hash checked | Do not run it |
| Price list | `footnote usage --sync-prices` | `raw.githubusercontent.com` (a public price file) | Do not run it. Without it, usage prices use the list shipped in the binary |
| Compiler indexers | `footnote code-index --deep` | Runs an install command only if you confirm (or pass `--yes`) | Answer no, or pass `--no-install` |
| Memory cleaning | Every 7 days at a session start | Your own agent's model, through its own CLI and sign-in. Sends up to 400 project memories, each cut to 300 characters. The default-on `memory.clean_merge` can make a second tool-free model call sending clusters of near-duplicate project memories in full, up to 800 characters each. Neither call sends conversations, global or personal memories | `footnote config set memory.clean_days 0` turns off scheduled cleaning; `footnote config set memory.clean_merge false` turns off the merge call |
| `SessionEnd` observer (opt-in) | At session end, only if you enabled `memory.observer` and ran `footnote install --memory` | Localhost (`127.0.0.1:11434`) by default; never leaves the machine unless you also enable `memory.observer_allow_remote` and set `observer_remote_host` in `memory.json`, which sends up to 32 KiB of masked conversation text to that single HTTPS host | Off by default (`memory.observer false`); keep `memory.observer_allow_remote false` to stay strictly local |

Memory cleaning is the one scheduled call that carries your content, and it goes only to the agent you already use.

For a strictly offline machine, install the models once, then run
`footnote config set library.crawler_enabled false` and avoid the commands above. A company can also lock options
with a `policy.json` file, whose location `footnote options` prints. Its `"plugins"` section forbids or pre-approves plugins, by id or for all with
`"*"`: `{"plugins": {"*": {"action": "forbid", "reason": "..."}}}` (`forbid`, `allow` or `pre_approve`).

Details: [Operations, privacy and recovery](../OPERATIONS.md) and the [security policy](../../SECURITY.md).
