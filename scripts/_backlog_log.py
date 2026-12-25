"""The locked, rotated routing.jsonl log (mirrors crates/core/src/routing.rs)."""

from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path


# Routing log schema and rotation constants mirrored from crates/core/src/routing.rs (#266, #267, #469).
DECISION_FIELDS = (
    "kind",
    "decision_id",
    "ts_ms",
    "session",
    "client",
    "task_sha256",
    "task_len",
    "provider",
    "provider_source",
    "tier",
    "floor",
    "advisory",
    "chosen_model",
    "used_model",
    "seat",
    "reason",
    "shadow",
)
OUTCOME_FIELDS = (
    "kind",
    "decision_id",
    "ts_ms",
    "model_used",
    "task_class",
    "turns",
    "retries",
    "escalations",
    "escalated_to",
    "billed",
    "cost_source",
    "resolved",
    "signal",
    "confidence",
    "low_confidence",
)
MAX_LOG_BYTES = 16 * 1024 * 1024
MAX_LINE_BYTES = 4 * 1024 * 1024


def _reject_routing_symlinks(path: Path) -> None:
    for candidate in (path, Path(f"{path}.1"), Path(f"{path}.lock")):
        if candidate.is_symlink():
            raise SystemExit(f"refusing symlink routing log path: {candidate}")


def _scan_routing_log(path: Path) -> tuple[set[str], set[str]]:
    """Stream `<path>.1` then `<path>` collecting seen `decision_id` sets by record kind."""
    _reject_routing_symlinks(path)
    seen_decisions: set[str] = set()
    seen_outcomes: set[str] = set()
    for generation in (Path(f"{path}.1"), path):
        if not generation.exists():
            continue
        with open(generation, "rb") as fh:
            while True:
                raw = fh.readline(MAX_LINE_BYTES + 1)
                if not raw:
                    break
                if len(raw) > MAX_LINE_BYTES:
                    if not raw.endswith(b"\n"):
                        while True:
                            chunk = fh.readline(65536)
                            if not chunk or chunk.endswith(b"\n"):
                                break
                    continue
                try:
                    text = raw.decode("utf-8").strip()
                except UnicodeDecodeError:
                    continue
                if not text:
                    continue
                try:
                    obj = json.loads(text)
                except json.JSONDecodeError:
                    continue
                if not isinstance(obj, dict):
                    continue
                kind = obj.get("kind")
                did = obj.get("decision_id")
                if isinstance(did, str) and did:
                    if kind == "decision":
                        seen_decisions.add(did)
                    elif kind == "outcome":
                        seen_outcomes.add(did)
    return seen_decisions, seen_outcomes


@contextlib.contextmanager
def _lock_routing_log(lock_path: Path):
    if lock_path.is_symlink():
        raise SystemExit(f"refusing symlink routing log path: {lock_path}")
    fd = os.open(str(lock_path), os.O_RDWR | os.O_CREAT, 0o600)
    locked = False
    try:
        if os.name == "nt":
            # shortcut: msvcrt.locking locks byte 0; interop with Rust's LockFileEx on Windows is unverified.
            import msvcrt

            try:
                os.lseek(fd, 0, os.SEEK_SET)
                msvcrt.locking(fd, msvcrt.LK_LOCK, 1)
                locked = True
            except OSError as exc:
                raise SystemExit("routing log busy") from exc
        else:
            import fcntl

            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                locked = True
            except OSError as exc:
                raise SystemExit("routing log busy") from exc
        yield
    finally:
        if locked:
            if os.name == "nt":
                import msvcrt

                try:
                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
                except OSError:
                    pass
            else:
                import fcntl

                try:
                    fcntl.flock(fd, fcntl.LOCK_UN)
                except OSError:
                    pass
        os.close(fd)


def _rotate_if_full(live: Path, backup: Path, max_bytes: int) -> None:
    try:
        size = live.stat().st_size
    except FileNotFoundError:
        return
    if size <= 0 or size < max_bytes:
        return
    if backup.is_symlink():
        raise SystemExit(f"refusing symlink routing log path: {backup}")
    try:
        os.replace(live, backup)
    except OSError as exc:
        if os.name == "nt" and (isinstance(exc, PermissionError) or getattr(exc, "winerror", None) in (5, 32, 33)):
            return
        raise


def append_routing_records(
    path: Path,
    pairs: list[tuple[dict, dict]],
    max_bytes: int = MAX_LOG_BYTES,
) -> tuple[int, int]:
    """Safely append deduplicated `(decision, outcome)` pairs to `routing.jsonl` with locking and rotation."""
    live = Path(path)
    backup = Path(f"{live}.1")
    lock_file = Path(f"{live}.lock")
    _reject_routing_symlinks(live)
    live.parent.mkdir(parents=True, exist_ok=True)

    recorded = 0
    already_recorded = 0
    with _lock_routing_log(lock_file):
        _reject_routing_symlinks(live)
        seen_decisions, seen_outcomes = _scan_routing_log(live)
        for dec, out in pairs:
            did = out["decision_id"]
            if did in seen_outcomes:
                already_recorded += 1
                continue
            _rotate_if_full(live, backup, max_bytes)
            to_write = [out] if did in seen_decisions else [dec, out]
            for rec in to_write:
                payload = (json.dumps(rec, separators=(",", ":"), ensure_ascii=False) + "\n").encode("utf-8")
                with open(live, "a+b") as fh:
                    fh.seek(0, os.SEEK_END)
                    if fh.tell() > 0:
                        fh.seek(-1, os.SEEK_END)
                        if fh.read(1) != b"\n":
                            fh.seek(0, os.SEEK_END)
                            fh.write(b"\n")
                    fh.seek(0, os.SEEK_END)
                    fh.write(payload)
                    fh.flush()
                    os.fsync(fh.fileno())
            seen_decisions.add(did)
            seen_outcomes.add(did)
            recorded += 1
    return recorded, already_recorded
