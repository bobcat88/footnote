# ADR 0019: Spec-First Planning Built From the Code Graph

Rejected 14 December 2026. Issue `#333` (related `#147`, `#369`, `#524`, `#527`, `#611`).

**User gain:** You now have a measured answer showing that a pre-built map of the code does not make planning cheaper or more accurate than plain search, so no extra planning step is added.

---

## Context

Issue `#333` evaluates whether Footnote should add a **spec-first planning** workflow built on top of its local code graph (`code-map`, `code`, and `code-impact`) before an agent edits code, and then check post-edit drift with `code-impact --diff`.

Footnote already ships the building blocks evaluated in [`docs/CODE-GRAPH-DESIGN.md`](../CODE-GRAPH-DESIGN.md), [ADR 0011](0011-language-native-impact-tools.md), and [ADR 0015](0015-scripted-chain-benchmark-decision.md):

- **Impact radius and `--diff` analysis** in [`crates/code/src/radius.rs`](../../crates/code/src/radius.rs), which maps changed hunks to enclosing definitions, walks transitive production callers up to `EDIT_IMPACT_DEPTH` (`3`), counts reaching tests, and classifies edits as `low`, `medium`, or `high`.
- **Atomic workspace refactor planning** in [`crates/code/src/refactor/mod.rs`](../../crates/code/src/refactor/mod.rs), which builds read-only `RefactorPlan` payloads (`rename`, `move`, `dissolve`) with SHA-256 preconditions before writing disk.
- **Targeted symbol lookup payloads** in [`crates/code/src/lookup_shape.rs`](../../crates/code/src/lookup_shape.rs), which return signatures, exact line spans, and up to two preview callers/callees per direction (`--targeted`).
- **Compiler indexer probing** in [`crates/code/src/deep.rs`](../../crates/code/src/deep.rs) (`code-index --deep`) and **readiness graph freshness verification** in [`src/readiness/graph.rs`](../../src/readiness/graph.rs).

Before building a dedicated spec-first planning mode or hook on top of these primitives, `#333` replays three real past Footnote issues at their pre-merge commits to measure whether graph-driven planning (`Arm G`) beats plain ripgrep plus file reads (`Arm N`) on recall, token payload, and latency.

---

## Pre-registered decision rule

The decision criteria were fixed before running the benchmark:

- **Go:** on both `#527` and `#524`, file recall G >= N, and either recall G > N or tokens G <= 0.5 * tokens N. Also function recall G >= 0.8 on both, and warm planning wall time G <= 10 s per issue.
- **Conditional Go:** all Go conditions hold on `#524` only. The graph is then used only for the T3 full-design tier.
- **No-Go:** anything else.
- **`#611` doesn't count toward the decision.** It only checks the tier rule. Report G's overhead there as the cost of over-planning.

---

## Cost-of-change tier rule

To prevent over-planning small fixes while gating cross-crate or file-rewriting work, changes are classified into three tiers by cost of reversal:

| Tier | Scope and reversibility | Planning requirement | Mapped replay issue | Trigger |
|---|---|---|---|---|
| **T1** | Single module or rule tweak; trivial to revert | 2-line target note; no graph planning | `#611` / `!346` (`fix(lean): scope Lean B test rule, prefer targeted tests`) | Localized `render_lean_rules_for` formatting and rule text |
| **T2** | Crosses crates or shifts shared module boundaries | Symbol/file impact check before editing | `#527` / `!388` (`refactor(hooks): reuse footnote-code import detector`) | Crosses `crates/code` (`ts.rs`, `lib.rs`) and `src` (`hook/pre_tool.rs`, `stack.rs`) |
| **T3** | Rewrites or moves user files / multi-stage planner | Full design spec, slice map, and post-diff check | `#524` / `!395` (`refactor(code): split refactor planners into stages`) | Multi-stage rewrite of workspace refactor planner and disk `apply_plan_inner` |

---

## What only the graph adds

| Harness plan modes | Only the code graph | Neither |
|---|---|---|
| Can list candidate files by keyword match (`rg`) and read top-N lines of named files. Cannot distinguish definitions from comments/docs (`#527` Arm N hit `28` files including `CHANGELOG.md` and `README.md`, `0.143` precision) or name enclosing functions without reading bodies. | Typed symbol signatures with exact `[start, end]` line spans, depth-1..3 reverse call paths (`code-impact`), inline impact radius (`radius`), and deterministic test-reach counts (`28`–`29` tests on `#524` refactor seeds; `1.000` file precision on `#527` vs `0.143` for grep; `3.77x` fewer tokens than Arm N on `#527`: `19,773` vs `74,447`). | Markdown policy prose (`rules/lean/LEAN-B.md` in `#611`), architectural rationale for splitting stages (`#524`), Rust `pub use` re-exports not invoked as calls (`crates/code/src/lib.rs` line `39` missed by Arm G on `#527`), and `#[cfg(test)]` helpers called across `super::*` glob imports (`src/hook/tests/budget.rs` missed by Arm G on `#527`). |

---

## Method

- **Host environment:** `Microsoft Windows 11 Home`, CPU `Intel(R) Core(TM) 7 240H`, idle CPU load `15%` before timing (`Win32_Processor.LoadPercentage`).
- **Tools measured:**
  - `rg`: `ripgrep 15.1.0 (rev af60c2de9d)`.
  - `footnote` binary note: the installed binary at `C:/Users/dev/AppData/Local/Programs/footnote/footnote.exe` reports `footnote 0.14.0`, which predates `FOOTNOTE_CODE_PARSER=1` and `FOOTNOTE_CODE_AUTOSYNC=0` (added in `v0.15.0`). When probed on `fn-611` with `FOOTNOTE_CODE_PARSER=1`, `0.14.0` ignored the flag, invoked `rust-analyzer scip` (`"origin": "compiler"`), and took `88.381 s` for cold indexing. To measure the specified parser tier (`FOOTNOTE_CODE_PARSER=1`, `FOOTNOTE_CODE_AUTOSYNC=0`), all benchmark runs used the host's compiled release binary `C:/Users/dev/Desktop/footnote/target/release/footnote.exe`, reporting `footnote 0.17.0` (matching `Cargo.toml` on `main`).
