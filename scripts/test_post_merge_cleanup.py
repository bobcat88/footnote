#!/usr/bin/env python3
"""Unit tests for scripts/post_merge_cleanup.py (no network, no git)."""

import unittest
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


if __name__ == "__main__":
    unittest.main()
