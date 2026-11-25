# ADR 0007: Curated external MCP connectors stay a reviewed catalog, not a Footnote installer

Proposed 25 November 2026. Issue #72. Depends on #73, which adds the catalog this decision keeps (`docs/connectors/`,
`scripts/connectors_catalog.py`) and its first entry. Neither is on `main` yet: #73 must merge before this ADR.

## Context

Agents meet ecosystems that offer many external MCP servers. The question in #72: should Footnote let a user install
vetted external MCP servers from a curated registry, and if so how? Five things decide it: what each connector costs on
every agent turn, how far a "pinned" version really pins what runs, what a connector's output can do to the agent, what
the user has to do, and what Footnote would become responsible for.

### Measured cost per turn

A client that loads every MCP tool into the prompt prefix gives the model each tool's name, description and input
schema on every turn. `tools/list` also carries protocol metadata (`title`, `annotations`, `outputSchema`) that a client
may keep for itself or pass on. Measured on 25 November 2026; bytes are the UTF-8 length of the compact JSON, about
4 bytes per token, as in [`bench/MCP-TOOLS.md`](../../bench/MCP-TOOLS.md):

| Server | Tools | Model-facing bytes (`name`, `description`, `inputSchema`) | ~tokens per turn | Whole `tools/list` result |
|---|---|---|---|---|
| Footnote's MCP server, shipped surface (`serve --mcp`, `bench/MCP-TOOLS.md`) | 8 | 3,979 | ~995 | 3,979: its tools carry only those three fields |
| Reference filesystem server 2.4.0 with `--read-only` (MCP Inspector 2.16.0) | 10 | 8,460 | ~2,115 | 12,169 (~3,042 tokens) |
| Same, per tool: smallest (`list_allowed_directories`) / largest (`directory_tree`) | 1 | 405 / 1,478 | ~101 / ~370 | 729 / 1,792 |

