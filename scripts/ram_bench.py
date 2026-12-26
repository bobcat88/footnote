#!/usr/bin/env python3
"""RAM per Footnote process and per state (#376, BENCHMARKS.md INF-35). Windows & Linux, standard library only.

It runs its own copies of the engine against an isolated state folder (FOOTNOTE_STATE_DIR in a temp dir, a few memories, the shipped
embedding pair read from your models folder) and reads working set / private bytes via GetProcessMemoryInfo (Windows) or RSS /
Private_Dirty / RssAnon via /proc/<pid>/{smaps_rollup,status} (Linux). It never touches a running Footnote: on Windows the tray is
only read (its single-instance guard forbids a second one), and the daemon it starts derives its IPC endpoint from the database path.

States, each repeated --runs times (median reported):
  a  tray only                      the running footnote-launcher.exe --tray, read-only (Windows)
  b  resident daemon                cold, warm after one recall, after the models unload on idle, and whether it exits
  c  one MCP server, in-process     `memory.resident` off: before and after the first recall (the server loads its own models)
  c3 one MCP server, no daemon yet  it starts the daemon itself (#391): the front-end, and the daemon it started
  c2 one MCP server, daemon up      the stdio front-end only; the daemon holds the models
  d  three MCP servers              after a recall each: in-process (resident off), started with no daemon (they start one,
                                    #391), and with a daemon already up
  e  library index, small corpus    peak of `index` (keyword) and of `rebuild-embeddings` (embedding the pair)

`--model` (alias `--gguf`) swaps the pair for one opt-in GGUF model. The model and the installed gguf-runtime plugin are read
through FOOTNOTE_RUNTIME_DIR (a read-only override); everything written still goes to the temp state folder.

    python scripts/ram_bench.py --engine target/release/footnote.exe --runs 3 --json out.json
    python scripts/ram_bench.py --gguf                       # jina-v5-nano instead of the shipped pair
"""
import argparse
import ctypes
import json
import os
import queue
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from ctypes import wintypes
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import file_sha256_and_size as sha256_file  # noqa: E402

MB = 1024 * 1024
PAIR = ("bekko-a8m", "gte-small")
GGUF_DEFAULT = "jina-v5-nano"
QUERY = "how are releases published"
SEED_SCOPE = "demo"
LOADED_MIN_MB = 20  # a warm daemon that grew less than this never loaded an embedding model
BASE_SEED_MEMORIES = (
    ("The release pipeline runs on protected v tags and publishes the installer.", "fact"),
    ("Prefer small commits with conventional messages.", "preference"),
    ("Windows builds use a compiler cache; os error 206 means rerun without the wrapper.", "fix"),
    ("The daemon leaves after an idle timeout so nothing stays resident.", "fact"),
    ("Embedding models are read from the models folder in the state directory.", "fact"),
)


def build_bench_env(state_dir, base_env=None, embed_device=None, runtime_dir=None):
    """Strip inherited FOOTNOTE_* vars (including runtime/plugins/models overrides) and pin FOOTNOTE_EMBED_DEVICE=cpu unless explicitly overridden."""
    src = os.environ if base_env is None else base_env
    inherited_device = src.get("FOOTNOTE_EMBED_DEVICE")
    env = {k: v for k, v in src.items() if not k.upper().startswith("FOOTNOTE_")}
    for key in ("FOOTNOTE_RUNTIME_DIR", "FOOTNOTE_PLUGINS_DIR", "FOOTNOTE_MODELS_DIR"):
        env.pop(key, None)
    env["FOOTNOTE_STATE_DIR"] = str(state_dir)
    env["FOOTNOTE_NO_LIVE_FETCH"] = "1"
    env["FOOTNOTE_EMBED_DEVICE"] = embed_device or inherited_device or "cpu"
    if runtime_dir:
        env["FOOTNOTE_RUNTIME_DIR"] = str(runtime_dir)
    return env


