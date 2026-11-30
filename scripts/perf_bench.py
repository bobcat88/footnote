#!/usr/bin/env python3
"""Repeatable speed benchmark for Footnote hot paths (#366). Stdlib only.

    python scripts/perf_bench.py --runs 5 --out perf.json
    python scripts/perf_bench.py compare before.json after.json

Every input is pinned: a snapshot of this repo at CORPUS_COMMIT (extracted with
`git archive` into a temp dir, never the live checkout) and a fixed seed set of
memories. Every command runs with `FOOTNOTE_STATE_DIR` pointing at a throw-away
directory, offline, lexical only, so the real Footnote state is never touched.
Run it on an idle machine; see bench/README.md.
"""
from __future__ import annotations

import argparse
import io
import json
import math
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
import zipfile
from datetime import datetime, timezone
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
# Pinned corpus: the repo as of this commit (overridable with --corpus-commit).
CORPUS_COMMIT = "b48a7b64f31816ad4a5d88db040c01ed81ad11f0"
SCHEMA = 1
IMPACT_SYMBOL = "search"
PACK_TASK = "speed up the search path"
PACK_FILES = ["src/find.rs"]
FIND_QUERY = "daemon"
RECALL_QUERY = "why do we use sqlite"
SEED_TEXTS = [
    "We chose SQLite FTS5 for lexical search because it ships in the binary.",
    "The daemon keeps embedding models resident so recall by meaning stays fast.",
    "Hooks must never block the agent for more than a few milliseconds.",
    "Code graphs are built with tree-sitter and refreshed incrementally.",
    "Secrets are scanned before anything is written to the memory database.",
    "The launcher talks to the daemon over a named pipe on Windows.",
    "Docs indexes are shared per site and version on one machine.",
    "Embedding vectors are cached by content hash to skip repeated work.",
    "Recall is lexical BM25 when no embedding model is installed.",
    "Pack builds a bounded context packet for subagent handoffs.",
    "The audit log is append only and verified with a MAC key.",
    "Impact analysis walks callers up to a fixed depth and lists tests.",
]
SEED_MEMORIES = [{"kind": "fact", "scope": "user", "observed_at": "2026-11-01", "text": f"Benchmark memory {i}: {t}"} for i, t in enumerate(SEED_TEXTS)]
ALL_OPS = ["code-index", "code-impact", "pack", "find", "library-index", "docs-add", "docs-auto", "memory-recall"]

# Inherited FOOTNOTE_* variables are dropped, then these are pinned: offline, no
# GPU probe, no hooks, parser code graph (no rust-analyzer build, deterministic).
SANDBOX_ENV = {
    "FOOTNOTE_NO_LIVE_FETCH": "1",
    "FOOTNOTE_CODE_AUTOSYNC": "0",
    "FOOTNOTE_CODE_PARSER": "1",
    "FOOTNOTE_EMBED_DEVICE": "cpu",
    "FOOTNOTE_HOOK_OFF": "1",
}


# ---------------------------------------------------------------- pure parts

def median(values: list[float]) -> float:
    s = sorted(values)
    n = len(s)
    if n == 0:
        raise ValueError("no samples")
    mid = n // 2
    return s[mid] if n % 2 else (s[mid - 1] + s[mid]) / 2


def percentile(values: list[float], pct: float) -> float:
    """Nearest-rank percentile: the smallest sample with at least pct% of samples at or below it."""
    s = sorted(values)
    if not s:
        raise ValueError("no samples")
    rank = max(1, math.ceil(pct / 100 * len(s)))
    return s[rank - 1]


def summarize(samples: list[float]) -> dict:
    return {
        "runs": [round(x, 6) for x in samples],
        "median": round(median(samples), 6),
        "p95": round(percentile(samples, 95), 6),
        "min": round(min(samples), 6),
        "max": round(max(samples), 6),
    }


def pct_change(before: float, after: float) -> float | None:
    if before <= 0:
        return None
    return (after - before) / before * 100


def _ms(x: float) -> str:
    return f"{x * 1000:.1f}"


def _delta(d: float | None) -> str:
    return "n/a" if d is None else f"{d:+.1f}%"


def _grid(rows: list[tuple]) -> str:
    widths = [max(len(r[i]) for r in rows) for i in range(len(rows[0]))]
    lines = []
    for n, r in enumerate(rows):
        lines.append("  ".join(c.ljust(widths[0]) if i == 0 else c.rjust(widths[i]) for i, c in enumerate(r)))
        if n == 0:
            lines.append("  ".join("-" * w for w in widths))
    return "\n".join(lines)


def format_table(ops: dict) -> str:
    rows = [("op", "runs", "median ms", "p95 ms", "min ms", "max ms")]
    for name, r in ops.items():
        rows.append((name, str(len(r["runs"])), _ms(r["median"]), _ms(r["p95"]), _ms(r["min"]), _ms(r["max"])))
    return _grid(rows)


