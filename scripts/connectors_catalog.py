#!/usr/bin/env python3
"""Validate the MCP connector catalog (`docs/connectors/catalog.json`, #73).

Checks that each entry is pinned to an exact npm version, names its source and licence, lists the commands to enable,
verify and remove it for every client, and points to an entry page with the required sections. The page shows each
catalog command as a whole line of a code block, names the package only with its pinned version, and states the
entry's status; the catalog README lists the entry with the same version and status. Every command, in the catalog
or in a code block, runs npx packages pinned exactly, from the default registry, with no runner or shell string the
validator does not parse. Neither the catalog, its README nor any entry page may hold something that looks like a
credential.

`verified.status` says how far an entry's last check went: `passed` (every step, every listed client), `partial` (with
`verified.gaps` naming what was not run), `failed` or `not-run`. A check that ran names its date, every client's
version, the number of tools it listed and what it ran (`verified.checked`).

    python scripts/connectors_catalog.py --check            # errors fail; an entry not yet checked is a warning
    python scripts/connectors_catalog.py --check --strict   # an entry not yet checked fails too
"""

from __future__ import annotations

import argparse
import datetime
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
INTEGRITY_RE = re.compile(r"^sha(256|384|512)-[A-Za-z0-9+/]+={0,2}$")
# What may not follow a pinned version or a package name: more of it (`@1.2.30`, `@1.2.3-rc.1`, `@1.2.3.4`,
# `sample-extra`, `sample.js`). A full stop that ends a sentence is fine.
_END = r"(?![\w+-]|\.\w)"
SECTIONS = ("Purpose", "Provenance", "Compatibility", "Permissions", "Enable", "Verify", "Remove", "Verification record")
ACTIONS = ("enable", "verify", "remove")
VERIFIED = ("passed", "partial", "failed", "not-run")
COUNTS = ("tools_listed", "tools_list_bytes", "model_facing_bytes")
# The only registry handled so far. A source build would need its own pin and run rules.
REGISTRIES = ("npm",)

# Command checks. npx options are allowed only when the validator knows what they do.
NPX_FLAGS = ("-y", "--yes")
NPX_PACKAGE_OPTIONS = ("-p", "--package")
SHELLS = ("bash", "sh", "zsh", "dash", "ksh", "fish", "pwsh", "powershell")
SHELL_STRING_FLAGS = ("-c", "-command", "-encodedcommand", "-ec")
RUNNERS = ("bunx", "pnpx", "uvx")
RUNNER_PAIRS = (
    ("npm", "exec"), ("npm", "x"), ("pnpm", "dlx"), ("pnpm", "exec"), ("yarn", "dlx"), ("bun", "x"),
    ("pipx", "run"), ("deno", "run"), ("docker", "run"), ("podman", "run"),
)
PROGRAMS = {"npx", "cmd", "node", "npm", *SHELLS, *RUNNERS, *(p for p, _ in RUNNER_PAIRS)}
# Options and settings that change where npm installs from or which configuration it reads.
NPM_CONFIG_RE = re.compile(r"(?i)^--(?:registry|userconfig|globalconfig|@[^=\s]*:registry)(?:=|$)")
NPM_CONFIG_ENV_RE = re.compile(r"(?i)(?<![A-Za-z0-9])npm_config_[A-Za-z0-9_]*")

