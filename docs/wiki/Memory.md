# Footnote Memory

Use this page to understand what your agent remembers between sessions, how that memory reaches the agent, and how you
review, correct or remove it. Footnote Memory is installed with `footnote install` (see
[Connect your agent](Connect-your-agent.md)).

## What gets remembered

The agent you already use writes the memories, with the `footnote_remember` tool. No second model reads your chat.
Each memory is one self-contained sentence with a kind, a scope and the date it was observed.

| Kind | What it holds |
|---|---|
| `preference` | How you like to work |
| `fact` | A decision or a fact about a project |
| `fix` | A problem and how it was solved |
| `session` | A summary or handoff of a working session |

A memory can also carry tags (at most 10, lowercase) and the files or symbols it concerns (its code anchors).
Content that can be read in the code, the documents or the git history is not meant to be stored.

## Scopes: what a memory is about

| Scope | Use it for | Notes |
|---|---|---|
| project (the default, named after the repository) | Anything about one project, including your preferences there | Linked to that project's code graph |
| `user` | How you work in every project | Stored as `global`; `user` is accepted everywhere as an alias |
| `personal` | Private life (money, health, employment) | Never offered to agents; see [Privacy and data](Privacy-and-data.md) |

If an agent saves a `user` memory whose text names the current project, Footnote stores it in that project and says so
in the save result. A `session` note requested as `user` or `global` always goes to the current project.
Without a project, that write fails. Older global session notes remain available for manual review with
`footnote memory-list`. They no longer appear in automatic recall. Move memories with `footnote memory-rescope`,
which uses the configured memory database unless you pass `--db`. Session notes cannot move to global scope.
Project names in this command are case insensitive. The `user` and `global` aliases also match older memories.

## When the agent saves

Footnote asks the agent to save at fixed moments, at the end of a turn and never twice in a row:

- every 10 prompts (`memory.every_turns`) or every 25 finished tool calls (`memory.every_steps`), whichever comes first;
- when you state an explicit durable decision in a short session (without changing the default 10-prompt / 25-step thresholds);
- after a failed test passes following an edit, or after a `fix:` commit, to save a `fix` memory (Claude Code and Codex);
- once when the session grows past 140,000 tokens of context (`memory.handoff_tokens`), to save a handoff tagged
  `handoff`;
- when you type `/remember`, which sends the same request.

Which signals each agent supports differs: Claude Code and Codex run all of them, Antigravity runs the periodic save and
handoffs, and Grok and DeepSeek Harness should be assumed to run the periodic save only. The detail is in
[HOW-TO.md](../../HOW-TO.md#a-footnote-memory-persistent-cross-session-agent-memory).

### Opt-in `SessionEnd` observer

If you want a local model to review a finished session once and capture up to 5 discoveries the agent missed, turn on
`memory.observer` (off by default, zero agent tokens, offline by default using a local OpenAI-compatible server at
`127.0.0.1:11434`):

```bash
footnote config set memory.observer true
footnote install --memory
```

Configure the endpoint and model with flat keys (`observer_endpoint`, `observer_model`) in `memory.json`. Remote hosts
are blocked unless you also enable `memory.observer_allow_remote` and set `observer_remote_host` to one HTTPS host in
`memory.json` (see [Privacy and data](Privacy-and-data.md)). Saved items pass through the same review rules as agent
saves.

## How recall works in a session

1. **Session start.** The agent receives memories tagged `project-context`, preferences tagged `binding` and the newest
   matching handoff within `memory.handoff_ttl_hours` (48 hours by default). A handoff matches the project and Git
   worktree and branch, or the canonical folder outside Git. When the host supplies a conversation ID, it must also
   match. Changing that ID can prevent a handoff from following a reset. Without a conversation ID, sessions share the
   workspace and the delivered handoff notes that it may come from another session in this worktree.
   Detected subagents receive binding preferences only and never retire a parent's handoff (even without a conversation
   ID). Compaction can replay a handoff. A normal startup retires it after delivery. Older handoffs without a workspace
   cannot be matched automatically.
