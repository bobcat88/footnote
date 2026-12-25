#!/usr/bin/env python3
"""Build ThinLTO, FatLTO and ThinLTO+PGO engines and score them against each other (#964). Stdlib only.

    python scripts/pgo_build.py --features gpu-module --out target/pgo-report.json

The PGO build is: instrumented build -> training run (`perf_bench.py --profile small`, pinned corpus, offline) ->
`llvm-profdata merge` -> optimized build. `llvm-profdata` comes from `rustup component add llvm-tools` and must have the
same LLVM version as rustc; without rustup, pass that component's binary with --llvm-profdata.

The JSON scorecard says whether PGO may enter the release build: all four gates in `promotion_gates` must pass, and a
gate that was not measured counts as failed. FOOTNOTE_RELEASE_PGO=0 leaves the PGO variant out.
The binaries keep the x86_64 baseline: a `target-cpu` in RUSTFLAGS is refused.
"""
from __future__ import annotations

import argparse
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path
from typing import Mapping, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
SCHEMA = 1
VARIANTS = ("thin", "fat", "pgo")
BASELINE = "thin"
MIN_SPEEDUP_PCT = 8.0
MAX_SIZE_PCT = 5.0
MAX_EXTRA_MINUTES = 15.0
EXE = ".exe" if os.name == "nt" else ""


class PgoError(Exception):
    """Actionable failure in the PGO workflow."""


# ---------------------------------------------------------------- pure parts

def pgo_enabled(env: Mapping[str, str]) -> bool:
    """FOOTNOTE_RELEASE_PGO=0 is the rollback switch."""
    return env.get("FOOTNOTE_RELEASE_PGO", "").strip() != "0"


def parse_rustc_verbose(text: str) -> tuple[str, str]:
    """(host triple, LLVM version) from `rustc -vV`."""
    host = re.search(r"^host: (\S+)$", text, re.M)
    llvm = re.search(r"^LLVM version: (\S+)$", text, re.M)
    if not host or not llvm:
        raise PgoError("`rustc -vV` gave no host triple or LLVM version")
    return host.group(1), llvm.group(1)


def parse_profdata_version(text: str) -> str | None:
    m = re.search(r"LLVM version (\d+\.\d+\.\d+)", text)
    return m.group(1) if m else None


def variant_env(variant: str, base: Mapping[str, str], *, rustflag: str | None = None) -> dict[str, str]:
    """Cargo environment for one build: only the LTO mode and the profile flag differ between variants."""
    inherited = " ".join([base.get("RUSTFLAGS", ""), base.get("CARGO_ENCODED_RUSTFLAGS", "")])
    if "target-cpu" in inherited:
        raise PgoError("RUSTFLAGS sets target-cpu; release binaries must run on every x86_64 CPU")
    # No sccache: it would hide the clean build time.
    env = {"CARGO_PROFILE_DIST_LTO": "fat" if variant == "fat" else "thin", "RUSTC_WRAPPER": ""}
    if rustflag:
        # Encoded flags are separated by 0x1f, so a path with spaces stays one flag.
        flags = base["CARGO_ENCODED_RUSTFLAGS"].split("\x1f") if base.get("CARGO_ENCODED_RUSTFLAGS") else base.get(
            "RUSTFLAGS", "").split()
        env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join([*flags, rustflag])
    return env


def merge_rounds(reports: Sequence[dict]) -> dict:
    """Pool the raw samples of several perf_bench reports per op; `keys_stable` is False when rounds disagree."""
    out: dict = {}
    for name in reports[0]["ops"]:
        ops = [r["ops"][name] for r in reports]
        samples = [s for op in ops for s in op["runs"]]
        keys = [op["result_keys"] for op in ops if "result_keys" in op]
        merged = {"samples": len(samples), "median_s": statistics.median(samples), "min_s": min(samples)}
        if keys:
            merged["result_keys"] = keys[0]
            merged["keys_stable"] = all(k == keys[0] for k in keys)
        out[name] = merged
    return out


