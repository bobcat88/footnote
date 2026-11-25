#!/usr/bin/env python3
"""Validate the MCP connector catalog (`docs/connectors/catalog.json`, #73).

Checks that each entry is pinned to an exact version, names its source and licence, lists the commands to enable, verify
and remove it for every client, points to an entry page with the required sections that shows each of those commands as
it is and names the package only with its pinned version, and that neither the catalog nor any entry page holds
something that looks like a credential.

`verified.status` says how far an entry's last check went: `passed` (every step, every listed client), `partial` (with
`verified.gaps` naming what was not run), `failed` or `not-run`.

    python scripts/connectors_catalog.py --check            # errors fail; an entry not yet checked is a warning
    python scripts/connectors_catalog.py --check --strict   # an entry not yet checked fails too
"""

from __future__ import annotations

import argparse
import json
import re
import shlex
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CATALOG_DIR = ROOT / "docs" / "connectors"

ID_RE = re.compile(r"^[a-z0-9]+(-[a-z0-9]+)*$")
DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
DOC_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*\.md$")
# An exact release (`2.4.0`, `1.0.0-beta.2`); never a range (`^2`, `~2.4`, `2.x`, `>=2`, `*`, `latest`).
RELEASE_RE = re.compile(r"^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$")
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
EXACT_VERSION_RE = re.compile(f"{RELEASE_RE.pattern}|{COMMIT_RE.pattern}")
INTEGRITY_RE = re.compile(r"^sha(256|384|512)-[A-Za-z0-9+/]+={0,2}$")
# What may not follow a pinned version or a package name: more of it (`@1.2.30`, `@1.2.3-rc.1`, `@1.2.3.4`,
# `sample-extra`, `sample.js`). A full stop that ends a sentence is fine.
_END = r"(?![\w+-]|\.\w)"
SECTIONS = ("Purpose", "Provenance", "Compatibility", "Permissions", "Enable", "Verify", "Remove", "Verification record")
ACTIONS = ("enable", "verify", "remove")
VERIFIED = ("passed", "partial", "failed", "not-run")
COUNTS = ("tools_listed", "tools_list_bytes", "model_facing_bytes")
# npx options that take a value, so the value is not mistaken for the package to run.
NPX_VALUE_OPTIONS = ("--cache", "--registry", "--userconfig", "--prefix", "--workspace", "-w", "--call", "-c")

# Shapes of real secrets, whatever they are assigned to.
SECRET_RES = (
    re.compile(r"(?<![A-Za-z0-9])gh[pousr]_[A-Za-z0-9]{20,}"),
    re.compile(r"(?<![A-Za-z0-9])github_pat_[A-Za-z0-9_]{20,}"),
    re.compile(r"(?<![A-Za-z0-9])sk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}"),
    re.compile(r"(?<![A-Za-z0-9])AKIA[0-9A-Z]{16}(?![A-Za-z0-9])"),
    re.compile(r"(?<![A-Za-z0-9])xox[abprs]-[A-Za-z0-9-]{10,}"),
    re.compile(r"(?<![A-Za-z0-9])AIza[0-9A-Za-z_-]{35}(?![A-Za-z0-9_-])"),
    re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
    re.compile(r"(?i)(?<![A-Za-z0-9])bearer\s+[A-Za-z0-9._~+/-]{16,}"),
)
# A value given to something named like a secret: `GITHUB_TOKEN=…`, `"api_key": "…"`, `--token …`, a header, a URL
# password. The value counts unless it is a placeholder (`<token>`), a variable (`$TOKEN`, `%TOKEN%`) or an
# upper-case variable name (`SAMPLE_TOKEN`). `(?<![A-Za-z0-9])` rather than `\b`, which never matches after `_`.
_SECRET_NAME = r"(?:api[_-]?key|token|secret|passw(?:or)?d)"
_VALUE = r"""['"]?(?P<value>[^\s'"`,;)\]}]+)"""
NAMED_SECRET_RES = (
    (re.compile(r"(?i)(?<![A-Za-z0-9])[A-Za-z0-9_]*" + _SECRET_NAME + r"""['"]?[ \t]*[=:][ \t]*""" + _VALUE), 8),
    (re.compile(r"(?i)(?<![\w-])--?[A-Za-z0-9-]*" + _SECRET_NAME + r"(?:[ \t]+|=)" + _VALUE), 8),
    (re.compile(r"""(?i)\bauthorization['"]?[ \t]*[:=][ \t]*['"]?(?:basic|bearer|token|digest)[ \t]+""" + _VALUE), 8),
    (re.compile(r"""(?i)\b[a-z][a-z0-9+.-]*://[^\s/:@<>'"`]+:(?P<value>[^\s/@<>'"`]+)@"""), 1),
)
NOT_A_VALUE_RE = re.compile(r"^(?:<.*|\$.*|%[A-Za-z0-9_]+%|[A-Z_][A-Z0-9_]*|\*+|x+)$")


