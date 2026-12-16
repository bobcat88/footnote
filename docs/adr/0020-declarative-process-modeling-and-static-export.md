# ADR 0020: Declarative process and interaction modeling with static presentation export

Accepted 16 December 2026. Issue `#53`.

**User gain:** Footnote keeps its CLI binary small and its CodeMap focused on compiler-truth code structure, while defining a lightweight optional TOML-plus-anchor path if workflow diagrams ever need automated code-drift checks or zero-Node static export.

---

## Context

Footnote already builds and renders a **bottom-up, compiler-truth code graph**:

- **Engine (`footnote-code`):** `footnote code-map` ([`crates/code/src/lib.rs`](../../crates/code/src/lib.rs), [`docs/CODE-GRAPH-DESIGN.md`](../CODE-GRAPH-DESIGN.md) section 11) aggregates SCIP and tree-sitter definitions/references into folder-depth blocks, cross-block call links, and external package nodes. `footnote code-impact` ([`crates/code/src/radius.rs`](../../crates/code/src/radius.rs)) walks transitive callers to compute blast radius.
- **Launcher (`apps/launcher`):** The CodeMap view ([`apps/launcher/src/CodeMap.jsx`](../../apps/launcher/src/CodeMap.jsx)) lays out those blocks and files left-to-right via `elkjs` (`0.12.2`) with HTML-in-`foreignObject` cards, and offers an opt-in **Constellation** whole-graph view ([`apps/launcher/src/codeMap/coolView.js`](../../apps/launcher/src/codeMap/coolView.js)) using a deterministic FNV-1a-seeded radial + force-relaxed layout.

Bottom-up code graphs answer *what calls what* in source files. They do not model **top-down human, agent, or system processes**: actor swimlanes, approval gates, asynchronous queues, cross-service interactions, or step-by-step narrative decks explaining *how a workflow operates*. Today, hand-authored architecture diagrams live as static files under `docs/architecture/` ([`footnote.c4`](../architecture/footnote.c4), [`footnote-overview.drawio`](../architecture/footnote-overview.drawio)) with no automated link to the code graph.

Issue `#53` evaluates whether Footnote Code or the Launcher should add declarative process and interaction modeling with static HTML/SVG presentation export (suitable for GitHub Pages or GitLab Pages), and how such models should bind to the code graph.

---

## Evaluation of declarative syntax options

Any process-modeling format in Footnote must be human-editable in Git, diff-friendly in merge requests, parseable without an LLM or heavy runtime, and able to carry optional code-anchor metadata.

| Option | Strengths | Weaknesses for Footnote | Verdict |
|---|---|---|---|
| **Mermaid** (`flowchart` / `sequenceDiagram`) | Ubiquitous in Markdown, GitLab, and GitHub; terse for quick sketches | No native typed fields for actor contracts, slide sequences, or code-graph anchors without non-standard comment pragmas; rendering requires `mermaid.js` + browser/DOM | **Reject as primary source** (fine as an export target) |
| **D2-style custom DSL** (`a -> b`, nested blocks) | Clean, readable syntax for hierarchies and flows | Requires writing and maintaining a custom lexer/parser in Rust, inventing syntax for deck slides and code anchors, and supporting a non-standard DSL | **Reject** |
| **YAML** | Concise key-value syntax | No YAML parser in [`Cargo.toml`](../../Cargo.toml); implicit typing and indentation edge cases add parser complexity for no gain over TOML | **Reject** |
| **Small TOML manifest** (`*.process.toml`) | Typed `[[actors]]`, `[[steps]]`, `[[edges]]`, and `[[slides]]` tables; native string arrays for optional `anchors = [...]`; clean diffs; standard Rust tooling (`serde` + `toml`) | Slightly more verbose than Mermaid/D2 for ad-hoc 5-node sketches | **Preferred** if/when implemented |

A small TOML manifest separates **structure** (`actors`, `steps`, `edges`), **narrative** (`slides` selecting active steps/edges and captions), and **code bindings** (`anchors`) cleanly without inventing a custom parser.

---

## Pure-Rust static layout and HTML/SVG export options

A static presentation export for GitHub Pages / GitLab Pages must work in CI and offline CLI environments without Node.js, a headless browser, or external diagram binaries ([ADR 0001](0001-repository-structure.md), [ADR 0017](0017-light-first-install-and-side-downloads.md)).

