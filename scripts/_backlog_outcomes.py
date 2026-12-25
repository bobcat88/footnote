"""Merged-MR outcomes: normalize, classify and turn them into routing records."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

from agent_metrics import parse_signature
from _backlog_model import CONF_MULT, ScoredIssue
from _backlog_scoring import ISSUE_NUM_RE, _extract_scoped_label, extract_area
from _backlog_log import _scan_routing_log, append_routing_records
from _backlog_tiers import load_ladders, propose_tier

MR_LINK_CLAUSE_RE = re.compile(
    r"(?i)\b(?:close[sd]?|closing|fix(?:e[sd]|ing)?|resolve[sd]?|resolving|relates?\s+to)"
    r"\s*:?((?:\s*#\d+(?:\s*[,/&]\s*|\s+and\s+)?)+)"
)
BRANCH_ISSUE_RE = re.compile(r"^[a-z]+/(\d+)-")
REVERT_RE = re.compile(r'(?i)^(?:revert(?:\([^)]*\))?!?:\s|Revert ")')
FIX_TITLE_RE = re.compile(r"(?i)^fix(?:\(|!|:)")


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


def report_merged(
    args: argparse.Namespace,
    repo: str,
    mrs: list[dict],
    *,
    skipped_raw: int,
    limit_hit: bool,
    now_dt: datetime,
    scored: list[ScoredIssue],
    seats: tuple[str, ...] | None,
    blast: dict[int, int],
) -> None:
    """Classify the merged MRs of `--record-merged`, then record (or preview) their routing pairs and print them."""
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