def resolve_gguf_model(spec, models_dir):
    """`spec` is a model folder, or a model name under `models_dir`; its manifest must select the llama.cpp runtime."""
    path = Path(spec)
    if not (path / "manifest.json").is_file():
        path = Path(models_dir) / spec
    try:
        manifest = json.loads((path / "manifest.json").read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        sys.exit(f"no readable manifest for GGUF model {spec!r}: {err}")
    if manifest.get("runtime") != "llama.cpp":
        sys.exit(f"model {spec!r} is not a GGUF model (manifest runtime is not llama.cpp)")
    return path.resolve()


def resolve_gguf_runtime(runtime_dir, models_dir):
    """The state-shaped folder holding `plugins/gguf-runtime`; by default the parent of the models folder."""
    root = Path(runtime_dir).resolve() if runtime_dir else Path(models_dir).resolve().parent
    if not (root / "plugins" / "gguf-runtime" / "installed.json").is_file():
        sys.exit(f"gguf-runtime is not installed under {root}; pass --runtime-dir")
    return root


def build_seed_memories(count):
    """Build `count` deterministic seed memories (first 5 match the historical fixture)."""
    out = []
    kinds = ("fact", "preference", "fix")
    for i in range(count):
        if i < len(BASE_SEED_MEMORIES):
            text, kind = BASE_SEED_MEMORIES[i]
        else:
            kind = kinds[i % len(kinds)]
            text = f"Synthetic RAM benchmark memory #{i:04d} covering topic {i % 37} and release pipeline hygiene."
        out.append({"text": text, "kind": kind, "scope": SEED_SCOPE, "observed_at": "2026-11-30"})
    return out


def flatten_ram_metrics(payload):
    """Flatten `medians_mb` into `state[.substate] -> {'ws': float, 'priv': float}`."""
    medians = payload.get("medians_mb")
    if not isinstance(medians, dict):
        raise ValueError("RAM bench payload missing `medians_mb` object")
    out = {}
    for state, val in medians.items():
        if not isinstance(val, dict):
            continue
        if "ws" in val or "priv" in val:
            out[str(state)] = {
                "ws": float(val["ws"]) if isinstance(val.get("ws"), (int, float)) else None,
                "priv": float(val["priv"]) if isinstance(val.get("priv"), (int, float)) else None,
            }
            continue
        for sub, subval in val.items():
            if isinstance(subval, dict) and ("ws" in subval or "priv" in subval):
                out[f"{state}.{sub}"] = {
                    "ws": float(subval["ws"]) if isinstance(subval.get("ws"), (int, float)) else None,
                    "priv": float(subval["priv"]) if isinstance(subval.get("priv"), (int, float)) else None,
                }
    return out


def compare_ram_payloads(before, after, *, max_ws_pct=10.0, max_priv_pct=10.0, min_delta_mb=0.0):
    """Compare two RAM benchmark receipts and flag working-set / private-bytes regressions."""
    a_map = flatten_ram_metrics(before)
    b_map = flatten_ram_metrics(after)
    shared = sorted(set(a_map) & set(b_map))
    only_before = sorted(set(a_map) - set(b_map))
    only_after = sorted(set(b_map) - set(a_map))
    rows = []
    regressions = []
    limits = {"ws": max_ws_pct, "priv": max_priv_pct}
    for key in shared:
        row = {"metric": key}
        for field in ("ws", "priv"):
            bv = a_map[key].get(field)
            av = b_map[key].get(field)
            delta = round(av - bv, 2) if (bv is not None and av is not None) else None
            pct = round((av - bv) / bv * 100.0, 2) if (bv is not None and av is not None and bv > 0) else None
            row[field] = {"before": bv, "after": av, "delta_mb": delta, "pct": pct}
            if bv is not None and av is not None and delta is not None and delta > min_delta_mb:
                limit = limits[field]
                if (pct is not None and pct > limit) or (bv == 0 and av > min_delta_mb):
                    pct_str = f"{pct:+.1f}%" if pct is not None else "n/a"
                    regressions.append({
                        "metric": key,
                        "field": field,
                        "before_mb": bv,
                        "after_mb": av,
                        "delta_mb": delta,
                        "pct": pct,
                        "threshold_pct": limit,
                        "message": f"{key} {field}: {bv:.1f} -> {av:.1f} MB ({delta:+.1f} MB, {pct_str} > +{limit:.1f}%)",
                    })
        rows.append(row)
    # Fail closed: a comparison that measured nothing is not a pass.
    if not any(row[field]["delta_mb"] is not None for row in rows for field in ("ws", "priv")):
        regressions.append({
            "metric": "medians_mb",
            "message": "no comparable state: the payloads share no state with a value on both sides",
        })
    return {
        "thresholds": {
            "max_ws_pct": max_ws_pct,
            "max_priv_pct": max_priv_pct,
            "min_delta_mb": min_delta_mb,
        },
        "rows": rows,
        "only_in_before": only_before,
        "only_in_after": only_after,
        "regressions": regressions,
        "passed": len(regressions) == 0,
    }


def format_ram_compare(report):
    def fmt_mb(v):
        return "n/a" if v is None else f"{v:.1f}"

    def fmt_pct(v):
        return "n/a" if v is None else f"{v:+.1f}%"

    headers = ("state", "A ws MB", "B ws MB", "ws chg", "A priv MB", "B priv MB", "priv chg")
    grid = [headers]
    for r in report["rows"]:
        ws, priv = r["ws"], r["priv"]
        grid.append((
            r["metric"],
            fmt_mb(ws["before"]),
            fmt_mb(ws["after"]),
            fmt_pct(ws["pct"]),
            fmt_mb(priv["before"]),
            fmt_mb(priv["after"]),
            fmt_pct(priv["pct"]),
        ))
    widths = [max(len(row[i]) for row in grid) for i in range(len(headers))]
    lines = []
    for idx, row in enumerate(grid):
        lines.append("  ".join(c.ljust(widths[0]) if i == 0 else c.rjust(widths[i]) for i, c in enumerate(row)))
        if idx == 0:
            lines.append("  ".join("-" * w for w in widths))
    if report["only_in_before"]:
        lines.append("only in before: " + ", ".join(report["only_in_before"]))
    if report["only_in_after"]:
        lines.append("only in after: " + ", ".join(report["only_in_after"]))
    if report["regressions"]:
        lines.append("")
        lines.append(f"REGRESSIONS ({len(report['regressions'])}):")
        for reg in report["regressions"]:
            lines.append(f"  - {reg['message']}")
    else:
        lines.append("")
        lines.append("PASS: no working-set or private-bytes regressions above threshold.")
    return "\n".join(lines)


class _Counters(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + [(n, ctypes.c_size_t) for n in (
        "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage", "QuotaPagedPoolUsage",
        "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage", "PagefileUsage", "PeakPagefileUsage", "PrivateUsage")]


_k32 = ctypes.WinDLL("kernel32", use_last_error=True) if os.name == "nt" else None
if _k32:
    _k32.OpenProcess.restype = wintypes.HANDLE
    _k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    _k32.K32GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD]
    _k32.CloseHandle.argtypes = [wintypes.HANDLE]


def _mem_windows(pid):
    """(working set, private bytes) in bytes on Windows, or None when unavailable."""
    h = _k32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
    if not h:
        return None
    try:
        c = _Counters()
        c.cb = ctypes.sizeof(c)
        if not _k32.K32GetProcessMemoryInfo(h, ctypes.byref(c), c.cb):
            return None
        return c.WorkingSetSize, c.PrivateUsage
    finally:
        _k32.CloseHandle(h)


def _parse_proc_kib(text, keys):
    out = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 2 or not parts[0].endswith(":"):
            continue
        k = parts[0][:-1]
        if k in keys:
            try:
                out[k] = int(parts[1])
            except ValueError:
                continue
    return out


def parse_proc_status(text):
    """Parse /proc/<pid>/status -> (VmRSS_bytes, RssAnon_bytes), or None if VmRSS is missing."""
    vals = _parse_proc_kib(text, ("VmRSS", "RssAnon"))
    if "VmRSS" not in vals:
        return None
    return vals["VmRSS"] * 1024, vals.get("RssAnon", 0) * 1024


def parse_proc_smaps_rollup(text):
    """Parse /proc/<pid>/smaps_rollup -> (Rss_bytes, Private_Dirty_bytes), or None if either is missing."""
    vals = _parse_proc_kib(text, ("Rss", "Private_Dirty"))
    if "Rss" not in vals or "Private_Dirty" not in vals:
        return None
    return vals["Rss"] * 1024, vals["Private_Dirty"] * 1024


def mem_linux(pid, proc_root=Path("/proc")):
    """Read Linux RSS and private bytes via smaps_rollup first, falling back to /proc/<pid>/status."""
    base = Path(proc_root) / str(pid)
    try:
        rollup = (base / "smaps_rollup").read_text(encoding="utf-8", errors="ignore")
    except OSError:
        rollup = None
    if rollup:
        parsed = parse_proc_smaps_rollup(rollup)
        if parsed is not None:
            return parsed
    try:
        status = (base / "status").read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return None
    return parse_proc_status(status)


def mem(pid):
    """(rss/working-set, private) in bytes, or None when the process is gone."""
    if os.name == "nt":
        return _mem_windows(pid)
    if sys.platform.startswith("linux"):
        return mem_linux(pid)
    return None


def check_engine_binary(path, assert_not_sha256=None):
    """Verify engine exists, hash it, and reject matching `--assert-not-sha256`."""
    p = Path(path)
    if not p.is_file():
        sys.exit(f"engine binary not found: {p}")
    digest, size = sha256_file(p)
    if assert_not_sha256 and digest.lower() == assert_not_sha256.strip().lower():
        sys.exit(f"engine binary sha256 matches excluded digest: {digest}")
    return digest, size


def _default_engine():
    if os.name == "nt":
        return str(Path(os.environ.get("LOCALAPPDATA", "")) / "Programs/footnote/footnote.exe")
    return str(Path.home() / ".local/bin/footnote")


def _default_models():
    if os.name == "nt":
        return str(Path(os.environ.get("LOCALAPPDATA", "")) / "footnote/models")
    state = os.environ.get("XDG_STATE_HOME")
    base = Path(state) if state else Path.home() / ".local/state"
    return str(base / "footnote/models")


def check_model_loaded(cold, warm):
    """Stop rather than report a warm row measured without the embedding model (missing runtime, no hits, load failure)."""
    if warm["ws"] - cold["ws"] < LOADED_MIN_MB:
        sys.exit(f"no embedding model loaded after recall (daemon {cold['ws']} -> {warm['ws']} MB working set)")


def mb(x):
    return round(x / MB, 1)


def sample(pids):
    """Sum of working set and private MB over the live pids, plus the per-process rows."""
    rows = [(p, mem(p)) for p in pids]
    rows = [(p, m) for p, m in rows if m]
    return {"ws": mb(sum(m[0] for _, m in rows)), "priv": mb(sum(m[1] for _, m in rows)),
            "each": [{"pid": p, "ws": mb(m[0]), "priv": mb(m[1])} for p, m in rows]}


class Peak(threading.Thread):
    """Polls one process until it exits and keeps the highest working set and private bytes."""

    def __init__(self, pid):
        super().__init__(daemon=True)
        self.pid, self.ws, self.priv, self.stop = pid, 0, 0, False

    def run(self):
        while not self.stop:
            m = mem(self.pid)
            if m:
                self.ws, self.priv = max(self.ws, m[0]), max(self.priv, m[1])
            time.sleep(0.02)


class Bench:
    def __init__(self, engine, models, corpus, idle, memories=5, embed_device=None, gguf=None, runtime_dir=None):
        self.engine, self.models, self.corpus, self.idle = Path(engine).resolve(), Path(models), Path(corpus), idle
        self.root = Path(tempfile.mkdtemp(prefix="fnram-"))
        self.state = self.root / "state"
        self.db = self.root / "memory.db"
        self.live = []  # every Popen we start, so cleanup never misses one
        self.state.mkdir()
        self.specs = [Path(gguf)] if gguf else [self.models / n for n in PAIR]
        self.pair, self.auto = [p.as_posix() for p in self.specs], []
        self.configure(True)
        self.env = build_bench_env(self.state, embed_device=embed_device, runtime_dir=runtime_dir)
        mems = build_seed_memories(memories)
        self.run_cli("remember", *self.model_args(), stdin=json.dumps(mems))

    def model_args(self):
        return [a for p in self.specs for a in ("--model", str(p))]

    def configure(self, resident):
        """`resident` off keeps an MCP server in-process (the pre-#391 behaviour, as a reference); on lets it start the daemon."""
        (self.state / "memory.json").write_text(json.dumps(
            {"db": self.db.as_posix(), "models": self.pair, "idle_seconds": self.idle, "resident": resident}))

    def auto_daemon(self):
        """The daemon an MCP server started by itself, found through the pid it records in the state folder."""
        end = time.time() + 15
        while time.time() < end:
            try:
                pid = int((self.state / "daemon.pid").read_text())
            except (OSError, ValueError):
                pid = None
            if pid and mem(pid):
                if pid not in self.auto:
                    self.auto.append(pid)
                return pid
            time.sleep(0.02)
        sys.exit("no daemon was started by the MCP server")

    def kill_auto(self):
        for pid in self.auto:
            if os.name == "nt":
                subprocess.run(["taskkill", "/F", "/PID", str(pid)], capture_output=True)
            else:
                try:
                    os.kill(pid, signal.SIGTERM)
                except OSError:
                    continue
                deadline = time.time() + 2.0
                while time.time() < deadline and mem(pid):
                    time.sleep(0.05)
                if mem(pid) and hasattr(signal, "SIGKILL"):
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except OSError:
                        pass
        self.auto = []
        (self.state / "daemon.pid").unlink(missing_ok=True)
        (self.state / "daemon.endpoint").unlink(missing_ok=True)
        time.sleep(0.5)

    def cmd(self, *args, db=True):
        return [str(self.engine), *(["--db", str(self.db)] if db else []), *args]

    def run_cli(self, *args, stdin=None, db=True):
        r = subprocess.run(self.cmd(*args, db=db), input=stdin, text=True, capture_output=True, env=self.env, timeout=600)
        if r.returncode:
            sys.exit(f"{' '.join(args)} failed: {(r.stdout + r.stderr)[-400:]}")
        return r.stdout

    def popen(self, *args, **kw):
        p = subprocess.Popen(self.cmd(*args), env=self.env, **kw)
        self.live.append(p)
        return p

    def close(self):
        self.kill_auto()
        for p in self.live:
            if p.poll() is None:
                p.kill()
        for p in self.live:
            try:
                p.wait(10)
            except (OSError, subprocess.SubprocessError):
                pass
            err = getattr(p, "err", None)
            if err is not None:
                try:
                    err.close()
                except OSError:
                    pass
                p.err = None
        time.sleep(0.5)
        shutil.rmtree(self.root, ignore_errors=True)

    # ---- MCP over stdio ----
    def mcp(self):
        err = open(self.root / f"mcp-{len(self.live)}.err", "w+")
        p = self.popen("mcp", stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, text=True, bufsize=1)
        p.err, p.n = err, 0
        self.rpc(p, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "ram-bench", "version": "1"}})
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        p.stdin.flush()
        return p

    def _readline(self, p, timeout=120.0):
        out = queue.Queue(maxsize=1)

        def _reader():
            out.put(p.stdout.readline())

        threading.Thread(target=_reader, daemon=True).start()
        try:
            return out.get(timeout=timeout)
        except queue.Empty as exc:
            p.kill()
            raise TimeoutError(f"MCP response timed out after {timeout}s") from exc

    def rpc(self, p, method, params):
        p.n += 1
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": p.n, "method": method, "params": params}) + "\n")
        p.stdin.flush()
        while True:
            line = self._readline(p)
            if not line:
                sys.exit(f"MCP server ended: {Path(p.err.name).read_text()[-300:]}")
            msg = json.loads(line)
            if msg.get("id") == p.n:
                return msg

    def recall(self, p):
        r = self.rpc(p, "tools/call", {"name": "footnote_recall", "arguments": {
            "query": QUERY, "mode": "hybrid", "limit": 3, "project": SEED_SCOPE}})
        text = json.dumps(r)
        if "error" in r and "result" not in r:
            sys.exit(f"recall failed: {text[:300]}")
        return r

    def in_process(self, p):
        p.err.flush()
        return "serving in-process" in Path(p.err.name).read_text()

    def start_daemon(self):
        d = self.popen("serve", "--mcp", "--daemon", "--idle-seconds", str(self.idle), stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        end = time.monotonic() + 30
        while time.monotonic() < end and not (self.state / "daemon.endpoint").exists():
            time.sleep(0.02)
        time.sleep(0.5)  # settle: the endpoint is published before the daemon finishes starting
        return d

    def stop(self, *procs):
        for p in procs:
            if p.poll() is None:
                try:
                    p.stdin and p.stdin.close()
                except (OSError, ValueError):
                    pass
                try:
                    p.wait(15)
                except subprocess.TimeoutExpired:
                    p.kill()
            err = getattr(p, "err", None)
            if err is not None:
                try:
                    err.close()
                except OSError:
                    pass
                p.err = None
        time.sleep(0.3)

    # ---- states ----
    def state_b(self):
        d = self.start_daemon()
        out = {"cold": sample([d.pid])}
        mcp = self.mcp()
        assert not self.in_process(mcp), "the MCP front-end did not find the daemon"
        self.recall(mcp)
        out["warm"] = sample([d.pid])
        check_model_loaded(out["cold"], out["warm"])
        out["proxy"] = sample([mcp.pid])
        time.sleep(self.idle + 8)  # the session is open but unused: the models unload, the process stays
        out["unloaded"] = sample([d.pid])
        mcp.stdin.close()
        mcp.wait(15)
        t0 = time.time()
        while d.poll() is None and time.time() - t0 < self.idle + 30:
            time.sleep(0.05)
        out["exited_after_s"] = round(time.time() - t0, 1) if d.poll() is not None else None
        self.stop(d)
        (self.state / "daemon.pid").unlink(missing_ok=True)
        (self.state / "daemon.endpoint").unlink(missing_ok=True)
        return out

    def state_c(self):
        self.configure(False)
        p = self.mcp()
        assert self.in_process(p), "a daemon was found; the run is not isolated"
        before = sample([p.pid])
        self.recall(p)
        after = sample([p.pid])
        self.stop(p)
        return {"before": before, "after": after}

    def state_c3(self):
        self.configure(True)
        p = self.mcp()
        assert not self.in_process(p), "the MCP server did not use the daemon it started"
        before = sample([p.pid])
        self.recall(p)
        out = {"before": before, "after": sample([p.pid]), "daemon": sample([self.auto_daemon()])}
        out["total"] = sample([p.pid, *self.auto])
        self.stop(p)
        self.kill_auto()
        return out

    def state_c2(self):
        self.configure(True)
        d = self.start_daemon()
        p = self.mcp()
        before = sample([p.pid])
        self.recall(p)
        out = {"before": before, "after": sample([p.pid]), "daemon": sample([d.pid])}
        self.stop(p, d)
        return out

    def state_d(self, n=3):
        self.configure(False)
        ps = [self.mcp() for _ in range(n)]
        for p in ps:
            self.recall(p)
        alone = sample([p.pid for p in ps])
        self.stop(*ps)
        self.configure(True)
        ps = [self.mcp() for _ in range(n)]  # no daemon yet: the first one starts it, the others find it
        for p in ps:
            assert not self.in_process(p), "an MCP server served in-process although the daemon could start"
            self.recall(p)
        started = sample([p.pid for p in ps] + [self.auto_daemon()])
        self.stop(*ps)
        self.kill_auto()
        d = self.start_daemon()
        ps = [self.mcp() for _ in range(n)]
        for p in ps:
            self.recall(p)
        shared = sample([p.pid for p in ps] + [d.pid])
        self.stop(*ps, d)
        return {"in_process": alone, "no_daemon_at_start": started, "daemon": shared}

    def state_e(self):
        out = {}
        sub = self.root / "corpus.db"
        for name, args in (
            ("index", ["index", "--root", str(self.corpus), "--allow", str(self.corpus)]),
            ("embed", ["rebuild-embeddings", *self.model_args()]),
        ):
            p = subprocess.Popen([str(self.engine), "--db", str(sub), *args], env=self.env, stdout=subprocess.DEVNULL,
                                 stderr=subprocess.PIPE, text=True)
            self.live.append(p)
            peak = Peak(p.pid)
            peak.start()
            t0 = time.time()
            _, err = p.communicate(timeout=1800)
            peak.stop = True
            peak.join()
            if p.returncode:
                sys.exit(f"{name} failed: {err[-300:]}")
            out[name] = {"ws": mb(peak.ws), "priv": mb(peak.priv), "seconds": round(time.time() - t0, 1)}
        return out


def tray():
    if os.name != "nt":
        return None
    ps = subprocess.run(["powershell", "-NoProfile", "-Command",
                         "(Get-CimInstance Win32_Process -Filter \"Name='footnote-launcher.exe'\" | "
                         "Where-Object { $_.CommandLine -match '--tray' }).ProcessId"], capture_output=True, text=True).stdout.split()
    return sample([int(x) for x in ps]) if ps else None


def med(rows, *path):
    def get(r):
        for k in path:
            r = r[k]
        return r
    return round(statistics.median(get(r) for r in rows), 1)


def cmd_compare(argv):
    ap = argparse.ArgumentParser(
        prog="ram_bench.py compare",
        description="Compare two ram_bench.py JSON receipts and flag working-set/private-bytes regressions.",
    )
    ap.add_argument("before", help="baseline RAM receipt JSON")
    ap.add_argument("after", help="candidate RAM receipt JSON")
    ap.add_argument(
        "--max-regression-pct",
        type=float,
        default=10.0,
        help="default max allowed working-set and private-bytes increase in percent (default: 10.0)",
    )
    ap.add_argument("--max-ws-pct", type=float, default=None, help="override max working-set increase in percent")
    ap.add_argument("--max-priv-pct", type=float, default=None, help="override max private-bytes increase in percent")
    ap.add_argument(
        "--min-delta-mb",
        type=float,
        default=0.0,
        help="ignore increases at or below this MB floor (default: 0.0)",
    )
    ap.add_argument("--json", action="store_true", help="print machine-readable JSON report")
    a = ap.parse_args(argv)
    max_ws = a.max_regression_pct if a.max_ws_pct is None else a.max_ws_pct
    max_priv = a.max_regression_pct if a.max_priv_pct is None else a.max_priv_pct
    if max_ws < 0 or max_priv < 0 or a.min_delta_mb < 0:
        print("thresholds must be non-negative", file=sys.stderr)
        return 2
    try:
        before_data = json.loads(Path(a.before).read_text(encoding="utf-8"))
        after_data = json.loads(Path(a.after).read_text(encoding="utf-8"))
        report = compare_ram_payloads(
            before_data,
            after_data,
            max_ws_pct=max_ws,
            max_priv_pct=max_priv,
            min_delta_mb=a.min_delta_mb,
        )
    except (OSError, json.JSONDecodeError, ValueError) as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    if a.json:
        print(json.dumps(report, indent=2))
    else:
        print(format_ram_compare(report))
    return 0 if report["passed"] else 1


def main(argv=None):
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    if raw_argv and raw_argv[0] == "compare":
        return cmd_compare(raw_argv[1:])
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--engine", default=_default_engine())
    ap.add_argument("--models", "--models-dir", default=_default_models())
    ap.add_argument("--model", "--gguf", dest="gguf", nargs="?", const=GGUF_DEFAULT, metavar="NAME|DIR",
                    help=f"benchmark this GGUF model instead of the shipped pair (bare flag: {GGUF_DEFAULT})")
    ap.add_argument("--runtime-dir", help="with --model: folder holding plugins/gguf-runtime (default: parent of --models)")
    ap.add_argument("--corpus", default=str(Path(__file__).resolve().parent.parent / "docs"), help="folder to index for state e")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--idle", type=int, default=10, help="daemon idle seconds used for the test (the default is 1800)")
    ap.add_argument("--memories", type=int, default=5, help="number of seed memories to populate (default: 5)")
    ap.add_argument("--embed-device", default=None, help="override FOOTNOTE_EMBED_DEVICE (default: cpu unless inherited)")
    ap.add_argument("--only", default="abcde", help="states to run, e.g. 'bc'")
    ap.add_argument("--json", help="write every run and the medians here")
    ap.add_argument("--assert-not-sha256", help="fail if the engine binary SHA-256 equals this digest")
    a = ap.parse_args(raw_argv)
    if a.memories < 1:
        sys.exit("--memories must be >= 1")
    if os.name != "nt" and not sys.platform.startswith("linux"):
        sys.exit("Windows or Linux only")
    if a.runtime_dir and not a.gguf:
        sys.exit("--runtime-dir needs --model")
    gguf = resolve_gguf_model(a.gguf, a.models) if a.gguf else None
    runtime_dir = resolve_gguf_runtime(a.runtime_dir, a.models) if gguf else None
    engine_sha256, engine_bytes = check_engine_binary(a.engine, a.assert_not_sha256)
    runs = {k: [] for k in "abc d e".replace(" ", "")}
    runs["c2"] = []
    runs["c3"] = []
    if "a" in a.only:
        for _ in range(a.runs):
            t = tray()
            if not t:
                print("a: no running tray found; skipped", file=sys.stderr)
                break
            runs["a"].append(t)
            time.sleep(1)
    for i in range(a.runs):
        b = Bench(a.engine, a.models, a.corpus, a.idle, memories=a.memories, embed_device=a.embed_device,
                  gguf=gguf, runtime_dir=runtime_dir)
        try:
            for k, fn in (("b", b.state_b), ("c", b.state_c), ("c3", b.state_c3), ("c2", b.state_c2), ("d", b.state_d), ("e", b.state_e)):
                if k[0] in a.only:
                    runs[k].append(fn())
                    print(f"run {i + 1} {k}: done", file=sys.stderr)
        finally:
            b.close()
    s = {}
    if runs["a"]:
        s["a"] = {"ws": med(runs["a"], "ws"), "priv": med(runs["a"], "priv")}
    for k, keys in (("b", ("cold", "warm", "proxy", "unloaded")), ("c", ("before", "after")), ("c2", ("before", "after", "daemon")),
                    ("c3", ("before", "after", "daemon", "total")),
                    ("d", ("in_process", "no_daemon_at_start", "daemon"))):
        if runs[k]:
            s[k] = {n: {"ws": med(runs[k], n, "ws"), "priv": med(runs[k], n, "priv")} for n in keys}
    if runs["b"]:
        exits = [r["exited_after_s"] for r in runs["b"]]
        s["b"]["exited_after_s"] = None if None in exits else statistics.median(exits)
    if runs["e"]:
        s["e"] = {n: {"ws": med(runs[k], n, "ws"), "priv": med(runs[k], n, "priv"), "seconds": med(runs[k], n, "seconds")}
                  for k, n in (("e", "index"), ("e", "embed"))}
    payload = {
        "platform": sys.platform,
        "engine_bytes": engine_bytes,
        "engine_sha256": engine_sha256,
        "medians_mb": s,
        "runs": a.runs,
        "idle_seconds": a.idle,
        "memories": a.memories,
    }
    if gguf:
        payload["models"] = [gguf.name]
    print(json.dumps(payload, indent=1))
    if a.json:
        Path(a.json).write_text(json.dumps({**payload, "runs": runs}, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
