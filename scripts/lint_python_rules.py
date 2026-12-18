#!/usr/bin/env python3
"""Agent-directing Python rules for the repository's scripts (#327), by ratchet baseline.

Rules (docs/RUST-RULES.md#python-scripts), each counted per file against scripts/lint-baseline.json:
  py-blind-except   `except:` or `except Exception/BaseException:` that does not re-raise
  py-shell-true     `shell=True`, `os.system(..)`, `os.popen(..)`
  py-network-timeout  `urlopen`, `urlretrieve`, `HTTP(S)Connection`, `create_connection` or `requests.*`
                    without a timeout

Python `ast` only, no dependencies. Suppress a site with `# lint-ignore: <rule> - <reason>` on its line
or the line above.
"""

from __future__ import annotations

import ast
import re
import sys
from pathlib import Path

import agent_lint
from agent_lint import Finding

RULES = ["py-blind-except", "py-shell-true", "py-network-timeout"]

INSTRUCTIONS = {
    "py-blind-except": (
        "Catch the specific exceptions you expect (`except (OSError, ValueError) as err:`) and say what you do "
        "with them; a blind catch that re-raises is fine. See docs/RUST-RULES.md#python-scripts."
    ),
    "py-shell-true": (
        "Pass an argument list to `subprocess.run([...], check=True, timeout=..)` instead of a shell string; "
        "use `shlex.split` for a fixed command line. See docs/RUST-RULES.md#python-scripts."
    ),
    "py-network-timeout": (
        "Pass `timeout=<seconds>` to every network call so a dead host cannot hang the gate. "
        "See docs/RUST-RULES.md#python-scripts."
    ),
}

# Name of the call (last attribute) -> index of the positional argument that is the timeout, or None.
NETWORK_CALLS: dict[str, int | None] = {
    "urlopen": 2,
    "urlretrieve": None,  # has no timeout parameter: use urlopen(..., timeout=) and write the bytes
    "HTTPConnection": 2,
    "HTTPSConnection": 2,
    "create_connection": 1,
}
REQUESTS_METHODS = frozenset({"get", "post", "put", "patch", "delete", "head", "options", "request"})
BLIND = frozenset({"Exception", "BaseException"})


def _call_name(node: ast.Call) -> tuple[str, str]:
    """(dotted prefix, last name) of a call target."""
    func = node.func
    if isinstance(func, ast.Name):
        return "", func.id
    if isinstance(func, ast.Attribute):
        parts: list[str] = []
        base: ast.expr = func.value
        while isinstance(base, ast.Attribute):
            parts.append(base.attr)
            base = base.value
        if isinstance(base, ast.Name):
            parts.append(base.id)
        return ".".join(reversed(parts)), func.attr
    return "", ""


def _suppressed(lines: list[str], line: int, rule: str) -> bool:
    pattern = re.compile(rf"#.*\blint-ignore:\s*{re.escape(rule)}\s*-\s*\S")
    return any(pattern.search(lines[i]) for i in (line - 1, line - 2) if 0 <= i < len(lines))


def _handler_is_blind(handler: ast.ExceptHandler) -> bool:
    if handler.type is None:
        return True
    names: list[ast.expr] = list(handler.type.elts) if isinstance(handler.type, ast.Tuple) else [handler.type]
    return any(isinstance(n, ast.Name) and n.id in BLIND for n in names)


def _reraises(handler: ast.ExceptHandler) -> bool:
    return any(isinstance(stmt, ast.Raise) for stmt in handler.body)


def _has_timeout(node: ast.Call, positional: int | None) -> bool:
    for kw in node.keywords:
        if kw.arg is None:  # **kwargs may carry it
            return True
        if kw.arg == "timeout":
            return not (isinstance(kw.value, ast.Constant) and kw.value.value is None)
    if any(isinstance(a, ast.Starred) for a in node.args):
        return True
    if positional is not None and len(node.args) > positional:
        arg = node.args[positional]
        return not (isinstance(arg, ast.Constant) and arg.value is None)
    return False


def scan_source(path: str, source: str) -> list[Finding]:
    try:
        tree = ast.parse(source, filename=path)
    except SyntaxError:
        return []  # the AST check in check.sh reports it
    lines = source.split("\n")
    out: list[Finding] = []

    def add(rule: str, line: int, message: str) -> None:
        if not _suppressed(lines, line, rule):
            out.append(Finding(rule, path, line, message))

    for node in ast.walk(tree):
        if isinstance(node, ast.ExceptHandler) and _handler_is_blind(node) and not _reraises(node):
            what = "bare `except:`" if node.type is None else "blind `except Exception`"
            add("py-blind-except", node.lineno, f"{what} swallows every error")
        elif isinstance(node, ast.Call):
            prefix, name = _call_name(node)
            for kw in node.keywords:
                if kw.arg == "shell" and isinstance(kw.value, ast.Constant) and bool(kw.value.value):
                    add("py-shell-true", node.lineno, "`shell=True` runs a string through the shell")
            if prefix == "os" and name in ("system", "popen"):
                add("py-shell-true", node.lineno, f"`os.{name}` runs a string through the shell")
            if name in NETWORK_CALLS and not _has_timeout(node, NETWORK_CALLS[name]):
                add("py-network-timeout", node.lineno, f"`{name}` without a timeout")
            elif prefix == "requests" and name in REQUESTS_METHODS and not _has_timeout(node, None):
                add("py-network-timeout", node.lineno, f"`requests.{name}` without a timeout")
    return out


def python_files(files: list[str]) -> list[str]:
    return sorted(f for f in files if f.endswith(".py"))


def scan_repo(files: list[str] | None = None, root: Path = agent_lint.ROOT) -> tuple[list[Finding], int]:
    selected = python_files(files if files is not None else agent_lint.git_ls_files(root))
    findings: list[Finding] = []
    for rel in selected:
        try:
            source = (root / rel).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        findings.extend(scan_source(rel, source))
    return findings, len(selected)


def main(argv: list[str] | None = None) -> int:
    args = agent_lint.ratchet_args(argv, (__doc__ or "").splitlines()[0])
    findings, checked = scan_repo()
    return agent_lint.run_ratchet_rules(
        "python-rules", RULES, findings, INSTRUCTIONS, f"ok ({checked} files)", args.update_baseline
    )


if __name__ == "__main__":
    sys.exit(main())
