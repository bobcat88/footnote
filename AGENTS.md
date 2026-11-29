# AGENTS.md

<!-- ai-contract:begin profiles=base schema=1 -->
This repo follows the Second Brain AI contract (vault: D:/Second Brain). Do not read the whole
contract. Load only the section you need from D:/Second Brain/AI-Agents/_shared/stack-contract.md:
"Data Egress Firewall", "UI Design Contract", "Desktop shell policy", "Accessibility floor",
"Benchmark composition". Follow its "Completion Upgrade Proposals" rules when finishing a task.

## First action of every session
Run `python "D:/Second Brain/scripts/ai_contract.py" doctor --harness <claude|codex|hermes|dsh|grok> --project .`
and read the result. Any FAIL line: say so, fix it or ask. Never continue as if it passed. A harness
that cannot load a required item must name it at the start, not skip it silently.

## Rules that hold in every harness
- Local only: nothing leaves this machine (files, diffs, screenshots, prompts) without explicit approval in the current turn.
- Code work may push branches and merge requests to this project's own remote and auto-merge them, as code-workflow.md
  allows. No other push, remote repository or publication unless the user asks in the current turn.
- A task is done only with the real output of the repo gates below, not a description of it.
- Smallest correct change. Read the surrounding code first and reuse its patterns.
- Ask before anything destructive or outward-facing. Report what was skipped or not verified.
- Code work follows D:/Second Brain/AI-Agents/_shared/code-workflow.md: tiers T1/T2/T3, the cycle, and auto-merge once
  the local gate, CI and the delegating T3's review pass. Project exceptions go in `## Workflow overrides` below.

## Project setup (first session)
Add `## Gates` (the local gate command and CI), `## Tracker` (GitLab issues with a remote, beads `bd init` without
one) and `## Workflow overrides` to this file, then create the folders listed in code-workflow.md section 0.

## Triggers (load only when asked)
- `/QLoop`, "improve until it scores": D:/Second Brain/AI-Agents/_shared/qloop-protocol.md (UI: qloop-ui-protocol.md).
- Mission closure, RETEX, sponsor report, handoff: D:/Second Brain/AI-Agents/_shared/mission-closure-retex-protocol.md.
<!-- ai-contract:end -->

## Project rules

Add the project's own rules, gates and decisions here. They win over the block above.

## Gates
- Full gate: `bash scripts/check.sh`, run from the worktree being merged (fmt, clippy on every feature set, workspace tests, launcher JS checks, site build, repo hygiene, commit messages). Until #307 lands, the pre-push hook checks the main checkout, not a linked worktree.
- Docs-only push: `FOOTNOTE_SKIP_CHECK=1 git push`.
- CI: `.gitlab-ci.yml` (merge request checks; release pipeline on protected `v*` tags).
- Definition of done: `docs/DEFINITION-OF-DONE.md`. Issue format and labels: `docs/ISSUE-RULES.md`.

## Tracker
- GitLab issues on gitlab.com/johanproust/footnote. Rank with `python scripts/backlog_rank.py --pick 4 --mix 3+1`.
- Issues migrated from GitHub keep their GitHub number in the "Migrated from GitHub" line. Every other `#N` is a GitLab number.

## Workflow overrides
- Triage: bugs come before performance stories.
- After an engine change merges, rebuild and install the local binary (definition of done, item 6).
