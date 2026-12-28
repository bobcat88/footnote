# Skills Curation, Catalog, and Security Policy

Footnote curates a small, high-signal collection of agent skills under [`skills/`](../skills/) in the open [Agent Skills specification](https://agentskills.io/specification). Every listed skill is indexed deterministically in [`skills/catalog.json`](../skills/catalog.json) by [`scripts/skills_catalog.py`](../scripts/skills_catalog.py).

## 1. Format Requirements (`agentskills.io`)

Each skill lives in its own folder under `skills/<name>/`:

```text
skills/<name>/
  SKILL.md           # Required: YAML frontmatter + terse rules (<= 60 lines house limit, <= 500 spec)
  references/*.md    # Optional: detailed checklists loaded on demand, one level deep
  scripts/<tool>/    # Optional: zero-dependency Node 20+ or Python 3.10+ checks with tests
  assets/            # Optional: static templates or fixtures
  _sources.md        # Maintainer-only citations + review stamp (excluded from hashes and agent sync)
```

- **Frontmatter (`SKILL.md`):** Must parse cleanly under strict YAML 1.2 (quote any `description` containing `: `). Required fields:
  - `name`: 1–64 lowercase alphanumeric + single-hyphen characters (`^[a-z0-9]+(-[a-z0-9]+)*$`), matching the folder name.
  - `description`: 1–1024 characters, non-empty, single paragraph.
  - `license`: SPDX identifier (`MIT` or `Apache-2.0`).
- **No inline sources or private leaks:** Citations stay in `_sources.md`, never in a `## Sources` block inside `SKILL.md`. Files starting with `_` or `.` are never synced to agents and are excluded from content hashes.
- **Automated validation:** Every skill must pass both:
  - `node skills/write-a-skill/scripts/skill-check/skill-check.mjs skills` (0 FAIL, 0 stale warnings)
  - `python scripts/skills_catalog.py --check`

## 2. Curation Rules (#282)

The catalog is intentionally small and strict. Retrieval and suggestion ranking degrade as the skill corpus grows, so a few hundred generic skills is the wrong shape.

1. **Narrow and specific only.** Admit a skill only when it captures a concrete checklist, executable gate, or known model failure mode (for example: pre-launch website checks, CSS control/state craft, UI slop and contrast gates, SQLite health inspection, SARIF diff review). Reject generic "act as an expert in X" skills and broad tutorials.
2. **Corpus-size discipline (hard cap: 100 skills per theme).** Footnote's held-out skill-routing evaluation (`BENCHMARKS.md`, `LEAN-18`, enforced in `src/skills.rs` as `MAX_SKILLS = 100`) achieved **94.4% right suggestions (34/36)**, **2.8% wrong (1/36)**, and **0.0% plain-prompt false positives (0/24)** at 100 skills; past that size (the 238-skill eval row), plain coding prompts start receiving unneeded skills. The curated catalog stays well below the cap (see `skills/catalog.json` for the current count) and merges overlapping skills instead of multiplying near-duplicates.
3. **Evidence gate before admission.** Every new skill proposed for the catalog must beat a Footnote-only baseline on at least one measured task (recorded in `_sources.md` with `proof_status: measured`). Existing baseline skills in the initial curated set carry `field-evidence` (recorded project measurements/incidents in `_sources.md`) or `sourced-baseline` (cited primary references) until paired evaluations promote them to `measured`.
4. **One-paragraph trigger description written for ranking.** Only `name` and `description` load at startup and drive Footnote's suggestion router (`extract_task_query` + `dense_cosine >= 0.65` meaning gate or 40% topic-word coverage). Write `description` as one crisp paragraph stating what the skill covers, when to trigger it in user vocabulary, and which scripts it runs.
5. **License and content review before listing.** No skill enters `skills/catalog.json` until it passes the security and licensing checklist below.

## 3. Security and Licensing Review Checklist

Complete every item before admitting or updating a curated skill:

- [ ] **License verified:** `SKILL.md` declares `MIT` or `Apache-2.0`. Any ideas distilled from public third-party skill collections are read without executing, rewritten in original prose, and credited in [`NOTICE`](../NOTICE).
- [ ] **Prompt safety:** No instruction-override phrasing, no hidden Unicode bidirectional/zero-width control characters (`U+202A–U+202E`, `U+2066–U+2069`, `U+200B–U+200F`), and no hardcoded secrets or private/client identifiers (`skill-check --deny`).
- [ ] **Script audit:** Every file under `scripts/` is read line-by-line before inclusion. Scripts use only Node 20+ or Python 3.10+ stdlib (or explicitly named opt-in local tools like Playwright), make no unprompted network calls or remote `curl | sh` fetches, write only to explicit output paths, and include passing unit tests.
- [ ] **Link and boundary hygiene:** Every relative Markdown link resolves inside the skill folder; no `..` traversal links escape the folder; only `scripts/`, `references/`, and `assets/` appear as agent-visible subdirectories.
- [ ] **Source freshness stamped:** `_sources.md` carries a `YYYY-MM-DD` `reviewed` date and a `skill_hash` matching the current SHA-256 prefix (`node skills/write-a-skill/scripts/skill-check/skill-check.mjs skills/<name> --stamp`).
- [ ] **Catalog regenerated:** Run `python scripts/skills_catalog.py --write` and commit the updated `skills/catalog.json`. Never edit `skills/catalog.json` by hand.

### Current Review Status

All curated skills listed in [`skills/catalog.json`](../skills/catalog.json) carry `license: MIT`, valid strict YAML 1.2 frontmatter, matching `_sources.md` content hashes, and `security_review.status: "passed"` (verified by `scripts/skills_catalog.py --check` and `skill-check.mjs`). Runtime safety for opt-in agent skill edits (`memory.skill_rewrite`) is documented separately in [`SECURITY.md`](../SECURITY.md#agent-skill-edits).

## 4. Generated Catalog Index (`skills/catalog.json`)

`skills/catalog.json` is generated deterministically from the folders under `skills/` (no wall-clock timestamps, sorted paths, LF-normalized UTF-8 hashing). For each skill it records:

- `name`, `theme`, `version`, `license`, `description`, `path`, `skill_md`
- `content_sha256` (full 64-character SHA-256 across all agent-visible files) and `skill_hash` (first 16 hex characters, matching `skill-check.mjs` and `_sources.md`)
- `proof_status` (`measured` | `field-evidence` | `sourced-baseline`)
- `security_review` (`status`, `reviewed`, `source_hash_matches`)
- `scripts`, `references`, `assets`, `file_count`, `skill_md_lines`

> **Repository hygiene placement:** Footnote's strict top-level layout check (`scripts/check_repo_hygiene.py --strict`) restricts top-level directories to a fixed allowlist. Keeping the index at `skills/catalog.json` avoids introducing an unlisted top-level directory (such as `.claude-plugin/`) while remaining directly addressable from GitHub and local checkouts.

```bash
# Regenerate skills/catalog.json after editing or adding a skill
python scripts/skills_catalog.py --write

# Verify all skills and confirm skills/catalog.json has zero drift (CI gate)
python scripts/skills_catalog.py --check
```

## 5. Installing Skills

### Claude Code

1. **Plugin marketplace command:**
   ```text
   /plugin marketplace add https://gitlab.com/johanproust/footnote.git
   ```
   *(Note: this repository keeps its generated catalog inside `skills/catalog.json` rather than a top-level `.claude-plugin/` directory to satisfy strict repository hygiene checks. Until a separate marketplace wrapper repo or release manifest is published, use the direct local install below from a checkout.)*
2. **Direct local install (user-wide or per-project):**
   Copy any curated skill folder into `~/.claude/skills/<name>/` (or `.claude/skills/<name>/`), excluding `_`-prefixed maintainer files:
   ```bash
   # POSIX / Git Bash / macOS / Linux
   git clone --depth 1 https://gitlab.com/johanproust/footnote.git /tmp/footnote-skills
   mkdir -p ~/.claude/skills/debug-and-test
   rsync -a --exclude '_*' /tmp/footnote-skills/skills/debug-and-test/ ~/.claude/skills/debug-and-test/
   ```
   ```powershell
   # Windows PowerShell
   git clone --depth 1 https://gitlab.com/johanproust/footnote.git $env:TEMP\footnote-skills
   $dst = Join-Path $HOME ".claude\skills\debug-and-test"
   New-Item -ItemType Directory -Force -Path $dst | Out-Null
   Get-ChildItem "$env:TEMP\footnote-skills\skills\debug-and-test" -Exclude "_*" |
     Copy-Item -Destination $dst -Recurse -Force
   ```

### Codex CLI

Codex discovers Agent Skills folders under `~/.codex/skills/<name>/` (user scope) or `.codex/skills/<name>/` (repository scope). You can copy individual skills (excluding `_`-prefixed files) or reference a local checkout of `johanproust/footnote`:

```bash
# User-level Codex install (POSIX / macOS / Linux)
mkdir -p ~/.codex/skills/review-code
rsync -a --exclude '_*' /path/to/footnote/skills/review-code/ ~/.codex/skills/review-code/
```

```powershell
# User-level Codex install (Windows PowerShell)
$dst = Join-Path $HOME ".codex\skills\review-code"
New-Item -ItemType Directory -Force -Path $dst | Out-Null
Get-ChildItem "C:\path\to\footnote\skills\review-code" -Exclude "_*" |
  Copy-Item -Destination $dst -Recurse -Force
```

### Footnote Skill Suggestion Router (`footnote skills`)

To index curated skills by theme in Footnote's local router (stays under the 100-skill cap per theme):

```bash
# Index one curated theme from a local checkout
footnote skills index engineering skills/debug-and-test skills/make-code-faster skills/review-code skills/ship-desktop-app skills/ship-rust-cli
footnote config set memory.skills true
footnote skills list
footnote skills stats
```
