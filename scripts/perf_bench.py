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
import re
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
REAL_DEFAULT_OPS = [
    "find-cold",
    "find",
    "hook-prompt",
    "daemon-mcp",
    "mcp-recall",
    "memory-remember",
    "memory-pack",
    "memory-anchored",
]
REAL_OPS = [*REAL_DEFAULT_OPS, "code-index", "memory-remember-embed"]
PROFILES = ("small", "real")
REAL_CORPORA_COUNT = 24
REAL_EMBEDDED_CORPORA = 4
REAL_MODEL_PAIR = ("bekko-a8m", "gte-small")
REMEMBER_BENCH_ITEMS = [
    {
        "kind": "fact",
        "scope": "bench",
        "observed_at": "2026-11-01",
        "text": "Benchmark write memory: SQLite WAL keeps concurrent readers unblocked.",
        "tags": ["sqlite", "bench"],
    }
]
ANCHORED_BENCH_ITEMS = [
    {
        "kind": "fix",
        "scope": "global",
        "observed_at": "2026-11-02",
        "text": "Keep `src/find.rs` anchored lookup on the index path without full scans.",
        "code": ["src/find.rs"],
        "tags": ["perf"],
    },
    {
        "kind": "fact",
        "scope": "global",
        "observed_at": "2026-11-01",
        "text": "Anchored benchmark fact referencing `src/find.rs`.",
        "code": ["src/find.rs"],
    },
]
HOOK_PROMPT_EVENT = {
    "hook_event_name": "UserPromptSubmit",
    "session_id": "bench-real-session",
    "prompt": "Why did we choose sqlite for lexical search?",
}
HOOK_ANCHORED_EVENT = {
    "hook_event_name": "PreToolUse",
    "tool_name": "Edit",
    "tool_input": {
        "file_path": "src/find.rs",
        "old_string": "search",
        "new_string": "search",
    },
}
MCP_INIT_AND_STATS = (
    json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})
    + "\n"
    + json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "footnote_stats", "arguments": {}}})
    + "\n"
)
MCP_INIT_AND_RECALL = (
    json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})
    + "\n"
    + json.dumps({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": "footnote_recall", "arguments": {"query": RECALL_QUERY, "mode": "lexical", "limit": 5}},
    })
    + "\n"
)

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

    def env(self, state: Path, extra: dict | None = None, drop: tuple[str, ...] = ()) -> dict:
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith("FOOTNOTE_")}
        for key in ("FOOTNOTE_RUNTIME_DIR", "FOOTNOTE_PLUGINS_DIR", "FOOTNOTE_MODELS_DIR"):
            env.pop(key, None)
        # Belt and braces: if the state override were ever ignored, files land in the sandbox.
        env.update(LOCALAPPDATA=str(self.home / "local"), APPDATA=str(self.home / "roaming"),
                   XDG_STATE_HOME=str(self.home / "xdg"), XDG_CONFIG_HOME=str(self.home / "xdg"))
        env.update(SANDBOX_ENV)
        env["FOOTNOTE_STATE_DIR"] = str(state)
        for k in drop:
            env.pop(k, None)
        if extra:
            env.update(extra)
        return env

    def run_capture(
        self,
        state: Path,
        args: list[str],
        stdin: str | None = None,
        extra_env: dict | None = None,
        drop_env: tuple[str, ...] = (),
    ) -> tuple[float, str, str]:
        cmd = [self.binary, *args]
        t0 = time.perf_counter()
        p = subprocess.run(cmd, env=self.env(state, extra=extra_env, drop=drop_env), input=stdin, text=True,
                           capture_output=True, encoding="utf-8", errors="replace")
        dt = time.perf_counter() - t0
        if p.returncode != 0:
            raise BenchError(f"exit {p.returncode}: {' '.join(cmd)}\n{p.stderr.strip() or p.stdout.strip()}")
        return dt, p.stdout, p.stderr

    def run(self, state: Path, args: list[str], stdin: str | None = None) -> float:
        dt, _, _ = self.run_capture(state, args, stdin=stdin)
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
        result_keys: list[str] | None = None
        for i in range(warmup + runs):
            state = sb.fresh_state() if op["cold"] else warm
            if name == "memory-recall":
                dt, stdout, _ = sb.run_capture(state, op["args"](state))
                if i >= warmup and result_keys is None:
                    result_keys = extract_memory_recall_result_keys(stdout)
            else:
                dt = sb.run(state, op["args"](state))
            if op["cold"]:
                shutil.rmtree(state, ignore_errors=True)
            if i >= warmup:
                samples.append(dt)
        res = summarize(samples)
        res["cold"] = op["cold"]
        if result_keys is not None:
            res["result_keys"] = result_keys
        # Recorded without the machine's temp path, so a result file can be committed as is.
        root = str(sb.root)
        res["command"] = ["footnote", *(a.replace(root, "<sandbox>") for a in op["args"](Path("<state>")))]
        results[name] = res
        log(f"  {name}: median {_ms(res['median'])} ms")
    return results


