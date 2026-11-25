# ADR 0007: Curated external MCP connectors stay a reviewed catalog, not a Footnote installer

Proposed 25 November 2026. Issue #72 (related: #73, the first catalog entry).

## Context

Agents meet ecosystems that offer many external MCP servers. The question in #72: should Footnote let a user install
vetted external MCP servers from a curated registry, and if so how? Four things decide it: what each connector costs on
every agent turn, how far a "pinned" version really pins what runs, what the user has to do, and what Footnote would
become responsible for.

### Measured cost per turn

An agent client that loads every MCP tool schema into the prompt prefix pays the serialized `tools/list` on each turn.
Measured on 25 November 2026 with the method of [`bench/MCP-TOOLS.md`](../../bench/MCP-TOOLS.md) (compact JSON bytes of
`tools/list`, about 4 bytes per token):

| Server | Tools | `tools/list` bytes | ~tokens per turn |
|---|---|---|---|
| Footnote's own MCP server (shipped surface, `bench/MCP-TOOLS.md`) | 8 | 3,979 | ~995 |
| Reference filesystem server 2.4.0 with `--read-only` (MCP Inspector 2.16.0, `tools/list`) | 10 | 12,169 | ~3,042 |
| Same, per tool: smallest (`list_allowed_directories`) / largest (`directory_tree`) | 1 | 729 / 1,792 | ~182 / ~448 |

One small, read-only reference connector costs three times Footnote's whole tool surface, which
[`HOOK-MCP-BUDGET.md`](../HOOK-MCP-BUDGET.md) caps at 5,000 bytes. Over a 50-turn session that is about 152,000 prefix
tokens before caching. A client that defers tool schemas until a tool is needed pays far less, but Footnote supports
clients that do not.

### What a pin covers

The filesystem server 2.4.0 is published with an npm integrity hash and a provenance attestation, and the catalog pins
that exact version. Its five dependencies are declared with caret ranges (`@modelcontextprotocol/server ^2.3.1`,
`@modelcontextprotocol/node ^2.1.1`, `zod ^4.2.0`, `diff ^8.0.3`, `minimatch ^11.0.4`), so `npx -y package@2.4.0`
resolves them to the newest matching releases at first start. The code that runs is therefore not exactly the code
that was reviewed. Holding it fixed takes a lockfile install (`npm ci --ignore-scripts`) into a folder that someone owns
and updates. The package also requires Node.js 24, a runtime Footnote does not ship.

### Footnote's existing boundaries

- Footnote's MCP server is read-only and its tool surface is budgeted (`HOOK-MCP-BUDGET.md`, `bench/MCP-TOOLS.md`).
- Changes to the user's agents are explicit: `footnote install` writes only Footnote's own entries, and features that
  change what agents do, such as skill rewriting (`memory.skill_rewrite`), stay off until the user turns them on.
- Curated skills already follow a review-then-list model ([`SKILLS-CURATION.md`](../SKILLS-CURATION.md)).

## Options

| Option | What the user does | Footnote is responsible for | Per-turn cost | Supply chain |
|---|---|---|---|---|
| A. Nothing | Finds and vets connectors alone | nothing | whatever they add | unreviewed |
| B. Reviewed catalog (docs + `catalog.json`, #73) | Runs the entry's commands in their own client; removes them the same way | accuracy of each entry, re-review per version | stated in the entry; the user decides | reviewed version pinned, dependency ranges named |
| C. `footnote connectors add <id>` from the catalog | One command | installing third-party code, a lockfile per connector, a Node.js runtime, updates, removal, every client's config format | same as B, but easier to pile up | can be fully pinned (lockfile), at the cost of operating a package manager |
| D. Connectors on by default | nothing | all of C, plus every user's per-turn cost | paid by everyone | as C |

## Decision

Option B. The catalog in `docs/connectors/` lists reviewed connectors, each started in its narrowest mode, with its
pinned version, integrity, permissions, tools and per-client enable, verify and remove commands, and is validated by
`scripts/connectors_catalog.py --check`. Footnote does not install, update or enable any external connector.

Option C is not refused for good. It is reconsidered only when all of these hold:

1. At least five catalog entries, and a measured demand (users asking for one-step setup, or setup failures in the
   field) that B does not answer.
2. A design where every install is opt-in per connector, from a lockfile with integrity checks and no install scripts,
   into a folder Footnote owns, with `footnote uninstall` removing it.
3. The command shows the connector's measured `tools/list` size before enabling it, and refuses a connector whose
   narrowest mode still writes outside the folders the user named.

Option D is refused: it would charge every user's agent turns for tools most of them never call.

## Consequences

- Users get vetted, copyable setup steps and a stated per-turn cost, without Footnote running third-party code.
- Each entry needs a re-review and a fresh-profile check when its version changes. The validator enforces exact
  versions, pinned commands, a check date and every client's version for a pass.
- The npm dependency ranges stay a documented gap of option B: the entry names them.
- Option C, if adopted later, adds a Node.js runtime and package management to Footnote's support surface. The gates
  above exist so that cost is paid only for measured demand.
