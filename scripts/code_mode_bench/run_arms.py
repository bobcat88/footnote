#!/usr/bin/env python3
"""Two-arm, multi-turn harness for the code-mode bench (issue #373). Stdlib only.

Arms:
  A   control: the prompt does not mention the chaining skill.
  B   the chain-footnote-calls skill is appended to the system prompt.
  Bp  optional: the skill is installed in the fixture (.claude/skills) and
      the prompt does not mention it.

Usage:
  python -I scripts/code_mode_bench/run_arms.py --dry-run --runs 3 --arms A,B
  FOOTNOTE_BENCH_APPROVED=1 python -I scripts/code_mode_bench/run_arms.py \\
      --fixture DIR --tasks C1_round_cents_upstream --runs 1 --arms A,B --out FILE

A live run calls the model and spends money. It refuses to start unless
FOOTNOTE_BENCH_APPROVED=1 is set, which the maintainer does after approving
the spend. --dry-run calls nothing.
"""

from __future__ import annotations

import argparse
import json
import os
import random
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))  # `python -I` drops the script directory from sys.path
import check  # noqa: E402  (grader and task set shared with check.py)

SKILL_PATH = ROOT / "skills" / "chain-footnote-calls" / "SKILL.md"
PRICES_PATH = ROOT / "src" / "litellm_bundled.json"
SKILL_NAME = "chain-footnote-calls"
MCP_SERVER = "footnote"
DEFAULT_MODEL = "claude-haiku-5-5"
ARMS = ("A", "B", "Bp")
APPROVAL_ENV = "FOOTNOTE_BENCH_APPROVED"
# Spend estimate assumptions (estimate, not measured). Per turn: fresh input,
# cached context read, output. One cache write per run for the context.
EST_PER_TURN = {"input": 1000, "cache_read": 12000, "output": 400}
EST_CACHE_WRITE = 12000
EST_LOW_TURNS = 3


def load_doc() -> dict:
    return check.load_doc()


def load_prices(model: str) -> dict:
    """Per-million-token USD prices from the repo's bundled LiteLLM snapshot."""
    models = json.loads(PRICES_PATH.read_text(encoding="utf-8"))["models"]
    if model not in models:
        raise KeyError(f"{model} is not in {PRICES_PATH.name}; cannot estimate spend")
    return models[model]


def build_prompt(task: dict, doc: dict, max_turns: int) -> str:
    return (
        f"{task['prompt']}\n\nThe fixture is the current working directory.\n\n"
        f"{doc['answer_format']}\nUse at most {max_turns} turns."
    )


def prepare(spec: dict, work: Path, opts: dict) -> dict:
    """Build one planned call. Pure: returns argv, stdin, cwd and files to write.

    `work` is the per-run temp root (a placeholder in --dry-run). The fixture
    copy lives in work/fixture, the isolated memory DB in work/state.
    """
    fixture = work / "fixture"
    mcp_path = work / "mcp.json"
    config = {"mcpServers": {MCP_SERVER: {
        "command": opts["bin"],
        "args": ["--db", str(work / "state" / "memory.db"), "mcp"],
    }}}
    argv = [
        opts["claude"], "-p", "--output-format", "json", "--model", opts["model"],
        "--tools", "Bash",
        "--allowedTools", "Bash", f"mcp__{MCP_SERVER}",
        "--setting-sources", "",
        "--mcp-config", str(mcp_path), "--strict-mcp-config",
        "--no-session-persistence",
        "--max-budget-usd", f"{opts['max_usd']:g}",
    ]
    files = {mcp_path: json.dumps(config, indent=2)}
    if spec["arm"] == "B":
        argv += ["--append-system-prompt", opts["skill_text"]]
    if spec["arm"] == "Bp":
        files[fixture / ".claude" / "skills" / SKILL_NAME / "SKILL.md"] = opts["skill_text"]
    return {"argv": argv, "stdin": spec["prompt"], "cwd": fixture,
            "timeout": opts["max_seconds"], "files": files}


