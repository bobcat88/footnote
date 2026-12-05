# Footnote in WSL 2 for agents on Windows

For one person on Windows: Footnote runs as a Linux program inside WSL 2, and your agents on Windows (Claude Code, Codex,
Antigravity, or any other MCP host) reach it through `wsl.exe`. It is the other way, besides [Docker](DOCKER.md), when
Windows blocks local builds (Smart App Control or a WDAC policy: `os error 4551`), and the fastest one when your
repositories live on WSL's own disk (ext4) and you open them from Windows (`\\wsl.localhost\<distro>\...`).

## When it pays off

Windows 11, WSL 2 Ubuntu, 23 November 2026, quiet machine. From PowerShell, 30 runs each (10 for `git status`), p50 (p95):

| From Windows | `docker exec` | `wsl.exe`, repository on `/mnt/c` | `wsl.exe`, repository on ext4 |
|---|---:|---:|---:|
| `footnote --version` | 72 ms (76) | 68 ms (80) | 68 ms (80) |
| memory hook, `UserPromptSubmit` | 73 ms (82) | 67 ms (77) | 69 ms (76) |
| `git status` of this repository, as the `Stop` hook runs it | 1,755 ms (2,040) | 2,265 ms (2,933) | 97 ms (113) |

- **Per prompt, WSL is not faster:** starting Footnote costs about the same through `wsl.exe` as through `docker exec`.
- **Where the repository lives is what matters.** A Windows folder read from Linux is slow either way, through Docker's bind mount or WSL's `/mnt/c`. A repository on WSL's ext4 is read twenty times faster.
  - It speeds up everything that reads the repository: the `Stop` hook's `git status` (4-second budget), `footnote grep` and `footnote code-index`.
  - Keep your repositories in WSL (for example `~/workspaces`) and open them from Windows through `\\wsl.localhost\<distro>\...`.

## Install

Requirements: WSL 2 with Ubuntu 24.04 or Debian 13 or later. The Linux release needs glibc 2.38 or newer, plus `curl`,
`libgomp1` and `libssl3t64` (most installs have them). From PowerShell, in a checkout of this repository (on `C:` or in
WSL):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\wsl-agents.ps1
```

Then restart each agent. The script works in two steps.

**1. `scripts/wsl-install.sh`, inside WSL:**

- **Binary:** reuses a `footnote` already on the Linux `PATH`, or installs the latest Linux release with its official
  installer, into `~/.cargo/bin`. Your shell startup files are left unchanged.
- **Wrapper:** writes `~/.local/bin/footnote-wsl-env`, the command your agents run. It starts Footnote with a Linux-only
  `PATH`, the state folder `~/.local/state/footnote`, and the path map. A wrapper that you wrote yourself is kept.
- **Path map:** writes `~/.local/state/footnote/wsl-path-map.env` once. It maps `\\wsl.localhost\<distro>` and
  `\\wsl$\<distro>` to `/`, and each mounted drive `X:\` to `/mnt/x`, so a hook that receives a Windows path reads the
  same folder in WSL. A map that already holds a mapping is kept: edit it freely, then restart the agents. Drive letters
  match in any case; the rest of a prefix matches exactly, so keep the distribution name as `wsl -l` writes it.
- **Models:** installs the default models when they are missing, and selects them only while no model is selected.

**2. `scripts\docker-agents.ps1 -Transport wsl`, on Windows:** registers the `footnote-memory` MCP server and the memory
hooks with Claude Code, Codex and Antigravity (the same files, events and timeouts as [DOCKER.md](DOCKER.md#2-agents)):

```text
MCP server:   C:/Windows/System32/wsl.exe -d <distro> -e /home/<user>/.local/bin/footnote-wsl-env --db /home/<user>/.local/state/footnote/memory.db mcp
memory hooks: C:/Windows/System32/wsl.exe -d <distro> -e //home/<user>/.local/bin/footnote-wsl-env hook
```

The hook path starts with `//` on purpose. Claude Code runs hooks through Git Bash, which would rewrite a path starting
with a single `/` into a Windows path; it passes `//home/...` on as `/home/...`.

Options:
- `-Distro <name>`: the WSL distribution (default `Ubuntu`, or `FOOTNOTE_WSL_DISTRO`).
- `-Agents claude,codex,antigravity`, or `none` to register nothing.
- `-DryRun`: shows what would change; installs and writes nothing.
- `-Force`: replaces existing entries. Run it once after the earlier WSL scripts, whose entries used `--`.
- `-Remove`: deletes only the entries that start Footnote through `wsl.exe`.

### Any other MCP host

The script prints this entry at the end:

```json
{
  "mcpServers": {
    "footnote-memory": {
      "command": "C:/Windows/System32/wsl.exe",
      "args": ["-d", "Ubuntu", "-e", "/home/<user>/.local/bin/footnote-wsl-env", "--db", "/home/<user>/.local/state/footnote/memory.db", "mcp"]
    }
  }
}
```