def extract_find_result_keys(stdout: str) -> list[str]:
    """Deterministic, path-free result keys from `footnote find` JSON output for parity checks."""
    try:
        data = json.loads(stdout)
    except json.JSONDecodeError:
        return []
    keys: list[str] = []
    for prod in data.get("products", []):
        pname = prod.get("product", "unknown")
        for item in prod.get("results", []):
            src = Path(str(item.get("source", ""))).name if item.get("source") else ""
            ident = item.get("id")
            if ident is None:
                ident = item.get("detail") or item.get("title") or ""
            keys.append(f"{pname}:{src}:{ident}")
    return keys


def extract_memory_recall_result_keys(stdout: str) -> list[str]:
    """Deterministic, path-free result keys from `footnote memory-recall` JSON output."""
    try:
        data = json.loads(stdout)
    except json.JSONDecodeError:
        return []
    if not isinstance(data, dict):
        return []
    keys: list[str] = []
    for item in data.get("memories", []):
        if not isinstance(item, dict):
            continue
        scope = str(item.get("scope", ""))
        kind = str(item.get("kind", ""))
        ident = item.get("id", "")
        keys.append(f"memory:{kind}:{scope}:{ident}")
    return keys


_HOOK_ID_RE = re.compile(r"\[id\s+(\d+)\b")


def extract_hook_prompt_result_keys(stdout: str) -> list[str]:
    """Deterministic, path-free result keys from `footnote hook` UserPromptSubmit JSON output."""
    text = stdout.strip()
    if not text:
        return []
    try:
        data = json.loads(text)
    except json.JSONDecodeError:
        return []
    if not isinstance(data, dict):
        return []
    keys: list[str] = []
    hso = data.get("hookSpecificOutput")
    if isinstance(hso, dict):
        ev = hso.get("hookEventName")
        if isinstance(ev, str) and ev:
            keys.append(f"hook:event:{ev}")
        ctx = hso.get("additionalContext")
    else:
        ctx = data.get("additionalContext") or data.get("systemMessage")
    if isinstance(ctx, str) and ctx:
        ids = _HOOK_ID_RE.findall(ctx)
        if ids:
            for mid in ids:
                keys.append(f"hook:memory:{mid}")
        else:
            keys.append(f"hook:ctx_lines:{len(ctx.splitlines())}")
    return keys


_MCP_PATH_KEYS = frozenset({"db", "path", "state_dir", "root", "cwd", "version", "timestamp", "endpoint"})


def extract_mcp_result_keys(stdout: str) -> list[str]:
    """Deterministic, path-free result keys from newline-delimited MCP JSON-RPC responses."""
    keys: list[str] = []
    for raw_line in stdout.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(msg, dict):
            continue
        if "error" in msg and "result" not in msg:
            code = msg["error"].get("code", "") if isinstance(msg["error"], dict) else ""
            keys.append(f"mcp:rpc_error:{code}")
            continue
        result = msg.get("result")
        if not isinstance(result, dict):
            continue
        srv = result.get("serverInfo")
        if isinstance(srv, dict) and isinstance(srv.get("name"), str):
            keys.append(f"mcp:init:{srv['name']}")
            continue
        if result.get("isError"):
            keys.append("mcp:tool_error")
            continue
        content = result.get("content")
        if not isinstance(content, list):
            continue
        for part in content:
            if not isinstance(part, dict) or not isinstance(part.get("text"), str):
                continue
            body_text = part["text"]
            try:
                body = json.loads(body_text)
            except json.JSONDecodeError:
                keys.append(f"mcp:text_lines:{len(body_text.splitlines())}")
                continue
            if isinstance(body, dict) and isinstance(body.get("memories"), list):
                keys.extend(extract_memory_recall_result_keys(body_text))
            elif isinstance(body, dict) and isinstance(body.get("products"), list):
                keys.extend(extract_find_result_keys(body_text))
            elif isinstance(body, dict):
                for k in sorted(body):
                    if k in _MCP_PATH_KEYS:
                        continue
                    v = body[k]
                    if isinstance(v, (bool, int)):
                        keys.append(f"mcp:stat:{k}={v}")
                    elif isinstance(v, list):
                        keys.append(f"mcp:stat:{k}_len={len(v)}")
                    elif isinstance(v, dict):
                        keys.append(f"mcp:stat:{k}_keys={len(v)}")
    return keys


