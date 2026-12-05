#!/usr/bin/env python3
"""Portable GitLab backlog scoring matrix and wave picker.

Scores open GitLab issues directly from standard labels (`val:1..5`, `spd:1..5`,
`conf:high|med|low`, `lane:blocked|manual|deferred`) plus parsed body dependencies,
selects area-disjoint 4-worker waves (`3+1` Quick Wins + Strategic Big Bet), and
can bootstrap labels, batch-apply triage JSON, or export a 2D Value x Speed HTML view.

Usage:
    python scripts/backlog_rank.py --bootstrap-labels [--project group/name]
    python scripts/backlog_rank.py --untriaged [--project group/name]
    python scripts/backlog_rank.py --apply-json triage.json [--dry-run] [--project group/name]
    python scripts/backlog_rank.py --top 10 [--include-inactive] [--project group/name]
    python scripts/backlog_rank.py --pick 4 --mix 3+1 [--project group/name]
    python scripts/backlog_rank.py --html matrix.html [--project group/name]

`--project` defaults to the `origin` remote; `--repo` is a deprecated alias. Reads are public;
writes (`--bootstrap-labels`, `--apply-json`) need GITLAB_TOKEN (or glab / a git credential).
Epics are issues labelled `epic`; they are excluded from ranking. Children point at their epic
with `Parent: #N` in the description (as the migrated backlog does), so no extra API call is needed.
"""

from __future__ import annotations

import argparse
import html
import json
import math
import re
import sys
from collections import defaultdict
from dataclasses import asdict, dataclass, field
from pathlib import Path
from urllib.parse import quote

from gitlab_api import GitLab, detect_project, project_ref

LABELS: dict[str, tuple[str, str]] = {
    "val:5": ("b60205", "Value 5: Critical / flagship impact"),
    "val:4": ("d93f0b", "Value 4: High impact"),
    "val:3": ("fbca04", "Value 3: Solid improvement"),
    "val:2": ("c2e0c6", "Value 2: Modest gain"),
    "val:1": ("ededed", "Value 1: Low impact"),
    "spd:5": ("0e8a16", "Speed 5: < 1 hour / trivial"),
    "spd:4": ("2ea44f", "Speed 4: Small (< 1 day)"),
    "spd:3": ("5319e7", "Speed 3: Medium (1-3 days)"),
    "spd:2": ("1d76db", "Speed 2: Large (multi-day)"),
    "spd:1": ("0052cc", "Speed 1: XL / high risk"),
    "conf:high": ("0e8a16", "Confidence High (1.00x): verified benchmark or clear code path"),
    "conf:med": ("fbca04", "Confidence Medium (0.85x): sound hypothesis, needs check"),
    "conf:low": ("d93f0b", "Confidence Low (0.65x): speculative or high uncertainty"),
    "lane:blocked": ("b60205", "Blocked on open dependency or external blocker"),
    "lane:manual": ("6f42c1", "Requires human, dedicated hardware, or interactive review"),
    "lane:deferred": ("cfd3d7", "Parked / deferred for later"),
}

MANAGED_PREFIXES = ("val:", "spd:", "conf:", "lane:")
CONF_MULT = {"high": 1.00, "med": 0.85, "low": 0.65}
INACTIVE_LANES = {"blocked", "manual", "deferred"}
AREA_ORDER = (
    "memory",
    "library",
    "search",
    "code",
    "launcher",
    "hooks",
    "encryption",
    "installer",
    "usage",
    "alias",
    "enterprise",
    "engineering",
    "personal-corpus",
    "bench",
)
DEP_CLAUSE_RE = re.compile(
    r"(?im)(?:depends(?:\s+on)?|blocked\s+by)\s*(?::\s*([^\n]+)|((?:\s*#\d+(?:\s*[,/&]\s*|\s+and\s+)?)+))"
)
ISSUE_NUM_RE = re.compile(r"#(\d+)")

TIER_LABELS_PATH = Path(__file__).resolve().parent.parent / "docs" / "routing" / "tier-labels.json"
TIERS = ("mechanical", "executor", "reasoning")
LADDERS_PATH = Path(__file__).resolve().parent.parent / "crates" / "fellowship" / "src" / "ladders.json"
DEFAULT_LADDERS: dict = {
    "anthropic": {
        "clients": ["claude-code", "claude"],
        "models": [
            {"id": "claude-haiku-5-5", "tier": "mechanical"},
            {"id": "claude-sonnet-5-5", "tier": "executor"},
            {"id": "claude-opus-5-5", "tier": "reasoning"},
        ],
    },
    "openai": {"clients": ["codex"], "models": []},
    "google": {"clients": ["antigravity", "gemini"], "advisory_only": True, "models": []},
}
ADVISORY_MODELS: dict[str, dict[str, str]] = {
    "google": {
        "mechanical": "gemini-4-hydrogen (low)",
        "executor": "gemini-4-hydrogen (low)",
        "reasoning": "gemini-4-neon (low)",
    },
    "openai": {
        "mechanical": "gpt (mechanical)",
        "executor": "gpt (executor)",
        "reasoning": "gpt (reasoning)",
    },
}
FLOOR_LABELS = frozenset({"security", "encryption"})
TITLE_FLOOR_CUES = (
    "security", "vulnerability", "exploit", "auth", "authentication",
    "secret", "secrets", "credential", "credentials", "encryption",
    "encrypted", "destructive", "force-push", "rm -rf", "drop table",
    "delete data", "data loss", "security review", "independent review",
    "security audit", "key-derived", "wipe",
)
BODY_FLOOR_CUES = (
    "vulnerability", "exploit", "destructive", "force-push", "rm -rf",
    "drop table", "delete data", "data loss", "independent review",
    "threat model", "key-derived", "cipher", "sqlcipher",
)
TITLE_REASONING_CUES = (
    "design", "architecture", "investigate", "root cause", "debug",
    "race", "deadlock", "flaky", "research", "benchmark", "bench",
    "trade-off", "tradeoff", "refactor", "regression", "epic",
    "migrate", "migration", "concurrency", "leak", "intermittent",
    "evaluate", "explore", "split", "classifier", "audit",
)
SCOPE_REASONING_CUES = (
    "architecture", "root cause", "deadlock", "race condition",
    "trade-off", "tradeoff", "concurrency", "memory leak",
    "intermittent", "paired bootstrap",
)
MECHANICAL_CUES = (
    "rename", "typo", "typos", "bump", "format", "formatting", "fmt",
    "lint", "clippy", "comment", "comments", "docstring", "readme",
    "label", "labels", "changelog", "spelling", "reword", "wording",
    "whitespace", "link", "links", "docs",
)
LONG_SCOPE_CHARS = 3500
SHORT_TASK_CHARS = 300