Every filesystem tool also carries a `title`, `annotations` and an `outputSchema`: that is the 3,709-byte difference
between the two columns. So one small, read-only reference connector costs 2.13 times Footnote's whole tool surface as
the model sees it (3.06 times for a client that passes everything on), and alone is larger than the 5,000-byte cap that
Footnote holds its own surface to (`TOOLS_LIST_MAX_BYTES` in `src/mcp.rs:51`, also asserted in
`tests/mcp.rs:2218-2220`, #352; [`HOOK-MCP-BUDGET.md`](../HOOK-MCP-BUDGET.md) §5).

Over a 50-turn session the model-facing ~2,115 tokens add up to 105,750 input tokens (152,100 when everything is
passed on) if nothing is cached. Prompt caching is the realistic case: cache reads are about 87% of session cost
(`HOOK-MCP-BUDGET.md` §1). The schema is then written to the cache once and read from it on each of the 49 later
turns. At the Claude API's rates, a cache write costs 1.25 times the base input price (five-minute cache) or 2 times
(one-hour cache), and a cache read 0.1 times, 0.05 times on Claude Opus 5.5 and Sonnet 5.5, 0.025 times on Claude
Fable and Mythos 5.1 and 5.2 ([prompt caching, pricing](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)).
So 50 turns with a warm cache cost as much as about 5,200 to 14,600 input tokens at base price (7,500 to 21,000 when
everything is passed on; 2,500 to 6,900 for Footnote's surface).

Not every client pays this. Claude Code defers MCP tool definitions by default (tool search): only tool names and
server instructions load at session start, and a tool's definition joins the conversation when Claude needs it
([Claude Code, MCP tool search](https://code.claude.com/docs/en/mcp)). It pays the whole schema on every turn only with
`ENABLE_TOOL_SEARCH=false`, on models older than Claude Opus 4 and Sonnet 4, or on a deployment that rejects tool
search. Whether Codex, the catalog's other client, defers MCP tools was not checked; the figures above are its cost if it
does not. For a client that loads tools upfront and reloads the list during a session, adding or removing a connector
also invalidates the cached prefix of the whole conversation, because tools come first in it
([what invalidates the cache](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-use-with-prompt-caching));
deferred tools leave the prefix unchanged.

To reproduce (Node.js 24 or later; `<folder>` is any test folder; the server's start-up lines go to stderr):

```bash
npx -y @modelcontextprotocol/inspector@2.16.0 --cli npx -y @modelcontextprotocol/server-filesystem@2.4.0 \
  --read-only <folder> --method tools/list > tools-list.json
python3 - tools-list.json <<'PY'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
size = lambda x: len(json.dumps(x, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
print("whole result", size(d))
print("model-facing", size({"tools": [{k: t[k] for k in ("name", "description", "inputSchema")} for t in d["tools"]]}))
PY
```

`json.dumps` with these arguments gives the same bytes as JavaScript's `JSON.stringify` and as the `serde_json::to_vec`
used by Footnote's own test.

### What a pin covers

The filesystem server 2.4.0 is published with an npm integrity hash and a provenance attestation, and #73's entry pins
that exact version. The pin covers one package. Its five direct dependencies are declared with caret ranges, and
`npx -y @modelcontextprotocol/server-filesystem@2.4.0` installed 12 packages, the server included, on 25 November 2026
(from the lockfile `npx` wrote), each the newest release in its range that day:

| Package | Declared | Installed |
|---|---|---|
| `@modelcontextprotocol/server` | `^2.3.1` | 2.4.0 |
| `@modelcontextprotocol/node` | `^2.1.1` | 2.1.2 |
| `zod` | `^4.2.0` | 4.6.7 |
| `diff` | `^8.0.3` | 8.0.4 |
| `minimatch` | `^11.0.4` | 11.0.9 |
| through those: `@modelcontextprotocol/core`, `hono`, `@hono/node-server`, `brace-expansion`, `balanced-match`, `@isaacs/nonrecursive-glob-match` | | 2.4.0, 4.13.22, 2.1.11, 5.1.0, 4.0.4, 1.1.0 |

Every direct dependency resolved above its declared floor. No package in the tree declares an install script, and each
carries an integrity hash, but those hashes describe what resolved that day. `npx` does not resolve again afterwards:
it installs into a folder of its cache named after the package spec (`_npx/<hash>`) and, for an exact version, reuses
that tree on every later start (npm 11.19.1, as shipped with Node.js 24.22.3: libnpmexec `lib/index.js:59` and
`:250-262`). So a fresh install runs whatever its ranges resolve to that day, and an existing install keeps the tree it
first resolved, with or without later fixes, until its `_npx/<hash>` folder is deleted. Neither is the reviewed tree.
`npm cache clean --force` does not delete that folder: it removes only `_cacache` (npm `lib/commands/cache.js:129-143`);
npm 11 has `npm cache npx rm <key>` for it. Holding the tree to the reviewed one takes a lockfile install
(`npm ci --ignore-scripts`) into a folder that someone owns and updates. The tree also brings an HTTP server framework
(`hono`, through `@modelcontextprotocol/node`) for the package's own `--transport streamable-http` mode, which the
catalog entry does not use. The package needs Node.js 24 or later (`engines.node >= 24`), a runtime Footnote does not
ship.

A pin does not fix the folders either. A client on the 2025 protocol that supports MCP Roots can replace the folders
named on the command line at run time, unless the server is started with `--confine-roots` (the package README,
"Confining Roots to the command-line directories"). #73's entry adds that flag.

### What a connector's output can do

A read connector returns content that neither the agent nor, often, the user wrote: a vendored README, a downloaded
manual, another project's issue templates. That text can carry instructions aimed at the agent (prompt injection).
Footnote marks its own retrieved text as untrusted (in its `initialize` instructions and in each result,
`src/mcp.rs:54` and `src/mcp.rs:2435`; README, "Security & network honesty"); a third-party connector's output reaches
the model with whatever framing that server gives it. In a session that also has a tool that can reach the network (a
web fetch, a shell, another connector), injected text can ask the agent to send what it read elsewhere: a read connector
plus a network tool is an exfiltration path. And a curated entry implicitly vouches for the server. A review can vouch
for the server's code and declared permissions at one version; it cannot vouch for the files a user points it at.

### Footnote's existing boundaries

- No Footnote MCP tool writes the user's documents: memory writes (`footnote_remember`, `footnote_forget`,
  `footnote_tag`) go only to Footnote's own memory database and refuse a document database (`README.md:182`).
  `footnote_skill_edit` changes skills only when `memory.skill_rewrite` is on, which it is not by default
  (`src/mcp.rs:766-772`). The tool surface is budgeted (above).
- Changes to the user's agents are explicit: `footnote install` writes only Footnote's own entries (`add_server`,
  `remove_mcp_entry` in `src/install.rs`), and features that change what agents do stay off until the user turns them
  on.
- Curated skills already follow a review-then-list model ([`SKILLS-CURATION.md`](../SKILLS-CURATION.md)).

## Options

| Option | What the user does | Footnote is responsible for | Per-turn cost | Supply chain |
|---|---|---|---|---|
| A. Nothing | Finds and vets connectors alone | nothing | whatever they add | unreviewed |
| B. Reviewed catalog (docs + `catalog.json`, added by #73), started with `npx` at the pinned version | Runs the entry's commands in their own client; removes them the same way; deletes the `_npx/<hash>` folder when an entry asks | accuracy of each entry, re-review (below) | stated in the entry; the user decides | reviewed version pinned, dependency ranges named; a first install resolves them that day, later starts reuse that tree |
| B′. Same catalog, locked install: the entry ships a reviewed `package.json` and `package-lock.json` | Runs `npm ci --ignore-scripts` into a folder they choose, points the client at the server's entry file in it, runs `npm ci` again when the entry's lockfile changes | as B, plus a reviewed lockfile per entry, refreshed on every advisory in its tree | as B | the reviewed tree, fixed by integrity hashes, no install scripts |
| B″. Same catalog, container image pinned by digest | Runs the image with `--network none` and a read-only mount of their folder | as B, plus checking that the image matches the reviewed version | as B | tree and runtime fixed by the digest; the operating system enforces no network and no writes |
| C. `footnote connectors add <id>` from the catalog | One command | installing third-party code, a lockfile per connector, a Node.js runtime, updates, removal | same as B, but easier to pile up | can be fully locked (B′ done by Footnote), at the cost of operating a package manager |
| D. Connectors on by default | nothing | all of C, plus every user's per-turn cost | paid by everyone | as C |

For C, writing and removing client entries is mostly built already (`footnote install` does it for Footnote's own
server); the new cost is the package and runtime side.

## Decision

**Option B**, as #73 builds it: the catalog in `docs/connectors/` (added by #73) lists reviewed connectors, each pinned
to an exact version and started in its narrowest mode, with enable, verify and remove steps per client, and #73's
validator (`scripts/connectors_catalog.py`) holds every entry to exact pins, those per-client steps, a credential scan
and an honest verification status. Footnote does not install, update or enable any external connector.

**B′ (locked install) is deferred.** It is the only option here that runs the reviewed tree: under B a fresh install
runs what its ranges resolve to that day, and an existing install keeps the tree it first resolved. But updates are
manual under both (delete the `_npx/<hash>` folder, or run `npm ci` again), so B′'s gain is limited to the tree of the
first install. Its costs are setup and upkeep: four steps instead of one command (copy two files, run `npm ci` in a
chosen folder, point the client at an absolute path to the server's entry file, for each operating system), and a
lockfile per entry that the maintainers must review and refresh on every advisory in its tree. For one entry whose tree
today has no install script and an integrity hash on every package, that gain does not yet pay for those costs. An entry
moves to B′ when any of these happens:

1. A malicious or compromised release is published inside a range the entry declares: every fresh install would pick
   it up, and a lockfile would not.
2. A package in the resolved tree declares an install script (`hasInstallScript` in the lockfile `npx` writes).
3. A user or team asks for a reproducible install of that entry (one issue is enough: B′ adds no Footnote code).

**B″ (container image) is deferred.** It needs a container runtime on the user's machine, the agent sees container paths
instead of the user's own, and the package README shows its image (`mcp/filesystem`) only without a version tag; this
ADR did not check whether a digest matching 2.4.0 exists. It becomes the entry's method when a connector's own flags
cannot hold its narrowest mode (for example a server with no read-only switch), since then the operating system's
`--network none` and read-only mount are the only enforcement left.

**Option C is not refused for good.** It is reconsidered only when all of these hold:

1. Demand that B does not answer, counted in GitHub issues: at least three from different people asking for one-step
   connector setup, or three reported setup failures of catalog entries that such a command would have prevented. No
   minimum number of entries is set: nothing measured supports one, and the demand count already says when one-step
   setup would be used.
2. A design where every install is opt-in per connector, from a reviewed lockfile with integrity checks and no install
   scripts (B′ done by Footnote), into a folder Footnote owns, with `footnote uninstall` removing it.
3. The command shows the connector's measured `tools/list` size (model-facing and whole) before enabling it, and refuses
   a connector whose narrowest mode still needs any write, network or credential permission beyond what the user granted
   it.

**Option D is refused:** it would charge every user's agent turns for tools most of them never call.

### Re-review

An entry is reviewed again, with its fresh-profile check, when:

- its review is more than 90 days old (the same horizon as `design-check`'s trends warning K0,
  `skills/review-ui-quality/scripts/design-check/design-check.mjs:26`);
- a security advisory is published for the server or for any version its dependency ranges can resolve to. Until the
  re-review, the catalog's table marks the entry as under re-review, or drops it if no fixed version exists; afterwards
  the entry tells its users to delete the `_npx/<hash>` folder (or, under B′, to run `npm ci` again), since an existing
  install never picks up a fix by itself;
- the upstream publishes a new version: it is not adopted until a review passes, and the entry keeps its pinned version
  meanwhile.

This ADR proposes, without implementing, an age rule for #73's validator. A review older than 90 days is a warning in
every mode, strict included: a date-based failure in a check that runs on every pull request would break unrelated
changes, and the repository keeps its checks free of wall-clock time (`docs/SKILLS-CURATION.md` §4). A failing age
check runs only behind its own flag (for example `--max-age-days 90`), from a scheduled job; none exists yet.
Advisories are not machine-checked: the maintainers watch the upstream repository's security advisories.

## Consequences

- Users get vetted, copyable setup steps and a stated per-turn cost, without Footnote running third-party code.
- Each entry should state what the review vouches for (the server's code and declared permissions at its version) and
  what it does not (the content of the folders it serves), and advise against pairing a read connector with
  network-capable tools on folders whose content the user does not trust. This is proposed to #73; this ADR does not
  edit the entry.
- The npm dependency ranges stay a documented gap of option B: the entry names them, and the B′ triggers above say when
  an entry closes it.
- Option C, if adopted later, adds a Node.js runtime and package management to Footnote's support surface. The gates
  above exist so that cost is paid only for demand that can be counted.
