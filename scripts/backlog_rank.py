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
    python scripts/backlog_rank.py --pick 4 --mix 3+1 [--blast-radius-json FILE | --code-root DIR] [--project group/name]
    python scripts/backlog_rank.py --tiers [--blast-radius-json FILE | --code-root DIR] [--project group/name]
    python scripts/backlog_rank.py --record-merged --routing-log FILE [--mrs-input FILE] [--dry-run] [--project group/name]
    python scripts/backlog_rank.py --html matrix.html [--project group/name]

`--project` defaults to the `origin` remote; `--repo` is a deprecated alias. Reads are public;
writes (`--bootstrap-labels`, `--apply-json`) need GITLAB_TOKEN (or glab / a git credential).
Epics are issues labelled `epic`; they are excluded from ranking. Children point at their epic
with `Parent: #N` in the description (as the migrated backlog does), so no extra API call is needed.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import html
import json
import math
import os
import re
import shutil
import subprocess
import sys
from collections import defaultdict
from collections.abc import Callable
from dataclasses import asdict, dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import quote

from agent_metrics import parse_signature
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
        "mechanical": "gemini-helium (low)",
        "executor": "gemini-helium (low)",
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

# Structural difficulty thresholds mirrored from crates/fellowship/src/routing_classify.rs (#263).
BLAST_RADIUS_REASONING = 15
BLAST_RADIUS_EXECUTOR = 5
NAMED_PATHS_REASONING = 6
NAMED_PATHS_EXECUTOR = 2
CODE_IMPACT_TIMEOUT_S = 20
MAX_IMPACT_SYMBOLS = 8
PATH_EXTS = frozenset(
    {"rs", "py", "md", "json", "toml", "js", "jsx", "mjs", "ts", "tsx", "sh", "ps1", "yml", "yaml", "css", "html"}
)
BACKTICK_RE = re.compile(r"`([^`\n]{1,200})`")
SYMBOL_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*(?:\(\))?$")

# Routing log schema and rotation constants mirrored from crates/core/src/routing.rs (#266, #267, #469).
DECISION_FIELDS = (
    "kind",
    "decision_id",
    "ts_ms",
    "session",
    "client",
    "task_sha256",
    "task_len",
    "provider",
    "provider_source",
    "tier",
    "floor",
    "advisory",
    "chosen_model",
    "used_model",
    "seat",
    "reason",
    "shadow",
)
OUTCOME_FIELDS = (
    "kind",
    "decision_id",
    "ts_ms",
    "model_used",
    "task_class",
    "turns",
    "retries",
    "escalations",
    "escalated_to",
    "billed",
    "cost_source",
    "resolved",
    "signal",
    "confidence",
    "low_confidence",
)
MAX_LOG_BYTES = 16 * 1024 * 1024
MAX_LINE_BYTES = 4 * 1024 * 1024
MR_LINK_CLAUSE_RE = re.compile(
    r"(?i)\b(?:close[sd]?|closing|fix(?:e[sd]|ing)?|resolve[sd]?|resolving|relates?\s+to)"
    r"\s*:?((?:\s*#\d+(?:\s*[,/&]\s*|\s+and\s+)?)+)"
)
BRANCH_ISSUE_RE = re.compile(r"^[a-z]+/(\d+)-")
REVERT_RE = re.compile(r'(?i)^(?:revert(?:\([^)]*\))?!?:\s|Revert ")')
FIX_TITLE_RE = re.compile(r"(?i)^fix(?:\(|!|:)")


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
    named_paths: int = 0
    blast_radius: int | None = None
    signals: list[str] = field(default_factory=list)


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


def tier_agreement(
    items: list[ScoredIssue],
    labels: dict[int, str],
    ladders: dict | None = None,
    blast: dict[int, int] | None = None,
) -> tuple[int, int]:
    """Return (agreeing, reviewed) over open issues that carry an owner label."""
    reviewed = [it for it in items if it.number in labels]
    blast_map = blast or {}
    agree = sum(
        1
        for it in reviewed
        if propose_tier(it, ladders=ladders, blast_radius=blast_map.get(it.number)).tier == labels[it.number]
    )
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


def extract_named_refs(body: str) -> tuple[list[str], list[str]]:
    """Extract unique backticked file paths and code-shaped symbols from an issue body."""
    cleaned = _strip_issue_boilerplate(body)
    if not cleaned:
        return [], []
    paths: list[str] = []
    symbols: list[str] = []
    seen_paths: set[str] = set()
    seen_symbols: set[str] = set()

    for span in BACKTICK_RE.findall(cleaned):
        raw = span.strip()
        if not raw or raw.startswith("-") or any(ch.isspace() for ch in raw):
            continue
        if "://" in raw:
            continue

        is_path = "/" in raw
        if not is_path and "." in raw:
            stem, ext = raw.rsplit(".", 1)
            if stem and ext.lower() in PATH_EXTS:
                is_path = True

        if is_path:
            if raw not in seen_paths:
                seen_paths.add(raw)
                paths.append(raw)
            continue

        if not SYMBOL_RE.match(raw):
            continue
        has_camel = any(ch.isupper() for ch in raw[1:]) and any(ch.islower() for ch in raw)
        is_code_shaped = "::" in raw or "_" in raw or raw.endswith("()") or has_camel
        if not is_code_shaped:
            continue
        sym = raw[:-2] if raw.endswith("()") else raw
        sym = sym.rsplit("::", 1)[-1]
        if sym and sym not in seen_symbols:
            seen_symbols.add(sym)
            symbols.append(sym)

    return paths, symbols


def load_blast_radius_json(path: Path) -> dict[int, int]:
    """Load an issue-number -> blast_radius JSON map (`null` entries are ignored)."""
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise SystemExit(f"--blast-radius-json: {exc}") from exc
    if not isinstance(raw, dict):
        raise SystemExit("--blast-radius-json: root must be a JSON object mapping issue numbers to integers")
    out: dict[int, int] = {}
    for key, val in raw.items():
        if not isinstance(key, str) or not key.isdigit():
            raise SystemExit(f"--blast-radius-json: invalid issue number key {key!r}")
        if val is None:
            continue
        if isinstance(val, bool) or not isinstance(val, int) or val < 0:
            raise SystemExit(f"--blast-radius-json: issue #{key} radius must be a non-negative integer or null")
        out[int(key)] = val
    return out