def count_tool_calls(data: dict):
    """Count tool_use blocks in a `messages` list if the result carries one. Else None."""
    messages = data.get("messages")
    if not isinstance(messages, list):
        return None
    total = 0
    for msg in messages:
        content = msg.get("content") if isinstance(msg, dict) else None
        if isinstance(content, list):
            total += sum(1 for block in content if isinstance(block, dict) and block.get("type") == "tool_use")
    return total


def parse_result(stdout: str) -> dict:
    """Read one `claude -p --output-format json` result object."""
    try:
        data = json.loads(stdout)
    except ValueError:
        return {"error": "output is not JSON"}
    if not isinstance(data, dict):
        return {"error": "output is not a JSON object"}
    usage = data.get("usage") or {}
    return {
        "result": str(data.get("result") or ""),
        "is_error": bool(data.get("is_error")),
        "turns": data.get("num_turns"),
        "tool_calls": count_tool_calls(data),
        "input_tokens": int(usage.get("input_tokens") or 0),
        "cache_read_tokens": int(usage.get("cache_read_input_tokens") or 0),
        "cache_write_tokens": int(usage.get("cache_creation_input_tokens") or 0),
        "output_tokens": int(usage.get("output_tokens") or 0),
        "cost_usd": float(data.get("total_cost_usd") or 0.0),
    }


def run_one(spec: dict, runner, opts: dict) -> dict:
    """Run one task x arm x run in a temp copy of the fixture and return a record.

    `runner(argv, cwd, timeout, stdin_text) -> stdout` is injected; tests pass a
    fake. A timeout or runner failure is recorded, not raised.
    """
    task = check.resolve(opts["doc"], spec["task"])
    record = {"task": spec["task"], "arm": spec["arm"], "run": spec["run"],
              "accepted": False, "reason": "", "error": None, "wall_s": None}
    tmp = Path(tempfile.mkdtemp(prefix="bench-arm-"))
    try:
        (tmp / "state").mkdir()
        fixture = tmp / "fixture"
        if opts.get("fixture"):
            shutil.copytree(opts["fixture"], fixture)
        else:
            fixture.mkdir()
        plan = prepare(spec, tmp, opts)
        for path, text in plan["files"].items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        started = time.monotonic()
        try:
            stdout = runner(plan["argv"], str(plan["cwd"]), plan["timeout"], plan["stdin"])
        except subprocess.TimeoutExpired:
            stdout, record["error"] = "", f"timeout after {plan['timeout']}s"
        except Exception as exc:  # runner failure: record and keep going
            stdout, record["error"] = "", f"runner failed: {exc}"
        record["wall_s"] = round(time.monotonic() - started, 3)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    parsed = parse_result(stdout) if stdout else {"error": record["error"] or "no output"}
    if parsed.get("error") and not record["error"]:
        record["error"] = parsed["error"]
    record.update({k: v for k, v in parsed.items() if k != "error"})
    if record["error"] is None and parsed.get("is_error"):
        record["error"] = "claude reported is_error"
    if record["error"] is None and not record.get("result", "").strip():
        record["error"] = "empty answer"
    if record["error"] is None:
        record["accepted"], record["reason"] = check.grade(task, record["result"])
    else:
        record["reason"] = record["error"]
    record.pop("result", None)  # keep records small; the answer is graded above
    return record


def median_or_none(values):
    vals = [v for v in values if v is not None]
    return statistics.median(vals) if vals else None


