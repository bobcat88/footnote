#!/usr/bin/env python3
"""Unit tests for scripts/format_release_notes.py."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import format_release_notes as fmt

SAMPLE_DIST_BODY = """## Release Notes

Brings local folder indexing.

## Install footnote 0.12.0

### Install prebuilt binaries via shell script

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://example.com/footnote-installer.sh | sh
```

## Download footnote 0.12.0

|  File  | Platform | Checksum |
|--------|----------|----------|
| [footnote-x86_64-pc-windows-msvc.zip](https://gitlab.com/johanproust/footnote/-/releases/v0.12.0/downloads/footnote-x86_64-pc-windows-msvc.zip) | x64 Windows | [checksum](https://gitlab.com/johanproust/footnote/-/releases/v0.12.0/downloads/footnote-x86_64-pc-windows-msvc.zip.sha256) |
| [footnote-x86_64-unknown-linux-gnu.tar.xz](https://gitlab.com/johanproust/footnote/-/releases/v0.12.0/downloads/footnote-x86_64-unknown-linux-gnu.tar.xz) | x64 Linux | [checksum](https://gitlab.com/johanproust/footnote/-/releases/v0.12.0/downloads/footnote-x86_64-unknown-linux-gnu.tar.xz.sha256) |
"""


class FormatReleaseNotesTests(unittest.TestCase):
    def test_prepends_lead_inserts_first_download_row_and_relabels_zip(self) -> None:
        setup_name = "Footnote-Setup-0.12.0-x64.exe"
        setup_bytes = 18 * 1024 * 1024 + 200_000
        out = fmt.format_release_notes(
            SAMPLE_DIST_BODY,
            tag="v0.12.0",
            project="johanproust/footnote",
            setup_name=setup_name,
            setup_bytes=setup_bytes,
        )

        self.assertTrue(out.startswith("## Windows: download the installer\n"))
        self.assertIn("(18 MB, [SHA-256]", out)
        self.assertIn("<!-- windows-installer -->\n\n## Release Notes", out)

        table_lines = [
            line
            for line in out.splitlines()
            if line.startswith("| ") and "File" not in line
        ]
        self.assertEqual(len(table_lines), 3)
        self.assertEqual(
            table_lines[0],
            "| [Footnote-Setup-0.12.0-x64.exe](https://gitlab.com/johanproust/footnote/-/releases/v0.12.0/downloads/Footnote-Setup-0.12.0-x64.exe) | x64 Windows (Installer — recommended) | [checksum](https://gitlab.com/johanproust/footnote/-/releases/v0.12.0/downloads/Footnote-Setup-0.12.0-x64.exe.sha256) |",
        )
        self.assertIn("| x64 Windows (CLI zip) |", table_lines[1])
        self.assertNotIn("| x64 Windows |", out)
        self.assertIn("| x64 Linux |", table_lines[2])

    def test_idempotent_when_run_twice(self) -> None:
        setup_name = "Footnote-Setup-0.12.0-x64.exe"
        first = fmt.format_release_notes(
            SAMPLE_DIST_BODY,
            tag="v0.12.0",
            project="johanproust/footnote",
            setup_name=setup_name,
            setup_bytes=18 * 1024 * 1024,
        )
        second = fmt.format_release_notes(
            first,
            tag="v0.12.0",
            project="johanproust/footnote",
            setup_name=setup_name,
            setup_bytes=18 * 1024 * 1024,
        )
        self.assertEqual(second, first)
        self.assertEqual(second.count("<!-- windows-installer -->"), 1)
        self.assertEqual(second.count("x64 Windows (Installer — recommended)"), 1)
        self.assertEqual(second.count("x64 Windows (CLI zip)"), 1)

    def test_upgrades_notes_with_existing_lead_marker_but_missing_table_row(self) -> None:
        setup_name = "Footnote-Setup-0.12.0-x64.exe"
        legacy_body = (
            "## Windows: download the installer\n\n"
            f"**[{setup_name}](https://gitlab.com/johanproust/footnote/-/releases/v0.12.0/downloads/{setup_name})**\n\n"
            "<!-- windows-installer -->\n\n"
            + SAMPLE_DIST_BODY
        )
        out = fmt.format_release_notes(
            legacy_body.replace("\n", "\r\n"),
            tag="v0.12.0",
            project="johanproust/footnote",
            setup_name=setup_name,
            setup_bytes=18 * 1024 * 1024,
        )
        self.assertEqual(out.count("<!-- windows-installer -->"), 1)
        self.assertEqual(out.count("x64 Windows (Installer — recommended)"), 1)
        self.assertIn("| x64 Windows (CLI zip) |", out)

    def test_cli_rewrites_notes_file_in_place(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            notes = Path(tmp) / "notes.md"
            notes.write_text(SAMPLE_DIST_BODY, encoding="utf-8")
            rc = fmt.main(
                [
                    "--notes-file",
                    str(notes),
                    "--tag",
                    "v0.12.1",
                    "--project",
                    "johanproust/footnote",
                    "--setup-name",
                    "Footnote-Setup-0.12.1-x64.exe",
                    "--setup-bytes",
                    str(20 * 1024 * 1024),
                ]
            )
            self.assertEqual(rc, 0)
            text = notes.read_text(encoding="utf-8")
            self.assertIn("Footnote-Setup-0.12.1-x64.exe", text)
            self.assertIn("(20 MB, [SHA-256]", text)
            self.assertIn("| x64 Windows (CLI zip) |", text)

    def test_repo_alias_still_accepted(self) -> None:
        args = fmt.build_parser().parse_args(
            ["--notes-file", "n.md", "--tag", "v1", "--repo", "a/b", "--setup-name", "x", "--setup-bytes", "1"]
        )
        self.assertEqual(args.project, "a/b")

    def test_handles_aligned_markdown_table_separators(self) -> None:
        aligned = SAMPLE_DIST_BODY.replace("|--------|----------|----------|", "| :--- | :---: | ---: |")
        out = fmt.format_release_notes(
            aligned,
            tag="v0.12.0",
            project="johanproust/footnote",
            setup_name="Footnote-Setup-0.12.0-x64.exe",
            setup_bytes=18 * 1024 * 1024,
        )
        self.assertIn("x64 Windows (Installer — recommended)", out)
        self.assertIn("| x64 Windows (CLI zip) |", out)


if __name__ == "__main__":
    unittest.main()