@dataclass
class ScoredIssue:
    number: int
    title: str
    url: str
    labels: list[str]
    area: str
    is_bench_only: bool
    val: int | None
    spd: int | None
    conf: str | None
    lane: str | None
    deps: list[int] = field(default_factory=list)
    open_deps: list[int] = field(default_factory=list)
    unblocks: int = 0
    unblock_mult: float = 1.0
    score: float = 0.0
    status: str = "untriaged"  # runnable | untriaged | blocked | dep-blocked | manual | deferred
    body: str = field(default="", repr=False)


@dataclass
class TierProposal:
    tier: str  # mechanical | executor | reasoning
    floor: bool
    reason: str
    provider: str
    model: str


def load_ladders(path: Path | None = None) -> dict:
    target = path or LADDERS_PATH
    try:
        return json.loads(target.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return DEFAULT_LADDERS


def load_tier_labels(path: Path | None = None) -> dict[int, str]:
    """Owner-reviewed tiers by issue number: the labeled set #263 measures its classifier on."""
    target = path or TIER_LABELS_PATH
    try:
        raw = json.loads(target.read_text(encoding="utf-8")).get("labels", {})
    except (OSError, json.JSONDecodeError, AttributeError):
        return {}
    out: dict[int, str] = {}
    for key, row in raw.items():
        tier = row.get("tier") if isinstance(row, dict) else None
        if str(key).isdigit() and tier in TIERS:
            out[int(key)] = tier
    return out


def tier_agreement(items: list[ScoredIssue], labels: dict[int, str], ladders: dict | None = None) -> tuple[int, int]:
    """Return (agreeing, reviewed) over open issues that carry an owner label."""
    reviewed = [it for it in items if it.number in labels]
    agree = sum(1 for it in reviewed if propose_tier(it, ladders=ladders).tier == labels[it.number])
    return agree, len(reviewed)


def _hit_cue(cues: tuple[str, ...], lower: str, words: set[str]) -> str | None:
    for cue in cues:
        if " " in cue:
            if cue in lower:
                return cue
        elif cue in words:
            return cue
    return None


def _strip_issue_boilerplate(body: str) -> str:
    """Remove migrated footers, verification/non-goal sections, and metadata lines."""
    if not body:
        return ""
    truncated = re.split(r"(?m)^---\s*$", body, maxsplit=1)[0]
    out: list[str] = []
    skip_section = False
    for line in truncated.splitlines():
        stripped = line.strip()
        lower = stripped.lower()
        if re.match(r"^#{1,6}\s+", stripped):
            heading = re.sub(r"^#{1,6}\s+", "", lower).strip()
            skip_section = heading.startswith("verification") or heading.startswith("non-goal")
            if skip_section:
                continue
        if skip_section:
            continue
        if lower.startswith((
            "parent:",
            "related:",
            "migrated from",
            "_migrated from",
            "_peer review",
            "definition of done",
        )):
            continue
        if re.match(r"^(?:[-*]\s+)?(?:\*\*)?non-goals?:\*\*", lower) or re.match(r"^(?:[-*]\s+)?non-goals?:", lower):
            continue
        out.append(line)
    return "\n".join(out).strip()


def _section_text(cleaned: str, names: tuple[str, ...]) -> str:
    """Extract markdown sections whose heading contains any substring in names."""
    if not cleaned:
        return ""
    collected: list[str] = []
    in_match = False
    for line in cleaned.splitlines():
        stripped = line.strip()
        if re.match(r"^#{1,6}\s+", stripped):
            heading = re.sub(r"^#{1,6}\s+", "", stripped).lower()
            in_match = any(name in heading for name in names)
            continue
        if in_match:
            collected.append(line)
    return "\n".join(collected).strip()


def _has_open_questions(cleaned: str) -> bool:
    in_question_section = False
    for line in cleaned.splitlines():
        stripped = line.strip()
        if re.match(r"^#{1,6}\s+", stripped):
            heading = re.sub(r"^#{1,6}\s+", "", stripped).lower()
            in_question_section = any(k in heading for k in ("question", "decision"))
            continue
        if in_question_section and stripped and stripped.endswith("?"):
            return True
    return False


def _select_provider_model(
    labels: list[str], tier: str, ladders: dict, seats: tuple[str, ...] | None = None
) -> tuple[str, str]:
    agent_labels = [lbl for lbl in labels if lbl.startswith("agent:")]
    provider = "anthropic"
    if len(agent_labels) == 1:
        agent = agent_labels[0].split(":", 1)[1]
        if agent == "gemini":
            provider = "google"
        elif agent == "gpt":
            provider = "openai"
        elif agent == "claude":
            provider = "anthropic"

    # `seats` lists the providers available now; an issue whose provider has no seat moves to the first seat.
    if seats and provider not in seats:
        provider = seats[0]

    if provider in ADVISORY_MODELS and not ladders.get(provider, {}).get("models"):
        return provider, ADVISORY_MODELS[provider].get(tier, tier)

    models = ladders.get(provider, {}).get("models", [])
    for m in models:
        if m.get("tier") == tier:
            return provider, m["id"]
    if models:
        return provider, models[-1]["id"]
    return provider, tier


def propose_tier(
    issue: ScoredIssue, body: str = "", ladders: dict | None = None, seats: tuple[str, ...] | None = None
) -> TierProposal:
    """Propose a difficulty tier and advisory provider/model for an issue (shadow mode)."""
    active_ladders = ladders if ladders is not None else load_ladders()
    text_body = body if body else issue.body
    cleaned = _strip_issue_boilerplate(text_body)
    scope_prob = _section_text(cleaned, ("problem", "scope")) or cleaned
    labels_set = set(issue.labels)
    title_lower = issue.title.lower()
    title_words = set(re.findall(r"[a-z0-9-]+", title_lower))
    scope_lower = scope_prob.lower()
    scope_words = set(re.findall(r"[a-z0-9-]+", scope_lower))
    is_docs = "docs" in labels_set or title_lower.startswith("docs")

    def _finish(tier: str, floor: bool, reason: str) -> TierProposal:
        provider, model = _select_provider_model(issue.labels, tier, active_ladders, seats)
        return TierProposal(tier=tier, floor=floor, reason=reason, provider=provider, model=model)

    for lbl in issue.labels:
        if lbl in FLOOR_LABELS:
            return _finish("reasoning", True, f"guardrail floor: label `{lbl}`")
    if cue := _hit_cue(TITLE_FLOOR_CUES, title_lower, title_words):
        return _finish("reasoning", True, f"guardrail floor: `{cue}`")
    if not is_docs:
        if cue := _hit_cue(BODY_FLOOR_CUES, scope_lower, scope_words):
            return _finish("reasoning", True, f"guardrail floor: `{cue}`")
        if ("long-lived token" in title_lower or "secret" in scope_words) and "ci" in title_words:
            return _finish("reasoning", True, "guardrail floor: `secret`")

    if issue.conf == "low":
        return _finish("reasoning", False, "low confidence (conf:low)")
    if issue.spd in (1, 2):
        return _finish("reasoning", False, f"low speed (spd:{issue.spd})")
    if issue.lane in ("research", "epic") or "lane:research" in labels_set or "lane:epic" in labels_set:
        return _finish("reasoning", False, f"lane:{issue.lane or 'research'}")
    if _has_open_questions(cleaned):
        return _finish("reasoning", False, "open questions")

    if cue := _hit_cue(TITLE_REASONING_CUES, title_lower, title_words):
        return _finish("reasoning", False, f"reasoning cue: `{cue}`")
    if cue := _hit_cue(SCOPE_REASONING_CUES, scope_lower, scope_words):
        return _finish("reasoning", False, f"reasoning cue: `{cue}`")
    if len(scope_prob) > LONG_SCOPE_CHARS:
        return _finish("reasoning", False, f"large scope ({len(scope_prob)} chars)")

    mech_cue = _hit_cue(MECHANICAL_CUES, title_lower, title_words)
    if (issue.spd or 0) >= 4 and issue.conf == "high" and (mech_cue or is_docs or len(scope_prob) < 500):
        why = f"mechanical cue: `{mech_cue}`" if mech_cue else ("quick-win docs" if is_docs else f"quick-win (spd:{issue.spd}, conf:high)")
        return _finish("mechanical", False, why)
    if (issue.spd or 0) >= 5 and issue.conf == "high":
        return _finish("mechanical", False, f"trivial (spd:{issue.spd}, conf:high)")
    if mech_cue and len(scope_prob) < 300 and (issue.spd or 0) >= 3:
        return _finish("mechanical", False, f"mechanical cue: `{mech_cue}`")

    return _finish("executor", False, "standard implementation")


def parse_dependencies(body: str, self_number: int | None = None) -> list[int]:
    """Extract explicit dependency issue numbers from Depends/Blocked-by clauses."""
    found: list[int] = []
    seen: set[int] = set()
    for match in DEP_CLAUSE_RE.finditer(body or ""):
        clause = match.group(1) or match.group(2) or ""
        for num_str in ISSUE_NUM_RE.findall(clause):
            num = int(num_str)
            if num != self_number and num not in seen:
                seen.add(num)
                found.append(num)
    return found


def extract_area(labels: list[str]) -> tuple[str, bool]:
    """Return primary area label and whether the issue is benchmark-only."""
    label_set = set(labels)
    for area in AREA_ORDER:
        if area in label_set:
            return area, area == "bench"
    return "general", False


def _extract_scoped_label(labels: list[str], prefix: str) -> str | None:
    for lbl in labels:
        if lbl.startswith(prefix):
            return lbl[len(prefix) :]
    return None


def compute_scores(raw_issues: list[dict]) -> tuple[list[ScoredIssue], list[ScoredIssue]]:
    """Parse GitLab issue dicts (see normalize_issue) into ranked stories and excluded epics."""
    open_numbers = {int(row["number"]) for row in raw_issues}
    epics: list[ScoredIssue] = []
    stories: list[dict] = []
    unblock_counts: defaultdict[int, int] = defaultdict(int)

    for row in raw_issues:
        num = int(row["number"])
        labels = [
            lbl["name"] if isinstance(lbl, dict) else str(lbl)
            for lbl in row.get("labels", [])
        ]
        if "epic" in labels:
            area, bench_only = extract_area(labels)
            epics.append(
                ScoredIssue(
                    number=num,
                    title=row["title"],
                    url=row.get("url", ""),
                    labels=labels,
                    area=area,
                    is_bench_only=bench_only,
                    val=None,
                    spd=None,
                    conf=None,
                    lane=None,
                    status="epic",
                )
            )
            continue

        deps = parse_dependencies(row.get("body") or "", self_number=num)
        for dep in deps:
            if dep in open_numbers:
                unblock_counts[dep] += 1
        stories.append({"row": row, "labels": labels, "deps": deps})

    scored: list[ScoredIssue] = []
    for entry in stories:
        row = entry["row"]
        num = int(row["number"])
        labels = entry["labels"]
        deps = entry["deps"]
        open_deps = [d for d in deps if d in open_numbers]
        area, bench_only = extract_area(labels)

        val_raw = _extract_scoped_label(labels, "val:")
        spd_raw = _extract_scoped_label(labels, "spd:")
        conf = _extract_scoped_label(labels, "conf:")
        lane = _extract_scoped_label(labels, "lane:")

        val = int(val_raw) if val_raw and val_raw.isdigit() else None
        spd = int(spd_raw) if spd_raw and spd_raw.isdigit() else None
        if conf not in CONF_MULT:
            conf_key = "med" if (val is not None and spd is not None) else None
        else:
            conf_key = conf

        unblocks = unblock_counts[num]
        unblock_mult = 1.15 if unblocks >= 2 else (1.07 if unblocks == 1 else 1.0)

        if lane in INACTIVE_LANES:
            status = lane
        elif open_deps:
            status = "dep-blocked"
        elif val is None or spd is None:
            status = "untriaged"
        else:
            status = "runnable"

        if val is not None and spd is not None and conf_key is not None:
            score = round(val * spd * CONF_MULT[conf_key] * unblock_mult, 2)
        else:
            score = 0.0

        scored.append(
            ScoredIssue(
                number=num,
                title=row["title"],
                url=row.get("url", ""),
                labels=labels,
                area=area,
                is_bench_only=bench_only,
                val=val,
                spd=spd,
                conf=conf_key,
                lane=lane,
                deps=deps,
                open_deps=open_deps,
                unblocks=unblocks,
                unblock_mult=unblock_mult,
                score=score,
                status=status,
                body=row.get("body") or "",
            )
        )

    scored.sort(key=lambda it: (0 if "bug" in it.labels else 1, -it.score, -(it.val or 0), -(it.spd or 0), it.number))
    return scored, epics


def pick_wave(
    items: list[ScoredIssue], n: int, mix: str | None = None, seats: tuple[str, ...] | None = None
) -> list[dict]:
    """Select an execution wave of up to `n` runnable issues (`Q+B` or `pure`)."""
    if n <= 0:
        return []
    runnable = sorted(
        [it for it in items if it.status == "runnable"],
        key=lambda it: (0 if "bug" in it.labels else 1, -it.score, -(it.val or 0), -(it.spd or 0), it.number),
    )
    if not runnable:
        return []

    effective_mix = mix or ("3+1" if n == 4 else "pure")
    if effective_mix == "pure":
        q_target, b_target = n, 0
    else:
        m = re.fullmatch(r"(\d+)\+(\d+)", effective_mix)
        if not m:
            raise ValueError(f"invalid --mix value '{effective_mix}' (expected 'pure' or 'Q+B' like '3+1')")
        q_target, b_target = int(m.group(1)), int(m.group(2))
        if q_target + b_target > n:
            scale_q = min(q_target, n)
            q_target, b_target = scale_q, max(0, n - scale_q)

    picked: list[dict] = []
    picked_nums: set[int] = set()
    used_areas: set[str] = set()

    def _take_disjoint(candidates: list[ScoredIssue], count: int, slot_name: str) -> None:
        taken_here = 0
        # Pass 1: prefer disjoint non-bench areas
        for it in candidates:
            if taken_here >= count or len(picked) >= n:
                break
            if it.number in picked_nums:
                continue
            if it.is_bench_only or it.area not in used_areas:
                picked.append({"slot": slot_name, "issue": it})
                picked_nums.add(it.number)
                if not it.is_bench_only:
                    used_areas.add(it.area)
                taken_here += 1
        # Pass 2: allow same-area fallback if not enough disjoint areas exist
        for it in candidates:
            if taken_here >= count or len(picked) >= n:
                break
            if it.number in picked_nums:
                continue
            picked.append({"slot": slot_name, "issue": it})
            picked_nums.add(it.number)
            taken_here += 1

    if effective_mix == "pure":
        _take_disjoint(runnable, n, "Quick Win")
        return _annotate_tiers(picked, seats)

    quick_only = [it for it in runnable if (it.spd or 0) >= 4]
    _take_disjoint(quick_only, q_target, "Quick Win")

    if b_target > 0 and len(picked) < n:
        remaining = [it for it in runnable if it.number not in picked_nums]
        big_bets = sorted(
            [it for it in remaining if (it.val or 0) >= 4 and (it.spd or 0) <= 3],
            key=lambda it: (0 if "bug" in it.labels else 1, -(it.val or 0), -it.score, it.number),
        )
        _take_disjoint(big_bets, min(b_target, n - len(picked)), "Big Bet")

    if len(picked) < min(n, len(runnable)):
        fallback = [it for it in runnable if it.number not in picked_nums]
        _take_disjoint(fallback, min(n, len(runnable)) - len(picked), "Quick Win")

    return _annotate_tiers(picked, seats)


def _annotate_tiers(picked: list[dict], seats: tuple[str, ...] | None) -> list[dict]:
    ladders = load_ladders()
    for entry in picked:
        prop = propose_tier(entry["issue"], ladders=ladders, seats=seats)
        entry["tier"] = prop.tier
        entry["tier_floor"] = prop.floor
        entry["tier_reason"] = prop.reason
        entry["proposed_provider"] = prop.provider
        entry["proposed_model"] = prop.model
    return picked


def normalize_issue(row: dict) -> dict:
    """Map a GitLab issue payload to the shape compute_scores expects."""
    return {
        "number": int(row["iid"]),
        "title": row["title"],
        "labels": [str(lbl) for lbl in row.get("labels", [])],
        "body": row.get("description") or "",
        "url": row.get("web_url", ""),
    }


def fetch_open_issues(project: str, client: GitLab | None = None, limit: int = 300) -> list[dict]:
    client = client or GitLab()
    rows = client.paginate(
        f"/projects/{project_ref(project)}/issues",
        {"state": "opened", "scope": "all", "issue_type": "issue"},
        limit=limit,
    )
    return [normalize_issue(r) for r in rows]


def bootstrap_labels(project: str, client: GitLab | None = None) -> None:
    client = client or GitLab()
    base = f"/projects/{project_ref(project)}/labels"
    for name, (color, desc) in LABELS.items():
        payload = {"name": name, "color": f"#{color}", "description": desc}
        try:
            client.request("POST", base, payload)
        except RuntimeError as exc:
            if "HTTP 409" not in str(exc):
                raise
            client.request("PUT", f"{base}/{quote(name, safe='')}", {"color": payload["color"], "description": desc})
        print(f"[{project}] ensured label {name}")


def apply_triage_json(
    repo: str, path: Path, raw_issues: list[dict], dry_run: bool = False, client: GitLab | None = None
) -> tuple[int, int]:
    """Apply `val:*`, `spd:*`, `conf:*`, `lane:*` labels to open issues from JSON."""
    plan: dict[str, dict] = json.loads(path.read_text(encoding="utf-8"))
    by_num = {int(r["number"]): r for r in raw_issues}
    updated = 0
    skipped = 0

    for key, spec in sorted(plan.items(), key=lambda kv: int(kv[0])):
        num = int(key)
        if num not in by_num:
            print(f"warn: #{num} is not open in {repo}; skipping", file=sys.stderr)
            skipped += 1
            continue

        val = int(spec["val"])
        spd = int(spec["spd"])
        conf = spec.get("conf", "med")
        lane = spec.get("lane")
        if val not in range(1, 6) or spd not in range(1, 6):
            raise ValueError(f"#{num}: val and spd must be 1..5")
        if conf not in CONF_MULT:
            raise ValueError(f"#{num}: invalid conf '{conf}'")
        if lane is not None and lane not in INACTIVE_LANES:
            raise ValueError(f"#{num}: invalid lane '{lane}'")

        want = {f"val:{val}", f"spd:{spd}", f"conf:{conf}"}
        if lane:
            want.add(f"lane:{lane}")

        existing = {
            (lbl["name"] if isinstance(lbl, dict) else str(lbl))
            for lbl in by_num[num].get("labels", [])
        }
        current_managed = {lbl for lbl in existing if lbl.startswith(MANAGED_PREFIXES)}
        to_add = sorted(want - current_managed)
        to_remove = sorted(current_managed - want)

        if not to_add and not to_remove:
            skipped += 1
            continue

        if dry_run:
            print(f"[dry-run] #{num}: +{to_add} -{to_remove}")
        else:
            payload = {}
            if to_add:
                payload["add_labels"] = ",".join(to_add)
            if to_remove:
                payload["remove_labels"] = ",".join(to_remove)
            (client or GitLab()).request("PUT", f"/projects/{project_ref(repo)}/issues/{num}", payload)
            print(f"[{repo}] #{num}: +{to_add} -{to_remove}")
        updated += 1

    return updated, skipped


def format_issue_table(items: list[ScoredIssue], include_status: bool = False) -> str:
    if not items:
        return "No matching issues."
    cols = f"{'#':>4}  {'Score':>5}  {'Val':>3} {'Spd':>3} {'Conf':4} {'Unb':>3}  {'Area':15}"
    if include_status:
        cols += f"  {'Status':11}"
    cols += "  Title"
    lines = [cols, "-" * max(78, len(cols))]
    for it in items:
        val_s = str(it.val) if it.val is not None else "-"
        spd_s = str(it.spd) if it.spd is not None else "-"
        conf_s = (it.conf or "-")[:4]
        unb_s = f"+{it.unblocks}" if it.unblocks else "-"
        row = f"#{it.number:<4} {it.score:>5.2f}  {val_s:>3} {spd_s:>3} {conf_s:4} {unb_s:>3}  {it.area:15}"
        if include_status:
            row += f"  {it.status:11}"
        dep_note = f" (deps: {','.join('#' + str(d) for d in it.open_deps)})" if it.open_deps else ""
        lines.append(f"{row}  {it.title}{dep_note}")
    return "\n".join(lines)


def format_wave_table(wave: list[dict]) -> str:
    if not wave:
        return "No runnable issues available for a wave."
    header = (
        f"{'Slot':9}  {'#':>4}  {'Score':>5}  {'Val':>3} {'Spd':>3} {'Conf':4}  "
        f"{'Area':15}  {'Tier':10}  {'Provider / Model':32}  Title"
    )
    lines = [header, "-" * len(header)]
    for entry in wave:
        it: ScoredIssue = entry["issue"]
        tier_s = entry.get("tier") or "-"
        model_s = f"{entry['proposed_provider']}/{entry['proposed_model']}" if entry.get("proposed_model") else "-"
        lines.append(
            f"{entry['slot']:9}  #{it.number:<4} {it.score:>5.2f}  {it.val:>3} {it.spd:>3} "
            f"{(it.conf or '-'):4}  {it.area:15}  {tier_s:10}  {model_s:32}  {it.title}"
        )
    return "\n".join(lines)


def format_tiers_table(
    items: list[ScoredIssue], ladders: dict | None = None, labels: dict[int, str] | None = None
) -> str:
    if not items:
        return "No matching issues."
    active_ladders = ladders if ladders is not None else load_ladders()
    header = (
        f"{'#':>4}  {'Tier':10}  {'Floor':5}  {'Spd':>3} {'Conf':4}  {'Area':15}  "
        f"{'Provider / Model':32}  {'Reason':28}  {'Owner':10}  Title"
    )
    owner_labels = labels or {}
    lines = [header, "-" * len(header)]
    for it in items:
        prop = propose_tier(it, ladders=active_ladders)
        spd_s = str(it.spd) if it.spd is not None else "-"
        conf_s = (it.conf or "-")[:4]
        floor_s = "yes" if prop.floor else "-"
        pm_s = f"{prop.provider}/{prop.model}"
        lines.append(
            f"#{it.number:<4} {prop.tier:10}  {floor_s:5}  {spd_s:>3} {conf_s:4}  {it.area:15}  "
            f"{pm_s:32}  {prop.reason[:28]:28}  {owner_labels.get(it.number, '-'):10}  {it.title}"
        )
    agree, reviewed = tier_agreement(items, owner_labels, active_ladders)
    if reviewed:
        lines.append(f"Owner-reviewed: {reviewed} of {len(items)}; proposal agrees on {agree} ({agree / reviewed:.0%}).")
    else:
        lines.append(f"Owner-reviewed: 0 of {len(items)}; record corrections in docs/routing/tier-labels.json.")
    return "\n".join(lines)


def build_html_report(repo: str, scored: list[ScoredIssue], wave: list[dict]) -> str:
    """Render a self-contained offline 2D Value x Speed scatter matrix HTML report."""
    wave_slots = {entry["issue"].number: entry["slot"] for entry in wave}
    payload = []
    for it in scored:
        if it.val is None or it.spd is None:
            continue
        # Deterministic micro-jitter inside grid cell so identical (spd, val) coordinates separate cleanly
        angle = ((it.number * 2654435761) % 360) * (math.pi / 180.0)
        ring = 0.09 + 0.08 * ((it.number % 3) / 2.0)
        jx = round(math.cos(angle) * ring, 3)
        jy = round(math.sin(angle) * ring, 3)
        payload.append(
            {
                "number": it.number,
                "title": it.title,
                "url": it.url,
                "area": it.area,
                "val": it.val,
                "spd": it.spd,
                "jx": jx,
                "jy": jy,
                "conf": it.conf or "med",
                "score": it.score,
                "status": it.status,
                "unblocks": it.unblocks,
                "open_deps": it.open_deps,
                "slot": wave_slots.get(it.number),
            }
        )

    wave_cards = []
    for entry in wave:
        it: ScoredIssue = entry["issue"]
        slot_cls = "bet" if entry["slot"] == "Big Bet" else "qw"
        href = html.escape(it.url or f"https://gitlab.com/{repo}/-/issues/{it.number}")
        wave_cards.append(
            f'<a class="wcard {slot_cls}" href="{href}" target="_blank" rel="noopener">'
            f'<div class="wmeta"><span class="badge {slot_cls}">{html.escape(entry["slot"])}</span>'
            f'<span class="area">{html.escape(it.area)}</span><span class="sc">{it.score:.2f}</span></div>'
            f'<div class="wtitle">#{it.number} {html.escape(it.title)}</div>'
            f'<div class="wsub">val:{it.val} &middot; spd:{it.spd} &middot; conf:{html.escape(it.conf or "-")}</div>'
            f"</a>"
        )

    areas = sorted({row["area"] for row in payload})
    area_opts = "".join(f'<option value="{html.escape(a)}">{html.escape(a)}</option>' for a in areas)
    data_json = json.dumps(payload, ensure_ascii=False).replace("</", "<\\/")
    repo_esc = html.escape(repo)
    counts = defaultdict(int)
    for it in scored:
        counts[it.status] += 1

    return f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Backlog Matrix — {repo_esc}</title>
<style>
  :root {{ --bg:#0d1117; --card:#161b22; --line:#30363d; --fg:#e6edf3; --muted:#8b949e;
           --qw:#2ea44f; --bet:#a371f7; --run:#58a6ff; --blk:#f85149; --man:#d29922; --def:#6e7681; }}
  * {{ box-sizing:border-box; }}
  body {{ margin:0; padding:24px; background:var(--bg); color:var(--fg); font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; }}
  .wrap {{ max-width:1180px; margin:0 auto; }}
  h1 {{ margin:0 0 6px; font-size:22px; }}
  .sub {{ color:var(--muted); margin-bottom:18px; }}
  .wave {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(240px,1fr)); gap:12px; margin-bottom:20px; }}
  .wcard {{ display:block; text-decoration:none; color:inherit; background:var(--card); border:1px solid var(--line); border-radius:10px; padding:12px 14px; transition:border-color .15s; }}
  .wcard:hover {{ border-color:var(--run); }}
  .wcard.qw {{ border-left:3px solid var(--qw); }}
  .wcard.bet {{ border-left:3px solid var(--bet); }}
  .wmeta {{ display:flex; align-items:center; gap:8px; margin-bottom:6px; font-size:12px; }}
  .badge {{ padding:2px 7px; border-radius:999px; font-weight:600; color:#fff; }}
  .badge.qw {{ background:var(--qw); }}
  .badge.bet {{ background:var(--bet); }}
  .area {{ color:var(--muted); }}
  .sc {{ margin-left:auto; font-weight:700; font-variant-numeric:tabular-nums; }}
  .wtitle {{ font-weight:600; margin-bottom:4px; }}
  .wsub {{ font-size:12px; color:var(--muted); }}
  .panel {{ background:var(--card); border:1px solid var(--line); border-radius:10px; padding:16px; margin-bottom:20px; }}
  .controls {{ display:flex; flex-wrap:wrap; gap:10px; align-items:center; margin-bottom:12px; }}
  .controls select, .controls button {{ background:#0d1117; color:var(--fg); border:1px solid var(--line); border-radius:6px; padding:5px 10px; cursor:pointer; }}
  .controls button.active {{ border-color:var(--run); color:var(--run); }}
  .grid {{ display:grid; grid-template-columns:minmax(0,1fr) 310px; gap:16px; align-items:start; }}
  @media (max-width:900px) {{ .grid {{ grid-template-columns:1fr; }} }}
  svg {{ width:100%; height:auto; display:block; background:#0b0f14; border-radius:8px; border:1px solid var(--line); }}
  .detail {{ background:#0b0f14; border:1px solid var(--line); border-radius:8px; padding:14px; min-height:220px; }}
  .detail h3 {{ margin:0 0 8px; font-size:15px; }}
  .legend {{ display:flex; flex-wrap:wrap; gap:14px; margin-top:10px; font-size:12px; color:var(--muted); }}
  .dot-lbl i {{ display:inline-block; width:10px; height:10px; border-radius:50%; margin-right:5px; vertical-align:middle; }}
  table {{ width:100%; border-collapse:collapse; font-size:13px; }}
  th, td {{ text-align:left; padding:8px 10px; border-bottom:1px solid var(--line); }}
  th {{ color:var(--muted); font-weight:600; }}
  td.num {{ text-align:right; font-variant-numeric:tabular-nums; }}
  a.ilink {{ color:var(--run); text-decoration:none; }}
  a.ilink:hover {{ text-decoration:underline; }}
</style>
</head>
<body>
<div class="wrap">
  <h1>Backlog Priority Matrix — {repo_esc}</h1>
  <div class="sub">Score = Value &times; Speed &times; Confidence &times; Unblock Bonus &middot; Runnable: {counts['runnable']} &middot; Dep-blocked: {counts['dep-blocked']} &middot; Blocked: {counts['blocked']} &middot; Manual: {counts['manual']} &middot; Deferred: {counts['deferred']} &middot; Untriaged: {counts['untriaged']}</div>

  <h2>Recommended 4-Worker Wave (3 Quick Wins + 1 Big Bet)</h2>
  <div class="wave">{"".join(wave_cards) or "<div class='sub'>No runnable items found.</div>"}</div>

  <div class="panel">
    <div class="controls">
      <span>Status:</span>
      <button class="active" data-st="all">All</button>
      <button data-st="runnable">Runnable</button>
      <button data-st="blocked">Blocked</button>
      <button data-st="manual">Manual</button>
      <button data-st="deferred">Deferred</button>
      <label style="margin-left:auto">Area: <select id="areaSel"><option value="all">All areas</option>{area_opts}</select></label>
    </div>
    <div class="grid">
      <div>
        <svg id="mx" viewBox="0 0 760 480" role="img" aria-label="Value vs Speed Backlog Matrix"></svg>
        <div class="legend">
          <span class="dot-lbl"><i style="background:var(--qw)"></i>Wave Quick Win</span>
          <span class="dot-lbl"><i style="background:var(--bet)"></i>Wave Big Bet</span>
          <span class="dot-lbl"><i style="background:var(--run)"></i>Runnable</span>
          <span class="dot-lbl"><i style="background:var(--blk)"></i>Blocked / Dep-blocked</span>
          <span class="dot-lbl"><i style="background:var(--man)"></i>Manual</span>
          <span class="dot-lbl"><i style="background:var(--def)"></i>Deferred</span>
        </div>
      </div>
      <div class="detail" id="detail"><h3>Hover or click a point</h3><p class="sub">Top-right = Quick Wins (high value, fast). Top-left = Strategic Big Bets (high value, slower).</p></div>
    </div>
  </div>

  <div class="panel">
    <h2>Ranked Scored Issues</h2>
    <table>
      <thead><tr><th>#</th><th style="text-align:right">Score</th><th style="text-align:right">Val</th><th style="text-align:right">Spd</th><th>Conf</th><th>Area</th><th>Status</th><th>Title</th></tr></thead>
      <tbody id="rows"></tbody>
    </table>
  </div>
</div>
<script>
const ITEMS = {data_json};
const SVG_NS = "http://www.w3.org/2000/svg";
const M = {{ l:58, r:24, t:26, b:52, w:760, h:480 }};
const px = x => M.l + ((x - 0.5) / 5.0) * (M.w - M.l - M.r);
const py = y => M.h - M.b - ((y - 0.5) / 5.0) * (M.h - M.t - M.b);
let curSt = "all", curArea = "all";

function colorFor(d) {{
  if (d.slot === "Quick Win") return "var(--qw)";
  if (d.slot === "Big Bet") return "var(--bet)";
  if (d.status === "runnable") return "var(--run)";
  if (d.status === "blocked" || d.status === "dep-blocked") return "var(--blk)";
  if (d.status === "manual") return "var(--man)";
  return "var(--def)";
}}

function matches(d) {{
  if (curArea !== "all" && d.area !== curArea) return false;
  if (curSt === "all") return true;
  if (curSt === "blocked") return d.status === "blocked" || d.status === "dep-blocked";
  return d.status === curSt;
}}

function render() {{
  const svg = document.getElementById("mx");
  svg.innerHTML = "";
  const add = (tag, attrs, txt) => {{
    const el = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
    if (txt !== undefined) el.textContent = txt;
    svg.appendChild(el);
    return el;
  }};

  for (let i = 1; i <= 5; i++) {{
    add("line", {{ x1:px(i), y1:py(0.5), x2:px(i), y2:py(5.5), stroke:"#21262d" }});
    add("line", {{ x1:px(0.5), y1:py(i), x2:px(5.5), y2:py(i), stroke:"#21262d" }});
    add("text", {{ x:px(i), y:M.h - 24, fill:"#8b949e", "text-anchor":"middle", "font-size":12 }}, String(i));
    add("text", {{ x:36, y:py(i) + 4, fill:"#8b949e", "text-anchor":"end", "font-size":12 }}, String(i));
  }}
  add("text", {{ x:(M.l + M.w - M.r)/2, y:M.h - 6, fill:"#8b949e", "text-anchor":"middle", "font-size":12 }}, "Implementation Speed (1 = XL -> 5 = Quick)");
  add("text", {{ x:14, y:(M.t + M.h - M.b)/2, fill:"#8b949e", "text-anchor":"middle", "font-size":12, transform:`rotate(-90 14 ${{(M.t + M.h - M.b)/2}})` }}, "Expected Value (1 -> 5)");

  // Quadrant labels
  add("text", {{ x:px(4.9), y:py(5.32), fill:"#2ea44f", "text-anchor":"end", "font-size":11, opacity:0.85 }}, "QUICK WINS");
  add("text", {{ x:px(0.7), y:py(5.32), fill:"#a371f7", "text-anchor":"start", "font-size":11, opacity:0.85 }}, "BIG BETS");

  // Iso-score contours (val * spd = C)
  for (const iso of [8, 12, 16, 20]) {{
    let pts = [];
    for (let x = 0.6; x <= 5.45; x += 0.15) {{
      const y = iso / x;
      if (y >= 0.6 && y <= 5.45) pts.push(`${{pts.length ? "L" : "M"}}${{px(x).toFixed(1)}},${{py(y).toFixed(1)}}`);
    }}
    if (pts.length > 1) {{
      add("path", {{ d:pts.join(" "), fill:"none", stroke:"#30363d", "stroke-dasharray":"4 4" }});
      add("text", {{ x:px(Math.min(5.35, iso / 1.15)), y:py(Math.max(1.15, iso / 5.35)) - 4, fill:"#6e7681", "font-size":10 }}, `s=${{iso}}`);
    }}
  }}

  const vis = ITEMS.filter(matches);
  for (const d of vis) {{
    const cx = px(d.spd + d.jx);
    const cy = py(d.val + d.jy);
    const r = d.slot ? 8 : (d.unblocks ? 6.5 : 5.5);
    const c = add("circle", {{
      cx, cy, r, fill:colorFor(d), stroke:d.slot ? "#fff" : "#0d1117", "stroke-width":d.slot ? 1.8 : 1,
      opacity:d.status === "deferred" ? 0.45 : 0.92, style:"cursor:pointer"
    }});
    c.addEventListener("mouseenter", () => showDetail(d));
    c.addEventListener("click", () => {{ if (d.url) window.open(d.url, "_blank"); }});
    if (d.slot) add("text", {{ x:cx, y:cy - 11, fill:"#e6edf3", "text-anchor":"middle", "font-size":10, "font-weight":700 }}, `#${{d.number}}`);
  }}

  const tbody = document.getElementById("rows");
  tbody.innerHTML = vis.map(d => {{
    const url = d.url || "#";
    const slotTag = d.slot ? ` <strong>[${{d.slot}}]</strong>` : "";
    return `<tr><td><a class="ilink" href="${{url}}" target="_blank">#${{d.number}}</a></td>`
      + `<td class="num"><b>${{d.score.toFixed(2)}}</b></td><td class="num">${{d.val}}</td><td class="num">${{d.spd}}</td>`
      + `<td>${{d.conf}}</td><td>${{d.area}}</td><td>${{d.status}}${{slotTag}}</td><td>${{d.title.replace(/</g,"&lt;")}}</td></tr>`;
  }}).join("");
}}

function showDetail(d) {{
  const deps = d.open_deps.length ? `<br>Open deps: ${{d.open_deps.map(x => "#" + x).join(", ")}}` : "";
  const slot = d.slot ? `<br>Wave slot: <b>${{d.slot}}</b>` : "";
  document.getElementById("detail").innerHTML = `
    <h3>#${{d.number}} — ${{d.title.replace(/</g,"&lt;")}}</h3>
    <div style="font-size:13px;line-height:1.7">
      Score: <b>${{d.score.toFixed(2)}}</b> (val:${{d.val}} &times; spd:${{d.spd}} &times; ${{d.conf}}${{d.unblocks ? " &times; unblock+" + d.unblocks : ""}})<br>
      Area: <b>${{d.area}}</b><br>Status: <b>${{d.status}}</b>${{slot}}${{deps}}<br>
      ${{d.url ? `<a class="ilink" href="${{d.url}}" target="_blank">Open on GitLab &rarr;</a>` : ""}}
    </div>`;
}}

document.querySelectorAll(".controls button[data-st]").forEach(btn => {{
  btn.addEventListener("click", () => {{
    document.querySelectorAll(".controls button[data-st]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active");
    curSt = btn.dataset.st;
    render();
  }});
}});
document.getElementById("areaSel").addEventListener("change", e => {{ curArea = e.target.value; render(); }});
render();
</script>
</body>
</html>
"""


def main() -> int:
    parser = argparse.ArgumentParser(description="Portable GitLab backlog scoring matrix and wave picker.")
    parser.add_argument(
        "--project",
        "--repo",
        dest="project",
        default=None,
        help="GitLab project path group/name (default: the origin remote); --repo is a deprecated alias",
    )
    parser.add_argument("--input", type=Path, default=None, help="Offline JSON snapshot of normalized issues (number,title,labels,body,url)")
    parser.add_argument("--bootstrap-labels", action="store_true", help="Create/update the 16 score/lane labels on GitLab")
    parser.add_argument("--apply-json", type=Path, default=None, help="Apply val/spd/conf/lane labels from JSON mapping")
    parser.add_argument("--dry-run", action="store_true", help="Preview --apply-json label edits without writing")
    parser.add_argument("--untriaged", action="store_true", help="List open non-epic issues missing val:* or spd:*")
    parser.add_argument("--top", type=int, default=None, metavar="N", help="Print top N runnable issues")
    parser.add_argument("--all", action="store_true", help="Print all scored runnable issues")
    parser.add_argument("--include-inactive", action="store_true", help="Include blocked/dep-blocked/manual/deferred items")
    parser.add_argument("--pick", type=int, default=None, metavar="N", help="Pick an execution wave of N runnable issues")
    parser.add_argument("--mix", default=None, help="Wave mix rule: 'pure' or 'Q+B' (default: '3+1' when --pick 4)")
    parser.add_argument("--tiers", action="store_true", help="Print shadow-mode tier proposals for all open non-epic issues")
    parser.add_argument("--seats", default=None, help="Providers available now, comma-separated (anthropic,openai,google); wave and tier proposals use only these")
    parser.add_argument("--labels", type=Path, default=None, help="Owner tier labels JSON (default: docs/routing/tier-labels.json)")
    parser.add_argument("--html", type=Path, default=None, help="Write standalone 2D Value x Speed HTML matrix report")
    parser.add_argument("--format", choices=("table", "json"), default="table", help="Output format")
    args = parser.parse_args()

    repo = args.project or ("offline" if args.input else detect_project(None))
    if args.bootstrap_labels:
        bootstrap_labels(repo)
        if not (args.apply_json or args.untriaged or args.top or args.all or args.pick or args.html):
            return 0

    raw_issues = json.loads(args.input.read_text(encoding="utf-8")) if args.input else fetch_open_issues(repo)

    if args.apply_json:
        if args.input:
            raise SystemExit("--apply-json cannot be used with offline --input")
        updated, skipped = apply_triage_json(repo, args.apply_json, raw_issues, dry_run=args.dry_run)
        print(f"apply-json complete: {updated} updated, {skipped} unchanged/skipped")
        if not (args.untriaged or args.top or args.all or args.pick or args.html):
            return 0
        raw_issues = fetch_open_issues(repo)

    scored, _epics = compute_scores(raw_issues)
    seats = tuple(x.strip() for x in args.seats.split(",") if x.strip()) if args.seats else None
    if seats and (unknown := [x for x in seats if x not in DEFAULT_LADDERS]):
        raise SystemExit(f"unknown --seats provider(s): {', '.join(unknown)} (use anthropic, openai, google)")
    owner_labels = load_tier_labels(args.labels)

    if args.untriaged:
        untriaged = [it for it in scored if it.val is None or it.spd is None]
        if args.format == "json":
            print(json.dumps([asdict(it) for it in untriaged], indent=2))
        elif not untriaged:
            print(f"[{repo}] 0 untriaged open issues.")
        else:
            print(f"[{repo}] Untriaged open issues ({len(untriaged)}):")
            for it in untriaged:
                print(f"  #{it.number:<4} [{it.area}] {it.title}")
        return 0

    if args.html:
        wave_for_html = pick_wave(scored, args.pick or 4, args.mix, seats)
        args.html.parent.mkdir(parents=True, exist_ok=True)
        args.html.write_text(build_html_report(repo, scored, wave_for_html), encoding="utf-8")
        print(f"Wrote HTML matrix to {args.html}")

    if args.tiers:
        ladders = load_ladders()
        if args.format == "json":
            rows = []
            for it in scored:
                prop = propose_tier(it, ladders=ladders, seats=seats)
                rows.append({
                    **asdict(it),
                    "tier": prop.tier,
                    "tier_floor": prop.floor,
                    "tier_reason": prop.reason,
                    "proposed_provider": prop.provider,
                    "proposed_model": prop.model,
                    "owner_tier": owner_labels.get(it.number),
                })
            print(json.dumps(rows, indent=2))
        else:
            print(format_tiers_table(scored, ladders=ladders, labels=owner_labels))
        return 0

    if args.pick is not None:
        wave = pick_wave(scored, args.pick, args.mix, seats)
        if args.format == "json":
            print(
                json.dumps(
                    [
                        {
                            "slot": e["slot"],
                            "tier": e["tier"],
                            "tier_floor": e["tier_floor"],
                            "tier_reason": e["tier_reason"],
                            "proposed_provider": e["proposed_provider"],
                            "proposed_model": e["proposed_model"],
                            **asdict(e["issue"]),
                        }
                        for e in wave
                    ],
                    indent=2,
                )
            )
        else:
            print(format_wave_table(wave))
        return 0

    display = scored if args.include_inactive else [it for it in scored if it.status == "runnable"]
    if args.top is not None:
        display = display[: args.top]
    elif not args.all and not args.html:
        display = display[:15]

    if args.top is not None or args.all or not args.html:
        if args.format == "json":
            print(json.dumps([asdict(it) for it in display], indent=2))
        else:
            print(format_issue_table(display, include_status=args.include_inactive))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