- **Detached BEFORE checkouts:** cloned from `C:/Users/dev/Desktop/footnote` into `$env:TEMP\fn333\fn-<N>` with `git -c core.autocrlf=false clone --shared --no-checkout` and `git checkout --detach <BEFORE>`:
  - `#611`: `BEFORE = ba869b4d1c057c5418665e573811585d6feff764` (`merge^1`), `AFTER = 47a5916f0a4c511dc489fcce61e43fe9d8ca9b67`.
  - `#527`: `BEFORE = 7e3c553c452bc14d0e5abf90f3de93407641aa0a` (`merge^1`), `AFTER = f1a9ecfc037d584e055dd0d0f17b0b15c56bfad2`.
  - `#524`: `BEFORE = 0abc676ceb8b81a6e44de5fb09401e604a025a63` (`merge^1`), `AFTER = a26ff70d9be289959c45ef6941b524c0fc5e46e9`.
  - *Merge-base note:* branch commits for `#611` and `#527` originated from older bases (`837f8e0` and `d2929cb`). `BEFORE = merge^1` is used consistently across all three issues, while `#524`'s merge-base equals `merge^1` (`0abc676`).
  - *Missing named path in `#524`:* the issue text names `crates/code/src/refactor.rs`, which does not exist at `BEFORE` (the module had already been split into `crates/code/src/refactor/mod.rs` and `crates/code/src/refactor/apply.rs`).
- **Environment variables on every `footnote` call:** `FOOTNOTE_STATE_DIR=$S/state-<N>`, `FOOTNOTE_CODE_PARSER=1`, `FOOTNOTE_CODE_AUTOSYNC=0`.
- **Fixed seeds (verbatim from issue text):**

| Issue | Tier | Fixed seeds | Named files in issue |
|---|---|---|---|
| `#611` | T1 | `render_lean_rules`, `render_lean_rules_for` | `rules/lean/LEAN-B.md`, `src/hook/budget.rs`, `src/hook/tests/budget.rs`, `tests/lean_b.rs` |
| `#527` | T2 | `parse_rust_imports`, `parse_python_imports`, `parse_js_imports`, `parse_go_imports`, `jit_pypi_name`, `pypi_name`, `imports`, `import_counts` | `src/hook/pre_tool.rs`, `crates/code/src/ts.rs`, `src/stack.rs` |
| `#524` | T3 | `plan_rename`, `plan_move`, `plan_dissolve`, `rewrite_workspace_imports`, `rewrite_moved_file_contents`, `apply_plan_inner` | `crates/code/src/refactor.rs` (missing at `BEFORE`) |

- **Arms and metrics:**
  - **Cold index (excluded from warm planning time):** `footnote code-index <R>` run once per issue into fresh `state-<N>`.
  - **Arm G (graph, 3 warm runs per issue):** `footnote code-map --root R --depth 2` once, then per seed `footnote code <seed> --root R --targeted --limit 30` and `footnote code-impact <seed> --root R --depth 3 --limit 50`.
  - **Arm N (no graph, 3 runs per issue):** per seed `rg --no-config -n -w -C 2 --no-heading <seed> R`, plus reading up to the first `2,000` lines (counting exact raw bytes) of each existing named file; for missing `crates/code/src/refactor.rs` in `#524`, running `rg --no-config -l -w "fn <seed>" R` per seed and reading the first `2,000` lines of each unique discovered file once.
  - **Tokens and wall time:** `tokens = ceil(total_bytes / 4)` matching `footnote_core::tokens_est`, including read file bytes for Arm N; `wall` is the median of 3 runs of summed `time.perf_counter()` seconds excluding cold index build.
  - **Planned sets:** Arm N planned files = resolved named files $\cup$ files with `rg -w` match hits; Arm N planned functions = seeds only (grep does not identify enclosing function names). Arm G planned files = resolved named files $\cup$ seed definition files $\cup$ depth-1 production caller files $\cup$ `code-impact` test files; Arm G planned functions = seeds $\cup$ depth-1 production callers (`level == 1` and `kind != "test"`).
  - **Actual sets & `--diff` inspection:** Actual files = `git -C R diff --name-only BEFORE AFTER` minus `CHANGELOG.md`, `docs/**`, top-level `*.md`, `Cargo.lock`, `THIRD-PARTY-NOTICES.md` (keeping `rules/**`). Running `footnote code-impact --diff BEFORE..AFTER --root R` on a `BEFORE`-indexed checkout parses `+` (new-side) hunk line numbers via `parse_unified_diff` against `BEFORE` symbol spans, causing line-shift mismatches on large diffs (e.g. `+5230..5969` in `crates/code/src/ts.rs` falsely overlapped unmodified tests, while deleted lines in `src/hook/pre_tool.rs` hid `parse_rust_imports` and siblings). To measure actual `BEFORE` production functions accurately, `plan333.py` evaluates both `footnote code-impact --diff AFTER..BEFORE` (`kind == "function"`, where `+` lines match the `BEFORE` index) and `git diff -U0 BEFORE AFTER` `fn` hunk headers.

- **Benchmark script (`$env:TEMP\fn333\plan333.py`, run with `python3.11.exe -I`):**

