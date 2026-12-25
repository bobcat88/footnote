# Ambient Prose-Lint Hook (`#986`)

Footnote can run `footnote prose-lint` (`#985`) automatically in `PostToolUse` after an agent edits Markdown documentation. The hook runs in-process with zero subprocesses on the default path and stays off until opted in.

## Enable and disable

Both options live in `<state>/memory.json` and default to `false` until pilot feedback confirms low noise:

```bash
# Enable ambient prose checks on edited Markdown docs
footnote config set memory.prose_lint true

# Optional: also check for dropped numbers, inline code, URLs, identifiers, or flipped negations
footnote config set memory.prose_lint_against true

# Turn off again
footnote config set memory.prose_lint false
footnote config set memory.prose_lint_against false
```

Company policy (`policy.json`) can lock either option under `memory.prose_lint` or `memory.prose_lint_against`.

## Trigger rules

The hook runs only on successful `PostToolUse` edit tool calls (`Edit`, `MultiEdit`, `Write`, `apply_patch`, and compatible editors) on hosts that accept `PostToolUse` `additionalContext`:

- **Eligible paths:** `README.md`, `CHANGELOG.md`, and `docs/**/*.md` inside the workspace root.
- **Profile selection:** `readme` for `README.md` (and `docs/README.md`), `changelog` for `CHANGELOG.md`, and `general` for other `docs/**/*.md` files.
- **Excluded paths:** all source code files (`.rs`, `.py`, `.ts`, `.toml`), other root Markdown files (`AGENTS.md`, `CLAUDE.md`), any `skills/` path, and `SKILL.md`. Hidden directories (`.git`, `.github`), `node_modules/`, `target/`, symlinks or Windows reparse points, paths outside the workspace root, and files over 512 KiB are also skipped.
- **Non-blocking:** findings are injected as `additionalContext` only (`advisory only`). The hook never returns `decision: "block"` or `decision: "deny"`.

## Output and silence guarantees

- **Silent when clean:** emits `0` bytes (`0` context tokens) when off, on non-doc edits, or on docs without findings. Non-`.md` edits return before reading `.git` or opening any file.
- **Severity filter:** surfaces only `error` (`FAIL`) and `warn` (`WARN`) findings. Lower severities (`advise`, `info`) stay silent in hooks. `<!-- stet <rule>: reason -->` comments keep suppressed lines silent.
- **Cap and ordering:** sorts `error` findings ahead of `warn` findings, then by `(file, line, col, rule)`, and caps output at 5 items (`--limit 5` equivalent) inside the active turn byte ceiling (900 bytes default, or `turn_budget_chars`).
- **Format:** each line gives the severity, repo-relative `path:line:col` span, rule id, revision verb, and short message:

```text
Footnote prose-lint (docs/guide.md: showing 5 of 7 findings, advisory only):
- error docs/guide.md:11:3 P1-chatbot [cut]: chatbot phrase
- warn docs/guide.md:3:4 P2-ai-word [state-directly]: AI vocabulary: use the plain word
- warn docs/guide.md:4:13 P3-filler [cut]: filler: cut it or say "to" / "because" / "is"
- warn docs/guide.md:5:6 P5-hedge [cut]: stacked hedge: one is enough
- warn docs/guide.md:6:10 P6-dash [state-directly]: em dash: use a period or comma
(+2 more; run `footnote prose-lint check docs/guide.md`)
```

## Optional `--against` fact-drop check

When `memory.prose_lint_against` is `true`, the hook compares the edited doc against its previous text to catch dropped numbers (`D1-number`), inline code (`D2-code`), URLs (`D3-url`), flags or identifiers (`D4-identifier`), and flipped negations (`D5-negation`):

1. For incremental edits (`Edit`, `MultiEdit`, `apply_patch`), it reconstructs the pre-edit snapshot in memory when each replacement is unique (zero `git` subprocesses).
2. For full overwrites (`Write`) or ambiguous hunks in a trusted git repository with a valid `HEAD`, it falls back to `git cat-file blob HEAD:<path>` under a 300 ms timeout and skips repositories with untrusted `.git/config` filters.

Temporary snapshot files are deleted immediately after the check and never appear in hook output.

## Metrics

When `memory.metrics` is enabled, lint invocations record their timing under the `hook.prose_lint` step in `<state>/metrics.jsonl`.
