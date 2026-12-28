#!/usr/bin/env python3
"""Summarize GitLab issue and merge-request ownership, completion, and hygiene metrics per AI agent and model.

`--project` defaults to the `origin` remote; `--repo` is a deprecated alias.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import defaultdict

from gitlab_api import GitLab, detect_project, project_ref

NOT_PLANNED_LABELS = {"wontfix", "not planned", "not-planned", "duplicate", "invalid"}

KNOWN_AGENTS = ("Antigravity", "Claude Code", "Codex")
_AGENT_ALT = "|".join(re.escape(agent) for agent in KNOWN_AGENTS)
SIGNATURE_RE = re.compile(
    rf"\*\*({_AGENT_ALT})\s*(?:·|-)\s*([^*]+?)\*\*\s*$",
    re.MULTILINE | re.IGNORECASE,
)
PARENT_RE = re.compile(r"(?:Parent|Epic)\s*:\s*#\d+", re.IGNORECASE)
AGENT_PREFIX = "agent:"
FAMILIES = ("gemini", "claude", "gpt")


def normalize_item(row: dict, is_mr: bool) -> dict:
    """Map a GitLab issue or merge-request payload to the shape `analyze` reads."""
    labels = [lbl if isinstance(lbl, str) else lbl.get("name", "") for lbl in row.get("labels", [])]
    state = "open" if row.get("state") == "opened" else "closed"
    not_planned = bool(row.get("closed_as_duplicate_of")) or any(l.lower() in NOT_PLANNED_LABELS for l in labels)
    item = {
        "labels": labels,
        "body": row.get("description") or "",
        "state": state,
        "state_reason": "not_planned" if state == "closed" and not_planned else None,
        "updated_at": row.get("updated_at") or "",
    }
    if is_mr:
        item["pull_request"] = True
    return item


def fetch_items(project: str, limit: int, client: GitLab | None = None) -> list[dict]:
    """Most recently updated issues and merge requests, newest first, capped at `limit`."""
    client = client or GitLab()
    base = f"/projects/{project_ref(project)}"
    params = {"state": "all", "order_by": "updated_at", "sort": "desc"}
    items = [normalize_item(r, False) for r in client.paginate(f"{base}/issues", params, limit=limit)]
    items += [normalize_item(r, True) for r in client.paginate(f"{base}/merge_requests", params, limit=limit)]
    items.sort(key=lambda it: it["updated_at"], reverse=True)
    return items[:limit]


def parse_signature(body: str) -> tuple[str, str] | None:
    if not body:
        return None
    matches = SIGNATURE_RE.findall(body)
    for agent, model in reversed(matches):
        agent_clean = agent.strip()
        model_clean = model.strip()
        if "<" in model_clean and ">" in model_clean:
            continue
        return agent_clean, model_clean
    return None


def infer_family(labels: list[str], sig: tuple[str, str] | None) -> str:
    for lbl in labels:
        if lbl.startswith(AGENT_PREFIX):
            return lbl[len(AGENT_PREFIX) :]
    if sig is not None:
        combined = f"{sig[0]} {sig[1]}".lower()
        for fam in FAMILIES:
            if fam in combined:
                return fam
        return "other-ai"
    return "unattributed"


def empty_bucket() -> dict[str, int]:
    return {
        "issues_total": 0,
        "issues_open": 0,
        "issues_completed": 0,
        "issues_not_planned": 0,
        "prs_total": 0,
        "prs_open": 0,
        "prs_closed_or_merged": 0,
        "missing_parent": 0,
        "missing_signature": 0,
    }


def analyze(items: list[dict]) -> tuple[dict[str, dict[str, int]], dict[str, dict[str, int]]]:
    by_family: dict[str, dict[str, int]] = defaultdict(empty_bucket)
    by_model: dict[str, dict[str, int]] = defaultdict(empty_bucket)

    for item in items:
        labels = [lbl if isinstance(lbl, str) else lbl.get("name", "") for lbl in item.get("labels", [])]
        body = item.get("body") or ""
        sig = parse_signature(body)
        family = infer_family(labels, sig)
        has_agent_label = any(lbl.startswith(AGENT_PREFIX) for lbl in labels)

        if sig is not None:
            model_key = f"{sig[0]} · {sig[1]}"
        elif has_agent_label:
            model_key = f"{family} (missing signature)"
        else:
            model_key = "human / unattributed"

        is_pr = "pull_request" in item
        is_epic = "epic" in labels
        state = item.get("state", "open")
        reason = item.get("state_reason")

        for bucket in (by_family[family], by_model[model_key]):
            if is_pr:
                bucket["prs_total"] += 1
                if state == "open":
                    bucket["prs_open"] += 1
                else:
                    bucket["prs_closed_or_merged"] += 1
            else:
                bucket["issues_total"] += 1
                if state == "open":
                    bucket["issues_open"] += 1
                elif reason == "not_planned":
                    bucket["issues_not_planned"] += 1
                else:
                    bucket["issues_completed"] += 1
                if not is_epic and not PARENT_RE.search(body):
                    bucket["missing_parent"] += 1

            if (has_agent_label or sig is not None) and sig is None:
                bucket["missing_signature"] += 1

    return dict(sorted(by_family.items())), dict(sorted(by_model.items()))


def render_table(title: str, key_col: str, stats: dict[str, dict[str, int]]) -> list[str]:
    lines = [
        f"## {title}",
        "",
        f"| {key_col} | Issues (Open / Done / Not planned) | MRs (Open / Closed or Merged) | Missing Parent | Missing Sig |",
        "|---|---:|---:|---:|---:|",
    ]
    for name, b in stats.items():
        issues = (
            f"{b['issues_total']} "
            f"({b['issues_open']} / {b['issues_completed']} / {b['issues_not_planned']})"
        )
        prs = f"{b['prs_total']} ({b['prs_open']} / {b['prs_closed_or_merged']})"
        lines.append(
            f"| {name} | {issues} | {prs} | {b['missing_parent']} | {b['missing_signature']} |"
        )
    lines.append("")
    return lines


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Report AI agent & model ownership metrics from GitLab issues and merge requests."
    )
    parser.add_argument(
        "--project",
        "--repo",
        dest="project",
        default=None,
        help="GitLab project path group/name (default: the origin remote); --repo is a deprecated alias",
    )
    parser.add_argument(
        "--limit",
        type=int,
        default=100,
        help="Maximum recent issues+MRs to sample (default: 100)",
    )
    parser.add_argument(
        "--format",
        choices=("markdown", "json"),
        default="markdown",
        help="Output format (default: markdown)",
    )
    args = parser.parse_args()
    if args.limit <= 0:
        parser.error("--limit must be a positive integer")

    project = detect_project(args.project)
    try:
        items = fetch_items(project, args.limit)
    except RuntimeError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    by_family, by_model = analyze(items)
    payload = {
        "project": project,
        "limit": args.limit,
        "sampled": len(items),
        "by_family": by_family,
        "by_model": by_model,
    }

    if args.format == "json":
        print(json.dumps(payload, indent=2, ensure_ascii=False))
        return 0

    lines = [
        f"# AI Agent Ownership Metrics (`{project}`, last {len(items)} updated items)",
        "",
    ]
    lines.extend(render_table("By agent family", "Family", by_family))
    lines.extend(render_table("By signature model", "Agent · Model", by_model))
    print("\n".join(lines))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
