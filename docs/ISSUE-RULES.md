# Issue-writing rules & AI ownership

Every feature, fix, audit finding, or maintenance task in this repository is tracked by a GitHub issue before or alongside its pull request. Consistent structure and attribution allow maintainers to link related work to Epics and measure issue quality across humans and AI coding agents.

## 1. Required sections

Use `.github/ISSUE_TEMPLATE/story.md` or `.github/ISSUE_TEMPLATE/bug.md`. Every issue must include:

1. **`## Context & Evidence`** — Exact `file:line` references, measured numbers, or reproducible command output motivating the change.
2. **`## Problem`** (or **`## Reproduction`** for bugs) — Clear statement of what is broken, missing, or suboptimal and why it matters.
3. **`## Scope`** — Bounded list of crates, modules, docs, or scripts in scope (and explicit non-goals when helpful).
4. **`## Acceptance criteria`** — Unambiguous `- [ ]` checkboxes defining what "done" means.
5. **`## Verification`** — Exact commands (tests, benchmarks, linters, or manual checks) that prove the acceptance criteria pass.
6. **Footer links** — `Parent: #<epic>` (for Epic tracking) and `Definition of done: \`docs/DEFINITION-OF-DONE.md\``.
7. **Signature block** (for AI agents) — Mandatory `agent + model + logo` signature from [`.github/AGENT-SIGNATURES.md`](../.github/AGENT-SIGNATURES.md).

## 2. Label taxonomy

Apply at least one type label, one area label, the priority matrix labels required by [`scripts/backlog_rank.py`](../scripts/backlog_rank.py), and (when filed by an AI agent) one agent-family label:

- **Type:** `story`, `bug`
- **Area:** `memory`, `library`, `code`, `launcher`, `installer`, `encryption`, `personal-corpus`, `alias`, `usage`, `engineering`, `bench`, `security`, `docs`
- **Priority matrix:**
  - `val:1` .. `val:5` (user value)
  - `spd:1` .. `spd:5` (delivery speed)
  - `conf:high` | `conf:med` | `conf:low` (confidence)
  - `lane:quick-win` | `lane:big-bet` | `lane:maintenance` | `lane:research`
- **Agent family:** `agent:gemini`, `agent:claude`, `agent:gpt`

Validate wave selection (`0` untriaged open issues) and repository cleanliness with:

```bash
python scripts/backlog_rank.py --repo bobcat88/footnote --pick 4 --mix 3+1
python scripts/check_repo_hygiene.py --strict
```

## 3. Epics & native GitHub Sub-Issues

Attach every new issue to its parent Epic:

| Epic | GitHub Issue | Primary Area Label |
|---|---|---|
| E1 Memory | `#2` | `memory` |
| E2 Library | `#3` | `library` |
| E3 Code | `#5` | `code` |
| E4 Launcher | `#6` | `launcher` |
| E5 Installer and updates | `#7` | `installer` |
| E6 Personal memory encryption | `#8` | `encryption` |
| E7 Personal corpus | `#9` | `personal-corpus` |
| E9 Usage and savings | `#10` | `usage` |
| E11 Engineering | `#11` | `engineering` |
| E12 Benchmarks | `#12` | `bench` |
| Curated Skills | `#40` | `skills` |
| Full-Stack Optimization & Next-Gen Memory | `#69` | `memory` / `bench` |

> Enterprise / Company Deployment (`E10` / `enterprise`) is tracked privately in `bobcat88/footnote-enterprise`.

### Two-step native Sub-Issues attachment

GitHub's native Sub-Issues REST endpoint requires the child issue's **numeric database `id`**, not its visible issue number.

1. Look up the child issue's database `id`:
   ```bash
   gh api repos/bobcat88/footnote/issues/<child_number> --jq .id
   ```
2. Attach the child as a sub-issue under its parent Epic (use uppercase `-F` so `sub_issue_id` is sent as a JSON integer):
   ```bash
   gh api -X POST repos/bobcat88/footnote/issues/<epic_number>/sub_issues -F sub_issue_id=<child_database_id>
   ```

## 4. Ownership & AI quality analysis

AI coding agents do not share a single failure profile. Labeling issues with `agent:<family>` and signing every issue, comment, and PR with the exact model (`**<Agent> · <Model>**`) creates an auditable trail of:

- Issue clarity (missing `Parent:` links or missing signatures)
- Completion vs. `not_planned` / invalid closures by agent and model
- Regression or rework patterns surfaced during implementation and review

Run the metrics report at any time with:

```bash
python scripts/agent_metrics.py --limit 100
python scripts/agent_metrics.py --limit 100 --format json
```

## 5. External tool references

- **Do not mention analyzed or inspiration third-party tools in public GitHub issues.** Describe the architectural pattern, trade-off, or requirement in neutral engineering terms and keep research notes about analyzed tools local only (in local memory or private notes).
- **Exception — benchmarked competitors:** Naming an external tool in an issue is allowed **only** when Footnote is explicitly benchmarking against that tool (e.g., head-to-head comparison receipts in `bench/`).

## 6. Pull request hygiene & merge gain line

- **Validate PR title length before opening:** check the PR title with `python scripts/check-commits.py --message <file>` (`<= 72` characters, Conventional Commits) before creating the PR.
- **UTF-8 `--body-file` + signature:** pass PR bodies from a UTF-8 file (`--body-file`) rather than inline shell strings so backticks are never stripped, and end every PR and comment with the `.github/AGENT-SIGNATURES.md` block.
- **Single-line user gain on merge:** every merged PR and closed issue must include one plain-language `**User gain:** ...` line stating the concrete value delivered over the previous baseline without technical jargon.
