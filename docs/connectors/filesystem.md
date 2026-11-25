# Filesystem, read-only

Lets an agent read and search files in the folders you name. The connector adds no way to change files: started with
`--read-only`, the server withholds every tool that writes, moves or deletes. The client's own tools are another
matter: Claude Code's Write, Edit and Bash, or Codex's shell, can still change files in those folders when the client's
permissions allow it.

Catalog id: `filesystem-read-only` · Reviewed: 2026-11-25 · Clients: Claude Code, Codex · Checked: partial, Windows 11
only (see the [record](#verification-record))

## Purpose

Give an agent read access to a folder outside its working directory, for example a reference manual, a
specification or another project's code, through tools that cannot change anything there.

## Provenance

| | |
|---|---|
| Source | [`modelcontextprotocol/servers`](https://github.com/modelcontextprotocol/servers), folder `src/filesystem`: the Model Context Protocol project's reference servers |
| Package | npm, `@modelcontextprotocol/server-filesystem@2.4.0` |
| Pinned version | `2.4.0` |
| Integrity | `sha512-BoT8Gws5MsetfAey4vDyuzy8WYQES6mGYLSShuqSNGAC0X0NBV4p78/R78KfW4RkxtWz+zxhS9jwhzJrQUTt2Q==` (the package's own tarball; see Verify, step 1) |
| Build provenance | npm provenance (SLSA v1) published with the version: built by GitHub Actions (`.github/workflows/release.yml`) from the repository's tag `v2.5.0`, commit [`c799c8552b0f27b7a33a7b9233773da144dddcf5`](https://github.com/modelcontextprotocol/servers/tree/c799c8552b0f27b7a33a7b9233773da144dddcf5/src/filesystem). Its subject digest is the integrity hash above, and `src/filesystem/package.json` at that commit is byte for byte the one in the tarball. Read from the registry's attestation (`npm view @modelcontextprotocol/server-filesystem@2.4.0 dist.attestations` gives its URL); its signature was not checked for this entry. |
| Licence | Apache-2.0 and MIT, mixed. The repository's [`LICENSE`](https://github.com/modelcontextprotocol/servers/blob/c799c8552b0f27b7a33a7b9233773da144dddcf5/LICENSE) at that commit says the project is moving from MIT to Apache-2.0: new code, and code whose authors agreed to relicense, is Apache-2.0; code from authors who have not agreed stays MIT; documentation is CC-BY-4.0. It does not say which files are which. Both licences allow use at work. `src/filesystem` has no licence file of its own. The npm metadata says `SEE LICENSE IN LICENSE` (it said `MIT` up to version 2026.1.14), the tarball holds no LICENSE file, and the package README still says MIT. |

The package has five direct dependencies, each in a semver range: `@modelcontextprotocol/server` `^2.3.1`,
`@modelcontextprotocol/node` `^2.1.1`, `zod` `^4.2.0`, `diff` `^8.0.3` and `minimatch` `^11.0.4`. `npx` installs the
newest release in each range, so a later install can run newer code than was reviewed. On 2026-11-25 it installed 12
packages, the server included, among them `@modelcontextprotocol/server` 2.4.0, `@modelcontextprotocol/core` 2.4.0,
`@modelcontextprotocol/node` 2.1.2, `zod` 4.6.7, `diff` 8.0.4, `minimatch` 11.0.9 and `hono` 4.13.22. Their licences
are Apache-2.0, MIT, BSD-3-Clause and BlueOak-1.0.0.

## Compatibility

- Node.js 24 or later (`node --version`): the package declares `engines.node >= 24`.
- Transport: stdio. The client starts the server as a child process; nothing listens on a port.
- Clients: Claude Code and Codex. Checked on Windows 11 only, with Claude Code 2.1.332, Codex 0.170.0 and Node.js
  24.22.3. Not checked: macOS and Linux, Codex starting the server, and either client listing the tools or calling one
  (the Inspector did that; see the record).
- Cost per turn, for a client that puts every tool schema in the prompt: the whole `tools/list` result is 12,169 bytes
  (about 3,042 tokens at 4 bytes per token). The part a model reads, each tool's `name`, `description` and
  `inputSchema`, is 8,460 bytes (about 2,115 tokens). `read_file`, a deprecated alias that duplicates `read_text_file`,
  takes 1,003 of the 12,169 bytes (681 of the 8,460). Measured as `JSON.stringify` of the Inspector's `tools/list`
  output.

## Permissions

| What | Granted |
|---|---|
| Files | Read the folders given on the command line, and the files and folders inside them; a path outside them is refused. `--confine-roots` keeps it that way. Without it, a client that connects with the 2025-era handshake and supports MCP Roots replaces these folders with its own roots, such as its working directory (package README, "Method 2"). With it, the client's roots can only narrow access to part of these folders. `list_allowed_directories` shows the folders in force. |
| Links | A symlink whose target is outside the folders is refused when the server checks the path. On Windows the server cannot tie the open to the directory it checked (on macOS and Linux it does, per the package README): a local process that can write inside a shared folder can swap a parent directory for a junction between the check and the open, and redirect a read outside the folders (package README, "Limit on Windows"). Do not share a folder that untrusted processes or users can write to. |
| Writes | None through this connector. `--read-only` registers only the tools annotated `readOnlyHint: true`; a call to a write tool fails as an unknown tool, whatever the client allows. The client's own tools (Claude Code's Write, Edit and Bash, Codex's shell) follow the client's permissions, not this connector. |
| Network | None while it runs (every tool sets `openWorldHint: false`). `npx` downloads the package from the npm registry the first time. |
| Credentials | None. |

Tools listed with `--read-only`: `read_text_file`, `read_file` (deprecated alias), `read_media_file`,
`read_multiple_files`, `list_directory`, `list_directory_with_sizes`, `directory_tree`, `search_files`,
`get_file_info`, `list_allowed_directories`. Files in the folders can also be read as MCP resources.

Name only the folders the agent needs. For defence in depth, also make them read-only for the account the agent runs
as: that holds for the client's own tools too.

## Enable

Replace `<folder>` with the absolute path of the folder to share (several folders: list them one after the other).
The name `fs-readonly` is how the tools appear in the client. Keep both flags: `--read-only` withholds the write
tools, `--confine-roots` keeps the client's Roots inside the folders you name.

**Claude Code** (`--scope user`: every project of this account; leave it out for the current project only):

```bash
# macOS, Linux
claude mcp add --scope user fs-readonly -- npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder>
```

```powershell
# Windows: npx is a .cmd script, so it starts through cmd
claude mcp add --scope user fs-readonly -- cmd /c npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder>
```

**Codex:**

```bash
codex mcp add fs-readonly -- npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder>
```

Start a new agent session afterwards: a running session does not pick up a new server.

## Verify

1. The package is the one reviewed: `npm view @modelcontextprotocol/server-filesystem@2.4.0 dist.integrity` prints the
   registry's hash, which must equal the Integrity line above. The hash covers the package's own tarball only. Its
   dependencies are resolved when `npx` installs it; their hashes are in the `package-lock.json` of the `_npx` folder
   named under Remove.
2. The client has it: `claude mcp list` starts each server and marks `fs-readonly` connected. `codex mcp get fs-readonly`
   shows the command above (Codex does not start the server for this).
3. Its tools: in a Claude Code session, `/mcp` then `fs-readonly` lists the ten tools above and no tool that writes.
4. The folders in force: ask "Use fs-readonly's list_allowed_directories and quote the answer." It lists the folders
   you named, or only part of them if the client sent MCP Roots inside them. A folder outside the ones you named means
   the server runs without `--confine-roots`: remove it and add it again with the command above.
5. One read-only call on test data: put a file `hello.txt` in a test folder shared as above, and ask the agent
   "Use fs-readonly to read hello.txt in <folder> and quote it." The answer quotes the file. Check which tool did it:
   Claude Code names the connector's tools `mcp__fs-readonly__<tool>`, so the call shown should be
   `mcp__fs-readonly__read_text_file`, not the client's own Read. In Codex, the call shown should be to the
   `fs-readonly` server, not a shell command.
6. Writing is refused: ask "Use fs-readonly to write a file in <folder>." The connector has no tool for it. If a file
   appears anyway, look at the tool that was called: a client tool such as Claude Code's Write or Bash, or Codex's
   shell, acts under the client's permissions, not through this connector.

To check without touching your own setup, use a fresh client profile: an empty folder in `CLAUDE_CONFIG_DIR` for
Claude Code, or in `CODEX_HOME` for Codex, for the duration of the check. A fresh profile asks you to sign in before the
agent can answer.

Steps 3 to 6 without an agent session, with the MCP project's Inspector (also Node.js 24 here):

```bash
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/list
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/call --tool-name list_allowed_directories
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/call --tool-name read_text_file --tool-arg path=<folder>/hello.txt
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/call --tool-name write_file --tool-arg path=<folder>/new.txt --tool-arg content=x
```

The first lists the ten tools; the second answers `Allowed directories:` and the folder; the third returns the file's
text; the fourth fails with `Tool 'write_file' not found on server.` and creates nothing. For this entry the first,
third and fourth were run without `--confine-roots` (see the record). The Inspector sends no Roots, so it does not
show how `--confine-roots` treats a client that does.

## Remove

```bash
claude mcp remove --scope user fs-readonly
codex mcp remove fs-readonly
```

Remove the server from the scope you added it to. The Claude Code command above is for `--scope user`, as in Enable.
If you left `--scope` out when adding, the server is in the local scope: `claude mcp remove --scope local fs-readonly`
(not run for this entry). `claude mcp list` then no longer shows it.

Removing the server stops the client from starting it. The copy `npx` installed stays on disk, and
`npm cache clean --force` does not remove it: it is in a folder `_npx/<hash>` under the npm cache root, which
`npm config get cache` prints. Delete the `_npx` folder whose `package-lock.json` lists the server; the Inspector, if
you ran it, has its own. Neither holds data of yours.

## Verification record

Status: **partial**. Checked on 2026-11-25 on Windows 11, Node.js 24.22.3, in fresh profiles (empty
`CLAUDE_CONFIG_DIR` and `CODEX_HOME`, a separate npm cache) on a test folder holding `hello.txt` and `notes/todo.md`.

The client runs and the first three Inspector runs used `--read-only` without `--confine-roots`, which was added to
the commands afterwards. Only the `list_allowed_directories` call was run with both flags.

| Check | Claude Code 2.1.332 | Codex 0.170.0 |
|---|---|---|
| Enable (without `--confine-roots`) | Windows command: `fs-readonly` written to the fresh profile's user config | added as a global server of the fresh profile |
| Client sees it | `claude mcp list` and `claude mcp get`: connected | `codex mcp list` / `get`: listed, enabled; the server was not started |
| Tool list (Inspector 2.16.0, `tools/list`) | the ten tools above, none that writes; 12,169 bytes | same server |
| Folders in force (Inspector, `list_allowed_directories`, both flags) | the server took both flags and answered `Allowed directories:` and the test folder | same server |
| Read-only call (Inspector, `read_text_file` on `hello.txt`) | returned the file's text | same server |
| Write refused (Inspector, `write_file`) | `Tool 'write_file' not found on server.`; no `new.txt` in the test folder afterwards | same server |
| Remove | `claude mcp remove --scope user`: the fresh profile's `mcpServers` is empty | `codex mcp remove`: the fresh profile's `config.toml` is empty |
| Own configuration | not used: the steps ran with `CLAUDE_CONFIG_DIR` set to the fresh profile | not used: `CODEX_HOME` set to the fresh profile |
| Steps 3 to 6 inside an agent session | NOT RUN: a fresh profile has no sign-in | NOT RUN: same |

Not run:

- Either client listing the tools, calling `list_allowed_directories`, reading or writing (steps 3 to 6 in a session).
- The enable commands with `--confine-roots`, in either client.
- `--confine-roots` against a client that sends MCP Roots: the Inspector sends none, and whether Claude Code or Codex
  send Roots was not checked.
- Codex starting the server: `codex mcp list` and `get` do not start it, and on Windows `npx` is a `.cmd` script.
- `claude mcp remove --scope local`.
- macOS and Linux.