def detect_local_models() -> list[Path]:
    """Find installed Footnote embedding model dirs on this machine (empty in CI or offline)."""
    if os.environ.get("CI"):
        return []
    candidates: list[Path] = []
    if sys.platform == "win32":
        local = os.environ.get("LOCALAPPDATA")
        if local:
            candidates.append(Path(local) / "footnote" / "models")
    else:
        xdg = os.environ.get("XDG_STATE_HOME")
        if xdg:
            candidates.append(Path(xdg) / "footnote" / "models")
        candidates.append(Path.home() / ".local" / "state" / "footnote" / "models")
    for base in candidates:
        if base.is_dir():
            found = sorted(p for p in base.iterdir() if p.is_dir() and (p / "manifest.json").is_file())
            if found:
                return found
    return []


def _copy_model_dir(src: Path, dst: Path) -> None:
    """Copy a model directory without symlinks (hardlink when possible, else copy2)."""
    dst.mkdir(parents=True, exist_ok=True)
    for item in src.iterdir():
        target = dst / item.name
        if item.is_dir():
            _copy_model_dir(item, target)
        elif item.is_file():
            try:
                os.link(item, target)
            except OSError:
                shutil.copy2(item, target)


def select_real_models(available: list[Path], log=None) -> list[Path]:
    """Pick the shipped embedding model pair for `--profile real`, or none if either is missing."""
    by_name = {p.name: p for p in available}
    missing = [name for name in REAL_MODEL_PAIR if name not in by_name]
    if missing:
        msg = (
            f"warning: --profile real requires models {', '.join(REAL_MODEL_PAIR)}; "
            f"missing {', '.join(missing)}; running without embeddings"
        )
        if log is not None:
            log(msg)
        else:
            print(msg, file=sys.stderr)
        return []
    return [by_name[name] for name in REAL_MODEL_PAIR]


def seed_real_state(sb: Sandbox, use_models: bool = True) -> tuple[Path, dict]:
    """Build a deterministic 24-corpus + memory sandbox state for `--profile real` (#384)."""
    s = sb.fresh_state()
    docs_root = sb.corpus / "docs"
    md_files = sorted(p for p in docs_root.rglob("*.md") if p.is_file())
    if not md_files:
        raise BenchError(f"no markdown files found under {docs_root}")

    local_models = select_real_models(detect_local_models()) if use_models else []
    models_used: list[str] = []
    if local_models:
        models_dir = s / "models"
        for m in local_models:
            _copy_model_dir(m, models_dir / m.name)
            models_used.append(m.name)

    corpora_src = sb.root / "real-corpora"
    corpora_src.mkdir(parents=True, exist_ok=True)
    embedded_count = 0
    for i in range(REAL_CORPORA_COUNT):
        folder = corpora_src / f"corpus-{i + 1:02d}"
        folder.mkdir(parents=True, exist_ok=True)
        for j in range(3):
            src_file = md_files[(i * 3 + j) % len(md_files)]
            dst_file = folder / f"{j:02d}-{src_file.name}"
            shutil.copy2(src_file, dst_file)
        site = f"corpus-{i + 1:02d}"
        args = ["docs", "add", "--from", str(folder), "--site", site]
        if models_used and i < REAL_EMBEDDED_CORPORA:
            embedded_count += 1
        else:
            args.append("--no-embed")
        sb.run(s, args)

    sb.run(s, ["--db", str(s / "memory.db"), "remember"], stdin=json.dumps(SEED_MEMORIES))
    sb.run(s, ["code-index", str(sb.corpus)])

    info = {
        "corpora": REAL_CORPORA_COUNT,
        "embedded_corpora": embedded_count,
        "embeddings_enabled": embedded_count > 0,
        "models_used": models_used,
    }
    return s, info


