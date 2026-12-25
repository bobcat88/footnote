---
name: write-plainly
description: Use for any prose a person or agent will read (docs, READMEs, PR and issue text, commit messages, release notes, UI copy, emails) and for agent-facing text (skills, AGENTS.md, CLAUDE.md, prompts). Cuts machine-written tells, filler and vague claims; keeps agent docs short and pointed. Runs prose-lint.
license: MIT
---

# Write plainly

## Run
`footnote prose-lint check <files or dirs> [--profile <name>] [--json|--sarif]` → Markdown and text. Exit 1 on FAIL, 2 on error.

- Profiles: `general` (default) / `agent` / `readme` / `changelog` / `blog` / `email` / `social` / `web`
- After a rewrite: `check <new> --against <old>` → FAIL on a dropped number, code span, URL, flag or identifier, or a flipped negation
- `brief --profile <name>` → the rules in a few lines, for a drafting prompt; `explain <id>` → one rule with an example
- Skipped: front matter, code, inline code, URLs, comments, quotes, tables, "quoted" mentions
- Keep one on purpose: `<!-- stet <id>: reason -->` on the line or above the paragraph; the reason is required
- Team rules: a TOML pack (`schema = 1`, `[[rule]]` with `id`, `verb`, `phrases`, `positive`, `negative`) via `--pack`, checked by `pack test <file>`
- Defaults: `.prose-lint.toml` in the repository (`schema = 1`, `profile`, `max_words`, `disable`, `packs`)

No `footnote` with `prose-lint` → `node <skills>/write-plainly/scripts/prose-lint/prose-lint.mjs <files or dirs> [--json]`: P1 to P14 only, no profiles or `--against`, `prose-ok` on a line keeps it.

| Id | Rule | Level |
|---|---|---|
| P1 | chatbot phrase: "I hope this helps" / "Great question" / "Certainly!" / "As an AI" | FAIL |
| P2 | stock AI words: "delve" / "pivotal" / "tapestry" / "testament" / "leverage" / "seamless" / "unlock" | WARN |
| P3 | filler: "in order to" / "due to the fact that" / "it is worth noting" / "serves as" | WARN |
| P4 | framing: "not just X, but Y" / "It's not about X. It's Y." / "plays a key role" | WARN |
| P5 | stacked hedge: "could potentially" / "might possibly" | WARN |
| P6 | em dash, or an en dash used as one (+ density) | WARN |
| P7 | bold list label restated in its own line | WARN |
| P8 | curly quotes | WARN |
| P9 | long sentence (35 words; the limit follows the profile) | WARN |
| P10 | repeated rule-of-three list | WARN |
| P11 | shallow -ing tail (", highlighting...") | WARN |
| P12 | vague attribution ("experts argue") | WARN |
| P13 | knowledge-limit disclaimer | WARN |
| P14 | decorative emoji in heading or bullet | WARN |
| P15 | long run of bold-label bullets | WARN |
| P16 | flat sentence rhythm | WARN |

The linter sees words, not meaning. Read the text back.

## Every text
- Lead with the point: the answer / what changed / what to do; context after
- Name the mechanism or the number, not the feeling: "a column rename fails the build", not "type-safe and delightful"
- One idea per sentence / active voice, name the actor / plain words: use, help, many, if
- One term per thing, no synonym cycling
- Cut: puffery / "experts say" / generic conclusions / adverbs propping a weak verb
- Cut staged run-ups, dramatic one-line closers, meta-commentary about the document, and repeated headings in the first sentence
- Drop shallow -ing tails and vague links ("associated with"); name the concrete relationship or mechanism
- Avoid forced groups of three and fake "from X to Y" ranges; prefer concrete words over abstract metaphor nouns (substrate, flywheel, north star)
- Never fill gaps with knowledge-limit disclaimers or guesses; state what is missing or cut
- Could the sentence appear unchanged in another project's docs? It says nothing; cut it
- Sentence-case headings / no decorative emoji / little bold / lists only for real lists, at their natural length
- Commit and PR: what and why on the first line; how it was verified

## Text for agents (skills, AGENTS.md, CLAUDE.md, prompts)
- Every line costs context on every run: delete what the model does by default and what config, `--help` or the code already says
- Keep what nobody can find by looking: unwritten conventions / reasons / traps
- State the target behaviour; keep prohibitions for hard guardrails, paired with what to do instead
- Each step ends in a check that says when it is done: "every changed model listed"
- A pointer to detail says what it holds and when to read it; detail sits one level deep
- One home per fact; when a fact moves, delete the old copy
- Prefer known terms ("tight loop", "tracer bullet"); define a coined term once
- Skill files: `write-a-skill`

## Review pass
1. `footnote prose-lint check` → fix FAILs, judge WARNs
2. Ask "what makes this read as machine-written?" → fix what remains
3. Read it aloud once; where you stumble, split the sentence
