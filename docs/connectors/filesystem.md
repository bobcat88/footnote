# Filesystem, read-only

Lets an agent read and search files in the folders you name, and nothing else. It cannot write, move or delete
anything: the server itself withholds those tools.

Catalog id: `filesystem-read-only` · Reviewed: 2026-11-25 · Clients: Claude Code, Codex

## Purpose

Give an agent read access to a folder outside its working directory, for example a reference manual, a
specification or another project's code, without letting it change anything there.

## Provenance

| | |
|---|---|
| Source | [`modelcontextprotocol/servers`](https://github.com/modelcontextprotocol/servers), folder `src/filesystem`: the Model Context Protocol project's reference servers |
| Package | npm [`@modelcontextprotocol/server-filesystem`](https://www.npmjs.com/package/@modelcontextprotocol/server-filesystem) |
| Pinned version | `2.4.0` |
| Integrity | `sha512-BoT8Gws5MsetfAey4vDyuzy8WYQES6mGYLSShuqSNGAC0X0NBV4p78/R78KfW4RkxtWz+zxhS9jwhzJrQUTt2Q==` |
| Build provenance | npm provenance attestation published with the version (`npm view @modelcontextprotocol/server-filesystem@2.4.0 dist.attestations`) |
| Licence | MIT (stated in the package README; the package points to the repository's licence file) |

The version is pinned; its five dependencies (`@modelcontextprotocol/server`, `@modelcontextprotocol/node`, `zod`,
`diff`, `minimatch`) resolve within their semver ranges when `npx` installs it.

## Compatibility

- Node.js 24 or later (`node --version`): the package declares `engines.node >= 24`.
- Transport: stdio. The client starts the server as a child process; nothing listens on a port.
- Clients: Claude Code and Codex, on Windows, macOS and Linux.

## Permissions

| What | Granted |
|---|---|
| Files | Read the folders given on the command line, and the files and folders inside them. A path outside them, or a symlink that leads outside, is refused. |
| Writes | None. `--read-only` registers only the tools annotated `readOnlyHint: true`; a call to a write tool fails as an unknown tool, whatever the client allows. |
| Network | None while it runs (every tool sets `openWorldHint: false`). `npx` downloads the package from the npm registry the first time. |
| Credentials | None. |

Tools listed with `--read-only`: `read_text_file`, `read_file` (deprecated alias), `read_media_file`,
`read_multiple_files`, `list_directory`, `list_directory_with_sizes`, `directory_tree`, `search_files`,
`get_file_info`, `list_allowed_directories`. Files in the folders can also be read as MCP resources.

Name only the folders the agent needs. For defence in depth, also make them read-only for the account the agent runs as.

## Enable

Replace `<folder>` with the absolute path of the folder to share (several folders: list them one after the other).
The name `fs-readonly` is how the tools appear in the client.

**Claude Code** (`--scope user`: every project of this account; leave it out for the current project only):

```bash
# macOS, Linux
claude mcp add --scope user fs-readonly -- npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only <folder>
```

```powershell
# Windows: npx is a .cmd script, so it starts through cmd
claude mcp add --scope user fs-readonly -- cmd /c npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only <folder>
```

**Codex:**

```bash
codex mcp add fs-readonly -- npx -y @modelcontextprotocol/server-filesystem@2.4.0 --read-only <folder>
```

Start a new agent session afterwards: a running session does not pick up a new server.

## Verify

1. The client has it: `claude mcp list` starts each server and marks `fs-readonly` connected; `codex mcp get fs-readonly`
   shows the command above.
2. Its tools: in a Claude Code session, `/mcp` then `fs-readonly` lists the ten tools above and no tool that writes.
3. One read-only call on test data: put a file `hello.txt` in a test folder shared as above, and ask the agent
   "Use fs-readonly to read hello.txt in <folder> and quote it." The answer quotes the file.
4. Writing is refused: ask "Use fs-readonly to write a file in <folder>." The agent has no tool for it; the folder is
   unchanged.

To check without touching your own setup, use a fresh client profile: an empty folder in `CLAUDE_CONFIG_DIR` for
Claude Code, or in `CODEX_HOME` for Codex, for the duration of the check. A fresh profile asks you to sign in before the
agent can answer.

## Remove

```bash
claude mcp remove --scope user fs-readonly
codex mcp remove fs-readonly
```

Removing the entry stops the client from starting the server. The copy `npx` cached stays in the npm cache until
`npm cache clean --force`; it holds no data of yours.

## Verification record

| Check | Claude Code | Codex |
|---|---|---|
| Client version | NOT RUN | NOT RUN |
| Connector version, Node version | NOT RUN | NOT RUN |
| Tool list | NOT RUN | NOT RUN |
| Read-only call on test data | NOT RUN | NOT RUN |
| Write refused | NOT RUN | NOT RUN |
| Removed, own configuration untouched | NOT RUN | NOT RUN |

Not run yet: the steps above have not been followed in an isolated client profile for this version. Fill this table
(versions, the tool names returned, the quoted test file) when they are.
