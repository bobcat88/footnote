#!/usr/bin/env python3
"""Format GitLab release notes so the Windows installer leads both prose and the Download table.

Given cargo-dist release notes, this script idempotently:
1. Prepends the ``## Windows: download the installer`` section guarded by ``<!-- windows-installer -->``.
2. Inserts the Windows installer as the first data row in the ``## Download footnote ...`` table
   and relabels ``footnote-x86_64-pc-windows-msvc.zip`` from ``x64 Windows`` to
   ``x64 Windows (CLI zip)``.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

MARKER = "<!-- windows-installer -->"
DOWNLOAD_HEADING_RE = re.compile(r"^##\s+Download\s+footnote\b", re.IGNORECASE)
TABLE_SEP_RE = re.compile(r"^\|(?:\s*:?-+:?\s*\|)+\s*$")
ZIP_ARCHIVE = "footnote-x86_64-pc-windows-msvc.zip"
ZIP_PLATFORM_RE = re.compile(r"\|\s*x64 Windows\s*\|")


def _build_lead_block(base_url: str, setup_name: str, setup_bytes: int) -> str:
    mb = round(setup_bytes / (1024 * 1024))
    return "\n".join(
        [
            "## Windows: download the installer",
            "",
            (
                f"**[{setup_name}]({base_url}/{setup_name})** ({mb} MB, "
                f"[SHA-256]({base_url}/{setup_name}.sha256)): the engine and the tray launcher "
                "in one step, for your user, with no administrator rights. From 0.2.0 on, "
                "Footnote then updates itself from the launcher."
            ),
            "",
            MARKER,
            "",
        ]
    )


def _rewrite_download_table(text: str, base_url: str, setup_name: str) -> str:
    lines = text.splitlines(keepends=True)
    in_download = False
    table_start = -1
    sep_idx = -1
    table_end = -1

    for idx, raw_line in enumerate(lines):
        stripped = raw_line.rstrip("\r\n")
        if not in_download:
            if DOWNLOAD_HEADING_RE.match(stripped):
                in_download = True
            continue

        if stripped.startswith("## "):
            break

        if table_start == -1:
            if stripped.startswith("|"):
                table_start = idx
        elif sep_idx == -1:
            if TABLE_SEP_RE.match(stripped):
                sep_idx = idx
                table_end = idx + 1
            elif not stripped.startswith("|"):
                table_start = -1
        else:
            if stripped.startswith("|"):
                table_end = idx + 1
            else:
                break

    if sep_idx == -1:
        return text

    installer_row = (
        f"| [{setup_name}]({base_url}/{setup_name}) "
        "| x64 Windows (Installer — recommended) "
        f"| [checksum]({base_url}/{setup_name}.sha256) |\n"
    )

    data_rows = lines[sep_idx + 1 : table_end]
    has_installer_row = any(f"[{setup_name}](" in row for row in data_rows)

    rewritten_rows: list[str] = []
    if not has_installer_row:
        rewritten_rows.append(installer_row)

    for row in data_rows:
        if ZIP_ARCHIVE in row:
            row = ZIP_PLATFORM_RE.sub("| x64 Windows (CLI zip) |", row)
        rewritten_rows.append(row)

    return "".join(lines[: sep_idx + 1] + rewritten_rows + lines[table_end:])


def format_release_notes(
    body: str,
    tag: str,
    project: str,
    setup_name: str,
    setup_bytes: int,
) -> str:
    """Return release notes with the Windows installer lead block and first Download table row."""
    normalized = body.replace("\r\n", "\n").replace("\r", "\n")
    base_url = f"https://gitlab.com/{project}/-/releases/{tag}/downloads"

    if MARKER not in normalized:
        lead = _build_lead_block(base_url, setup_name, setup_bytes)
        trimmed = normalized.lstrip("\n")
        normalized = f"{lead}\n{trimmed}" if trimmed else lead

    return _rewrite_download_table(normalized, base_url, setup_name)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Format GitLab release notes to lead with the Windows installer."
    )
    parser.add_argument("--notes-file", type=Path, required=True, help="Markdown notes file")
    parser.add_argument("--tag", required=True, help="Release tag (e.g. v0.12.0)")
    parser.add_argument(
        "--project",
        "--repo",
        dest="project",
        required=True,
        help="GitLab project path (group/name); --repo is a deprecated alias",
    )
    parser.add_argument("--setup-name", required=True, help="Installer filename")
    parser.add_argument("--setup-bytes", type=int, required=True, help="Installer size in bytes")
    parser.add_argument(
        "--output",
        type=Path,
        default=None,
        help="Optional output path (defaults to modifying --notes-file in place)",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.setup_bytes < 0:
        raise SystemExit("--setup-bytes must be >= 0")
    original = args.notes_file.read_text(encoding="utf-8")
    updated = format_release_notes(
        original,
        tag=args.tag,
        project=args.project,
        setup_name=args.setup_name,
        setup_bytes=args.setup_bytes,
    )
    target = args.output or args.notes_file
    target.write_text(updated, encoding="utf-8", newline="\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