def run_real_ops(sb: Sandbox, names: list[str], runs: int, warmup: int, use_models: bool = True, log=print) -> tuple[dict, dict]:
    """Run the `--profile real` benchmark suite in a self-contained sandbox."""
    state, real_info = seed_real_state(sb, use_models=use_models)
    results: dict = {}
    root = str(sb.root)

    if "find-cold" in names:
        dt, stdout, _ = sb.run_capture(state, ["find", FIND_QUERY])
        res = summarize([dt])
        res["cold"] = True
        res["command"] = ["footnote", "find", FIND_QUERY]
        res["result_keys"] = extract_find_result_keys(stdout)
        results["find-cold"] = res
        log(f"  find-cold: median {_ms(res['median'])} ms")

    if "find" in names:
        samples: list[float] = []
        result_keys: list[str] = []
        for i in range(warmup + runs):
            dt, stdout, _ = sb.run_capture(state, ["find", FIND_QUERY])
            if i >= warmup:
                samples.append(dt)
                if not result_keys:
                    result_keys = extract_find_result_keys(stdout)
        res = summarize(samples)
        res["cold"] = False
        res["command"] = ["footnote", "find", FIND_QUERY]
        res["result_keys"] = result_keys
        results["find"] = res
        log(f"  find: median {_ms(res['median'])} ms (p95 {_ms(res['p95'])} ms)")

    if "hook-prompt" in names:
        hook_payload = json.dumps({**HOOK_PROMPT_EVENT, "cwd": str(sb.corpus)})
        samples = []
        result_keys = []
        for i in range(warmup + runs):
            dt, stdout, _ = sb.run_capture(state, ["hook"], stdin=hook_payload, drop_env=("FOOTNOTE_HOOK_OFF",))
            if i >= warmup:
                samples.append(dt)
                if not result_keys:
                    result_keys = extract_hook_prompt_result_keys(stdout)
        res = summarize(samples)
        res["cold"] = False
        res["command"] = ["footnote", "hook"]
        res["result_keys"] = result_keys
        results["hook-prompt"] = res
        log(f"  hook-prompt: median {_ms(res['median'])} ms")

    if "daemon-mcp" in names or "mcp-recall" in names:
        db_path = str(state / "memory.db")
        daemon_proc = subprocess.Popen(
            [sb.binary, "--db", db_path, "serve", "--mcp", "--daemon", "--no-audit"],
            env=sb.env(state),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            # Wait for the daemon to publish its endpoint instead of a fixed pause, so no warmup or timed run is
            # served in-process because the daemon was not up yet. (`daemon` is not a subcommand: it is `serve --mcp --daemon`.)
            endpoint = state / "daemon.endpoint"
            ready_by = time.monotonic() + 60
            while not endpoint.exists():
                if daemon_proc.poll() is not None:
                    raise BenchError(f"daemon-mcp: the daemon exited with {daemon_proc.returncode} before it was ready")
                if time.monotonic() > ready_by:
                    raise BenchError("daemon-mcp: the daemon published no endpoint within 60 s")
                time.sleep(0.01)

            if "daemon-mcp" in names:
                samples = []
                result_keys = []
                for i in range(warmup + runs):
                    dt, stdout, _ = sb.run_capture(state, ["--db", db_path, "mcp"], stdin=MCP_INIT_AND_STATS)
                    if "serverInfo" not in stdout:
                        raise BenchError(f"daemon-mcp response missing serverInfo: {stdout[:200]}")
                    if i >= warmup:
                        samples.append(dt)
                        if not result_keys:
                            result_keys = extract_mcp_result_keys(stdout)
                res = summarize(samples)
                res["cold"] = False
                res["command"] = ["footnote", "--db", db_path.replace(root, "<sandbox>"), "mcp"]
                res["result_keys"] = result_keys
                results["daemon-mcp"] = res
                log(f"  daemon-mcp: median {_ms(res['median'])} ms")

            if "mcp-recall" in names:
                samples = []
                result_keys = []
                for i in range(warmup + runs):
                    dt, stdout, _ = sb.run_capture(state, ["--db", db_path, "mcp"], stdin=MCP_INIT_AND_RECALL)
                    if "serverInfo" not in stdout:
                        raise BenchError(f"mcp-recall response missing serverInfo: {stdout[:200]}")
                    if i >= warmup:
                        samples.append(dt)
                        if not result_keys:
                            result_keys = extract_mcp_result_keys(stdout)
                res = summarize(samples)
                res["cold"] = False
                res["command"] = ["footnote", "--db", db_path.replace(root, "<sandbox>"), "mcp", "(footnote_recall)"]
                res["result_keys"] = result_keys
                results["mcp-recall"] = res
                log(f"  mcp-recall: median {_ms(res['median'])} ms")
        finally:
            daemon_proc.terminate()
            try:
                daemon_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon_proc.kill()
                daemon_proc.wait(timeout=5)

    if "memory-remember" in names:
        remember_stdin = json.dumps(REMEMBER_BENCH_ITEMS)
        samples = []
        for i in range(warmup + runs):
            tmp_state = sb.fresh_state()
            try:
                dt = sb.run(tmp_state, ["--db", str(tmp_state / "memory.db"), "remember"], stdin=remember_stdin)
            finally:
                shutil.rmtree(tmp_state, ignore_errors=True)
            if i >= warmup:
                samples.append(dt)
        res = summarize(samples)
        res["cold"] = True
        res["command"] = ["footnote", "--db", "<state>/memory.db", "remember"]
        results["memory-remember"] = res
        log(f"  memory-remember: median {_ms(res['median'])} ms")

    if "memory-remember-embed" in names:
        # Cold CLI save with `--model` (#1075): loads the models seeded above, so it is skipped when none are installed.
        models = sorted(real_info["models_used"])
        if not models:
            log("  memory-remember-embed: skipped (no local embedding models)")
        else:
            flags = [a for m in models for a in ("--model", str(state / "models" / m))]
            samples = []
            for i in range(warmup + runs):
                tmp_state = sb.fresh_state()
                try:
                    dt = sb.run(tmp_state, ["--db", str(tmp_state / "memory.db"), "remember", *flags],
                                stdin=json.dumps(REMEMBER_BENCH_ITEMS))
                finally:
                    shutil.rmtree(tmp_state, ignore_errors=True)
                if i >= warmup:
                    samples.append(dt)
            res = summarize(samples)
            res["cold"] = True
            res["command"] = ["footnote", "--db", "<state>/memory.db", "remember",
                              *(a for m in models for a in ("--model", m))]
            results["memory-remember-embed"] = res
            log(f"  memory-remember-embed: median {_ms(res['median'])} ms")

    if "memory-pack" in names:
        db_path = str(state / "memory.db")
        samples = []
        for i in range(warmup + runs):
            dt = sb.run(state, ["--db", db_path, "memory-pack"])
            if i >= warmup:
                samples.append(dt)
        res = summarize(samples)
        res["cold"] = False
        res["command"] = ["footnote", "--db", db_path.replace(root, "<sandbox>"), "memory-pack"]
        results["memory-pack"] = res
        log(f"  memory-pack: median {_ms(res['median'])} ms")

    if "memory-anchored" in names:
        anchored_state = sb.fresh_state()
        try:
            sb.run(
                anchored_state,
                ["--db", str(anchored_state / "memory.db"), "remember"],
                stdin=json.dumps([*SEED_MEMORIES, *ANCHORED_BENCH_ITEMS]),
            )
            samples = []
            for i in range(warmup + runs):
                event = {
                    **HOOK_ANCHORED_EVENT,
                    "session_id": f"bench-anchored-{i}",
                    "cwd": str(sb.corpus),
                }
                dt, _, _ = sb.run_capture(
                    anchored_state,
                    ["hook"],
                    stdin=json.dumps(event),
                    drop_env=("FOOTNOTE_HOOK_OFF",),
                )
                if i >= warmup:
                    samples.append(dt)
        finally:
            shutil.rmtree(anchored_state, ignore_errors=True)
        res = summarize(samples)
        res["cold"] = False
        res["command"] = ["footnote", "hook", "(PreToolUse Edit src/find.rs)"]
        results["memory-anchored"] = res
        log(f"  memory-anchored: median {_ms(res['median'])} ms")

    if "code-index" in names:
        samples = []
        for i in range(warmup + runs):
            tmp_state = sb.fresh_state()
            try:
                dt = sb.run(tmp_state, ["code-index", str(sb.corpus)])
            finally:
                shutil.rmtree(tmp_state, ignore_errors=True)
            if i >= warmup:
                samples.append(dt)
        res = summarize(samples)
        res["cold"] = True
        res["command"] = ["footnote", "code-index", "<sandbox>/corpus"]
        results["code-index"] = res
        log(f"  code-index: median {_ms(res['median'])} ms")

    return results, real_info


def collect_meta(
    binary: str,
    corpus_commit: str,
    runs: int,
    warmup: int,
    binary_commit: str | None = None,
    profile: str = "small",
    real_profile: dict | None = None,
) -> dict:
    version = subprocess.run([binary, "--version"], capture_output=True, text=True).stdout.strip()
    meta = {
        "schema": SCHEMA,
        "profile": profile,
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
    if real_profile is not None:
        meta["real_profile"] = real_profile
    return meta


def cmd_run(args) -> int:
    profile = args.profile
    valid_ops = REAL_OPS if profile == "real" else ALL_OPS
    names = list(REAL_DEFAULT_OPS if profile == "real" else ALL_OPS)
    if args.only:
        names = [n.strip() for n in args.only.split(",") if n.strip()]
        bad = [n for n in names if n not in valid_ops]
        if bad or not names:
            print(f"unknown op(s) for profile {profile}: {', '.join(bad)}; known: {', '.join(valid_ops)}", file=sys.stderr)
            return 2
    if args.runs < 1 or args.warmup < 0:
        print("--runs must be >= 1 and --warmup >= 0", file=sys.stderr)
        return 2
    if shutil.which(args.binary) is None:
        print(f"binary not found: {args.binary}", file=sys.stderr)
        return 2
    real_info: dict | None = None
    with tempfile.TemporaryDirectory(prefix="fn-perf-", ignore_cleanup_errors=True) as tmp:
        root = Path(tmp)
        corpus = root / "corpus"
        corpus.mkdir()
        materialise_corpus(args.corpus_commit, corpus)
        sb = Sandbox(args.binary, root, corpus)
        version = subprocess.run([args.binary, "--version"], capture_output=True, text=True).stdout.strip()
        print(f"{version} | profile {profile} | corpus {args.corpus_commit[:10]} | {args.runs} runs, {args.warmup} warmup")
        if profile == "real":
            results, real_info = run_real_ops(sb, names, args.runs, args.warmup, use_models=not args.no_embed)
        else:
            results = run_ops(sb, names, args.runs, args.warmup)
    meta = collect_meta(args.binary, args.corpus_commit, args.runs, args.warmup, args.binary_commit,
                        profile=profile, real_profile=real_info)
    print()
    print(format_table(results))
    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps({"meta": meta, "ops": results}, indent=2) + "\n", encoding="utf-8")
        print(f"\nwrote {args.out}")
    return 0


def evaluate_compare_gates(
    a: dict,
    b: dict,
    *,
    fail_on_parity: bool = False,
    max_regression_pct: float | None = None,
    allow_mismatch: bool = False,
) -> list[str]:
    """Return gate failure descriptions: profile/embedding mismatch (unless allowed), coverage (always), then opt-in parity and regression checks."""
    failures: list[str] = []
    if not allow_mismatch:
        ma, mb = a.get("meta", {}), b.get("meta", {})
        rpa, rpb = ma.get("real_profile") or {}, mb.get("real_profile") or {}
        checks = (
            ("profile", ma.get("profile", "small"), mb.get("profile", "small")),
            ("embeddings_enabled", bool(rpa.get("embeddings_enabled", False)), bool(rpb.get("embeddings_enabled", False))),
            ("models_used", list(rpa.get("models_used", [])), list(rpb.get("models_used", []))),
        )
        for field, va, vb in checks:
            if va != vb:
                failures.append(
                    f"mismatch in {field}: A={va!r} vs B={vb!r} (pass --allow-mismatch to compare anyway)"
                )
    missing = [name for name in a["ops"] if name not in b["ops"]]
    if missing:
        failures.append(f"B is missing expected op(s): {', '.join(missing)}")
    if not set(a["ops"]) & set(b["ops"]):
        failures.append("compared 0 ops: A and B share none")
    if fail_on_parity:
        for name in a["ops"]:
            if name in b["ops"] and "result_keys" in a["ops"][name] and "result_keys" in b["ops"][name]:
                ka, kb = a["ops"][name]["result_keys"], b["ops"][name]["result_keys"]
                if ka != kb:
                    failures.append(f"parity mismatch on [{name}]: A={len(ka)} vs B={len(kb)}")
    if max_regression_pct is not None:
        for name in a["ops"]:
            if name not in b["ops"]:
                continue
            x, y = a["ops"][name], b["ops"][name]
            for stat in ("median", "p95"):
                chg = pct_change(x[stat], y[stat])
                if chg is not None and chg > max_regression_pct:
                    failures.append(
                        f"regression on [{name}] {stat}: {_ms(x[stat])} -> {_ms(y[stat])} ms "
                        f"({chg:+.1f}% > +{max_regression_pct:.1f}%)"
                    )
    return failures


def cmd_compare(args) -> int:
    if args.max_regression_pct is not None and args.max_regression_pct < 0:
        print("--max-regression-pct must be >= 0", file=sys.stderr)
        return 2
    a = json.loads(Path(args.a).read_text(encoding="utf-8"))
    b = json.loads(Path(args.b).read_text(encoding="utf-8"))
    for tag, d in (("A", a), ("B", b)):
        m = d["meta"]
        built = (m.get("binary_commit") or "commit ?")[:10]
        prof = m.get("profile", "small")
        print(f"{tag}: {m['version']} ({built}) {m['binary']} profile={prof} corpus {m['corpus_commit'][:10]} {m['timestamp']}")
    if a["meta"]["corpus_commit"] != b["meta"]["corpus_commit"]:
        print("warning: the corpus commits differ; the numbers are not comparable", file=sys.stderr)
    print()
    print(compare_table(a, b))
    for name in a["ops"]:
        if name in b["ops"] and "result_keys" in a["ops"][name] and "result_keys" in b["ops"][name]:
            ka, kb = a["ops"][name]["result_keys"], b["ops"][name]["result_keys"]
            status = f"MATCH ({len(ka)} results)" if ka == kb else f"MISMATCH (A={len(ka)}, B={len(kb)})"
            print(f"parity [{name}]: {status}")
    failures = evaluate_compare_gates(
        a,
        b,
        fail_on_parity=args.fail_on_parity,
        max_regression_pct=args.max_regression_pct,
        allow_mismatch=args.allow_mismatch,
    )
    if failures:
        for msg in failures:
            print(f"FAIL: {msg}", file=sys.stderr)
        return 1
    return 0


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "compare":
        p = argparse.ArgumentParser(prog="perf_bench.py compare",
                                    description="Compare two result files (negative change = faster).")
        p.add_argument("a")
        p.add_argument("b")
        p.add_argument(
            "--fail-on-parity",
            action="store_true",
            help="exit non-zero if any shared op has mismatched result_keys",
        )
        p.add_argument(
            "--max-regression-pct",
            type=float,
            default=None,
            help="exit non-zero if any shared op median or p95 increases by more than this percentage",
        )
        p.add_argument(
            "--allow-mismatch",
            action="store_true",
            help="allow comparing receipts with different profile, embeddings_enabled, or models_used",
        )
        return cmd_compare(p.parse_args(argv[1:]))
    p = argparse.ArgumentParser(
        description="Repeatable speed benchmark for Footnote hot paths. "
                    "Use `perf_bench.py compare A.json B.json` to compare two result files.")
    p.add_argument("--binary", default="footnote", help="footnote binary (default: footnote on PATH)")
    p.add_argument("--profile", choices=PROFILES, default="small", help="benchmark profile: small (default) or real")
    p.add_argument("--no-embed", action="store_true", help="disable auto-detected local embedding models in --profile real")
    p.add_argument("--runs", type=int, default=5, help="timed runs per op (default 5)")
    p.add_argument("--warmup", type=int, default=1, help="untimed runs per op (default 1)")
    p.add_argument("--out", help="write results as JSON to this path")
    p.add_argument("--only", help=f"comma-separated ops (default all for profile)")
    p.add_argument("--corpus-commit", default=CORPUS_COMMIT, help="repo commit used as the corpus (default: pinned)")
    p.add_argument("--binary-commit", help="commit the binary was built from, recorded in the result")
    try:
        return cmd_run(p.parse_args(argv))
    except BenchError as e:
        print(f"FAILED: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
