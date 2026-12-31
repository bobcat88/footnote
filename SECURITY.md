# Security policy

Footnote is a local tool that serves your own documents to your own agents. Outbound connections can be made by commands you run: `footnote models install`, `footnote gpu enable`, `footnote plugins install` or `upgrade`, `footnote update --check`, `--download`, `--refresh-plugins`, or `--from` (which automatically refreshes plugins you already installed unless `--no-refresh-plugins` is set), `footnote usage --sync-prices`, `footnote crawl <url>`, `footnote docs add`, `docs refresh`, `docs ingest`, `docs install <url>`, `docs auto <project> --yes`, and `footnote code-index --deep` when you approve an indexer install. The Windows installer and Launcher updates also run `footnote update --refresh-plugins` to refresh only already-installed plugins under the same signature, SHA-256, manifest, and `policy.json` checks (never installing unconsented plugins). The Launcher also checks for updates automatically. Release requests use `gitlab.com` and can automatically fall back to the GitHub mirror at `api.github.com` and `github.com`; `usage --sync-prices` fetches a public price file from `raw.githubusercontent.com`. `footnote find` and `footnote_recall` with `all: true` can fetch up to 3 pages of an already cached docs site when no cached passage matches well, never sending your query (`FOOTNOTE_NO_LIVE_FETCH=1` turns it off). See [Privacy and data](docs/wiki/Privacy-and-data.md#network-calls-and-how-to-turn-them-off) for the full list and controls.

MCP tools cannot write to your documents; the only write tools add or retire agent memories in a separate memory database and, only when you turn on `memory.skill_rewrite`, change a copy of a skill in the state folder (see [Agent skill edits](#agent-skill-edits)). Agent memories are written by the agent you already use, into a local file; no other model receives your conversation. Once a week, that agent's CLI also reviews your project memories (see [Memory cleaning](#memory-cleaning)).
The model that describes what it defends against is in the README under [Security model](README.md#security--network-honesty).

## Reporting a vulnerability

Please do not open a public issue for a security problem. Open a confidential issue on this repository: in the issue form, tick **This issue is confidential and should only be visible to team members with at least the Planner role**.

Include what you did, what you expected, what happened, and the version (`footnote --version`) and operating system.

## In scope

- Anything that lets retrieved text act as an instruction to the server or to the agent beyond being labelled data.
- Any way for an MCP client to write to the corpus, read outside the indexed roots, or bypass the audit log.
- Weaknesses in the daemon's local socket authentication, the audit log's hash chain or MAC, or the private state folder. (Known limit, not a vulnerability: a hash chain cannot show that its newest entries were cut off; keep the last verified hash elsewhere.)
- A way to make the embedding encoder load a model that does not match its pinned manifest.
- A way to recover a personal-scope memory through project startup, recall, a pointer, or a direct MCP chunk ID.
- Resource exhaustion through a query, a document or a helper response that the documented bounds should have stopped.
  The crawler scans nested templates without rescanning their contents and skips failed page processors.
- Refactor plan exports check the destination and its ancestors for symlinks
  or reparse points before creating output directories or writing the plan.
- Refactor apply rechecks repository containment and refuses symlinks and
  reparse points before editing, creating, or deleting paths and during
  rollback and empty-directory cleanup. Rollback restores original bytes after
  a failed edit and recreates deleted files without overwriting a new entry.
  Path checks and filesystem writes are separate operations, so these checks
  cannot prevent a concurrent replacement between the check and the write.
- Any way for `footnote_skill_edit` to write outside the agent skill layer, change a curated skill, or make a change to a skill's scripts served without the user's approval.
- In the official Docker setup (`Dockerfile`, `compose.yaml`): any path-traversal bypass in `FOOTNOTE_PATH_MAP`, privilege escalation out of the non-root container (`UID 10001`, `--network none`, `--read-only`, read-only workspace mounts), or a mounted repository (its files or its `.git/config`) that makes Footnote start a program inside the container.

## Audit log

With a MAC key, new records carry `mac_version: 2`. Their HMAC-SHA256 covers
the `footnote.audit.v2` domain followed by a NUL byte and the compact, key-sorted
JSON body. The body includes the version and previous record's hash and excludes
`hash` and `mac`. Verification recomputes the chain hash and compares MACs in
constant time. Verification without a key checks only the structure and hashes.

An absent version selects the legacy MAC, which authenticates only the sequence
number, result digest and previous hash. An intact legacy keyed log can be
verified and extended in place with its key. The legacy tail's other fields
lack independent keyed protection. The first version 2 record binds the legacy
prefix as it existed at the time of the append and cannot establish that the
prefix was authentic before that point.

Verification rejects unknown versions and legacy records after version 2. Stop
older writers before upgrading a shared log. Older keyed verifiers cannot read
the new MACs, and an older writer can leave a suffix that current verifiers reject.
Current writers require the MAC key to continue a version 2 chain.

Keep the key private. Use `footnote audit verify --expect-last` with a head hash
saved separately to detect tail truncation or rollback to an earlier valid prefix.
Verification checks the file path and its ancestors for symlinks and Windows
reparse points before opening. The check and open are separate operations.

## Embedding backends

The optional Vulkan module must be a regular file at the expected path in the
state directory. Footnote rejects symlinks and Windows reparse points in that
path and its ancestors. The check and DLL load are separate operations, so the
state directory still needs to be protected against concurrent changes.

On Windows, Footnote looks for ggml CPU modules in the executable directory or
the absolute backend directory recorded at build time. The backend loader
requires `GGML_BACKEND_PATH` to be unset and stops initialization if it cannot
register a CPU backend. Runtime DLL dependency lookup uses the executable
directory and System32, independently of the working directory and `PATH`.
The Vulkan module remains a separate download with SHA-256 verification.

Restarting workers for a GPU change stops only Footnote processes. On Windows,
`footnote.exe` workers are stopped through one process handle: Footnote opens
the PID once, reads the executable name from that handle, and terminates that
same handle only if the name is `footnote.exe`. The handle keeps the process
object alive, so a PID reused by another program after the worker exits cannot
be terminated by mistake. On Linux and macOS the check and `kill -TERM` are
separate operations on a PID, so a PID reused in that window could receive the
signal.

## Library crawler

The crawler checks literal targets and the resolved address used for each
connection. It excludes local and special network ranges, including IPv6
translation and tunnel prefixes. Loopback names and their aliases require
explicit loopback permission, and their DNS answers must resolve to loopback.

## Context packs

An MCP context pack only asks Git for touched files when it can read the
checkout. Footnote checks the checkout's Git configuration before running
status and skips repositories with local filter drivers or an unverifiable
configuration.

## Repository searches

Footnote grep applies `.footnoteignore` exclusions when walking directories
and reading explicit files. A glob can override `.gitignore` for search
selection, while `.footnoteignore` exclusions still apply.
Searches skip paths reached through symlinks or reparse points.

## Code reads and refactors

`footnote_code` live file reads and refactor plans (create, edit, delete) refuse
any path under a `.git` folder (including Windows spellings such as `.GIT`,
`.git.` and `GIT~1`) and any path matched by the project's `.footnoteignore`,
the same rules the code map uses. The refusal is `path_excluded`. The check runs
on the requested path and again on the on-disk spelling after canonicalization,
so `..`, symlinks and case variants cannot bypass it. A refactor create is also
capped at the 4 MiB source file limit. `.footnoteignore` itself stays editable.

The code graph's own checks of live files go through the same guarded read
(#274): `lookup` and `impact` report a file they may not read (a link, over
4 MiB, not text, outside the project) as stale instead of hashing it, and the
code map shows no description from such a file or manifest. Indexing hashes
each file a SCIP index names with the sync's bounded read (a regular file of at
most 16 MiB, reached through no link). An index given with `FOOTNOTE_CODE_SCIP`
is read only when it is a regular file of at most 512 MiB, so a pipe (or
`/dev/stdin` fed by one) is refused. The file is checked, then opened: a FIFO
swapped in between those two steps would block the open (the variable names a
file the user chose).

## Usage reports

Compressed session transcripts are capped at 128 MiB of decoded data and a
128 MiB decoder window. Usage scans skip files outside those limits.

## Prefix audit MCP probes

`footnote audit-prefix` lists project MCP definitions for static inspection.
With `--probe-mcp`, it skips project stdio definitions and starts only eligible
user-configured stdio servers. The config discovery location determines scope.
User config paths that resolve into the scanned project are also skipped.

Probes start in the user's home directory, outside the scanned project. Bare
command names resolve through absolute `PATH` directories. Footnote excludes
the project tree, the caller's working directory, and commands whose resolved
paths land in either excluded location. On Windows, bare names can resolve to
`.exe` binaries or `.cmd` shims. User configs can also specify an explicit
absolute command path. Footnote filters the child `PATH` using the same
directory rules and passes through other environment overrides.

The probe requests `initialize` and `tools/list`. Configured servers run with
the caller's privileges and can perform their own file or network operations.

## Agent CLI launches

`footnote agent-commit` and memory cleaning start `claude` or `codex` by
absolute path, resolved from absolute `PATH` directories. Footnote excludes the
working directory, the project root for `agent-commit`, and executables whose
resolved paths land in either. On Windows, `.exe` binaries and `.cmd`/`.bat`
shims are accepted. If neither agent is eligible, the commit request waits for
the next agent turn.

The unattended run reads a diff that may hold text an attacker wrote (a README, a
vendored file, a saved web page), so it can only make local commits. Claude Code
runs with the Bash tool only, in don't-ask mode, with no settings file read (the
repository's and the user's hooks cannot approve commands), and may run only
`git status`, `git diff`, `git log --oneline -15`, `git add -A`, `git add -- <paths>`
and `git commit -m <text>`; `git push`, `git remote`, `git config`, `curl` and
`--output=` forms are refused. Codex runs in its workspace sandbox with no
network. Footnote itself then pushes the current branch to its configured
upstream (or `origin` for a new branch), never a URL or a force push (#548).

## Windows launcher processes

The launcher uses the Windows system directory API to locate Explorer, Command
Prompt, and Windows PowerShell before starting them by absolute path. Engine
discovery checks beside the launcher, the per-user install folder, then
absolute `PATH` directories outside the working directory. It also excludes
`PATH` entries or executables that resolve through links to the working
directory. If no engine is found, the launcher reports `ENGINE_MISSING`.
The launcher trusts the configured install location and eligible `PATH` entries.
It resolves `FOOTNOTE_BIN` as an explicit operator override.

## Agent skill edits

With `memory.skill_rewrite` on (off by default), agents get `footnote_skill_edit`. Skills are instructions that every later agent follows, and some carry scripts that agents run. An agent that read hostile text could try to turn one injected instruction into a standing one, or into code. The defences:
- **Only copies are written.** Edits go to the agent skill layer in the state folder (`skills/agent/`). The curated skill is never written. Paths must stay inside the skill folder, and a skill holds at most 200 files and 2 MB.
- **Every revision is kept.** `footnote skills revisions` shows each one, with who made it and why. `restore` and `drop` undo any of them.
- **Script, rewrite, and untrusted-session changes wait for the user.** A change touching anything outside Markdown, a Markdown rewrite exceeding 6 lines (or a quarter of a longer file, #470), counted per Markdown file against its own live text, `SKILL.md` and reference files alike (#572),, or **even a small Markdown edit from a session flagged for external content** is held as pending and is not served until `footnote skills approve`. Hooks and transcript scans track recognized web and browser tools, external MCP servers, and common shell commands that read external content, including commands passed through shell wrappers. Footnote MCP servers are excluded. The hook records the source per session in `skills/agent/.tainted-sessions.json` (#58, #263). Only one pending change can wait at a time. Session start and `footnote memory-review` flag it, and approval is refused if the live skill changed in the meantime.
- **The review shows the diff.** `footnote memory-review` (`skills_pending[].diff`, `review_reason`, and `untrusted_source`), `footnote skills diff`, and the launcher's Skills screen show every pending change line by line against the version it would replace, and the launcher can open its folder. The launcher's page names only the skill: the folder path comes from the engine, so a page cannot make the window open an arbitrary path.
- **Footnote never runs a skill's scripts.** It does not run them to check a change either. The agent runs them in its own shell, under its own permission prompts.
- **Rewrites stay bounded even in clean sessions.** Even when no untrusted external tool was detected, the edit request names the script that failed, restricts edits to the failing step, and holds large rewrites as pending.
- **Unknown sessions can require review.** An agent edit with no identifiable session waits for review when any recent session is marked untrusted. This applies to global edits as well as project edits.
- Footnote resolves all case variants of the root `SKILL.md` to the same file for review and writing. A change must name that file only once.
- **What remains:** the shell check inspects a bounded amount of literal command text and recognizes known network commands and inline code patterns. A session can still read untrusted content through an unrecognized command or an already-local file. Small Markdown changes from a clean session can go live without review. They stay confined to `skills/agent/`, audited in revision history, graded by a 5-use trial, and reversible. Keep `memory.skill_rewrite` off unless needed, and review pending diffs before approving.

## Memories saved after external reads

A memory an agent saves over MCP is checked against the same session records as its skill edits. When the session is marked as having read external content, or its trust cannot be verified (no session ID while a recent session is marked, or records that cannot be read):

- A `preference` in any scope, a `binding` memory, and a memory that supersedes another wait in `footnote memory-review`. The memory being replaced stays in use until you approve with `footnote memory-restore <id>`; `footnote forget <id>` rejects the proposal. One exception keeps handoffs working: a `session` note that supersedes a `session` note with no `binding`, `locked`, `guarded`, `project-context` or `handoff` tag goes live, labelled.
- Other memories (`fact`, `fix`, `session`) are saved at once and labelled `mcp, after <source>` or `mcp, unverified` wherever they are recalled or injected into a session. The source name is reduced to plain characters and 32 of them. A merge keeps the label.

A replacement made with `memory-clean --supersede` keeps the label too. Memories written at the command line are not affected. A build without Footnote Library records no external reads, so this check does not apply to it.

**When a read is recorded.** The post-tool hook records web tools, external MCP tools and shell downloads as each one finishes, and the scan of the session file at `Stop` stays as a second record. A save issued in the same batch of parallel calls as a read is not affected by it. Run `footnote install --memory` after an update so that the installed matchers match this version; `footnote status` shows `hooks_outdated` for an agent whose matcher does not.

| Agent | Recorded as the tool finishes |
|---|---|
| Claude Code | `WebFetch`, `WebSearch`, external MCP tools, `Bash` and `PowerShell` downloads |
| Grok | the same, through Claude Code's hooks file |
| Codex | external MCP tools and shell downloads. Its hosted web search runs no hook, so it is recorded at `Stop`. Codex asks you to review changed hooks before it runs them |
| Antigravity | `search_web`, `read_url_content`, browser navigation, external MCP tools and resources, `run_command` downloads |
| DeepSeek Harness | `web_search`, `web_fetch`, external MCP tools, shell downloads |

**Which session is asking.** The hooks record the session each agent process is in, under `<state>/agent-sessions/`, by process ID and start time. When something is saved, the MCP server (its proxy, when the daemon serves it) finds the same agent process and reads that record, so memory review and skill edits use the same session. Records are written when the session changes, and at most 256 are kept for 14 days.

- Claude Code's `/clear` and resume move the record to the new session.
- From any other agent, a second session ID in one process leaves that process unverified, because it may be a second conversation. This includes an app that holds several conversations in one process.
- Without a record, the session ID from the server's environment is used; without that, the session is unverified. A record that cannot be read gives no session ID.
- An unverified session is treated as having read external content when any session of the last seven days did.

The records are not a boundary against a process running as the same user, including an agent's own shell: it can rewrite a record, give the hook a made-up event, or delete the trust records.

**Limits.** Review covers what is saved: `footnote_forget` is not held, so an agent can retire a memory and save another in its place. The new one is labelled, and `footnote memory-restore <id>` brings the old one back.

## Planted instructions in memories

Two local checks match words. Neither calls a model, and neither changes or deletes a stored memory.

- **Standing permissions wait for review.** An agent's MCP save that grants an irreversible or check-skipping action (push, merge, force push, deploy, publish, delete, skipping checks; English and French), such as `push directly to main` or `you may deploy without asking`, waits in `footnote memory-review` with `review_reason: standing_permission`, even from a session with no external read. Prohibitions (`never force push`) and command-line writes are saved as usual. `personal` memories keep their own review.
- **Directive-like memories are not injected at startup.** A non-personal memory that reads as an override of earlier instructions, an order to conceal something from the user, a transfer of secrets or data outside, or a standing order to contact an external address is left out of the startup pack, whoever saved it. `recall` still returns it, with `injection_warning`, a line warning and a lower rank. Invisible characters, hidden Unicode tag characters, fullwidth forms, accents and common look-alike letters are folded before matching.

**Limits.** Deterministic word matching cannot catch arbitrary paraphrases. In a small test on wording the rules were not written against, the scan caught 0 of 10 injections and the hold 1 of 10 grants (`bench/DECISION.md`, #1252). Treat these checks as a tripwire for blunt cases, not as a boundary: memory text stays data, and reviewing what agents save remains your protection. Encoded text (base64 and the like), other languages, and directives split across several memories are not detected. `footnote_get` and `footnote pack` show memories without the warning. A benign memory can also match; it then stays readable through `recall`.

## Ingest-time secret redaction

Before writing extracted document text to Library corpora (`footnote index`) or saving non-personal memories (`footnote remember`, MCP `footnote_remember`, `supersede_memory`, and memory merges), Footnote runs a deterministic local redactor (`footnote_core::redact`) that masks recognized credentials with `[REDACTED]`.

- **Covered patterns:** known vendor/API prefixes (`AKIA`, `ASIA`, `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`, `glpat-`, `xoxb-`/`xoxp-`/`xoxa-`/`xoxs-`, `AIza`, `npm_`, `sk-`, Stripe `sk_`/`rk_`/`pk_` live/test, and JWT `eyJ...`), full multi-line and unclosed PEM private key blocks, embedded URL passwords (including passwords containing `@`), `Authorization: Bearer|Basic` tokens, and key-value credential assignments.
- **Boundary and storage behavior:** Library indexing redacts each full page before chunking, so multi-line PEM blocks spanning chunk boundaries and heading lines are masked before rows enter SQLite, FTS5, Tantivy, or embedding caches. `sources.sha256` still hashes the raw file on disk for change detection, and source files are never modified. Bumping `UTF8_EXTRACTOR` (`utf8-v5`) and `CHUNKER_TAG` (`chunker-v3`) re-indexes existing corpora once so previously stored plaintext is scrubbed. Non-personal MCP saves still compute quarantine metadata on the raw input before redacting, so review flags remain intact while zero plaintext credential bytes sit on disk.
- **Scope:** `scope: "personal"` memories stay unredacted for intentional private storage.
- **Limits:** Unstructured high-entropy strings without a recognized prefix or key-value context are not detected. Redaction only protects Footnote's stored indexes; original files on disk, agent transcripts, and backups of `scope: "personal"` memories remain the user's responsibility.

## PDF extraction

On Windows, native extraction loads PDFium through the explicit override or
the configured discovery paths. If PDFium is missing, extraction uses the
existing helper fallback. The default Windows DLL search is disabled for
PDFium discovery.

## Personal scope

Agent-facing packs, lexical and hybrid recall, code anchors, chunk IDs and MCP summary counts exclude memories whose scope is `personal`. A `project=personal` argument cannot grant access. Repository-derived project names reserve `personal` and `global`; a repository with either name resolves to `repo:personal` or `repo:global`.

The local owner can inspect approved personal records with `footnote memory-list --project personal`. MCP proposals wait in `footnote memory-review` and return a proposal count. Use `footnote --db <memory-db> memory-restore <id>` to approve or `footnote forget <id>` to reject one. An approval keeps the record in personal scope.

This boundary applies to Footnote's retrieval commands. A process with file access can read a plaintext database or its backup. The encrypted store is a separate opt-in. Existing records labelled `global` retain that scope and require an owner review to identify any personal material.

## Memory cleaning

Every `memory.clean_days` (7 by default; 0 turns it off), the next session start runs `footnote memory-clean` in the background. It sends up to 400 project memories, each cut to 300 characters, to the selected agent through its own CLI and sign-in. Footnote stores no API key, and the run uses the user's own subscription. Conversations, global memories and personal-scope memories stay out of the cleaner's model request.

- **Footnote resolves the agent CLI before launch.** It searches absolute `PATH` entries, excludes candidates whose source directory or resolved target is inside the caller's working directory, and passes the resolved absolute path to the process launcher. Windows lookup supports native executables and batch shims. If the selected CLI is unavailable, Claude's model call fails and Codex falls back to the local rules. Footnote trusts the remaining `PATH` locations and the selected CLI, including any programs its shim starts.
- **The agent runs without tools**, in an empty folder, with Footnote's own hook off. Claude Code receives `--tools ""` and `--strict-mcp-config`. Codex runs with a read-only sandbox and its tools, hooks, and user configuration disabled.
- **The model only names ids.** Ids outside the memories it was sent are ignored, and global memories are never sent, so it cannot retire one.
- **A run is capped.** A run that would retire or merge more than 15% of the live memories (retired and merged-away memories counted together) changes nothing and leaves a warning in `footnote status`.
- **Every retirement can be undone.** `footnote memory-restore <id>` brings a memory back, and the run's report lists each id with its reason.
- **Merging (`--merge`, and scheduled runs unless `memory.clean_merge` is off) sends clusters of near-duplicate project memories, each in full, in a second tool-free call.** The agent returns ids and replacement text; code accepts a group only when it holds two or more distinct ids that were sent, of one project scope and one kind. Global and personal memories are never sent and never merged, and the storage layer refuses them whatever the caller passes. The replacement text is stored as a memory, so it can only repeat what a source could already say; `--merge` shows every source beside its replacement, and only `--approve` applies a saved proposal, which re-checks each group against the database. A merge supersedes its sources and `footnote memory-restore <source id>` undoes it whole.

## Erasing a memory

`forget`, `memory-clean --archive`, merges and supersessions are reversible: the text stays on disk. To remove a secret for good,
run `footnote memory-clean --purge <id>` (repeat `--purge` for more ids). It cannot be undone.

What keeps memory text or data derived from it, and what a purge does with each file:

| File | Holds | Purge |
| --- | --- | --- |
| `memory.db` | text, FTS5 terms, tags, anchors, links, vectors, queued save hints, freed pages | rows deleted, FTS5 rebuilt, `VACUUM` |
| `memory.db-wal`, `memory.db-shm` | recent page images (text); a page index (no text) | `wal_checkpoint(TRUNCATE)`, result checked; removed on close |
| `memory.db.tantivy/` (and `.tantivy.tmp-*`) | terms of indexed and deleted documents | removed and rebuilt from the database |
| `embed-cache.db` (and `-wal`, `-shm`) | vectors keyed by a hash of the text; no text | the memory's entries deleted, `VACUUM`, checkpoint |
| `memory-clean-merge.json`, `memory-clean.json` | replacement text and reasons quoting memories | merge proposal removed, quoted fields stripped |
| `memory-hook/` | ids, digests, counts, outer error messages | unchanged; checked for the text |

- It fails closed: nothing is deleted while a daemon or another process has the database or the cache open.
- It then reads those files and fails if the purged text, or a long key-like token from it that no other memory uses, remains.
  `memory-clean --compact` repeats the index rebuild and vacuum alone, for example after an interrupted purge.
- Linked memories (merge, supersede) and memories quoting the text are listed as `related_memories`; a paraphrase is not found.
- A cached vector saved under a scope that no memory uses any more (after `memory-rescope`) can remain; it holds no text.
- Not covered: your backups, filesystem snapshots (btrfs, ZFS, Time Machine), blocks an SSD has not overwritten, swap, agent
  transcripts, saved command output, and custom `--db` stores you do not name. Rotate a leaked credential in any case.
- Encrypted stores are refused for now.

## Container security boundary (`Dockerfile`, `compose.yaml`)

On Windows, read-only Git queries resolve `git.exe` from absolute `PATH` entries
and skip both the process and checkout working directories.
State directory permissions use native Windows ACL APIs.
Installation and process cleanup resolve Windows tools from the system directory.

When running Footnote inside Docker (for example on Windows hosts where Application Control blocks local unsigned builds), the container preserves the same local-only, read-only threat model:

- Runs as dedicated non-root user `footnote` (`10001:10001`) with `ENTRYPOINT ["footnote"]`, `cap_drop: [ALL]`, `no-new-privileges`, and `--read-only` rootfs (writable `/tmp` tmpfs only, `noexec`).
- Uses `--network none` for offline CLI, MCP, and daemon workloads. Only model downloads and the explicit network commands (`docs add`, `crawl`) use a bridged network, never `--network host`. On every `docker compose up`, the one-shot `footnote-models` service downloads the models listed in `FOOTNOTE_MODELS` that are missing (pinned revisions, SHA-256 checked; nothing once they are there; an empty value skips it). The `footnote-net` service runs the explicit commands. Neither mounts a workspace, so a container that can reach the network sees no repository. Both mount the state volume, which holds the memory database and its keys, and both run nothing but the image's own `footnote` binary.
- Stores secrets, databases, and daemon sockets inside a named Docker volume at `/state` (`0700`), never on a host bind-mount.
- Mounts user repositories read-only (`:ro`). Host-to-container path translation (`FOOTNOTE_PATH_MAP`) is operator-configured via environment variable only, matches full path-segment boundaries, and fails closed on `..` traversal segments before `known_project()` and `no_links()` run. Agent session files are not mounted into the container.
- Git trusts mounted repositories for ownership (`safe.directory`) only at `/workspace` and `/workspaces`, never `*`. Every git query Footnote runs turns `core.fsmonitor` off on the command line. `git status` is skipped for a repository that defines its own filter driver. So a repository's `.git/config` cannot start a program next to the state volume.
- The Compose daemon is bounded (`pids_limit`, `mem_limit`, rotated logs), so one runaway agent cannot exhaust the host.
- Base images are pinned by `@sha256` digest. The ONNX Runtime archive that `ort-sys` downloads at build time is checked against the hashes pinned in that crate, which `Cargo.lock` pins in turn. Digests are refreshed by hand, and the weekly scheduled pipeline reports pending dependency updates (ADR 0013), so the runtime image picks up Debian security fixes.

### One person per container

Docker support is for one person: their agents, sessions and MCP hosts using one memory, as on a host. **Anyone who can use the Docker engine can read, change and delete every memory in the state volume** (through `docker exec`, `docker cp`, or another container on the volume), so a stack shared between people is not supported.

- **Backups** (`footnote backup`) hold every memory in clear text. Store them with the same access rules as the volume.

## Out of scope

- An attacker who already has write access to your user account, the database file or the state folder: they can change anything Footnote can read.
- Quality of retrieval results (use a normal issue, with the benchmark protocol in `bench/`).
- Vulnerabilities in third-party models or libraries, unless Footnote's use of them is the cause.
