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
turns. At the Claude API's rates (a five-minute cache write costs 1.25 times the base input price, a cache read 0.1
times, less on some models; [prompt caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)),
50 turns with a warm cache cost as much as about 13,000 input tokens at base price (18,700 when everything is passed
on; 6,100 for Footnote's surface).
Two costs stay whatever the rate. The tool list heads the cached prefix (tools, then system, then messages), so adding
or removing a connector during a session invalidates the cache of the whole conversation
([what invalidates the cache](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-use-with-prompt-caching)).
And the bytes take context room on every turn. A client that defers tool schemas until a tool is needed keeps them out
of the prefix, but Footnote supports clients that do not.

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
`npx -y @modelcontextprotocol/server-filesystem@2.4.0` installed 12 packages on 25 November 2026 (from the lockfile
`npx` wrote in its cache), each the newest release in its range that day:

| Package | Declared | Installed |
|---|---|---|
| `@modelcontextprotocol/server` | `^2.3.1` | 2.4.0 |
| `@modelcontextprotocol/node` | `^2.1.1` | 2.1.2 |
| `zod` | `^4.2.0` | 4.6.7 |
| `diff` | `^8.0.3` | 8.0.4 |
| `minimatch` | `^11.0.4` | 11.0.9 |
| through those: `@modelcontextprotocol/core`, `hono`, `@hono/node-server`, `brace-expansion`, `balanced-match`, `@isaacs/nonrecursive-glob-match` | | 2.4.0, 4.13.22, 2.1.11, 5.1.0, 4.0.4, 1.1.0 |

No package in that tree declares an install script, and each carries an integrity hash, but those hashes describe what
resolved that day: the next person to run the same command can get other versions. The code that runs is therefore not
exactly the code that was reviewed. Holding it fixed takes a lockfile install (`npm ci --ignore-scripts`) into a folder
that someone owns and updates. The tree also brings an HTTP server framework (`hono`, through
`@modelcontextprotocol/node`) although the connector runs on stdio. The package needs Node.js 24 or later
(`engines.node >= 24`), a runtime Footnote does not ship.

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
| B. Reviewed catalog (docs + `catalog.json`, added by #73), started with `npx` at the pinned version | Runs the entry's commands in their own client; removes them the same way | accuracy of each entry, re-review (below) | stated in the entry; the user decides | reviewed version pinned; dependency ranges named and floating |
| B′. Same catalog, locked install: the entry ships a reviewed `package.json` and `package-lock.json` | Runs `npm ci --ignore-scripts` into a folder they choose, points the client at the server's file in it, updates it when the entry's lockfile changes | as B, plus a reviewed lockfile per entry and its updates on every advisory in the tree | as B | the whole tree fixed by integrity hashes, no install scripts; fixes reach the user only through a lockfile update |
| B″. Same catalog, container image pinned by digest | Runs the image with `--network none` and a read-only mount of their folder | as B, plus checking that the image matches the reviewed version | as B | tree and runtime fixed by the digest; the operating system enforces no network and no writes |
| C. `footnote connectors add <id>` from the catalog | One command | installing third-party code, a lockfile per connector, a Node.js runtime, updates, removal | same as B, but easier to pile up | can be fully locked (B′ done by Footnote), at the cost of operating a package manager |
| D. Connectors on by default | nothing | all of C, plus every user's per-turn cost | paid by everyone | as C |

For C, writing and removing client entries is mostly built already (`footnote install` does it for Footnote's own
server); the new cost is the package and runtime side.

## Decision

**Option B**, as #73 builds it: the catalog in `docs/connectors/` (added by #73) lists reviewed connectors, each started
in its narrowest mode, with its pinned version, integrity, permissions, tools, per-turn cost and per-client enable,
verify and remove commands, and `scripts/connectors_catalog.py --check` (added by #73) validates it. Footnote does not
install, update or enable any external connector.

**B′ (locked install) is deferred.** For one entry it doubles the setup steps and adds a folder the user must keep up to
date. It also changes who gets fixes: under B a patched dependency within range reaches the next start, under B′ only
when the maintainers update the lockfile, so a lockfile nobody refreshes ages into known vulnerabilities. The tree
reviewed today has no install script and every package carries an integrity hash. An entry moves to B′ when any of
these happens:

1. A malicious or compromised release is published inside a range the entry declares: the one incident a float is
   exposed to and a lockfile is not. (An ordinary advisory with a fixed release in range is handled by re-review, below.)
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

- its `reviewed` date is more than 90 days old (the same horizon as `design-check`'s trends rule K0,
  `skills/review-ui-quality/scripts/design-check/design-check.mjs:26`);
- a security advisory is published for the server or for any version its dependency ranges can resolve to; until the
  re-review, the catalog's table marks the entry as under re-review, or drops it if no fixed version exists;
- the upstream publishes a new version: it is not adopted until a review passes, and the entry keeps its pinned version
  meanwhile.

#73's validator checks that `reviewed` is a date, not how old it is. This ADR proposes, without implementing, that it warn
when `reviewed` is older than 90 days and fail on that under `--strict`. Advisories are not machine-checked: the
maintainers watch the upstream repository's security advisories.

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
