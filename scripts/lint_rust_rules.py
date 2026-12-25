#!/usr/bin/env python3
"""Agent-directing Rust rules that clippy cannot ratchet (#327), by ratchet baseline.

Rules (docs/RUST-RULES.md#lint-ratchet), each counted per file against scripts/lint-baseline.json:
  let-underscore-write   `let _ = <file or stream write>;` drops the error of a write
  undocumented-unsafe    `unsafe { .. }` / `unsafe impl` without a `// SAFETY:` comment
  parser-indexing        `x[i]` / `x[a..b]` in an untrusted-input parser (SCIP, PDF, Office)
  parser-arithmetic      unchecked `+ - * / %` in the same parsers

Text scanner over source with comments and strings masked: fast (no compiler), deterministic, and an
approximation of clippy::let_underscore_must_use, undocumented_unsafe_blocks, indexing_slicing and
arithmetic_side_effects. Test code is exempt from every rule but undocumented-unsafe. Suppress a
site with `// lint-ignore: <rule> - <reason>` on its line or the line above.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

import agent_lint
from agent_lint import Finding

# Untrusted-input parsers: bytes from a file the user did not write.
PARSER_MODULES: frozenset[str] = frozenset(
    {
        "crates/code/src/scip.rs",
        "crates/library/src/pdf.rs",
        "crates/library/src/pdf/precheck.rs",
        "crates/library/src/office/mod.rs",
        "crates/library/src/office/ooxml.rs",
        "crates/library/src/office/sheets.rs",
    }
)

RULES = ["let-underscore-write", "undocumented-unsafe", "parser-indexing", "parser-arithmetic"]

INSTRUCTIONS = {
    "let-underscore-write": (
        "Propagate the write error with `?` and `.with_context(..)`, or handle it (retry, log, return a "
        "status). A truly best-effort write gets `// lint-ignore: let-underscore-write - <why losing it is "
        "safe>`. See docs/RUST-RULES.md#dropped-results-on-writes."
    ),
    "undocumented-unsafe": (
        "Put `// SAFETY: <the invariant that makes this sound>` directly above the `unsafe` block. "
        "See docs/RUST-RULES.md#unsafe-needs-a-safety-comment."
    ),
    "parser-indexing": (
        "Read untrusted bytes with `.get(i)`, `.get(a..b)`, `split_at_checked`, `chunks_exact` or "
        "`first_chunk` and turn `None` into an error. See docs/RUST-RULES.md#untrusted-input-parsers."
    ),
    "parser-arithmetic": (
        "Use `checked_add` / `checked_sub` / `checked_mul` / `checked_div` (turn `None` into an error) or "
        "`saturating_*` where clamping is right. See docs/RUST-RULES.md#untrusted-input-parsers."
    ),
}

_MASK_RE = re.compile(
    r"""
      (?P<line>//[^\n]*)
    | (?P<block>/\*.*?\*/)
    | (?P<raw>(?<![A-Za-z0-9_])(?:b|c)?r(?P<hashes>\#*)".*?"(?P=hashes))
    | (?P<str>(?<![A-Za-z0-9_])(?:b|c)?"(?:[^"\\]|\\.)*")
    | (?P<char>b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])')
    """,
    re.VERBOSE | re.DOTALL,
)


def _blank(match: re.Match[str]) -> str:
    text = match.group(0)
    if match.lastgroup == "char":
        return "'0'"
    if match.lastgroup in ("str", "raw") and len(text) >= 2:
        return '"' + re.sub(r"[^\n]", " ", text[1:-1]) + '"'
    return re.sub(r"[^\n]", " ", text)


def mask(source: str) -> str:
    """Blank comments, strings and char literals; keeps every newline in place."""
    return _MASK_RE.sub(_blank, source)


def _match_brace(masked: str, open_at: int) -> int:
    depth = 0
    for i in range(open_at, len(masked)):
        c = masked[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return i
    return len(masked) - 1


_TEST_ATTR_RE = re.compile(r"#\[\s*(?:cfg\(\s*(?:all\(\s*)?test\b|test\s*\]|tokio::test)")


def test_ranges(masked: str) -> list[tuple[int, int]]:
    """Offsets of `#[cfg(test)]` items and `#[test]` functions."""
    ranges: list[tuple[int, int]] = []
    for m in _TEST_ATTR_RE.finditer(masked):
        brace = masked.find("{", m.end())
        semi = masked.find(";", m.end())
        if brace == -1 or (semi != -1 and semi < brace):
            continue
        ranges.append((m.start(), _match_brace(masked, brace)))
    return ranges


def is_test_file(path: str) -> bool:
    name = path.rsplit("/", 1)[-1]
    parts = path.split("/")[:-1]
    return (
        "tests" in parts
        or "benches" in parts
        or name == "tests.rs"
        or name.endswith("_tests.rs")
        or name.startswith("test_")
    )


def _in_ranges(pos: int, ranges: list[tuple[int, int]]) -> bool:
    return any(a <= pos <= b for a, b in ranges)


def _line_starts(text: str) -> list[int]:
    return [0] + [m.end() for m in re.finditer("\n", text)]


def _line_of(starts: list[int], pos: int) -> int:
    lo, hi = 0, len(starts) - 1
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if starts[mid] <= pos:
            lo = mid
        else:
            hi = mid - 1
    return lo + 1


def _suppressed(lines: list[str], line: int, rule: str) -> bool:
    marker = f"lint-ignore: {rule}"
    return any(marker in lines[i] for i in (line - 1, line - 2) if 0 <= i < len(lines))


_WRITE_RE = re.compile(
    r"\.(?:write|write_all|write_fmt|write_str|write_to|flush|sync_all|sync_data|set_len|persist|"
    r"persist_noclobber|shutdown)\s*\("
    r"|\bfs::(?:write|copy|rename|hard_link|set_permissions)\s*\("
    r"|\b(?:write|writeln)!\s*\("
)
_LET_UNDERSCORE_RE = re.compile(r"\blet\s+_(?![A-Za-z0-9_])\s*(?::[^=;{]*)?=(?!=)")


def _statement_end(masked: str, start: int) -> int:
    depth = 0
    for i in range(start, len(masked)):
        c = masked[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth < 0:
                return i
        elif c == ";" and depth == 0:
            return i
    return len(masked)


def scan_let_underscore(
    path: str, masked: str, lines: list[str], tests: list[tuple[int, int]]
) -> list[Finding]:
    out: list[Finding] = []
    starts = _line_starts(masked)
    for m in _LET_UNDERSCORE_RE.finditer(masked):
        if _in_ranges(m.start(), tests):
            continue
        if not _WRITE_RE.search(masked[m.end() : _statement_end(masked, m.end())]):
            continue
        line = _line_of(starts, m.start())
        if _suppressed(lines, line, "let-underscore-write"):
            continue
        out.append(
            Finding("let-underscore-write", path, line, "`let _ =` drops the error of a file or stream write")
        )
    return out


_UNSAFE_RE = re.compile(r"\bunsafe\s*(?:\{|impl\b)")


def _has_safety_comment(lines: list[str], line: int) -> bool:
    if "SAFETY:" in lines[line - 1]:
        return True
    if line < len(lines) and "SAFETY:" in lines[line]:
        return True  # first line inside the block
    i = line - 2
    while i >= 0:
        text = lines[i].strip()
        if text.startswith(("//", "/*", "*", "#[", "#![")):
            if "SAFETY:" in text:
                return True
            i -= 1
            continue
        if text == "" or text.endswith((";", "{", "}", ",")):
            return False
        i -= 1  # the statement continues on this line (`let x =` / `foo(`)
    return False


def scan_unsafe(path: str, masked: str, lines: list[str]) -> list[Finding]:
    out: list[Finding] = []
    starts = _line_starts(masked)
    for m in _UNSAFE_RE.finditer(masked):
        line = _line_of(starts, m.start())
        if _has_safety_comment(lines, line) or _suppressed(lines, line, "undocumented-unsafe"):
            continue
        out.append(Finding("undocumented-unsafe", path, line, "`unsafe` without a `// SAFETY:` comment"))
    return out


_INDEX_RE = re.compile(r"[A-Za-z0-9_)\]]\[")
_OP_RE = re.compile(r"->|=>|\+=|-=|\*=|/=|%=|[-+*/%]")
_KEYWORDS = frozenset("return break continue in if while match else as mut ref let for loop move await yield".split())
_NUM_RE = re.compile(
    r"^(?:0[xXbBoO])?[0-9][0-9_]*(?:\.[0-9_]+)?(?:[eE][+-]?[0-9]+)?(?:[iu](?:8|16|32|64|128|size)|f32|f64)?$"
)
_ZERO_RE = re.compile(r"^0[0_]*(?:\.0+)?(?:[iu](?:8|16|32|64|128|size)|f32|f64)?$")
_CAMEL_RE = re.compile(r"^[A-Z][A-Za-z0-9]*[a-z][A-Za-z0-9]*$")


def _is_nonzero_literal(token: str) -> bool:
    return bool(_NUM_RE.match(token)) and not _ZERO_RE.match(token)


def scan_parser(path: str, masked: str, lines: list[str], tests: list[tuple[int, int]]) -> list[Finding]:
    out: list[Finding] = []
    starts = _line_starts(masked)
    for m in _INDEX_RE.finditer(masked):
        pos = m.end() - 1
        if _in_ranges(pos, tests):
            continue
        line = _line_of(starts, pos)
        if masked[starts[line - 1] :].lstrip().startswith("#"):
            continue  # attribute
        if _suppressed(lines, line, "parser-indexing"):
            continue
        out.append(Finding("parser-indexing", path, line, "unchecked index or slice of untrusted input"))
    for m in _OP_RE.finditer(masked):
        op = m.group(0)
        if op in ("->", "=>"):
            continue
        pos = m.start()
        if _in_ranges(pos, tests):
            continue
        before = masked[max(0, pos - 80) : pos].rstrip()
        after = masked[m.end() : m.end() + 80].lstrip()
        prev = re.search(r"([A-Za-z0-9_.]+|[)\]])$", before)
        if not prev or prev.group(1) in _KEYWORDS:
            continue  # unary minus, deref, pointer type
        left = prev.group(1)
        nxt = re.match(r"&?\s*([A-Za-z0-9_.:']+|\()", after)
        right = nxt.group(1) if nxt else ""
        if op[0] == "+" and (after.startswith(("'", "?")) or _CAMEL_RE.match(right.split("::")[0])):
            continue  # trait bound: `Send + Sync`, `dyn A + 'a`
        if op == "+=" and after.startswith(('"', "&")):
            continue  # String append
        if _NUM_RE.match(left) and _NUM_RE.match(right):
            continue  # constant expression
        if op[0] in "/%" and _is_nonzero_literal(right):
            continue  # a non-zero literal divisor cannot panic
        line = _line_of(starts, pos)
        if _suppressed(lines, line, "parser-arithmetic"):
            continue
        out.append(Finding("parser-arithmetic", path, line, f"unchecked `{op}` on untrusted input"))
    return out


_SKIP_PATH_PARTS = ("libsqlite3-sys-patch/", "bindgen_")


def rust_files(files: list[str]) -> list[str]:
    return sorted(
        f
        for f in files
        if f.endswith(".rs")
        and not any(part in f for part in _SKIP_PATH_PARTS)
        and f.startswith(("src/", "crates/", "apps/launcher/src-tauri/src/"))
    )


_UNSAFE_CANDIDATE_RE = re.compile(r"\bunsafe\s*(?:\{|impl\b)")


def _may_match(path: str, source: str) -> bool:
    """Cheap raw-text filter so only files that could hold a finding pay for the mask."""
    if path in PARSER_MODULES or _UNSAFE_CANDIDATE_RE.search(source):
        return True
    for m in _LET_UNDERSCORE_RE.finditer(source):
        end = source.find(";", m.end())
        if _WRITE_RE.search(source, m.end(), len(source) if end == -1 else end):
            return True
    return False


def scan_source(path: str, source: str) -> list[Finding]:
    if not _may_match(path, source):
        return []
    masked = mask(source)
    lines = source.split("\n")
    found = scan_unsafe(path, masked, lines)
    if is_test_file(path):
        return found
    tests = test_ranges(masked)
    found += scan_let_underscore(path, masked, lines, tests)
    if path in PARSER_MODULES:
        found += scan_parser(path, masked, lines, tests)
    return found


def scan_repo(files: list[str] | None = None, root: Path = agent_lint.ROOT) -> tuple[list[Finding], int]:
    selected = rust_files(files if files is not None else agent_lint.git_ls_files(root))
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
        "rust-rules", RULES, findings, INSTRUCTIONS, f"ok ({checked} files)", args.update_baseline
    )


if __name__ == "__main__":
    sys.exit(main())