```python
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

S = Path(os.environ["TEMP"]) / "fn333"
FN_INSTALLED = "C:/Users/dev/AppData/Local/Programs/footnote/footnote.exe"
FN = "C:/Users/dev/Desktop/footnote/target/release/footnote.exe"
RG = "rg"
RUNS = 3

ISSUES = [
    {
        "id": "611",
        "tier": "T1",
        "title": "fix(lean): scope Lean B test rule, prefer targeted tests",
        "mr": "!346",
        "before": "ba869b4d1c057c5418665e573811585d6feff764",
        "after": "47a5916f0a4c511dc489fcce61e43fe9d8ca9b67",
        "seeds": ["render_lean_rules", "render_lean_rules_for"],
        "named_files": [
            "rules/lean/LEAN-B.md",
            "src/hook/budget.rs",
            "src/hook/tests/budget.rs",
            "tests/lean_b.rs",
        ],
    },
    {
        "id": "527",
        "tier": "T2",
        "title": "refactor(hooks): reuse footnote-code import detector",
        "mr": "!388",
        "before": "7e3c553c452bc14d0e5abf90f3de93407641aa0a",
        "after": "f1a9ecfc037d584e055dd0d0f17b0b15c56bfad2",
        "seeds": [
            "parse_rust_imports",
            "parse_python_imports",
            "parse_js_imports",
            "parse_go_imports",
            "jit_pypi_name",
            "pypi_name",
            "imports",
            "import_counts",
        ],
        "named_files": [
            "src/hook/pre_tool.rs",
            "crates/code/src/ts.rs",
            "src/stack.rs",
        ],
    },
    {
        "id": "524",
        "tier": "T3",
        "title": "refactor(code): split refactor planners into stages",
        "mr": "!395",
        "before": "0abc676ceb8b81a6e44de5fb09401e604a025a63",
        "after": "a26ff70d9be289959c45ef6941b524c0fc5e46e9",
        "seeds": [
            "plan_rename",
            "plan_move",
            "plan_dissolve",
            "rewrite_workspace_imports",
            "rewrite_moved_file_contents",
            "apply_plan_inner",
        ],
        "named_files": [
            "crates/code/src/refactor.rs",
        ],
    },
]

EXCLUDED_TOP_MD_RE = re.compile(r"^[^/]+\.md$")


def tokens_est(num_bytes: int) -> int:
    return math.ceil(num_bytes / 4)


def run_cmd(argv, env=None, cwd=None):
    t0 = time.perf_counter()
    proc = subprocess.run(
        argv,
        env=env,
        cwd=cwd,
        capture_output=True,
    )
    dt = time.perf_counter() - t0
    stdout_bytes = len(proc.stdout)
    stderr_bytes = len(proc.stderr)
    return {
        "argv": argv,
        "returncode": proc.returncode,
        "stdout_bytes": stdout_bytes,
        "stderr_bytes": stderr_bytes,
        "wall_s": dt,
        "stdout_text": proc.stdout.decode("utf-8", errors="replace"),
        "stderr_text": proc.stderr.decode("utf-8", errors="replace"),
    }


def read_first_lines(path: Path, max_lines: int = 2000):
    t0 = time.perf_counter()
    with path.open("rb") as f:
        lines = []
        for _ in range(max_lines):
            line = f.readline()
            if not line:
                break
            lines.append(line)
        data = b"".join(lines)
    dt = time.perf_counter() - t0
    return {
        "path": str(path),
        "lines_read": len(lines),
        "bytes": len(data),
        "wall_s": dt,
    }


def norm_rel(root: Path, p: str) -> str:
    rel = os.path.relpath(os.path.normpath(p), os.path.normpath(str(root)))
    return rel.replace("\\", "/")


def extract_rg_match_files(root: Path, stdout_text: str) -> set[str]:
    root_norm = os.path.normpath(str(root)).lower()
    files = set()
    for line in stdout_text.splitlines():
        if not line or line == "--":
            continue
        m = re.match(r"^(.+?):(\d+):", line)
        if m:
            cand = m.group(1)
            if os.path.normpath(cand).lower().startswith(root_norm):
                files.add(norm_rel(root, cand))
    return files


def filter_actual_files(paths: list[str]) -> list[str]:
    kept = []
    for p in paths:
        p = p.replace("\\", "/")
        if p in ("CHANGELOG.md", "Cargo.lock", "THIRD-PARTY-NOTICES.md"):
            continue
        if p.startswith("docs/") or EXCLUDED_TOP_MD_RE.match(p):
            continue
        kept.append(p)
    return sorted(set(kept))


def git_diff_fn_hunks(root: Path, before: str, after: str):
    proc = subprocess.run(
        ["git", "-C", str(root), "diff", "-U0", before, after],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    )
    cur = None
    hunk_fns = set()
    for line in proc.stdout.splitlines():
        if line.startswith("+++ b/"):
            cur = line[6:]
        elif line.startswith("@@"):
            m = re.search(r"@@[^@]*@@\s*(.*)", line)
            ctx = m.group(1).strip() if m else ""
            mfn = re.search(r"\bfn\s+([A-Za-z0-9_]+)", ctx)
            if mfn and cur:
                hunk_fns.add((cur, mfn.group(1)))
    return sorted(hunk_fns)


def eval_issue(issue: dict) -> dict:
    cid = issue["id"]
    root = S / f"fn-{cid}"
    state_dir = S / f"state-{cid}"
    if state_dir.exists():
        shutil.rmtree(state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["FOOTNOTE_STATE_DIR"] = str(state_dir)
    env["FOOTNOTE_CODE_PARSER"] = "1"
    env["FOOTNOTE_CODE_AUTOSYNC"] = "0"

    cold = run_cmd([FN, "code-index", str(root)], env=env)
    cold_json = json.loads(cold["stdout_text"]) if cold["returncode"] == 0 else {}
    cold_record = {
        "argv": cold["argv"],
        "returncode": cold["returncode"],
        "stdout_bytes": cold["stdout_bytes"],
        "wall_s": cold["wall_s"],
        "summary": {
            k: cold_json.get(k)
            for k in ("indexer", "origin", "files", "symbols", "references", "also_parsed")
        },
    }

    g_runs = []
    g_first_outputs = {}
    for run_idx in range(RUNS):
        cmds = []
        r_map = run_cmd([FN, "code-map", "--root", str(root), "--depth", "2"], env=env)
        cmds.append({k: r_map[k] for k in ("argv", "returncode", "stdout_bytes", "wall_s")})
        if run_idx == 0:
            g_first_outputs["code_map"] = json.loads(r_map["stdout_text"]) if r_map["returncode"] == 0 else {}
            g_first_outputs["seeds"] = {}

        for seed in issue["seeds"]:
            r_code = run_cmd([FN, "code", seed, "--root", str(root), "--targeted", "--limit", "30"], env=env)
            r_imp = run_cmd([FN, "code-impact", seed, "--root", str(root), "--depth", "3", "--limit", "50"], env=env)
            cmds.append({k: r_code[k] for k in ("argv", "returncode", "stdout_bytes", "wall_s")})
            cmds.append({k: r_imp[k] for k in ("argv", "returncode", "stdout_bytes", "wall_s")})
            if run_idx == 0:
                g_first_outputs["seeds"][seed] = {
                    "code": json.loads(r_code["stdout_text"]) if r_code["returncode"] == 0 else {},
                    "impact": json.loads(r_imp["stdout_text"]) if r_imp["returncode"] == 0 else {},
                }

        total_bytes = sum(c["stdout_bytes"] for c in cmds)
        total_wall = sum(c["wall_s"] for c in cmds)
        g_runs.append({
            "run": run_idx + 1,
            "commands_count": len(cmds),
            "total_bytes": total_bytes,
            "tokens_est": tokens_est(total_bytes),
            "wall_s": total_wall,
            "commands": cmds,
        })

    n_runs = []
    n_first_outputs = {"rg_hits": {}, "missing_named_files": [], "missing_discovery": {}, "files_read": []}
    for run_idx in range(RUNS):
        ops = []
        rg_hit_files = set()
        for seed in issue["seeds"]:
            r_rg = run_cmd([RG, "--no-config", "-n", "-w", "-C", "2", "--no-heading", seed, str(root)])
            ops.append({
                "kind": "rg",
                "argv": r_rg["argv"],
                "returncode": r_rg["returncode"],
                "bytes": r_rg["stdout_bytes"],
                "wall_s": r_rg["wall_s"],
            })
            if run_idx == 0:
                hits = sorted(extract_rg_match_files(root, r_rg["stdout_text"]))
                n_first_outputs["rg_hits"][seed] = hits
                rg_hit_files.update(hits)

        files_to_read = []
        missing_paths = []
        for rel in issue["named_files"]:
            p = root / rel
            if p.is_file():
                files_to_read.append((rel, p))
            else:
                missing_paths.append(rel)

        discovered_rel = []
        if missing_paths:
            seen_disc = set()
            for seed in issue["seeds"]:
                r_rgl = run_cmd([RG, "--no-config", "-l", "-w", f"fn {seed}", str(root)])
                ops.append({
                    "kind": "rg_missing",
                    "argv": r_rgl["argv"],
                    "returncode": r_rgl["returncode"],
                    "bytes": r_rgl["stdout_bytes"],
                    "wall_s": r_rgl["wall_s"],
                })
                found = [
                    norm_rel(root, line.strip())
                    for line in r_rgl["stdout_text"].splitlines()
                    if line.strip()
                ]
                if run_idx == 0:
                    n_first_outputs["missing_discovery"][seed] = found
                for rel in found:
                    if rel not in seen_disc:
                        seen_disc.add(rel)
                        discovered_rel.append(rel)
                        files_to_read.append((rel, root / rel))

        seen_read = set()
        for rel, p in files_to_read:
            if rel in seen_read:
                continue
            seen_read.add(rel)
            rr = read_first_lines(p, 2000)
            ops.append({
                "kind": "read",
                "path": rel,
                "lines_read": rr["lines_read"],
                "bytes": rr["bytes"],
                "wall_s": rr["wall_s"],
            })
            if run_idx == 0:
                n_first_outputs["files_read"].append({
                    "path": rel,
                    "lines_read": rr["lines_read"],
                    "bytes": rr["bytes"],
                })

        if run_idx == 0:
            n_first_outputs["missing_named_files"] = missing_paths
            n_first_outputs["resolved_named_files"] = sorted(seen_read)

        total_bytes = sum(o["bytes"] for o in ops)
        total_wall = sum(o["wall_s"] for o in ops)
        rg_count = sum(1 for o in ops if o["kind"] in ("rg", "rg_missing"))
        read_count = sum(1 for o in ops if o["kind"] == "read")
        n_runs.append({
            "run": run_idx + 1,
            "commands_count": len(ops),
            "rg_count": rg_count,
            "read_count": read_count,
            "total_bytes": total_bytes,
            "tokens_est": tokens_est(total_bytes),
            "wall_s": total_wall,
            "ops": ops,
        })

    g_named_resolved = sorted([rel for rel in issue["named_files"] if (root / rel).is_file()])
    g_seed_def_files = set()
    g_d1_prod_files = set()
    g_test_files = set()
    g_d1_prod_funcs = set()
    g_d1_prod_func_pairs = set()

    for seed in issue["seeds"]:
        sdata = g_first_outputs["seeds"][seed]
        for sym in sdata["code"].get("symbols", []):
            g_seed_def_files.add(sym["path"])
        for c in sdata["impact"].get("callers", []):
            if c.get("level") == 1 and c.get("kind") != "test":
                g_d1_prod_files.add(c["path"])
                g_d1_prod_funcs.add(c["name"])
                g_d1_prod_func_pairs.add((c["path"], c["name"]))
        for t in sdata["impact"].get("tests", []):
            g_test_files.add(t["path"])

    g_planned_files = sorted(set(g_named_resolved) | g_seed_def_files | g_d1_prod_files | g_test_files)
    g_planned_funcs = sorted(set(issue["seeds"]) | g_d1_prod_funcs)

    n_rg_files = set()
    for hits in n_first_outputs["rg_hits"].values():
        n_rg_files.update(hits)
    n_planned_files = sorted(set(n_first_outputs["resolved_named_files"]) | n_rg_files)
    n_planned_funcs = sorted(set(issue["seeds"]))

    raw_diff_files = subprocess.run(
        ["git", "-C", str(root), "diff", "--name-only", issue["before"], issue["after"]],
        capture_output=True, text=True, check=True,
    ).stdout.splitlines()
    actual_files = filter_actual_files(raw_diff_files)

    diff_fwd = run_cmd([FN, "code-impact", "--diff", f"{issue['before']}..{issue['after']}", "--root", str(root), "--depth", "3", "--limit", "50"], env=env)
    diff_rev = run_cmd([FN, "code-impact", "--diff", f"{issue['after']}..{issue['before']}", "--root", str(root), "--depth", "3", "--limit", "50"], env=env)
    diff_fwd_json = json.loads(diff_fwd["stdout_text"]) if diff_fwd["returncode"] == 0 else {}
    diff_rev_json = json.loads(diff_rev["stdout_text"]) if diff_rev["returncode"] == 0 else {}
    git_fn_hunks = git_diff_fn_hunks(root, issue["before"], issue["after"])

    rev_prod_funcs = sorted({
        s["name"]
        for s in diff_rev_json.get("changed_symbols", [])
        if s.get("kind") == "function"
    })
    rev_all_syms = sorted({
        s["name"]
        for s in diff_rev_json.get("changed_symbols", [])
    })
    hunk_fn_names = sorted({fn for _, fn in git_fn_hunks})

    def score_files(planned, actual):
        ps, ac = set(planned), set(actual)
        matched = sorted(ps & ac)
        unplanned = sorted(ac - ps)
        unused = sorted(ps - ac)
        rec = len(matched) / len(ac) if ac else 1.0
        prec = len(matched) / len(ps) if ps else 0.0
        drift = len(unplanned) / len(ac) if ac else 0.0
        return {
            "planned": planned,
            "actual": actual,
            "matched": matched,
            "unplanned": unplanned,
            "unused": unused,
            "recall": rec,
            "precision": prec,
            "drift_pct": drift * 100.0,
        }

    def score_funcs(planned, actual):
        ps, ac = set(planned), set(actual)
        matched = sorted(ps & ac)
        unplanned = sorted(ac - ps)
        rec = len(matched) / len(ac) if ac else 1.0
        return {
            "planned": planned,
            "actual": actual,
            "matched": matched,
            "unplanned": unplanned,
            "recall": rec,
        }

    actual_prod_funcs = sorted(set(rev_prod_funcs))

    result = {
        "issue": issue,
        "cold_index": cold_record,
        "arm_g": {
            "runs": g_runs,
            "median_wall_s": statistics.median(r["wall_s"] for r in g_runs),
            "median_bytes": statistics.median(r["total_bytes"] for r in g_runs),
            "median_tokens_est": statistics.median(r["tokens_est"] for r in g_runs),
            "commands_count": g_runs[0]["commands_count"],
            "first_outputs": g_first_outputs,
            "planned_detail": {
                "resolved_named_files": g_named_resolved,
                "seed_def_files": sorted(g_seed_def_files),
                "depth1_prod_caller_files": sorted(g_d1_prod_files),
                "impact_test_files": sorted(g_test_files),
                "depth1_prod_callers": sorted(g_d1_prod_funcs),
                "depth1_prod_caller_pairs": sorted(list(x) for x in g_d1_prod_func_pairs),
            },
            "file_eval": score_files(g_planned_files, actual_files),
            "func_eval_rev_prod": score_funcs(g_planned_funcs, actual_prod_funcs),
            "func_eval_hunks": score_funcs(g_planned_funcs, hunk_fn_names),
        },
        "arm_n": {
            "runs": n_runs,
            "median_wall_s": statistics.median(r["wall_s"] for r in n_runs),
            "median_bytes": statistics.median(r["total_bytes"] for r in n_runs),
            "median_tokens_est": statistics.median(r["tokens_est"] for r in n_runs),
            "commands_count": n_runs[0]["commands_count"],
            "rg_count": n_runs[0]["rg_count"],
            "read_count": n_runs[0]["read_count"],
            "first_outputs": n_first_outputs,
            "file_eval": score_files(n_planned_files, actual_files),
            "func_eval_rev_prod": score_funcs(n_planned_funcs, actual_prod_funcs),
            "func_eval_hunks": score_funcs(n_planned_funcs, hunk_fn_names),
        },
        "actual_inspection": {
            "actual_files": actual_files,
            "diff_fwd_rc": diff_fwd["returncode"],
            "diff_fwd_changed_symbols": diff_fwd_json.get("changed_symbols", []),
            "diff_rev_rc": diff_rev["returncode"],
            "diff_rev_changed_symbols": diff_rev_json.get("changed_symbols", []),
            "git_diff_u0_fn_hunks": git_fn_hunks,
            "rev_prod_funcs": rev_prod_funcs,
            "rev_all_syms": rev_all_syms,
            "hunk_fn_names": hunk_fn_names,
        },
    }

    out_path = S / f"results-{cid}.json"
    out_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return result


def main():
    v_inst = subprocess.run([FN_INSTALLED, "--version"], capture_output=True, text=True)
    v_cur = subprocess.run([FN, "--version"], capture_output=True, text=True)
    v_rg = subprocess.run([RG, "--version"], capture_output=True, text=True)
    print("installed_fn:", v_inst.stdout.strip(), "rc=", v_inst.returncode)
    print("bench_fn:", v_cur.stdout.strip(), "rc=", v_cur.returncode)
    print("rg:", v_rg.stdout.splitlines()[0].strip())

    for issue in ISSUES:
        res = eval_issue(issue)
        cid = issue["id"]
        print(f"\n=== ISSUE #{cid} ({issue['tier']}) ===")
        print(f"Cold index: {res['cold_index']['wall_s']:.3f}s rc={res['cold_index']['returncode']} summary={res['cold_index']['summary']}")
        for arm_name, arm_key in [("G", "arm_g"), ("N", "arm_n")]:
            a = res[arm_key]
            fe = a["file_eval"]
            fnp = a["func_eval_rev_prod"]
            fnh = a["func_eval_hunks"]
            print(
                f"  Arm {arm_name}: cmds={a['commands_count']} bytes={int(a['median_bytes'])} "
                f"tok={int(a['median_tokens_est'])} wall={a['median_wall_s']:.3f}s | "
                f"file rec={fe['recall']:.3f} prec={fe['precision']:.3f} drift={fe['drift_pct']:.1f}% | "
                f"fn_rec(rev_prod)={fnp['recall']:.3f} ({len(fnp['matched'])}/{len(fnp['actual'])}) "
                f"fn_rec(hunks)={fnh['recall']:.3f} ({len(fnh['matched'])}/{len(fnh['actual'])})"
            )


if __name__ == "__main__":
    main()
```

