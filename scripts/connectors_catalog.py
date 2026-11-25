#!/usr/bin/env python3
"""Validate the MCP connector catalog (`docs/connectors/catalog.json`, #73).

Checks that each entry is pinned to an exact version, names its source and licence, lists the commands to enable, verify
and remove it for every client, points to an entry page with the required sections, and that neither the catalog nor
any entry page holds something that looks like a credential.

    python scripts/connectors_catalog.py --check            # errors fail; an entry not yet verified is a warning
    python scripts/connectors_catalog.py --check --strict   # an entry not yet verified fails too
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CATALOG_DIR = ROOT / "docs" / "connectors"

ID_RE = re.compile(r"^[a-z0-9]+(-[a-z0-9]+)*$")
DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
# An exact release (`2.4.0`, `1.0.0-beta.2`) or a full commit; never a range (`^2`, `~2.4`, `2.x`, `>=2`, `*`, `latest`).
EXACT_VERSION_RE = re.compile(r"^(\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?|[0-9a-f]{40})$")
INTEGRITY_RE = re.compile(r"^sha(256|384|512)-[A-Za-z0-9+/]+={0,2}$")
SECTIONS = ("Purpose", "Provenance", "Compatibility", "Permissions", "Enable", "Verify", "Remove", "Verification record")
ACTIONS = ("enable", "verify", "remove")
VERIFIED = ("passed", "failed", "not-run")
# Shapes of real secrets. A placeholder such as `<token>` or an environment variable name is fine.
SECRET_RES = (
    re.compile(r"\bgh[pousr]_[A-Za-z0-9]{20,}"),
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}"),
    re.compile(r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}"),
    re.compile(r"\bAKIA[0-9A-Z]{16}\b"),
    re.compile(r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
    re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b"),
    re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
    re.compile(r"(?i)\bbearer\s+[A-Za-z0-9._~+/-]{16,}"),
    re.compile(r"(?i)\b(api[_-]?key|token|secret|password|passwd)\b['\"]?\s*[=:]\s*['\"]?(?!<)[A-Za-z0-9_./+-]{8,}"),
)


def _text(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip())


def secrets_in(text: str) -> list[str]:
    """The fragments of `text` that look like a credential."""
    return [m.group(0)[:24] for r in SECRET_RES for m in r.finditer(text)]


def check_entry(entry: dict, catalog_dir: Path) -> tuple[list[str], list[str]]:
    """Errors and warnings for one catalog entry."""
    errors: list[str] = []
    warnings: list[str] = []
    cid = entry.get("id")
    where = f"connector {cid!r}"
    if not (isinstance(cid, str) and ID_RE.match(cid)):
        errors.append(f"{where}: id must be lowercase words joined by single hyphens")
    for key in ("name", "purpose", "doc", "reviewed"):
        if not _text(entry.get(key)):
            errors.append(f"{where}: missing {key}")
    if _text(entry.get("reviewed")) and not DATE_RE.match(entry["reviewed"]):
        errors.append(f"{where}: reviewed must be YYYY-MM-DD")

    source = entry.get("source") if isinstance(entry.get("source"), dict) else {}
    for key in ("repository", "registry", "package", "version", "license"):
        if not _text(source.get(key)):
            errors.append(f"{where}: source.{key} missing")
    if _text(source.get("repository")) and not source["repository"].startswith("https://"):
        errors.append(f"{where}: source.repository must be an https URL")
    version = source.get("version", "")
    if _text(version) and not EXACT_VERSION_RE.match(version):
        errors.append(f"{where}: source.version {version!r} is not an exact version or full commit")
    if source.get("registry") != "source" and not (
        _text(source.get("integrity")) and INTEGRITY_RE.match(source["integrity"])
    ):
        errors.append(f"{where}: source.integrity must be the registry's sha256/384/512 hash")

    perms = entry.get("permissions") if isinstance(entry.get("permissions"), dict) else {}
    for key in ("files", "writes", "network", "credentials"):
        if not _text(perms.get(key)):
            errors.append(f"{where}: permissions.{key} missing (write 'none' when it has none)")
    tools = entry.get("tools")
    if not (isinstance(tools, list) and tools and all(_text(t) for t in tools)):
        errors.append(f"{where}: tools must list every tool the connector exposes in its entry's mode")

    clients = entry.get("clients") if isinstance(entry.get("clients"), dict) else {}
    if not clients:
        errors.append(f"{where}: no client")
    package = source.get("package", "")
    for client, steps in clients.items():
        steps = steps if isinstance(steps, dict) else {}
        for action in ACTIONS:
            commands = steps.get(action)
            if not (isinstance(commands, list) and commands and all(_text(c) for c in commands)):
                errors.append(f"{where}: {client} has no {action} command")
                continue
            for command in commands:
                if _text(package) and package in command and f"{package}@{version}" not in command:
                    errors.append(f"{where}: {client} {action} runs {package} without @{version}: {command}")

    verified = entry.get("verified") if isinstance(entry.get("verified"), dict) else {}
    status = verified.get("status")
    if status not in VERIFIED:
        errors.append(f"{where}: verified.status must be one of {', '.join(VERIFIED)}")
    elif status == "failed":
        errors.append(f"{where}: its last check failed")
    elif status == "not-run":
        warnings.append(f"{where}: not yet checked in a fresh client profile")
    else:
        # A pass names when, and which version of every listed client was checked.
        if not (_text(verified.get("date")) and DATE_RE.match(verified["date"])):
            errors.append(f"{where}: verified.date (YYYY-MM-DD) is required for a pass")
        checked = verified.get("clients") if isinstance(verified.get("clients"), dict) else {}
        for client in clients:
            if not _text(checked.get(client)):
                errors.append(f"{where}: verified.clients has no version for {client}")

    if _text(entry.get("doc")):
        page = catalog_dir / entry["doc"]
        if page.resolve().parent != catalog_dir.resolve() or not page.is_file():
            errors.append(f"{where}: doc {entry['doc']!r} is not a page in {catalog_dir.name}/")
        else:
            body = page.read_text(encoding="utf-8")
            headings = set(re.findall(r"^## (.+?)\s*$", body, re.MULTILINE))
            for section in SECTIONS:
                if section not in headings:
                    errors.append(f"{where}: {entry['doc']} has no '## {section}' section")
            if _text(version) and version not in body:
                errors.append(f"{where}: {entry['doc']} does not name version {version}")
            for hit in secrets_in(body):
                errors.append(f"{where}: {entry['doc']} holds what looks like a credential ({hit}...)")
    return errors, warnings


def check_catalog(catalog_dir: Path = CATALOG_DIR) -> tuple[list[str], list[str]]:
    """Errors and warnings for the whole catalog."""
    path = catalog_dir / "catalog.json"
    try:
        raw = path.read_text(encoding="utf-8")
        data = json.loads(raw)
    except (OSError, json.JSONDecodeError) as e:
        return [f"{path.name}: {e}"], []
    errors: list[str] = []
    warnings: list[str] = []
    if data.get("schema") != 1:
        errors.append("catalog.json: schema must be 1")
    entries = data.get("connectors")
    if not (isinstance(entries, list) and entries):
        return errors + ["catalog.json: no connector"], warnings
    seen: set[str] = set()
    for entry in entries:
        if not isinstance(entry, dict):
            errors.append("catalog.json: every connector must be an object")
            continue
        cid = entry.get("id")
        if cid in seen:
            errors.append(f"catalog.json: id {cid!r} appears twice")
        seen.add(cid)
        e, w = check_entry(entry, catalog_dir)
        errors += e
        warnings += w
    for hit in secrets_in(raw):
        errors.append(f"catalog.json holds what looks like a credential ({hit}...)")
    return errors, warnings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="validate the catalog (the default action)")
    parser.add_argument("--strict", action="store_true", help="an entry not yet verified fails too")
    parser.add_argument("--dir", type=Path, default=CATALOG_DIR, help="catalog folder (default: docs/connectors)")
    args = parser.parse_args(argv)
    errors, warnings = check_catalog(args.dir)
    for w in warnings:
        print(f"warning: {w}", file=sys.stderr)
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    failed = bool(errors) or (args.strict and bool(warnings))
    print(f"Connector catalog: {'FAIL' if failed else 'OK'} ({len(errors)} errors, {len(warnings)} warnings)")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
