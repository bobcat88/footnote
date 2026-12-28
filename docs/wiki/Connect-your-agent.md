# Connect your agent

This page connects Footnote to your coding agent, so the agent can recall memories, search your documents and query your
code graph. It assumes Footnote is [installed](Install-and-update.md).

## Connect the agents on this computer

`footnote install` finds Claude Code, Codex CLI, Antigravity CLI (`agy`), Grok and DeepSeek Harness and registers
Footnote with each. It adds an MCP server, the hooks and a `/remember` command. It never overwrites an existing
entry, and it backs up every file it changes.

```bash
footnote install --dry-run   # preview: which files would change
footnote install             # Memory and Lean, the default
```

Then restart the agent. Useful variants:

| Command | What it does |
|---|---|
| `footnote install --memory` | Memory only (MCP server, memory hooks, `/remember`). |
| `footnote install --lean` | Only the shell-output hook. |
| `footnote install --memory --agent codex` | Repair or reconnect one agent. Use the agent name shown by `footnote status`. |
| `footnote install --add-to-path` | Put the folder holding `footnote` on your user PATH. |

If the installer says an agent's config file changed while it was updating, close that agent and run the command again.

## Any other MCP agent

For Cursor, Windsurf, Zed, VS Code, Cline or another host that speaks MCP over stdio, add this entry to its MCP
configuration. Use absolute paths: desktop hosts often do not inherit your shell's `PATH`.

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

The default `memory.db` is `%LOCALAPPDATA%\footnote\memory.db` on Windows and `~/.local/state/footnote/memory.db` on
Linux (use forward slashes in JSON). More hosts and details: [HOW-TO.md](../../HOW-TO.md).

## What the hooks do

Hooks are small commands your agent runs at set moments. Footnote's own hook calls no model. Measured on Windows 11, a
warm prompt-time hook answers in 16.41 ms at the median ([BENCHMARKS.md](../../BENCHMARKS.md)).

| Moment | What Footnote does |
|---|---|
| Session start | Gives the agent your latest handoff, project facts and binding preferences, and says whether a code graph or cached docs exist for the project. |
| Each prompt | Recalls the memories that match what you asked. |
| Before an edit | Shows the agent which code the change affects, when a code graph exists. |
| Before a shell command | Lean: runs test, build and `git` commands through `footnote run`, which shortens the output and keeps the full text. In Claude Code it also stops agents from guessing how long a command takes, see below. |
| End of a turn | Asks the agent to save what is worth keeping, and offers a handoff before a very long session gets costly. |

Memory and its hooks are described in [Footnote Memory](Memory.md); code lookups in [Footnote Code](Code.md).

**Long commands in Claude Code.** Claude Code tells the agent when a background command ends, so nobody needs to guess:

- If you set `BASH_DEFAULT_TIMEOUT_MS` in the `env` part of your Claude Code settings, Footnote drops any shorter time
  limit the agent picks for a foreground command. The result then comes back in the same call.
- When the agent checks a background command a second time while it still runs, Footnote answers once with how to wait
  for it. The same command sent again runs, so the agent can still follow a server's log.

Use `footnote run --stdin --family git` to replay saved `git diff` or `git show` output with its edits visible.
For numbered, path-prefixed ripgrep context, Footnote keeps match lines intact and shortens the paths on nearby lines.

## What they cost in tokens

Everything Footnote adds to a turn goes through one shared budget, and the same memory is never delivered twice by hook
and MCP in one session. From [BENCHMARKS.md](../../BENCHMARKS.md) (deterministic replay of a long real session):

- The session-start injection is capped at 3,400 bytes. In the replay it fell from 6,267 to 2,688 bytes (-57.1%).
- A prompt turn is capped at 1,200 bytes; the replayed turns used 982 and 734 bytes.
- The default MCP tool list contains ten tools, including `footnote_code`, and stays under a 4,000-byte cap.

Two things do cost extra turns: save requests (`memory.every_turns`, `memory.every_steps`) and agent-written skill
changes (`memory.skill_rewrite`, off by default). `footnote options` lists every option with its benefit and its cost.
Design and thresholds: [docs/HOOK-MCP-BUDGET.md](../HOOK-MCP-BUDGET.md).

## Check that the agent sees Footnote

```bash
footnote status
```

It prints JSON. Under `products.memory.agents`, each connected agent should show `"hooks": true` and
`"mcp_server": true`. In the agent itself, start a new session: its tool list should include Footnote's tools such as
`footnote_recall`, `footnote_get` and `footnote_code`. If not, see
[Troubleshooting and FAQ](Troubleshooting-and-FAQ.md).

## Turn Footnote off

- **Everywhere, at once, without restarting the agent:** `footnote config set memory.enabled false` (the Memory hooks do
  nothing). `library.enabled` and `code.enabled` set to `false` remove those tools from the agent's tool list the same
  way. Set them back to `true` to turn them on again.
- **For good:** `footnote uninstall --memory --lean` removes the hooks and MCP entries from your agents and keeps your data.
- **Stop tracking one project:** `footnote projects ignore <name>` stops recording and listing a project when an agent
  starts a session there. Its memories stay. `footnote projects unignore <name>` brings it back.

Footnote has no per-project switch for the hooks themselves.
