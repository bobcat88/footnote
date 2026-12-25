---
skill_hash: f61579951d1b20da
reviewed: 2026-12-25
---
# write-plainly: sources

Maintainer file, not synced to agents.

| Claim | Source |
|---|---|
| Patterns of machine-written prose (puffery, stock words, rule of three, em dashes, inline-header lists) | [Wikipedia: Signs of AI writing](https://en.wikipedia.org/wiki/Wikipedia:Signs_of_AI_writing) |
| Plain language: active voice, short sentences, everyday words | [plainlanguage.gov guidelines](https://www.plainlanguage.gov/guidelines/) |
| Native `footnote prose-lint` runner (profiles, `--against`, `brief`, `explain`, `pack test`, `stet`) with `prose-lint.mjs` fallback | Internal crate `crates/prose-lint` (#985) |
| Skill bodies load on activation; keep them short | [Agent Skills spec](https://agentskills.io/specification) |
| Write prompts as the target behaviour; be explicit | [Anthropic prompt engineering overview](https://docs.claude.com/en/docs/build-with-claude/prompt-engineering/overview) |

## Distilled from
An internal writing pass checklist, and a high-install public skill on writing docs for agents (MIT, credited in NOTICE). Kept: pointer = what + when, completion check per step, one home per fact, delete default behaviour, positive phrasing.
Also distilled patterns from a public MIT AI-writing cleanup skill (pinned commit a32f24407364, vetted 2026-12-01, manual read clean, Snyk daily limit hit, SkillSpector unavailable, credited in NOTICE), resolving overlap with the legacy unslop checklist inside write-plainly rather than adding a second skill.
