"""Offline unit tests for scripts/flow.py."""

from __future__ import annotations

import importlib.util
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
import flow  # noqa: E402

spec = importlib.util.spec_from_file_location("pre_push", Path(__file__).with_name("pre_push.py"))
pre_push = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pre_push)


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

    def test_mr_hygiene_checks_all_shipped_lockfiles(self) -> None:
        third_party_src = (Path(__file__).resolve().parent / "third_party.py").read_text(encoding="utf-8")
        for lock in flow.NOTICE_LOCKFILES:
            target = lock.replace("Cargo.lock", "Cargo.toml") if lock.endswith("Cargo.lock") else lock
            self.assertIn(target, third_party_src, f"{lock} missing from third_party.py")
            calls: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                calls.append(list(cmd))
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with tempfile.TemporaryDirectory() as tmp:
                flow.validate_mr_hygiene(Path(tmp), title="chore(deps): bump", changed=[lock, "CHANGELOG.md"], runner=fake_runner)
            self.assertTrue(any("third_party.py" in c[1] for c in calls if len(c) > 1), f"{lock} did not trigger third_party.py")

        unrelated_calls: list[list[str]] = []

        def fake_unrelated(cmd, **kwargs):
            unrelated_calls.append(list(cmd))
            return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            flow.validate_mr_hygiene(Path(tmp), title="docs: tweak", changed=["README.md", "CHANGELOG.md"], runner=fake_unrelated)
        self.assertFalse(any("third_party.py" in c[1] for c in unrelated_calls if len(c) > 1))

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
                "/projects/johanproust%2Ffootnote/merge_requests/1": {"state": "opened", "source_branch": "a", "target_branch": "main"},
                "/projects/johanproust%2Ffootnote/merge_requests/1/changes": {"changes": [{"new_path": "src/a.rs"}]},
                "/projects/johanproust%2Ffootnote/merge_requests/2": {"state": "opened", "source_branch": "b", "target_branch": "main"},
                "/projects/johanproust%2Ffootnote/merge_requests/2/changes": {"changes": [{"new_path": "src/a.rs"}]},
            }
        )
        args = flow.build_parser().parse_args(["land", "1", "2", "--project", "johanproust/footnote"])
        with self.assertRaises(flow.FlowError):
            flow.cmd_land(args, gl=overlap_gl)

        disjoint_gl = FakeGL(
            {
                "/projects/johanproust%2Ffootnote/merge_requests/1": {"state": "opened", "source_branch": "a", "target_branch": "main"},
                "/projects/johanproust%2Ffootnote/merge_requests/1/changes": {"changes": [{"new_path": "scripts/a.py"}]},
                "/projects/johanproust%2Ffootnote/merge_requests/2": {"state": "opened", "source_branch": "b", "target_branch": "main"},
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
                return {"state": "opened", "source_branch": "topic", "sha": "abc123", "target_branch": "main"}

        gl = FakeGL()
        args = flow.build_parser().parse_args(["land", "1", "--project", "johanproust/footnote", "--apply"])
        with self.assertRaises(flow.FlowError):
            flow.cmd_land(args, gl=gl)
        gl.overflow = False
        calls = []

        def runner(cmd, **kwargs):
            calls.append(cmd)
            out = f"worktree {args.worktree}\n" if cmd[:3] == ["git", "worktree", "list"] else ""
            return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")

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

    def test_unix_worktrees_default_to_a_private_user_folder(self) -> None:
        home = Path("home") / "u"
        self.assertEqual(flow.default_worktree_base("posix", home), home / ".cache" / "footnote-flow")
        self.assertEqual(flow.default_worktree_base("nt", home), Path(r"D:\wt"))
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / ".cache" / "footnote-flow"
            with mock.patch.object(flow, "PRIVATE_WORKTREE_BASE", base):
                self.assertFalse(flow.prepare_worktree_path(base / "fn-gate", root=Path(tmp)))
            self.assertTrue(base.is_dir())
            if hasattr(os, "getuid"):
                self.assertEqual(base.stat().st_mode & 0o777, 0o700)

    def test_symlinked_or_unregistered_worktree_is_refused(self) -> None:
        def runner(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, 0, stdout="worktree /somewhere/else\n", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            existing = Path(tmp) / "fn-gate"
            existing.mkdir()
            with self.assertRaisesRegex(flow.FlowError, "not a worktree"):
                flow.prepare_worktree_path(existing, root=Path(tmp), runner=runner)
            # Patched so the refusal is tested even where creating a symlink needs a privilege.
            with mock.patch.object(Path, "is_symlink", return_value=True):
                with self.assertRaisesRegex(flow.FlowError, "symlinked"):
                    flow.prepare_worktree_path(existing, root=Path(tmp), runner=runner)
                with self.assertRaisesRegex(flow.FlowError, "symlinked"):
                    flow.ensure_private_dir(existing)

    def test_land_refuses_an_unregistered_integration_worktree(self) -> None:
        calls: list[list[str]] = []

        def runner(cmd, **kwargs):
            calls.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            args = flow.build_parser().parse_args(
                ["land", "1", "--project", "johanproust/footnote", "--apply", "--worktree", tmp]
            )
            with self.assertRaisesRegex(flow.FlowError, "not a worktree"):
                flow.cmd_land(args, root=Path(tmp), gl=_one_mr_gl("scripts/a.py"), runner=runner)
        self.assertFalse(any(c[:2] in (["git", "checkout"], ["git", "merge"]) for c in calls))

    def test_land_forwards_launcher_flag_only_for_launcher_changes(self) -> None:
        for path, flags in (("apps/launcher/src/main.ts", ["--launcher"]), ("src/main.rs", [])):
            calls: list[list[str]] = []

            def runner(cmd, **kwargs):
                calls.append(cmd)
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            with self.subTest(path=path), tempfile.TemporaryDirectory() as tmp:
                args = flow.build_parser().parse_args(
                    ["land", "1", "--project", "johanproust/footnote", "--apply", "--worktree", str(Path(tmp) / "gate")]
                )
                with mock.patch.object(flow.release_local, "find_git_bash", return_value="bash"):
                    flow.cmd_land(args, root=Path(tmp), gl=_one_mr_gl(path), runner=runner)
                install = [c for c in calls if len(c) > 1 and c[1].endswith("install_local.py")]
                self.assertEqual([c[2:] for c in install], [flags])

    def test_land_rejects_draft_and_non_main_mrs(self) -> None:
        args = flow.build_parser().parse_args(["land", "1", "--project", "johanproust/footnote"])
        for extra, message in (
            ({"draft": True}, "draft"),
            ({"work_in_progress": True}, "draft"),
            ({"target_branch": "release/x"}, "not 'main'"),
            ({"target_branch": None}, "not 'main'"),
        ):
            with self.subTest(extra=extra), self.assertRaisesRegex(flow.FlowError, message):
                flow.cmd_land(args, gl=_one_mr_gl("scripts/a.py", **extra))

    def test_land_runs_a_strict_gate_and_rechecks_origin_main(self) -> None:
        for moved in (False, True):
            gate_env: list[str | None] = []
            merged: list[str] = []

            class Gl:
                def request(self, method, url, data=None):
                    if method == "PUT":
                        merged.append(url)
                        return {}
                    return _one_mr_gl("scripts/a.py").request(method, url)

            def runner(cmd, **kwargs):
                out = ""
                if cmd[-1] == "--full":
                    gate_env.append(kwargs["env"].get("FOOTNOTE_GATE_STRICT"))
                if cmd[:3] == ["git", "rev-parse", "HEAD^{tree}"]:
                    out = "base"
                elif cmd[:3] == ["git", "rev-parse", "origin/main^{tree}"]:
                    out = "other" if moved else "base"
                return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")

            with self.subTest(moved=moved), tempfile.TemporaryDirectory() as tmp:
                args = flow.build_parser().parse_args(
                    ["land", "1", "--project", "johanproust/footnote", "--apply", "--worktree", str(Path(tmp) / "gate")]
                )
                with mock.patch.object(flow.release_local, "find_git_bash", return_value="bash"):
                    if moved:
                        with self.assertRaisesRegex(flow.FlowError, "origin/main moved"):
                            flow.cmd_land(args, root=Path(tmp), gl=Gl(), runner=runner)
                    else:
                        flow.cmd_land(args, root=Path(tmp), gl=Gl(), runner=runner)
                self.assertEqual(gate_env, ["1"])
                self.assertEqual(len(merged), 0 if moved else 1)

    def test_release_tags_only_a_tree_with_a_full_gate(self) -> None:
        args = flow.build_parser().parse_args(["release", "0.32.0", "--resume"])
        for stamp, gate_fails, runs_gate, tags in (
            ("t1 full", False, False, True),
            ("t1 rust-scoped", False, True, True),
            ("t1", False, True, True),
            ("", True, True, False),
        ):
            with self.subTest(stamp=stamp), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cp = flow.checkpoint_path("release-0.32.0", common_dir=root)
                flow.save_checkpoint(cp, {"completed": ["preflight", "bump_and_changelog", "release_mr"]})
                (root / _common.STAMP).write_text(stamp + "\n", encoding="utf-8")
                calls: list[list[str]] = []

                def runner(cmd, **kwargs):
                    calls.append(cmd)
                    out, code = "", 0
                    if cmd[:3] == ["git", "branch", "--show-current"]:
                        out = "main"
                    elif cmd[:2] == ["git", "show"]:
                        out = '[workspace.package]\nversion="0.32.0"'
                    elif cmd[:3] == ["git", "rev-parse", "origin/main^{tree}"]:
                        out = "t1"
                    elif cmd[:2] == ["git", "rev-parse"]:
                        out = "abc"
                    elif cmd[-1] == "--full":
                        self.assertEqual(kwargs["env"].get("FOOTNOTE_GATE_STRICT"), "1")
                        code = int(gate_fails)
                    return subprocess.CompletedProcess(cmd, code, stdout=out, stderr="")

                with mock.patch.object(flow, "git_common_dir", return_value=root), \
                     mock.patch.object(flow.release_local, "find_git_bash", return_value="bash"):
                    if gate_fails:
                        with self.assertRaises(flow.FlowError):
                            flow.cmd_release(args, root=root, runner=runner, head_fn=lambda url: True)
                    else:
                        flow.cmd_release(args, root=root, runner=runner, head_fn=lambda url: True)
                self.assertEqual(any(c[-1] == "--full" for c in calls), runs_gate)
                self.assertEqual(any(c[:2] == ["git", "tag"] for c in calls), tags)


class TestPrePushGate(unittest.TestCase):
    def test_stamp_mode_must_cover_the_required_mode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / _common.STAMP).write_text(
                "f full\nr rust-scoped\np python-only\nl launcher-only\nv release-prep\nold\n", encoding="utf-8")
            for required, trees in (
                ("full", {"f"}),
                ("rust-scoped", {"f", "r"}),
                ("python-only", {"f", "r", "p"}),
                ("docs", {"f", "r", "p", "l"}),
                ("launcher-only", {"f", "l"}),
                ("release-prep", {"f", "v"}),
            ):
                self.assertEqual(_common.stamped_trees(Path(tmp), required), trees, required)

    def push(self, ref: str, changed: str, stamps: str, gate_code: int = 0):
        """Run pre_push.run() with git faked; return (exit code, gate calls)."""
        sha = "d" * 40
        calls: list[tuple[list[str], dict]] = []
        with tempfile.TemporaryDirectory() as tmp:
            common = Path(tmp)
            (common / _common.STAMP).write_text(stamps, encoding="utf-8")

            def fake_git(*args):
                if args[0] in ("fetch", "status"):
                    return ""
                if args == ("rev-parse", "HEAD") or args == ("rev-parse", f"{sha}^{{commit}}"):
                    return sha
                if args == ("rev-parse", f"{sha}^{{tree}}"):
                    return "t1"
                if args[0] == "merge-base":
                    return "e" * 40
                if args[0] == "diff":
                    return changed
                if args == ("rev-parse", "--git-common-dir"):
                    return str(common)
                if args == ("rev-parse", "--show-toplevel"):
                    return str(common)
                raise AssertionError(f"unexpected git call: {args}")

            def fake_run(cmd, **kwargs):
                if "scripts/check.sh" in cmd:
                    calls.append((cmd, kwargs["env"]))
                    return subprocess.CompletedProcess(cmd, gate_code)
                return subprocess.CompletedProcess(cmd, 0)

            line = f"{ref} {sha} {ref} {'0' * 40}\n"
            with mock.patch.object(pre_push, "git", side_effect=fake_git), \
                 mock.patch.object(pre_push.subprocess, "run", side_effect=fake_run), \
                 mock.patch.object(pre_push.release_local, "find_git_bash", return_value="bash"), \
                 mock.patch.dict(os.environ, {"GIT_DIR": "x", "FOOTNOTE_SKIP_CHECK": ""}), \
                 mock.patch.object(pre_push.sys, "stdin", io.StringIO(line)):
                return pre_push.run(), calls

    def test_gate_runs_strictly_and_its_failure_refuses_the_push(self) -> None:
        for gate_code, expected in ((0, 0), (1, 1)):
            code, calls = self.push("refs/heads/topic", "scripts/flow.py", "", gate_code)
            self.assertEqual(code, expected)
            (cmd, env), = calls
            self.assertEqual(cmd, ["bash", "scripts/check.sh"])
            self.assertEqual(env["FOOTNOTE_GATE_STRICT"], "1")
            self.assertNotIn("GIT_DIR", env)

    def test_scoped_stamp_serves_a_branch_but_not_a_tag(self) -> None:
        code, calls = self.push("refs/heads/topic", "scripts/flow.py", "t1 python-only\n")
        self.assertEqual((code, calls), (0, []))
        code, calls = self.push("refs/tags/v1.2.3", "scripts/flow.py", "t1 rust-scoped\n")
        self.assertEqual((code, calls[0][0]), (0, ["bash", "scripts/check.sh", "--full"]))

    def test_docs_only_tag_still_needs_a_full_gate(self) -> None:
        _, calls = self.push("refs/tags/v1.2.3", "CHANGELOG.md", "")
        self.assertEqual(calls[0][0], ["bash", "scripts/check.sh", "--full"])
        self.assertEqual(self.push("refs/heads/topic", "CHANGELOG.md", "")[1], [])

    def test_compiled_readme_is_not_docs_only(self) -> None:
        _, calls = self.push("refs/heads/topic", "README.md", "")
        self.assertEqual(len(calls), 1)


def _one_mr_gl(path: str, **extra: object):
    class FakeGL:
        def request(self, method, url, data=None):
            if url.endswith("/changes"):
                return {"changes": [{"new_path": path}]}
            return {"state": "opened", "source_branch": "topic", "sha": "abc123", "target_branch": "main", **extra}

    return FakeGL()


if __name__ == "__main__":
    unittest.main()