---

## Prototype output

### #611 (`T1`, easy): `fix(lean): scope Lean B test rule, prefer targeted tests`

Because `#611` is `T1`, the tier rule emits a two-line target note instead of running a graph plan:

1. Edit `rules/lean/LEAN-B.md` and `render_lean_rules_for` (`src/hook/budget.rs:1213-1250`) to scope the Lean B rule and prefer targeted test runs.
2. Update rule/budget assertions in `src/hook/tests/budget.rs` and `tests/lean_b.rs`.

Running Arm G anyway demonstrates the cost of over-planning on a `T1` issue: `5` commands (`code-map --depth 2` alone emitted `54,448` bytes across `28` blocks), `14,560` tokens, and `1.005 s` warm wall time (`4.156 s` cold index) to recover the same `4/4` files as Arm N while adding one unused depth-1 caller file (`src/hook/mod.rs`).

**Seed signatures (`footnote code --targeted`):**
- `render_lean_rules` (`src/hook/budget.rs:[1209, 1211]`): `pub(super) fn render_lean_rules(level: &str) -> String {`
- `render_lean_rules_for` (`src/hook/budget.rs:[1213, 1250]`): `pub(super) fn render_lean_rules_for(level: &str, agy: bool) -> String {`

**Call paths (`depth <= 3`) & radius:**
- `run_inner` (`src/hook/mod.rs:1954`) -> `handle` (`src/hook/mod.rs:790`) -> `handle_session_start` (`src/hook/mod.rs:960`) -> `render_lean_rules_for` (`src/hook/budget.rs:1213`).
- `render_lean_rules` radius: `Impact of editing render_lean_rules (src/hook/budget.rs): no callers, is a test: radius low`.
- `render_lean_rules_for` radius: `Impact of editing render_lean_rules_for (src/hook/budget.rs): 4 callers in 2 files, depth 3, 1 test reaches it: radius medium`.