2. **Each prompt.** Footnote searches your memories for the prompt and adds the relevant ones before the model sees it
   (up to 4, `memory.recall_limit`). It never repeats a memory already shown in the session.
3. **Moments of work.** It also surfaces fixes after a failed command, and notes when you switch branch or worktree.
4. **On demand.** The agent can search with `footnote_recall` (add `all: true` to search Memory, Library and Code
   together), read a memory in full with `footnote_get`, and hide one with `footnote_forget`. Memory recall defaults
   to the current project plus global entries, or global entries alone if the project is unknown. Agent searches
   and manual pack previews exclude handoffs. `footnote_get` reads a keyed handoff only when the caller's workspace
   and thread key matches; otherwise it answers "not found". Legacy unkeyed handoffs remain readable only within the
   matching project scope (never across projects). Session notes stored with `global` scope cannot be read by ID by
   agents from any project. Agents cannot forget or tag a handoff. Use `footnote memory-list` to inspect them yourself.

Recall uses keyword and meaning search together when the local models are installed and resident, and keywords only
otherwise. For the Library side of this, see [Footnote Library](Library.md).

Retrieval quality is measured on the shipped binary: on LongMemEval-S (500 questions) it reaches `any@5` 0.978,
`all@5` 0.910 and `nDCG@10` 0.941. That benchmark measures retrieval over stored conversations, not whether the right
things were saved. Details and caveats: [BENCHMARKS.md](../../BENCHMARKS.md).

## Review, correct and forget

```bash
footnote memory-list --limit 20          # newest first; the ids are what the other commands take
footnote memory-list --project personal  # your approved personal memories
footnote memory-review                   # near-duplicates, old summaries, unused memories, and anything waiting for you
footnote forget 354                      # remove from recall (kept as history)
footnote memory-restore 354              # bring it back, or approve a pending memory
footnote memory-tag 354 --add binding    # add a tag; --remove to drop one
footnote memory-rescope --id 354 --to user
```

- **Correcting.** An agent corrects a memory by saving a new one that supersedes the old one. Nothing is deleted:
  `footnote memory-restore <id>` brings the old one back. An agent can only supersede a memory in the same scope, and replacing a `binding` or `locked` memory waits for your review.
- **Waiting for your review.** A `user` preference proposed by an agent, a `binding` preference, and any `personal`
  memory proposed by an agent are held as pending. They are not recalled until you approve them with
  `footnote memory-restore <id>`, or reject them with `footnote forget <id>`. A preference can steer an agent in
  every project, so an agent that read hostile text cannot make one stick without you. From 5 pending, the next session
  start asks the agent to tell you.
- **After external content.** When the saving session read a web page or another external tool, any preference, any
  `binding` memory and any replacement waits for your review too, except a session note replacing an ordinary session
  note. Its other memories are saved at once, marked
  `mcp, after <source>` so you and the next agent can tell. `mcp, unverified` means the session could not be checked.
  Footnote's hooks tell the memory server which session is asking, `/clear` included in Claude Code. In an app that
  runs several conversations in one process, you see `unverified` when any recent session read external content.
  Forgetting a memory is not held: `footnote memory-restore <id>` brings it back.
  After an update, run `footnote install --memory` if `footnote status` shows `hooks_outdated`.
- **Binding preferences.** In the compact start-up pack a preference needs the `binding` tag. Use
  `footnote memory-tag <id> --add binding` on one you want in every session.
- **The Launcher** shows the same reviews in its Review Inbox: see [Launcher](Launcher.md).

## Handoffs and session notes expire

A handoff is meant to last until the next session picks it up, and a session note describes one day's work. Neither should
crowd out current memories, so both expire on their own, whether or not a new memory is saved:

