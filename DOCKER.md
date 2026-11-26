# Footnote in Docker (Windows, Linux, macOS)

Docker support is for **one person**: your agents and their parallel sessions share one memory database in one
long-lived, hardened container, as they would on a host. Use it when:

- **Windows blocks local builds**: Smart App Control or a managed WDAC / AppLocker policy stops `cargo build` at the
  first build script (`os error 4551`) and blocks an unsigned `footnote.exe`. Use the container instead of weakening the
  policy.
- **You want one warm daemon** for all your agents: the embedding models stay loaded, and the memory hooks reach them
  through `docker exec`.

Anyone who can use the Docker engine can read, change and delete every memory in the container
([SECURITY.md → One person per container](SECURITY.md#one-person-per-container)). Like [HOW-TO.md](HOW-TO.md), this
guide is written for humans and AI coding agents.

---

## 1. Install

Requirements: Docker Desktop (Windows, macOS; WSL 2 backend on Windows) or Docker Engine with Compose v2 (Linux).

1. **Settings.** In the repository root, copy `.env.example` to `.env` and set `FOOTNOTE_WORKSPACES` to the host folder
   that holds your repositories. It is mounted read-only at `/workspaces`. Every other setting is optional and listed in
   `.env.example`, with its default.

   ```powershell
   copy .env.example .env      # Linux / macOS: cp .env.example .env
   ```

2. **Start.** The first run builds the image (several minutes), downloads the models of `FOOTNOTE_MODELS` (about
   200 MB, once), then starts the daemon.

   ```bash
   docker compose up -d
   docker compose logs footnote-models   # what was installed
   ```

3. **Register your agents.** Run the script, then restart each agent.

   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\docker-agents.ps1   # Windows
   ```

   ```bash
   bash scripts/docker-agents.sh                                                   # Linux / macOS (needs python3)
   ```

`docker exec footnote footnote status` shows the database, the models and the daemon.

## 2. Agents

The script detects **Claude Code, Codex and Antigravity** (also Antigravity's T3 Code provider folders and
`$GEMINI_HOME`). For each one it registers the `footnote-memory` MCP server and the memory hooks that
`footnote install --memory` writes on a host:
- the memory pack at session start;
- recall on each prompt;
- the save request at stop.

| Agent | MCP server | Memory hooks |
|---|---|---|
| Claude Code | `claude mcp add --scope user` | `~/.claude/settings.json`: SessionStart 15 s, UserPromptSubmit 10 s, Stop 5 s |
| Codex | `[mcp_servers.footnote-memory]` in `config.toml` | `hooks.json`, same events |
| Antigravity | `mcpServers` in `<config>/mcp_config.json` | `<config>/hooks.json`, entry `"footnote-memory"`: SessionStart, PreInvocation, Stop |

- **Your choice of agents:**
  - `-Agents claude,codex` / `--agents claude,codex` registers only those.
  - `-Agents none` / `--agents none` registers nothing.
  - Left out, every detected agent is registered.
- **What it touches:** existing entries are kept, and a Footnote memory hook that is already there is not doubled. `-Force` / `--force` replaces them.
- **Removal:** `-Remove` / `--remove` deletes only the entries that run Footnote through `docker exec -i`, and leaves native `footnote` entries alone.
- **Trial run:** `-DryRun` / `--dry-run` shows what would change. `-HomeDir` / `--home` points the file edits at another folder.
- **Edited files:** each one is backed up once (`<file>.footnote-backup`) and replaced atomically. A JSON file with comments is left for you to edit.
- **Container name:** taken from `FOOTNOTE_CONTAINER_NAME` (environment or `.env`), otherwise `footnote`.

### Any other MCP host

The script prints this entry at the end. Add it to the host's MCP settings, with the absolute path of `docker`, because
GUI hosts do not inherit the shell `PATH`.

```json
{
  "mcpServers": {
    "footnote-memory": {
      "command": "/ABSOLUTE/PATH/TO/docker",
      "args": ["exec", "-i", "footnote", "footnote", "--db", "/state/memory.db", "mcp"]
    }
  }
}
```

- A host with Claude Code-style command hooks can also run `/ABSOLUTE/PATH/TO/docker exec -i footnote footnote hook` on its session-start, prompt and stop events. Quote the path when it has a space.
- Without such hooks, memory still works through the MCP tools (`footnote_wake_up`, `footnote_recall`, `footnote_remember`).
- Hook round trip, measured on 26 November 2026 (Windows 11, Docker Desktop, warm daemon, through Git Bash as Claude
  Code runs hooks, a repository on `C:`, 30 memories; p50 of 20):
  - about 400 ms per prompt (`UserPromptSubmit`, with recall);
  - 400 ms at `Stop`;
  - 650 ms at `SessionStart`.

  Most of it is reading the repository through Docker Desktop's mount: the same hooks through WSL with the repository
  on WSL's own disk take about 180 ms ([WSL.md](WSL.md)).

## 3. Daily Use

- **Code graph:** run `docker exec footnote footnote code-index /workspaces/<repo>` once per repository, and again after
  changes (tree-sitter, seconds per repository). A hook session started in a repository also makes it known.
  - In Git Bash, prefix the command with `MSYS_NO_PATHCONV=1`, otherwise `/workspaces` is rewritten into a Windows path.
- **Documentation sites:** `docker compose run --rm footnote-net docs add <url>` (also `docs refresh`, `crawl`). This
  service reaches the network but mounts no repository.
- **Models:**
  - Add a model to `FOOTNOTE_MODELS`, or run `docker compose run --rm footnote-net models install <name>`.
  - Choose with `docker exec footnote footnote models use <name> ...`. Your choice is kept: `docker compose up -d` selects the models of `FOOTNOTE_MODELS` only while none is selected.
  - The daemon picks up a new selection by itself. The previous models stay in memory until `docker compose restart footnote`.
  - A model removed with `footnote models remove` comes back on the next `up` while it is still listed in `FOOTNOTE_MODELS`. Take it out of `.env` too.
- **Path mapping:** agents on the host send host paths (`cwd`, `footnote_code` `root`).
  - `FOOTNOTE_PATH_MAP`, derived from `FOOTNOTE_WORKSPACES`, translates them (`C:\Users\<user>\repos\app` → `/workspaces/app`).
  - It matches whole path segments only, and refuses `..`.
  - Keep every repository under that one folder, and don't point it at a home or Desktop folder: the container sees all of it, read-only.

## 4. Update, Backup and Restore

**Update:** `git pull`, then `docker compose up -d --build`. The state volume is kept. Recreating the container ends
open MCP sessions, so restart or reconnect each agent afterwards.

**Backup:** this makes a consistent copy of the database in the current folder.

```bash
docker exec footnote footnote --db /state/memory.db backup --output /state/memory-backup.db
docker cp footnote:/state/memory-backup.db .
docker exec footnote rm /state/memory-backup.db
```

The backup holds every memory in clear text: keep it where only you can read it. Before an update, also tag the
working image (`docker tag footnote:local footnote:previous`). An older image refuses a database migrated to a newer
schema, so you can go back with `FOOTNOTE_IMAGE=footnote:previous` plus the backup.

**Restore:** replace `footnote-state` below with your `FOOTNOTE_STATE_VOLUME` if you set one.

1. `docker compose stop`
2. Put the backup in place and clear the database's sidecars and its derived index. In PowerShell (Linux / macOS:
   replace `` ` `` with `\`, and make the backup readable by UID `10001`):
   ```powershell
   docker run --rm --network none --read-only --tmpfs /tmp:rw,noexec,nosuid,size=64m `
     --cap-drop=ALL --security-opt=no-new-privileges:true `
     -v footnote-state:/state -v "${PWD}:/backups:ro" --entrypoint sh footnote:local `
     -c "rm -rf /state/memory.db /state/memory.db-journal /state/memory.db-wal /state/memory.db-shm /state/memory.db.tantivy && cp /backups/memory-backup.db /state/memory.db && chmod 0600 /state/memory.db"
   ```
   Keep `audit.jsonl` with `audit.key` (never only one of them), `memory.json` and `models/`.
3. `docker compose up -d`. Then check with `docker exec footnote footnote status` and
   `docker exec footnote footnote --db /state/memory.db search "<word from a memory>"`.

## 5. Limits

| Part | In Docker |
|---|---|
| Memory, MCP server, memory hooks, Library (Markdown, text, web docs), Code (tree-sitter), `grep` | Supported |
| Semantic models | ONNX models only: the image is built without llama.cpp, so GGUF models are refused |
| Compiler code indexers (`code-index --deep`) | Not in the image |
| Live fetch on a weak `find` match, scheduled `memory-clean`, `agent-commit` | Off: the daemon has no network and no agent CLI |
| Handoff at the end of a long session, test and fix-commit requests | Off: agent session files are not mounted |
| `usage` / `gain` from your agents' sessions | Off, for the same reason. Footnote's own MCP trimming is still counted |
| Lean (`footnote run`) | Not for a Windows host: commands would run inside the Linux container |
| `footnote install`, `update`, `rollback`, the launcher, `personal`, GPU | Not applicable: use the script, rebuild to update, the rest is native-only |

A Stop hook that asks for a save also reads `git status` of the repository, within a 4 s budget. A Windows checkout with
CRLF line endings can show files as changed there, because git in the container does not convert line endings.

## 6. Troubleshooting

| Symptom | Fix |
|---|---|
| `set FOOTNOTE_WORKSPACES in .env …` | Set it in `.env` next to `compose.yaml` (Section 1) |
| Recall finds only exact words | `docker compose logs footnote-models` says why the models are missing; run `docker compose up -d` again once the network is back |
| The agent shows `footnote-memory` as failed, or a hook error on each prompt | `docker compose up -d`; register the absolute path of `docker` |
| `… is not a project Footnote knows` from `footnote_code` | `docker exec footnote footnote code-index /workspaces/<repo>`, or the repository is outside `FOOTNOTE_WORKSPACES` |
| `no code graph at …` | Pass the repository root, not a subfolder |
| `attempt to write a readonly database` | The volume was written as root once: `docker run --rm -u 0 -v footnote-state:/state --entrypoint chown footnote:local -R 10001:10001 /state` |
| Full isolated check of an image | `bash scripts/docker-smoke.sh footnote:local` (temporary volume and containers, removed on exit) |
