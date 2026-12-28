"""Records and label rules shared by the backlog ranking modules."""

from __future__ import annotations

from dataclasses import dataclass, field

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
    confidential: bool = False


@dataclass
class TierProposal:
    tier: str  # mechanical | executor | reasoning
    floor: bool
    reason: str
    provider: str
    model: str
    named_paths: int = 0
    blast_radius: int | None = None
    signals: list[str] = field(default_factory=list)
