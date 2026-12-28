"""The commit and MR title rule: `python scripts/test_check_commits.py`."""
import importlib.util
import io
import sys
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

spec = importlib.util.spec_from_file_location("check_commits", Path(__file__).with_name("check-commits.py"))
cc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cc)


class Rule(unittest.TestCase):
    def test_title_needs_a_type(self):
        self.assertIsNotNone(cc.title_problem("Move releases, CI, scripts and links to GitLab (#304)"))
        self.assertIsNone(cc.title_problem("chore: move releases, CI, scripts and links to GitLab (#304)"))

    def test_draft_prefix_is_ignored(self):
        self.assertIsNone(cc.title_problem("Draft: fix(ci): read the live title"))
        self.assertIsNotNone(cc.title_problem("Draft: read the live title"))

    def test_title_length(self):
        self.assertIsNotNone(cc.title_problem("fix: " + "x" * 56))
        self.assertIsNone(cc.title_problem("fix: " + "x" * 55))
        self.assertIsNotNone(cc.title_problem("fix: " + "x" * 50 + " (#307)"))  # the issue number counts

    def test_commit_subject_keeps_72(self):
        self.assertIsNone(cc.problem("fix: " + "x" * 67))
        self.assertIsNotNone(cc.problem("fix: " + "x" * 68))
        self.assertIsNone(cc.problem("fix: " + "x" * 67 + " (#307)", allow_pr_suffix=True))

    def test_title_falls_back_to_the_variable(self):
        import os
        for k in ("CI_API_V4_URL", "CI_PROJECT_ID", "CI_MERGE_REQUEST_IID"):
            os.environ.pop(k, None)
        os.environ["CI_MERGE_REQUEST_TITLE"] = "docs: x"
        self.assertEqual(cc.mr_title(), "docs: x")

    def test_cli_mr_title_accepts_explicit_argument(self):
        for ok_title in ("fix(scope): short title", "Draft: fix(scope): short title"):
            buf = io.StringIO()
            with mock.patch.object(sys, "argv", ["check-commits.py", "--mr-title", ok_title]):
                with redirect_stdout(buf):
                    self.assertEqual(cc.main(), 0, buf.getvalue())

        buf = io.StringIO()
        with mock.patch.object(sys, "argv", ["check-commits.py", "--mr-title", "fix: " + "x" * 56]):
            with redirect_stdout(buf):
                self.assertEqual(cc.main(), 1)
        self.assertIn("at most 60", buf.getvalue())

        buf = io.StringIO()
        with mock.patch.object(sys, "argv", ["check-commits.py", "--mr-title", "Missing conventional prefix"]):
            with redirect_stdout(buf):
                self.assertEqual(cc.main(), 1)

    def test_cli_message_mode_accepts_merge_fixup_squash_and_rejects_empty(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            msg_file = Path(tmp) / "COMMIT_EDITMSG"
            for ok_msg in (
                "fix(hooks): check commit messages\n",
                "Merge branch 'main' into feat/foo\n",
                "fixup! feat(core): add index\n",
                "squash! fix(ui): align button\n",
                "amend! fix(ui): tweak label\n",
            ):
                msg_file.write_text(ok_msg, encoding="utf-8")
                buf = io.StringIO()
                with mock.patch.object(sys, "argv", ["check-commits.py", "--message", str(msg_file)]):
                    with redirect_stdout(buf):
                        self.assertEqual(cc.main(), 0, f"{ok_msg!r}: {buf.getvalue()}")

            for bad_msg in ("", "   \n", "missing conventional prefix\n"):
                msg_file.write_text(bad_msg, encoding="utf-8")
                buf = io.StringIO()
                with mock.patch.object(sys, "argv", ["check-commits.py", "--message", str(msg_file)]):
                    with redirect_stdout(buf):
                        self.assertEqual(cc.main(), 1, f"{bad_msg!r}: {buf.getvalue()}")

    def test_githooks_are_executable_and_lf_only(self):
        import subprocess

        root = Path(__file__).resolve().parent.parent
        mode_out = subprocess.run(
            ["git", "ls-files", "-s", "--", ".githooks/"],
            cwd=root,
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        eol_out = subprocess.run(
            ["git", "ls-files", "--eol", "--", ".githooks/"],
            cwd=root,
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        mode_entries = [line for line in mode_out.splitlines() if line.strip()]
        eol_entries = [line for line in eol_out.splitlines() if line.strip()]
        self.assertGreater(len(mode_entries), 0)
        modes = {}
        for entry in mode_entries:
            meta, path = entry.split("\t", 1)
            modes[path] = meta.split()[0]
            self.assertEqual(modes[path], "100755", f"{path} has mode {modes[path]}, expected 100755")
        eols = {}
        for entry in eol_entries:
            meta, path = entry.split("\t", 1)
            fields = meta.split()
            index_eol = fields[0]
            attr = " ".join(fields[2:])
            eols[path] = (index_eol, attr)
            self.assertEqual(index_eol, "i/lf", f"{path} has index EOL {index_eol}, expected i/lf")
            self.assertTrue(
                attr.startswith("attr/") and "eol=lf" in attr.split(),
                f"{path} missing eol=lf attribute: {attr!r}",
            )
        self.assertEqual(set(modes), set(eols))


if __name__ == "__main__":
    unittest.main()
