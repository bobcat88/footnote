#!/usr/bin/env python3
"""Measure one edited Rust file against a full reference-linking pass.

Both arms build resolver tables and emit rule events. The replay also checks
invalidation and returns an overlay over the previous output. Source loading,
fact extraction, and storage writes are outside the timed scope. The Rust
test requires ordered document and rule parity before measuring either arm.
"""

import argparse
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess


ROOT = Path(__file__).resolve().parents[1]
PREFIX = "incremental_refs_receipt="


def command_output(*command: str, cwd: Path = ROOT) -> str:
    return subprocess.check_output(command, cwd=cwd, text=True).strip()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=ROOT)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    repo = args.repo.resolve(strict=True)
    env = dict(os.environ, FOOTNOTE_INCREMENTAL_REFS_REPO=str(repo))
    command = [
        "cargo", "test", "--offline", "--locked", "--profile", "release-check",
        "-p", "footnote-code", "--lib", "--", "--ignored", "--exact", "--nocapture",
        "ts::parse::incremental_refs::bench_rust_reference_resolution",
    ]
    output = subprocess.check_output(command, cwd=ROOT, env=env, text=True)
    payload, = [line.removeprefix(PREFIX) for line in output.splitlines() if line.startswith(PREFIX)]
    receipt = json.loads(payload)
    receipt.update({
        "command": command,
        "corpus_commit": command_output("git", "rev-parse", "HEAD", cwd=repo),
        "harness_commit": command_output("git", "rev-parse", "HEAD"),
        "platform": platform.platform(),
        "processor": os.environ.get("PROCESSOR_IDENTIFIER", platform.processor()),
        "rustc": command_output("rustc", "--version"),
        "corpus_dirty": bool(command_output("git", "status", "--porcelain", cwd=repo)),
        "timing_environment": "local workstation; machine load is not controlled by the runner",
    })
    for case in (receipt["body_edit"], receipt["duplicate_definition"]):
        full = statistics.median(sample["full"] for sample in case["samples_ms"])
        replay = statistics.median(sample["replay"] for sample in case["samples_ms"])
        case.update({
            "full_median_ms": full,
            "replay_median_ms": replay,
            "replay_pct_of_full_median": replay * 100 / full,
        })
    args.output.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