def _text(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip())


def secrets_in(text: str) -> list[str]:
    """The fragments of `text` that look like a credential."""
    spans: list[tuple[int, int]] = [m.span() for r in SECRET_RES for m in r.finditer(text)]
    for r, shortest in NAMED_SECRET_RES:
        for m in r.finditer(text):
            value = m.group("value")
            if len(value) >= shortest and not NOT_A_VALUE_RE.match(value):
                spans.append(m.span())
    hits: list[str] = []
    end = -1
    for start, stop in sorted(spans):
        if start >= end:  # one report per secret, even when two patterns match it
            hits.append(text[start:stop][:24])
        end = max(end, stop)
    return hits


def _name_re(package: str) -> str:
    """`package` not as the end of another name (`@scope/package`, `my-package`); add `_END` for its own end."""
    before = r"(?<![\w.-])" if package.startswith("@") else r"(?<![\w.@/-])"
    return before + re.escape(package)


def unpinned(text: str, package: str, version: str) -> list[str]:
    """Each place `text` names `package` without `@version` right after it."""
    pinned = re.compile(re.escape(f"@{version}") + _END)
    return [
        text[m.start() : m.end() + 16].splitlines()[0]
        for m in re.finditer(_name_re(package) + _END, text)
        if not pinned.match(text, m.end())
    ]


def runs_pinned(command: str, package: str, version: str) -> bool:
    """Whether `command` names `package@version` exactly."""
    return re.search(_name_re(package) + re.escape(f"@{version}") + _END, command) is not None


def npx_installs(command: str) -> list[str]:
    """The package specs each `npx` in `command` installs: its `-p` / `--package` values, or else its first argument."""
    try:
        words = shlex.split(command)
    except ValueError:
        words = command.split()
    specs: list[str] = []
    i = 0
    while i < len(words):
        if Path(words[i]).name.lower() not in ("npx", "npx.cmd"):
            i += 1
            continue
        i += 1
        packages: list[str] = []
        while i < len(words):
            word = words[i]
            if word in ("-p", "--package") and i + 1 < len(words):
                packages.append(words[i + 1])
                i += 2
            elif word.startswith("--package="):
                packages.append(word.split("=", 1)[1])
                i += 1
            elif word in NPX_VALUE_OPTIONS:
                i += 2
            elif word.startswith("-"):
                i += 1
            else:
                break
        if not packages and i < len(words):
            packages.append(words[i])
        specs += packages
        i += 1  # the rest of the command is the package's arguments, which may hold another npx
    return specs


def _spec_version(spec: str) -> str:
    """The version part of an npm spec (`@scope/name@1.2.3` -> `1.2.3`), or '' when there is none."""
    at = spec.rfind("@")
    return spec[at + 1 :] if at > 0 else ""


