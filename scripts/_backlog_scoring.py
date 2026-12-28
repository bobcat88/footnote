"""Scoring and wave picking: dependencies, areas, scores and the disjoint wave."""

from __future__ import annotations

import re
from collections import defaultdict

from _backlog_model import CONF_MULT, INACTIVE_LANES, ScoredIssue
from _backlog_tiers import load_ladders, propose_tier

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
    "skills",
    "security",
    "docs",
)
DEP_CLAUSE_RE = re.compile(
    r"(?im)(?:depends(?:\s+on)?|blocked\s+by)\s*(?::\s*([^\n]+)|((?:\s*#\d+(?:\s*[,/&]\s*|\s+and\s+)?)+))"
)
ISSUE_NUM_RE = re.compile(r"#(\d+)")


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
                    confidential=bool(row.get("confidential", False)),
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
                confidential=bool(row.get("confidential", False)),
            )
        )

    scored.sort(key=lambda it: (0 if "bug" in it.labels else 1, -it.score, -(it.val or 0), -(it.spd or 0), it.number))
    return scored, epics


def pick_wave(
    items: list[ScoredIssue],
    n: int,
    mix: str | None = None,
    seats: tuple[str, ...] | None = None,
    blast: dict[int, int] | None = None,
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
        return _annotate_tiers(picked, seats, blast)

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

    return _annotate_tiers(picked, seats, blast)


def _annotate_tiers(
    picked: list[dict], seats: tuple[str, ...] | None, blast: dict[int, int] | None = None
) -> list[dict]:
    ladders = load_ladders()
    blast_map = blast or {}
    for entry in picked:
        it = entry["issue"]
        prop = propose_tier(it, ladders=ladders, seats=seats, blast_radius=blast_map.get(it.number))
        entry["tier"] = prop.tier
        entry["tier_floor"] = prop.floor
        entry["tier_reason"] = prop.reason
        entry["proposed_provider"] = prop.provider
        entry["proposed_model"] = prop.model
        entry["named_paths"] = prop.named_paths
        entry["blast_radius"] = prop.blast_radius
        entry["tier_signals"] = prop.signals
    return picked
