"""Routing tiers and blast radius: which difficulty tier and advisory model an issue gets (shadow mode)."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path

from _backlog_model import ScoredIssue, TierProposal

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