def code_impact_radius(
    symbols: list[str],
    code_root: Path,
    footnote_bin: str | None,
    runner: Callable[..., subprocess.CompletedProcess] = subprocess.run,
) -> int | None:
    """Compute union impacted-file count across named symbols via `footnote code-impact`."""
    if not footnote_bin or not symbols:
        return None
    impacted: set[str] = set()
    resolved_any = False
    env = {**os.environ, "FOOTNOTE_CODE_AUTOSYNC": "0"}
    for sym in symbols[:MAX_IMPACT_SYMBOLS]:
        cmd = [footnote_bin, "code-impact", sym, "--root", str(code_root), "--depth", "2", "--limit", "200"]
        try:
            proc = runner(
                cmd,
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=CODE_IMPACT_TIMEOUT_S,
                check=False,
                env=env,
            )
        except FileNotFoundError:
            break
        except (OSError, subprocess.SubprocessError):
            continue
        if proc.returncode != 0 or not proc.stdout:
            continue
        try:
            payload = json.loads(proc.stdout)
        except json.JSONDecodeError:
            continue
        if not isinstance(payload, dict):
            continue
        sym_files: set[str] = set()
        found = payload.get("found")
        if isinstance(found, list):
            for entry in found:
                if isinstance(entry, dict) and isinstance(entry.get("path"), str) and entry["path"]:
                    sym_files.add(entry["path"].replace("\\", "/"))
        files = payload.get("files")
        if isinstance(files, list):
            for entry in files:
                if isinstance(entry, str) and entry:
                    sym_files.add(entry.replace("\\", "/"))
                elif isinstance(entry, dict) and isinstance(entry.get("path"), str) and entry["path"]:
                    sym_files.add(entry["path"].replace("\\", "/"))
        if sym_files or (isinstance(found, list) and len(found) > 0):
            resolved_any = True
            impacted.update(sym_files)
    return len(impacted) if resolved_any else None


def blast_radii(
    items: list[ScoredIssue],
    *,
    json_path: Path | None = None,
    code_root: Path | None = None,
    footnote_bin: str | None = None,
    runner: Callable[..., subprocess.CompletedProcess] = subprocess.run,
) -> dict[int, int]:
    """Resolve per-issue blast radius from JSON overrides or local `footnote code-impact`."""
    if json_path is not None:
        return load_blast_radius_json(json_path)
    if code_root is None:
        return {}
    binary = footnote_bin if footnote_bin is not None else shutil.which("footnote")
    if not binary:
        print("note: footnote binary not found; blast radius skipped", file=sys.stderr)
        return {}
    missing_bin = False

    def _tracked_runner(*args, **kwargs):
        nonlocal missing_bin
        try:
            return runner(*args, **kwargs)
        except FileNotFoundError:
            missing_bin = True
            raise

    out: dict[int, int] = {}
    for it in items:
        _, symbols = extract_named_refs(it.body)
        if not symbols:
            continue
        radius = code_impact_radius(symbols, code_root, binary, runner=_tracked_runner)
        if missing_bin:
            print("note: footnote binary not found; blast radius skipped", file=sys.stderr)
            break
        if radius is not None:
            out[it.number] = radius
    return out