def summarise(records: list, arms: list) -> dict:
    out = {}
    for arm in arms:
        rows = [r for r in records if r["arm"] == arm]
        acc = sum(1 for r in rows if r["accepted"])
        cost = sum(r.get("cost_usd") or 0.0 for r in rows)
        out[arm] = {
            "runs": len(rows),
            "accepted": acc,
            "acceptance": acc / len(rows) if rows else None,
            "cost_total_usd": cost,
            "cost_per_accepted_usd": cost / acc if acc else None,
            "median_cost_usd": median_or_none([r.get("cost_usd") for r in rows]),
            "median_turns": median_or_none([r.get("turns") for r in rows]),
            "median_tool_calls": median_or_none([r.get("tool_calls") for r in rows]),
            "median_input_tokens": median_or_none([r.get("input_tokens") for r in rows]),
            "median_cache_read_tokens": median_or_none([r.get("cache_read_tokens") for r in rows]),
            "median_cache_write_tokens": median_or_none([r.get("cache_write_tokens") for r in rows]),
            "median_output_tokens": median_or_none([r.get("output_tokens") for r in rows]),
            "median_wall_s": median_or_none([r.get("wall_s") for r in rows]),
        }
    return out


def cost_per_accepted_diff(pairs: list) -> float | None:
    """B minus A on cost per accepted task. pairs: (a_cost, a_ok, b_cost, b_ok)."""
    a_acc = sum(p[1] for p in pairs)
    b_acc = sum(p[3] for p in pairs)
    if not a_acc or not b_acc:
        return None
    return sum(p[2] for p in pairs) / b_acc - sum(p[0] for p in pairs) / a_acc


def paired_bootstrap(pairs: list, resamples: int = 5000, seed: int = 20261111) -> dict:
    """Paired bootstrap (resample pairs with replacement), 95% percentile CI.

    Same method as docs/LEAN-B-BENCHMARK.md section 3: 5,000 resamples, paired
    by task and run. Resamples where either arm has no accepted run are skipped.
    """
    point = cost_per_accepted_diff(pairs)
    rng = random.Random(seed)
    draws = []
    for _ in range(resamples):
        value = cost_per_accepted_diff([pairs[rng.randrange(len(pairs))] for _ in pairs]) if pairs else None
        if value is not None:
            draws.append(value)
    if not draws:
        return {"point": point, "lo": None, "hi": None, "valid_resamples": 0}
    draws.sort()
    return {"point": point, "lo": draws[int(0.025 * len(draws))],
            "hi": draws[min(len(draws) - 1, int(0.975 * len(draws)))],
            "valid_resamples": len(draws)}


def decide(summary: dict, boot: dict) -> tuple:
    """Text decision only. Adopt B only if its cost per accepted task is cheaper with a
    95% CI entirely below zero (hi < 0), and acceptance does not drop."""
    a, b = summary.get("A"), summary.get("B")
    if not a or not b or boot.get("hi") is None:
        return False, "not decided: needs paired A and B runs with at least one accepted run per arm"
    if boot["hi"] >= 0:
        return False, "do not adopt B: the cost-per-accepted CI does not stay below zero"
    if b["acceptance"] < a["acceptance"]:
        return False, "do not adopt B: acceptance drops against A"
    return True, "adopt B: cheaper per accepted task with the CI below zero, and acceptance does not drop"


def estimate_range(model: str, max_turns: int, max_usd: float, skill_chars: int, arm: str) -> tuple:
    """Estimated USD range for one call (assumptions in EST_* constants)."""
    p = load_prices(model)
    skill_tokens = skill_chars // 4 if arm == "B" else 0
    per_turn = (EST_PER_TURN["input"] * p["input"]
                + (EST_PER_TURN["cache_read"] + skill_tokens) * p["read"]
                + EST_PER_TURN["output"] * p["output"]) / 1e6
    write = EST_CACHE_WRITE * p["write_5m"] / 1e6
    low = EST_LOW_TURNS * per_turn + write
    high = max_turns * per_turn + write
    return min(low, max_usd), min(high, max_usd)


def subprocess_runner(argv, cwd, timeout, stdin_text):
    """The real runner. Used only after the approval guard passes."""
    proc = subprocess.run(argv, cwd=cwd, input=stdin_text, capture_output=True, text=True,
                          encoding="utf-8", timeout=timeout, check=False)
    return proc.stdout