| Layout / export approach | Runtime dependencies | Determinism & diffability | Fit with Footnote |
|---|---|---|---|
| **Bundle or shell out to `elkjs` / Mermaid** | Requires Node.js or headless browser in CLI/CI | High layout quality, but heavy non-Rust runtime | **Reject for CLI:** `elkjs` stays confined to the Tauri WebView in [`CodeMap.jsx`](../../apps/launcher/src/CodeMap.jsx) |
| **Shell out to Graphviz (`dot`) / D2 CLI** | External native binary per OS | Varies across OS/package versions | **Reject:** breaks single-binary offline guarantee |
| **Pure-Rust deterministic layered/swimlane SVG + self-contained HTML** | Zero external runtime | 100% deterministic coordinates and SVG output | **Preferred** if static export is built |

If static export is added later, a small pure-Rust Sugiyama-style layered layout (topological rank assignment, barycenter crossing reduction, orthogonal/cubic SVG paths, swimlane columns/rows by `actor`) paired with a single-file HTML bundle (inline `<svg>`, CSS tokens, and ~40 lines of vanilla JS for `←`/`→` slide stepping, `prefers-reduced-motion` compliance, and step-focus highlighting) avoids Node/browser dependencies completely. The Launcher's [`coolView.js`](../../apps/launcher/src/codeMap/coolView.js) already demonstrates that deterministic, zero-dependency layout functions are straightforward to unit-test without a DOM.

---

## Optional Code Graph binding semantics

Top-down process steps often correspond to real files or symbols, but conceptual or external steps (e.g., "User approves invoice", "Stripe webhook") have no local code symbol. Bindings must therefore be **optional and advisory**:

1. **Reuse `#661` stale-anchor mechanics:** Rather than building a second staleness engine, a process manifest check can reuse `sweep_stale_anchors` primitives in [`crates/memory/src/sweep.rs`](../../crates/memory/src/sweep.rs) (`RepoAnchorContext`, `AnchorKind::Path`, `AnchorKind::Symbol`, and `StaleAnchor { anchor, kind, reason, suggestions }`).
2. **Drift surfacing:** When a process step declares `anchors = ["crates/code/src/radius.rs", "impact_radius"]` and the underlying file is moved or symbol renamed, the check reports `missing_path` or `missing_symbol` alongside ranked rename suggestions from the local `footnote-code` index.
3. **Graceful degradation:** If no Code Graph index is built for the repository (`SkippedNoGraph`), layout/validation of the process manifest still succeeds without failing diagram generation.

---

## Decision

1. **Do not build a declarative process-modeling engine, interactive diagram editor, or static HTML/SVG deck exporter into `footnote` or `apps/launcher` at this time.**
   - Keep `footnote-code` and Launcher `CodeMap` / `Constellation` focused on bottom-up compiler and tree-sitter truth (`code-map`, `code-impact`), avoiding scope creep into a general-purpose diagramming or presentation tool (consistent with [ADR 0017](0017-light-first-install-and-side-downloads.md) footprint discipline and [ADR 0019](0019-spec-first-code-graph-planning.md) evidence-before-complexity discipline).
   - Continue authoring static architecture diagrams externally in [`docs/architecture/`](../architecture/) or Markdown Mermaid blocks as needed.
2. **Adopt the "tiny optional TOML manifest + `#661` anchor-drift check" design as the standing blueprint** if process-to-code verification is later prioritized:
   - Authoring stays external (plain `*.process.toml` files in a repo),
   - Drift checking reuses [`crates/memory/src/sweep.rs`](../../crates/memory/src/sweep.rs) anchor resolution, and
   - Static HTML/SVG presentation export—if ever added—must use a pure-Rust deterministic layout with zero Node/browser runtime dependency.

### Trigger conditions to revisit

Reopen this decision when **any** of the following concrete triggers occurs:

1. **Documented workflow-to-code drift:** At least 2–3 concrete incidents (or an enterprise conformity requirement such as EU AI Act Art. 11 / DORA technical documentation) where top-down process docs silently diverged from refactored code and `#661` memory anchors alone were insufficient because teams needed step-by-step flow diagrams checked in CI.
2. **Zero-Node static deck demand in CI:** A concrete requirement to publish interactive, anchor-verified process decks from `footnote` CLI to GitHub Pages / GitLab Pages without Node.js, Graphviz, or a headless browser.
3. **Launcher CodeMap UX pull:** Users of Launcher's `CodeMap` / `Constellation` explicitly request overlaying curated human workflow narratives onto bottom-up code blocks.