def propose_tier(
    issue: ScoredIssue,
    body: str = "",
    ladders: dict | None = None,
    seats: tuple[str, ...] | None = None,
    blast_radius: int | None = None,
) -> TierProposal:
    """Propose a difficulty tier and advisory provider/model for an issue (shadow mode)."""
    active_ladders = ladders if ladders is not None else load_ladders()
    text_body = body if body else issue.body
    cleaned = _strip_issue_boilerplate(text_body)
    scope_prob = _section_text(cleaned, ("problem", "scope")) or cleaned
    paths, symbols = extract_named_refs(text_body)
    named_count = len(paths) + len(symbols)
    labels_set = set(issue.labels)
    title_lower = issue.title.lower()
    title_words = set(re.findall(r"[a-z0-9-]+", title_lower))
    scope_lower = scope_prob.lower()
    scope_words = set(re.findall(r"[a-z0-9-]+", scope_lower))
    is_docs = "docs" in labels_set or title_lower.startswith("docs")
    signals: list[str] = []

    def _finish(tier: str, floor: bool, reason: str) -> TierProposal:
        provider, model = _select_provider_model(issue.labels, tier, active_ladders, seats)
        return TierProposal(
            tier=tier,
            floor=floor,
            reason=reason,
            provider=provider,
            model=model,
            named_paths=named_count,
            blast_radius=blast_radius,
            signals=list(signals),
        )

    for lbl in issue.labels:
        if lbl in FLOOR_LABELS:
            signals.append(f"guardrail_floor:{lbl}")
            return _finish("reasoning", True, f"guardrail floor: label `{lbl}`")
    if cue := _hit_cue(TITLE_FLOOR_CUES, title_lower, title_words):
        signals.append(f"guardrail_floor:{cue}")
        return _finish("reasoning", True, f"guardrail floor: `{cue}`")
    if not is_docs:
        if cue := _hit_cue(BODY_FLOOR_CUES, scope_lower, scope_words):
            signals.append(f"guardrail_floor:{cue}")
            return _finish("reasoning", True, f"guardrail floor: `{cue}`")
        if ("long-lived token" in title_lower or "secret" in scope_words) and "ci" in title_words:
            signals.append("guardrail_floor:secret")
            return _finish("reasoning", True, "guardrail floor: `secret`")

    # Collect structural escalation signals (#263): blast radius takes priority over named paths.
    reasoning_struct_reason: str | None = None
    executor_struct_reason: str | None = None
    if blast_radius is not None:
        if blast_radius >= BLAST_RADIUS_REASONING:
            signals.append(f"blast_radius_reasoning:{blast_radius}")
            reasoning_struct_reason = f"high blast radius ({blast_radius} >= {BLAST_RADIUS_REASONING})"
        elif blast_radius >= BLAST_RADIUS_EXECUTOR:
            signals.append(f"blast_radius_executor:{blast_radius}")
            executor_struct_reason = f"moderate blast radius ({blast_radius} >= {BLAST_RADIUS_EXECUTOR})"
    if named_count >= NAMED_PATHS_REASONING:
        signals.append(f"named_paths_reasoning:{named_count}")
        if reasoning_struct_reason is None:
            reasoning_struct_reason = f"many named paths ({named_count} >= {NAMED_PATHS_REASONING})"
    elif named_count >= NAMED_PATHS_EXECUTOR:
        signals.append(f"named_paths_executor:{named_count}")
        if executor_struct_reason is None:
            executor_struct_reason = f"multiple named paths ({named_count} >= {NAMED_PATHS_EXECUTOR})"

    if issue.conf == "low":
        signals.append("conf:low")
        return _finish("reasoning", False, "low confidence (conf:low)")
    if issue.spd in (1, 2):
        signals.append(f"spd:{issue.spd}")
        return _finish("reasoning", False, f"low speed (spd:{issue.spd})")
    if issue.lane in ("research", "epic") or "lane:research" in labels_set or "lane:epic" in labels_set:
        lane_name = issue.lane or "research"
        signals.append(f"lane:{lane_name}")
        return _finish("reasoning", False, f"lane:{lane_name}")
    if _has_open_questions(cleaned):
        signals.append("open_questions")
        return _finish("reasoning", False, "open questions")

    if cue := _hit_cue(TITLE_REASONING_CUES, title_lower, title_words):
        signals.append(f"reasoning_cue:{cue}")
        return _finish("reasoning", False, f"reasoning cue: `{cue}`")
    if cue := _hit_cue(SCOPE_REASONING_CUES, scope_lower, scope_words):
        signals.append(f"reasoning_cue:{cue}")
        return _finish("reasoning", False, f"reasoning cue: `{cue}`")
    if len(scope_prob) > LONG_SCOPE_CHARS:
        signals.append(f"long_scope_chars:{len(scope_prob)}")
        return _finish("reasoning", False, f"large scope ({len(scope_prob)} chars)")

    if reasoning_struct_reason is not None:
        return _finish("reasoning", False, reasoning_struct_reason)
    if executor_struct_reason is not None:
        return _finish("executor", False, executor_struct_reason)

    mech_cue = _hit_cue(MECHANICAL_CUES, title_lower, title_words)
    if (issue.spd or 0) >= 4 and issue.conf == "high" and (mech_cue or is_docs or len(scope_prob) < 500):
        why = f"mechanical cue: `{mech_cue}`" if mech_cue else ("quick-win docs" if is_docs else f"quick-win (spd:{issue.spd}, conf:high)")
        signals.append(f"mechanical_cue:{mech_cue}" if mech_cue else ("quick_win_docs" if is_docs else "quick_win"))
        return _finish("mechanical", False, why)
    if (issue.spd or 0) >= 5 and issue.conf == "high":
        signals.append("trivial")
        return _finish("mechanical", False, f"trivial (spd:{issue.spd}, conf:high)")
    if mech_cue and len(scope_prob) < 300 and (issue.spd or 0) >= 3:
        signals.append(f"mechanical_cue:{mech_cue}")
        return _finish("mechanical", False, f"mechanical cue: `{mech_cue}`")

    signals.append("default_executor")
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


def normalize_issue(row: dict) -> dict:
    """Map a GitLab issue payload to the shape compute_scores expects."""
    return {
        "number": int(row["iid"]),
        "title": row["title"],
        "labels": [str(lbl) for lbl in row.get("labels", [])],
        "body": row.get("description") or "",
        "url": row.get("web_url", ""),
    }


def fetch_open_issues(project: str, client: GitLab | None = None, limit: int | None = None) -> list[dict]:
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
    items: list[ScoredIssue],
    ladders: dict | None = None,
    labels: dict[int, str] | None = None,
    blast: dict[int, int] | None = None,
    seats: tuple[str, ...] | None = None,
) -> str:
    if not items:
        return "No matching issues."
    active_ladders = ladders if ladders is not None else load_ladders()
    blast_map = blast or {}
    header = (
        f"{'#':>4}  {'Tier':10}  {'Floor':5}  {'Blast':>5}  {'Spd':>3} {'Conf':4}  {'Area':15}  "
        f"{'Provider / Model':32}  {'Reason':28}  {'Owner':10}  Title"
    )
    owner_labels = labels or {}
    lines = [header, "-" * len(header)]
    for it in items:
        prop = propose_tier(it, ladders=active_ladders, seats=seats, blast_radius=blast_map.get(it.number))
        spd_s = str(it.spd) if it.spd is not None else "-"
        conf_s = (it.conf or "-")[:4]
        floor_s = "yes" if prop.floor else "-"
        blast_s = str(prop.blast_radius) if prop.blast_radius is not None else "-"
        pm_s = f"{prop.provider}/{prop.model}"
        lines.append(
            f"#{it.number:<4} {prop.tier:10}  {floor_s:5}  {blast_s:>5}  {spd_s:>3} {conf_s:4}  {it.area:15}  "
            f"{pm_s:32}  {prop.reason[:28]:28}  {owner_labels.get(it.number, '-'):10}  {it.title}"
        )
    agree, reviewed = tier_agreement(items, owner_labels, active_ladders, blast=blast_map)
    if reviewed:
        lines.append(f"Owner-reviewed: {reviewed} of {len(items)}; proposal agrees on {agree} ({agree / reviewed:.0%}).")
    else:
        lines.append(f"Owner-reviewed: 0 of {len(items)}; record corrections in docs/routing/tier-labels.json.")
    return "\n".join(lines)