def select_tasks(doc: dict, ids: str | None) -> list:
    if not ids:
        return [t["id"] for t in doc["tasks"]]
    chosen = [x.strip() for x in ids.split(",") if x.strip()]
    unknown = [x for x in chosen if check.resolve(doc, x) is None]
    if unknown:
        raise SystemExit(f"unknown task id(s): {', '.join(unknown)}")
    return chosen


def print_summary(summary: dict, boot: dict | None, decision: tuple | None) -> None:
    print(f"{'arm':<4}{'runs':>5}{'acc':>8}{'cost/acc $':>13}{'med turns':>11}{'med tools':>11}"
          f"{'med cache-rd':>14}{'med out':>9}{'med wall s':>12}")
    for arm, s in summary.items():
        acc = f"{s['accepted']}/{s['runs']}"
        cpa = "n/a" if s["cost_per_accepted_usd"] is None else f"{s['cost_per_accepted_usd']:.6f}"
        print(f"{arm:<4}{s['runs']:>5}{acc:>8}{cpa:>13}{_fmt(s['median_turns']):>11}"
              f"{_fmt(s['median_tool_calls']):>11}{_fmt(s['median_cache_read_tokens']):>14}"
              f"{_fmt(s['median_output_tokens']):>9}{_fmt(s['median_wall_s']):>12}")
    if boot is not None:
        f = lambda v: "n/a" if v is None else f"{v:+.6f}"
        print(f"paired bootstrap, B minus A, cost per accepted task (USD): point {f(boot['point'])}, "
              f"95% CI [{f(boot['lo'])}, {f(boot['hi'])}], {boot['valid_resamples']} valid resamples")
    if decision is not None:
        print(f"Decision (text only, nothing is changed): {decision[1]}")


def _fmt(v) -> str:
    return "n/a" if v is None else f"{v:g}"


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Two-arm multi-turn harness for the code-mode bench.")
    ap.add_argument("--runs", type=int, default=3, help="runs per task and arm (default 3)")
    ap.add_argument("--arms", default="A,B", help="comma list from A,B,Bp (default A,B)")
    ap.add_argument("--tasks", default=None, help="comma list of task ids (default: all)")
    ap.add_argument("--model", default=DEFAULT_MODEL, help=f"model id (default {DEFAULT_MODEL})")
    ap.add_argument("--max-turns", type=int, default=12, help="soft turn cap stated in the prompt (default 12)")
    ap.add_argument("--max-seconds", type=float, default=300, help="wall-time cap per run (default 300)")
    ap.add_argument("--max-usd-per-run", type=float, default=0.25, help="--max-budget-usd per run (default 0.25)")
    ap.add_argument("--fixture", default=None, help="fixture directory to copy per run (live runs need it)")
    ap.add_argument("--resamples", type=int, default=5000, help="bootstrap resamples (default 5000)")
    ap.add_argument("--out", default=None, help="write records and summary JSON here (live runs only)")
    ap.add_argument("--dry-run", action="store_true", help="print planned calls and estimate; call nothing")
    args = ap.parse_args(argv)

    arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    if not arms or any(a not in ARMS for a in arms):
        ap.error(f"--arms must be a comma list from {','.join(ARMS)}")
    if args.runs < 1:
        ap.error("--runs must be at least 1")

    doc = load_doc()
    task_ids = select_tasks(doc, args.tasks)
    skill_text = SKILL_PATH.read_text(encoding="utf-8")
    specs = []
    for run in range(1, args.runs + 1):
        for tid in task_ids:
            task = check.resolve(doc, tid)
            for arm in arms:
                specs.append({"task": tid, "arm": arm, "run": run,
                              "prompt": build_prompt(task, doc, args.max_turns)})
    opts = {"doc": doc, "skill_text": skill_text, "model": args.model, "claude": "claude",
            "bin": os.environ.get("FOOTNOTE_BIN", "footnote"), "max_usd": args.max_usd_per_run,
            "max_seconds": args.max_seconds, "fixture": args.fixture}

    if args.dry_run:
        return dry_run(specs, opts, args, skill_text)

    if os.environ.get(APPROVAL_ENV) != "1":
        print(f"refused: a live run calls the model and spends money. Set {APPROVAL_ENV}=1 only after "
              "the maintainer approves the spend. Use --dry-run to see the plan.", file=sys.stderr)
        return 2
    if not args.fixture:
        print("refused: a live run needs --fixture DIR (a pre-built code-mode fixture)", file=sys.stderr)
        return 2
    opts["claude"] = shutil.which("claude") or "claude"
    records = []
    for i, spec in enumerate(specs, 1):
        rec = run_one(spec, subprocess_runner, opts)
        records.append(rec)
        print(f"[{i}/{len(specs)}] {rec['task']} {rec['arm']} run {rec['run']}: "
              f"{'ACCEPTED' if rec['accepted'] else 'rejected'} ({rec['reason']})", file=sys.stderr)
    summary = summarise(records, arms)
    boot, decision = None, None
    if "A" in arms and "B" in arms:
        pairs = paired_pairs(records)
        boot = paired_bootstrap(pairs, resamples=args.resamples)
        decision = decide(summary, boot)
    print_summary(summary, boot, decision)
    if args.out:
        Path(args.out).write_text(json.dumps({"records": records, "summary": summary, "bootstrap": boot,
                                              "decision": decision}, indent=2), encoding="utf-8")
        print(f"wrote {args.out}")
    return 0


