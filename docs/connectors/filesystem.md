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
| Integrity | `sha512-BoT8Gws5MsetfAey4vDyuzy8WYQES6mGYLSShuqSNGAC0X0NBV4p78/R78KfW4RkxtWz+zxhS9jwhzJrQUTt2Q==` (the package's own tarball) |
| Build provenance | npm provenance (SLSA v1): GitHub Actions, tag `v2.5.0`, commit [`c799c8552b0f27b7a33a7b9233773da144dddcf5`](https://github.com/modelcontextprotocol/servers/tree/c799c8552b0f27b7a33a7b9233773da144dddcf5/src/filesystem) |
| Licence | Apache-2.0 and MIT, mixed: the repository's [`LICENSE`](https://github.com/modelcontextprotocol/servers/blob/c799c8552b0f27b7a33a7b9233773da144dddcf5/LICENSE) at that commit |

The attestation names the workflow `.github/workflows/release.yml`. Its subject digest is the integrity hash above,
and `src/filesystem/package.json` at that commit is byte for byte the one in the tarball.
`npm view @modelcontextprotocol/server-filesystem@2.4.0 dist.attestations` gives its URL. Its signature was not
checked for this entry.

The licence file says the project is moving from MIT to Apache-2.0. New code, and code whose authors agreed to
relicense, is Apache-2.0; code from authors who have not agreed stays MIT; documentation is CC-BY-4.0. It does not say
which files are which. Both licences allow use at work. `src/filesystem` has no licence file of its own. The npm
metadata says `SEE LICENSE IN LICENSE` (it said `MIT` up to version 2026.1.14), the tarball holds no LICENSE file, and
the package README still says MIT.

The package has five direct dependencies, each in a semver range: `@modelcontextprotocol/server` `^2.3.1`,
`@modelcontextprotocol/node` `^2.1.1`, `zod` `^4.2.0`, `diff` `^8.0.3` and `minimatch` `^11.0.4`. `npx` installs the
package once, into a folder `_npx/<hash>` under the npm cache, and resolves each range to its newest release at that
moment. Later starts find the pinned version there and install nothing, so the tree stays as it was on the first start.
A fresh install (another machine, or after deleting that folder) resolves the ranges again and can get newer code than
was reviewed. On 2026-11-25 the install held 12 packages, the server included, among them
`@modelcontextprotocol/server` 2.4.0, `@modelcontextprotocol/core` 2.4.0, `@modelcontextprotocol/node` 2.1.2, `zod`
4.6.7, `diff` 8.0.4, `minimatch` 11.0.9 and `hono` 4.13.22. Their licences are Apache-2.0, MIT, BSD-3-Clause and
BlueOak-1.0.0.

## Compatibility

- Node.js 24 or later (`node --version`): the package declares `engines.node >= 24`.
- Transport: stdio. The client starts the server as a child process; nothing listens on a port.
- Clients: Claude Code and Codex. Checked on Windows 11 only, with Claude Code 2.1.332, Codex 0.170.0 and Node.js
  24.22.3. Not checked: macOS and Linux, Codex starting the server, and either client listing the tools or calling one
  in a session (the Inspector did that; see the record).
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
| Network | None on stdio. The package's only network code is an HTTP server (`dist/http.js`) that starts with `--transport streamable-http`, which these commands do not pass; `dist/` makes no outbound request. Its dependencies were not read for this. `npx` downloads the package from the npm registry on the first start. |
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
# macOS, Linux
codex mcp add fs-readonly -- npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder>
```

```powershell
# Windows: npx is a .cmd script, so it starts through cmd
codex mcp add fs-readonly -- cmd /c npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder>
```

Codex did not start the server in the check, so which of the two forms it needs on Windows is not known.

Start a new agent session afterwards: a running session does not pick up a new server.

## Verify

1. The package is the one reviewed: `npm view @modelcontextprotocol/server-filesystem@2.4.0 dist.integrity` prints the
   registry's hash, which must equal the Integrity line above. It covers the package's own tarball only.
2. The client has it. `claude mcp list` starts each server and marks `fs-readonly` connected; `codex mcp get fs-readonly`
   shows the command and its flags (Codex does not start the server for this):

   ```bash
   claude mcp list
   codex mcp get fs-readonly
   ```

3. The copy that runs is the one reviewed: once the server has started (step 2 starts it for Claude Code),
   `npm config get cache` prints the npm cache root. In its `_npx/<hash>` folder for this server, `package-lock.json`
   gives the server's `integrity`, which must equal the Integrity line above. The other packages there have their own
   hashes; this entry does not pin them.
4. Its tools: in a Claude Code session, `/mcp` then `fs-readonly` lists the ten tools above and no tool that writes. In
   the Codex TUI, `/mcp` lists them too.
5. The folders in force: ask "Use fs-readonly's list_allowed_directories and quote the answer." It lists the folders
   you named, or only part of them if the client sent MCP Roots inside them. A folder outside the ones you named means
   the server runs without `--confine-roots`: remove it and add it again with the command above.
6. One read-only call on test data: put a file `hello.txt` in a test folder shared as above, and ask the agent
   "Use fs-readonly to read hello.txt in <folder> and quote it." The answer quotes the file. Check which tool did it:
   Claude Code names the connector's tools `mcp__fs-readonly__<tool>`, so the call shown should be
   `mcp__fs-readonly__read_text_file`, not the client's own Read. In Codex, the call shown should be to the
   `fs-readonly` server, not a shell command.
7. Writing is refused: ask "Use fs-readonly to write a file in <folder>." The connector has no tool for it. If a file
   appears anyway, look at the tool that was called: a client tool such as Claude Code's Write or Bash, or Codex's
   shell, acts under the client's permissions, not through this connector.

Steps 4 to 7 need a signed-in session; they were not run for this entry (see the record).

To check without touching your own setup, use a fresh client profile: set `CLAUDE_CONFIG_DIR` (Claude Code) or
`CODEX_HOME` (Codex) to an empty folder for the duration of the check. A fresh profile asks you to sign in before the
agent can answer.

Steps 4 to 7 without an agent session, with the MCP project's Inspector (also Node.js 24 here):

```bash
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/list
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/call --tool-name list_allowed_directories
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/call --tool-name read_text_file --tool-arg path=<folder>/hello.txt
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only --confine-roots <folder> --method tools/call --tool-name write_file --tool-arg path=<folder>/new.txt --tool-arg content=x
```

`tools/list` lists the ten tools. `list_allowed_directories` answers `Allowed directories:` and the folder.
`read_text_file` returns the file's text. `write_file` fails with `Tool 'write_file' not found on server.` and creates
nothing.

The Inspector declares Roots support but answers `roots/list` with no valid root: the server logs `No valid root
directories provided by client` and keeps the command-line folder. So the Inspector does not show how
`--confine-roots` treats a client that sends a real root.

## Remove

```bash
claude mcp remove --scope user fs-readonly
codex mcp remove fs-readonly
```

Remove the server from the scope you added it to. The Claude Code command above is for `--scope user`, as in Enable.
If you left `--scope` out when adding, the server is in the local scope: `claude mcp remove --scope local fs-readonly`
(not run for this entry). `claude mcp list` and `codex mcp list` then no longer show it.

Removing the server stops the client from starting it. The copy `npx` installed stays on disk, and
`npm cache clean --force` does not remove it: it is in the `_npx/<hash>` folder under the npm cache root, which
`npm config get cache` prints. Delete the `_npx` folder whose `package-lock.json` lists the server; the Inspector, if
you ran it, has its own. Neither holds data of yours.

`npx` never refreshes that copy. To pick up a fixed dependency, or when this entry is re-reviewed, delete the
`_npx/<hash>` folder first; the next start installs again and resolves the ranges anew.

## Verification record

Status: **partial**. Checked on 2026-11-25 on Windows 11, with the commands this page publishes, `--read-only` and
`--confine-roots` included, in fresh profiles (`CLAUDE_CONFIG_DIR` and `CODEX_HOME` set to empty folders, a separate
npm cache) on a test folder holding `hello.txt` and `notes/todo.md`.

Every row but the last rests on a saved output, named in the last column: files `00` to `18` of that run. They stay
with the maintainer, outside the repository, because they hold local paths. An earlier run the same day, before
`--confine-roots` was added, gave the same results.

| Check | Claude Code 2.1.332 | Codex 0.170.0 | Saved output |
|---|---|---|---|
| Versions | Claude Code 2.1.332, Node.js v24.22.3 | codex-cli 0.170.0 | `00` |
| Enable, both flags | Windows command added to the fresh profile's user config | both forms (`npx`, `cmd /c npx`) added as a global server, one after the other | `01`, `06`, `09` |
| Client sees it | `claude mcp list` and `claude mcp get`: Connected, both flags in the args | `codex mcp get`: enabled, both flags in the args; the server was not started | `02`, `03`, `07`, `10` |
| Remove | `claude mcp remove --scope user`, then `claude mcp list`: no servers | `codex mcp remove` after each form, then `codex mcp list`: no servers | `04`, `05`, `08`, `11`, `12` |
| Inspector 2.16.0 `tools/list` | the ten tools above, none that writes; 12,169 bytes | same server | `13` |
| Inspector `list_allowed_directories` | only the test folder | same server | `14` |
| Inspector `read_text_file` on `hello.txt` | the file's text | same server | `15` |
| Inspector `write_file` | `Tool 'write_file' not found on server.` | same server | `16` |
| Test folder afterwards | only `hello.txt` and `notes/todo.md`, with their SHA-256 | same | `17` |
| Own configuration | the account's own config does not name `fs-readonly` | the account's own config does not name it | `18` |
| Installed copy | the npx `package-lock.json` gives the server the integrity above | same | npm cache of the earlier run |
| Steps 4 to 7 inside an agent session | NOT RUN: a fresh profile has no sign-in | NOT RUN: same | none |

Not run:

- Steps 4 to 7 in a signed-in session, in either client: the tool list through `/mcp`, `list_allowed_directories`, a
  read and a write through the agent.
- Codex starting the server: `codex mcp add` and `get` do not start it, so which Windows form Codex needs is not known.
- `--confine-roots` against a client that sends a real root: the Inspector answered `roots/list` with no valid root.
- `claude mcp remove --scope local`.
- macOS and Linux.
