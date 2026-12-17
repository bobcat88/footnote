#!/usr/bin/env python3
"""Third-party notices: every dependency that ships in Footnote's binaries, with its licence.

Reads `cargo metadata` for the engine, crates/gguf-runtime, crates/lang-cpp, and apps/launcher/src-tauri (normal and build dependencies only, all features, so the
list covers every build we ship), and the launcher's production npm packages from its package-lock.json. Writes
THIRD-PARTY-NOTICES.md; `--check` instead fails when the file is out of date or a licence is not on the allowlist below.

Allowlist: licences that allow commercial use and redistribution in a closed product (Footnote Enterprise builds on this
engine). A dependency whose licence offers a choice ("MIT OR LGPL") passes when one option is allowed.
"""
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / "THIRD-PARTY-NOTICES.md"
ALLOWED = {
    "MIT", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "zlib-acknowledgement", "0BSD", "Unlicense",
    "CC0-1.0", "BSL-1.0", "Unicode-3.0", "Unicode-DFS-2016", "MPL-2.0", "CDLA-Permissive-2.0", "OFL-1.1",
    "Apache-2.0 WITH LLVM-exception", "blessing", "WTFPL",
    # File-level copyleft like MPL-2.0; elkjs (the launcher's map layout) ships unmodified. Allowed 22 Nov 2026.
    "EPL-2.0",
}


_TOKEN_RE = re.compile(r"\s*(\(|\)|AND|OR|WITH|[A-Za-z0-9.+-]+)\s*")


def _tokenize_spdx(expr: str) -> list[str] | None:
    tokens: list[str] = []
    pos = 0
    while pos < len(expr):
        m = _TOKEN_RE.match(expr, pos)
        if not m:
            return None
        tokens.append(m.group(1))
        pos = m.end()
    return tokens


def allowed(expr):
    """True when the SPDX expression can be satisfied with allowed licences (old `/` means OR)."""
    if not expr or not isinstance(expr, str):
        return False
    normalized = expr.replace("/", " OR ").strip()
    if not normalized:
        return False
    tokens = _tokenize_spdx(normalized)
    if not tokens:
        return False

    idx = 0

    def parse_or() -> bool:
        val = parse_and()
        while idx < len(tokens) and tokens[idx] == "OR":
            nonlocal_adv()
            rhs = parse_and()
            val = val or rhs
        return val

    def nonlocal_adv() -> str:
        nonlocal idx
        tok = tokens[idx]
        idx += 1
        return tok

    def parse_and() -> bool:
        val = parse_primary()
        while idx < len(tokens) and tokens[idx] == "AND":
            nonlocal_adv()
            rhs = parse_primary()
            val = val and rhs
        return val

    def parse_primary() -> bool:
        if idx >= len(tokens):
            raise ValueError("unexpected end of SPDX expression")
        tok = nonlocal_adv()
        if tok == "(":
            val = parse_or()
            if idx >= len(tokens) or tokens[idx] != ")":
                raise ValueError("unclosed parenthesis")
            nonlocal_adv()
            return val
        if tok in (")", "AND", "OR", "WITH"):
            raise ValueError(f"unexpected token {tok!r}")
        if idx < len(tokens) and tokens[idx] == "WITH":
            nonlocal_adv()
            if idx >= len(tokens) or tokens[idx] in ("(", ")", "AND", "OR", "WITH"):
                raise ValueError("missing exception after WITH")
            exc = nonlocal_adv()
            return f"{tok} WITH {exc}" in ALLOWED
        return tok in ALLOWED

    try:
        result = parse_or()
    except ValueError:
        return False
    return result and idx == len(tokens)


def cargo(manifest):
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--all-features", "--manifest-path", str(manifest)],
        check=True, capture_output=True, text=True, encoding="utf-8").stdout)
    pkgs = {p["id"]: p for p in meta["packages"]}
    ours = set(meta["workspace_members"])
    deps = {n["id"]: n["deps"] for n in meta["resolve"]["nodes"]}
    seen, todo = set(), list(ours)
    while todo:
        for d in deps[todo.pop()]:
            # Shipped: normal or build dependencies (dev-dependencies only build the tests).
            if any(k["kind"] in (None, "build") for k in d["dep_kinds"]) and d["pkg"] not in seen:
                seen.add(d["pkg"])
                todo.append(d["pkg"])
    out = []
    for pid in seen - ours:
        p = pkgs[pid]
        out.append((p["name"], p["version"], p["license"] or "", p.get("repository") or ""))
    return out


def npm(lock):
    data = json.loads(lock.read_text(encoding="utf-8"))
    out = []
    for path, p in data["packages"].items():
        if path and not p.get("dev") and not p.get("optional"):
            name = path.split("node_modules/")[-1]
            out.append((name, p["version"], p.get("license", ""), ""))
    return out


def main():
    rust = sorted(
        set(cargo(ROOT / "Cargo.toml"))
        | set(cargo(ROOT / "crates/gguf-runtime/Cargo.toml"))
        | set(cargo(ROOT / "crates/lang-cpp/Cargo.toml"))
        | set(cargo(ROOT / "apps/launcher/src-tauri/Cargo.toml"))
    )
    web = sorted(npm(ROOT / "apps/launcher/package-lock.json"))
    bad = [r for r in rust + web if not allowed(r[2])]
    lines = [
        "# Third-party notices",
        "",
        "Every third-party package compiled into Footnote's engine and launcher, with its licence. Generated by",
        "`python scripts/third_party.py`; CI runs it with `--check`. Licence texts are in each package's source distribution.",
        "",
        f"## Rust crates ({len(rust)})",
        "",
        "| Crate | Version | Licence | Source |",
        "|---|---|---|---|",
        *[f"| {n} | {v} | {lic} | {src} |" for n, v, lic, src in rust],
        "",
        f"## Launcher web packages ({len(web)})",
        "",
        "| Package | Version | Licence |",
        "|---|---|---|",
        *[f"| {n} | {v} | {lic} |" for n, v, lic, _ in web],
        "",
    ]
    text = "\n".join(lines)
    if "--check" in sys.argv:
        stale = not OUT.exists() or OUT.read_text(encoding="utf-8") != text
        for n, v, lic, _ in bad:
            print(f"not allowed: {n} {v} ({lic or 'no licence field'})")
        if stale:
            print("THIRD-PARTY-NOTICES.md is out of date: run python scripts/third_party.py")
        sys.exit(1 if bad or stale else 0)
    OUT.write_text(text, encoding="utf-8", newline="\n")
    print(f"{len(rust)} crates, {len(web)} web packages, {len(bad)} not allowed")
    for n, v, lic, _ in bad:
        print(f"not allowed: {n} {v} ({lic or 'no licence field'})")


if __name__ == "__main__":
    assert allowed("MIT OR Apache-2.0") and allowed("(MIT OR Apache-2.0) AND Unicode-3.0")
    assert allowed("MIT OR Apache-2.0 OR LGPL-2.1-or-later") and not allowed("LGPL-2.1-or-later")
    assert not allowed("GPL-3.0 AND MIT") and allowed("Apache-2.0 WITH LLVM-exception") and not allowed("")
    assert allowed("MIT AND BSD-3-Clause AND blessing AND WTFPL")
    main()