def geomean_speedup_pct(base: dict, cand: dict) -> float | None:
    """Geometric mean of base/candidate median time over the shared ops, as a percentage (positive is faster)."""
    logs = [math.log(base[n]["median_s"] / cand[n]["median_s"]) for n in base if n in cand]
    return (math.exp(sum(logs) / len(logs)) - 1) * 100 if logs else None


def keys_identical(base: dict, cand: dict) -> bool | None:
    """Whether every op that reports search keys returned the same ones, in order. None when no op returned any:
    an op that is empty on both sides matches, but proves nothing."""
    names = [n for n in base if "result_keys" in base[n]]
    if not any(base[n]["result_keys"] for n in names):
        return None
    return all(
        n in cand
        and base[n]["result_keys"] == cand[n].get("result_keys")
        and base[n]["keys_stable"]
        and cand[n]["keys_stable"]
        for n in names
    )


def promotion_gates(
    speedup_pct: float | None, size_pct: float | None, extra_minutes: float | None, keys_same: bool | None
) -> dict:
    """The four gates of #964. An unmeasured value fails its gate."""
    gates = {
        "real_geomean_speedup": {
            "value_pct": speedup_pct, "limit": f">= {MIN_SPEEDUP_PCT}%",
            "pass": speedup_pct is not None and speedup_pct >= MIN_SPEEDUP_PCT,
        },
        "binary_size": {
            "value_pct": size_pct, "limit": f"<= +{MAX_SIZE_PCT}%",
            "pass": size_pct is not None and size_pct <= MAX_SIZE_PCT,
        },
        # Measured on this machine: a stand-in for CI, not a CI measurement.
        "extra_build_time": {
            "value_minutes": extra_minutes, "limit": f"<= +{MAX_EXTRA_MINUTES} min",
            "pass": extra_minutes is not None and extra_minutes <= MAX_EXTRA_MINUTES,
        },
        "search_keys_identical": {"value": keys_same, "limit": "identical", "pass": keys_same is True},
    }
    return {"gates": gates, "promote": all(g["pass"] for g in gates.values())}


def scorecard(builds: dict, perf: dict) -> dict:
    """Each variant against the ThinLTO baseline. `perf` is {profile: {variant: merged ops}}."""
    base = builds[BASELINE]
    rows = {}
    for name, b in builds.items():
        row = {
            "size_bytes": b["size_bytes"],
            "size_pct": (b["size_bytes"] / base["size_bytes"] - 1) * 100,
            "build_seconds": b["build_seconds"],
            "extra_minutes": (b["build_seconds"] - base["build_seconds"]) / 60,
        }
        for profile, by_variant in perf.items():
            row[f"{profile}_geomean_speedup_pct"] = geomean_speedup_pct(by_variant[BASELINE], by_variant[name])
            row[f"{profile}_keys_identical"] = keys_identical(by_variant[BASELINE], by_variant[name])
        rows[name] = row
    out = {"variants": rows}
    if "pgo" in rows:
        p = rows["pgo"]
        out["promotion"] = promotion_gates(
            p.get("real_geomean_speedup_pct"), p["size_pct"], p["extra_minutes"], p.get("real_keys_identical")
        )
    return out


# ---------------------------------------------------------------- running

def _run(cmd: Sequence[str], *, env: Mapping[str, str] | None = None, capture: bool = False):
    return _common.run_cmd(cmd, error_cls=PgoError, cwd=ROOT, env=env, capture=capture)


def find_profdata(override: str | None, host: str, llvm: str) -> Path:
    """The llvm-profdata that matches rustc, installing the llvm-tools component when rustup is there."""
    if override:
        tool = Path(override)
    else:
        sysroot = Path(_run(["rustc", "--print", "sysroot"], capture=True).stdout.strip())
        tool = sysroot / "lib" / "rustlib" / host / "bin" / f"llvm-profdata{EXE}"
        if not tool.is_file():
            if not shutil.which("rustup"):
                raise PgoError(
                    "no llvm-profdata in the Rust toolchain and no rustup to add it: "
                    "pass --llvm-profdata with the one from this Rust version's llvm-tools component"
                )
            _run(["rustup", "component", "add", "llvm-tools"])
    if not tool.is_file():
        raise PgoError(f"llvm-profdata not found: {tool}")
    found = parse_profdata_version(_run([str(tool), "--version"], capture=True).stdout)
    if found != llvm:
        raise PgoError(f"{tool} is LLVM {found}, rustc uses LLVM {llvm}: the profile format may differ")
    return tool.resolve()


