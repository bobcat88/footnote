"""Symbol -> callers -> memories anchored to the files those callers live in.

Read-only: runs `footnote code-impact` and prints a short answer with path:line
citations. Usage: python -I callers_with_memories.py [SYMBOL]
"""
import json
import subprocess
import sys

MAX_CALLERS = 8
MAX_MEMORIES = 5


def footnote(*args):
    out = subprocess.run(["footnote", *args], capture_output=True, text=True, check=False)
    data = json.loads(out.stdout)
    if "error" in data:
        sys.exit(f"footnote: {data['error']}")
    return data


def main():
    symbol = sys.argv[1] if len(sys.argv) > 1 else "now_ms"
    impact = footnote("code-impact", symbol)
    callers = sorted(
        {(c["path"], c["call_line"]) for c in impact["callers"] if c.get("level") == 1},
        key=lambda c: (c[0], c[1]),
    )
    caller_files = {path for path, _ in callers}
    memories = [m for m in impact["memories"] if m.get("match") == "anchor"]

    print(f"{symbol}: {len(callers)} direct callers in {len(caller_files)} files")
    for path, line in callers[:MAX_CALLERS]:
        print(f"  caller {path}:{line}")
    if len(callers) > MAX_CALLERS:
        print(f"  ... {len(callers) - MAX_CALLERS} more")
    print(f"memories anchored to the impact radius ({len(memories)}):")
    for m in memories[:MAX_MEMORIES]:
        text = " ".join(m["text"].split())[:110]
        print(f"  #{m['id']} {text}")


if __name__ == "__main__":
    main()
