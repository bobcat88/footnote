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

This file is the CLI and the GitLab reads and writes; the rest lives in the `_backlog_*.py` modules beside it,
re-exported here for callers and tests.
"""

from __future__ import annotations

import argparse
import json
import shutil
import sys
from dataclasses import asdict
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import quote

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _backlog_log import DECISION_FIELDS, MAX_LINE_BYTES, OUTCOME_FIELDS, append_routing_records  # noqa: E402
from _backlog_model import CONF_MULT, INACTIVE_LANES, LABELS, MANAGED_PREFIXES  # noqa: E402
from _backlog_outcomes import (  # noqa: E402
    _parse_utc_iso,
    classify_merged,
    load_mrs_input,
    normalize_mr,
    report_merged,
    resolve_outcome,
)
from _backlog_report import build_html_report, format_issue_table, format_tiers_table, format_wave_table  # noqa: E402
from _backlog_scoring import compute_scores, parse_dependencies, pick_wave  # noqa: E402
from _backlog_tiers import (  # noqa: E402
    CODE_IMPACT_TIMEOUT_S,
    DEFAULT_LADDERS,
    MAX_IMPACT_SYMBOLS,
    blast_radii,
    code_impact_radius,
    extract_named_refs,
    load_blast_radius_json,
    load_ladders,
    load_tier_labels,
    propose_tier,
    tier_agreement,
)
from gitlab_api import GitLab, detect_project, project_ref  # noqa: E402


def normalize_issue(row: dict) -> dict:
    """Map a GitLab issue payload to the shape compute_scores expects."""
    return {
        "number": int(row["iid"]),
        "title": row["title"],
        "labels": [str(lbl) for lbl in row.get("labels", [])],
        "body": row.get("description") or "",
        "url": row.get("web_url", ""),
        "confidential": bool(row.get("confidential", False)),
    }


def _serialize_issue(it) -> dict:
    """Serialize a ScoredIssue for JSON output without leaking description text."""
    data = asdict(it)
    data.pop("body", None)
    return data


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
    parser.add_argument("--include-confidential", action="store_true", help="Include confidential issues in output (cannot be combined with --html)")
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

    if args.html and args.include_confidential:
        raise SystemExit("--include-confidential cannot be combined with --html")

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
    if not args.include_confidential:
        hidden_count = sum(1 for it in scored if it.confidential)
        if hidden_count:
            scored = [it for it in scored if not it.confidential]
            print(
                f"Note: {hidden_count} confidential issue(s) hidden (pass --include-confidential to show).",
                file=sys.stderr,
            )
    seats = tuple(x.strip() for x in args.seats.split(",") if x.strip()) if args.seats else None
    if seats and (unknown := [x for x in seats if x not in DEFAULT_LADDERS]):
        raise SystemExit(f"unknown --seats provider(s): {', '.join(unknown)} (use anthropic, openai, google)")
    owner_labels = load_tier_labels(args.labels)

    if args.untriaged:
        untriaged = [it for it in scored if it.val is None or it.spd is None]
        if args.format == "json":
            print(json.dumps([_serialize_issue(it) for it in untriaged], indent=2))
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

        report_merged(
            args, repo, mrs, skipped_raw=skipped_raw, limit_hit=limit_hit, now_dt=now_dt,
            scored=scored, seats=seats, blast=blast,
        )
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
                    **_serialize_issue(it),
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
                            **_serialize_issue(e["issue"]),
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
            print(json.dumps([_serialize_issue(it) for it in display], indent=2))
        else:
            print(format_issue_table(display, include_status=args.include_inactive))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