# Shapes of real secrets, whatever they are assigned to.
SECRET_RES = (
    re.compile(r"(?<![A-Za-z0-9])gh[pousr]_[A-Za-z0-9]{20,}"),
    re.compile(r"(?<![A-Za-z0-9])github_pat_[A-Za-z0-9_]{20,}"),
    re.compile(r"(?<![A-Za-z0-9])sk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}"),
    re.compile(r"(?<![A-Za-z0-9])[rs]k_live_[A-Za-z0-9]{10,}"),
    re.compile(r"(?<![A-Za-z0-9])AKIA[0-9A-Z]{16}(?![A-Za-z0-9])"),
    re.compile(r"(?<![A-Za-z0-9])xox[abprs]-[A-Za-z0-9-]{10,}"),
    re.compile(r"(?<![A-Za-z0-9])AIza[0-9A-Za-z_-]{35}(?![A-Za-z0-9_-])"),
    re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
    re.compile(r"(?i)(?<![A-Za-z0-9])bearer\s+[A-Za-z0-9._~+/-]{16,}"),
)
# A value given to a name that holds a secret: `GITHUB_TOKEN=…`, `"api_key": "…"`, `--token …`, `STRIPE_KEY=…`.
_VALUE = r"""(?P<value>"[^"\n]*"|'[^'\n]*'|[^\s'"`,;)\]}]+)"""
ASSIGNED_RE = re.compile(r"""(?<![A-Za-z0-9_-])(?P<name>[A-Za-z_][A-Za-z0-9_-]*)['"]?[ \t]*[=:][ \t]*""" + _VALUE)
OPTION_RE = re.compile(r"(?<![\w-])(?P<name>--?[A-Za-z][A-Za-z0-9_-]*)(?:[ \t]+|=)(?!-)" + _VALUE)
AUTH_HEADER_RE = re.compile(
    r"""(?i)\bauthorization['"]?[ \t]*[:=][ \t]*['"]?(?:basic|bearer|token|digest)[ \t]+""" + _VALUE
)
URL_PASSWORD_RE = re.compile(r"""(?i)\b[a-z][a-z0-9+.-]*://[^\s/:@<>'"`]+:(?P<value>[^\s/@<>'"`]+)@""")
SECRET_NAME_RE = re.compile(r"(?i)api[_-]?key|token|secret|passw(?:or)?d|passphrase|(?:[_-](?:key|pat)|pass|pwd|auth)$")
# A name whose value is the name of a variable, not the secret itself: `--bearer-token-env-var SAMPLE_TOKEN`.
ENV_VAR_OPTION_RE = re.compile(r"(?i)[_-]env(?:[_-]var)?$")
VARIABLE_RE = re.compile(r"^[A-Z_][A-Z0-9_]*$")
VARIABLE_WORD_RE = re.compile(r"TOKEN|KEY|SECRET|PASS|PWD|PAT|AUTH")
PLACEHOLDER_RE = re.compile(
    r"(?i)^(?:<.*|\$.*|%[A-Za-z0-9_]+%|\*+|x+|\.\.\.|your[_-].*|.*[_-]here|change[_-]?me|example|optional|required"
    r"|none|null|true|false|redacted|placeholder|dummy|sample|test)$"
)
SHORTEST_SECRET = 8


