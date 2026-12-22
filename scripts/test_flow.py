"""Offline unit tests for scripts/flow.py."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import flow  # noqa: E402


class TestFlow(unittest.TestCase):
    def test_checkpoint_round_trip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cp = flow.checkpoint_path("release/0.32.0", common_dir=Path(tmp))
            self.assertEqual(flow.load_checkpoint(cp), {"completed": []})
            flow.save_checkpoint(cp, {"version": "0.32.0", "completed": ["preflight"]})
            loaded = flow.load_checkpoint(cp)
            self.assertEqual(loaded["completed"], ["preflight"])
            self.assertIn("updated_at", loaded)

    def test_release_dry_run_prints_steps_without_side_effects(self) -> None:
        args = flow.build_parser().parse_args(["release", "0.32.0", "--dry-run"])
        calls: list[list[str]] = []

        def fake_runner(cmd, **kwargs):
            calls.append(list(cmd))
            return subprocess.CompletedProcess(args=cmd, returncode=0, stdout=".git\n", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.object(flow, "git_common_dir", return_value=Path(tmp)):
                rc = flow.cmd_release(args, root=Path(tmp), runner=fake_runner)
            self.assertEqual(rc, 0)
            self.assertEqual(calls, [])
            self.assertFalse((Path(tmp) / "footnote-flow").exists())

    def test_release_resume_skips_completed_steps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            common = root / ".git"
            cp = flow.checkpoint_path("release-0.32.0", common_dir=common)
            flow.save_checkpoint(cp, {"version": "0.32.0", "completed": ["preflight", "bump_and_changelog", "release_mr", "tag", "build_sign_publish"]})
            args = flow.build_parser().parse_args(["release", "0.32.0", "--resume"])
            calls: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                calls.append(list(cmd))
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.object(flow, "git_common_dir", return_value=common):
                rc = flow.cmd_release(
                    args,
                    root=root,
                    runner=fake_runner,
                    head_fn=lambda url: True,
                    which_fn=lambda _: None,
                )
            self.assertEqual(rc, 0)
            self.assertEqual(len(calls), 1)
            self.assertIn("github_bridge_release.py", calls[0][1])
            self.assertEqual(flow.load_checkpoint(cp)["completed"], list(flow.RELEASE_STEPS))

    def test_mr_enforces_title_hygiene_and_renders_body(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".gitlab-ci.yml").write_text('if: $A && $RUN_GITLAB_RELEASE == "1"\n', encoding="utf-8")
            (root / "docs").mkdir()
            (root / "docs" / "gitlab-ci.hosted-backup.yml").write_text("if: $A\n", encoding="utf-8")

            calls: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                calls.append(list(cmd))
                if cmd[:2] == ["git", "merge-base"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="base123\n", stderr="")
                if cmd[:2] == ["git", "diff"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout=".gitlab-ci.yml\nCHANGELOG.md\n", stderr="")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            args = flow.build_parser().parse_args(
                [
                    "mr",
                    "feat/123-test",
                    "--issue",
                    "123",
                    "--title",
                    "feat(ci): keep backup parity",
                    "--gain",
                    "Keeps CI backup synced.",
                    "--dry-run",
                ]
            )
            rc = flow.cmd_mr(args, root=root, runner=fake_runner)
            self.assertEqual(rc, 0)
            self.assertTrue(any("--mr-title" in c for c in calls))

            # Drift in backup must fail closed.
            (root / "docs" / "gitlab-ci.hosted-backup.yml").write_text("if: $DIFFERENT\n", encoding="utf-8")
            with self.assertRaises(flow.FlowError):
                flow.cmd_mr(args, root=root, runner=fake_runner)

    def test_land_rejects_overlapping_files_and_plans_disjoint(self) -> None:
        self.assertEqual(
            flow.find_disjoint_conflicts({1: ["a.rs", "b.rs"], 2: ["b.rs", "c.rs"]}),
            [("b.rs", [1, 2])],
        )
        self.assertEqual(flow.find_disjoint_conflicts({1: ["a.rs"], 2: ["c.rs"]}), [])
        self.assertTrue(flow.needs_local_install(["src/main.rs"]))
        self.assertFalse(flow.needs_local_install(["scripts/flow.py", "docs/VERSIONING.md"]))

        class FakeGL:
            def __init__(self, payloads):
                self.payloads = payloads

            def request(self, method, path, data=None):
                return self.payloads[path]

        overlap_gl = FakeGL(
            {
                "/projects/johanproust%2Ffootnote/merge_requests/1": {"state": "opened", "source_branch": "a"},
                "/projects/johanproust%2Ffootnote/merge_requests/1/changes": {"changes": [{"new_path": "src/a.rs"}]},
                "/projects/johanproust%2Ffootnote/merge_requests/2": {"state": "opened", "source_branch": "b"},
                "/projects/johanproust%2Ffootnote/merge_requests/2/changes": {"changes": [{"new_path": "src/a.rs"}]},
            }
        )
        args = flow.build_parser().parse_args(["land", "1", "2", "--project", "johanproust/footnote"])
        with self.assertRaises(flow.FlowError):
            flow.cmd_land(args, gl=overlap_gl)

        disjoint_gl = FakeGL(
            {
                "/projects/johanproust%2Ffootnote/merge_requests/1": {"state": "opened", "source_branch": "a"},
                "/projects/johanproust%2Ffootnote/merge_requests/1/changes": {"changes": [{"new_path": "scripts/a.py"}]},
                "/projects/johanproust%2Ffootnote/merge_requests/2": {"state": "opened", "source_branch": "b"},
                "/projects/johanproust%2Ffootnote/merge_requests/2/changes": {"changes": [{"new_path": "scripts/b.py"}]},
            }
        )
        self.assertEqual(flow.cmd_land(args, gl=disjoint_gl), 0)

    def test_release_bump_and_mr_run_in_release_worktree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            common = root / ".git"
            key_file = root / "key.hex"
            key_file.write_text("00", encoding="ascii")
            calls: list[tuple[list[str], str]] = []
            # The release creates this folder for real, and not every machine has the default drive.
            wt_dir = root / "wt"
            expected_wt = wt_dir / "fn-release-0.32.0"

            def fake_runner(cmd, **kwargs):
                calls.append((list(cmd), str(kwargs.get("cwd"))))
                if cmd[:3] == ["git", "branch", "--show-current"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="main\n", stderr="")
                if cmd[:3] == ["glab", "mr", "view"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout='{"state":"merged"}', stderr="")
                if cmd[:2] == ["git", "show"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout='[workspace.package]\nversion="0.32.0"', stderr="")
                if cmd[:2] == ["git", "rev-parse"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="abc\n", stderr="")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            args = flow.build_parser().parse_args(["release", "0.32.0", "--key-file", str(key_file)])
            with mock.patch.object(flow, "git_common_dir", return_value=common), mock.patch.object(flow, "RELEASE_WORKTREE_DIR", wt_dir):
                rc = flow.cmd_release(
                    args,
                    root=root,
                    runner=fake_runner,
                    head_fn=lambda url: True,
                    which_fn=lambda name: "git-cliff" if name == "git-cliff" else None,
                )
            self.assertEqual(rc, 0)
            wt_add = [c for c in calls if c[0][:3] == ["git", "worktree", "add"]]
            self.assertEqual(len(wt_add), 1)
            self.assertEqual(wt_add[0][0][3], str(expected_wt))
            bump_calls = [c for c in calls if len(c[0]) > 1 and "next-version.py" in c[0][1] and "--set" in c[0]]
            self.assertEqual(bump_calls, [([sys.executable, str(expected_wt / "scripts" / "next-version.py"), "--set", "0.32.0", "--sync-prices"], str(expected_wt))])
            cliff_calls = [c for c in calls if len(c[0]) > 1 and "changelog.py" in c[0][1]]
            self.assertEqual(cliff_calls, [([sys.executable, str(expected_wt / "scripts" / "changelog.py"), "git-cliff"], str(expected_wt))])
            mr_commit = [c for c in calls if c[0][:2] == ["git", "commit"]]
            self.assertEqual(mr_commit[0][1], str(expected_wt))
            mr_merge = [c for c in calls if c[0][:3] == ["glab", "mr", "merge"]]
            self.assertEqual(mr_merge, [(["glab", "mr", "merge", "--squash", "--remove-source-branch", "--yes"], str(expected_wt))])
            tag_calls = [c for c in calls if c[0][:2] == ["git", "tag"]]
            self.assertEqual(tag_calls[0][0], ["git", "tag", "v0.32.0", "origin/main"])
            ff_calls = [c for c in calls if c[0][:3] == ["git", "merge", "--ff-only"]]
            self.assertEqual(len(ff_calls), 1)

    def test_release_guards(self) -> None:
        args = flow.build_parser().parse_args(["release", "0.32.0", "--resume"])
        for scenario in ("branch", "dirty", "open", "version"):
            with self.subTest(scenario=scenario), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cp = flow.checkpoint_path("release-0.32.0", common_dir=root)
                flow.save_checkpoint(cp, {"completed": ["preflight", "bump_and_changelog"]})
                calls = []

                def runner(cmd, **kwargs):
                    calls.append(cmd)
                    out = ""
                    if cmd[:3] == ["git", "branch", "--show-current"]:
                        out = "other" if scenario == "branch" else "main"
                    elif cmd[:2] == ["git", "status"] and scenario == "dirty":
                        out = " M file"
                    elif cmd[:3] == ["glab", "mr", "view"]:
                        out = '{"state":"opened"}' if scenario == "open" else '{"state":"merged"}'
                    elif cmd[:2] == ["git", "show"]:
                        out = '[workspace.package]\nversion="0.31.0"'
                    return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")

                with mock.patch.object(flow, "git_common_dir", return_value=root):
                    with self.assertRaises(flow.FlowError):
                        flow.cmd_release(args, root=root, runner=runner)
                self.assertFalse(any(c[:2] == ["git", "tag"] for c in calls))

    def test_land_overflow_and_sha_pin(self) -> None:
        class FakeGL:
            overflow = True
            put = None

            def request(self, method, path, data=None):
                if method == "PUT":
                    self.put = data
                    return {}
                if path.endswith("/changes"):
                    return {"overflow": self.overflow, "changes": []}
                return {"state": "opened", "source_branch": "topic", "sha": "abc123"}

        gl = FakeGL()
        args = flow.build_parser().parse_args(["land", "1", "--project", "johanproust/footnote", "--apply"])
        with self.assertRaises(flow.FlowError):
            flow.cmd_land(args, gl=gl)
        gl.overflow = False
        calls = []

        def runner(cmd, **kwargs):
            calls.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(flow.release_local, "find_git_bash", return_value="bash"):
            args.worktree = tmp
            flow.cmd_land(args, root=Path(tmp), gl=gl, runner=runner)
        self.assertIn(["git", "merge", "--no-ff", "--no-edit", "abc123"], calls)
        self.assertEqual(gl.put["sha"], "abc123")

    def test_render_mr_body_contains_required_markers(self) -> None:
        body = flow.render_mr_body(
            Path("."),
            why="Test reason.",
            changes=["One change."],
            verification="pytest",
            not_verified="None",
            gain="Faster checks.",
            issue=777,
            changelog_updated=False,
        )
        self.assertIn("**User gain:** Faster checks.", body)
        self.assertIn("Closes #777", body)
        self.assertIn("Antigravity · Gemini 4 Neon", body)
        self.assertIn("- [ ] `CHANGELOG.md` updated", body)


if __name__ == "__main__":
    unittest.main()
