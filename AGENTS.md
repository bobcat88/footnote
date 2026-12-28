# AGENTS.md

<!-- ai-contract:begin profiles=base schema=1 -->
`<rules>` is your clone of the agent-rules repository (`$AGENT_RULES`; Windows `D:\agent-rules`, Linux `~/agent-rules`).

This repo follows the agent-rules contract. Do not read the whole contract. Load only the section you need
from <rules>/contract/stack-contract.md: "Data Egress Firewall", "UI Design Contract", "Desktop shell policy",
"Accessibility floor", "Benchmark composition". Follow its "Completion Upgrade Proposals" rules when finishing a task.
Code work follows <rules>/workflow/code-workflow.md (tiers, the cycle, auto-merge).

## First action of every session
Run `python "<rules>/tools/ai_contract.py" doctor --harness <claude|codex|dsh|grok> --project .`
and read the result. Any FAIL line: say so, fix it or ask. Never continue as if it passed. A harness
that cannot load a required item must name it at the start, not skip it silently.

## Rules that hold in every harness
- A task is done only with the real output of the repo gates below, not a description of it.
- Smallest correct change. Read the surrounding code first and reuse its patterns.
- Report what was skipped or not verified.

## Project setup (first session)
Add `## Gates` (the local gate command and CI), `## Tracker` (GitLab issues with a remote, beads `bd init` without
one) and `## Workflow overrides` to this file, then create the folders listed in code-workflow.md section 0.

## Triggers (load only when asked)
- `/QLoop`, "improve until it scores": <rules>/protocols/qloop-protocol.md (UI: <rules>/protocols/qloop-ui-protocol.md).
- Mission closure, RETEX, sponsor report, handoff: <rules>/protocols/mission-closure-retex-protocol.md.
<!-- ai-contract:end -->

## Project rules

Add the project's own rules, gates and decisions here. They win over the block above.

## Gates
- Gate: `bash scripts/check.sh [--fast|--scoped|--full]`, run from the worktree being merged. Default (`auto`, via `scripts/gate_scope.py`) picks `docs`, `release-prep` (strict version-only manifest/lockfile diff), `python-only`, `launcher-only`, `rust-scoped` (workspace clippy + `-p footnote` alternate-feature clippy + impacted encryption/aux/release-check), or `full`. `--fast` runs T0 changed-package checks and never stamps `footnote-gate-passed`; `--full` runs the full 6-feature workspace matrix (required before wave land and releases). The pre-push hook runs `check.sh` in the checkout being pushed, including a linked worktree.
- Docs-only push (top-level `*.md` and `docs/` only): the pre-push hook lets it through without a run. `FOOTNOTE_SKIP_CHECK=1` is refused for anything else; `git push --no-verify` is the explicit bypass.
- The pre-push hook (`scripts/pre_push.py`) refuses a branch that does not contain `origin/main`, and skips the run for a tree that already passed `check.sh` in a clean worktree. Each test step stops after `FOOTNOTE_TEST_TIMEOUT` (default 40m) and reports every failing test binary.
- CI: `.gitlab-ci.yml` (merge request checks; release pipeline on protected `v*` tags).
- Definition of done: `docs/DEFINITION-OF-DONE.md`. Issue format and labels: `docs/ISSUE-RULES.md`.

## Tracker
- GitLab issues on gitlab.com/johanproust/footnote. Rank with `python scripts/backlog_rank.py --pick 4 --mix 3+1`.
- Issues migrated from GitHub keep their GitHub number in the "Migrated from GitHub" line. Every other `#N` is a GitLab number.

## Workflow overrides
- Docs-only pushes skip the local gate: docs edits do not change compiled code, and CI still checks commits and links. A unit test includes Markdown under `rules/`, and scripts check Markdown under `skills/`, so both still require the gate.
