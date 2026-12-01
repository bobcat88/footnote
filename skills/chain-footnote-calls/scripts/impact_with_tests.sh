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

footnote code-impact --diff "$BASE" > "$TMP/diff.json"

# "name<TAB>path:line" for each unique changed symbol, in diff order.
python -I -c '
import json, sys
d = json.load(open(sys.argv[1]))
if "error" in d:
    sys.exit("footnote: " + d["error"])
seen = {}
for s in d["changed_symbols"]:
    seen.setdefault(s["name"], f"{s['"'"'path'"'"']}:{s['"'"'lines'"'"'][0]}")
for name, where in list(seen.items())[: int(sys.argv[2])]:
    print(f"{name}\t{where}")
' "$TMP/diff.json" "$MAX_CHECK" | tr -d '\r' > "$TMP/names.txt"

echo "Checked $(wc -l < "$TMP/names.txt" | tr -d ' ') changed symbols from $BASE; keeping those with tests:"

kept=0
while IFS=$'\t' read -r name where && [ "$kept" -lt "$MAX_KEPT" ]; do
  footnote code-impact "$name" > "$TMP/sym.json"
  # Prints the symbol, its tests count and its callers; exits 1 when it has no tests.
  python -I -c '
import json, sys
name, where, cap = sys.argv[1], sys.argv[2], int(sys.argv[3])
d = json.load(open(sys.argv[4]))
if "error" in d or d["counts"]["tests"] == 0:
    sys.exit(1)
print(f"  {name}  {where}  ({d['"'"'counts'"'"']['"'"'tests'"'"']} tests in radius)")
callers = sorted({(c["path"], c["call_line"]) for c in d["callers"] if c.get("level") == 1})
for path, line in callers[:cap]:
    print(f"    caller {path}:{line}")
if len(callers) > cap:
    print(f"    ... {len(callers) - cap} more")
' "$name" "$where" "$MAX_CALLERS" "$TMP/sym.json" && kept=$((kept + 1)) || true
done < "$TMP/names.txt"

[ "$kept" -gt 0 ] || echo "  (none of the checked symbols has tests)"
