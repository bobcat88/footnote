#!/usr/bin/env python3
"""Dependency, duplicate-version, proc-macro, license, and callsite auditor for Footnote."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
from collections import Counter, defaultdict
from pathlib import Path


EXCLUDED_PARTS = {"target", ".git", ".venv", "node_modules", "dist", "artifacts", "libsqlite3-sys-patch"}

PERMISSIVE_TOKENS = {
    "MIT", "MIT-0", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib",
    "Unicode-3.0", "Unlicense", "0BSD", "CC0-1.0", "CDLA-Permissive-2.0",
    "zlib-acknowledgement", "Apache-2.0 WITH LLVM-exception",
}

PROMOTABLE_IN_TREE = [
    "memchr", "aho-corasick", "rustc-hash", "foldhash", "smallvec", "compact_str", "zlib-rs", "parking_lot"
]


def is_permissive_expr(expr: str) -> bool:
    if not expr or expr == "UNKNOWN":
        return False
    # Disjunctive license (OR or /): permissive if any branch is strictly composed of permissive tokens.
    branches = re.split(r"\s+OR\s+|\s*/\s*", expr)
    for br in branches:
        terms = [t.strip("() ") for t in re.split(r"\s+AND\s+", br)]
        if terms and all(t in PERMISSIVE_TOKENS for t in terms):
            return True
    return False


def run_cargo_metadata(manifest_path: Path) -> dict:
    cmd = ["cargo", "metadata", "--locked", "--format-version", "1", "--manifest-path", str(manifest_path)]
    res = subprocess.run(cmd, capture_output=True, text=True, check=True)
    return json.loads(res.stdout)


def analyze_metadata(meta: dict, root: Path | None = None) -> dict:
    packages = {p["id"]: p for p in meta.get("packages", [])}
    ws_ids = set(meta.get("workspace_members", []))
    resolve = meta.get("resolve") or {}
    nodes = {n["id"]: n for n in resolve.get("nodes", [])}

    # Build reverse parent map and feature map from resolve graph (non-dev edges preferred, track all)
    parents: dict[str, set[str]] = defaultdict(set)
    pkg_names: dict[str, list[str]] = defaultdict(list)
    proc_macros: list[str] = []
    build_scripts: list[str] = []
    licenses: Counter[str] = Counter()
    non_permissive_ids: list[str] = []
    promotable_present: dict[str, tuple[str, str]] = {}

    for pid, pkg in packages.items():
        if pid in ws_ids:
            continue
        pkg_names[pkg["name"]].append(f"{pkg['version']} ({pid})")
        lic = pkg.get("license") or "UNKNOWN"
        licenses[lic] += 1
        if not is_permissive_expr(lic):
            non_permissive_ids.append(pid)
        if pkg["name"] in PROMOTABLE_IN_TREE:
            promotable_present[pkg["name"]] = (pkg["version"], lic)
        kinds = {k for t in pkg.get("targets", []) for k in t.get("kind", [])}
        if "proc-macro" in kinds:
            proc_macros.append(f"{pkg['name']} {pkg['version']}")
        if "custom-build" in kinds:
            build_scripts.append(f"{pkg['name']} {pkg['version']}")

    for nid, node in nodes.items():
        pname = packages[nid]["name"] if nid in packages else nid
        for dep in node.get("deps", []):
            dep_id = dep["pkg"]
            dep_kinds = {dk.get("kind") for dk in dep.get("dep_kinds", [])}
            # Include normal & build edges (exclude pure dev-only when tagging parents)
            if None in dep_kinds or "build" in dep_kinds or not dep_kinds:
                parents[dep_id].add(pname)

    non_permissive = [
        {
            "name": packages[pid]["name"],
            "version": packages[pid]["version"],
            "license": packages[pid].get("license") or "UNKNOWN",
            "parents": sorted(parents.get(pid, set()))[:8],
        }
        for pid in sorted(non_permissive_ids, key=lambda x: packages[x]["name"])
    ]

    duplicates: list[dict] = []
    for name, entries in sorted(pkg_names.items()):
        versions = sorted({e.split(" ", 1)[0] for e in entries})
        if len(versions) > 1:
            detail = []
            for pid, pkg in packages.items():
                if pkg["name"] == name and pid not in ws_ids:
                    detail.append({"version": pkg["version"], "parents": sorted(parents.get(pid, set()))[:8]})
            duplicates.append({"name": name, "versions": versions, "detail": detail})

    # Workspace direct deps & feature lists + production callsite counts
    ws_deps: list[dict] = []
    callsite_counts: Counter[str] = Counter()
    if root is not None:
        callsite_counts = count_prod_callsites(root, {d["name"].replace("-", "_") for pid in ws_ids for d in packages[pid].get("dependencies", [])})

    for pid in sorted(ws_ids):
        pkg = packages[pid]
        node = nodes.get(pid, {})
        enabled = set(node.get("features", []))
        for dep in pkg.get("dependencies", []):
            if dep.get("kind") not in (None, "normal"):
                continue
            dname = dep["name"]
            ident = dname.replace("-", "_")
            ws_deps.append(
                {
                    "crate": pkg["name"],
                    "dep": dname,
                    "req": dep.get("req", "*"),
                    "optional": dep.get("optional", False),
                    "default_features": dep.get("uses_default_features", True),
                    "features": dep.get("features", []),
                    "prod_refs": callsite_counts.get(ident, 0),
                }
            )
        ws_deps_enabled = sorted(enabled)
        _ = ws_deps_enabled

    return {
        "total_resolved_packages": len(packages),
        "external_packages": len(packages) - len(ws_ids),
        "unique_external_names": len(pkg_names),
        "duplicate_count": len(duplicates),
        "duplicates": duplicates,
        "proc_macros": sorted(set(proc_macros)),
        "build_scripts_count": len(set(build_scripts)),
        "licenses": dict(licenses.most_common()),
        "non_permissive": non_permissive,
        "promotable_in_tree": sorted((k, v[0], v[1]) for k, v in promotable_present.items()),
        "low_use_deps": [d for d in ws_deps if root is not None and d["prod_refs"] <= 2 and not d["crate"].startswith("footnote-")],
        "workspace_deps": ws_deps,
    }


def count_prod_callsites(root: Path, idents: set[str]) -> Counter[str]:
    counts: Counter[str] = Counter()
    if not idents:
        return counts
    pat = re.compile(r"\b(" + "|".join(re.escape(i) for i in sorted(idents)) + r")(?:::|\b)")
    for base in [root / "src", root / "crates", root / "apps" / "launcher" / "src-tauri" / "src"]:
        if not base.exists():
            continue
        for p in base.rglob("*.rs"):
            if any(part in EXCLUDED_PARTS or part in {"tests", "examples", "benches"} for part in p.parts):
                continue
            if p.name.endswith("_tests.rs"):
                continue
            text = p.read_text(encoding="utf-8", errors="replace")
            # Strip #[cfg(test)] tail conservatively when counting approximate refs
            head = text.split("#[cfg(test)]", 1)[0]
            for m in pat.finditer(head):
                counts[m.group(1)] += 1
    return counts


def check_workspace_profiles_and_locks(root: Path) -> list[str]:
    warnings: list[str] = []
    for toml in sorted(root.rglob("Cargo.toml")):
        if any(part in EXCLUDED_PARTS or part == "libsqlite3-sys-patch" for part in toml.parts):
            continue
        if toml == root / "Cargo.toml":
            continue
        text = toml.read_text(encoding="utf-8", errors="replace")
        if "[workspace]" in text and "[profile.release]" not in text:
            rel = toml.relative_to(root).as_posix()
            warnings.append(f"Standalone `[workspace]` in `{rel}` lacks `[profile.release]` (missing `opt-level`/`lto`/`strip`).")
    for req in sorted(root.glob("requirements*.lock")):
        text = req.read_text(encoding="utf-8", errors="replace")
        if re.search(r"(?m)^opencv-python==", text):
            warnings.append(f"`{req.name}` pins full GUI `opencv-python` instead of `opencv-python-headless`.")
    return warnings


def render_markdown(engine: dict, launcher: dict | None = None, repo_warnings: list[str] | None = None) -> str:
    lines = [
        "# Footnote Dependency & Build Graph Audit",
        "",
        f"- **Resolved packages (`Cargo.toml`):** {engine['total_resolved_packages']} ({engine['external_packages']} external across {engine['unique_external_names']} unique names)",
        f"- **Duplicate crate names:** {engine['duplicate_count']}",
        f"- **Proc-macro crates:** {len(engine['proc_macros'])} | **Build scripts:** {engine['build_scripts_count']}",
        "",
        "## License Breakdown",
        "| License | Count |",
        "|---|---:|",
    ]
    for lic, cnt in engine["licenses"].items():
        lines.append(f"| `{lic}` | {cnt} |")

    if engine.get("non_permissive"):
        lines.extend(["", "## Non-Permissive / Weak-Copyleft License Chains"])
        for np in engine["non_permissive"]:
            lines.append(f"- **`{np['name']} {np['version']}`** (`{np['license']}`) <- {', '.join(np['parents']) or '(root)'}")

    if engine.get("promotable_in_tree"):
        lines.extend(["", "## Already-in-Tree Promotable Performance Crates (0 New Bloat)"])
        for name, ver, lic in engine["promotable_in_tree"]:
            lines.append(f"- `{name} {ver}` (`{lic}`)")

    if repo_warnings:
        lines.extend(["", "## Profile & Lockfile Alerts"])
        for w in repo_warnings:
            lines.append(f"- {w}")

    lines.extend(["", "## Duplicate Crate Versions"])
    for dup in engine["duplicates"]:
        lines.append(f"- **`{dup['name']}`** ({', '.join(dup['versions'])})")
        for d in dup["detail"]:
            lines.append(f"  - `{d['version']}` <- {', '.join(d['parents']) or '(root/platform)'}")

    lines.extend(["", "## Proc-Macro Crates", ", ".join(f"`{m}`" for m in engine["proc_macros"])])

    lines.extend(
        [
            "",
            "## Direct Workspace Dependencies",
            "| Workspace Crate | Dependency | Optional | Default Feats | Features | Approx Prod Refs |",
            "|---|---|---:|---:|---|---:|",
        ]
    )
    for d in engine["workspace_deps"]:
        feats = ", ".join(d["features"]) if d["features"] else "—"
        lines.append(
            f"| `{d['crate']}` | `{d['dep']}` | {'yes' if d['optional'] else 'no'} | {'yes' if d['default_features'] else 'no'} | `{feats}` | {d['prod_refs']} |"
        )

    if launcher is not None:
        lines.extend(
            [
                "",
                "## Launcher Workspace (`apps/launcher/src-tauri`)",
                f"- **Resolved packages:** {launcher['total_resolved_packages']} ({launcher['duplicate_count']} duplicates, {len(launcher['proc_macros'])} proc-macros)",
            ]
        )
        for dup in launcher["duplicates"]:
            lines.append(f"- **`{dup['name']}`**: {', '.join(dup['versions'])}")

    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="Audit Footnote Cargo dependencies, duplicates, and licenses.")
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument("--out", help="Output Markdown path")
    args = parser.parse_args()

    root = Path(args.root).resolve()
    engine_meta = run_cargo_metadata(root / "Cargo.toml")
    engine_report = analyze_metadata(engine_meta, root=root)

    launcher_toml = root / "apps" / "launcher" / "src-tauri" / "Cargo.toml"
    launcher_report = None
    if launcher_toml.exists():
        try:
            launcher_meta = run_cargo_metadata(launcher_toml)
            launcher_report = analyze_metadata(launcher_meta, root=None)
        except subprocess.CalledProcessError:
            launcher_report = None

    repo_warnings = check_workspace_profiles_and_locks(root)
    md = render_markdown(engine_report, launcher_report, repo_warnings=repo_warnings)
    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(md, encoding="utf-8")
    else:
        print(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
