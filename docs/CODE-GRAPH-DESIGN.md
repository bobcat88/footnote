# Code graph: how competitors do it, and a proposal for Footnote

14 November 2026. Research note before any code. After the knowledge corpus and agent memory, the third product is **project graph memory**: a code graph that agents query for structure (who calls this, what breaks if it changes, how does A reach B). It is meant to replace `codebase-memory-mcp` (DeusData, MIT), today's incumbent, in the medium term.

Method: competitors' READMEs and design docs read from their repositories (no installs, no runs), two third-party benchmarks that grade call graphs against compiler output, two papers, and a read-only look at our own `codebase-memory-mcp` index. Vendor numbers are marked as such; both third-party benchmarks were also run by vendors (repowise, PipesHub) and include their own product.

## 1. What a code graph is worth to an agent

Start from the evidence, not the feature lists.

- **Finding the file to fix: text search is already enough.** PipesHub gave one model 300 SWE-bench Lite issues. With text search and file reads it found the file to fix on **89.7%**; with code-graph tools added, **90.3%** (p = 0.80, not significant), at **44% more prompt tokens and 51% more time**. On ContextBench the graph tools added 0.4 to 1.6 points, none significant. [PipesHub benchmark]
- **Inside a ranker, graph signals help a little.** Adding the symbols and paths an issue mentions to hybrid search (BM25 + embeddings) raised correct-file-first from 49.6% to 54.3% on 407 held-out SWE-bench Verified issues (p = 0.004). [PipesHub benchmark]
- **Structural and architecture questions are where it pays.** CodeGraph's benchmark (7 repositories, Claude headless, 4 runs per arm, vendor-run) asks one architecture question per repository: 88% fewer tool calls, 62% fewer tokens, 44% lower cost, zero file reads. The saving tracks how much discovery the question needs: 57 to 78% where the file-reading agent needed 28 to 43 tool calls, near-even where it needed 7. [CodeGraph README]
- **The hidden cost is context that stays.** The same vendor measured that graph answers leave about **80% more retrieval context resident** at the end of a session (VS Code: 67k tokens against 18k): one dense payload stays in the window, where many small grep results get evicted. [CodeGraph README]
- **Research agrees on the split.** SWE-Explore (848 issues, 10 languages) finds agentic explorers a clear tier above classical retrieval; file-level localization is already strong, and line-level coverage and ranking are what separate the best. [SWE-Explore] LocAgent (ACL 2025) parses a repository into a typed graph that an agent walks, reaching 92.7% file-level accuracy and +12% Pass@10 on issue resolution. [LocAgent]

**Consequence for Footnote:** do not sell the graph as a localizer. It earns its place on callers, impact, paths and architecture, and it must keep its answers short.

## 2. The five competitors, and the incumbent

Picked for what each does best, not by stars. Stars and licences read on 14 November 2026.

| Tool | Best at | How the graph is built | Storage | Stays current by | Agent surface | Licence |
|---|---|---|---|---|---|---|
| **CodeGraph** (colbymchenry, ~77.6k stars) | Speed and freshness | Tree-sitter, native Rust kernel for 20 languages, cross-file resolution | SQLite + FTS5 in `.codegraph/` | OS file watcher (debounce 2 s), staleness banner, hash reconcile on connect | 1 tool by default (`codegraph_explore`), 8 in all | MIT |
| **repowise** (~8.1k) | Edge accuracy | Tree-sitter capture, then typed resolution with 39 named origins, each with one confidence; declines to guess at the bottom | SQLite + LanceDB | Post-commit hook | 10 core tools | AGPL-3.0 |
| **GitNexus** (~48.5k) | Depth of analysis | 19-phase pipeline: parse, scope resolution, inheritance order, DI, Leiden communities, execution flows ("processes") | LadybugDB (ex-Kuzu) graph DB | Re-index; incremental groups | 19 tools incl. `impact`, `detect_changes`, raw Cypher | PolyForm Noncommercial (our previous incumbent) |
| **Serena** (~31.4k) | Compiler-grade answers and edits | No stored graph: asks live language servers (40+ languages) at query time | None | Nothing to re-index | 53 tools incl. `find_referencing_symbols`, `rename_symbol`, symbol-level edits | GPL-3.0+ since v2.0.0 |
| **Graphify** (~147k) | Code and docs in one graph | Tree-sitter for code (no model); a model pass for Markdown, PDFs, images; `# WHY:`/`# NOTE:` comments and ADR citations become nodes | `graph.json` (Neo4j optional) | Git hook or watch | 10 tools incl. `shortest_path`, `get_pr_impact` | Apache-2.0 |
| *codebase-memory-mcp* (incumbent, ~48.6k) | Breadth and build speed | 162 tree-sitter grammars in one C binary, plus LSP type resolution; indexes infra and CI files | SQLite in `~/.cache/codebase-memory-mcp/` | Shared daemon with watchers | 15 to 17 tools incl. `trace_path`, Cypher-like `query_graph` | MIT |

Others read but not shortlisted: **PipesHub** (precision-first graph in Neo4j/ArangoDB for organisations, best F1 in its own benchmark), **code-review-graph** (PR risk), **CodeGraphContext** (graph DB, weakest accuracy measured), **jCodeMunch** (paid licence), hosted **Sourcegraph** (SCIP, the compiler-grade reference format) and **Augment** (semantic retrieval, no graph).

## 3. How they do it

### Capture and resolution: where accuracy is won or lost

Every tool parses with tree-sitter or a language server. The hard part is the second step: deciding which definition a call refers to, without building the project.

Two graded runs against compiler truth:

| Benchmark | What was graded | Incumbent result | Best result |
|---|---|---|---|
| repowise, Go/TS compilers, 5 repos, 37,853 edges [repowise comparison] | Call-edge precision / recall | Highest recall on gitleaks (0.967) and syft (0.542), but precision 0.635 on syft | repowise on the precision/recall frontier in all 7 cells (precision 0.943 to 0.992) |
| PipesHub, SCIP truth, 9 repos, 4 languages [PipesHub benchmark] | F1 on calls, imports, inheritance (hand-written code) | 52.9 to 92.5; weakest on TypeScript (57.8 excalidraw, 52.9 PipesHub frontend) and guava (55.8) | PipesHub 79.0 to 94.9; leads most on deep hierarchies (guava 79.0 vs next 55.9) |

What the leaders share:
- **Every edge says how it was made.** repowise stamps one of 39 origins with a fixed confidence (0.95 same file, 0.90 through an import, 0.50 "unique name somewhere"); Graphify tags `EXTRACTED` or `INFERRED`. An agent can drop guesses below a threshold and know what it dropped.
- **A missing edge is cheaper than a wrong one.** PipesHub and repowise leave an ambiguous call out rather than guess. A miss costs the agent a search; a wrong edge sends it down the wrong path.
- **Compiler output is the answer key.** Both benchmarks build their truth with SCIP indexers (`scip-python`, `scip-typescript`, `scip-go`, `scip-java`). jCodeMunch and CodeGraphContext can import SCIP directly.

### Storage

SQLite is enough for one developer: CodeGraph, repowise, code-review-graph and the incumbent all use it. Graph databases (LadybugDB, Neo4j) buy Cypher and organisation-wide sharing, not accuracy. Build cost on Home Assistant (29,195 files): incumbent 110 s at 5 GB peak memory, PipesHub 271 s, Graphify 1,880 s at 10 GB. [PipesHub benchmark] CodeGraph reports the Swift compiler repository (27k files) in about 100 s and the Linux kernel on a 2-core VPS in under 12 minutes. [CodeGraph README, vendor]

### Staying current

- **CodeGraph's three layers** are the best design read: an OS watcher that batches bursts of edits; a warning banner in any answer that touches a file still waiting for sync, telling the agent to read it directly; and a size/mtime/content-hash reconcile when the server reconnects, which absorbs edits made while no agent ran. A one-file save syncs in about 0.3 s on a 4,400-file project. [CodeGraph README, vendor]
- **Parity must be tested, not assumed.** After seven scripted changes (rename across 15 files, deletes, moves, re-exports), PipesHub's and the incumbent's updated graphs matched their fresh builds exactly; Graphify missed up to 29 edges and CodeGraphContext up to 474. Parity is not accuracy: the incumbent's updated graph scored 80.9 F1 against truth. [PipesHub benchmark]

### Agent surface

The tool list costs prompt tokens on every turn: CodeGraph lists 1 tool, the incumbent 15 to 17, Serena 53, jCodeMunch 90+ behind a 6-tool front door. CodeGraph also found that agents delegating exploration to file-reading sub-agents bypass the graph entirely, so its instructions tell them to query it directly. [CodeGraph README]

### What sits next to the graph

- **History:** repowise mines git for ownership, hotspots and files that change together, and keeps co-change edges apart from imports.
- **Rationale:** Graphify turns `# WHY:` comments and ADR references into nodes; repowise answers `get_why`; the incumbent stores ADRs.
- **Flows:** GitNexus and the incumbent group symbols into communities (Leiden) and execution flows, which is what makes "how does X work" answerable in one call.

## 4. What our own index shows

Read-only inspection of a local `codebase-memory-mcp` index on a 11,932-file TypeScript/Rust workspace (`private-app-1`, incumbent 0.10.8 format, 14 November 2026):

| | Value |
|---|---|
| `private-app-1` tracked files | 11,932, of which **276 code files (4.2 MB)**; the rest is PNG evidence, JSON, logs, SQLite fixtures |
| Index file | **3.69 GB** (56,333 pages of 64 KB) |
| `lsp_surface` table | **3,407.6 MB** of payload in 3,168 rows: the language-server layer, cached per file |
| Graph proper | nodes 24.4 MB + edges 7.0 MB + vectors 7.3 MB |
| Nodes by source | **50,978 of 67,815 from `.json` files**; 549 from `.rs`, 376 `.ts`, 241 `.py`, 7,166 `.js` |
| Leftovers | 11.2 GB of orphaned `.stage` databases from interrupted runs, deleted the same day; 0.12.0 now reclaims them |
| Processes | One thin MCP frontend per agent session sharing one daemon |

So **99% of the disk is a cached LSP layer, and three quarters of the graph describes data files, not code**. The code graph itself is about 31 MB. This is the clearest place to do better.

## 5. Proposal for Footnote