def _check_command(where: str, client: str, action: str, command: str, package: str, version: str) -> list[str]:
    errors: list[str] = []
    label = f"{where}: {client} {action}"
    if _text(package) and _text(version):
        for hit in unpinned(command, package, version):
            errors.append(f"{label} runs {package} without @{version}: {hit}")
        if action == "enable" and not runs_pinned(command, package, version):
            errors.append(f"{label} does not run {package}@{version}: {command}")
    for spec in npx_installs(command):
        if not EXACT_VERSION_RE.match(_spec_version(spec)):
            errors.append(f"{label}: npx installs {spec!r}, which is not pinned to an exact version")
        elif action == "enable" and _text(package) and spec != f"{package}@{version}":
            errors.append(f"{label}: npx also installs {spec!r}, not only {package}@{version}")
    return errors


def _check_verified(where: str, entry: dict, clients: dict, strict: bool) -> tuple[list[str], list[str]]:
    errors: list[str] = []
    warnings: list[str] = []
    verified = entry.get("verified") if isinstance(entry.get("verified"), dict) else {}
    status = verified.get("status")
    if status not in VERIFIED:
        return [f"{where}: verified.status must be one of {', '.join(VERIFIED)}"], []
    if status == "failed":
        return [f"{where}: its last check failed"], []
    if status == "not-run":
        message = f"{where}: not yet checked in a fresh client profile"
        return ([message + " (--strict)"], []) if strict else ([], [message])
    # A check that ran names when, and which version of every listed client it used.
    if not (_text(verified.get("date")) and DATE_RE.match(verified["date"])):
        errors.append(f"{where}: verified.date (YYYY-MM-DD) is required once a check ran")
    checked = verified.get("clients") if isinstance(verified.get("clients"), dict) else {}
    for client in clients:
        if not _text(checked.get(client)):
            errors.append(f"{where}: verified.clients has no version for {client}")
    for client in checked:
        if client not in clients:
            errors.append(f"{where}: verified.clients names {client!r}, which the entry does not list")
    gaps = verified.get("gaps", [])
    if not (isinstance(gaps, list) and all(_text(g) for g in gaps)):
        errors.append(f"{where}: verified.gaps must be a list of what was not run")
    elif status == "partial" and not gaps:
        errors.append(f"{where}: a partial check must name what was not run in verified.gaps")
    elif status == "passed" and gaps:
        errors.append(f"{where}: a check with gaps is partial, not passed")
    for key in COUNTS:
        count = verified.get(key)
        if count is not None and not (isinstance(count, int) and not isinstance(count, bool) and count >= 0):
            errors.append(f"{where}: verified.{key} must be a whole number")
    tools = entry.get("tools")
    listed = verified.get("tools_listed")
    if isinstance(listed, int) and isinstance(tools, list) and listed != len(tools):
        errors.append(f"{where}: verified.tools_listed is {listed} but tools names {len(tools)}")
    return errors, warnings


def _check_page(where: str, entry: dict, catalog_dir: Path, package: str, version: str) -> list[str]:
    doc = entry["doc"]
    if not DOC_RE.match(doc):
        return [f"{where}: doc {doc!r} is not a page in {catalog_dir.name}/ (a file name ending in .md)"]
    page = catalog_dir / doc
    try:
        found = page.is_file() and page.resolve().parent == catalog_dir.resolve()
        body = page.read_bytes().decode("utf-8") if found else ""
    except OSError as e:
        return [f"{where}: cannot read {doc}: {e}"]
    except UnicodeDecodeError as e:
        return [f"{where}: {doc} is not UTF-8 ({e.reason} at byte {e.start})"]
    if not found:
        return [f"{where}: doc {doc!r} is not a page in {catalog_dir.name}/"]
    errors: list[str] = []
    headings = set(re.findall(r"^## (.+?)\s*$", body, re.MULTILINE))
    for section in SECTIONS:
        if section not in headings:
            errors.append(f"{where}: {doc} has no '## {section}' section")
    if _text(version) and version not in body:
        errors.append(f"{where}: {doc} does not name version {version}")
    if _text(package) and _text(version):
        for hit in unpinned(body, package, version):
            errors.append(f"{where}: {doc} names {package} without @{version}: {hit}")
    clients = entry.get("clients") if isinstance(entry.get("clients"), dict) else {}
    for client, steps in clients.items():
        for action in ACTIONS:
            commands = steps.get(action) if isinstance(steps, dict) else None
            for command in commands if isinstance(commands, list) else []:
                if _text(command) and command not in body:
                    errors.append(f"{where}: {doc} does not show the {client} {action} command as it is: {command}")
    for hit in secrets_in(body):
        errors.append(f"{where}: {doc} holds what looks like a credential ({hit}...)")
    return errors


