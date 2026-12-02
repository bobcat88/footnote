#!/usr/bin/env python3
"""Grade a final answer for a code-mode bench task (stdlib only).

Usage:
  python -I scripts/code_mode_bench/check.py --task ID --answer FILE|-
  python -I scripts/code_mode_bench/check.py --self-test

Exit 0 when the answer matches the expected set, 1 otherwise (or for an
unknown task id). Prints one line.

Accepted answer formats:
  1. JSON: {"items": [{"symbol": str, "file": str, "line": int}, ...]}
     or a bare JSON list of the same objects. Every item needs all three keys.
  2. Plain text: each `path:line` citation (for example src/billing.rs:432)
     is one item. Plain text carries no symbol, so the answer is compared on
     file and line only.

Matching is by set, so order and duplicates do not matter. Symbols compare
case-insensitively. Paths compare after backslashes become forward slashes and
a leading "./" is dropped. A missing item, an extra item or a wrong line fails.
"""

import argparse
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
TASKS_PATH = os.path.join(HERE, "tasks.json")
CITE = re.compile(r"(?P<file>[A-Za-z0-9_./\\-]+\.[A-Za-z0-9]+):(?P<line>\d+)")
FENCE_JSON = re.compile(r"```(?:json)?\s*([\[{].*?[\]}])\s*```", re.DOTALL | re.IGNORECASE)


def norm_file(path):
    path = str(path).strip().replace("\\", "/")
    while path.startswith("./"):
        path = path[2:]
    return path


def load_doc():
    with open(TASKS_PATH, encoding="utf-8") as fh:
        return json.load(fh)


def resolve(doc, task_id):
    for task in doc["tasks"]:
        if task["id"] == task_id:
            return task
    return None


def parse_answer(text):
    """Return (items, has_symbols). Raises ValueError on a malformed JSON answer."""
    stripped = text.strip()
    if stripped[:1] not in ("[", "{"):
        fenced = FENCE_JSON.search(stripped)
        if fenced:
            stripped = fenced.group(1).strip()
    if stripped[:1] in ("[", "{"):
        data = json.loads(stripped)
        items = data.get("items") if isinstance(data, dict) else data
        if not isinstance(items, list):
            raise ValueError("JSON answer needs an 'items' list")
        out = []
        for item in items:
            if not isinstance(item, dict) or not {"symbol", "file", "line"} <= set(item):
                raise ValueError(f"item needs symbol, file and line: {item!r}")
            out.append((str(item["symbol"]).lower(), norm_file(item["file"]), int(item["line"])))
        return out, True
    out = [(None, norm_file(m.group("file")), int(m.group("line"))) for m in CITE.finditer(text)]
    return out, False


def grade(task, text):
    """Return (passed, one-line reason)."""
    expected = [
        (i["symbol"].lower(), norm_file(i["file"]), int(i["line"]))
        for i in task["expected"]["items"]
    ]
    try:
        got, has_symbols = parse_answer(text)
    except ValueError as exc:
        return False, f"unreadable answer: {exc}"
    if not got:
        return False, "no items found in answer"
    if has_symbols:
        want, have = set(expected), set(got)
        show = lambda k: f"{k[0]} {k[1]}:{k[2]}"
    else:
        want = {(f, ln) for _, f, ln in expected}
        have = {(f, ln) for _, f, ln in got}
        show = lambda k: f"{k[0]}:{k[1]}"
    missing = sorted(want - have)
    extra = sorted(have - want)
    if not missing and not extra:
        return True, f"{len(want)}/{len(want)} items match"
    parts = []
    if missing:
        parts.append(f"missing {len(missing)} ({'; '.join(show(k) for k in missing)})")
    if extra:
        parts.append(f"extra {len(extra)} ({'; '.join(show(k) for k in extra)})")
    return False, ", ".join(parts)


def validate_doc(doc):
    problems = []
    if "version" not in doc:
        problems.append("missing top-level version")
    if not doc.get("fixture"):
        problems.append("missing fixture description")
    tasks = doc.get("tasks", [])
    ids = [t.get("id") for t in tasks]
    if len(ids) != len(set(ids)):
        problems.append("duplicate task ids")
    chains = [t for t in tasks if t.get("kind") == "chain"]
    controls = [t for t in tasks if t.get("kind") == "control"]
    if len(chains) != 6 or len(controls) != 1:
        problems.append(f"expected 6 chain tasks and 1 control, got {len(chains)} and {len(controls)}")
    for task in tasks:
        tid = task.get("id", "?")
        minimum = task.get("min_dependent_steps")
        if task.get("kind") == "chain" and not (isinstance(minimum, int) and minimum >= 3):
            problems.append(f"{tid}: chain needs min_dependent_steps >= 3")
        if task.get("kind") == "control" and minimum != 1:
            problems.append(f"{tid}: control needs min_dependent_steps == 1")
        if len(task.get("steps", [])) < (minimum or 0):
            problems.append(f"{tid}: fewer steps than min_dependent_steps")
        if not task.get("prompt") or not task.get("normalisation"):
            problems.append(f"{tid}: prompt and normalisation are required")
        items = task.get("expected", {}).get("items", [])
        if not items:
            problems.append(f"{tid}: expected items are empty")
    return problems


def self_test(doc):
    failures = 0
    for problem in validate_doc(doc):
        print(f"FAIL tasks.json: {problem}")
        failures += 1
    for task in doc.get("tasks", []):
        tid = task.get("id", "?")
        items = task["expected"]["items"]
        correct_json = json.dumps({"items": items})
        correct_text = "\n".join(f"{i['file']}:{i['line']}" for i in items)
        accepted = grade(task, correct_json)[0] and grade(task, correct_text)[0]
        wrong = {
            "missing": json.dumps({"items": items[:-1]}),
            "extra": json.dumps({"items": items + [{"symbol": "no_such_symbol", "file": "src/none.rs", "line": 1}]}),
            "wrong_line": json.dumps({"items": [dict(items[0], line=items[0]["line"] + 1)] + items[1:]}),
        }
        rejected = {name: not grade(task, text)[0] for name, text in wrong.items()}
        if accepted and all(rejected.values()):
            print(f"PASS {tid}: correct accepted (json and text); missing, extra, wrong line rejected")
        else:
            bad = [name for name, ok in rejected.items() if not ok]
            detail = "" if accepted else " correct answer rejected;"
            print(f"FAIL {tid}:{detail} wrong answers accepted: {bad or 'none'}")
            failures += 1
    if resolve(doc, "NO_SUCH_TASK") is None:
        print("PASS unknown-id: NO_SUCH_TASK rejected")
    else:
        print("FAIL unknown-id: NO_SUCH_TASK resolved to a task")
        failures += 1
    return 1 if failures else 0


def main(argv=None):
    parser = argparse.ArgumentParser(description="Grade a code-mode bench answer.")
    parser.add_argument("--task", help="task id from tasks.json")
    parser.add_argument("--answer", help="answer file, or - for stdin")
    parser.add_argument("--self-test", action="store_true", help="check every task's oracle")
    args = parser.parse_args(argv)
    doc = load_doc()
    if args.self_test:
        return self_test(doc)
    if not args.task or args.answer is None:
        parser.error("--task and --answer are required (or use --self-test)")
    task = resolve(doc, args.task)
    if task is None:
        print(f"FAIL {args.task}: unknown task id")
        return 1
    if args.answer == "-":
        text = sys.stdin.read()
    else:
        with open(args.answer, encoding="utf-8") as fh:
            text = fh.read()
    passed, reason = grade(task, text)
    print(f"{'PASS' if passed else 'FAIL'} {task['id']}: {reason}")
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
