#!/usr/bin/env python3
"""Unit tests for scripts/post_merge_cleanup.py (no network, no git)."""

import unittest
import io
import sys
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

from pathlib import Path
from post_merge_cleanup import is_commit_merged, mr_merged, plan


class PlanTests(unittest.TestCase):
    def test_merged_clean_lists_every_step(self) -> None:
        steps, refusal = plan("feat/x", True, "D:/wt/x", False, True, True)
        self.assertIsNone(refusal)
        self.assertEqual(len(steps), 5)
        self.assertIn("remove worktree D:/wt/x", steps[0])

    def test_not_merged_refuses(self) -> None:
        self.assertEqual(plan("feat/x", False, "D:/wt/x", False, True, True)[0], [])
        self.assertIn("no merged MR", plan("feat/x", False, None, False, True, True)[1])

    def test_dirty_worktree_refuses(self) -> None:
        steps, refusal = plan("feat/x", True, "D:/wt/x", True, True, True)
        self.assertEqual(steps, [])
        self.assertIn("uncommitted", refusal)

    def test_main_is_never_cleaned(self) -> None:
        self.assertIsNotNone(plan("main", True, None, False, True, True)[1])

    def test_missing_branches_are_skipped(self) -> None:
        steps, _ = plan("feat/x", True, None, False, False, False)
        self.assertEqual(steps, ["prune remote refs and worktree records", "fast-forward main"])

    def test_reused_unmerged_local_branch_refuses(self) -> None:
        steps, refusal = plan("feat/x", True, None, False, False, True, local_merged=False)
        self.assertEqual(steps, [])
        self.assertIn("unmerged commits", refusal)

    def test_reused_unmerged_remote_branch_refuses(self) -> None:
        steps, refusal = plan("feat/x", True, None, False, True, False, remote_merged=False)
        self.assertEqual(steps, [])
        self.assertIn("unmerged commits", refusal)

    def test_is_commit_merged_checks_mr_sha_fallback(self) -> None:
        with mock.patch("post_merge_cleanup.git") as m_git:
            m_git.side_effect = [
                (0, "mainsha"),
                (1, ""),
                (0, "mainsha2"),
                (1, ""),
            ]
            self.assertTrue(is_commit_merged(Path("."), "abc123", ["abc123"]))
            m_git.side_effect = [
                (0, "mainsha"),
                (1, ""),
                (0, "mainsha2"),
                (1, ""),
                (1, ""),
            ]
            self.assertFalse(is_commit_merged(Path("."), "newcommit", ["oldmrsha"]))


class MergedCheckTests(unittest.TestCase):
    def test_matches_source_branch_exactly(self) -> None:
        gl = mock.Mock()
        gl.paginate.return_value = [{"source_branch": "feat/x-2"}]
        self.assertFalse(mr_merged(gl, "johanproust/footnote", "feat/x"))
        gl.paginate.return_value = [{"source_branch": "feat/x"}]
        self.assertTrue(mr_merged(gl, "johanproust/footnote", "feat/x"))
        gl.paginate.return_value = []
        self.assertFalse(mr_merged(gl, "johanproust/footnote", "feat/x"))