**Drift check (`#611`):**

| Arm | Planned files | Matched / Unplanned / Unused | File recall | File precision | Function recall (`rev_prod` / `hunks`) | Drift % |
|---|---:|---|---:|---:|---|---:|
| **G** | `5` | `4` / `0` / `1` (`src/hook/mod.rs`) | `1.000` | `0.800` | `1.000` (`1/1`) / `0.000` (`0/3`) | `0.0%` |
| **N** | `6` | `4` / `0` / `2` (`docs/LEAN-B-BENCHMARK.md`, `src/hook/mod.rs`) | `1.000` | `0.667` | `1.000` (`1/1`) / `0.000` (`0/3`) | `0.0%` |

---

### #527 (`T2`, medium, crosses crates): `refactor(hooks): reuse footnote-code import detector`

**Planned files:**
- **Arm G (`3`):** `crates/code/src/ts.rs`, `src/hook/pre_tool.rs`, `src/stack.rs` (`1.000` precision; missed `crates/code/src/lib.rs` `pub use` re-export and `src/hook/tests/budget.rs`).
- **Arm N (`28`):** the `3` named files plus `25` extra `rg -w` hit files from the `imports` and `import_counts` seeds (`CHANGELOG.md`, `README.md`, `apps/launcher/src/fixtures.js`, `apps/launcher/src/palette.js`, `crates/code/src/bridges.rs`, `crates/code/src/lib.rs`, `crates/code/src/refactor/mod.rs`, `crates/code/src/ts/c.rs`, `crates/core/src/config.rs`, `crates/gguf-runtime/src/abi.rs`, `crates/search/src/llama.rs`, `docs/CODE-GRAPH-DESIGN.md`, `docs/INSTALLER-COMPONENT-SIZES.md`, `docs/RUST-RULES.md`, `docs/adr/0008-docs-embedding-model.md`, `docs/adr/0011-language-native-impact-tools.md`, `docs/adr/0014-code-slop-checks.md`, `docs/wiki/Code.md`, `installer/footnote.iss`, `scripts/test_plugins_ci.py`, `site/src/pages/library.html`, `skills/review-ui-quality/scripts/slop-scan/checks.mjs`, `src/cli.rs`, `src/docs/ingest.rs`, `tests/cli_suite/stack.rs`).