def _text(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _is_secret_value(value: str, name: str = "") -> bool:
    """Whether `value`, given to `name`, looks like a real secret rather than a placeholder, a variable or a word."""
    quoted = len(value) >= 2 and value[0] == value[-1] and value[0] in "'\""
    value = value[1:-1] if quoted else value
    if len(value) < SHORTEST_SECRET or PLACEHOLDER_RE.match(value) or ENV_VAR_OPTION_RE.search(name):
        return False
    if VARIABLE_RE.match(value) and VARIABLE_WORD_RE.search(value):
        return False  # SAMPLE_TOKEN, MY_API_KEY_VAR: the name of the variable that holds it
    # A quoted value is read whole (`"correct horse battery"`); a bare one must not be a plain word (`required`).
    return quoted or bool(re.search(r"\d", value)) or (value.lower() != value and value.upper() != value)


def secrets_in(text: str) -> list[str]:
    """The fragments of `text` that look like a credential."""
    spans: list[tuple[int, int]] = [m.span() for r in SECRET_RES for m in r.finditer(text)]
    for r in (ASSIGNED_RE, OPTION_RE):
        for m in r.finditer(text):
            name = m.group("name").lstrip("-")
            if SECRET_NAME_RE.search(name) and _is_secret_value(m.group("value"), name):
                spans.append(m.span())
    spans += [m.span() for m in AUTH_HEADER_RE.finditer(text) if _is_secret_value(m.group("value"))]
    # Any password in a URL counts, however plain, unless it is a placeholder (`https://<user>:<token>@host`).
    spans += [m.span() for m in URL_PASSWORD_RE.finditer(text) if not PLACEHOLDER_RE.match(m.group("value"))]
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
    """Each place `text` names `package` without `@version` (or npm's `/v/version` page) right after it."""
    pinned = re.compile("(?:@|/v/)" + re.escape(version) + _END)
    return [
        text[m.start() : m.end() + 16].splitlines()[0]
        for m in re.finditer(_name_re(package) + _END, text)
        if not pinned.match(text, m.end())
    ]


def runs_pinned(command: str, package: str, version: str) -> bool:
    """Whether `command` names `package@version` exactly."""
    return re.search(_name_re(package) + re.escape(f"@{version}") + _END, command) is not None


def _unquote(word: str) -> str:
    return word[1:-1] if len(word) >= 2 and word[0] == word[-1] and word[0] in "'\"" else word


def _words(command: str) -> list[str]:
    """`command` split as a shell would, keeping backslashes (Windows paths) as they are."""
    try:
        return [_unquote(w) for w in shlex.split(command, posix=False)]
    except ValueError:
        return command.split()


def _program(word: str) -> str:
    """The program a word names, without its folder or Windows extension: `C:\\nodejs\\npx.cmd` -> `npx`."""
    name = re.split(r"[\\/]", word)[-1].lower()
    return re.sub(r"\.(?:cmd|exe|bat|ps1)$", "", name)


def parse_command(command: str) -> tuple[list[str], list[str]]:
    """The package specs each `npx` in `command` installs, and what in `command` cannot be vouched for."""
    words = _words(command)
    specs: list[str] = []
    problems: list[str] = []
    for word in words:
        if NPM_CONFIG_RE.match(word):
            problems.append(f"passes {word.split('=')[0]}, which changes where npm installs from")
        for m in NPM_CONFIG_ENV_RE.finditer(word):
            problems.append(f"sets {m.group(0)}, which changes how npm installs")
        inner = _words(word) if re.search(r"\s", word) else []
        if inner and _program(inner[0]) in PROGRAMS:
            problems.append(f"holds a quoted command line, which is not checked: {word}")
    i = 0
    while i < len(words):
        program = _program(words[i])
        following = words[i + 1].lower() if i + 1 < len(words) else ""
        if program in SHELLS and following in SHELL_STRING_FLAGS:
            problems.append(f"runs a {program} command string, which is not checked")
        if program in RUNNERS or (program, _program(following)) in RUNNER_PAIRS:
            runner = program if program in RUNNERS else f"{program} {following}"
            problems.append(f"runs {runner}, which this validator does not check (use npx)")
        if program != "npx":
            i += 1
            continue
        i += 1
        packages: list[str] = []
        while i < len(words) and words[i].startswith("-"):
            word = words[i]
            if word in NPX_PACKAGE_OPTIONS and i + 1 < len(words):
                packages.append(words[i + 1])
                i += 2
                continue
            if word.startswith("--package="):
                packages.append(word.split("=", 1)[1])
            elif word not in NPX_FLAGS:
                problems.append(f"npx option {word!r} is not one this validator understands")
            i += 1
        if not packages and i < len(words):
            packages.append(words[i])
        if not packages:
            problems.append("npx has nothing to run")
        for spec in packages:
            at = spec.rfind("@")
            if not (at > 0 and RELEASE_RE.match(spec[at + 1 :])):
                problems.append(f"npx installs {spec!r}, which is not pinned to an exact version")
        specs += packages
        i += 1  # the rest of the command is the package's arguments, which may hold another npx
    return specs, problems


def npx_installs(command: str) -> list[str]:
    """The package specs each `npx` in `command` installs: its `-p` / `--package` values, or else its first argument."""
    return parse_command(command)[0]


def _check_command(where: str, client: str, action: str, command: str, package: str, version: str) -> list[str]:
    label = f"{where}: {client} {action}"
    specs, problems = parse_command(command)
    errors = [f"{label}: {p}" for p in problems]
    if _text(package) and _text(version):
        for hit in unpinned(command, package, version):
            errors.append(f"{label} runs {package} without @{version}: {hit}")
        if action == "enable":
            if not runs_pinned(command, package, version):
                errors.append(f"{label} does not run {package}@{version}: {command}")
            for spec in specs:
                if spec != f"{package}@{version}":
                    errors.append(f"{label}: npx also installs {spec!r}, not only {package}@{version}")
    return errors


def split_markdown(body: str) -> tuple[list[str], list[str]]:
    """The prose lines of a Markdown page, and the stripped lines of its code blocks without `#` comment lines."""
    prose: list[str] = []
    code: list[str] = []
    fence = ""
    for line in body.splitlines():
        mark = re.match(r"^\s*(`{3,}|~{3,})", line)
        if mark and (not fence or mark.group(1).startswith(fence)):
            fence = "" if fence else mark.group(1)
            continue
        if not fence:
            prose.append(line)
        elif line.strip() and not line.strip().startswith("#"):
            code.append(line.strip())
    return prose, code


def _real_date(value: object) -> datetime.date | None:
    if not (isinstance(value, str) and DATE_RE.match(value)):
        return None
    try:
        return datetime.date.fromisoformat(value)
    except ValueError:
        return None


def _latest_date() -> datetime.date:
    """The latest date an entry may carry: tomorrow, so a clock a few hours ahead is not an error."""
    return datetime.date.today() + datetime.timedelta(days=1)


def _check_verified(where: str, entry: dict, clients: dict, strict: bool) -> tuple[list[str], list[str]]:
    errors: list[str] = []
    verified = entry.get("verified") if isinstance(entry.get("verified"), dict) else {}
    status = verified.get("status")
    if status not in VERIFIED:
        return [f"{where}: verified.status must be one of {', '.join(VERIFIED)}"], []
    if status == "failed":
        return [f"{where}: its last check failed"], []
    if status == "not-run":
        message = f"{where}: not yet checked in a fresh client profile"
        return ([message + " (--strict)"], []) if strict else ([], [message])
    # A check that ran says when, with which client versions, how many tools it saw and what it ran.
    date = _real_date(verified.get("date"))
    reviewed = _real_date(entry.get("reviewed"))
    if date is None:
        errors.append(f"{where}: verified.date must be a real date (YYYY-MM-DD) once a check ran")
    elif reviewed is not None and date < reviewed:
        errors.append(f"{where}: verified.date {date} is before the review of {reviewed}; check again")
    elif date > _latest_date():
        errors.append(f"{where}: verified.date {date} is in the future")
    checked_clients = verified.get("clients") if isinstance(verified.get("clients"), dict) else {}
    for client in clients:
        if not _text(checked_clients.get(client)):
            errors.append(f"{where}: verified.clients has no version for {client}")
    for client in checked_clients:
        if client not in clients:
            errors.append(f"{where}: verified.clients names {client!r}, which the entry does not list")
    for key in ("checked", "gaps"):
        items = verified.get(key, [])
        if not (isinstance(items, list) and all(_text(g) for g in items)):
            errors.append(f"{where}: verified.{key} must be a list of steps")
    checked = verified.get("checked")
    gaps = verified.get("gaps", [])
    if not (isinstance(checked, list) and checked):
        errors.append(f"{where}: verified.checked must name what was run, with its evidence")
    if isinstance(gaps, list):
        if status == "partial" and not gaps:
            errors.append(f"{where}: a partial check must name what was not run in verified.gaps")
        elif status == "passed" and gaps:
            errors.append(f"{where}: a check with gaps is partial, not passed")
    for key in COUNTS:
        count = verified.get(key)
        if count is not None and not (isinstance(count, int) and not isinstance(count, bool) and count >= 0):
            errors.append(f"{where}: verified.{key} must be a whole number")
    tools = entry.get("tools")
    listed = verified.get("tools_listed")
    if isinstance(tools, list) and (isinstance(listed, bool) or listed != len(tools)):
        errors.append(f"{where}: verified.tools_listed must be the number of tools listed ({len(tools)})")
    return errors, []


def _status(entry: dict) -> str | None:
    verified = entry.get("verified")
    status = verified.get("status") if isinstance(verified, dict) else None
    return status if status in VERIFIED else None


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
    prose, code = split_markdown(body)
    headings = {m.group(1) for line in prose if (m := re.match(r"^## (.+?)\s*$", line))}
    for section in SECTIONS:
        if section not in headings:
            errors.append(f"{where}: {doc} has no '## {section}' section")
    if _text(version) and version not in body:
        errors.append(f"{where}: {doc} does not name version {version}")
    if _text(package) and _text(version):
        for hit in unpinned(body, package, version):
            errors.append(f"{where}: {doc} names {package} without @{version}: {hit}")
    status = _status(entry)
    shown = set(re.findall(r"Status: \*\*([a-z-]+)\*\*", "\n".join(prose)))
    if status and shown != {status}:
        errors.append(f"{where}: {doc} must say 'Status: **{status}**' as catalog.json does (it says {sorted(shown)})")
    clients = entry.get("clients") if isinstance(entry.get("clients"), dict) else {}
    for client, steps in clients.items():
        for action in ACTIONS:
            commands = steps.get(action) if isinstance(steps, dict) else None
            for command in commands if isinstance(commands, list) else []:
                if _text(command) and command.strip() not in code:
                    errors.append(f"{where}: {doc} has no code line that is the {client} {action} command: {command}")
    for line in code:
        for problem in parse_command(line)[1]:
            errors.append(f"{where}: {doc} code line {problem}: {line}")
    for hit in secrets_in(body):
        errors.append(f"{where}: {doc} holds what looks like a credential ({hit}...)")
    return errors


def _check_readme_row(where: str, entry: dict, readme: str, version: str) -> list[str]:
    """The README's table row for a checked entry carries the catalog's version and status."""
    status = _status(entry)
    if status not in ("passed", "partial") or not _text(entry.get("doc")):
        return []
    rows = [line for line in readme.splitlines() if line.lstrip().startswith("|") and f"]({entry['doc']})" in line]
    if not rows:
        return [f"{where}: README.md does not list {entry['doc']}"]
    errors: list[str] = []
    for row in rows:
        if _text(version) and f"`{version}`" not in row:
            errors.append(f"{where}: README.md row for {entry['doc']} does not give version `{version}`")
        words = set(re.findall(r"(?<![\w-])(passed|partial|failed|not-run)(?![\w-])", row))
        if words != {status}:
            errors.append(f"{where}: README.md row for {entry['doc']} must say {status}, as catalog.json does")
    return errors


def check_entry(
    entry: dict, catalog_dir: Path, strict: bool = False, readme: str | None = None
) -> tuple[list[str], list[str]]:
    """Errors and warnings for one catalog entry; `readme` is the catalog README, when it could be read."""
    errors: list[str] = []
    cid = entry.get("id")
    where = f"connector {cid!r}"
    if not (isinstance(cid, str) and ID_RE.match(cid)):
        errors.append(f"{where}: id must be lowercase words joined by single hyphens")
    for key in ("name", "purpose", "doc", "reviewed"):
        if not _text(entry.get(key)):
            errors.append(f"{where}: missing {key}")
    reviewed = _real_date(entry.get("reviewed"))
    if _text(entry.get("reviewed")) and reviewed is None:
        errors.append(f"{where}: reviewed must be a real date (YYYY-MM-DD)")
    elif reviewed is not None and reviewed > _latest_date():
        errors.append(f"{where}: reviewed {reviewed} is in the future")

    source = entry.get("source") if isinstance(entry.get("source"), dict) else {}
    for key in ("repository", "registry", "package", "version", "license"):
        if not _text(source.get(key)):
            errors.append(f"{where}: source.{key} missing")
    if _text(source.get("repository")) and not source["repository"].startswith("https://"):
        errors.append(f"{where}: source.repository must be an https URL")
    if _text(source.get("registry")) and source["registry"] not in REGISTRIES:
        handled = ", ".join(REGISTRIES)
        errors.append(f"{where}: source.registry {source['registry']!r} is not handled yet (only {handled})")
    package = source["package"] if _text(source.get("package")) else ""
    version = source["version"] if _text(source.get("version")) else ""
    if version and not RELEASE_RE.match(version):
        errors.append(f"{where}: source.version {version!r} is not an exact version")
    if not (_text(source.get("integrity")) and INTEGRITY_RE.match(source["integrity"])):
        errors.append(f"{where}: source.integrity must be the registry's sha256/384/512 hash")
    if "commit" in source and not (isinstance(source["commit"], str) and COMMIT_RE.match(source["commit"])):
        errors.append(f"{where}: source.commit (the commit the package was built from) must be 40 hex digits")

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
    if readme is not None:
        errors += _check_readme_row(where, entry, readme, version)
    return errors, warnings


def _read_text(path: Path) -> tuple[str | None, str | None]:
    """The UTF-8 text of `path`, or an error message."""
    try:
        return path.read_bytes().decode("utf-8"), None
    except UnicodeDecodeError as e:
        return None, f"{path.name}: not UTF-8 ({e.reason} at byte {e.start})"
    except OSError as e:
        return None, f"{path.name}: {e}"


def check_catalog(catalog_dir: Path = CATALOG_DIR, strict: bool = False) -> tuple[list[str], list[str]]:
    """Errors and warnings for the whole catalog. With `strict`, an entry not yet checked is an error."""
    raw, problem = _read_text(catalog_dir / "catalog.json")
    if raw is None:
        return [problem or "catalog.json: unreadable"], []
    try:
        data = json.loads(raw)
    except ValueError as e:
        return [f"catalog.json: {e}"], []
    if not isinstance(data, dict):
        return ["catalog.json: the top level must be a JSON object"], []
    errors: list[str] = []
    warnings: list[str] = []
    readme, problem = _read_text(catalog_dir / "README.md")
    if problem:
        errors.append(problem)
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
        e, w = check_entry(entry, catalog_dir, strict, readme)
        errors += e
        warnings += w
    for name, text in (("catalog.json", raw), ("README.md", readme or "")):
        for hit in secrets_in(text):
            errors.append(f"{name} holds what looks like a credential ({hit}...)")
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
