# Documentation map

The product README is [../README.md](../README.md) and the cross-platform Linux/Windows setup & LLM testing guide is [../HOW-TO.md](../HOW-TO.md). This folder holds architecture, operations, roadmap, and design documents for Footnote.

## Current

| Document | What it is |
|---|---|
| [`../BENCHMARKS.md`](../BENCHMARKS.md) | Public benchmark scorecard: retrieval, memory, code graph, lean compaction, and runtime latency |
| [`../bench/README.md`](../bench/README.md) | The benchmark protocol: datasets, splits, receipts, determinism, decision rules |
| [`../bench/DECISION.md`](../bench/DECISION.md) | Decision rules written before the results, and every outcome: models, fusion, chunking, rerank, storage engine |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | Engine schema, layers, and safety boundaries |
| [`OPERATIONS.md`](OPERATIONS.md) | Limits, privacy, recovery, and the audit log |
| [`wiki/`](wiki/README.md) | The user wiki's source: published to the project wiki with each release |
| [`DEFINITION-OF-DONE.md`](DEFINITION-OF-DONE.md) | Completion checklist for MRs and stories |
| [`ISSUE-RULES.md`](ISSUE-RULES.md) | Issue structure, label taxonomy, Epic nesting, and AI ownership tracking |
| [`RUST-RULES.md`](RUST-RULES.md) | Rust API, error handling, store discipline, and performance rules |
| [`SKILLS-CURATION.md`](SKILLS-CURATION.md) | Curated Agent Skills entry rules, security review checklist, catalog index, and install paths |
| [`MODELS.md`](MODELS.md) | Model selection matrix (`licence × hardware × language`) and setup playbook |
| [`security/AUDIT-2026-11-18.md`](security/AUDIT-2026-11-18.md) | Internal security audit findings and fixes |

## Design & Architecture

| Document | Topic |
|---|---|
| [`AGENT-MEMORY-DESIGN.md`](AGENT-MEMORY-DESIGN.md) | Agent memory design and hook protocol |
| [`HOOK-MCP-BUDGET.md`](HOOK-MCP-BUDGET.md) | Unified hook + MCP turn budget allocator, push-or-pull thresholds, and shared shown-log (`#60`, `#242`) |
| [`PROSE-LINT-HOOK.md`](PROSE-LINT-HOOK.md) | Opt-in ambient `footnote prose-lint` PostToolUse hook for edited Markdown docs (`#986`) |
| [`CODE-GRAPH-DESIGN.md`](CODE-GRAPH-DESIGN.md) | Code graph design, two-tier indexing, and architecture map |
| [`FEDERATION-DESIGN.md`](FEDERATION-DESIGN.md) | Federated multi-index enterprise design |
| [`INSTALLER-COMPONENT-SIZES.md`](INSTALLER-COMPONENT-SIZES.md) | Windows/Linux installer component size measurements (`#387`, `#458`) |
| [`adr/`](adr/) | Architecture Decision Records (including [`0006`](adr/0006-cross-encoder-reranker.md) reranker, [`0007`](adr/0007-pure-rust-bert-and-model2vec.md) pure-Rust BERT / Model2Vec, [`0008`](adr/0008-docs-embedding-model.md) docs embedding models, [`0017`](adr/0017-light-first-install-and-side-downloads.md) light first install and side downloads, and [`0018`](adr/0018-onnx-runtime-dynamic-plugin.md) ONNX Runtime dynamic plugin) |