| Setting | Default | Range | Counted from |
|---|---|---|---|
| `memory.handoff_ttl_hours` | 48 | 1 to 8760 | the moment the handoff was saved: 48 hours means 48 hours |
| `memory.session_ttl_days` | 14 | 1 to 365 | the note's date (`observed_at`, a day) |

A memory's date has no time of day. A handoff saved before Footnote recorded exact save times counts as saved at the end
of its day (UTC), so it is never retired earlier than its lifetime, and at most a day later.

The memory health check retires what is past its lifetime. It runs when Footnote's background service (the daemon)
starts and once a day while it runs, and you can run it yourself. Retired memories stay as history, and
`footnote memory-restore <id>` brings one back. Only `session` memories are checked, and never global or personal ones.

```bash
footnote memory health --dry-run             # what it would retire; changes nothing
footnote memory health                       # retire now; prints what it retired
footnote memory health --handoff-ttl 24      # this run only, with a 24-hour handoff lifetime
footnote memory health --last                # the last recorded run, and the lifetimes in force
footnote config set memory.handoff_ttl_hours 72
footnote config set memory.session_ttl_days 30
```

In the Launcher, the Memory screen has a **Memory health** card: the last check and what it retired, **Run now**, and both
lifetimes as number fields. `footnote memory-clean` uses the same two lifetimes.

### Recurring fix guardrails

When a `fix` memory is needed across two or more distinct sessions (surfaced after a failed command or hit by `possible_supersedes` on a new fix save), Footnote adds a one-line guardrail cue under it suggesting a lint rule, test, or gate check, and to tag the memory `guarded` (`footnote memory-tag <id> --add guarded`). Tagging it `guarded` silences the suggestion; if it recurs again in a later session, the cue notes that the guard did not hold.

```bash
footnote memory recurrences                   # list fix memories by distinct-session recurrence count
footnote memory recurrences --project Footnote --limit 10
```

## Keeping memory tidy

Every 7 days (`memory.clean_days`), the next session start reviews stale project memories with an agent you already use
(Claude Code with Haiku; Codex uses the Codex CLI LLM via `codex exec` when `codex` is on `PATH`, falling back to local
rules only when it is absent). It sends project memories only, never conversations, global or personal memories, and
changes nothing if it would retire or merge more than 15% of them.

```bash
footnote memory-clean --dry-run              # what it would retire, and why
footnote memory-clean --merge --dry-run      # near-duplicates it would merge
footnote memory-clean --merge --approve all  # apply the proposed merges
footnote memory-clean --stale-anchors        # memories pointing at renamed or deleted files and symbols
footnote config set memory.clean_days 0      # turn the schedule off
```

Every retirement and merge can be undone with `footnote memory-restore <id>`.

### Permanent erasure

`forget`, archiving, merges and supersessions keep the original text on disk so you can restore it. To permanently erase
a memory (for example, after an accidental secret paste), close agent sessions and stop daemons first, then run:

```bash
footnote memory-clean --purge <id>           # irreversible; repeat --purge for multiple ids
footnote memory-clean --compact              # rebuild search indexes and vacuum without deleting memories
```

`--purge` fails closed while another process holds the store open, deletes the memory from `memory.db`, rebuilds SQLite
FTS5 and Tantivy indexes, removes matching entries from `embed-cache.db`, vacuums both databases, and verifies that no
copy of the purged text remains in those files. Details and limits: [Erasing a memory](../../SECURITY.md#erasing-a-memory).

## Turning parts off

| To | Run |
|---|---|
| Stop all memory hooks without uninstalling | `footnote config set memory.enabled false` |
| Remove the hooks and the MCP entry (data is kept) | `footnote uninstall --memory` |
| Ask for fewer saves | raise `memory.every_turns` or `memory.every_steps` (`footnote options` lists each trade-off) |
| Start sessions with a broader selection of memories | `footnote config set memory.startup_pack full` |

Memories are stored in a local file, `%LOCALAPPDATA%\footnote\memory.db` on Windows and
`~/.local/state/footnote/memory.db` on Linux.
