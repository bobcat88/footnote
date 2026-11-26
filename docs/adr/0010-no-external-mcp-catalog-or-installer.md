# ADR 0010: Footnote One neither curates nor installs external MCP servers

Accepted 26 November 2026, by the maintainer's decision on part 3 of issue #72 (Option A). Parts 1 and 2 of #72 are
tracked on that issue.

## Context

Agents meet ecosystems that offer many external MCP servers. Part 3 of #72 asked whether Footnote should let a user
install vetted external MCP servers from a curated registry, and if so how. The evaluation measured one small,
read-only reference server, `@modelcontextprotocol/server-filesystem` 2.4.0 with `--read-only`, on 25 November 2026.

### Per-turn cost

A client that loads every MCP tool upfront sends each tool's name, description and input schema to the model on every
turn. Bytes below are the UTF-8 length of the compact JSON of `tools/list`, about 4 bytes per token. Footnote's row was
measured from `footnote serve --mcp` ([`bench/MCP-TOOLS.md`](../../bench/MCP-TOOLS.md)), the filesystem server's
with the MCP Inspector 2.16.0 CLI:

| Server | Tools | Model-facing bytes (`name`, `description`, `inputSchema`) | ~tokens per turn | Whole `tools/list` |
|---|---|---|---|---|
| Footnote's MCP server, shipped surface | 8 | 3,979 | ~995 | 3,979 |
| Filesystem server 2.4.0, `--read-only` | 10 | 8,460 | ~2,115 | 12,169 |

That one connector costs 2.13 times Footnote's whole tool surface as the model sees it, and alone exceeds the
5,000-byte cap Footnote holds its own surface to (`TOOLS_LIST_MAX_BYTES` in `src/mcp.rs`). Over a 50-turn session
it adds 105,750 input tokens if nothing is cached; with prompt caching, the usual case, about 5,200 to 14,600
base-price input tokens, depending on the model and the cache duration
([prompt caching, pricing](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)). A client that loads
tools upfront and reloads the list mid-session also invalidates the cached prefix when a connector is added or removed.
Clients that defer MCP tool schemas, such as Claude Code with tool search on (its default), pay much less
([Claude Code, MCP](https://code.claude.com/docs/en/mcp)).

### What a version pin covers

Pinning the server's exact version pins one package. Its five direct dependencies are declared with caret ranges, and
`npx -y @modelcontextprotocol/server-filesystem@2.4.0` installed 12 packages, the server included, every dependency the
newest release in its range that day. A fresh `npx` install therefore runs whatever those ranges resolve to on the day, while an existing install stays
frozen in npm's `_npx/<hash>` cache folder, with or without later fixes, until that folder is deleted
(`npm cache clean --force` does not delete it). Only a lockfile install (`npm ci --ignore-scripts`) into a folder that
someone owns and updates runs a known, fixed tree. The package also needs Node.js 24 or later, a runtime Footnote does not
ship, and a client that supports MCP Roots can replace the folders named on the command line unless the server is
started with `--confine-roots`.

### What a connector's output can do

A read connector returns content that neither the agent nor, often, the user wrote, and that content can carry
instructions aimed at the agent (prompt injection). Footnote labels its own retrieved text as untrusted, in its
`initialize` instructions and in each result (`src/mcp.rs`); a third-party server's output reaches the model with
whatever framing that server gives it. In a session that also has a tool that can reach the network, a read connector is
an exfiltration path. A listed entry implicitly vouches for the server, yet a review can cover only the server's code
and declared permissions at one version, never the content of the folders a user points it at.

## Options

| Option | What Footnote would take on | Outcome |
|---|---|---|
| A. No catalog, no installer: users manage external servers in their own clients | nothing beyond its own server | **chosen** |
| B. A reviewed catalog in the docs (`catalog.json`, per-client setup steps, a validator; drafted in #132) | the accuracy of every entry, re-review on each upstream release and advisory | not adopted |
| B′. B with a reviewed lockfile per entry, or B″. B with a container image pinned by digest | as B, plus a lockfile refreshed on every advisory in its tree, or image checks | not adopted |
| C. A `footnote connectors add <id>` installer | installing, updating and removing third-party code, a Node.js runtime, a lockfile per connector | not adopted |
| D. Connectors on by default | all of C, plus every user's per-turn cost | refused |

## Decision

**Option A.** Footnote One does not maintain a curated catalog of third-party MCP servers and does not ship an installer
for them. Users configure and manage external MCP servers directly in their own agent clients. Footnote does not vouch
for those servers and is not responsible for them.

The evaluation above backs this. Even a reviewed catalog (B) vouches implicitly for code Footnote does not control,
while its pins do not fix what runs and its review cannot cover what the server returns. Keeping such a catalog honest
is ongoing upkeep with no gain for Footnote's own code. C and D would add a Node.js runtime and package management to
Footnote's support surface, and D would charge every user's turns for tools most of them never call. What a connector
costs per turn depends on the client's tool loading, so it is the user's to weigh in that client.

## Consequences

- The repository ships no external MCP catalog, catalog validator or connector installer. Issue #73 is closed as not
  planned, and its PR #132 is closed unmerged.
- `footnote install` adds only Footnote's own MCP server to agent clients (`add_server` in `src/install.rs`).
- This ADR covers external MCP servers only. Skill curation keeps its own policy
  ([`docs/SKILLS-CURATION.md`](../SKILLS-CURATION.md)).
- Reversing the decision takes a new ADR that supersedes this one. The measurements above date from 25 November 2026
  and would need to be taken again.