**Seed signatures (`footnote code --targeted`):**
- `parse_rust_imports` (`src/hook/pre_tool.rs:[132, 205]`): `pub(super) fn parse_rust_imports(`
- `parse_python_imports` (`src/hook/pre_tool.rs:[209, 320]`): `pub(super) fn parse_python_imports(`
- `parse_js_imports` (`src/hook/pre_tool.rs:[324, 347]`): `pub(super) fn parse_js_imports(text: &str, out: &mut std::collections::BTreeSet<(String, String)>) {`
- `parse_go_imports` (`src/hook/pre_tool.rs:[351, 406]`): `pub(super) fn parse_go_imports(text: &str, out: &mut std::collections::BTreeSet<(String, String)>) {`
- `jit_pypi_name` (`src/hook/pre_tool.rs:[38, 59]`): `pub(super) fn jit_pypi_name(module: &str) -> String {`
- `pypi_name` (`src/stack.rs:[544, 567]`): `fn pypi_name(module: &str) -> String {`
- `imports` (`crates/code/src/ts.rs:[5222, 5224]`): `pub fn imports(root: &Path) -> Vec<(&'static str, String)> {`
- `import_counts` (`crates/code/src/ts.rs:[5227, 5229]`): `pub fn import_counts(root: &Path) -> Vec<((&'static str, String), usize)> {`

**Shortened call paths (`depth <= 3`), impact radius, and end-to-end slice:**
- Hook import extraction slice: `handle_pre_tool_use` (`src/hook/pre_tool.rs:1108`) -> `probe_jit_doc_hints_with_text` (`482`) / `extract_file_imports` (`429`) -> `extract_file_imports_from_text` (`409`) -> `parse_{rust,python,js,go}_imports` (`132`/`209`/`324`/`351`) -> `jit_pypi_name` (`38`).
- Stack detection slice: `run` (`src/stack.rs:976`) / `detected_libs` (`963`) -> `detect` (`657`) -> `from_imports` (`642`) -> `pypi_name` (`544`) and `crates/code/src/ts.rs::imports` (`5222`) -> `import_counts` (`5227`).
- Impact radius: `parse_{rust,python,js,go}_imports` and `jit_pypi_name` report `4 callers in 1 file, depth 3, no tests reach it: radius high` (`#[cfg(test)]` callers in `src/hook/tests/budget.rs` import `extract_file_imports` via `super::*` glob re-exports, unlinked by the parser tier); `pypi_name` reports `8 callers in 1 file, depth 3, 2 tests reach it: radius medium`; `imports` reports `7 callers in 1 file, depth 3, 1 test reaches it, public: radius medium`; `import_counts` reports `6 callers in 2 files, depth 3, 3 tests reach it, public: radius high`.