def resolve_outcome(
    tests_passed: bool | None = None,
    build_passed: bool | None = None,
    user_reprompted: bool | None = None,
    escalated: bool = False,
) -> dict:
    """Derive outcome status, signal, and confidence in trust order (mirrors crates/core/src/routing.rs)."""
    if tests_passed is not None:
        return {
            "resolved": bool(tests_passed),
            "signal": "tests_green" if tests_passed else "tests_failed",
            "confidence": "high",
            "low_confidence": False,
        }
    if build_passed is not None:
        return {
            "resolved": bool(build_passed),
            "signal": "build_green" if build_passed else "build_failed",
            "confidence": "high",
            "low_confidence": False,
        }
    if escalated:
        resolved, signal = False, "escalated"
    elif user_reprompted is True:
        resolved, signal = False, "reprompted"
    elif user_reprompted is False:
        resolved, signal = True, "no_reprompt"
    else:
        resolved, signal = True, "no_escalation"
    return {
        "resolved": resolved,
        "signal": signal,
        "confidence": "low",
        "low_confidence": True,
    }


def _parse_utc_iso(value: object) -> datetime | None:
    if not isinstance(value, str):
        return None
    text = value.strip()
    if not text:
        return None
    if text.endswith(("Z", "z")):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        return dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)


def normalize_mr(row: dict) -> dict | None:
    """Normalize a raw GitLab merge-request payload for merged-MR outcome classification."""
    if not isinstance(row, dict):
        return None
    iid = row.get("iid")
    if isinstance(iid, bool) or not isinstance(iid, int) or iid <= 0:
        return None
    if row.get("state") != "merged":
        return None
    merged_at = _parse_utc_iso(row.get("merged_at"))
    if merged_at is None:
        return None
    updated_at = _parse_utc_iso(row.get("updated_at")) or merged_at

    title = str(row.get("title") or "")
    body = str(row.get("description") if row.get("description") is not None else (row.get("body") or ""))
    source_branch = str(row.get("source_branch") or "")
    labels = [
        lbl["name"] if isinstance(lbl, dict) else str(lbl)
        for lbl in (row.get("labels") or [])
        if lbl
    ]

    issues: list[int] = []
    seen_issues: set[int] = set()
    for match in MR_LINK_CLAUSE_RE.finditer(f"{title}\n{body}"):
        for num_str in ISSUE_NUM_RE.findall(match.group(1)):
            num = int(num_str)
            if num not in seen_issues:
                seen_issues.add(num)
                issues.append(num)
    branch_match = BRANCH_ISSUE_RE.match(source_branch)
    if branch_match:
        num = int(branch_match.group(1))
        if num not in seen_issues:
            seen_issues.add(num)
            issues.append(num)

    shas: list[str] = []
    seen_shas: set[str] = set()
    for key in ("merge_commit_sha", "squash_commit_sha", "sha"):
        raw_sha = row.get(key)
        if isinstance(raw_sha, str):
            cleaned_sha = raw_sha.strip().lower()
            if len(cleaned_sha) >= 8 and cleaned_sha not in seen_shas:
                seen_shas.add(cleaned_sha)
                shas.append(cleaned_sha)

    return {
        "number": iid,
        "title": title,
        "body": body,
        "url": str(row.get("web_url") or row.get("url") or ""),
        "labels": labels,
        "source_branch": source_branch,
        "merged_at": merged_at,
        "updated_at": updated_at,
        "issues": issues,
        "shas": shas,
    }


def load_mrs_input(path: Path) -> list[dict]:
    """Load raw GitLab MR payloads from an offline JSON list or `{"merge_requests": [...]}`."""
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise SystemExit(f"--mrs-input: {exc}") from exc
    if isinstance(raw, list):
        return raw
    if isinstance(raw, dict) and isinstance(raw.get("merge_requests"), list):
        return raw["merge_requests"]
    raise SystemExit('--mrs-input: expected a JSON list or {"merge_requests": [...]}')


def fetch_merged_mrs(
    project: str,
    client: GitLab | None = None,
    limit: int = 200,
    since_days: int = 60,
    now: datetime | None = None,
) -> list[dict]:
    """Fetch merged MRs updated within `since_days`, newest first, normalized."""
    client = client or GitLab()
    ref_now = now if now is not None else datetime.now(timezone.utc)
    updated_after = (ref_now - timedelta(days=since_days)).isoformat().replace("+00:00", "Z")
    rows = client.paginate(
        f"/projects/{project_ref(project)}/merge_requests",
        {
            "state": "merged",
            "scope": "all",
            "order_by": "updated_at",
            "sort": "desc",
            "updated_after": updated_after,
        },
        limit=limit,
    )
    return [m for r in rows if (m := normalize_mr(r)) is not None]


def _mentions_mr(text: str, mr_number: int) -> bool:
    return re.search(rf"(?<!\w)!{mr_number}\b", text) is not None


def _is_revert_of(candidate: dict, target: dict) -> bool:
    if candidate["number"] == target["number"]:
        return False
    if not REVERT_RE.match(candidate["title"].strip()):
        return False
    if candidate["merged_at"] <= target["merged_at"]:
        return False
    cand_text = f"{candidate['title']}\n{candidate['body']}"
    cand_lower = cand_text.lower()
    if any(sha[:8] in cand_lower for sha in target["shas"]):
        return True
    if _mentions_mr(cand_text, target["number"]):
        return True
    return candidate["title"].strip() == f'Revert "{target["title"].strip()}"'


def _is_fix_followup(candidate: dict, target: dict, rework_window: timedelta) -> bool:
    if candidate["number"] == target["number"]:
        return False
    if not FIX_TITLE_RE.match(candidate["title"].strip()):
        return False
    delta = candidate["merged_at"] - target["merged_at"]
    if not (timedelta(0) < delta <= rework_window):
        return False
    if set(target["issues"]) & set(candidate["issues"]):
        return True
    return _mentions_mr(f"{candidate['title']}\n{candidate['body']}", target["number"])


