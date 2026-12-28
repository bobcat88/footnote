---
name: audit-agent-context
description: "Audit always-injected and on-demand agent instruction files (AGENTS.md, CLAUDE.md, GEMINI.md, Cursor/Copilot rules, rules/, skills/) for byte bloat, duplicate lines, and redundant rules that existing checks can enforce. Use when shrinking context overhead, pruning stale instructions, or reviewing agent docs without losing safety guardrails. Runs context-audit.mjs."
license: MIT
---

# Audit agent context

## Measure first
Run `node <skills>/audit-agent-context/scripts/context-audit/context-audit.mjs [root] [--json] [--strict] [--max-injected-bytes <n>]`.
- Exit `0`: clean or non-strict report; `1`: `--strict` failed byte budget or cross-file duplicate check; `2`: bad args or missing root.
- Always-injected files load on every turn; on-demand files (`rules/**/*.md`, `skills/*/SKILL.md`, `skills/*/references/*.md`, `docs/agents/*.md`, `.agents/**/*.md`) load only when invoked. Track both totals separately.
- Token counts (`bytes/4`) are rough estimates, not tokenizer measurements.
- Mechanical rule candidates are leads for review, never auto-deletions.

## Classify each rule
Put every rule found in an always-injected file into one bucket:
1. **Duplicate of enforced source of truth** (CI step, git hook, schema, config, linter).
2. **Mechanical** (checkable by a type, API constraint, lint rule, or unit test).
3. **Judgment, rationale, or pre-command safety guardrail** (unwritten convention, incident reason, permission boundary, destructive-command guard).

Never delete bucket 3. Never drop safety rules, permissions, or unwritten rationale.

## Prove before trimming
1. **Try to disprove the lead.** Search for a real caller, config, or workflow where removing the rule breaks something.
2. **Plant one realistic violation** in a disposable copy or temp test.
3. **Run the normal check** and confirm it fails for the right reason on the violation and passes on valid input.
4. **Only then trim the prose.** Replace the redundant rule with a one-line pointer to the enforcing check, or delete it. If the check does not catch the violation, keep the rule or fix the check first.

## Read-only audit mode
When asked to audit (not edit):
- Make no file changes.
- Report file paths, exact byte counts, labeled estimated tokens, cross-file duplicates, mechanical candidates, and the cheapest next check for each lead.
- For comparing two instruction sets, design a blinded A/B trial (same tasks, shuffled labels, fixed pass criteria) and stop at the design.

## Report
Include:
- Always-injected vs on-demand byte deltas separately.
- Each `rule -> check` replacement.
- Violation proof (planted input, check command, fail and pass output).
- What remains unverified or kept as judgment/safety.
