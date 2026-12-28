"""The pre-push decision: `python scripts/test_pre_push.py`."""
import importlib.util
import io
import subprocess
import unittest
from pathlib import Path
from unittest import mock

spec = importlib.util.spec_from_file_location("pre_push", Path(__file__).with_name("pre_push.py"))
pp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pp)

SHA = "a" * 40


def decide(**kw):
    args = dict(changed=["src/main.rs"], behind_main=False, tree="t1", passed=set(), head=SHA, dirty=False,
                skip_requested=False)
    args.update(kw)
    return pp.decide(SHA, **args)[0]


class Decide(unittest.TestCase):
    def test_docs_only_needs_no_run(self):
        self.assertEqual(decide(changed=["CHANGELOG.md", "docs/adr/0002-x.md"], behind_main=True, dirty=False), 0)

    def test_docs_only_refuses_other_commit_or_dirty_tree(self):
        self.assertEqual(decide(changed=["docs/a.md"], head="b" * 40), 1)
        self.assertEqual(decide(changed=["docs/a.md"], dirty=True), 1)

    def test_docs_only_with_failing_hygiene_is_refused(self):
        code, msg = pp.decide(SHA, changed=["docs/a.md"], behind_main=False, tree="t1", passed=set(), head=SHA,
                              dirty=False, skip_requested=False, hygiene_ok=False)
        self.assertEqual(code, 1)
        self.assertIn("check_repo_hygiene", msg)

    def test_docs_only_with_passing_hygiene_is_allowed(self):
        self.assertEqual(decide(changed=["docs/a.md"], hygiene_ok=True), 0)

    def test_compiled_markdown_is_code(self):
        self.assertFalse(pp.is_docs_only(["rules/lean/LEAN-B.md"]))
        self.assertFalse(pp.is_docs_only(["skills/x/SKILL.md"]))
        self.assertFalse(pp.is_docs_only([]))

    def test_code_runs_the_gate(self):
        self.assertEqual(decide(), pp.RUN_GATE)

    def test_tree_that_passed_is_not_rerun(self):
        self.assertEqual(decide(passed={"t1"}, head="b" * 40, dirty=True), 0)

    def test_skip_is_refused_for_code(self):
        self.assertEqual(decide(skip_requested=True), 1)

    def test_branch_behind_main_is_refused(self):
        self.assertEqual(decide(behind_main=True, passed={"t1"}), 1)

    def test_other_commit_or_dirty_tree_is_refused(self):
        self.assertEqual(decide(head="b" * 40), 1)
        self.assertEqual(decide(dirty=True), 1)

    def test_main_runs_check_commits_on_cache_hit_and_peels_tag(self):
        tag_sha = "c" * 40
        commit_sha = "d" * 40

        def fake_git(*args):
            if args == ("fetch", "-q", "origin", "main"):
                return ""
            if args == ("rev-parse", "HEAD"):
                return commit_sha
            if args == ("status", "--porcelain"):
                return ""
            if args == ("rev-parse", f"{tag_sha}^{{commit}}"):
                return commit_sha
            if args == ("merge-base", "origin/main", commit_sha):
                return "e" * 40
            if args[:4] == ("diff", "--name-only", "--no-renames", "-z"):
                return "src/main.rs"
            if args == ("rev-parse", f"{commit_sha}^{{tree}}"):
                return "t1"
            raise AssertionError(f"unexpected git call: {args}")

        stdin_data = f"refs/tags/v0.28.1 {tag_sha} refs/tags/v0.28.1 {'0'*40}\n"
        with mock.patch.object(pp, "git", side_effect=fake_git), \
             mock.patch.object(pp, "passed_trees", return_value={"t1"}), \
             mock.patch.object(pp.subprocess, "run", return_value=subprocess.CompletedProcess(args=[], returncode=0)), \
             mock.patch.object(pp, "check_commits", return_value=1) as m_cc, \
             mock.patch.object(pp.sys, "stdin", io.StringIO(stdin_data)):
            rc = pp.main()
        m_cc.assert_called_once_with(commit_sha)
        self.assertEqual(rc, 1)


if __name__ == "__main__":
    unittest.main()