**Drift check (`#527`):**

| Arm | Planned files | Matched / Unplanned / Unused | File recall | File precision | Function recall (`rev_prod` / `hunks`) | Drift % |
|---|---:|---|---:|---:|---|---:|
| **G** | `3` | `3` / `2` (`crates/code/src/lib.rs`, `src/hook/tests/budget.rs`) / `0` | `0.600` | `1.000` | `0.667` (`8/12`) / `0.500` (`7/14`) | `40.0%` |
| **N** | `28` | `4` / `1` (`src/hook/tests/budget.rs`) / `24` | `0.800` | `0.143` | `0.500` (`6/12`) / `0.357` (`5/14`) | `20.0%` |

---

### #524 (`T3`, hard to undo): `refactor(code): split refactor planners into stages`

**Missing path resolution (`crates/code/src/refactor.rs`):**
- **Arm G** omits the non-existent `crates/code/src/refactor.rs` and resolves the `6` seed definitions via `footnote code` directly to `crates/code/src/refactor/mod.rs` and `crates/code/src/refactor/apply.rs`.
- **Arm N** detects that `crates/code/src/refactor.rs` is absent on disk, runs `rg --no-config -l -w "fn <seed>" R` (`6` searches), and resolves the exact same `2` files (`crates/code/src/refactor/mod.rs` and `crates/code/src/refactor/apply.rs`), reading the first `2,000` lines (`65,476` bytes) of `mod.rs` and all `652` lines (`25,308` bytes) of `apply.rs`.

**Planned files:**
- Both **Arm G** (`2`) and **Arm N** (`2`): `crates/code/src/refactor/apply.rs`, `crates/code/src/refactor/mod.rs`.

**Seed signatures (`footnote code --targeted`):**
- `plan_rename` (`crates/code/src/refactor/mod.rs:[1243, 1567]`): `fn plan_rename(`
- `plan_move` (`crates/code/src/refactor/mod.rs:[3409, 3640]`): `fn plan_move(`
- `plan_dissolve` (`crates/code/src/refactor/mod.rs:[3642, 3972]`): `fn plan_dissolve(`
- `rewrite_workspace_imports` (`crates/code/src/refactor/mod.rs:[5107, 5357]`): `fn rewrite_workspace_imports(`
- `rewrite_moved_file_contents` (`crates/code/src/refactor/mod.rs:[4817, 4938]`): `fn rewrite_moved_file_contents(`
- `apply_plan_inner` (`crates/code/src/refactor/apply.rs:[39, 274]`): `fn apply_plan_inner(`

**Shortened call paths (`depth <= 3`), impact radius, and end-to-end slices:**
- Planning slice: `run_without_db` (`src/app.rs:498`) / `dispatch` (`src/mcp/mod.rs:1239`) -> `code_refactor` (`src/app.rs:1987`) / `code_tool` (`src/mcp/code.rs:31`) -> `plan_refactor` (`crates/code/src/refactor/mod.rs:1213`) -> `plan_rename` (`1243`) | `plan_move` (`3409`) -> `{rewrite_moved_file_contents (4817), rewrite_workspace_imports (5107)}` | `plan_dissolve` (`3642`) -> `rewrite_workspace_imports` (`5107`).
- Apply slice: `run_without_db` (`src/app.rs:498`) -> `code_refactor` (`src/app.rs:1987`) -> `apply_plan` (`crates/code/src/refactor/apply.rs:35`) -> `apply_plan_inner` (`39`) -> `{create_dirs_tracked (206), footnote_code::sync (245)}`.
- Impact radius: `plan_rename`, `plan_move`, and `plan_dissolve` report `33 callers in 4 files, depth 3, 28 tests reach it: radius medium`; `rewrite_workspace_imports` reports `34 callers in 3 files, depth 3, 29 tests reach it: radius medium`; `rewrite_moved_file_contents` reports `32 callers in 3 files, depth 3, 28 tests reach it: radius medium`; `apply_plan_inner` reports `28 callers in 3 files, depth 3, 25 tests reach it: radius medium`.
- Why Arm G function recall stayed at `0.667` (`6/9` on `rev_prod`; `8/14 = 0.571` on `hunks`): Arm G planned functions include seeds and depth-1 **callers** (`plan_refactor`, `apply_plan`), whereas splitting monolithic planners into stage helpers modified three internal **callees** inside `crates/code/src/refactor/mod.rs` (`format_rust_mod_replacement`, `rewrite_rust_path_mod_prefix`, `try_rewrite_rust_nodes_prefix`).

**Drift check (`#524`):**

| Arm | Planned files | Matched / Unplanned / Unused | File recall | File precision | Function recall (`rev_prod` / `hunks`) | Drift % |
|---|---:|---|---:|---:|---|---:|
| **G** | `2` | `2` / `0` / `0` | `1.000` | `1.000` | `0.667` (`6/9`) / `0.571` (`8/14`) | `0.0%` |
| **N** | `2` | `2` / `0` / `0` | `1.000` | `1.000` | `0.667` (`6/9`) / `0.429` (`6/14`) | `0.0%` |

---

## Measured time and tokens

Every command across all `3` runs per arm on all `3` issues exited with code `0` (`0` errors). In `#527` Arm N, `rg -w -C 2` varied slightly across runs (`297,787`, `297,787`, `298,755` bytes); median values across the `3` runs are reported below.

| Issue | Tier | Arm | Commands | Bytes | Tokens est | Median wall s (3 runs) | File recall | File precision | Function recall | Drift % | Index build s (G only) |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `#611` | T1 | G | `5` | `58,237` | `14,560` | `1.005` | `1.000` | `0.800` | `1.000` (`1/1`) | `0.0%` | `4.156` |
| `#611` | T1 | N | `6` (`2` rg + `4` reads) | `124,751` | `31,188` | `0.159` | `1.000` | `0.667` | `1.000` (`1/1`) | `0.0%` | `—` |
| `#527` | T2 | G | `17` | `79,092` | `19,773` | `1.267` | `0.600` | `1.000` | `0.667` (`8/12`) | `40.0%` | `3.767` |
| `#527` | T2 | N | `11` (`8` rg + `3` reads) | `297,787` | `74,447` | `0.574` | `0.800` | `0.143` | `0.500` (`6/12`) | `20.0%` | `—` |
| `#524` | T3 | G | `13` | `105,307` | `26,327` | `1.272` | `1.000` | `1.000` | `0.667` (`6/9`) | `0.0%` | `3.970` |
| `#524` | T3 | N | `14` (`12` rg + `2` reads) | `107,598` | `26,900` | `0.876` | `1.000` | `1.000` | `0.667` (`6/9`) | `0.0%` | `—` |