def compare_table(a: dict, b: dict) -> str:
    """Per-op median and p95 of two result files, with the change from A to B (negative is faster)."""
    rows = [("op", "A med ms", "B med ms", "med chg", "A p95 ms", "B p95 ms", "p95 chg")]
    for name in a["ops"]:
        if name not in b["ops"]:
            continue
        x, y = a["ops"][name], b["ops"][name]
        rows.append((
            name, _ms(x["median"]), _ms(y["median"]), _delta(pct_change(x["median"], y["median"])),
            _ms(x["p95"]), _ms(y["p95"]), _delta(pct_change(x["p95"], y["p95"])),
        ))
    out = _grid(rows)
    only = sorted(set(a["ops"]) ^ set(b["ops"]))
    if only:
        out += "\nnot in both files: " + ", ".join(only)
    return out


# ---------------------------------------------------------------- running

class BenchError(RuntimeError):
    pass


def _git(*args: str, binary: bool = False):
    p = subprocess.run(["git", *args], cwd=REPO, capture_output=True)
    if p.returncode != 0:
        raise BenchError(f"git {' '.join(args)} failed: {p.stderr.decode(errors='replace').strip()}")
    return p.stdout if binary else p.stdout.decode().strip()


def materialise_corpus(commit: str, dest: Path) -> None:
    """Extract the tree of `commit` (never the live checkout) into dest."""
    data = _git("archive", "--format=zip", commit, binary=True)
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        z.extractall(dest)


class Sandbox:
    """Temp dirs, a clean environment and the commands to run against them."""

    def __init__(self, binary: str, root: Path, corpus: Path):
        self.binary, self.root, self.corpus = binary, root, corpus
        self._n = 0
        self.home = root / "home"
        for sub in ("local", "roaming", "xdg"):
            (self.home / sub).mkdir(parents=True, exist_ok=True)

    def fresh_state(self) -> Path:
        self._n += 1
        d = self.root / f"state-{self._n}"
        d.mkdir()
        return d

    def env(self, state: Path) -> dict:
        env = {k: v for k, v in os.environ.items() if not k.startswith("FOOTNOTE_")}
        # Belt and braces: if the state override were ever ignored, files land in the sandbox.
        env.update(LOCALAPPDATA=str(self.home / "local"), APPDATA=str(self.home / "roaming"),
                   XDG_STATE_HOME=str(self.home / "xdg"), XDG_CONFIG_HOME=str(self.home / "xdg"))
        env.update(SANDBOX_ENV)
        env["FOOTNOTE_STATE_DIR"] = str(state)
        return env

    def run(self, state: Path, args: list[str], stdin: str | None = None) -> float:
        cmd = [self.binary, *args]
        t0 = time.perf_counter()
        p = subprocess.run(cmd, env=self.env(state), input=stdin, text=True, capture_output=True,
                           encoding="utf-8", errors="replace")
        dt = time.perf_counter() - t0
        if p.returncode != 0:
            raise BenchError(f"exit {p.returncode}: {' '.join(cmd)}\n{p.stderr.strip() or p.stdout.strip()}")
        return dt


def build_ops(sb: Sandbox) -> dict:
    """Each op: its arguments and whether every run starts from a fresh, empty state ("cold")."""
    c = str(sb.corpus)
    docs = str(sb.corpus / "docs")
    return {
        "code-index": {"cold": True, "args": lambda s: ["code-index", c]},
        "code-impact": {"cold": False, "args": lambda s: ["code-impact", IMPACT_SYMBOL, "--root", c]},
        "pack": {"cold": False, "args": lambda s: ["pack", "--task", PACK_TASK, "--root", c, "--files", *PACK_FILES]},
        "find": {"cold": False, "args": lambda s: ["find", FIND_QUERY]},
        "library-index": {"cold": True, "args": lambda s: ["index", docs, "--no-embed"]},
        "docs-add": {"cold": True, "args": lambda s: ["docs", "add", "--from", docs, "--site", "bench", "--no-embed"]},
        # `docs auto` without --yes only detects the stack and offers; --yes would crawl the network.
        "docs-auto": {"cold": False, "args": lambda s: ["docs", "auto", c]},
        "memory-recall": {"cold": False, "args": lambda s: ["--db", str(s / "memory.db"), "memory-recall", RECALL_QUERY]},
    }


def seed_warm_state(sb: Sandbox) -> Path:
    """One shared state for the read-only ops: code graph, docs corpus and memories, built outside the timers."""
    s = sb.fresh_state()
    sb.run(s, ["code-index", str(sb.corpus)])
    sb.run(s, ["index", str(sb.corpus / "docs"), "--no-embed"])
    sb.run(s, ["--db", str(s / "memory.db"), "remember"], stdin=json.dumps(SEED_MEMORIES))
    return s


