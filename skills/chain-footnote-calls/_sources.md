---
skill_hash: 95704ffad22a97c8
reviewed: 2026-12-01
---
# chain-footnote-calls: sources

Maintainer file, not synced to agents.

Status: sourced-baseline (no measured win yet). The A/B against a Footnote-only baseline is tracked in #374. Until it records a win, this skill is not enabled by default.

| Claim | Source |
|---|---|
| Footnote CLI JSON shapes for `code`, `code-impact`, `find`, `get` | Checked against the installed binary on 2026-12-01 (`footnote code-impact --diff`, `footnote code-impact NAME`) |
| Chaining scripts are not filtered by the Lean hook (`--rewrite` exits 1) | #371 context, checked 2026-11-30 |
| Prompt-cache reads dominate session cost, so fewer turns help | `docs/HOOK-MCP-BUDGET.md` |

## Distilled from
Footnote's own agent workflow (#371). No external skill was adapted.
