# Privacy and data

Use this page to check what Footnote reads, where it keeps it, what can leave your machine, and how to stop each network
call. Footnote has no accounts and no telemetry. Search, memory, the code graph and the MCP tools work offline.

## What Footnote reads

- **Folders you choose.** Library indexes only the folder you name. It never discovers vaults on its own, and agents
  cannot write to your documents.
- **Projects you index.** `footnote code-index` reads the source files of that project, minus the files it ignores
  (see [Footnote Code](Code.md)).
- **Your agents' session files**, on this computer: the hooks read Claude Code, Codex and Antigravity transcripts to
  count work and skill use, and `footnote usage` reads them to count tokens. Usage reports keep counts, not prompt or
  answer text.
- **Hook events** from the agents you connected (see [Connect your agent](Connect-your-agent.md)).

## What it stores, and where

Everything is in one state folder: `%LOCALAPPDATA%\footnote` on Windows, `~/.local/state/footnote` on Linux, or the
folder in `FOOTNOTE_STATE_DIR`. Footnote gives it user-only permissions.

| What | Contents |
|---|---|
| Memory database (`memory.db`) | Your memories: text, kind, scope, date, tags, code anchors, history |
| Library corpora and cached docs (`corpora/`, `docs/`) | Chunks of your documents and crawled docs, keyword indexes, embeddings. Binary files are not copied: the path, hash and revision are |
| Models (`models/`) | The local embedding models |
| Code graphs | One per indexed project |
| Agent skill copies (`skills/agent/`) | Only if you turn on `memory.skill_rewrite`; every revision is kept |
| Hook logs | `memory-hook/activity.jsonl` records memory ids, projects and times, never what you asked (`memory.activity`). `skill-outcomes.jsonl` holds skill names and counts |
| Shell output handles | Full output of commands run through `footnote run`, kept 24 hours (at most 200 handles) and never when a credential is detected |
| Lean ledgers | Sizes and hook decisions, without commands or tool payloads (`usage.lean_log`) |
| Audit log | An append-only, tamper-evident record of every MCP call, checked with `footnote audit verify` |
| Timings (`metrics.jsonl`) | Only when you turn on `memory.metrics`; stays local |

`footnote uninstall --memory --lean` removes hooks and MCP entries and keeps all of the above.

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
| GPU add-on | `footnote gpu enable` | `gitlab.com` (release file, SHA-256 checked) | Do not run it |
| Update check | `footnote update --check` or `--download`, and the Launcher on opening and every six hours | `gitlab.com` releases | `footnote config set launcher.update_check false`, or the switch in the Launcher's Options, stops the automatic check. Otherwise do not run it |
| Docs crawl | `footnote docs add`, `docs refresh`, `crawl` | The docs site you name (respects `robots.txt`) | `footnote config set library.crawler_enabled false` |
| Automatic docs | `footnote docs auto <project> --yes`, only after you agree for that project | `crates.io`, `pypi.org`, `registry.npmjs.org` and `pkg.go.dev` to find a library's docs, then the docs site | `library.crawler_enabled false`, or `library.auto_docs false` to stop the offer |
| Fetch on miss | `footnote find`, and `footnote_recall` with `all: true`, when cached docs have no strong match | Up to 3 pages of an already cached docs site; your query is never sent | `FOOTNOTE_NO_LIVE_FETCH=1`, or `library.crawler_enabled false` |
| Bundle install | `footnote docs install <url>` | The https address you give; signature and hash checked | Do not run it |
| Price list | `footnote usage --sync-prices` | `raw.githubusercontent.com` (a public price file) | Do not run it. Without it, usage prices use the list shipped in the binary |
| Compiler indexers | `footnote code-index --deep` | Runs an install command only if you confirm (or pass `--yes`) | Answer no, or pass `--no-install` |
| Memory cleaning | Every 7 days at a session start | Your own agent's model, through its own CLI and sign-in. Sends up to 400 project memories, each cut to 300 characters, never conversations, global or personal memories | `footnote config set memory.clean_days 0` |

Memory cleaning is the one scheduled call that carries your content, and it goes only to the agent you already use.

For a strictly offline machine, install the models once, then run
`footnote config set library.crawler_enabled false` and avoid the commands above. A company can also lock options
with a `policy.json` file, whose location `footnote options` prints.

Details: [Operations, privacy and recovery](../OPERATIONS.md) and the [security policy](../../SECURITY.md).