class RemoteDeletionTests(unittest.TestCase):
    def run_cleanup(self, push_result, recheck_result=None):
        calls = []

        def fake_git(cwd, *args):
            calls.append(args)
            if args[:2] == ("rev-parse", "--verify"):
                return 1, ""
            if args[:2] == ("ls-remote", "--heads"):
                return (0, "abc refs/heads/feat/x") if calls.count(args) == 1 else recheck_result
            if args[0] == "push" and len(args) >= 3 and args[2] == "origin":
                return push_result
            return 0, ""

        output = io.StringIO()
        with (mock.patch("post_merge_cleanup.git", side_effect=fake_git),
              mock.patch("post_merge_cleanup.find_worktree", return_value=None),
              mock.patch("post_merge_cleanup.merged_mr_shas", return_value=["abc"]),
              mock.patch("post_merge_cleanup.is_commit_merged", return_value=True),
              mock.patch("post_merge_cleanup.detect_project", return_value="example/repo"),
              mock.patch.object(sys, "argv", ["cleanup", "feat/x", "--apply"]),
              redirect_stdout(output)):
            from post_merge_cleanup import main
            result = main()
        return result, output.getvalue(), calls

    def test_already_deleted_race_succeeds(self):
        result, output, calls = self.run_cleanup((1, "remote ref does not exist"), (0, ""))
        self.assertEqual(result, 0)
        self.assertIn("already deleted", output)
        self.assertIn(
            ("push", "--force-with-lease=refs/heads/feat/x:abc", "origin", ":refs/heads/feat/x"),
            calls,
        )
        self.assertEqual(calls.count(("ls-remote", "--heads", "origin", "--", "refs/heads/feat/x")), 2)

    def test_stale_lease_fails_when_remote_moved_and_succeeds_when_deleted(self):
        stale_err = (1, " ! [rejected] (delete) -> feat/x (stale info)")
        result, output, calls = self.run_cleanup(stale_err, (0, "def refs/heads/feat/x"))
        self.assertEqual(result, 1)
        self.assertIn("FAILED", output)
        self.assertNotIn("already deleted", output)
        self.assertFalse(any(c[0] == "fetch" for c in calls))

        result, output, calls = self.run_cleanup(stale_err, (0, ""))
        self.assertEqual(result, 0)
        self.assertIn("already deleted", output)
        self.assertIn(
            ("push", "--force-with-lease=refs/heads/feat/x:abc", "origin", ":refs/heads/feat/x"),
            calls,
        )

    def test_worktree_status_error_refuses_without_destructive_commands(self):
        calls = []

        def fake_git(cwd, *args):
            calls.append(args)
            if args == ("status", "--porcelain"):
                return 128, ""
            raise AssertionError(f"unexpected git call: {args}")

        stdout = io.StringIO()
        stderr = io.StringIO()
        with (mock.patch("post_merge_cleanup.git", side_effect=fake_git),
              mock.patch("post_merge_cleanup.find_worktree", return_value="D:/wt/x"),
              mock.patch("post_merge_cleanup.Path.exists", return_value=True),
              mock.patch("post_merge_cleanup.merged_mr_shas") as m_mr,
              mock.patch.object(sys, "argv", ["cleanup", "feat/x", "--apply"]),
              redirect_stdout(stdout),
              redirect_stderr(stderr)):
            from post_merge_cleanup import main
            result = main()
        self.assertEqual(result, 1)
        self.assertEqual(stdout.getvalue(), "")
        self.assertIn("refused: failed to check worktree", stderr.getvalue())
        self.assertEqual(calls, [("status", "--porcelain")])
        m_mr.assert_not_called()

    def test_auth_failure_still_fails(self):
        result, output, calls = self.run_cleanup((1, "authentication failed"))
        self.assertEqual(result, 1)
        self.assertIn("FAILED authentication failed", output)
        self.assertEqual(calls.count(("ls-remote", "--heads", "origin", "--", "refs/heads/feat/x")), 1)

    def test_failed_or_nonempty_recheck_still_fails(self):
        for recheck in ((1, "network failure"), (0, "abc refs/heads/feat/x")):
            with self.subTest(recheck=recheck):
                result, output, _ = self.run_cleanup((1, "remote ref does not exist"), recheck)
                self.assertEqual(result, 1)
                self.assertIn("FAILED", output)

    def test_ls_remote_error_refuses(self):
        def fake_git(cwd, *args):
            if args[:2] == ("rev-parse", "--verify"):
                return 1, ""
            if args[:2] == ("ls-remote", "--heads"):
                return 128, "fatal: unable to access origin"
            raise AssertionError(f"unexpected git call: {args}")

        output = io.StringIO()
        with (mock.patch("post_merge_cleanup.git", side_effect=fake_git),
              mock.patch("post_merge_cleanup.find_worktree", return_value=None),
              mock.patch("post_merge_cleanup.merged_mr_shas") as m_mr,
              mock.patch.object(sys, "argv", ["cleanup", "feat/x", "--apply"]),
              redirect_stdout(output)):
            from post_merge_cleanup import main
            result = main()
        self.assertEqual(result, 1)
        m_mr.assert_not_called()

    def test_ls_remote_ignores_suffix_collision_and_status_error_skips_ff(self):
        calls = []

        def fake_git(cwd, *args):
            calls.append(args)
            if args[:2] == ("rev-parse", "--verify"):
                return 1, ""
            if args[:2] == ("ls-remote", "--heads"):
                return 0, "deadbeef refs/heads/other/feat/x"
            if args[:2] == ("branch", "--show-current"):
                return 0, "main"
            if args[:2] == ("status", "--porcelain"):
                return 128, ""
            return 0, ""

        output = io.StringIO()
        with (mock.patch("post_merge_cleanup.git", side_effect=fake_git),
              mock.patch("post_merge_cleanup.find_worktree", return_value=None),
              mock.patch("post_merge_cleanup.merged_mr_shas", return_value=["abc"]),
              mock.patch("post_merge_cleanup.detect_project", return_value="example/repo"),
              mock.patch.object(sys, "argv", ["cleanup", "feat/x", "--apply"]),
              redirect_stdout(output)):
            from post_merge_cleanup import main
            result = main()
        self.assertEqual(result, 0)
        self.assertFalse(any(c[:2] == ("push", "origin") for c in calls))
        self.assertFalse(any(c[:2] == ("merge", "--ff-only") for c in calls))
        self.assertIn("fast-forward main: skipped", output.getvalue())


if __name__ == "__main__":
    unittest.main()