def classify_merged(
    mrs: list[dict],
    now: datetime,
    rework_days: int = 14,
    limit_hit: bool = False,
) -> list[dict]:
    """Classify normalized merged MRs into resolved, reworked, pending, revert, or unjudged."""
    rework_window = timedelta(days=rework_days)
    cutoff = min((m["updated_at"] for m in mrs), default=None) if limit_hit else None
    out: list[dict] = []

    for mr in sorted(mrs, key=lambda m: (m["merged_at"], m["number"])):
        if REVERT_RE.match(mr["title"].strip()):
            out.append({**mr, "status": "revert", "status_reason": "revert MR"})
            continue

        reverter = next((cand for cand in mrs if _is_revert_of(cand, mr)), None)
        if reverter is not None:
            out.append({**mr, "status": "reworked", "status_reason": f"reverted by !{reverter['number']}"})
            continue

        fixer = next((cand for cand in mrs if _is_fix_followup(cand, mr, rework_window)), None)
        if fixer is not None:
            out.append({**mr, "status": "reworked", "status_reason": f"fix follow-up !{fixer['number']}"})
            continue

        if limit_hit and cutoff is not None and mr["merged_at"] <= cutoff:
            out.append({**mr, "status": "unjudged", "status_reason": "truncated by --mr-limit"})
            continue

        if (now - mr["merged_at"]) < rework_window:
            out.append({**mr, "status": "pending", "status_reason": f"within {rework_days}d rework window"})
            continue

        out.append({**mr, "status": "resolved", "status_reason": f"no rework within {rework_days}d"})

    return out


def _synthetic_issue_from_mr(mr: dict) -> ScoredIssue:
    area, bench_only = extract_area(mr["labels"])
    val_raw = _extract_scoped_label(mr["labels"], "val:")
    spd_raw = _extract_scoped_label(mr["labels"], "spd:")
    conf = _extract_scoped_label(mr["labels"], "conf:")
    lane = _extract_scoped_label(mr["labels"], "lane:")
    return ScoredIssue(
        number=mr["issues"][0] if mr["issues"] else mr["number"],
        title=mr["title"],
        url=mr["url"],
        labels=list(mr["labels"]),
        area=area,
        is_bench_only=bench_only,
        val=int(val_raw) if val_raw and val_raw.isdigit() else None,
        spd=int(spd_raw) if spd_raw and spd_raw.isdigit() else None,
        conf=conf if conf in CONF_MULT else None,
        lane=lane,
        body=mr["body"],
    )


def build_routing_records(
    project: str,
    classified: list[dict],
    now: datetime,
    issues_by_num: dict[int, ScoredIssue] | None = None,
    ladders: dict | None = None,
    seats: tuple[str, ...] | None = None,
    blast: dict[int, int] | None = None,
) -> tuple[list[tuple[dict, dict]], list[dict]]:
    """Build `#267` `(decision, outcome)` record pairs and safe display rows for classified MRs."""
    active_ladders = ladders if ladders is not None else load_ladders()
    issue_map = issues_by_num or {}
    blast_map = blast or {}
    proj_hash = hashlib.sha256(project.encode("utf-8")).hexdigest()[:8]
    ts_ms = int(now.timestamp() * 1000)

    pairs: list[tuple[dict, dict]] = []
    rows: list[dict] = []

    for mr in classified:
        linked_num = next((n for n in mr["issues"] if n in issue_map), mr["issues"][0] if mr["issues"] else None)
        status = mr["status"]
        if status not in ("resolved", "reworked"):
            rows.append(
                {
                    "mr": mr["number"],
                    "issue": linked_num,
                    "status": status,
                    "tier": None,
                    "provider": None,
                    "model": None,
                    "decision_id": None,
                    "reason": mr["status_reason"],
                }
            )
            continue

        target_issue = issue_map.get(linked_num) if linked_num is not None else None
        if target_issue is None:
            target_issue = _synthetic_issue_from_mr(mr)
        radius = blast_map.get(linked_num) if linked_num is not None else None
        prop = propose_tier(target_issue, ladders=active_ladders, seats=seats, blast_radius=radius)
        decision_id = f"mr-{proj_hash}-{mr['number']}"

        task_bytes = f"{target_issue.title}\n\n{target_issue.body}".encode("utf-8")
        task_sha256 = hashlib.sha256(task_bytes).hexdigest()
        sig = parse_signature(mr["body"])
        used_model = sig[1].strip() or None if sig is not None else None
        advisory = bool(active_ladders.get(prop.provider, {}).get("advisory_only"))

        decision = {
            "kind": "decision",
            "decision_id": decision_id,
            "ts_ms": ts_ms,
            "session": None,
            "client": "backlog_rank",
            "task_sha256": task_sha256,
            "task_len": len(task_bytes),
            "provider": prop.provider,
            "provider_source": None,
            "tier": prop.tier,
            "floor": prop.floor,
            "advisory": advisory,
            "chosen_model": prop.model,
            "used_model": used_model,
            "seat": prop.provider,
            "reason": f"backlog_rank retro shadow: {prop.reason}",
            "shadow": True,
        }
        outcome_sig = resolve_outcome(
            tests_passed=None,
            build_passed=None,
            user_reprompted=(status == "reworked"),
            escalated=False,
        )
        outcome = {
            "kind": "outcome",
            "decision_id": decision_id,
            "ts_ms": ts_ms,
            "model_used": used_model,
            "task_class": prop.tier,
            "turns": 1,
            "retries": 0,
            "escalations": 0,
            "escalated_to": None,
            "billed": {},
            "cost_source": "billed",
            **outcome_sig,
        }
        pairs.append((decision, outcome))
        rows.append(
            {
                "mr": mr["number"],
                "issue": linked_num,
                "status": status,
                "tier": prop.tier,
                "provider": prop.provider,
                "model": prop.model,
                "decision_id": decision_id,
                "reason": mr["status_reason"],
            }
        )

    return pairs, rows


