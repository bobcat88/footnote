#!/usr/bin/env python3
"""Deterministic generator and validator for Footnote's Agent Skills catalog.

Generates `skills/catalog.json` from the curated skill folders under `skills/`
and verifies that every skill satisfies the open Agent Skills specification
(agentskills.io), Footnote's strict curation rules, and security/source review
freshness.

Usage:
    python scripts/skills_catalog.py --write
    python scripts/skills_catalog.py --check
    python scripts/skills_catalog.py --json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SKILLS_DIR = ROOT / "skills"
DEFAULT_OUTPUT = DEFAULT_SKILLS_DIR / "catalog.json"

SCHEMA_VERSION = 1
SPECIFICATION_URL = "https://agentskills.io/specification"
REPOSITORY_URL = "https://gitlab.com/johanproust/footnote"
CURATION_POLICY_PATH = "docs/SKILLS-CURATION.md"

# Matches `MAX_SKILLS` in src/skills.rs (LEAN-18 routing benchmark corpus cap).
CORPUS_CAP = 100
SPEC_MAX_NAME_LEN = 64
SPEC_MAX_DESC_LEN = 1024
SPEC_MAX_SKILL_LINES = 500
HOUSE_MAX_SKILL_LINES = 60
MAX_THEME_LEN = 40

NAME_RE = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
THEME_RE = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
FRONTMATTER_RE = re.compile(r"^---\r?\n(.*?)\r?\n---(?:\r?\n|$)", re.S)
FIELD_LINE_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_-]*):(.*)$")
MD_LINK_RE = re.compile(r"\]\(([^)#\s]+)(?:#[^)]*)?\)")
URI_SCHEME_RE = re.compile(r"^([a-zA-Z][a-zA-Z0-9+.-]*):")
ALLOWED_LINK_SCHEMES: frozenset[str] = frozenset({"http", "https", "mailto"})
INLINE_SOURCES_RE = re.compile(r"^##\s+Sources\b", re.M)
FIELD_EVIDENCE_RE = re.compile(r"^##\s+Field\s+evidence\b", re.I | re.M)

# Unicode bidi overrides and zero-width controls that can hide injected instructions.
SUSPICIOUS_UNICODE_RE = re.compile(r"[\u202a-\u202e\u2066-\u2069\u200b-\u200f]")
SECRET_TOKEN_RE = re.compile(
    r"\b(?:ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|sk-[A-Za-z0-9]{24,})\b"
)

ALLOWED_LICENSES: frozenset[str] = frozenset({"MIT", "Apache-2.0"})
ALLOWED_SUBDIRS: frozenset[str] = frozenset({"scripts", "references", "assets"})
VALID_PROOF_STATUSES: frozenset[str] = frozenset(
    {"measured", "field-evidence", "sourced-baseline"}
)
IGNORED_DIR_NAMES: frozenset[str] = frozenset({"node_modules", "__pycache__"})
NON_ENTRYPOINT_SCRIPT_DIRS: frozenset[str] = frozenset(
    {"tests", "fixtures", "examples", "profiles"}
)

# Canonical theme assignment for curated skills (valid Footnote themes: a-z, 0-9, '-', != 'agent').
SKILL_THEMES: dict[str, str] = {
    "analyze-data": "ai-and-data",
    "apple-style-ui": "ui-design",
    "audit-agent-context": "docs-and-process",
    "chain-footnote-calls": "engineering",
    "automate-and-scrape": "ops-and-web",
    "build-ai-features": "ai-and-data",
    "choose-visual-direction": "ui-design",
    "configure-nixos-hyprland": "ops-and-web",
    "debug-and-test": "engineering",
    "draw-architecture-diagrams": "docs-and-process",
    "fix-ci-and-releases": "ops-and-web",
    "hunt-code-optimizations": "engineering",
    "launch-website": "ops-and-web",
    "make-code-faster": "engineering",
    "make-launch-video": "ui-design",
    "make-slides-and-reports": "docs-and-process",
    "manage-databases": "ai-and-data",
    "review-code": "engineering",
    "review-ui-quality": "ui-design",
    "run-benchmarks": "ai-and-data",
    "run-project-governance": "docs-and-process",
    "script-windows": "ops-and-web",
    "ship-desktop-app": "engineering",
    "ship-rust-cli": "engineering",
    "write-a-skill": "docs-and-process",
    "write-modern-css": "ui-design",
    "write-plainly": "docs-and-process",
}


@dataclass(frozen=True)
class ValidationFinding:
    skill: str
    code: str
    message: str


def _parse_yaml_scalar(key: str, raw_value: str) -> tuple[str | None, str | None]:
    """Parse a single-line YAML 1.2 scalar, rejecting unquoted ': ' ambiguity."""
    val = raw_value.strip()
    if not val:
        return "", None
    if val.startswith('"'):
        if len(val) < 2 or not val.endswith('"'):
            return None, f"{key}: unterminated double-quoted YAML scalar"
        try:
            decoded = json.loads(val)
        except json.JSONDecodeError as exc:
            return None, f"{key}: invalid double-quoted YAML string ({exc.msg})"
        if not isinstance(decoded, str):
            return None, f"{key}: expected string scalar"
        return decoded, None
    if val.startswith("'"):
        if len(val) < 2 or not val.endswith("'"):
            return None, f"{key}: unterminated single-quoted YAML scalar"
        return val[1:-1].replace("''", "'"), None
    # YAML 1.2 prohibits ': ' or trailing ':' inside unquoted plain scalars in block mappings.
    if ": " in val or val.endswith(":"):
        return (
            None,
            f"{key}: unquoted scalar contains ': ' (quote the value for strict YAML 1.2 compliance)",
        )
    return val, None


def parse_frontmatter(text: str) -> tuple[dict[str, str] | None, list[str]]:
    """Parse top-of-file YAML frontmatter without external dependencies.

    Returns (mapping_or_none, errors). Supports single-line scalars and YAML
    folded/literal block scalars (`>`, `>-`, `|`, `|-`).
    """
    match = FRONTMATTER_RE.match(text)
    if not match:
        return None, ["missing YAML frontmatter delimited by '---'"]

    block = match.group(1)
    lines = block.splitlines()
    data: dict[str, str] = {}
    errors: list[str] = []
    idx = 0
    while idx < len(lines):
        line = lines[idx]
        if not line.strip() or line.lstrip().startswith("#"):
            idx += 1
            continue
        if line[0] in (" ", "\t"):
            errors.append(f"unexpected indented line in frontmatter: {line.strip()!r}")
            idx += 1
            continue
        m = FIELD_LINE_RE.match(line)
        if not m:
            errors.append(f"invalid frontmatter line: {line!r}")
            idx += 1
            continue
        key, rest = m.group(1), m.group(2)
        stripped = rest.strip()
        if stripped in (">", ">-", "|", "|-"):
            fold = stripped.startswith(">")
            idx += 1
            collected: list[str] = []
            while idx < len(lines) and (lines[idx].startswith((" ", "\t")) or not lines[idx].strip()):
                collected.append(lines[idx].strip())
                idx += 1
            if fold:
                paragraphs: list[str] = []
                cur: list[str] = []
                for chunk in collected:
                    if not chunk:
                        if cur:
                            paragraphs.append(" ".join(cur))
                            cur = []
                    else:
                        cur.append(chunk)
                if cur:
                    paragraphs.append(" ".join(cur))
                data[key] = "\n\n".join(paragraphs)
            else:
                data[key] = "\n".join(collected).strip()
            continue

        parsed_val, err = _parse_yaml_scalar(key, rest)
        if err:
            errors.append(err)
        elif parsed_val is not None:
            data[key] = parsed_val
        idx += 1

    return data, errors


def _find_symlinks(skill_dir: Path) -> list[str]:
    """Return sorted POSIX relative paths of any symlinks inside `skill_dir`."""
    symlinks: list[str] = []

    def _walk(directory: Path) -> None:
        with os.scandir(directory) as it:
            entries = sorted(it, key=lambda e: e.name)
        for entry in entries:
            p = Path(entry.path)
            rel = p.relative_to(skill_dir).as_posix()
            if entry.is_symlink() or entry.is_junction():
                symlinks.append(rel)
                continue
            if entry.is_dir(follow_symlinks=False):
                if entry.name in IGNORED_DIR_NAMES:
                    continue
                _walk(p)

    _walk(skill_dir)
    return symlinks


def list_agent_files(skill_dir: Path) -> list[Path]:
    """Return sorted agent-visible files under `skill_dir`.

    Matches `skill-check.mjs` exclusion rules: skips files or directories whose
    name starts with `_` or `.`, plus `node_modules` and `__pycache__`.
    Never follows or returns symlinks.
    """
    files: list[tuple[str, Path]] = []

    def _walk(directory: Path) -> None:
        with os.scandir(directory) as it:
            entries = sorted(it, key=lambda e: e.name)
        for entry in entries:
            if (
                entry.name in IGNORED_DIR_NAMES
                or entry.name.startswith(".")
                or entry.name.startswith("_")
            ):
                continue
            if entry.is_symlink() or entry.is_junction():
                continue
            p = Path(entry.path)
            if entry.is_dir(follow_symlinks=False):
                _walk(p)
            elif entry.is_file(follow_symlinks=False):
                files.append((p.relative_to(skill_dir).as_posix(), p))

    if not (skill_dir.is_symlink() or skill_dir.is_junction()):
        _walk(skill_dir)
    files.sort(key=lambda pair: pair[0])
    return [pair[1] for pair in files]


def compute_skill_sha256(skill_dir: Path) -> tuple[str, list[str]]:
    """Compute a deterministic SHA-256 content hash across all agent-visible files.

    Uses the exact framing and LF normalization of `skill-check.mjs` so that
    `full_sha256[:16]` equals `skillHash(skill_dir)`.
    """
    hasher = hashlib.sha256()
    rel_paths: list[str] = []
    for path in list_agent_files(skill_dir):
        rel_posix = path.relative_to(skill_dir).as_posix()
        rel_paths.append(rel_posix)
        hasher.update((rel_posix + "\0").encode("utf-8"))
        raw = path.read_bytes()
        try:
            text = raw.decode("utf-8").replace("\r\n", "\n")
            hasher.update((text + "\0").encode("utf-8"))
        except UnicodeDecodeError:
            hasher.update(raw + b"\0")
    return hasher.hexdigest(), rel_paths


def discover_skill_dirs(skills_dir: Path) -> list[Path]:
    """Discover skill folders under `skills_dir`, sorted by folder name."""
    if not skills_dir.is_dir():
        return []
    return sorted(
        (
            entry
            for entry in skills_dir.iterdir()
            if entry.is_dir() and not entry.name.startswith(("_", "."))
        ),
        key=lambda p: p.name,
    )


def _extract_entrypoints(skill_dir: Path, rel_files: list[str]) -> tuple[list[str], list[str], list[str]]:
    scripts: list[str] = []
    references: list[str] = []
    assets: list[str] = []
    for rel in rel_files:
        parts = rel.split("/")
        top = parts[0]
        filename = parts[-1]
        if top == "scripts":
            if any(seg in NON_ENTRYPOINT_SCRIPT_DIRS for seg in parts[1:-1]):
                continue
            if (
                filename.startswith("test_")
                or filename.endswith(".test.mjs")
                or ".template." in filename
            ):
                continue
            scripts.append(rel)
        elif top == "references" and filename.endswith(".md"):
            references.append(rel)
        elif top == "assets":
            assets.append(rel)
    return scripts, references, assets


def _extract_proof_status(sources_fm: dict[str, str], sources_text: str) -> str:
    explicit = sources_fm.get("proof_status", "").strip()
    if explicit:
        return explicit
    if FIELD_EVIDENCE_RE.search(sources_text):
        return "field-evidence"
    return "sourced-baseline"


def build_skill_entry(
    skill_dir: Path,
    *,
    theme_map: dict[str, str] = SKILL_THEMES,
    path_prefix: str = "skills",
) -> tuple[dict[str, Any] | None, list[ValidationFinding]]:
    """Validate one skill folder and build its deterministic catalog entry."""
    folder = skill_dir.name
    findings: list[ValidationFinding] = []

    def fail(code: str, msg: str) -> None:
        findings.append(ValidationFinding(skill=folder, code=code, message=msg))

    if not NAME_RE.match(folder) or len(folder) > SPEC_MAX_NAME_LEN:
        fail("S1-name", "folder name must be lowercase-hyphenated and <= 64 chars")

    if skill_dir.is_symlink() or skill_dir.is_junction():
        fail("SEC-symlink", "skill directory itself must not be a symlink")
        return None, findings

    for rel_link in _find_symlinks(skill_dir):
        fail("SEC-symlink", f"symlink not allowed inside skill directory: {rel_link}")

    skill_md = skill_dir / "SKILL.md"
    if skill_md.is_symlink():
        return None, findings
    if not skill_md.is_file():
        fail("S0-missing", "missing SKILL.md")
        return None, findings

    # Validate top-level subdirectories inside the skill folder.
    for child in sorted(skill_dir.iterdir(), key=lambda p: p.name):
        if child.is_symlink() or child.is_junction():
            continue
        if child.is_dir() and not child.name.startswith(("_", ".")) and child.name not in IGNORED_DIR_NAMES:
            if child.name not in ALLOWED_SUBDIRS:
                fail(
                    "S0-layout",
                    f"unexpected directory '{child.name}/' (Agent Skills spec allows scripts/, references/, assets/)",
                )

    text = skill_md.read_text(encoding="utf-8")
    fm, fm_errors = parse_frontmatter(text)
    for err in fm_errors:
        fail("S1-frontmatter", err)

    fm = fm or {}
    name = fm.get("name", "")
    description = fm.get("description", "")
    license_id = fm.get("license", "")
    version = fm.get("version", "1.0.0").strip() or "1.0.0"

    if name != folder:
        fail("S1-name", f'frontmatter name "{name}" differs from folder "{folder}"')
    if not description:
        fail("S1-description", "missing or empty description")
    else:
        if len(description) > SPEC_MAX_DESC_LEN:
            fail("S1-description", f"description is {len(description)} chars (max {SPEC_MAX_DESC_LEN})")
        if "\n\n" in description:
            fail("S1-description", "description must be a single paragraph for ranking")
    if not license_id:
        fail("S1-license", "missing license in SKILL.md frontmatter")
    elif license_id not in ALLOWED_LICENSES:
        fail("S1-license", f"license '{license_id}' is not in approved list {sorted(ALLOWED_LICENSES)}")

    lines = text.splitlines()
    if len(lines) > SPEC_MAX_SKILL_LINES:
        fail("S2-length", f"SKILL.md is {len(lines)} lines (spec max {SPEC_MAX_SKILL_LINES})")
    if INLINE_SOURCES_RE.search(text):
        fail("S5-sources-inline", "inline '## Sources' section belongs in _sources.md")

    # Theme validation (must satisfy Footnote's src/skills.rs theme rules).
    theme = fm.get("theme", "").strip() or theme_map.get(folder, "")
    if not theme:
        fail("C1-theme", "no theme declared in SKILL.md frontmatter or SKILL_THEMES registry")
    elif theme == "agent":
        fail("C1-theme", "theme 'agent' is reserved for Footnote's agent skill layer")
    elif len(theme) > MAX_THEME_LEN or not THEME_RE.match(theme):
        fail("C1-theme", f"invalid theme '{theme}' (must match a-z, 0-9, '-' and <= {MAX_THEME_LEN} chars)")

    content_sha256, rel_files = compute_skill_sha256(skill_dir)
    short_hash = content_sha256[:16]

    # Link resolution and static security hygiene across all agent-visible files.
    skill_root_resolved = skill_dir.resolve()
    for rel in rel_files:
        file_path = skill_dir / rel
        raw_bytes = file_path.read_bytes()
        try:
            body = raw_bytes.decode("utf-8")
        except UnicodeDecodeError:
            continue
        if SUSPICIOUS_UNICODE_RE.search(body):
            fail("SEC-unicode", f"{rel} contains hidden bidi/zero-width Unicode control characters")
        if SECRET_TOKEN_RE.search(body):
            fail("SEC-secret", f"{rel} matches a credential/token pattern")
        if rel.endswith(".md"):
            for m in MD_LINK_RE.finditer(body):
                target = m.group(1).strip("<>")
                scheme_match = URI_SCHEME_RE.match(target)
                if scheme_match:
                    scheme = scheme_match.group(1).lower()
                    if scheme in ALLOWED_LINK_SCHEMES:
                        continue
                    fail(
                        "SEC-link-scheme",
                        f"{rel} uses disallowed URI scheme '{scheme}:' in link: {target}",
                    )
                    continue
                resolved = (file_path.parent / target).resolve()
                try:
                    resolved.relative_to(skill_root_resolved)
                except ValueError:
                    fail("SEC-link-escape", f"{rel} links outside skill directory: {target}")
                    continue
                if not resolved.exists():
                    fail("S3-link", f"{rel} links to missing target: {target}")

    # Verify _sources.md provenance, freshness hash, and proof status.
    sources_path = skill_dir / "_sources.md"
    reviewed = ""
    source_hash_matches = False
    proof_status = "sourced-baseline"
    if sources_path.is_symlink():
        pass
    elif not sources_path.is_file():
        fail("S4-sources", "missing _sources.md (citations and review stamp)")
    else:
        sources_text = sources_path.read_text(encoding="utf-8")
        sfm, sfm_errors = parse_frontmatter(sources_text)
        for err in sfm_errors:
            fail("S4-sources", f"_sources.md: {err}")
        sfm = sfm or {}
        recorded_hash = sfm.get("skill_hash", "").strip()
        reviewed = sfm.get("reviewed", "").strip()
        if not reviewed or not ISO_DATE_RE.match(reviewed):
            fail("S4-sources", "_sources.md missing valid YYYY-MM-DD 'reviewed' date")
        if not recorded_hash:
            fail("S4-sources", "_sources.md missing 'skill_hash'; run skill-check --stamp after review")
        elif recorded_hash != short_hash:
            fail(
                "S4-stale",
                f"_sources.md skill_hash ({recorded_hash}) differs from content hash ({short_hash}); re-review and --stamp",
            )
        else:
            source_hash_matches = True

        proof_status = _extract_proof_status(sfm, sources_text)
        if proof_status not in VALID_PROOF_STATUSES:
            fail(
                "C2-proof",
                f"invalid proof_status '{proof_status}' (expected one of {sorted(VALID_PROOF_STATUSES)})",
            )

    if findings:
        return None, findings

    scripts, references, assets = _extract_entrypoints(skill_dir, rel_files)
    rel_base = f"{path_prefix}/{folder}" if path_prefix else folder
    entry: dict[str, Any] = {
        "name": name,
        "theme": theme,
        "version": version,
        "license": license_id,
        "description": description,
        "path": rel_base,
        "skill_md": f"{rel_base}/SKILL.md",
        "content_sha256": content_sha256,
        "skill_hash": short_hash,
        "proof_status": proof_status,
        "security_review": {
            "status": "passed",
            "reviewed": reviewed,
            "source_hash_matches": source_hash_matches,
        },
        "skill_md_lines": len(lines),
        "file_count": len(rel_files),
        "has_scripts": bool(scripts),
        "scripts": scripts,
        "has_references": bool(references),
        "references": references,
        "has_assets": bool(assets),
        "assets": assets,
    }
    return entry, findings


def generate_catalog(
    skills_dir: Path = DEFAULT_SKILLS_DIR,
    *,
    theme_map: dict[str, str] = SKILL_THEMES,
    corpus_cap: int = CORPUS_CAP,
) -> tuple[dict[str, Any], list[ValidationFinding]]:
    """Build the full deterministic catalog dict and collect any validation findings."""
    skill_dirs = discover_skill_dirs(skills_dir)
    findings: list[ValidationFinding] = []
    entries: list[dict[str, Any]] = []

    if not skill_dirs:
        findings.append(
            ValidationFinding(skill="<catalog>", code="C0-empty", message=f"no skill folders found in {skills_dir}")
        )
    if len(skill_dirs) > corpus_cap:
        findings.append(
            ValidationFinding(
                skill="<catalog>",
                code="C0-cap",
                message=f"catalog has {len(skill_dirs)} skills, exceeding corpus_cap {corpus_cap}",
            )
        )

    theme_counts: dict[str, int] = {}
    for skill_dir in skill_dirs:
        entry, skill_findings = build_skill_entry(skill_dir, theme_map=theme_map)
        findings.extend(skill_findings)
        if entry is not None:
            entries.append(entry)
            theme_counts[entry["theme"]] = theme_counts.get(entry["theme"], 0) + 1

    entries.sort(key=lambda item: item["name"])
    catalog: dict[str, Any] = {
        "$schema_version": SCHEMA_VERSION,
        "generated_by": "scripts/skills_catalog.py",
        "do_not_edit": "Generated deterministically from skills/*/. Run `python scripts/skills_catalog.py --write` to update.",
        "specification": SPECIFICATION_URL,
        "repository": REPOSITORY_URL,
        "curation_policy": CURATION_POLICY_PATH,
        "corpus_cap": corpus_cap,
        "skill_count": len(entries),
        "themes": dict(sorted(theme_counts.items())),
        "marketplace": {
            "name": "footnote-skills",
            "claude_code_add": "/plugin marketplace add https://gitlab.com/johanproust/footnote.git",
            "codex_skills_dir": "~/.codex/skills",
            "footnote_index_example": "footnote skills index <theme> skills/<skill-name>",
        },
        "skills": entries,
    }
    return catalog, findings


def render_catalog_json(catalog: dict[str, Any]) -> str:
    """Serialize the catalog deterministically with UTF-8, LF endings, and trailing newline."""
    return json.dumps(catalog, indent=2, ensure_ascii=False) + "\n"


def check_catalog(
    skills_dir: Path = DEFAULT_SKILLS_DIR,
    output_path: Path = DEFAULT_OUTPUT,
    *,
    theme_map: dict[str, str] = SKILL_THEMES,
) -> tuple[bool, list[str]]:
    """Validate all skills and verify `output_path` matches generated output byte-for-byte."""
    catalog, findings = generate_catalog(skills_dir, theme_map=theme_map)
    messages: list[str] = [
        f"FAIL {f.code:<16} {f.skill:<26} {f.message}" for f in findings
    ]
    if findings:
        return False, messages

    expected = render_catalog_json(catalog)
    if not output_path.is_file():
        messages.append(
            f"FAIL C3-missing       {output_path.name:<26} catalog file missing; run `python scripts/skills_catalog.py --write`"
        )
        return False, messages

    actual = output_path.read_bytes().decode("utf-8")
    if actual != expected:
        messages.append(
            f"FAIL C3-out-of-date   {output_path.name:<26} catalog differs from generated output; run `python scripts/skills_catalog.py --write`"
        )
        return False, messages

    messages.append(
        f"OK: {catalog['skill_count']} skills validated across {len(catalog['themes'])} themes; {output_path.name} is up to date."
    )
    return True, messages


def write_catalog(
    skills_dir: Path = DEFAULT_SKILLS_DIR,
    output_path: Path = DEFAULT_OUTPUT,
    *,
    theme_map: dict[str, str] = SKILL_THEMES,
) -> tuple[bool, list[str]]:
    """Validate all skills and write deterministic `output_path`."""
    catalog, findings = generate_catalog(skills_dir, theme_map=theme_map)
    if findings:
        return False, [
            f"FAIL {f.code:<16} {f.skill:<26} {f.message}" for f in findings
        ]
    rendered = render_catalog_json(catalog)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_bytes(rendered.encode("utf-8"))
    return True, [
        f"Wrote {output_path} ({catalog['skill_count']} skills across {len(catalog['themes'])} themes)."
    ]


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Generate and validate Footnote's deterministic Agent Skills catalog."
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--check",
        action="store_true",
        help="Validate all skills and verify skills/catalog.json matches generated output.",
    )
    mode.add_argument(
        "--write",
        action="store_true",
        help="Validate all skills and regenerate skills/catalog.json deterministically.",
    )
    mode.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="Validate all skills and print the generated catalog JSON to stdout.",
    )
    parser.add_argument(
        "--skills-dir",
        type=Path,
        default=DEFAULT_SKILLS_DIR,
        help="Path to the skills directory (default: skills/).",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=None,
        help="Catalog output path (default: <skills-dir>/catalog.json).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    skills_dir: Path = args.skills_dir
    output_path: Path = args.output if args.output is not None else (skills_dir / "catalog.json")

    if args.as_json:
        catalog, findings = generate_catalog(skills_dir)
        if findings:
            for f in findings:
                print(f"FAIL {f.code:<16} {f.skill:<26} {f.message}", file=sys.stderr)
            return 1
        print(render_catalog_json(catalog), end="")
        return 0

    if args.write:
        ok, messages = write_catalog(skills_dir, output_path)
    else:
        ok, messages = check_catalog(skills_dir, output_path)

    stream = sys.stdout if ok else sys.stderr
    for line in messages:
        print(line, file=stream)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