**Scope: code, not artifacts.** Index source files and build/infra manifests only, honour `.gitignore`, skip generated and vendored code (PipesHub's rule). JSON data, logs, screenshots and evidence go to Footnote's document corpus if wanted, never into the graph. Set a disk budget (proposal: graph ≤ 10× the code bytes) and report when a project exceeds it instead of growing silently.

**Two-speed resolution: a fast labelled pass, then compiler truth where it is cheap.**
1. A tree-sitter pass in-process (Rust crates, parallel per file), with repowise-style origins and fixed confidences, declining below a threshold. Usable within seconds.
2. A precise pass in the background when the toolchain is present: import SCIP indexes from `rust-analyzer scip`, `scip-typescript` and `scip-python` as edges with origin `compiler`, replacing guesses on the same call sites. This gets compiler precision without Serena's per-query language-server latency and without persisting a language-server surface (the incumbent's 3.4 GB).

**Freshness: copy CodeGraph's three layers onto Footnote's existing daemon.** Debounced OS watcher, per-file stale banner in answers, content-hash reconcile on connect (Footnote already hashes sources with `sha2`). Build every rebuild into a temporary file in the same folder and rename it into place; sweep orphans at start-up. Prove parity with PipesHub's seven-change protocol in CI. As built (no watcher, an edit hook and a query-time reconcile instead): section 15.

**Storage: the stack Footnote already has.** One SQLite file per project (`rusqlite`), symbol names in the existing Tantivy index, no graph database server. Short write transactions so WAL files stay small.

**Surface: two tools, short answers.**
- `footnote_code`: a symbol, file or question in; signatures, callers and callees with confidence, line ranges and execution flows out. Bodies only on request, to limit resident context.
- `footnote_impact`: a symbol or a git diff in; blast radius with confidence and the tests it reaches.
One shared daemon for every agent (already how Footnote runs), with a thin MCP frontend.

**The part nobody else has: one store for code, documents and memory.** Footnote already holds the document corpus and agent memory with citations. Link them to the graph: ADRs, design notes and `# WHY:` comments attached to the symbols they name; agent-memory fixes and decisions attached to the files they concern; git co-change and ownership kept as a separate edge family (repowise). Then "why is this built this way" and "what did we decide about this module" are answered with cited sources, next to who calls it.

**Speed targets to beat, before any claim:**

| Measure | Bar to beat | Source of the bar |
|---|---|---|
| Fresh index, Home Assistant (29k files) | 110 s, 5 GB peak | incumbent, PipesHub run |
| Fresh index, Footnote's own repo and `private-app-1` code | under 5 s | proposal |
| One-file sync | 0.3 s on 4,400 files | CodeGraph, vendor |
| Disk | ≤ 10× code bytes (`private-app-1` today: about 880× its 4.2 MB of code) | proposal |
| Edge F1 against SCIP | 52.9 to 92.5 incumbent; 79.0 to 94.9 best | PipesHub run |

## 6. Measurement before claiming anything

Same discipline as the retrieval work: final-task results with frozen protocols, retrieval-style metrics only as diagnostics.

1. **Edge accuracy against SCIP** on PipesHub's public set: its harness is MIT ([codegraph-bench](https://github.com/pipeshub-ai/codegraph-bench)), so Footnote, the incumbent 0.12.1 and CodeGraph can be scored by the same scorer.
2. **The same on internal Rust/TypeScript/Python repositories** (Footnote, `private-app-1`, `private-rust-1`), with SCIP truth built locally.
3. **Freshness parity** over the seven-change protocol, plus a kill-during-sync test.
4. **Cost:** fresh build time, one-file sync time, peak memory, disk, per repository.
5. **Agent end-task:** a frozen set of structural questions (callers, impact, path, architecture, "why"), with and without the graph, scored on correct and cited final answers; tokens processed **and** tokens resident at session end. A localization control set where no gain is expected, to catch overhead.

## 7. Open decisions

1. **Languages with the precise pass:** Rust, TypeScript and Python first, everything else tree-sitter only?
2. **Running local toolchains:** may Footnote run `rust-analyzer scip` / `scip-typescript` / `scip-python` in the background? It costs CPU and needs the project to build.
3. **Default scope:** code and manifests only, with artifacts routed to the document corpus?
4. **Switch-over rule:** replace `codebase-memory-mcp` once Footnote matches or beats it on section 6 items 1 to 3 on internal test repositories, then move the MCP wiring.

## 8. Positioning (14 November 2026)

The differentiator is the **decision layer**: competitors ship code graphs, document search and agent memory as separate tools that do not connect. Footnote links them, with accountability as the organising idea: who decided what, when, on which source, and which code it governs. Every answer is backed by a documented decision and a hashed source.

Target: EU organisations that must show conformity. Where this fits, stated carefully:
- **GDPR accountability (Art. 5(2))** asks a controller to be able to demonstrate compliance; a cited, hash-checked trail from decision to code is that kind of evidence.
- **AI Act:** providers of high-risk systems must keep technical documentation (Art. 11) and logs (Art. 12). Since the Digital Omnibus (in force 27 July 2026), Annex III high-risk obligations apply from **2 December 2027** and Annex I from **2 August 2028**; Article 50 transparency applied from 2 August 2026. Most use of a coding agent is not itself high-risk: the strongest fit is teams *building* high-risk systems, and regulated sectors (banking under DORA, NIS2 entities).
- **Beyond compliance: knowledge that survives turnover.** The decision layer is an **opt-in feature per project**, useful to any team, small or large, that wants to know why something was built the way it is. Teams lose that knowledge whenever people leave. Once enabled in a project, the harness captures decisions as work happens and serves them to whoever comes next, so knowledge retention is enforced by the tooling instead of depending on someone remembering to write it down. Compliance is the strongest paid case; retention is the broad one.
- **Limits to keep honest:** Footnote produces evidence, it does not make anyone compliant. A SHA-256 proves a source has not changed since it was hashed, not when it was hashed; a legally stronger date would need a trusted timestamp (eIDAS qualified timestamping), not built today.

## Sources

- [PipesHub benchmark] "How Accurate Is Your Code Graph? A Benchmark of 4 Tools", pipeshub.com/blog/code-graph-benchmark; harness github.com/pipeshub-ai/codegraph-bench. Incumbent 0.12.0 for accuracy, 0.11.0 for scale.
- [repowise comparison] "Best Code Graph MCP Servers for Coding Agents (2026)", repowise.dev, published 29 October 2026; graph design in repowise `docs/layers/GRAPH.md`.
- [CodeGraph README] github.com/colbymchenry/codegraph, README benchmark and sync sections (re-measured 2026-08-05).
- GitNexus `README.md` and `ARCHITECTURE.md`, github.com/abhigyanpatwari/GitNexus.
- Serena `README.md`, github.com/oraios/serena. Graphify `README.md`, github.com/Graphify-Labs/graphify.
- [SWE-Explore] Zhang et al., arXiv 2606.07297 (abstract read).
- [LocAgent] Chen et al., ACL 2025, arXiv 2503.09089 (abstract read).
- Local: SQLite inspection of `codebase-memory-mcp` index on `private-app-1` in read-only mode; file counts from `git ls-files`.

## 9. Scope decisions (16 November 2026)

1. **Languages:** at least JavaScript, TypeScript, Java, Rust and Python with the precise pass (scip-typescript covers
   JavaScript and TypeScript, scip-java, rust-analyzer, scip-python); CSS as tree-sitter edges between selectors and the markup
   or components that use them. COBOL (helping banks refactor legacy systems) is a study item: parsers and grammars to check.
2. **Background toolchains:** yes, Footnote may run the SCIP indexers.
3. **Scope, with an addition:** the graph maps the code and, separately, what it reads and writes (files, configuration,
   environment variables, database tables, HTTP routes) as input/output nodes linked to the code that uses them, shown on
   demand ("show inputs/outputs", split view). Artifact contents stay in the document corpus; only their names and links enter
   the graph. Static detection of paths is a guess when paths are built at run time: such edges carry a confidence label.
4. **Switch-over:** replace codebase-memory-mcp when Footnote is at least as good on the measured items.
5. **Hands-on test:** run on Footnote, `private-ts-1`, and `private-app-1` (mostly Rust/TS), plus a private JS/HTML app
   for JavaScript coverage; tools run locally only, telemetry off.
6. **Design session:** after the technical tests.

How impact is measured: three answer keys, from strictest to broadest.
- **Mutation:** break one function on purpose, run the tests; the tests that fail are the true impact on tests. Compare with
  the tests the tool predicted (precision and recall).
- **Compiler truth:** the transitive callers from SCIP are the exact static blast radius of a symbol.
- **History:** for past commits, the files changed together and the tests that broke in CI.

## 10. Stage 1 built: the precise pass for Rust (16 November 2026)

Built first: the part every later stage needs, and the answer key for the hands-on code-graph comparisons
(public results in [`BENCHMARKS.md`](../BENCHMARKS.md) section 3 and [`ADR 0011`](adr/0011-language-native-impact-tools.md); the earlier working study note was archived during the repository split).

- `footnote code-index [root]` runs `rust-analyzer scip` (shipped with the Rust toolchain), reads the SCIP index with a small
  hand-written protobuf reader (`crates/code/src/scip.rs`, no new dependency) and writes one SQLite graph per project in the
  state folder (never inside the repository), built beside the old one and renamed into place.
- Stored: files with their SHA-256, definitions (name, kind, signature, line range), references with the item whose body
  holds them (the caller) and `origin = compiler`. Local variables and references to code outside the project are left out.
- `footnote code <name> [--root]`: each definition with that name, its signature and lines, its callers (with call lines),
  its callees in the project, and `stale`: files of the answer changed since indexing (the agent should read them directly).
  Since #415 the `graph` block also says when the graph was built and, while it is out of date, how (section 15).
- Opt-in build feature `code`, not released; CLI only, no MCP tool yet (design: at most two, `footnote_code` and
  `footnote_impact`).

First measures on Footnote (52 Rust files, 523 KB of code): 857 definitions, 2,452 references; index in 4.3 s warm
(10.5 s cold, almost all of it rust-analyzer), graph 412 KB (0.8 times the code; target at most 10 times), a lookup in 58 ms
including process start. Callers of `store::lean` matched a manual grep exactly (5 references, 4 calling functions).

