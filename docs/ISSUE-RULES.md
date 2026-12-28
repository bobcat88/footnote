# Issue-writing rules & AI ownership

Every feature, fix, audit finding, or maintenance task in this repository is tracked by a GitLab issue before or alongside its merge request. Consistent structure and attribution allow maintainers to link related work to Epics and measure issue quality across humans and AI coding agents.

## 1. Required sections

Use the **Story** or **Bug** issue template (`.gitlab/issue_templates/Story.md`, `.gitlab/issue_templates/Bug.md`). Every issue must include:

1. **`## Context & Evidence`** — Exact `file:line` references, measured numbers, or reproducible command output motivating the change.
2. **`## Problem`** (or **`## Reproduction`** for bugs) — Clear statement of what is broken, missing, or suboptimal and why it matters.
3. **`## Scope`** — Bounded list of crates, modules, docs, or scripts in scope (and explicit non-goals when helpful).
4. **`## Acceptance criteria`** — Unambiguous `- [ ]` checkboxes defining what "done" means.
5. **`## Verification`** — Exact commands (tests, benchmarks, linters, or manual checks) that prove the acceptance criteria pass.
6. **Footer links** — `Parent: #<epic>` (for Epic tracking) and `Definition of done: \`docs/DEFINITION-OF-DONE.md\``.
7. **Signature block** (for AI agents) — Mandatory `agent + model + logo` signature from [`docs/AGENT-SIGNATURES.md`](AGENT-SIGNATURES.md).

## 2. Label taxonomy

Apply at least one type label, one area label, the priority matrix labels required by [`scripts/backlog_rank.py`](../scripts/backlog_rank.py), and (when filed by an AI agent) one agent-family label:

- **Type:** `story`, `bug`
- **Area:** `memory`, `library`, `code`, `launcher`, `installer`, `encryption`, `personal-corpus`, `skills`, `usage`, `engineering`, `bench`, `security`, `docs`
- **Priority matrix:**
  - `val:1` .. `val:5` (user value)
  - `spd:1` .. `spd:5` (delivery speed)
  - `conf:high` | `conf:med` | `conf:low` (confidence)
  - `lane:quick-win` | `lane:big-bet` | `lane:maintenance` | `lane:research`
- **Agent family:** `agent:gemini`, `agent:claude`, `agent:gpt`

Validate wave selection (`0` untriaged open issues) and repository cleanliness with:

```bash
python scripts/backlog_rank.py --project johanproust/footnote --pick 4 --mix 3+1
python scripts/check_repo_hygiene.py --strict
```

The wave table proposes a tier, provider and model per issue. `--tiers` prints the same proposal for every open issue (shadow mode: no label changes). Record the owner's corrections in `docs/routing/tier-labels.json`; `--tiers` then shows them next to the proposal and prints how often the proposal agrees. Pass `--seats anthropic,openai` to propose only providers you can run now.

Both scripts read the GitLab REST API (public reads need no token; `--project` defaults to the `origin` remote, `--repo` is a deprecated alias). Writes such as `--bootstrap-labels` and `--apply-json` read `GITLAB_TOKEN`, then `CI_JOB_TOKEN`, `glab auth token` or the git credential for gitlab.com.

## 3. Epics & child items

GitLab's free plan has no Epics, and an issue cannot be the parent of another issue (the API answers "it's not allowed to add this type of parent item"). So an epic here is an ordinary issue, and the link to it is the **`Parent: #<epic>` footer line plus the area label**. Nothing is attached in the UI.

Every new issue carries both:

| Epic | GitLab Issue | Primary Area Label |
|---|---|---|
| E1 Memory | `#1` | `memory` |
| E2 Library | `#2` | `library` |
| E3 Code | `#3` | `code` |
| E4 Launcher | `#4` | `launcher` |
| E5 Installer and updates | `#5` | `installer` |
| E6 Personal memory encryption | `#6` | `encryption` |
| E7 Personal corpus | `#7` | `personal-corpus` |
| E9 Usage and savings | `#8` | `usage` |
| E11 Engineering | `#9` | `engineering` |
| E12 Benchmarks | `#10` | `bench` |
| Curated Skills | `#38` | `skills` |
| Full-Stack Optimization & Next-Gen Memory | `#67` | `memory` / `bench` |

> Enterprise / Company Deployment (`E10` / `enterprise`) is tracked privately in `johanproust/footnote-enterprise`.

### Listing an epic's children

- `glab issue list --label <area label> --all` lists every issue of an epic.
- `python scripts/backlog_rank.py --all` reads each `Parent: #N` line, groups by area and ranks the open children.
- An issue without a `Parent:` line or area label is a defect in the issue; fix it by editing the description and labels.

## 4. Ownership & AI quality analysis

AI coding agents do not share a single failure profile. Labeling issues with `agent:<family>` and signing every issue, comment, and MR with the exact model (`**<Agent> · <Model>**`) creates an auditable trail of:

- Issue clarity (missing `Parent:` links or missing signatures)
- Completion vs. `not_planned` / invalid closures by agent and model
- Regression or rework patterns surfaced during implementation and review

Run the metrics report at any time with:

```bash
python scripts/agent_metrics.py --limit 100
python scripts/agent_metrics.py --limit 100 --format json
```

## 5. External tool references

- **Do not mention analyzed or inspiration third-party tools in public GitLab issues.** Describe the architectural pattern, trade-off, or requirement in neutral engineering terms and keep research notes about analyzed tools local only (in local memory or private notes).
- **Exception — benchmarked competitors:** Naming an external tool in an issue is allowed **only** when Footnote is explicitly benchmarking against that tool (e.g., head-to-head comparison receipts in `bench/`).

## 6. Merge request hygiene & merge gain line

- **Validate MR title length before opening:** check the MR title with `python scripts/check-commits.py --mr-title "<title>"` (`<= 60` characters, Conventional Commits) before creating the MR.
- **UTF-8 description + signature:** pass MR descriptions from a UTF-8 file (`--description "$(cat <file>)"`) rather than inline shell strings so backticks are never stripped, and end every MR and comment with the `docs/AGENT-SIGNATURES.md` block.
- **Single-line user gain on merge:** every merged MR and closed issue must include one plain-language `**User gain:** ...` line stating the concrete value delivered over the previous baseline without technical jargon.
- **Confidential issues:** do not describe remaining gaps or vulnerability narratives in comments, commits, changelog entries, or MR text. Squash multi-commit confidential fixes to a single commit before merging to public `main`.