def _reject_routing_symlinks(path: Path) -> None:
    for candidate in (path, Path(f"{path}.1"), Path(f"{path}.lock")):
        if candidate.is_symlink():
            raise SystemExit(f"refusing symlink routing log path: {candidate}")


def _scan_routing_log(path: Path) -> tuple[set[str], set[str]]:
    """Stream `<path>.1` then `<path>` collecting seen `decision_id` sets by record kind."""
    _reject_routing_symlinks(path)
    seen_decisions: set[str] = set()
    seen_outcomes: set[str] = set()
    for generation in (Path(f"{path}.1"), path):
        if not generation.exists():
            continue
        with open(generation, "rb") as fh:
            while True:
                raw = fh.readline(MAX_LINE_BYTES + 1)
                if not raw:
                    break
                if len(raw) > MAX_LINE_BYTES:
                    if not raw.endswith(b"\n"):
                        while True:
                            chunk = fh.readline(65536)
                            if not chunk or chunk.endswith(b"\n"):
                                break
                    continue
                try:
                    text = raw.decode("utf-8").strip()
                except UnicodeDecodeError:
                    continue
                if not text:
                    continue
                try:
                    obj = json.loads(text)
                except json.JSONDecodeError:
                    continue
                if not isinstance(obj, dict):
                    continue
                kind = obj.get("kind")
                did = obj.get("decision_id")
                if isinstance(did, str) and did:
                    if kind == "decision":
                        seen_decisions.add(did)
                    elif kind == "outcome":
                        seen_outcomes.add(did)
    return seen_decisions, seen_outcomes


@contextlib.contextmanager
def _lock_routing_log(lock_path: Path):
    if lock_path.is_symlink():
        raise SystemExit(f"refusing symlink routing log path: {lock_path}")
    fd = os.open(str(lock_path), os.O_RDWR | os.O_CREAT, 0o600)
    locked = False
    try:
        if os.name == "nt":
            # shortcut: msvcrt.locking locks byte 0; interop with Rust's LockFileEx on Windows is unverified.
            import msvcrt

            try:
                os.lseek(fd, 0, os.SEEK_SET)
                msvcrt.locking(fd, msvcrt.LK_LOCK, 1)
                locked = True
            except OSError as exc:
                raise SystemExit("routing log busy") from exc
        else:
            import fcntl

            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                locked = True
            except OSError as exc:
                raise SystemExit("routing log busy") from exc
        yield
    finally:
        if locked:
            if os.name == "nt":
                import msvcrt

                try:
                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
                except OSError:
                    pass
            else:
                import fcntl

                try:
                    fcntl.flock(fd, fcntl.LOCK_UN)
                except OSError:
                    pass
        os.close(fd)


def _rotate_if_full(live: Path, backup: Path, max_bytes: int) -> None:
    try:
        size = live.stat().st_size
    except FileNotFoundError:
        return
    if size <= 0 or size < max_bytes:
        return
    if backup.is_symlink():
        raise SystemExit(f"refusing symlink routing log path: {backup}")
    try:
        os.replace(live, backup)
    except OSError as exc:
        if os.name == "nt" and (isinstance(exc, PermissionError) or getattr(exc, "winerror", None) in (5, 32, 33)):
            return
        raise


def append_routing_records(
    path: Path,
    pairs: list[tuple[dict, dict]],
    max_bytes: int = MAX_LOG_BYTES,
) -> tuple[int, int]:
    """Safely append deduplicated `(decision, outcome)` pairs to `routing.jsonl` with locking and rotation."""
    live = Path(path)
    backup = Path(f"{live}.1")
    lock_file = Path(f"{live}.lock")
    _reject_routing_symlinks(live)
    live.parent.mkdir(parents=True, exist_ok=True)

    recorded = 0
    already_recorded = 0
    with _lock_routing_log(lock_file):
        _reject_routing_symlinks(live)
        seen_decisions, seen_outcomes = _scan_routing_log(live)
        for dec, out in pairs:
            did = out["decision_id"]
            if did in seen_outcomes:
                already_recorded += 1
                continue
            _rotate_if_full(live, backup, max_bytes)
            to_write = [out] if did in seen_decisions else [dec, out]
            for rec in to_write:
                payload = (json.dumps(rec, separators=(",", ":"), ensure_ascii=False) + "\n").encode("utf-8")
                with open(live, "a+b") as fh:
                    fh.seek(0, os.SEEK_END)
                    if fh.tell() > 0:
                        fh.seek(-1, os.SEEK_END)
                        if fh.read(1) != b"\n":
                            fh.seek(0, os.SEEK_END)
                            fh.write(b"\n")
                    fh.seek(0, os.SEEK_END)
                    fh.write(payload)
                    fh.flush()
                    os.fsync(fh.fileno())
            seen_decisions.add(did)
            seen_outcomes.add(did)
            recorded += 1
    return recorded, already_recorded


def format_merged_table(rows: list[dict]) -> str:
    if not rows:
        return "No merged MRs found."
    header = (
        f"{'!MR':>6}  {'#Issue':>6}  {'Status':8}  {'Tier':10}  "
        f"{'Provider/Model':32}  {'decision_id':20}  Reason"
    )
    lines = [header, "-" * len(header)]
    for row in rows:
        mr_s = f"!{row['mr']}"
        issue_s = f"#{row['issue']}" if row["issue"] is not None else "-"
        tier_s = row["tier"] or "-"
        pm_s = f"{row['provider']}/{row['model']}" if row["provider"] and row["model"] else "-"
        did_s = row["decision_id"] or "-"
        lines.append(
            f"{mr_s:>6}  {issue_s:>6}  {row['status']:8}  {tier_s:10}  "
            f"{pm_s:32}  {did_s:20}  {row['reason']}"
        )
    return "\n".join(lines)