def cargo_build(target_dir: Path, host: str, features: str, env: Mapping[str, str]) -> tuple[Path, float]:
    """A clean `dist` build. Naming --target keeps the profile flags off build scripts and proc macros."""
    shutil.rmtree(target_dir, ignore_errors=True)
    if target_dir.exists():
        raise PgoError(f"could not empty {target_dir}")
    cmd = ["cargo", "build", "--locked", "--profile", "dist", "--bin", "footnote", "--target", host]
    if features:
        cmd += ["--features", features]
    t0 = time.perf_counter()
    _run(cmd, env={**env, "CARGO_TARGET_DIR": str(target_dir)})
    seconds = time.perf_counter() - t0
    exe = target_dir / host / "dist" / f"footnote{EXE}"
    if not exe.is_file():
        raise PgoError(f"expected binary not found: {exe}")
    return exe, seconds


def perf_bench(exe: Path, profile: str, runs: int, warmup: int, out: Path, env: Mapping[str, str] | None = None) -> dict:
    _run(
        [sys.executable, str(ROOT / "scripts" / "perf_bench.py"), "--binary", str(exe), "--profile", profile,
         "--runs", str(runs), "--warmup", str(warmup), "--out", str(out)],
        env=env,
    )
    return json.loads(out.read_text(encoding="utf-8"))


def build_pgo(work: Path, host: str, features: str, profdata: Path) -> tuple[Path, dict]:
    """Instrument, train, merge, rebuild. The time covers all four steps."""
    raw = work / "pgo-raw"
    shutil.rmtree(raw, ignore_errors=True)
    raw.mkdir(parents=True)
    steps = {}
    gen_env = variant_env("pgo", os.environ, rustflag=f"-Cprofile-generate={raw}")
    gen_exe, steps["instrumented_build"] = cargo_build(work / "pgo-gen", host, features, gen_env)
    t0 = time.perf_counter()
    # %4m: at most four files per binary, merged in place by the many short processes of the run.
    perf_bench(gen_exe, "small", 1, 0, work / "pgo-train.json", env={"LLVM_PROFILE_FILE": str(raw / "fn-%4m.profraw")})
    steps["training"] = time.perf_counter() - t0
    files = sorted(raw.glob("*.profraw"))
    if not files:
        raise PgoError(f"the training run wrote no .profraw file in {raw}")
    t0 = time.perf_counter()
    merged = work / "footnote.profdata"
    _run([str(profdata), "merge", "-o", str(merged), *map(str, files)])
    steps["merge"] = time.perf_counter() - t0
    use_env = variant_env("pgo", os.environ, rustflag=f"-Cprofile-use={merged}")
    exe, steps["optimized_build"] = cargo_build(work / "pgo-use", host, features, use_env)
    return exe, {"build_seconds": sum(steps.values()), "steps_seconds": steps, "profile_bytes": merged.stat().st_size}


def build_variant(name: str, work: Path, host: str, features: str, profdata: Path | None, reuse: bool) -> dict:
    record = work / f"build-{name}.json"
    if reuse and record.is_file():
        saved = json.loads(record.read_text(encoding="utf-8"))
        if saved["features"] == features and Path(saved["exe"]).is_file():
            print(f"{name}: reusing {saved['exe']}")
            return saved
    if name == "pgo":
        if profdata is None:
            raise PgoError("the pgo variant needs llvm-profdata")
        exe, info = build_pgo(work, host, features, profdata)
    else:
        exe, seconds = cargo_build(work / name, host, features, variant_env(name, os.environ))
        info = {"build_seconds": seconds}
    info.update(exe=str(exe), features=features, size_bytes=exe.stat().st_size, sha256=_common.file_sha256(exe))
    record.write_text(json.dumps(info, indent=2) + "\n", encoding="utf-8")
    return info