- A host with Claude Code-style command hooks can also run the hook command above.
- Without such hooks, memory still works through the MCP tools (`footnote_wake_up`, `footnote_recall`, `footnote_remember`).
- An agent that runs **inside** WSL needs none of this: run `footnote install` there (see
  [Agents inside WSL](#agents-inside-wsl)). For another MCP host inside WSL,
  use the absolute path of `footnote` (`command -v footnote`) with `--db ~/.local/state/footnote/memory.db mcp`.

## Agents inside WSL

An agent that runs inside WSL gets everything Footnote offers: Lean (`footnote run`), `gain` and `usage` from its own
session files, the session handoff and the test or fix-commit requests. A Windows agent that reaches WSL through
`wsl.exe` gets memory only (see [Limits](#limits)). If you type `claude` in a WSL terminal and get the Windows program,
you are in the second case. This section moves you to the first. Claude Code is the example; Codex and Antigravity
follow the same steps with their own installers.

**1. Check which `claude` runs:**

```bash
type -a claude
file -L ~/.local/bin/claude
```

- `ELF 64-bit` under `~/.local/share/claude/versions/` is the Linux program: go to step 4.
- A path under `/mnt/c/...`, or `PE32+ executable`, is the Windows program. An earlier WSL script may have linked
  `~/.local/bin/claude` to it (see [Update and removal](#update-and-removal)).

**2. Remove the Windows link.** Note where it points first, so you can roll back:

```bash
readlink ~/.local/bin/claude                       # for example /mnt/c/Users/<user>/.local/bin/claude.exe
rm ~/.local/bin/claude                             # removes the link only, not the Windows program
# roll back: ln -s <the path printed above> ~/.local/bin/claude
```

Do not delete the target: your Windows Claude Code still uses it.

**3. Install Claude Code for Linux.** Run Anthropic's official Linux installer, inside WSL:

```bash
curl -fsSL https://claude.ai/install.sh | bash
```

It writes the launcher `~/.local/bin/claude`, which points to `~/.local/share/claude/versions/<version>`. Open a new
terminal and run step 1 again.

**4. Log in again, inside WSL.** Credentials are per install. Run `claude` in WSL and sign in there. Do not copy the
Windows credential files: they hold a refresh token that rotates, so a copy goes stale as soon as one install uses it.

**5. Register Footnote in WSL.** First check that `footnote` is the Linux program. WSL appends the Windows `PATH` after
the Linux one by default, so a Windows shim can be found when no Linux copy is installed:

```bash
type -a footnote
file -L "$(command -v footnote)"
```

The first match should be a Linux path, normally `~/.cargo/bin/footnote`, and `file` should report `ELF 64-bit`. If
`footnote` is not found, or the first match is under `/mnt/c/`, install the Linux release first (see
[Update and removal](#update-and-removal)). Then run:

```bash
footnote install
```

This writes the hooks and the MCP server into WSL's `~/.claude/settings.json`, apart from the Windows ones.

**6. Check with a first session.** Start `claude` in a repository, run a few shell commands (`git status`), end the
session, then:

```bash
footnote gain --days 1       # shell.commands grows after the session
footnote gain --missed       # files_scanned is above 0
```

If the numbers stay flat, run step 1 again: the Windows program is still the one that starts.

## Update and removal

- **Update:** run the release installer again inside WSL. It replaces `~/.cargo/bin/footnote`; a running daemon exits
  when its binary is replaced, and the next hook starts the new one. `footnote update` is for Windows only.
  ```bash
  curl --proto '=https' --tlsv1.2 -LsSf https://gitlab.com/johanproust/footnote/-/releases/permalink/latest/downloads/footnote-installer.sh | INSTALLER_NO_MODIFY_PATH=1 sh
  ```
  Running `scripts\wsl-agents.ps1` again does not update: it keeps the `footnote` it finds. The last line of
  `~/.local/bin/footnote-wsl-env` names the binary the agents run.
- **Removal:** `scripts\wsl-agents.ps1 -Remove` removes the agent entries, even after WSL itself was uninstalled. The
  state folder, with your memories, stays in WSL until you delete it.
- **Setups from the earlier WSL scripts:** the install step points out what they left, and changes none of it:
  - a `footnote-memory.service` that is still enabled: it is no longer needed, since the memory hook starts the daemon;
  - `~/.local/bin/footnote-wsl-codebase` and its clones;
  - the `# >>> footnote-wsl >>>` block of `~/.profile`;
  - `~/.local/bin/claude`, `codex` or `agy` linking to Windows programs;
  - the Git Bash shim `%USERPROFILE%\.local\bin\footnote` on Windows.

  An earlier binary in `~/.local/bin/footnote` is kept and used. Delete it, then run the script again, to move to the
  release.

## Limits

- **One person, as with Docker:** anyone who can run commands in this WSL distribution can read every memory.
- **Choose one mode:** Footnote in WSL, natively on Windows and in Docker each keep their own state folder and their own
  hooks. Remove one mode's entries (`-Remove`) before you register another.
- **What stays off for agents on Windows:**
  - Footnote reads only WSL's own agent session files, so `usage` and `gain` count what runs inside WSL.
  - The session handoff and the test or fix-commit requests are off: they read the session transcript, which Footnote does
    not map from Windows.
  - Lean (`footnote run`) is off: its commands would run on the agent's side, in Windows, with Windows' git config,
    its `safe.directory` list and Windows worktree paths. A shell event whose working folder is a Windows path is passed
    through unchanged (logged as `windows-agent`), whatever the tool is called. To get Lean, run the agent inside WSL
    ([Agents inside WSL](#agents-inside-wsl)).
  - Which `footnote` a hook finds depends on the shell. A non-login `bash -c` from Windows keeps the Windows `PATH`: it
    finds the Windows shims (`footnote` is the Git Bash shim, `codex` the npm shim). `bash -lc` puts the Linux
    directories first (for example `~/.cargo/bin`) and finds the Linux programs. Check with `type -a footnote`
    in each.
  - The launcher does not use the WSL install.
- **The first hook after WSL starts** takes a few seconds: it starts WSL and the memory daemon. After that, measured on
  26 November 2026 through Git Bash (as Claude Code runs hooks) with recall over 30 memories:
  - about 180 ms per hook with the repository on WSL's ext4;
  - 470 to 740 ms with the repository on `C:`, read through `/mnt/c`.
- **Tested** on one machine only: Windows 11 with Ubuntu 26.04 in WSL 2.