def _safe_http_url(url: str) -> str:
    """Return url if it uses http/https, else empty string (blocks javascript:/data:)."""
    cleaned = (url or "").strip()
    return cleaned if re.match(r"^https?://", cleaned, re.IGNORECASE) else ""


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
                "url": _safe_http_url(it.url),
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
        href = html.escape(_safe_http_url(it.url) or f"https://gitlab.com/{quote(repo, safe='/')}/-/issues/{it.number}", quote=True)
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
    c.addEventListener("click", () => {{ const u = safeUrl(d.url); if (u) window.open(u, "_blank", "noopener"); }});
    if (d.slot) add("text", {{ x:cx, y:cy - 11, fill:"#e6edf3", "text-anchor":"middle", "font-size":10, "font-weight":700 }}, `#${{d.number}}`);
  }}

  const tbody = document.getElementById("rows");
  tbody.innerHTML = vis.map(d => {{
    const url = escHtml(safeUrl(d.url) || "#");
    const slotTag = d.slot ? ` <strong>[${{escHtml(d.slot)}}]</strong>` : "";
    return `<tr><td><a class="ilink" href="${{url}}" target="_blank" rel="noopener">#${{d.number}}</a></td>`
      + `<td class="num"><b>${{d.score.toFixed(2)}}</b></td><td class="num">${{d.val}}</td><td class="num">${{d.spd}}</td>`
      + `<td>${{escHtml(d.conf)}}</td><td>${{escHtml(d.area)}}</td><td>${{escHtml(d.status)}}${{slotTag}}</td><td>${{escHtml(d.title)}}</td></tr>`;
  }}).join("");
}}

function escHtml(s) {{
  return String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;").replace(/'/g, "&#39;");
}}
function safeUrl(u) {{
  return typeof u === "string" && /^https?:\\/\\//i.test(u.trim()) ? u.trim() : "";
}}