def measure(builds: dict, work: Path, profiles: Sequence[str], rounds: int, runs: int) -> dict:
    """Variants take turns within each round, so a slow spell of the machine hits all of them."""
    perf = {}
    for profile in profiles:
        reports: dict = {name: [] for name in builds}
        for i in range(rounds):
            order = list(builds)
            for name in order[i % len(order):] + order[:i % len(order)]:
                out = work / f"perf-{profile}-{name}-{i}.json"
                reports[name].append(perf_bench(Path(builds[name]["exe"]), profile, runs, 1, out))
        perf[profile] = {name: merge_rounds(r) for name, r in reports.items()}
    return perf


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--features", default="", help="cargo features of the engine (the Windows installer uses gpu-module)")
    p.add_argument("--variants", default=",".join(VARIANTS), help="comma-separated subset; thin is always built")
    p.add_argument("--rounds", type=int, default=3, help="benchmark rounds over all variants (default 3)")
    p.add_argument("--runs", type=int, default=5, help="timed runs per op and round (default 5)")
    p.add_argument("--profiles", default="small,real", help="perf_bench profiles to score (default small,real)")
    p.add_argument("--llvm-profdata", help="llvm-profdata of this Rust version's llvm-tools component")
    p.add_argument("--work-dir", type=Path, help="builds and profiles (default: <target dir>/pgo)")
    p.add_argument("--reuse-builds", action="store_true", help="measure the binaries already in --work-dir again")
    p.add_argument("--out", type=Path, default=ROOT / "target" / "pgo-report.json", help="JSON scorecard")
    args = p.parse_args(argv)
    args.variants = [v.strip() for v in args.variants.split(",") if v.strip()]
    args.profiles = [v.strip() for v in args.profiles.split(",") if v.strip()]
    if bad := [v for v in args.variants if v not in VARIANTS]:
        p.error(f"unknown variant(s): {', '.join(bad)}")
    if bad := [v for v in args.profiles if v not in ("small", "real")]:
        p.error(f"unknown profile(s): {', '.join(bad)}")
    if args.rounds < 1 or args.runs < 1:
        p.error("--rounds and --runs must be >= 1")
    if BASELINE not in args.variants:
        args.variants.insert(0, BASELINE)
    return args


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        variants = args.variants
        if "pgo" in variants and not pgo_enabled(os.environ):
            print("FOOTNOTE_RELEASE_PGO=0: the pgo variant is left out")
            variants = [v for v in variants if v != "pgo"]
        host, llvm = parse_rustc_verbose(_run(["rustc", "-vV"], capture=True).stdout)
        # Before any build: a missing tool should not cost an hour.
        profdata = find_profdata(args.llvm_profdata, host, llvm) if "pgo" in variants else None
        target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
        work = (args.work_dir or target / "pgo").resolve()
        work.mkdir(parents=True, exist_ok=True)
        builds = {v: build_variant(v, work, host, args.features, profdata, args.reuse_builds) for v in variants}
        perf = measure(builds, work, args.profiles, args.rounds, args.runs)
        card = scorecard(builds, perf)
        report = {
            "schema": SCHEMA,
            "meta": {
                "commit": _common.git("rev-parse", "HEAD", cwd=ROOT).stdout.strip(),
                "host": host, "llvm": llvm, "features": args.features, "rounds": args.rounds, "runs": args.runs,
                "jobs": os.environ.get("CARGO_BUILD_JOBS"), "cpu_count": os.cpu_count(),
                "os": f"{platform.system()} {platform.release()}",
            },
            # The path would name the user's folders.
            "builds": {n: {k: v for k, v in b.items() if k != "exe"} for n, b in builds.items()},
            "perf": perf,
            **card,
        }
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    except PgoError as err:
        print(f"pgo_build: {err}", file=sys.stderr)
        return 1
    print(json.dumps(card, indent=2))
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