def run_ops(sb: Sandbox, names: list[str], runs: int, warmup: int, log=print) -> dict:
    ops = build_ops(sb)
    warm = seed_warm_state(sb) if any(not ops[n]["cold"] for n in names) else None
    results = {}
    for name in names:
        op = ops[name]
        samples = []
        for i in range(warmup + runs):
            state = sb.fresh_state() if op["cold"] else warm
            dt = sb.run(state, op["args"](state))
            if op["cold"]:
                shutil.rmtree(state, ignore_errors=True)
            if i >= warmup:
                samples.append(dt)
        res = summarize(samples)
        res["cold"] = op["cold"]
        # Recorded without the machine's temp path, so a result file can be committed as is.
        root = str(sb.root)
        res["command"] = ["footnote", *(a.replace(root, "<sandbox>") for a in op["args"](Path("<state>")))]
        results[name] = res
        log(f"  {name}: median {_ms(res['median'])} ms")
    return results


def collect_meta(binary: str, corpus_commit: str, runs: int, warmup: int, binary_commit: str | None = None) -> dict:
    version = subprocess.run([binary, "--version"], capture_output=True, text=True).stdout.strip()
    return {
        "schema": SCHEMA,
        # File name only: the full path names the user's folders. `--version` has no commit, so it is given by hand.
        "binary": Path(shutil.which(binary) or binary).name,
        "version": version,
        "binary_commit": binary_commit,
        "corpus_commit": corpus_commit,
        "repo_head": _git("rev-parse", "HEAD"),
        "os": f"{platform.system()} {platform.release()} {platform.version()}",
        "machine": platform.machine(),
        "cpu": platform.processor(),
        "cpu_count": os.cpu_count(),
        "python": platform.python_version(),
        "runs": runs,
        "warmup": warmup,
        "timestamp": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "env": SANDBOX_ENV,
    }


def cmd_run(args) -> int:
    names = list(ALL_OPS)
    if args.only:
        names = [n.strip() for n in args.only.split(",") if n.strip()]
        bad = [n for n in names if n not in ALL_OPS]
        if bad or not names:
            print(f"unknown op(s): {', '.join(bad)}; known: {', '.join(ALL_OPS)}", file=sys.stderr)
            return 2
    if args.runs < 1 or args.warmup < 0:
        print("--runs must be >= 1 and --warmup >= 0", file=sys.stderr)
        return 2
    if shutil.which(args.binary) is None:
        print(f"binary not found: {args.binary}", file=sys.stderr)
        return 2
    meta = collect_meta(args.binary, args.corpus_commit, args.runs, args.warmup, args.binary_commit)
    print(f"{meta['version']} | corpus {args.corpus_commit[:10]} | {args.runs} runs, {args.warmup} warmup")
    with tempfile.TemporaryDirectory(prefix="fn-perf-", ignore_cleanup_errors=True) as tmp:
        root = Path(tmp)
        corpus = root / "corpus"
        corpus.mkdir()
        materialise_corpus(args.corpus_commit, corpus)
        results = run_ops(Sandbox(args.binary, root, corpus), names, args.runs, args.warmup)
    print()
    print(format_table(results))
    if args.out:
        Path(args.out).write_text(json.dumps({"meta": meta, "ops": results}, indent=2) + "\n", encoding="utf-8")
        print(f"\nwrote {args.out}")
    return 0


def cmd_compare(args) -> int:
    a = json.loads(Path(args.a).read_text(encoding="utf-8"))
    b = json.loads(Path(args.b).read_text(encoding="utf-8"))
    for tag, d in (("A", a), ("B", b)):
        m = d["meta"]
        built = (m.get("binary_commit") or "commit ?")[:10]
        print(f"{tag}: {m['version']} ({built}) {m['binary']} corpus {m['corpus_commit'][:10]} {m['timestamp']}")
    if a["meta"]["corpus_commit"] != b["meta"]["corpus_commit"]:
        print("warning: the corpus commits differ; the numbers are not comparable", file=sys.stderr)
    print()
    print(compare_table(a, b))
    return 0


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "compare":
        p = argparse.ArgumentParser(prog="perf_bench.py compare",
                                    description="Compare two result files (negative change = faster).")
        p.add_argument("a")
        p.add_argument("b")
        return cmd_compare(p.parse_args(argv[1:]))
    p = argparse.ArgumentParser(
        description="Repeatable speed benchmark for Footnote hot paths. "
                    "Use `perf_bench.py compare A.json B.json` to compare two result files.")
    p.add_argument("--binary", default="footnote", help="footnote binary (default: footnote on PATH)")
    p.add_argument("--runs", type=int, default=5, help="timed runs per op (default 5)")
    p.add_argument("--warmup", type=int, default=1, help="untimed runs per op (default 1)")
    p.add_argument("--out", help="write results as JSON to this path")
    p.add_argument("--only", help=f"comma-separated ops (default all): {', '.join(ALL_OPS)}")
    p.add_argument("--corpus-commit", default=CORPUS_COMMIT, help="repo commit used as the corpus (default: pinned)")
    p.add_argument("--binary-commit", help="commit the binary was built from, recorded in the result")
    try:
        return cmd_run(p.parse_args(argv))
    except BenchError as e:
        print(f"FAILED: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
