# Troubleshooting and FAQ

Use this page when something does not work. Start with the command that tells you most:

```bash
footnote status
```

It prints JSON: the version, the state folder, whether the Memory daemon is running, which agents are connected, and
under `failing` any step that failed at least 3 times in the last 24 hours.

## The agent does not see Footnote

1. Restart the agent. It reads its MCP configuration when it starts.
2. Run `footnote status`. Your agent should appear under `products.memory.agents` with `"hooks": true` and
   `"mcp_server": true`. If it is missing or false, run `footnote install --dry-run`, then `footnote install`
   (add `--agent <name>` for one agent).
3. If the install reports that a config file changed while it was updating, close the agent and run it again.
4. For a host you configured by hand (Cursor, Windsurf, Zed, VS Code, Cline), use the absolute path to `footnote` in its
   MCP entry. Desktop hosts often do not inherit your shell's `PATH`. See [Connect your agent](Connect-your-agent.md).
5. Check that nothing is switched off: `footnote config get memory.enabled`, `library.enabled`, `code.enabled`.

## The daemon does not start

Memory keeps a background process (the daemon) that holds the search models in memory so recall by meaning is fast.
`footnote status` shows `daemon_running`. The hook and the agent's MCP server can start the daemon on demand.
If you turn off `memory.resident` and no daemon is running, or startup takes more than 5 seconds, the MCP server handles requests itself.

By default, after 30 minutes without requests, the daemon releases the models and cached code graphs even if an agent stays connected.
The next request loads what it needs. On-demand daemons use `memory.idle_seconds` (default 1800) and also exit after that
long without open sessions. The Windows logon task passes `--idle-seconds 1800`. A daemon started manually without
`--idle-seconds` stays running after it releases the caches.

- On Linux you can start a shared one yourself:
  `footnote --db ~/.local/state/footnote/memory.db serve --mcp --daemon`.
- With the default models loaded it uses about 280 MB of memory on Windows and 300 MB on Linux, and about 45 MB after
  it unloads them ([BENCHMARKS.md](../../BENCHMARKS.md), `INF-35`, `#403`). On a small machine,
  `footnote config set memory.resident false` keeps no background process, so the hook recalls by keyword only. An
  agent's MCP server that recalls by meaning then loads its own copy of the models (about 280 MB on Windows).
- If hooks fail silently, look at `memory-hook/hook.log` in the state folder. It records the time and the failing stage
  only, never what you typed.

## The installer or program is blocked (Windows)

- **SmartScreen says "Windows protected your PC":** the installer is not code-signed. Choose **More info**, then **Run
  anyway**.
- **A company policy (Smart App Control, WDAC, AppLocker) blocks `footnote.exe`:** use [Docker](../../DOCKER.md) or
  [WSL 2](../../WSL.md). Do not weaken the policy.
- **`footnote` is not found in a new terminal:** run `footnote install --add-to-path`, then open a new terminal.

## The first ingestion is slow

- Indexing a folder makes keyword search available first. Meaning-based search follows as the documents are embedded in
  the background. Watch it with `footnote jobs`.
- Pause it with `footnote config set library.embed_paused true` and resume with `false`. Lower
  `library.embed_effort` (`low`, `medium`, `high`) to use fewer CPU cores.
- On Windows with a discrete GPU, `footnote gpu enable` speeds up bulk embedding. See
  [Install and update](Install-and-update.md).
- The first `footnote code-index` on a Rust project is slow because `rust-analyzer` builds the workspace once. Other
  languages index in milliseconds with the built-in parser. Only index repositories you trust.
- `footnote corpora index <folder> --no-embed` builds a keyword-only index and skips the embedding.

## Where are the logs and my data?

Everything lives in one state folder: `%LOCALAPPDATA%\footnote` on Windows, `~/.local/state/footnote` on Linux (or the
folder in `FOOTNOTE_STATE_DIR`). `footnote status` prints it as `state_dir`.

| Item | What it is |
|---|---|
| `memory.db` | Your agent memories. |
| `corpora/`, `docs/`, `code/` | Library indexes, cached docs, code graphs. |
| `models/` | Downloaded embedding models. |
| `memory-hook/hook.log` | Hook failures, outer stage only. |
| `memory-hook/activity.jsonl` | Which memories reached your agents, with ids and times (never what you typed). |
| `audit.jsonl` | Tamper-evident record of MCP calls (`engine_version` on every entry; bounded `error_category` of `validation`, `configuration`, `storage`, `timeout`, `internal`, or `unknown` on failed calls). Check it with `footnote audit verify --file <path>`. |
| `metrics.jsonl` | Step timings, only if you turn on `memory.metrics`. Read it with `footnote metrics`. |

Never copy a live `.db` file as a backup: see [docs/OPERATIONS.md](../OPERATIONS.md).

## FAQ

**Does anything leave my computer?** Search, memory and code queries stay local. The network is used only when you
run a command that needs it, such as `footnote models install`, `footnote gpu enable`, `footnote docs add` or the update
check. Details: [Privacy and data](Privacy-and-data.md).

**Can an agent change my documents?** No. Corpora are read-only to agents.

**How do I stop Footnote from fetching documentation sites?** `footnote config set library.crawler_enabled false`, or set
`FOOTNOTE_NO_LIVE_FETCH=1`.

**How do I remove it?** See the uninstall section of [Install and update](Install-and-update.md). Your data stays unless you
delete the state folder.

**Which agents work?** Claude Code, Codex CLI, Antigravity CLI, Grok and DeepSeek Harness are connected automatically; any
other MCP host through a manual entry. See [Connect your agent](Connect-your-agent.md).

## Report a bug

Open an issue at <https://gitlab.com/johanproust/footnote/-/work_items>. Include:

1. Your operating system, architecture and shell.
2. The output of `footnote --version`.
3. Which agent you use.
4. The exact command you ran, its exit code and its output, with any private paths or credentials removed.

For a security problem, do not open a public issue: follow [SECURITY.md](../../SECURITY.md).
