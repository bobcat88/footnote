#!/usr/bin/env bash
# Diff impact -> keep changed symbols that have tests -> callers of each.
# Read-only: runs `footnote code-impact`, writes only temp files.
# Usage: bash impact_with_tests.sh [BASE]   (BASE defaults to HEAD~30)
set -euo pipefail

BASE="${1:-HEAD~30}"
MAX_CHECK=20      # changed symbols to look up (each is one CLI call)
MAX_KEPT=5        # symbols with tests to report
MAX_CALLERS=3     # callers to print per kept symbol
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

rc=0
footnote code-impact --diff "$BASE" > "$TMP/diff.json" || rc=$?

# "name<TAB>path:line" for each unique changed symbol, in diff order.
python -I -c '
import json, sys
path, cap, rc = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
with open(path, encoding="utf-8") as f:
    raw = f.read().strip()
if not raw:
    sys.exit(f"footnote exited {rc} with empty output")
try:
    d = json.loads(raw)
except json.JSONDecodeError as e:
    sys.exit(f"footnote exited {rc} with invalid JSON: {e}")
if "error" in d:
    print(f"footnote: {d['"'"'error'"'"']}", file=sys.stderr)
    sys.exit(rc or 1)
if rc != 0:
    sys.exit(rc)
seen = {}
for s in d["changed_symbols"]:
    seen.setdefault(s["name"], f"{s['"'"'path'"'"']}:{s['"'"'lines'"'"'][0]}")
for name, where in list(seen.items())[:cap]:
    print(f"{name}\t{where}")
' "$TMP/diff.json" "$MAX_CHECK" "$rc" | tr -d '\r' > "$TMP/names.txt"

echo "Checked $(wc -l < "$TMP/names.txt" | tr -d ' ') changed symbols from $BASE; keeping those with tests:"

kept=0
while IFS=$'\t' read -r name where && [ "$kept" -lt "$MAX_KEPT" ]; do
  rc=0
  footnote code-impact "$name" > "$TMP/sym.json" || rc=$?
  # Prints the symbol, its tests count and its callers; exits 1 when it has no tests.
  python -I -c '
import json, sys
name, where, cap, path, rc = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4], int(sys.argv[5])
try:
    with open(path, encoding="utf-8") as f:
        d = json.load(f)
except (OSError, json.JSONDecodeError) as e:
    print(f"footnote ({name}): exited {rc}: {e}", file=sys.stderr)
    sys.exit(1)
if "error" in d:
    print(f"footnote ({name}): {d['"'"'error'"'"']}", file=sys.stderr)
    sys.exit(1)
if rc != 0 or d["counts"]["tests"] == 0:
    sys.exit(1)
print(f"  {name}  {where}  ({d['"'"'counts'"'"']['"'"'tests'"'"']} tests in radius)")
callers = sorted({(c["path"], c["call_line"]) for c in d["callers"] if c.get("level") == 1})
for path, line in callers[:cap]:
    print(f"    caller {path}:{line}")
if len(callers) > cap:
    print(f"    ... {len(callers) - cap} more")
' "$name" "$where" "$MAX_CALLERS" "$TMP/sym.json" "$rc" && kept=$((kept + 1)) || true
done < "$TMP/names.txt"

[ "$kept" -gt 0 ] || echo "  (none of the checked symbols has tests)"
