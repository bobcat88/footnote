#!/usr/bin/env python3
"""Unit tests for scripts/wiki_verify.py against a fake local wiki clone (no network): `python scripts/test_wiki_verify.py`."""

import contextlib
import importlib.util
import io
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from wiki_verify import drift, main

spec = importlib.util.spec_from_file_location("check_wiki", Path(__file__).with_name("check_wiki.py"))
cw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cw)

TAG = "v9.9.9"
BASE = "https://gitlab.com/johanproust/footnote"
IDENTITY = {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.org",
            "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.org"}


def git(cwd: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True, env=dict(os.environ, **IDENTITY))


def write(folder: Path, files: dict[str, str]) -> None:
    for name, text in files.items():
        (folder / name).write_text(text, encoding="utf-8", newline="\n")


class WikiVerify(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        base = Path(self._tmp.name)
        # The repository's docs/wiki/ (fake), and the wiki clone (fake, a git repository).
        self.root = base / "repo"
        (self.root / cw.WIKI).mkdir(parents=True)
        self.clone = base / "wiki"
        self.clone.mkdir()
        git(self.clone, "init", "-q")
        write(self.root / cw.WIKI, {"home.md": "# Home\n\nWelcome [Install](Install.md).\n",
                                    "Install.md": "# Install\n\nRun the installer.\n"})

    def publish_build(self) -> None:
        """What the job does: write the build for TAG into the clone, then the clone is the published wiki."""
        cw.build(self.clone, TAG, BASE, self.root)
        git(self.clone, "add", "-A")
        git(self.clone, "commit", "-q", "-m", "docs(wiki): publish")

    def test_equal_wiki_passes(self) -> None:
        self.publish_build()
        # The job builds again into the same clone: nothing changes.
        cw.build(self.clone, TAG, BASE, self.root)
        self.assertEqual(drift(self.clone), [])
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(main([str(self.clone), "--tag", TAG]), 0)
        self.assertIn("matches", out.getvalue())

    def test_checkout_line_endings_do_not_matter(self) -> None:
        # A Windows clone (core.autocrlf=true) holds CRLF files; the build rewrites them as LF, which is still equal.
        self.publish_build()
        git(self.clone, "config", "core.autocrlf", "true")
        for page in self.clone.glob("*.md"):
            page.write_bytes(page.read_bytes().replace(b"\n", b"\r\n"))
        cw.build(self.clone, TAG, BASE, self.root)
        self.assertEqual(drift(self.clone), [])

    def test_changed_page_fails(self) -> None:
        self.publish_build()
        write(self.root / cw.WIKI, {"Install.md": "# Install\n\nRun the installer, then restart.\n"})
        cw.build(self.clone, TAG, BASE, self.root)
        self.assertEqual([line[3:] for line in drift(self.clone)], ["Install.md"])
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(main([str(self.clone), "--tag", TAG]), 1)
        self.assertIn(f"run scripts/publish_wiki.sh {TAG}, then retry this job", err.getvalue())

    def test_new_page_fails(self) -> None:
        self.publish_build()
        write(self.root / cw.WIKI, {"Troubleshooting.md": "# Troubleshooting\n\nCheck the logs.\n"})
        cw.build(self.clone, TAG, BASE, self.root)
        self.assertTrue(any(line.endswith("Troubleshooting.md") for line in drift(self.clone)))

    def test_missing_page_fails(self) -> None:
        self.publish_build()
        (self.root / cw.WIKI / "Install.md").unlink()
        cw.build(self.clone, TAG, BASE, self.root)
        self.assertTrue(any(line.endswith("Install.md") for line in drift(self.clone)))

    def test_empty_wiki_fails(self) -> None:
        # A wiki that has never been published: the build is all new files.
        cw.build(self.clone, TAG, BASE, self.root)
        self.assertTrue(drift(self.clone))


if __name__ == "__main__":
    unittest.main()