def check_entry(entry: dict, catalog_dir: Path, strict: bool = False) -> tuple[list[str], list[str]]:
    """Errors and warnings for one catalog entry."""
    errors: list[str] = []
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
    package = source["package"] if _text(source.get("package")) else ""
    version = source["version"] if _text(source.get("version")) else ""
    from_source = source.get("registry") == "source"
    if version and from_source and not COMMIT_RE.match(version):
        errors.append(f"{where}: source.version {version!r} is not a full commit (40 hex digits), as a source build needs")
    elif version and not from_source and not RELEASE_RE.match(version):
        errors.append(f"{where}: source.version {version!r} is not an exact version")
    if not from_source and not (_text(source.get("integrity")) and INTEGRITY_RE.match(source["integrity"])):
        errors.append(f"{where}: source.integrity must be the registry's sha256/384/512 hash")
    if "commit" in source and not (isinstance(source["commit"], str) and COMMIT_RE.match(source["commit"])):
        errors.append(f"{where}: source.commit must be a full commit (40 hex digits)")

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
    for client, steps in clients.items():
        steps = steps if isinstance(steps, dict) else {}
        for action in ACTIONS:
            commands = steps.get(action)
            if not (isinstance(commands, list) and commands and all(_text(c) for c in commands)):
                errors.append(f"{where}: {client} has no {action} command")
                continue
            for command in commands:
                errors += _check_command(where, client, action, command, package, version)

    e, warnings = _check_verified(where, entry, clients, strict)
    errors += e
    if _text(entry.get("doc")):
        errors += _check_page(where, entry, catalog_dir, package, version)
    return errors, warnings


def check_catalog(catalog_dir: Path = CATALOG_DIR, strict: bool = False) -> tuple[list[str], list[str]]:
    """Errors and warnings for the whole catalog. With `strict`, an entry not yet checked is an error."""
    path = catalog_dir / "catalog.json"
    try:
        raw = path.read_bytes().decode("utf-8")
        data = json.loads(raw)
    except UnicodeDecodeError as e:
        return [f"{path.name}: not UTF-8 ({e.reason} at byte {e.start})"], []
    except (OSError, ValueError) as e:
        return [f"{path.name}: {e}"], []
    if not isinstance(data, dict):
        return [f"{path.name}: the top level must be a JSON object"], []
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
        if isinstance(cid, str):
            if cid in seen:
                errors.append(f"catalog.json: id {cid!r} appears twice")
            seen.add(cid)
        e, w = check_entry(entry, catalog_dir, strict)
        errors += e
        warnings += w
    for hit in secrets_in(raw):
        errors.append(f"catalog.json holds what looks like a credential ({hit}...)")
    return errors, warnings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="validate the catalog (the default action)")
    parser.add_argument("--strict", action="store_true", help="an entry not yet checked fails too")
    parser.add_argument("--dir", type=Path, default=CATALOG_DIR, help="catalog folder (default: docs/connectors)")
    args = parser.parse_args(argv)
    errors, warnings = check_catalog(args.dir, strict=args.strict)
    for w in warnings:
        print(f"warning: {w}", file=sys.stderr)
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    print(f"Connector catalog: {'FAIL' if errors else 'OK'} ({len(errors)} errors, {len(warnings)} warnings)")
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