Not built yet, in order: the MCP tool; TypeScript, JavaScript, Python and Java through their SCIP indexers; the tree-sitter pass
(fast, labelled guesses) for files and languages with no compiler index; inputs and outputs (files, configuration, environment
variables, tables, routes); freshness by watcher; then the comparison against codebase-memory-mcp on the measured items.

## 11. Architecture map (16 November 2026; engine side built 17 November)

Two views behind one toggle: the **useful view**, an architecture map (blocks of code, how much each depends on the
others, the outside services it calls, as in repowise's map), and the **cool view**, the whole-graph "hairball" as ambient motion.
Method: study how 5 to 10 projects do it, take ideas, write our own in Rust, bench ours against theirs; no copied code.

**How open projects build it (read 16 Nov from their READMEs; none run):**

| Project | Licence | How it groups and draws | Idea for us |
|---|---|---|---|
| dependency-cruiser (JS/TS, 7.4k stars) | MIT | Module imports, then "collapse" to chosen folders (depth or pattern) for an architecture-level graph | Deterministic grouping by folder or package: no guessing |
| Emerge (12 languages, 1.2k) | MIT | Module graph, coloured by Louvain modularity (communities found in the graph), with fan-in/fan-out | Communities as an alternative grouping when folders say little |
| CodeBoarding (2.7k) | MIT | Static analysis for relationships; a language model names and describes the components; nested diagrams | Naming blocks is the hard part; their way sends code excerpts to a model provider |
| arkit (JS/TS, 1k) | MIT | Groups modules into components from configured patterns, outputs SVG or PlantUML | Grouping rules the user can edit |
| repowise | AGPL-3.0 | Layer cards with import counts, scores and outside services (ideas only) | Clean layout reference; its scores' method is unknown, so not copied |

**What Footnote already has for it:** every SCIP symbol names its package (`<indexer> <manager> <package> <version> <path>`), so
references from project code to outside packages (OpenAI, httpx, serde...) are already in the index Footnote reads; today
`write()` keeps only references to project symbols. The map needs: (1) keep references to outside packages, counted per package;
(2) roll symbol references up to the folder, crate or package level, with counts on each link; (3) group by folder first
(dependency-cruiser's way), communities as an option; (4) a small curated table classing known packages (model provider, network,
database) for the dashed outside-service nodes; (5) block names from folders by default; a local model may suggest names, never
a cloud one by default, since naming sends code excerpts.

**Languages:** the precise pass covers languages with a SCIP indexer (Rust today; Python, TypeScript and JavaScript, Go and Java
have the indexers used in the benchmarks above). A module-level map needs only imports, which a parser gets for many more
languages (Emerge does 12), so the map can cover more languages than the call graph.

**The cool view** costs little: the same nodes and links drawn with a force layout, no labels, slow motion, in mini mode.

**Engine side built (17 November 2026, overnight item 2).** `footnote code-map [--root .] [--depth 2]` reads the same compiler
index: blocks are the first `depth` folders of each file (`crates/code`, `src`), with file and symbol counts; links between
blocks are counted in references to items (bare paths to a crate or module are left out, so `a::base()` counts once); outside
packages come from the package field of each SCIP symbol, counted per package and version, with the blocks that use them and a
class from a short hand-written list (database, network, model, standard library). On this repository it gives 8 blocks,
`src → crates/core` (67 references) and `src → crates/search` (59) as the heaviest links, and serde_json, anyhow, rusqlite and
tantivy as the most used outside packages. The standard library does not appear: rust-analyzer emits no `std` symbols here.
Graphs built before this need `footnote code-index` again (the map says so). Since 22 November 2026 each link also lists the three symbol names it uses most (`symbols`, with their references) and how many other names it uses (`other_symbols`), so a map can say what crosses a link, not only how often. Not built: clustering by links instead of folders
(Emerge's Louvain idea), names for blocks, the launcher view (overnight item 6), the benchmark against the projects above.

## 12. Second pass: a parser for every language, compiler indexers only as an upgrade (17 November 2026)

**Why.** Two of the four SCIP indexers broke on Windows: scip-python on one bad regex (worked around in #181), and scip-java on at
least five open upstream bugs (scip-code/scip-java #991, #992, #1012, #1066, #1067, #1068; #179). The SCIP indexers are built for
Sourcegraph's Linux servers. Each language adds an outside tool, a toolchain (Node, JDK and Maven) and often the project's own
build. Most smaller languages have no SCIP indexer at all (PHP, Swift, Dart, Lua, COBOL), and the ones that exist are Linux and
macOS first (scip-clang, scip-ruby). Betting the graph on them means a new dependency, a new security review and a new chance to
break with every language.

**Rejected: running the indexers in a Linux VM** (WSL, Docker, microVMs). It would need admin rights or a paid licence, a second
copy of the toolchain inside the VM, and hundreds of MB to call a tool smaller than the VM. It still does nothing for languages
without an indexer. WSL may stay an opt-in extra for people who already have it.

**Decided.**
1. **Base layer, every language: tree-sitter inside the Footnote binary** (#111, moved up from "later"). Definitions,
   references, calls and imports come from the parse tree, resolved by scope and name. The same code runs on Windows, Linux and
   macOS, with no outside tool and no build run. A project always gets a graph.
2. **Upgrade layer: precise indexers where they run natively.** rust-analyzer, scip-typescript and scip-python (with the #181
   fix) replace the base layer's links when they are installed and succeed. When one is missing or fails, Footnote keeps the
   base graph and says which upgrade is missing, instead of returning an error.
3. **Precision is measured, not assumed.** The base layer's references and callers are scored against the compiler-graded
   graphs from the upgrade layer on Rust, TypeScript and Python (#111's acceptance test), on this repository and on public
   sample projects. That number decides whether Java and the smaller languages need anything more.
4. **Later, if the number calls for it:** language servers that editors use on Windows (jdtls, pyright, gopls) as a middle
   tier; WSL as an opt-in route for scip-java.

The 16 November decision (section 9, a precise pass for JavaScript, TypeScript, Java, Rust and Python) still holds, now as the
upgrade layer rather than the floor.

**Base layer built (17 November 2026).** `crates/code/src/ts.rs`: tree-sitter 0.27.1 with the official grammars for Rust,
TypeScript/TSX, JavaScript, Python, Java and Go (C followed on 30 November 2026 and COBOL on 1 December 2026, below), using each grammar's own tags query for definitions and calls plus small import
queries. It reads the files git does not ignore. A call links to a same-file definition, through the file's imports (project
module, or an outside package counted for the map), through `Type::f`, or to a name defined once in the project. It never links a
method on a value of unknown type, a name the caller binds itself, or a Rust macro. `code-index` uses it whenever the precise
indexer is missing or fails, and says how to upgrade. Measured on this repository against rust-analyzer (66 Rust files, edges as
reference file and line to target name and file): **precision 0.79, recall 0.38**, in 0.6 s against about 12 s. Precision is a
lower bound: some extra links are real calls in feature-gated code the compiler did not index. Recall is low by design, since
calls only (no type references, no functions passed as values) and no guessing. TypeScript and Python are not measured on a large
project yet.

**Against the incumbent, same files and same scoring (17 November 2026).** codebase-memory-mcp 0.12.1 (tree-sitter plus its own
resolution), freshly indexed in `fast` mode, its `CALLS` edges exported with their line: **precision 0.52, recall 0.39** (1,424
links, 733 right). Footnote's base layer: **0.79 and 0.38** (918 links, 728 right). Same recall, about half the wrong links. Its
errors are the ones the base layer was fixed for: `x.map()` or `x.contains()` linked to a project function of that name through
its `suffix_match` and `unique_name` strategies (evaluated with compiler-truth graph comparison scripts that keep only files in the compiler graph).

**Second round, rule by rule (17 November 2026).** Each link now names its rule (`FOOTNOTE_CODE_RULES=<file>` writes them;
`score_rules.py` scores them). On the first round, "a name defined once in the project or folder" was right 0 times in 12:
dropped. Same-file links scored 0.80 overall but 0.98 outside `tests/`. The gap is on the compiler side: our rust-analyzer graph
has no calls to helper functions inside integration tests (`fn run`, `fn tmp`), so scores leave `tests/` out until that is fixed.
The Rust tags query has no pattern for path calls (`footnote_core::hash()`), so the parser now adds one and resolves the
qualifier to a workspace crate (its `Cargo.toml` name) or a module file. `mod x;` is now a module, not a type, so it no longer
owns `Type::f()`. Tried and dropped: light type tracking (`let x = Store::open()` then `x.f()`), only 8 links at 0.50. Also added:
in a mixed repository the compiler graph is completed by the parser for every other file (here 317 Python, JavaScript and
script files beside the Rust), each link keeping its own grade.

| without `tests/` (37 Rust files) | precision | recall |
|---|---|---|
| Footnote base layer, round 1 | 0.79* | 0.38* |
| Footnote base layer, round 2 | **0.95** | **0.49** |
| codebase-memory-mcp 0.12.1 (fast and full give the same calls) | 0.58 | 0.39 |

\* round 1 was scored on all 66 files. On all 66 files, round 2 scores 0.82 and 0.50, and codebase-memory 0.50 and 0.37.
By rule, without `tests/`: module path 218 links at 0.99, same file 553 at 0.95, import 6 at 1.00, `Type::f()` 16 at 0.63
(most misses are feature- or Windows-gated code the compiler did not index).

**Three tools, clean truth (17 November 2026).** Once a repository is graphed with rust-analyzer installed, its graph also holds
parser links for other files, so every scoring script now takes only `compiler`-graded links, on the files the compiler covered.
Same Rust files, same scoring:

| | precision | recall | precision | recall |
|---|---|---|---|---|
| | without `tests/` | | all files | |
| **Footnote base layer** | **0.98** | 0.50 | **0.84** | 0.50 |
| CodeGraph 1.6.3 (colbymchenry, MIT; telemetry off) | 0.88 | **0.55** | 0.78 | **0.55** |
| codebase-memory-mcp 0.12.1 | 0.61 | 0.41 | 0.52 | 0.39 |

CodeGraph is the real competitor: a little more recall, about six times the wrong links. Not run: GitNexus (PolyForm
Noncommercial, not usable for a commercial product, so excluded by project policy) and Serena (it asks a language server, here
rust-analyzer itself, one symbol at a time: no exportable graph, and on Rust it would score the compiler against itself). CodeGraph
review: npm package with SLSA provenance, a bundled `node.exe` and readable JavaScript; no install scripts; telemetry to
`telemetry.getcodegraph.com`, switched off with `DO_NOT_TRACK=1` and `CODEGRAPH_TELEMETRY=0`; its `install` command writes into
agent configurations, so only `init` was run, on a `git archive` copy of the repository. Script: `score_codegraph.py`.

**What makes it more than the competition (design review, 17 November 2026).**
- **The base layer resolves names through scopes and imports, not by bare name.** `save` in a file that imports it from
  `./store` links to `store.save`, not to every function called `save`. This is the stack-graphs idea. CodeGraph and
  codebase-memory-mcp match by name. Its precision is published against the compiler-graded graphs.
- **Every link carries its grade:** `precise` (compiler indexer) or `resolved` (scopes and imports), so an agent knows how far
  to trust it.
- **Links across Footnote are the core advantage:** a symbol connects to its documentation in Library and to past fixes and
  decisions in Memory ("last time this broke, the cause was…"). No code-graph tool has the user's memory or corpora, so this
  goes first in what we build and show.
- **Upgrades start on detection and need consent.** When a Java, TypeScript or Python project is found and its precise indexer
  is missing, Footnote offers to set it up and says what it needs (a Java developer already has the JDK and Maven or Gradle).
  It installs nothing on its own. Java's precise layer waits for the upstream Windows fixes (to be sent as PRs to scip-java).
- **The architecture map must be redrawn.** Review of the 17 Nov version: far from the reference picture, and it reads
  as AI slop. The visual makes or breaks the feature, more than the decorative whole-graph view does. Visual reference: LikeC4's
  diagrams (nested boxes with titles and descriptions, labelled relationships, clean automatic layout, drill-down from one level
  to the next). Used as a reference only: Footnote draws its own, and takes no code unless it is reviewed and credited. The
  redraw goes through the design studio and QLoop before it ships.

**TypeScript and Python measured (18 November 2026, #216).** Scored like Rust (#214, #215) on 10 private repositories and 6
held-out online ones (hono, nest, zustand; click, httpx, rich). TypeScript had no parser graph until now: its tags query must
be combined with the JavaScript one. Receiver typing was ported (class method tables, field types from annotations and
constructors, typed locals and parameters, `await`, `Optional`). On held-out code, 6 of 13,449 comparable links conflict with
the compiler; receiver typing adds 1,814 Python and 2,153 TypeScript links there with none. Analyzed precision per rule is 0.95
to 1.00, except held-out Python imports (0.79) where the compiler resolves the package to its installed copy or misses
re-exports (summary in `BENCHMARKS.md`, `C2`/`C6`).

**Speed and precision against Graphify and codebase-memory-mcp (18 November 2026, #246).** Call links only, scored on the
files the compiler graph covers, classes as in #215. Each cell: indexing time / correct links / precision on analyzed lines /
conflict rate. Times are medians of 3 runs on an idle machine, scratch copies without `.git`.

| Project | Footnote parser | Graphify 0.9.112 | codebase-memory-mcp 0.12.1 |
|---|---|---|---|
| zustand (TS, 51 files) | **0.31 s** / **198** / 0.947 / 0% | 1.5 s / 56 / **0.966** / 0% | 3.8 s / 111 / 0.841 / 0% |
| hono (TS, 427) | **1.1 s** / **3,076** / 0.905 / 0.0% | 5.0 s / 834 / **0.906** / 0.2% | 4.3 s / 1,141 / 0.774 / 3.1% |
| rich (Python, 212) | **0.5 s** / **5,229** / **0.999** / 0.0% | 3.4 s / 2,861 / 0.987 / 0.5% | 4.3 s / 3,169 / 0.961 / 1.5% |
| brotli (Rust, 70) | **0.5 s** / **1,424** / **0.987** / 0.1% | 1.6 s / 1,037 / 0.871 / 0.5% | 4.5 s / 1,250 / 0.743 / 7.4% |
| private-ts-1 (mixed, 2,387 incl. build output) | **1.7 s** / **8,837** / **0.996** / 0% | 18.9 s / 7,307 / 0.984 / 0% | aborted ("indexing aborted before publication") |

The private-ts-1 parser time was 62 s before #246: each bare call scanned every definition of the project and decoded its
file again (quadratic), and outside git the walk read dot-named build copies (`.next-qloop-heavy`, 43 MB in all). The real
repository, where git applies `.gitignore`, holds 806 code files and takes 1.9 s. Its precision was measured on the full copy.
Graphify review: Apache-2.0 (Graphify-Labs/graphify, PyPI `graphifyy`), `graphify update` builds the code graph with no LLM
and no network, its only processes are `git ls-files` and `git config`, query logging is off by default; installed from wheels
into a throwaway environment and run on scratch copies only.

**Does Footnote Code cover codebase-memory-mcp's uses? (19 November 2026, #114).** Tool by tool, for the uses agents had:

| codebase-memory-mcp tool | Footnote Code | Covered |
|---|---|---|
| `search_graph` (find a symbol) | `footnote_code name` (definitions, signature, place) | yes |
| `trace_path` (who calls, what it calls) | `footnote_code name` callers and callees; `impact` for several levels with grades | yes |
| `get_code_snippet` | `footnote_code name` with `body` (#260) | yes |
| `get_file_outline` | `footnote_code outline` (#260) | yes |
| `get_architecture` | `footnote code-map` (blocks, links, outside packages) and the launcher's map | yes |
| `detect_changes` / `index_status` | `stale` and `graph.out_of_date` in every answer; automatic sync, `code-sync`, `code-index` rebuild | yes |
| `search_code` (text search) | none; agents' own Grep does it | no need |
| `query_graph` (Cypher) | none | not used by agents here |
| `manage_adr` | Footnote Memory (decisions as memories, anchored to code) | different, covered |

Since #532 the MCP tool takes `op` and `target`: `name` above is `target` (default `op: symbol`), and `impact`, `outline`,
`unresolved`, `map`, `stack` and `frame` are `op` values. `op: map` with a `target` keeps one block, as `code-map --block` does.

Measured against the compiler graph on the same five projects, Footnote's parser is faster (0.3 to 1.7 s against about 4 s), finds
more correct links (1.2 to 3 times) and conflicts far less (0 to 0.1% against 0 to 7.4%), and codebase-memory-mcp aborted on
the largest project (section above). Recommendation: switch. Removing codebase-memory-mcp from the agents' MCP configuration
(Claude Code, Codex) is a manual configuration step; it also drops its tool definitions from every session.
### Java receiver typing (#179, 19 November 2026)

Java calls now link through the receiver's written type (locals, parameters, fields, `this`, `new`, casts, `var`, for-each; lambda
parameters, patterns and anonymous classes abstain). Truth is javac itself (the
Compiler Tree API on `src/main/java`, no build run), scored on three projects the rules were not tuned on.
Edges are file, line, method name and target file; JDK 21, parser only, no indexer.

| project (oracle edges) | before: links, precision, recall | after: links, precision, recall |
|---|---|---|
| gson (1,979) | 1,127 · 0.75 · 0.42 | 1,654 · **1.00** · **0.84** |
| jsoup (5,908) | 2,090 · 0.76 · 0.27 | 3,373 · **1.00** · **0.57** |
| commons-lang (5,024) | 5,148 · 0.72 · 0.74 | 3,823 · **1.00** · **0.76** |

| Spring Framework (core, beans, aop, expression, context: 2,057 files, 28,138) | 13,696 · 0.70 · 0.34 | 16,579 · **1.00** · **0.59** |

The Spring run first scored 0.97, not 1.00: 391 `receiver_type` links sent a `java.util.Set` or `List` field to a project class
named `Set` (spring-core's nested `Attribute.Set`). Cause: a Java import counted as the project's own when the first word of its
package (`java`) was also a folder name (`src/main/java`). Fixed by matching Java imports against the project's package folders,
with a regression test. Spring indexes in 4.7 s (2,057 files). `receiver_type` links: 774, 1,789 and 213, at 1.00, 1.00 and 0.99. Bare calls (`foo()`) now count as calls on `this`, which also
removed the wrong same-file links the old rule made to a same-named method of another class. Index time 0.5, 0.7 and 2.0 s.
Not measured: Graphify and the other tools on Java, Kotlin and Scala (no grammar yet), calls to inherited methods (recall gap in
commons-lang), and projects that need dependencies on the classpath. Still open for #179: Kotlin and Scala grammars (licence and
security review first) and the scip-java upgrade.

**Overloads by argument count (#179, 19 November 2026).** Of Spring's missed calls, 46% went to a method with overloads. A call
now picks the overload whose parameter count equals the call's argument count, only when exactly one matches; varargs methods
and equal-arity overloads (`notNull(Object, String)` against `notNull(Object, Supplier)`, Spring's commonest) still abstain.
Same javac scoring, precision stays 1.00 everywhere; recall: gson 0.84 to 0.85, jsoup 0.57 to 0.65, commons-lang 0.76 to 0.78,
Spring 0.59 to 0.63. The rest of the overload misses need argument types. Next: inherited methods, then the receivers that
go through generics.

**Inherited methods (#179, 19 November 2026).** A call on `this` (bare, or `this.m()`) now walks the class's `extends` and
`implements` chain, up to 8 levels, and links the first level where a class defines the name, only when that class has exactly
one narrowed candidate. A bare call also links to a method of an enclosing class, so outer and nested classes no longer lose it.
Same javac scoring, precision stays 1.00 everywhere; recall: gson 0.85, jsoup 0.70, commons-lang 0.79, Spring 0.71 (from 0.85,
0.65, 0.78, 0.63). Next: the same rule on Python and TypeScript against scip-python and scip-typescript, then receivers that go
through generics.

**Inherited methods in Python and TypeScript (#179, 19 November 2026).** The superclass walk from Java now also reads
`class A(B)` (Python), `extends` and `implements` (TypeScript, JavaScript) and interface `extends`. A `self.m()` or `this.m()`
that the class does not define reaches the nearest base that does, across files, and stays unlinked when a base is outside the
project. Scored on the six held-out projects of #216 (hono, nest, zustand; click, httpx, rich) against fresh scip-typescript and
scip-python graphs, with and without the rule. A class that declares the name as a field (hono's `match = match`) now stops the
walk: the first run linked 13 calls to the interface's method instead, the compiler's conflict rate rose to 0.006, and the field
check brought it back to 0.000. Final: TypeScript `receiver_type` 2,164 to 2,384 links, 2,041 to 2,197 correct, precision on
analyzed lines 0.954 to 0.950, no conflicts; Python 1,814 to 1,855 links, 1,711 to 1,752 correct, 0.953 to 0.954 (36 same-file
links became receiver links). Recall over every compiler reference in the covered files (not calls only): TypeScript 0.0969 to
0.0992 (+156), Python 0.1775 to 0.1776 (+5). Small gains: most inherited calls in these projects were already same-file links.
Next: receivers through generics.

**Confidence tiers, unresolved-call report, existing-index overlay (#298, 19 November 2026).** The default tier stays byte-identical on every scored project (`BENCHMARKS.md`). New, all opt-in or additive:
- **Tier `guess_receiver_name`** (`FOOTNOTE_CODE_GUESSES=1` at `code-index`; own table, shown as `guessed_callers` with its rule):
  `store.save()` links to `Store.save` when the receiver is named like a project type that has the method. Precision on analyzed
  lines 0.95 Python, 0.84 TypeScript, 0.93 / 0.97 / 0.98 on gson / jsoup / commons-lang (javac); recall gain +0.10 Python, +0.05
  TypeScript, +0.03 / +0.05 / +0.06 Java. Below the default's precision, so never default.
- **Tried and removed:** a method name defined once in the project (precision 0.04 to 0.61), a bare name defined once in another
  file (0.00 to 0.65). Single-implementation interface dispatch cannot be scored against a static compiler graph.
- **`footnote code-unresolved <file|function>` / MCP `op: unresolved`:** the calls the graph did not link, with the project definitions
  that share the callee's name to grep, or none.
- **`FOOTNOTE_CODE_SCIP=<file>`:** read an existing SCIP index as the compiler graph. The compiler was already the top tier.
  Like an indexer's own output, the file must be a regular file of at most 512 MiB (`deep::MAX_INDEX_BYTES`); a pipe (or
  `/dev/stdin` fed by one) is refused (#274). It is checked, then opened, so a FIFO swapped in between would still block it.
- **Miss buckets:** a method on a value of unknown type is the largest real one (51% Python, 54% TypeScript of missed calls).
  TypeScript recall is now scored without `<constructor>`/`<get>`/`<set>` references, which are not calls.

**Local type inference for receivers (#299, 20 November 2026).** A call
`x.m()` in Python or TypeScript links through the member lookup (inherited methods included) when `x` is a local whose type is
written: `x = Foo()`, `new Foo()`, an annotated parameter or local, `self`/`this` (all already there), or, new, `x = make()` where
`make` is the one project function of that name and declares its return type (rule `return_type`, default tier; `Promise<T>` under
`await`). A variable that may be rebound before the call, a loop, `with` or `except` variable, an unannotated parameter, two
definitions of `make` (overloads) and a function imported from outside the project stay unresolved. Same six fixtures: precision
unchanged (0.864 Python, 0.938 TypeScript), Python recall 0.458 to 0.460, TypeScript unchanged (its new links are in files the
compiler graph does not cover). Most of the unknown-receiver bucket is values whose type is not written anywhere local.

**`code-index --deep` (#299, 20 November 2026).** The compiler graph was already
built whenever its indexer is on PATH; `--deep` makes it a stated request. It looks for the indexer of the project's top folder
(`scip-typescript`, `scip-python`, `rust-analyzer`), and when it is missing prints the one command that installs it with its
licence and upstream, then asks on the terminal. Footnote never installs on its own: no terminal or `--no-install` only reports,
`--yes` runs the printed command (no shell, constant arguments). The answer gains `deep: {indexers, compiler_graph}`; a failing,
malformed or oversized (over 512 MiB) index is reported in `upgrade` and the parser graph is built instead. Every indexer run now has
a 30-minute timeout (`FOOTNOTE_CODE_INDEXER_TIMEOUT_SECS`) and capped output, and scip-python no longer fails on the Windows Store
`python3` stub (#332: its folder is hidden from scip-python's PATH, so it falls back to `python`). Not covered: Rust crates in
subfolders are not checked before the run, scip-java is read through `FOOTNOTE_CODE_SCIP`.

**TypeScript constructors and `new X()` (#405, 28 November 2026).** The upstream JavaScript tags query leaves a class `constructor`
out of the definitions (`#not-eq? @name "constructor"`), so every call in a constructor body was attributed to the class, and
`new X()` (`reference.class`) made no call edge at all. That was inherited from the query, never decided. Now, for TypeScript,
TSX and JavaScript:
- A `constructor` is a definition owned by its class, so the smallest enclosing definition of a call in its body is the constructor.
  It is kept out of the by-name index and the method tables: a call named `constructor` (`x.constructor()`) never links to one.
- `new X(...)` with a plain name `X` is a call to the project class `X` (never a function, interface or module of that name),
  resolved by the rules every call already has: a same-file class, or a name imported from a project module. An unknown `X`
  (`new Map()`, a dependency's class, a class that is not imported) stays unlinked; it is reported by `code-unresolved` only when
  a project class of that name exists, so standard-library constructors do not flood the report. `new ns.X()` is not read.
- Not covered: field initialisers and static blocks (their calls still go to the class), JavaScript prototype constructors
  (`function Foo() {}` called with `new`), Java and other languages' object creation.

Measured on a private benchmark against compiler (SCIP) call edges, parser mode, same grader and archive as the 28 November run
(nestjs/nest `50e2c19`; flask and ripgrep as the regression check):

| Repo | Precision before | after | Recall before | after | F1 before | after | Constructor-caller recall |
|---|---:|---:|---:|---:|---:|---:|---|
| nest | 0.8999 | 0.9543 | 0.4418 | 0.5008 | 0.5926 | 0.6569 | 0 of 305 to 0.616 |
| flask | 0.9286 | 0.9286 | 0.4703 | 0.4703 | 0.6244 | 0.6244 | unchanged |
| ripgrep | 0.7882 | 0.7882 | 0.3023 | 0.3023 | 0.4369 | 0.4369 | no such callers |

**TypeScript re-exports (#404, 28 November 2026).** An import such as `import { Injectable } from '@nestjs/common'` names a
barrel (`index.ts`) that holds no definition of the name; it only hands it on with `export { Injectable } from './injectable'` or
`export * from './util'`. The call stayed unresolved although the parser knew the right definition. That was never a decision, only
a gap: the import query read `import_statement` alone. Now, for TypeScript, TSX and JavaScript:
- `export { a, b as c } from './x'` and `export * from './x'` are read next to the imports (`export * as ns from` is not).
- An imported name that the target module does not define itself is followed through that module's re-exports, at most 4 hops,
  through renames (`export { a as c } from`) and `export *`, and through relative paths and tsconfig/jsconfig aliases. A named
  re-export hides a star one, as in the language. A hop also ignores class members, which no module exports.
- The call links only when exactly one definition is reached. Two barrels or two stars that hand on different definitions of one
  name, a cycle, a chain longer than 4 hops or a name that ends in a dependency abstain: the call stays in `code-unresolved`.
- Followed for a bare call (`Injectable()`, `@Injectable()`, `new Foo()`) and for `ns.f()` when `ns` is an `import * as`. Not for
  `Class.f()`: a class import does not tell which member name the barrel would hand on, so it keeps the module's own definitions only.
- Not covered: `import { a } from './x'; export { a }` (re-export of an import), `export * as ns`, a renamed import
  (`import { a as b }`), CommonJS `module.exports`, guessing among same-name definitions without import evidence.

Precision rose on nest instead of dropping (3,039 to 3,445 correct pairs out of 3,377 to 3,610 graded; the 0.02 limit was never
close). The two non-TypeScript repositories are byte-identical in graded pairs.

**Rust imported types (#406, 28 November 2026).** Until now a Rust receiver type was refused whenever the file imported its name
(`use grep_regex::RegexMatcher`), and every type name had to be defined once in the whole project. In a workspace both fail: most
method calls are on types of another crate, and crates each define their own `Builder`, `Config` or `Error`. The refusal had a
reason (a dependency's `Store` must never bind to our own `Store`), so the fix adds evidence instead of dropping the guard. For
Rust files:
- A `use` path is followed to a type. Its first segment must be a workspace crate (its `Cargo.toml` name), or `crate`, `self` or
  `super`. `std`, a dependency and any name the project does not hold stay refused, as before, even when a project type has the
  same name. The type is the one defined in the module the path names (`a::engine::Engine` is `a/src/engine.rs` or
  `a/src/engine/mod.rs`); when that module defines none (it only re-exports, or the path stops at the crate root), the one of that
  name in the crate. Two candidates at either step abstain. A path ending in a type (`use a::Kind::Variant`) abstains.
- A name imported from two different modules in one file (in different scopes) has no single identity and abstains.
- A type name written in a file that defines exactly one type of that name means that type (an item hides a glob import), even when
  other crates define one too; else the old rule holds (one in the whole project). A call's qualifier keeps only its last word
  (`io::Error::new` reaches the parser as `Error`), so for `Type::f()` this file-local step is not used.
- Method tables are keyed by the type definition, not its name: each `impl` block is attached to the type its own file's `use`
  or definitions name, so two crates' `Builder::build` never mix. An `impl` that names its type through a path (`impl X for
  io::Error`) is left out.
- `Builder::new()` on an imported type links to that type's `new` (rule `type_path`) instead of any unique `new` in its crate
  (rule `import`).
- Not covered: `use a::*` (still dropped), crates renamed in `Cargo.toml` (`[lib] name`, `package =`), 2015-style `use engine::X`
  for a local module, closure and pattern bindings, macro bodies, a type reached through a re-export in another crate.

**Rust trait relations (#406, 28 November 2026).** The inheritance walk read `supers` for Python, TypeScript, JavaScript and Java only, and
`impl Trait for T` was dropped, so a default method called on a type that implements the trait was refused. Now:
- `impl Trait for T` and `trait A: B + C` are read as relations between type definitions, each side resolved like any Rust type
  name (through its `use`, else the file's own item, else the one in the project). A trait of `std` or a dependency, a
  path-qualified name and a type behind `Box`, `Arc` or `Rc` (`impl Tr for Box<Foo>`) are not relations.
- A method call looks in the impls of the type itself first, so an override and an inherent method win. Only when they have no
  method of that name does it take the nearest traits the type implements (then their supertraits, at most 8 levels), and only
  when exactly one definition is reached. It also serves `dyn Trait` receivers and `Type::f()` paths.
- Not covered: blanket impls (`impl<T: A> B for T`), a trait method reached through a generic parameter (`fn f<M: Matcher>(m: M)`),
  associated types, impls produced by macros.

**The unresolved report (#406, 28 November 2026).** `code-unresolved` lists at most five definitions that share a call's name, and they came in file-path
order, so for a common name (`new`, `build`) the right one was often not shown. They are now ordered by proximity before the cap:
a definition in the calling file, then in the imported module (or the imported workspace crate), then in the same Rust crate, then
by the longest shared folder. Resolution is unchanged; it always saw every candidate.

**Python imports and class identity (#411, 28 November 2026).** On pallets/flask a private benchmark against compiler (SCIP) call
edges showed the parser seeing most of its missing calls and declining to link them: `flask.Blueprint(...)` in tests (the package
re-exports `Blueprint` from `.blueprints`; two classes are called `Blueprint`), `app.route(...)` on an `app = flask.Flask(...)`
local, `self.app.run()` on an attribute typed by an annotation. A Python name had to be unique in the whole project to be a
type, which no framework with a `sansio` layer satisfies. The old guard stays; evidence is added in front of it. For Python files:
- **Modules.** A file is the module its folders spell while they hold an `__init__.py`, or sit inside a package that does (an
  implicit namespace package): `src/flask/sansio/app.py` is `flask.sansio.app` under `src`. Folders above that without an
  `__init__.py` are namespace packages too, so `pkg/a.py` is also `pkg.a` from the project root. `.mod`, `..mod` and `.` are
  relative to the importing file. An absolute name means the module of the importing file's own tree when it has one, else the
  one nearest the project root; a tie names nothing. A standard library name (`json`, `typing`) never names a project file.
- **Re-exports.** `from .mod import Name [as Alias]` and `from .mod import *` in a module-level scope (`if TYPE_CHECKING:` and
  `try:` included, functions and classes not) hand a name on, at most 4 hops, like #404. A star import passes the names the
  target's `__all__` lists, or its public names when it has none; an `__all__` built any other way than a list or tuple of
  strings passes nothing. A definition the module holds wins over an import of the same name. Only column-0 functions and classes
  are exports.
- **Calls.** `Name(..)` with `from pkg import Name [as Other]` and `pkg.Name(..)` with `import pkg [as p]` (or `from . import pkg`
  when `pkg` is a submodule) link when exactly one definition is reached; `pkg` must not be rebound by a parameter or an
  assignment in the enclosing function. When the new evidence finds none or several, the old module-name rule decides, as before.
- **Types.** A class name in a file means: the one its import reaches (through re-exports), else the only class the file itself
  defines, else, as before, the only class of that name in the project. `pkg.Name(..)` is a constructor through the module. Method
  tables are keyed by the class definition, so two `Blueprint` classes never mix their methods or their field types, and the
  base-class walk resolves each base the same way. An annotated parameter assigned to `self.x` in `__init__` types
  `self.x.method()`; an unannotated one does not (nothing to follow).
- **Decorators.** A decorated function's span now includes its decorators, as in a compiler's index: `@app.route("/")` is a call
  the decorated function makes, not the code around it. Without this the new links were right but filed under the wrong caller,
  and precision on flask fell to 0.864.
- Not covered: `pkg.sub.f()` (two dots), `__all__` in conditionals, `import a.b` binding `a.b` as a module path, a class alias
  assignment (`Name = Other`), conditional definitions, `setattr`, and a pytest fixture parameter without annotation.

Measured against the same compiler edges (parser mode): flask precision 0.9286 to 0.9618, recall
0.4703 to 0.8173; nest and ripgrep unchanged to the pair.

**Rust test-macro closures and tuple variants (#413, 28 November 2026).** On BurntSushi/ripgrep a private benchmark against
compiler (SCIP) call edges showed the two biggest blocks of missed Rust edges to be calls made inside `rgtest!(name, |dir: Dir,
mut cmd: TestCommand| { .. })` (the grammar leaves a macro's arguments as an unparsed token tree, so those calls had no caller
and `dir` no type) and calls of enum variants (`FlagValue::Value(v)`). Evidence is added in front of the old rules; no guard is
loosened. For Rust files:
- **Test-macro closures.** A `macro_rules!` of the project whose every rule is `($name:ident, $f:expr) => { .. fn $name .. $f ..
  }` (`tt` also counts for `$f`) is a closure-to-function macro; an invocation `m!(name, |..| body)` of it, with exactly those
  two arguments, defines the function `name` at the name token and spans the invocation, as a compiler's index does. The
  function is a test when the macro's output carries `#[test]`. Its body is parsed as Rust: the file is copied with each such
  invocation's `!` blanked (same length, so every position holds) and parsed again, and the call must come back as `(identifier,
  closure)` without a syntax error, else its rewrite is undone; a rewrite that adds a syntax error to a file that parsed cleanly
  is dropped whole. Calls in the body then resolve by the existing rules, with a caller. A macro the project does not define
  (`rstest`, a dependency's), one defined twice in different shapes, one whose rules do not all define the function, an
  invocation with another argument shape and any macro other than `(..)` abstain: no function, no caller, the old macro-argument
  links stay as they were. No allow-list was needed: ripgrep's `rgtest!` is a `macro_rules!`.
- **Closure parameters.** A closure parameter with a written type (`|dir: Dir|`) types its receiver, in any closure; an untyped
  or destructured one still gives up. This changed one old expectation (`let f = |s: Other| s.save()` now links to `Other::save`).
- **Tuple variants.** `enum Error { Io(io::Error), .. }` gives each tuple variant a symbol (kind type), owned by its enum, and
  `Error::Io(e)` links to it with the existing type rules (`use` path, workspace crate, `type_path`): a dependency's or `std`'s
  type of the same name does not bind, two enums of one name abstain. Variants are kept out of every by-name lookup, so a variant
  named `Error` never makes the struct `Error` ambiguous. Unit and struct-like variants are not called, so they get no symbol. A
  tuple struct was already a symbol, and `W(1)` already linked.
- Not covered: a variant used bare through `use Kind::*`, `Self::Variant(x)`, a variant in a pattern (`Kind::Regex(_) => ..`;
  the benchmark counts a pattern as a call, a call graph should not), a fully written path (`other::Kind::V(x)` keeps only its
  last word, as for methods), method calls inside other macros' bodies (`eqnice!(expected, cmd.stdout())`), brace or bracket
  invocations (`m! { .. }`), and macro scoping (a macro name is global to the project, `#[macro_use]` order is not modelled).

Measured against the same compiler edges (parser mode, ripgrep 3e85c6c): precision 0.8433 to 0.8716, recall 0.5830 to 0.7661,
F1 0.6894 to 0.8155 (recall 0.7450 from test-macro closures alone, the rest from variants); flask and nest are unchanged to the pair.

## 13. Language-native impact tools evaluation (26 November 2026, #147)

**Decision: SKIP all bespoke external impact/bug-targeting adapters; KEEP Footnote's existing two-tier stack** (`tree-sitter` zero-build default + opt-in `rust-analyzer scip` / `scip-python` / `scip-typescript` + `FOOTNOTE_CODE_SCIP=<file>` overlay for `scip-java`), with **zero** new external-adapter follow-up issues filed under `#5` ([`docs/adr/0011-language-native-impact-tools.md`](adr/0011-language-native-impact-tools.md)).

Measured head-to-head on 26 November 2026 against mutation-broken tests, compiler/bytecode oracles, and `11` historical commits on Windows 11 (`footnote 0.12.0` release binary, warm `code-impact` **`10.2–11.6 ms`** p50 across all 4 languages, `--diff` **`96.4–132.9 ms`** p50):

| Language | Evaluated corpus & targets | Footnote `base_ts` / SCIP F1 | Language-native oracle(s) | Decision |
|---|---|---|---|---|
| **Rust** | `johanproust/footnote` (`8` targets across `crates/core` & `crates/code`) | Caller `0.776` sym / `0.828` file vs RA; `5/5` inline unit test files (`ra callers+tests`) vs `0/5` (`.tests`) | `cargo check --tests` (`0.526` F1; 1-hop, stops at upstream `crates/core` error); `rg` (`0.250` F1 root); `cargo-nextest` / `cargo-mutants` / LSP surveyed | **Keep** two-tier; **Skip** `cargo check` / `nextest` / `mutants` / LSP daemon |
| **Python** | `py-scripts` (`24` unit tests) & `py-multi` (`6` tests + dict dispatch) | `1.000` (`py-scripts`) / `0.923` (`py-multi`) in both `base_ts` and `scip-python` | `ast` import closure (`1.000` file-level); `sys.settrace` (`1.000` at **`25.6 s`** trace vs `0.19 s` suite = `136×`); `pytest-testmon` / `pyright` / `ruff` / `tach` surveyed | **Keep** `base_ts` + `scip-python` (with Windows shims); **Skip** tracing & separate linters |
| **TS / JS** | `js-launcher` (`15` test files, `68` tests) & `ts-multi` (`3` test files, barrels) | `code-impact` `.tests`: `0.000` (`js-launcher`) / `0.727` (`ts-multi`); **DB `refs` incl. `caller_id IS NULL`: `1.000` (`base_ts` & SCIP) / `0.923` (SCIP)** | `TS 6.0.3` Compiler API `findReferences` (`1.000` / `0.833`, misses barrel `src/index.ts`); ESM closure (`1.000` / `0.933`); `vitest` / `jest` / `knip` / `ts-morph` surveyed | **Keep** `base_ts` + `scip-typescript`; **Skip** TS API / runner-specific adapters |
| **Java** | `java-repo` (`6` targets, `4` test classes) + `C3` large-repo `javac` receipt | `0.800` test / `0.776` caller (`11.4 ms` q, zero JDK/classpath); `C3` `1.00 P / 0.70–0.85 R` | `javac 21` Tree API + CHA (`1.000`); `javap -c` CHA (`0.923`, requires `.class`); `scip-java` POSIX shell script non-runnable in Win PS; `jdtls` surveyed | **Keep** `base_ts` + `FOOTNOTE_CODE_SCIP`; **Skip** `javac` / `javap` / `jdtls` adapters |

Two purely internal SQLite query-layer causes inside [`crates/code/src/lib.rs`](../crates/code/src/lib.rs) — not missing external tools — explain the largest JS/TS and Rust `.tests` misses: `impact()` and `impact_from_diff()` (`crates/code/src/lib.rs:1001,1504`) `INNER JOIN` on `r.caller_id`, dropping `654 / 2,733` (`scip-typescript`) top-level anonymous JS/TS `test()` callback refs (recovering `js-launcher` `0.000 -> 1.000`, `ts-multi` `0.727 -> 0.923`, and historical JS commits `0/3 -> 3/3`), while `is_test_caller` (`crates/code/src/lib.rs:973-979`) omits Rust `#[test]` functions inside `src/*.rs` `mod tests` whose names lack a `test_` prefix (`0/5` -> `5/5`).

## 14. The impact radius of an edit, before it lands (28 November 2026, #417)

Before an agent's edit tool runs, the `PreToolUse` hook finds which definitions the edit touches and how far a change to each
one spreads, and says so in one line per definition:

```text
Impact of editing parse_args (src/cli.rs): 14 callers in 6 files, depth 3, 3 tests reach it, public: radius high
Impact of editing lonely (src/lib.rs): no callers, no tests reach it: radius low
```

- **Where the edit is.** `Edit` and `MultiEdit`: where each `old_string` sits in the current file, narrowed to the lines that
  `old_string` → `new_string` changes, so context lines an agent adds for uniqueness do not pull in a neighbour. `Write`: a line
  diff of the new content against the current file; a new file reports nothing. Antigravity `edit_file` (`Target`,
  `Replacement`) and `write_file` (`Content`; `Append` reports nothing), and Codex `apply_patch` (each `*** Update File:` hunk's
  context and `-` lines are the old text). The changed lines map to the tightest enclosing definition, the same rule as
  `impact --diff`.
- **What is counted** (`crates/code/src/radius.rs`, `edit_impact`): the existing caller walk to depth 3, per definition:
  distinct callers (tests included), their distinct files, the deepest level reached, the callers that are tests, and whether the
  definition is public (Rust `pub`, not `pub(crate)`; TypeScript and JavaScript `export`; Python no leading `_`; Go a capital
  letter; Java, Kotlin and C# `public`). The walk stops at 200 callers and shows `200+`.
- **The radius rule.** Tests are coverage, not spread, so the rule reads production callers (callers that are not tests):
  1. **high** with 20 or more production callers, or production callers in 8 or more files;
  2. otherwise **medium** with 5 or more, or in 3 or more files, or a production caller 3 levels up;
  3. otherwise **low**;
  4. then one level up (never past high) when there is a production caller and either no test reaches the definition, or it
     is public and its production callers span 2 or more files. A definition only tests call stays low; a walk cut at 200
     callers is high.
- **Budget and repeats.** At most 3 lines per edit (highest radius first, at most 8 definitions walked), in the `CodeDependents`
  section of the shared turn budget. A line already shown in the session is not shown again unless its summary changed (a
  16-hex hash per line in the session file, reset at `SessionStart`). When the edit maps to no definition, the file is not in
  the graph, or the file changed since indexing (its line numbers cannot be trusted), the file-level dependents line stays.
- **Same answer on demand.** `footnote code-impact <name>` (and `footnote_code(op="impact")`) adds `radius`: the same summary and
  line for every definition of that name.
- **Cost.** Measured on this repository (240 files, 7,770 symbols, 27,015 references, `rust-analyzer scip` graph) on Windows 11,
  release builds of `main` and this change, idle machine (about 7-11% CPU): one `Edit` event per sampled Rust function, a
  fresh session per run, the two binaries interleaved, 7 runs each, per-edit medians compared. 50 random functions:
  `PreToolUse` p50 15.0 -> 16.4 ms, added p50 1.5 ms and p95 2.7 ms. The 20 most-referenced functions (walks reaching the
  200-caller cap): added p50 3.0 ms, p95 4.5 ms, max 4.6 ms. Lines are counted from the previous match, so a `replace_all`
  stays linear in the file size; the line diff is a Myers diff bounded at 256 edit steps, past which the whole differing
  middle counts as changed.

## 15. Staying current without a re-index (29 November 2026, #416, #415)

Before this change a graph was only as fresh as the last `footnote code-index`: answers flagged files of the answer that had
changed (`stale`), and nothing else. The design in section 5 asked for CodeGraph's three layers. Built:

1. **Incremental sync** (`footnote_code::sync`, `crates/code/src/sync.rs`, CLI `footnote code-sync`). The parser's per-file
   facts (definitions, calls, imports, fields) are kept in a store beside the graph (`<graph>.facts`, SQLite, keyed by path,
   SHA-256 and the closure-macro set), backed by a shared content-addressed L2 cache beside all graphs in the state
   directory (`shared.facts-cache`, SQLite, keyed by `(lang, sha, fp)` plus Rust macro sets with LRU eviction and
   `FACTS_VERSION` invalidation; COBOL is excluded because extraction reads path metadata; set `FOOTNOTE_CODE_NO_GLOBAL_CACHE=1`
   to opt out). A sync re-reads only the files whose content changed, rebuilds the links of the whole
   project from the stored facts with the same resolver a fresh build uses, and writes the graph to a temporary file that is
   renamed into place, so a reader never sees half a graph. Re-resolving every link from facts is what makes renames, deletes,
   moves and added files exact: a call in an untouched file that now finds (or loses) its target is linked again with no
   dependency tracking to get wrong. Builds and syncs of one graph are serialised by `<graph>.lock`.
2. **Compiler graphs.** Unchanged compiler-indexed files keep their compiler rows. An edited file is re-parsed and graded as
   parser rows (`resolved`), recorded in the graph (`docs` table: `compiler`, `parser`, `reparsed`) until the next precise
   build; answers carry `reparsed`, `reparsed_files` and `precise_at`. What only the compiler defines in an edited file
   (constants, enum variants, fields) is carried over, moved by the line shift of the nearest definition both sides know,
   and dropped when its name is no longer on that line. A compiler definition that the edit removed makes the unchanged files
   that use it re-parsed too, so no link points at a symbol that is gone.
3. **Full builds, never inside a query.** A parser graph never needs one: any change set is patched (it re-reads only what
   changed). A compiler graph whose patch would re-parse more than a quarter of the files (and at least 50: `LARGE_SHARE`,
   `LARGE_MIN`), or a graph from before change tracking, needs a full build of its own kind: the precise pass again for a
   compiler graph, the parser for a parser graph. A query never runs it (that can take minutes): `try_sync` answers
   `NEEDS_FULL`, the query starts the detached `code-sync` and answers from the graph it has, saying it is out of date. A
   compiler build whose parser pass failed leaves an untracked graph; syncs then back off for an hour (`PARSER_RETRY_SECS`)
   instead of rebuilding after every edit, and answers say why. A sync that does not end leaves the old graph in place. A
   changed input (manifest, `tsconfig.json`, ignore file) is read again and every link re-resolved, like any sync.
   - The stored compiler documents carry their own version (`COMPILER_VERSION`), apart from the parser facts' (which change
     with every release): a new release re-reads the facts once but keeps compiler rows. A compiler file whose document is
     missing anyway counts all its old definitions as gone, so the files that use them are re-parsed.
   - The facts store is a cache: one that is corrupt, foreign or of an older shape is deleted and made again.
   - A sync inside a query never parses the whole project: when more than 32 files have no stored facts (after a release
     resets them, or a lost store) it answers `NEEDS_FULL` without parsing, and the background sync does the work (#420).
   - Files are read only when they are regular files reached through no link (a link to `/dev/zero` or a FIFO reads as
     deleted) and at most 16 MiB. Temporary files of a killed build older than an hour are swept by the next build or sync.
4. **Agent edits.** The `PostToolUse` / `PostToolUseFailure` hook, for edit tools on a tracked source file and for non-read-only
   shell commands, clears `<graph>.fresh` and starts a detached `footnote code-sync --queued`; a sync already waiting
   for the same graph makes it return at once. Strictly read-only shell commands (`ls`, `cat`, `rg`, `git status`/`diff`,
   read-only `footnote run -- ...` pipelines) skip `forget_check` and spawning altogether so `<graph>.fresh` stays warm,
   and bursts of mutating shell commands within 3 s (`sync-debounce`) clear `<graph>.fresh` while debouncing redundant
   spawns so queries still re-check disk cleanly. A one-file sync costs 0.4 s on Footnote and 1.4 s on nest, above the
   150 ms a hook may take, so the agent never waits for it.
5. **Query-time reconcile.** Before `footnote code`, `code-impact`, `code-map`, `code-unresolved` and the MCP code tool
   answer, the graph's stored size and modification time of every file (and of every folder, for new files) are compared with
   the disk, with a content hash only where they moved or are within three seconds of the stamp (git's "racy" rule). Up to 32
   changed files are synced inside the query; more go to a background sync; a running sync is waited for up to two seconds. A
   new file counts only when a build would list it (`git ls-files -co --exclude-standard`, or outside git the `.ignore` and
   `.gitignore` files the build's walker reads, above the project too), so generated files never show as added. A clean check is reused for 1.5 s in a process and 5 s across processes
   (`<graph>.fresh`); the edit hook deletes that file, which also ends every process's cached answer. This
   also catches edits made while Footnote was not running. `FOOTNOTE_CODE_AUTOSYNC=0` turns layers 4 and 5 off.
   The query only ever tries the graph's lock, so a query without autosync never waits for it, and one with autosync
   returns within the two seconds even while a long build holds it (`a_query_never_waits_long_for_a_held_lock`), and at
   once when the graph predates change tracking: only a full build can be holding it then.
6. **Out-of-date answers (#415).** Every answer's `graph` block carries `indexed_at`, and, while anything is still not
   synced (failed, skipped, in progress), `out_of_date` with the counts of edited, added and missing files, up to five paths
   of each, `updating`, and a note telling the agent to read those files directly. The per-answer `stale` list is unchanged.
7. **Two-speed `code-index`.** Default `footnote code-index` builds or patches the fast parser graph (`index_fast`) first
   and reports `precise_upgrade: "background"` when a compiler indexer (`scip-python`, `scip-typescript`, `rust-analyzer`)
   is on `PATH`, then spawns a detached `footnote code-index --precise-upgrade` process (`spawn_background` with
   `bInheritHandles=FALSE` on Windows). That pass runs SCIP (`precise`) without holding `<graph>.lock`, acquires the lock
   only for the brief merge/swap, keeps any file whose content hash changed mid-pass as `reparsed` so concurrent edits are
   never reverted, and returns warm `compiler` graphs immediately when already current (`--deep` keeps synchronous compiler
   indexing).

The minutes-long first queries of #421 came from elsewhere: `footnote code` adds Memory and Library passages that name the
symbol (`find::related`), and a Library corpus without its derived lexical index built it inside that search, behind a
blocking per-corpus lock. A docs crawl left every new corpus's index at the `.part` name (#422), so the first code query
after a 360-corpus crawl built 357 indexes in about three minutes, and a second query waited for them. Since then those
passages search only indexes that are current and free (`lexical::ready_only`, FTS5 otherwise), and the crawl moves the
index with its database.

Deviation from section 5: no OS file watcher. The hook covers agent edits within two seconds, and the reconcile covers every
other edit at the next query for about 9 ms; a watcher would add a dependency and a resident process per project for no
answer that these two miss. It stays a possible follow-up for editors that query the graph without going through Footnote.

Parity (the seven-change protocol, `crates/code/tests/sync.rs`, Rust, TypeScript and Python fixtures): after a body edit
that adds a call, a signature change, a rename across files, a deleted file, an added file, a moved file and edits made while
Footnote was stopped, the synced graph equals a fresh parser build row for row (files, symbols, links, guesses, unresolved
calls, outside packages; 0 missing, 0 extra). The same holds on Footnote itself (240 files) and on nest (2,388 files) after
one-file edits and after one combined rename, add, delete and move.

Measured on Windows 11, release build, warm cache:

| | Footnote (240 files) | nest (2,388 files) |
|---|---|---|
| Full parser build | 2.6–3.5 s | 4.3–4.5 s |
| One-file sync, parser graph | 0.36–0.54 s | 1.39–1.62 s |
| One-file sync, compiler graph | 0.39–0.44 s | n/a |
| Freshness check (no change) | 2.6 ms | 8.9 ms |
| `footnote code` end to end, unchanged project | | 12.7 → 13.2 ms median (+3.6%) |

### C (#297, 30 November 2026)

`tree-sitter-c` 0.24.2 (exact pin, MIT, grammar about 0.66 MB; the release binary grew by 0.63 MiB). `.c` and `.h` files are read;
the C parser skips `.h` files beside C++ sources. The grammar's tags query tags
prototypes and has no calls, so `crates/code/src/ts/c.rs` walks the tree instead:

- **Definitions:** every `function_definition`, also with a macro in the head (`int ZEXPORT f(..)`), a name in parentheses
  (`LUA_API int (lua_gettop) (..)`) or a body the grammar left as an ERROR (the function then runs to the brace that closes it,
  and `if`, `else` and the like are never names); function-like macros (a definition of last resort: a function of the same
  name wins); struct members that hold a function pointer, written `int (*read)(..)` or typed by a typedef of a function pointer
  (known only once every file has been read); structs, unions, enums and typedefs.
- **Calls:** `f(..)` and `a->f(..)`. A name the function declares itself (parameter, local, function pointer variable) is not a
  call to a project function. A prototype is a reference from its file to the function it declares, as a compiler's index
  records it.
- **Links:** a bare call goes to the definition in its own file (two of one name there are `#if` variants: no link), else the one
  in a header the file includes (an include names the file beside the includer, else the files whose path ends with it), else the
  one external (non-`static`) definition in the project, narrowed by argument count. `a->f(..)` goes to the function pointer member
  `f` when the project has one member of that name; with several, no link. A function-like macro is linked only when no function
  has the name and its header is included.

Measured against `scip-clang` keys of the lab (strict precision / recall, lab receipt `CODE-C-RECEIPT-2026-11-30`): `lua` 0.97 /
0.98 and `zlib` 0.89 / 0.89 (the two projects the parser was tuned on), `curl` 8.23.0 0.97 / 0.84 (held out, graded once). Prototypes
as references from the header were worth +0.07 recall on `lua` and +0.23 on `zlib`; reading functions inside an ERROR was worth
+0.05 recall on `zlib` (nothing on `lua`) and cost 0.06 precision there, because the key's own parser cannot see those functions and gives their calls to
the file. Tried and dropped: calls spelled in a `#define` body (+0 recall, -0.02 precision on `lua`).

### C++ (#298, #386, 16 December 2026)

The engine loads the ABI-checked `lang-cpp` grammar from its state folder. The default executable contains the
tree walk and linker. A missing grammar leaves C++ files out of the graph. The parser cache distinguishes C and
C++ interpretations of the same `.h` file, including shared headers in a separate include directory.

The linker follows includes, namespace imports, aliases and receiver types. It matches declarations to bodies by
signature and narrows overloads by arity and receiver constness. For dependent calls it records the visible template
overload set before substitution. Those references can include overloads that a particular instantiation would discard.
The parser also follows visible macro wrappers that assign to a temporary with a unique assignment operator.
It does not run a preprocessor or instantiate templates.

To exercise the C++ tests without installing the plugin, set `FOOTNOTE_LANG_CPP_PATH` to the standalone library
built from `crates/lang-cpp/Cargo.toml`, then run `cargo test -p footnote-code`. Only tests use this override.

### COBOL (#289, 1 December 2026)

No grammar: `crates/code/src/ts/cobol.rs` is a line scanner, so the language adds no binary weight (the release binary grew by 40,448
bytes). The one tree-sitter COBOL grammar the language study tried costs about 13 MB and still leaves error nodes on real programs. It
reads `.cbl`, `.cob`, `.cobol`, `.cpy` and `.copy` files, in either case.

- **Format:** fixed (columns 1-6 and 73 on dropped; column 7 is the indicator: `*` and `/` comment, `D` debug line, `-` continuation of a
  literal; names start in area A) and free (`>>SOURCE FORMAT IS FREE`, or taken from the layout when a file has no directive; a label
  is then a one-word sentence). `*>` comments are dropped in both. `EXEC .. END-EXEC` blocks are skipped, never parsed, except
  `EXEC SQL INCLUDE name END-EXEC`, which reads as `COPY name`.
- **Definitions:** each `PROGRAM-ID`, and each section and paragraph of its procedure division, as flat spans (a label runs to the
  next one, as a cross-reference listing gives them), so a call has the paragraph that holds it as its caller and a statement before
  the first paragraph has the program. A copybook that opens with a paragraph name (procedure division text) is read the same way.
  A `.cpy` or `.copy` file (or any COBOL file that defines no program) also defines one `type` named by its file stem (`CVACT01Y`,
  signature `COPYBOOK CVACT01Y`), the target of a `COPY`; a file that defines a program is reached through its first program.
- **Calls:** `PERFORM name`, `GO TO a b c [DEPENDING ON x]` and `CALL 'literal'`. A label is linked within its own program (names are
  not case sensitive; a name defined twice there is not linked); a `CALL` literal links to the one program of that name in the
  project, and a literal with no program in the sources is listed by `footnote code-unresolved`. Not linked: the end of
  `PERFORM a THRU b` (the key records it as a reference, not a call), `CALL identifier`, `ALTER .. PROCEED TO`, and `EXEC CICS`
  and data items (separate stories).
- **Copybooks (#290):** `COPY name [OF|IN library] [SUPPRESS] [REPLACING ..]` (name a word or a literal; the words of a `REPLACING`
  text are skipped) and `EXEC SQL INCLUDE name END-EXEC` are calls with the qualifier `COPY`, from the paragraph or program that
  holds them (a nested `COPY` in a copybook comes from the copybook) to the copybook's definition, rule `copybook`. So the existing
  tools answer "who includes this copybook": `footnote code CVACT01Y` lists the including programs as callers, and
  `file_dependents` lists their files. The name is matched to the file stem, case-insensitively, on the project's COBOL files
  (`.cbl .cob .cobol .cpy .copy`); a library (`OF lib`) picks the file in a folder of that name. When several files share the stem
  and the library does not tell, the `.cpy` or `.copy` ones win, and when that leaves more than one nothing is linked. A name with
  no file (`SQLCA`, `DFHAID`, a generated map) or with several is listed by `footnote code-unresolved`, with the candidates; a
  file that copies itself is not linked to itself. Files with no extension are not indexed, so a copybook with none is unresolved.

Measured against the lab's GnuCOBOL cross-reference keys (strict precision / recall, lab receipt `CODE-COBOL-RECEIPT-2026-12-01`):
`CardDemo` 0.98 / 0.94 and `CICS GenApp` 1.00 / 0.91 (the two projects the scanner was tuned on; two fixes came from them: the scope
terminator list is exact, so a paragraph named `END-PROGRAM` is a definition, and a `GO TO` takes a further name only while every name
before it is a label), `cobol-programming-course` 1.00 / 1.00 (held out, graded once, on the code before the second fix; not
re-run; the key has 38 edges). Most of the misses and wrong edges are the key's: names cut at 28 to 31 characters, the first spelling of a name,
the compiler label `L$0`, `CALL` sites listed for some calls only.

Copybook links (#290, lab receipt `CODE-COBOL-COPY-RECEIPT-2026-12-01`): no answer key holds them, so the reference is the GnuCOBOL
preprocessor (`cobc -E`, its `#line` directives; `EXEC SQL INCLUDE` rewritten to `COPY` by a regex first). On the unique (including
file, copybook file) pairs, `CardDemo` 248 of 248 and `CICS GenApp` 35 of 35 right, with no extra pair (precision 1.00, recall 1.00;
rule: 0.95 / 0.90); their 71 and 13 statements of names with no file (`SQLCA`, `DFHAID`, MQ copybooks, generated maps) are all in the
unresolved report. The held-out `cobol-programming-course` has no `COPY`, so its figure says nothing. The call-edge figures above are
unchanged. Binary growth 12,800 bytes.