*Note on `Function recall` column:* values shown are against `code-impact --diff AFTER..BEFORE` `kind == "function"` (`#611`: `1/1`, `#527`: `8/12` vs `6/12`, `#524`: `6/9` vs `6/9`). Measured against `git diff -U0 BEFORE AFTER` `fn` hunk headers, function recall is `#611`: `0.000` (`0/3` test functions) for both arms, `#527`: `0.500` (`7/14`) G vs `0.357` (`5/14`) N, and `#524`: `0.571` (`8/14`) G vs `0.429` (`6/14`) N.

---

## Decision

Applying the pre-registered decision rule mechanically:

- **Go condition check (`#527` and `#524`):**
  1. `file recall G >= N` on both: **FAIL** (`#527`: `0.600 < 0.800`; `#524`: `1.000 >= 1.000`).
  2. `recall G > N or tokens G <= 0.5 * tokens N` on both: **FAIL** (`#527`: `19,773 <= 37,223.5` passes; `#524`: `1.000` not `> 1.000` and `26,327` not `<= 13,450`).
  3. `function recall G >= 0.8` on both: **FAIL** (`#527`: `0.667` / `0.500`; `#524`: `0.667` / `0.571`).
  4. `warm planning wall time G <= 10 s` per issue: **PASS** (`1.267 s` and `1.272 s`).
- **Conditional Go condition check (`#524` only):**
  1. `file recall G >= N`: **PASS** (`1.000 >= 1.000`).
  2. `recall G > N or tokens G <= 0.5 * tokens N`: **FAIL** (`26,327` tokens is `97.9%` of Arm N's `26,900` tokens; `code-map --depth 2` alone consumes `61,193` bytes = `15,299` tokens, already above `0.5 * tokens N`).
  3. `function recall G >= 0.8`: **FAIL** (`0.667` against `rev_prod`, `0.571` against `hunks`).
  4. `warm planning wall time G <= 10 s`: **PASS** (`1.272 s`).
- **Verdict:** **No-Go (Rejected)**. Neither **Go** nor **Conditional Go** cleared the pre-registered gates.

**User gain:** You now have a measured answer showing that a pre-built map of the code does not make planning cheaper or more accurate than plain search, so no extra planning step is added.

### Consequences

1. **Do not add a spec-first planning command, hook gate, or `T1/T2/T3` planner workflow** on top of the code graph. Existing ad-hoc `footnote code`, `footnote code-impact`, and `footnote code-map` tools remain unchanged and optional.
2. **Keep `code-map --depth 2` out of routine planning loops:** at `54,448`–`61,193` bytes (`13,612`–`15,299` tokens) per call on this repository, an unconditional `code-map` payload wipes out Arm G's token advantage when named files are small or few (`#524`).
3. **Why graph planning missed functions (`0.667` recall on `#524` and `#527`):** `code-impact` walks **callers** (upward blast radius), whereas refactoring and module extraction edits primarily touch **callees** inside the target module (`format_rust_mod_replacement`, `rewrite_rust_path_mod_prefix`, `try_rewrite_rust_nodes_prefix` in `#524`) or `pub use` re-exports (`crates/code/src/lib.rs` in `#527`).

### Reopening conditions

Re-evaluate only if at least two of the following land:

1. **Bidirectional planning slice** (`code` + callees + `pub use` re-exports + `#[cfg(test)]` glob-import edges) raises function recall on `#524` and `#527` to `>= 0.80` without inflating file false positives.
2. **Compact architecture summary** shrinks `code-map --depth 2` (or omits it when named files are already known) so Arm G total payload on `#524` drops to `<= 0.5 * tokens N` (`<= 13,450` tokens).
3. **Live agent end-to-end A/B** shows statistically significant reduction in edit-phase drift or total session cost on `T3` multi-file tasks compared to `rg` + `read`.

### Plain-text follow-ups

- Note as an engineering follow-up (no issue filed): `code-impact --diff <BASE>` parses `+` hunk ranges via `parse_unified_diff`, which matches working-tree/`AFTER` line numbers cleanly against an `AFTER` index, not `BEFORE..AFTER` against a `BEFORE` index.
- Note as an engineering follow-up (no issue filed): `#[cfg(test)]` modules using `use super::*;` (such as `src/hook/tests/budget.rs` calling `extract_file_imports`) are not linked as callers/tests in the `tree-sitter` parser tier.

---

## Limits and what wasn't checked

- **No LLM run:** both arms were measured deterministically via `plan333.py` without running a live coding model, so downstream agent reasoning, prompt caching, and edit-time recovery were not tested.
- **One machine:** measured on a single `Microsoft Windows 11 Home` host (`Intel(R) Core(TM) 7 240H`, `15%` idle CPU load); Linux and macOS I/O and process-spawn timings were not measured.
- **Parser tier only:** all `footnote 0.17.0` measurements ran with `FOOTNOTE_CODE_PARSER=1` (`origin = "resolved"`), not compiler-grade SCIP (`rust-analyzer scip`); the installed `footnote 0.14.0` binary at `C:/Users/dev/AppData/Local/Programs/footnote/footnote.exe` predates `FOOTNOTE_CODE_PARSER=1` and was not benchmarked across all three issues.
- **Manual seeds:** seed symbols and named files were extracted from each issue's own text rather than generated autonomously from an unseeded prompt.
- **Small sample (`n = 3` issues):** three historical Footnote Rust issues (`#611`, `#527`, `#524`) with `3` timed runs per arm; polyglot repositories (Python, TypeScript, Java) were not replayed.
- **`BENCHMARKS.md` row deferred:** no `BENCHMARKS.md` table entry or Rust code change was made in this ADR-only change.
