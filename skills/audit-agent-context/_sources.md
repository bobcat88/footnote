---
skill_hash: 6eae3972e59ee661
reviewed: 2026-12-28
---
# audit-agent-context: sources

Maintainer file, not synced to agents.

Status: `proof_status: field-evidence` (baseline measured on this Footnote repository below).

| Claim | Source |
|---|---|
| Skill frontmatter, size discipline, and on-demand reference layout | [Agent Skills specification](https://agentskills.io/specification) |
| Catalog validation, hash framing, and security review rules | `scripts/skills_catalog.py` and `docs/SKILLS-CURATION.md` |
| Always-injected prompt/hook budget framing | `docs/HOOK-MCP-BUDGET.md` |
| Token estimate (`bytes/4`) labeled as rough approximation, not tokenizer count | `skills/audit-agent-context/scripts/context-audit/context-audit.mjs` |

## Field evidence
Measured on Footnote (`feat/audit-agent-context`, base `fecc7e0c`) with `node skills/audit-agent-context/scripts/context-audit/context-audit.mjs . --json`:

- **Always-injected:** 2 files, **3673 bytes** (~919 est. tokens at `bytes/4`):
  - `AGENTS.md`: 3661 bytes (~916 est. tokens)
  - `CLAUDE.md`: 12 bytes (~3 est. tokens)
- **On-demand:** 49 files, **195430 bytes** (~48858 est. tokens at `bytes/4`), including `rules/lean/LEAN-B.md`, curated `skills/*/SKILL.md`, and `skills/*/references/*.md`.
- **Cross-file duplicates (always-injected):** 0
- **Same-file duplicates (always-injected):** 0
- **Mechanical rule candidates:** 4 (`M1-prohibition` at `AGENTS.md:6`, `AGENTS.md:13`, `AGENTS.md:35`, `AGENTS.md:46`)
- **Strict violations at default `--max-injected-bytes 16384`:** 0

## Distilled from
Original workflow and zero-dependency Node 20+ CLI written for Footnote (#1163).
