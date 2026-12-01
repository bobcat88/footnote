#!/usr/bin/env python3
"""RAM per Footnote process and per state (#376, BENCHMARKS.md INF-35). Windows, standard library only.

It runs its own copies of the engine against an isolated state folder (FOOTNOTE_STATE_DIR in a temp dir, a few memories, the shipped
embedding pair read from your models folder) and reads working set and private bytes with GetProcessMemoryInfo. It never touches a
running Footnote: the tray is only read (its single-instance guard forbids a second one), and the daemon it starts has its own pipe
name because the pipe is derived from the database path.

States, each repeated --runs times (median reported):
  a  tray only                      the running footnote-launcher.exe --tray, read-only
  b  resident daemon                cold, warm after one recall, after the models unload on idle, and whether it exits
  c  one MCP server, in-process     `memory.resident` off: before and after the first recall (the server loads its own models)
  c3 one MCP server, no daemon yet  it starts the daemon itself (#391): the front-end, and the daemon it started
  c2 one MCP server, daemon up      the stdio front-end only; the daemon holds the models
  d  three MCP servers              after a recall each: in-process (resident off), started with no daemon (they start one,
                                    #391), and with a daemon already up
  e  library index, small corpus    peak of `index` (keyword) and of `rebuild-embeddings` (embedding the pair)

    python scripts/ram_bench.py --engine target/release/footnote.exe --runs 3 --json out.json
"""
import argparse
import ctypes
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from ctypes import wintypes
from pathlib import Path

MB = 1024 * 1024
PAIR = ("bekko-a8m", "gte-small")
QUERY = "how are releases published"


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


def mem(pid):
    """(working set, private bytes) in bytes, or None when the process is gone."""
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
    def __init__(self, engine, models, corpus, idle):
        self.engine, self.models, self.corpus, self.idle = Path(engine).resolve(), Path(models), Path(corpus), idle
        self.root = Path(tempfile.mkdtemp(prefix="fnram-"))
        self.state = self.root / "state"
        self.db = self.root / "memory.db"
        self.live = []  # every Popen we start, so cleanup never misses one
        self.state.mkdir()
        pair = [(self.models / n).as_posix() for n in PAIR]
        self.pair, self.auto = pair, []
        self.configure(True)
        self.env = {**os.environ, "FOOTNOTE_STATE_DIR": str(self.state), "FOOTNOTE_NO_LIVE_FETCH": "1"}
        mems = [{"text": t, "kind": k, "scope": "demo", "observed_at": "2026-11-30"} for t, k in (
            ("The release pipeline runs on protected v tags and publishes the installer.", "fact"),
            ("Prefer small commits with conventional messages.", "preference"),
            ("Windows builds use a compiler cache; os error 206 means rerun without the wrapper.", "fix"),
            ("The daemon leaves after an idle timeout so nothing stays resident.", "fact"),
            ("Embedding models are read from the models folder in the state directory.", "fact"))]
        self.run_cli("remember", *[a for n in PAIR for a in ("--model", str(self.models / n))], stdin=json.dumps(mems))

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
            time.sleep(0.1)
        sys.exit("no daemon was started by the MCP server")

    def kill_auto(self):
        for pid in self.auto:
            subprocess.run(["taskkill", "/F", "/PID", str(pid)], capture_output=True)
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
            except Exception:
                pass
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

    def rpc(self, p, method, params):
        p.n += 1
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": p.n, "method": method, "params": params}) + "\n")
        p.stdin.flush()
        while True:
            line = p.stdout.readline()
            if not line:
                sys.exit(f"MCP server ended: {Path(p.err.name).read_text()[-300:]}")
            msg = json.loads(line)
            if msg.get("id") == p.n:
                return msg

    def recall(self, p):
        r = self.rpc(p, "tools/call", {"name": "footnote_recall", "arguments": {"query": QUERY, "mode": "hybrid", "limit": 3}})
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
        end = time.time() + 30
        while time.time() < end and not (self.state / "daemon.endpoint").exists():
            time.sleep(0.1)
        time.sleep(0.5)
        return d

    def stop(self, *procs):
        for p in procs:
            if p.poll() is None:
                try:
                    p.stdin and p.stdin.close()
                except Exception:
                    pass
                try:
                    p.wait(15)
                except subprocess.TimeoutExpired:
                    p.kill()
        time.sleep(0.3)

    # ---- states ----
    def state_b(self):
        d = self.start_daemon()
        out = {"cold": sample([d.pid])}
        mcp = self.mcp()
        assert not self.in_process(mcp), "the MCP front-end did not find the daemon"
        self.recall(mcp)
        out["warm"] = sample([d.pid])
        out["proxy"] = sample([mcp.pid])
        time.sleep(self.idle + 8)  # the session is open but unused: the models unload, the process stays
        out["unloaded"] = sample([d.pid])
        mcp.stdin.close()
        mcp.wait(15)
        t0 = time.time()
        while d.poll() is None and time.time() - t0 < self.idle + 30:
            time.sleep(0.5)
        out["exited_after_s"] = round(time.time() - t0, 1) if d.poll() is not None else None
        self.stop(d)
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
            ("embed", ["rebuild-embeddings", *[a for n in PAIR for a in ("--model", str(self.models / n))]]),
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


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--engine", default=str(Path(os.environ.get("LOCALAPPDATA", "")) / "Programs/footnote/footnote.exe"))
    ap.add_argument("--models", default=str(Path(os.environ.get("LOCALAPPDATA", "")) / "footnote/models"))
    ap.add_argument("--corpus", default=str(Path(__file__).resolve().parent.parent / "docs"), help="folder to index for state e")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--idle", type=int, default=10, help="daemon idle seconds used for the test (the default is 1800)")
    ap.add_argument("--only", default="abcde", help="states to run, e.g. 'bc'")
    ap.add_argument("--json", help="write every run and the medians here")
    a = ap.parse_args()
    if os.name != "nt":
        sys.exit("Windows only (GetProcessMemoryInfo)")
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
        b = Bench(a.engine, a.models, a.corpus, a.idle)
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
        s["e"] = {n: {"ws": med(runs["e"], n, "ws"), "priv": med(runs["e"], n, "priv"), "seconds": med(runs["e"], n, "seconds")}
                  for n in ("index", "embed")}
    print(json.dumps({"medians_mb": s, "runs": a.runs, "idle_seconds": a.idle}, indent=1))
    if a.json:
        Path(a.json).write_text(json.dumps({"medians_mb": s, "runs": runs, "idle_seconds": a.idle}, indent=1))


if __name__ == "__main__":
    main()