def paired_pairs(records: list) -> list:
    by_key = {}
    for r in records:
        by_key.setdefault((r["task"], r["run"]), {})[r["arm"]] = r
    pairs = []
    for arms in by_key.values():
        if "A" in arms and "B" in arms:
            a, b = arms["A"], arms["B"]
            pairs.append((a.get("cost_usd") or 0.0, 1 if a["accepted"] else 0,
                          b.get("cost_usd") or 0.0, 1 if b["accepted"] else 0))
    return pairs


def dry_run(specs: list, opts: dict, args, skill_text: str) -> int:
    placeholder = Path("<run-dir>")
    print(f"DRY RUN: no calls made. {len(specs)} planned calls "
          f"({args.runs} runs x {len(specs) // args.runs} task-arm pairs).")
    print(f"fixture: {args.fixture or 'NOT SET (live runs need --fixture DIR)'}")
    for i, spec in enumerate(specs, 1):
        plan = prepare(spec, placeholder, opts)
        shown = [f"<skill text, {len(a)} chars>" if a == skill_text else a for a in plan["argv"]]
        print(f"[{i}] task={spec['task']} arm={spec['arm']} run={spec['run']} timeout={plan['timeout']:g}s")
        print(f"    stdin: prompt ({len(spec['prompt'])} chars)")
        print(f"    {shlex.join(shown)}")
        for path in plan["files"]:
            print(f"    writes: {path}")
    low = high = 0.0
    for spec in specs:
        lo, hi = estimate_range(args.model, args.max_turns, args.max_usd_per_run,
                                len(skill_text), spec["arm"])
        low, high = low + lo, high + hi
    print(f"Estimated spend (ESTIMATE, not measured): ${low:.4f} to ${high:.4f} for {len(specs)} calls "
          f"on {args.model}. Assumptions: {EST_LOW_TURNS} to {args.max_turns} turns per call; per turn "
          f"{EST_PER_TURN['input']} input, {EST_PER_TURN['cache_read']} cache-read (+ skill tokens for B), "
          f"{EST_PER_TURN['output']} output tokens; one {EST_CACHE_WRITE}-token cache write per call; "
          f"prices per MTok from {PRICES_PATH.relative_to(ROOT).as_posix()}; each call capped at "
          f"${args.max_usd_per_run:g}.")
    print("No live call was made. A live run needs FOOTNOTE_BENCH_APPROVED=1 and the maintainer's approval.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