function showDetail(d) {{
  const deps = d.open_deps.length ? `<br>Open deps: ${{d.open_deps.map(x => "#" + x).join(", ")}}` : "";
  const slot = d.slot ? `<br>Wave slot: <b>${{escHtml(d.slot)}}</b>` : "";
  const safe = safeUrl(d.url);
  document.getElementById("detail").innerHTML = `
    <h3>#${{d.number}} — ${{escHtml(d.title)}}</h3>
    <div style="font-size:13px;line-height:1.7">
      Score: <b>${{d.score.toFixed(2)}}</b> (val:${{d.val}} &times; spd:${{d.spd}} &times; ${{escHtml(d.conf)}}${{d.unblocks ? " &times; unblock+" + d.unblocks : ""}})<br>
      Area: <b>${{escHtml(d.area)}}</b><br>Status: <b>${{escHtml(d.status)}}</b>${{slot}}${{deps}}<br>
      ${{safe ? `<a class="ilink" href="${{escHtml(safe)}}" target="_blank" rel="noopener">Open on GitLab &rarr;</a>` : ""}}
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
    parser.add_argument("--dry-run", action="store_true", help="Preview --apply-json or --record-merged edits without writing")
    parser.add_argument("--untriaged", action="store_true", help="List open non-epic issues missing val:* or spd:*")
    parser.add_argument("--top", type=int, default=None, metavar="N", help="Print top N runnable issues")
    parser.add_argument("--all", action="store_true", help="Print all scored runnable issues")
    parser.add_argument("--include-inactive", action="store_true", help="Include blocked/dep-blocked/manual/deferred items")
    parser.add_argument("--pick", type=int, default=None, metavar="N", help="Pick an execution wave of N runnable issues")
    parser.add_argument("--mix", default=None, help="Wave mix rule: 'pure' or 'Q+B' (default: '3+1' when --pick 4)")
    parser.add_argument("--tiers", action="store_true", help="Print shadow-mode tier proposals for all open non-epic issues")
    parser.add_argument("--seats", default=None, help="Providers available now, comma-separated (anthropic,openai,google); wave and tier proposals use only these")
    parser.add_argument("--labels", type=Path, default=None, help="Owner tier labels JSON (default: docs/routing/tier-labels.json)")
    parser.add_argument("--blast-radius-json", type=Path, default=None, help="JSON map of issue number -> blast radius int (or null)")
    parser.add_argument("--code-root", type=Path, default=None, help="Repo root indexed with Footnote Code for `footnote code-impact` blast radius")
    parser.add_argument("--footnote-bin", default=None, help="Path to `footnote` binary for `--code-root` blast radius (default: PATH lookup)")
    parser.add_argument("--record-merged", action="store_true", help="Classify merged MRs and record #267 routing decision+outcome pairs")
    parser.add_argument("--mrs-input", type=Path, default=None, help="Offline JSON list or {\"merge_requests\": [...]} of raw GitLab MR payloads")
    parser.add_argument("--routing-log", type=Path, default=None, help="Target routing.jsonl path for --record-merged (required unless --dry-run)")
    parser.add_argument("--rework-days", type=int, default=14, metavar="N", help="Observation window in days for fix follow-up rework detection (default: 14)")
    parser.add_argument("--since-days", type=int, default=60, metavar="N", help="Lookback window in days for fetching merged MRs (default: 60)")
    parser.add_argument("--mr-limit", type=int, default=200, metavar="N", help="Maximum merged MRs to fetch from GitLab (default: 200)")
    parser.add_argument("--now", default=None, help="UTC ISO-8601 clock override for deterministic --record-merged runs")
    parser.add_argument("--html", type=Path, default=None, help="Write standalone 2D Value x Speed HTML matrix report")
    parser.add_argument("--format", choices=("table", "json"), default="table", help="Output format")
    args = parser.parse_args()

    now_dt: datetime | None = None
    if args.record_merged:
        if args.routing_log is None and not args.dry_run:
            raise SystemExit("--record-merged needs --routing-log PATH or --dry-run")
        if args.rework_days < 0:
            raise SystemExit("--rework-days must be >= 0")
        if args.since_days <= 0:
            raise SystemExit("--since-days must be > 0")
        if args.mr_limit <= 0:
            raise SystemExit("--mr-limit must be > 0")
        if args.now is not None:
            now_dt = _parse_utc_iso(args.now)
            if now_dt is None:
                raise SystemExit(f"--now: invalid ISO-8601 timestamp {args.now!r}")
        else:
            now_dt = datetime.now(timezone.utc)

    repo = args.project or ("offline" if (args.input or args.mrs_input) else detect_project(None))
    if args.bootstrap_labels:
        bootstrap_labels(repo)
        if not (args.apply_json or args.untriaged or args.record_merged or args.top or args.all or args.pick or args.html or args.tiers):
            return 0

    if args.input:
        raw_issues = json.loads(args.input.read_text(encoding="utf-8"))
    elif args.record_merged and args.mrs_input is not None:
        raw_issues = []
    else:
        raw_issues = fetch_open_issues(repo)

    if args.apply_json:
        if args.input:
            raise SystemExit("--apply-json cannot be used with offline --input")
        updated, skipped = apply_triage_json(repo, args.apply_json, raw_issues, dry_run=args.dry_run)
        print(f"apply-json complete: {updated} updated, {skipped} unchanged/skipped")
        if not (args.untriaged or args.record_merged or args.top or args.all or args.pick or args.html or args.tiers):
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

    blast = blast_radii(
        scored,
        json_path=args.blast_radius_json,
        code_root=args.code_root,
        footnote_bin=args.footnote_bin,
    )

    if args.record_merged:
        assert now_dt is not None
        if args.mrs_input is not None:
            raw_mrs = load_mrs_input(args.mrs_input)
            mrs = [m for r in raw_mrs if (m := normalize_mr(r)) is not None]
            skipped_raw = len(raw_mrs) - len(mrs)
            limit_hit = False
        else:
            mrs = fetch_merged_mrs(repo, limit=args.mr_limit, since_days=args.since_days, now=now_dt)
            skipped_raw = 0
            limit_hit = len(mrs) >= args.mr_limit

        classified = classify_merged(mrs, now=now_dt, rework_days=args.rework_days, limit_hit=limit_hit)
        issues_by_num = {it.number: it for it in scored}
        ladders = load_ladders()
        pairs, rows = build_routing_records(
            repo, classified, now=now_dt, issues_by_num=issues_by_num, ladders=ladders, seats=seats, blast=blast
        )

        pending = sum(1 for c in classified if c["status"] == "pending")
        reworked = sum(1 for c in classified if c["status"] == "reworked")
        unjudged = sum(1 for c in classified if c["status"] == "unjudged")
        reverts = sum(1 for c in classified if c["status"] == "revert")
        skipped = skipped_raw + reverts

        if args.dry_run:
            if args.routing_log is not None:
                seen_decisions, seen_outcomes = _scan_routing_log(args.routing_log)
            else:
                seen_decisions, seen_outcomes = set(), set()
            dry_records: list[dict] = []
            recorded = 0
            already = 0
            for dec, out in pairs:
                did = out["decision_id"]
                if did in seen_outcomes:
                    already += 1
                    continue
                if did not in seen_decisions:
                    dry_records.append(dec)
                dry_records.append(out)
                seen_decisions.add(did)
                seen_outcomes.add(did)
                recorded += 1
            summary_dict = {
                "recorded": recorded,
                "already": already,
                "pending": pending,
                "reworked": reworked,
                "unjudged": unjudged,
                "skipped": skipped,
            }
            summary_line = (
                f"recorded {recorded}, already {already}, pending {pending}, "
                f"reworked {reworked}, unjudged {unjudged}, skipped {skipped}"
            )
            if args.format == "json":
                print(json.dumps({"records": dry_records, "summary": summary_dict, "items": rows}, indent=2))
            else:
                for rec in dry_records:
                    print(json.dumps(rec, separators=(",", ":"), ensure_ascii=False))
                print(format_merged_table(rows), file=sys.stderr)
                print(summary_line, file=sys.stderr)
        else:
            assert args.routing_log is not None
            recorded, already = append_routing_records(args.routing_log, pairs)
            summary_dict = {
                "recorded": recorded,
                "already": already,
                "pending": pending,
                "reworked": reworked,
                "unjudged": unjudged,
                "skipped": skipped,
            }
            summary_line = (
                f"recorded {recorded}, already {already}, pending {pending}, "
                f"reworked {reworked}, unjudged {unjudged}, skipped {skipped}"
            )
            if args.format == "json":
                print(json.dumps({"summary": summary_dict, "items": rows}, indent=2))
            else:
                print(format_merged_table(rows))
                print(summary_line)
        return 0

    if args.html:
        wave_for_html = pick_wave(scored, args.pick or 4, args.mix, seats, blast=blast)
        args.html.parent.mkdir(parents=True, exist_ok=True)
        args.html.write_text(build_html_report(repo, scored, wave_for_html), encoding="utf-8")
        print(f"Wrote HTML matrix to {args.html}")

    if args.tiers:
        ladders = load_ladders()
        if args.format == "json":
            rows = []
            for it in scored:
                prop = propose_tier(it, ladders=ladders, seats=seats, blast_radius=blast.get(it.number))
                rows.append({
                    **asdict(it),
                    "tier": prop.tier,
                    "tier_floor": prop.floor,
                    "tier_reason": prop.reason,
                    "proposed_provider": prop.provider,
                    "proposed_model": prop.model,
                    "named_paths": prop.named_paths,
                    "blast_radius": prop.blast_radius,
                    "tier_signals": prop.signals,
                    "owner_tier": owner_labels.get(it.number),
                })
            print(json.dumps(rows, indent=2))
        else:
            print(format_tiers_table(scored, ladders=ladders, labels=owner_labels, blast=blast, seats=seats))
        return 0

    if args.pick is not None:
        wave = pick_wave(scored, args.pick, args.mix, seats, blast=blast)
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
                            "named_paths": e["named_paths"],
                            "blast_radius": e["blast_radius"],
                            "tier_signals": e["tier_signals"],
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
